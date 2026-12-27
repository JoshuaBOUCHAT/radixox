//! Réponse en liste de tranches (DURABILITY_DESIGN.md §17.7) : un tampon de taille fixe
//! rempli par les deux bouts. Depuis le début, les octets recopiés (en-têtes, petites
//! valeurs) ; depuis la fin, en sens inverse, un descripteur par grosse valeur, laissée dans
//! la base et tenue par clone. Les deux bouts se touchent : réponse annulée. La mémoire
//! neuve d'une réponse est donc bornée d'avance, et rien ne bouge jamais.
//!
//! Qui recompose (le noyau par iovec, ou une recopie dans le tampon d'envoi) est le choix de
//! l'envoi, tranche par tranche.

use alloc::vec::Vec;
use core::mem::{MaybeUninit, size_of};
use radixox_lib::shared_byte::SharedByte;

/// Valeur référencée à partir de cette taille, recopiée en dessous. Séparé du seuil d'envoi
/// (`conn::COPY_MAX`) : ici, on ne décide que de la place prise dans le tampon.
pub const REF_MIN: usize = 512;

/// Deux tranches : les octets recopiés jusqu'à `end`, puis `val`.
struct Desc {
    val: SharedByte,
    end: u32,
}

/// Octets pris dans le tampon par une valeur référencée, hors en-tête.
pub const DESC: usize = size_of::<Desc>();

pub struct Slices {
    /// Jamais lu comme des `Desc` au-delà des `refs` derniers ; ne grandit jamais.
    buf: Vec<MaybeUninit<Desc>>,
    /// Octets recopiés, depuis le début de `buf`.
    copied: usize,
    /// Descripteurs, depuis la fin de `buf`.
    refs: usize,
    /// Octets des valeurs référencées.
    pinned: usize,
    /// Les deux bouts se sont touchés : ne contient plus rien, n'accepte plus rien.
    full: bool,
    /// Lecture : tranche en cours (paire : octets recopiés ; impaire : valeur), octets déjà
    /// pris dedans. Les valeurs des tranches passées sont déjà relâchées.
    at: usize,
    off: usize,
    /// Octets pas encore lus.
    left: usize,
}

impl Slices {
    /// Tampon de `cap` octets, arrondis vers le bas à un descripteur.
    pub fn new(cap: usize) -> Self {
        debug_assert!(cap <= u32::MAX as usize);
        let mut buf = Vec::with_capacity(cap / DESC);
        // SAFETY: des `MaybeUninit` n'ont pas besoin d'être écrits.
        unsafe { buf.set_len(cap / DESC) };
        Self { buf, copied: 0, refs: 0, pinned: 0, full: false, at: 0, off: 0, left: 0 }
    }

    /// Place entre les deux bouts.
    fn room(&self) -> usize {
        self.buf.len() * DESC - self.refs * DESC - self.copied
    }

    /// `n` octets à prendre ; `false` : ils ne tiennent pas, la réponse est annulée.
    fn take(&mut self, n: usize) -> bool {
        if !self.full && n > self.room() {
            self.release();
            self.full = true;
        }
        !self.full
    }

    /// Recopie `b`.
    pub fn push(&mut self, b: &[u8]) {
        if !self.take(b.len()) {
            return;
        }
        // SAFETY: `b.len()` octets libres après `copied` (`take`) ; `b` est hors du tampon,
        // emprunté en exclusif.
        unsafe {
            let to = self.buf.as_mut_ptr().cast::<u8>().add(self.copied);
            core::ptr::copy_nonoverlapping(b.as_ptr(), to, b.len());
        }
        self.copied += b.len();
        self.left += b.len();
    }

    /// Bulk string recopiée.
    pub fn push_bulk(&mut self, b: &[u8]) {
        self.push_header(b.len());
        self.push(b);
        self.push(b"\r\n");
    }

    /// Bulk string : `v` référencée à partir de [`REF_MIN`], recopiée en dessous.
    pub fn push_value(&mut self, v: &SharedByte) {
        if v.len() < REF_MIN {
            return self.push_bulk(v);
        }
        self.push_header(v.len());
        if !self.take(DESC) {
            return;
        }
        self.refs += 1;
        let i = self.buf.len() - self.refs;
        self.buf[i].write(Desc { val: v.clone(), end: self.copied as u32 });
        self.pinned += v.len();
        self.left += v.len();
        self.push(b"\r\n");
    }

    fn push_header(&mut self, len: usize) {
        // `$` + 20 chiffres + `\r\n`
        let mut h = [0u8; 23];
        let mut i = h.len() - 2;
        h[i..].copy_from_slice(b"\r\n");
        let mut n = len;
        loop {
            i -= 1;
            h[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        i -= 1;
        h[i] = b'$';
        self.push(&h[i..]);
    }

    /// Les deux bouts se sont touchés : réponse à remplacer par une erreur.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Octets des valeurs référencées (une clé répétée compte à chaque fois).
    pub fn pinned(&self) -> usize {
        self.pinned
    }

    /// Octets pas encore lus.
    pub fn len(&self) -> usize {
        self.left
    }

    pub fn is_empty(&self) -> bool {
        self.left == 0
    }

    fn desc(&self, i: usize) -> &Desc {
        debug_assert!(i < self.refs);
        // SAFETY: écrit par `push_value` ; relâché seulement une fois `at` passé.
        unsafe { self.buf[self.buf.len() - 1 - i].assume_init_ref() }
    }

    /// Tranche `k`, entière (au plus `2 * refs`).
    fn piece(&self, k: usize) -> &[u8] {
        let i = k / 2;
        if k % 2 == 1 {
            return self.desc(i).val.as_slice();
        }
        // `end` d'un descripteur déjà relâché reste lisible (seul `val` est rendu)
        let end = |i: usize| unsafe { (*self.buf[self.buf.len() - 1 - i].as_ptr()).end as usize };
        let from = if i == 0 { 0 } else { end(i - 1) };
        let to = if i < self.refs { end(i) } else { self.copied };
        // SAFETY: `from <= to <= copied`, octets écrits par `push`.
        unsafe { core::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>().add(from), to - from) }
    }

    /// Tranches pas encore lues, dans l'ordre, aucune vide.
    pub fn pieces(&self) -> impl Iterator<Item = &[u8]> {
        let last = if self.full { 0 } else { 2 * self.refs + 1 };
        (self.at..last)
            .map(|k| if k == self.at { &self.piece(k)[self.off..] } else { self.piece(k) })
            .filter(|p| !p.is_empty())
    }

    /// `n` octets lus : les valeurs passées sont relâchées tout de suite, pas à la fin de la
    /// réponse.
    pub fn advance(&mut self, mut n: usize) {
        debug_assert!(n <= self.left);
        self.left -= n;
        while self.at <= 2 * self.refs {
            let rest = self.piece(self.at).len() - self.off;
            if n < rest {
                self.off += n;
                return;
            }
            n -= rest;
            self.off = 0;
            if self.at % 2 == 1 {
                self.drop_value(self.at / 2);
            }
            self.at += 1;
        }
    }

    fn drop_value(&mut self, i: usize) {
        let k = self.buf.len() - 1 - i;
        // SAFETY: écrite, et rendue une seule fois : l'appelant avance `at` au-delà.
        unsafe { core::ptr::drop_in_place(&raw mut (*self.buf[k].as_mut_ptr()).val) };
    }

    /// Rend les valeurs encore tenues et le tampon.
    fn release(&mut self) {
        for i in self.at / 2..self.refs {
            self.drop_value(i);
        }
        self.buf = Vec::new();
        (self.copied, self.refs, self.pinned, self.at, self.off, self.left) = (0, 0, 0, 0, 0, 0);
    }
}

impl Drop for Slices {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn read(s: &Slices) -> Vec<u8> {
        s.pieces().flat_map(|p| p.iter().copied()).collect()
    }

    fn bulk(b: &[u8]) -> Vec<u8> {
        let mut v = std::format!("${}\r\n", b.len()).into_bytes();
        v.extend_from_slice(b);
        v.extend_from_slice(b"\r\n");
        v
    }

    #[test]
    fn descriptor_is_16_bytes() {
        assert_eq!(DESC, 16);
    }

    /// Valeurs autour du seuil : mêmes octets qu'une réponse recopiée, quelle que soit la
    /// taille des lectures, et chaque valeur relâchée dès qu'elle est passée.
    #[test]
    fn reads_back_whatever_the_steps() {
        let sizes = [0, 1, REF_MIN - 1, REF_MIN, 5000, 3, REF_MIN + 1, REF_MIN, 0];
        let vals: Vec<SharedByte> = sizes.iter().enumerate().map(|(i, &n)| SharedByte::from_slice(vec![b'a' + i as u8; n])).collect();
        let want: Vec<u8> = b"*9\r\n".iter().copied().chain(vals.iter().flat_map(|v| bulk(v))).collect();
        for step in [1, 7, 511, 512, 4096, usize::MAX] {
            let mut s = Slices::new(4096);
            s.push(b"*9\r\n");
            vals.iter().for_each(|v| s.push_value(v));
            assert!(!s.is_full());
            assert_eq!((s.len(), s.pinned()), (want.len(), 5000 + 3 * REF_MIN + 1));
            let mut done = 0;
            while !s.is_empty() {
                assert_eq!(read(&s), want[done..], "pas {step}, à {done}");
                let n = step.min(s.len());
                s.advance(n);
                done += n;
            }
            assert_eq!(done, want.len());
            assert!(vals.iter().all(|v| v.rc() == 1), "pas {step} : valeur encore tenue");
        }
    }

    #[test]
    fn values_are_released_when_dropped_half_read() {
        let v = SharedByte::from_slice(vec![b'x'; 1000]);
        let mut s = Slices::new(4096);
        (0..5).for_each(|_| s.push_value(&v));
        assert_eq!(v.rc(), 6);
        s.advance(2 * bulk(&v).len() + 10);
        assert_eq!(v.rc(), 4, "les deux premières sont rendues, la troisième est en cours");
        drop(s);
        assert_eq!(v.rc(), 1);
    }

    /// Les deux bouts se touchent : tout est rendu, rien n'est plus accepté. À la limite
    /// exacte, la réponse passe.
    #[test]
    fn cancelled_when_both_ends_meet() {
        let v = SharedByte::from_slice(vec![b'x'; 1000]);
        // `$1000\r\n` + descripteur + `\r\n`
        let one = 7 + DESC + 2;
        let fits = 1600 / one;
        for n in [fits, fits + 1] {
            let mut s = Slices::new(1600);
            (0..n).for_each(|_| s.push_value(&v));
            assert_eq!(s.is_full(), n > fits);
            if s.is_full() {
                assert_eq!((v.rc(), s.len(), s.pinned()), (1, 0, 0));
                s.push_value(&v);
                s.push(b"x");
                assert_eq!((v.rc(), read(&s).len()), (1, 0));
            } else {
                assert_eq!(read(&s), bulk(&v).repeat(n));
            }
        }
        let mut s = Slices::new(32);
        s.push(&[b'x'; 32]);
        assert!(!s.is_full());
        s.push(b"");
        assert!(!s.is_full());
        s.push(b"x");
        assert!(s.is_full());
    }
}
