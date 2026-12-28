//! Écritures de fichiers en `O_DIRECT` sous `maxmemory` (MEMORY_ARCH.md §10.6).
//!
//! Le cache de pages compte dans le cgroup : avec des écritures bufferisées, l'AOF et
//! les saves y laissaient des dizaines de Mo (210 Mio de pic pour 48 Mo mesurés). En
//! `O_DIRECT`, rien ne passe par le cache. Le noyau veut un tampon, un offset et une
//! longueur alignés sur le bloc : chaque écriture est recopiée dans un tampon aligné,
//! précédée du début du dernier bloc déjà écrit (gardé ici, relu sur le disque s'il
//! manque) et complétée de zéros jusqu'au bloc. Le fichier peut donc finir par des
//! zéros : le journal de l'AOF est déjà préalloué (zéros tolérés à la relecture), le
//! fichier d'un BGSAVE est tronqué à sa fin logique avant son fsync.

#[allow(unused_imports)]
use crate::prelude::*;

use core::alloc::Layout;
use core::ptr::NonNull;

use hashbrown::HashMap;
use rustix::fd::{BorrowedFd, RawFd};
use rustix::fs::OFlags;

/// Alignement exigé (taille de page : couvre les blocs logiques de 512 o et 4 Kio).
pub const BLOCK: usize = 4096;

/// Retire `O_DIRECT` de `fd` (posé par [`Direct::prepare`]) : écritures non alignées à
/// venir. Plus rien ne doit être en vol sur ce fichier.
pub fn disable(fd: impl rustix::fd::AsFd) -> rustix::io::Result<()> {
    let fl = rustix::fs::fcntl_getfl(&fd)?;
    if fl.contains(OFlags::DIRECT) {
        rustix::fs::fcntl_setfl(&fd, fl - OFlags::DIRECT)?;
    }
    Ok(())
}

/// Tampon aligné sur [`BLOCK`], à zéro.
struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
}

impl AlignedBuf {
    fn zeroed(len: usize) -> Self {
        let layout = Layout::from_size_align(len.max(BLOCK), BLOCK).expect("taille");
        // SAFETY: taille non nulle.
        let p = unsafe { alloc::alloc::alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(p) else { alloc::alloc::handle_alloc_error(layout) };
        Self { ptr, len }
    }

    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: `len` octets alloués, à nous.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    fn as_ref(&self) -> &[u8] {
        // SAFETY: idem.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: alloué par `zeroed` avec ce layout.
        unsafe { alloc::alloc::dealloc(self.ptr.as_ptr(), Layout::from_size_align_unchecked(self.len.max(BLOCK), BLOCK)) }
    }
}

/// Fin logique d'un fichier écrit en direct et contenu de son dernier bloc entamé.
struct Tail {
    end: u64,
    bytes: Vec<u8>,
}

/// Écriture en vol : son tampon doit vivre jusqu'au CQE.
struct InFlight {
    /// Copie alignée ; `None` : tampon du demandeur, déjà aligné (`prepare_padded`).
    buf: Option<AlignedBuf>,
    /// Début des octets écrits (copie, ou tampon du demandeur).
    ptr: *const u8,
    /// Octets soumis (arrondis au bloc).
    total: usize,
    fd: RawFd,
    aligned: u64,
    prefix: usize,
    len: usize,
}

#[derive(Default)]
pub struct Direct {
    tails: HashMap<RawFd, Tail>,
    inflight: HashMap<u64, InFlight>,
}

impl Direct {
    /// Écriture au début d'un fichier : la fin retenue sous ce numéro est celle d'un autre
    /// fichier, fermé depuis (segment précédent de l'AOF). Gardée, plus lointaine que celle
    /// du nouveau, elle ne serait pas remplacée : une relecture bloquante du disque à chaque
    /// écriture, et une fausse taille pour [`take_end`](Self::take_end).
    fn start(&mut self, fd: RawFd, off: u64) {
        if off == 0 {
            self.tails.remove(&fd);
        }
    }

    /// Prépare l'écriture de `data` à `off` dans `fd` (passé en `O_DIRECT`), CQE attendu
    /// sous `ud` : (tampon, longueur, offset) alignés et la taille du tampon à compter.
    /// `None` : le fichier refuse `O_DIRECT`, écriture ordinaire.
    pub fn prepare(&mut self, ud: u64, fd: RawFd, off: u64, data: &[u8]) -> Option<(*const u8, u32, u64)> {
        // SAFETY: descripteur tenu par le demandeur jusqu'au CQE.
        let f = unsafe { BorrowedFd::borrow_raw(fd) };
        let fl = rustix::fs::fcntl_getfl(f).ok()?;
        if !fl.contains(OFlags::DIRECT) {
            rustix::fs::fcntl_setfl(f, fl | OFlags::DIRECT).ok()?;
        }
        self.start(fd, off);
        let aligned = off & !(BLOCK as u64 - 1);
        let prefix = (off - aligned) as usize;
        let total = (prefix + data.len()).next_multiple_of(BLOCK);
        let mut buf = AlignedBuf::zeroed(total);
        if prefix > 0 {
            match self.tails.get(&fd) {
                Some(t) if t.end == off && t.bytes.len() == prefix => buf.as_mut()[..prefix].copy_from_slice(&t.bytes),
                // début du bloc inconnu (fichier rouvert, écriture courte) : relu, une fois
                _ => {
                    let mut b = AlignedBuf::zeroed(BLOCK);
                    rustix::io::pread(f, b.as_mut(), aligned).ok()?;
                    buf.as_mut()[..prefix].copy_from_slice(&b.as_ref()[..prefix]);
                }
            }
        }
        buf.as_mut()[prefix..prefix + data.len()].copy_from_slice(data);
        let ptr = buf.ptr.as_ptr() as *const u8;
        self.inflight.insert(ud, InFlight { buf: Some(buf), ptr, total, fd, aligned, prefix, len: data.len() });
        Some((ptr, total as u32, aligned))
    }

    /// Comme [`Self::prepare`] pour un tampon déjà aligné (BGSAVE, tampons prêtés par la
    /// réserve du GC) : `ptr` et `off` alignés sur [`BLOCK`], et `ptr[len..]` jusqu'au bloc
    /// suivant contient des zéros. Rien n'est recopié : le tampon part tel quel, arrondi au
    /// bloc. Sinon, comme `prepare`.
    ///
    /// # Safety
    /// `ptr[..len.next_multiple_of(BLOCK)]` est lisible et intact jusqu'au CQE.
    pub unsafe fn prepare_padded(&mut self, ud: u64, fd: RawFd, off: u64, ptr: *const u8, len: usize) -> Option<(*const u8, u32, u64)> {
        if !off.is_multiple_of(BLOCK as u64) || !(ptr as usize).is_multiple_of(BLOCK) {
            // SAFETY: `len` octets lisibles (contrat).
            return self.prepare(ud, fd, off, unsafe { core::slice::from_raw_parts(ptr, len) });
        }
        // SAFETY: descripteur tenu par le demandeur jusqu'au CQE.
        let f = unsafe { BorrowedFd::borrow_raw(fd) };
        let fl = rustix::fs::fcntl_getfl(f).ok()?;
        if !fl.contains(OFlags::DIRECT) {
            rustix::fs::fcntl_setfl(f, fl | OFlags::DIRECT).ok()?;
        }
        self.start(fd, off);
        let total = len.next_multiple_of(BLOCK);
        self.inflight.insert(ud, InFlight { buf: None, ptr, total, fd, aligned: off, prefix: 0, len });
        Some((ptr, total as u32, off))
    }

    /// Copie alignée tenue par l'écriture en vol `ud` (0 sans copie) : comptée par le
    /// demandeur jusqu'au CQE.
    pub fn held(&self, ud: u64) -> u64 {
        self.inflight.get(&ud).and_then(|w| w.buf.as_ref()).map_or(0, |b| b.len as u64)
    }

    /// CQE d'une écriture : le résultat vu du demandeur (octets de ses données écrits) et
    /// la taille du tampon rendu. `None` : pas une écriture directe.
    pub fn complete(&mut self, ud: u64, res: i32) -> Option<(i32, u64)> {
        let w = self.inflight.remove(&ud)?;
        // la copie alignée est comptée jusqu'ici ; le tampon du demandeur, non
        let held = w.buf.as_ref().map_or(0, |b| b.len as u64);
        if res < 0 {
            self.tails.remove(&w.fd);
            return Some((res, held));
        }
        let done = res as usize;
        if done >= w.prefix + w.len {
            let end = w.aligned + (w.prefix + w.len) as u64;
            let start = ((end & !(BLOCK as u64 - 1)) - w.aligned) as usize;
            // SAFETY: `ptr[..total]` lisible (copie, ou tampon intact du demandeur jusqu'au CQE,
            // qui est maintenant).
            let written = unsafe { core::slice::from_raw_parts(w.ptr, w.total) };
            // Plusieurs écritures en vol sur un fichier (BGSAVE) : la fin du fichier est
            // celle de la plus lointaine, quel que soit l'ordre des CQE.
            if self.tails.get(&w.fd).is_none_or(|t| t.end <= end) {
                let bytes = written[start..w.prefix + w.len].to_vec();
                self.tails.insert(w.fd, Tail { end, bytes });
            }
            return Some((w.len as i32, held));
        }
        self.tails.remove(&w.fd);
        // écriture courte : la suite reprend après ce qui est écrit de ses données (rien :
        // erreur plutôt qu'une boucle sur zéro octet)
        let got = done.saturating_sub(w.prefix);
        Some((if got == 0 { -(rustix::io::Errno::IO.raw_os_error()) } else { got as i32 }, held))
    }

    /// Fin logique de `fd` s'il a été écrit en direct (son dernier bloc est complété de
    /// zéros) ; oublié ensuite.
    pub fn take_end(&mut self, fd: RawFd) -> Option<u64> {
        self.tails.remove(&fd).map(|t| t.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fd::AsRawFd;

    #[test]
    fn a_reused_descriptor_forgets_the_previous_file() {
        let f = std::env::temp_dir().join(format!("radixox-direct-{}", std::process::id()));
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&f).unwrap();
        let fd = file.as_raw_fd();
        let mut d = Direct::default();
        let mut write = |off: u64, n: usize| {
            d.prepare(1, fd, off, &vec![b'x'; n]).expect("O_DIRECT");
            d.complete(1, (off as usize % BLOCK + n).next_multiple_of(BLOCK) as i32).unwrap();
            d.tails.get(&fd).map(|t| (t.end, t.bytes.len()))
        };
        assert_eq!(write(0, 10_000), Some((10_000, 10_000 % BLOCK)));
        // même numéro, nouveau fichier : sa fin remplace l'ancienne, pourtant plus lointaine
        assert_eq!(write(0, 100), Some((100, 100)));
        assert_eq!(write(100, 50), Some((150, 150)));
        let _ = std::fs::remove_file(&f);
    }
}
