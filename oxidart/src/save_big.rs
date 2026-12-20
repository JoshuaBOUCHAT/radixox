//! Pile des grosses valeurs d'une save (SAVE_DESIGN.md, « Pile des grosses valeurs ») :
//! une valeur trop grosse pour être recopiée dans les correctifs au vidage de son nœud
//! (chaîne au-delà de `COW_INLINE_MAX`) y est gardée par un clone (rc + 1, aucune copie)
//! avec sa clé, puis la save la dépile en priorité dans le flux des correctifs.
//!
//! **Mémoire** : des blocs de [`BLOCK`] octets **prêtés par l'appelant** (tampons de la
//! pioche de la save, côté serveur). Faute de bloc prêté libre, la pile en **emprunte**
//! un au tas (compté dans les données, comme tout le tas) : 64 Kio pour un millier de
//! valeurs, au lieu de recopier chaque valeur. Un bloc emprunté est rendu au tas dès
//! qu'il est vide, ou remplacé par un tampon prêté dès qu'il s'en libère un
//! ([`replace_stolen`](BigStack::replace_stolen)) ; tant qu'il y en a, le serveur gare
//! les écrivains (SAVE_DESIGN.md, « Budget fixe, rien de plus »).
//!
//! **Entrée**, dans un bloc, empilée vers le haut, son en-tête au sommet (lu en
//! dépilant) :
//!
//! ```text
//! [clé][valeur]…[valeur][en-tête]
//! valeur   = [clé secondaire][len u32][SharedByte]   (clé secondaire vide : chaîne)
//! en-tête  = Head { klen, body, count, ty, exp }
//! ```
//!
//! La clé secondaire (champ d'un Hash, plus tard) reste en ligne : le format ne dépend pas
//! du type. On dépile une valeur à la fois (la dernière de l'entrée du sommet) ; la clé
//! part avec la dernière. Une entrée tient dans un bloc ; une entrée trop grande (clé
//! énorme) n'est pas empilée.

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::alloc::{alloc, dealloc, Layout};
use core::mem::size_of;
use core::ptr::{self, NonNull};

use radixox_lib::shared_byte::SharedByte;

/// Taille d'un bloc prêté.
pub const BLOCK: usize = 64 << 10;

/// En-tête d'une entrée, au sommet de son entrée.
#[derive(Clone, Copy)]
#[repr(C, packed)]
struct Head {
    /// Longueur de la clé.
    klen: u32,
    /// Octets des valeurs (entre la clé et l'en-tête).
    body: u32,
    /// Valeurs restantes.
    count: u32,
    /// Type d'enregistrement (`format::T_*`).
    ty: u8,
    has_exp: u8,
    exp: u64,
}

const HEAD: usize = size_of::<Head>();
/// Fin fixe d'une valeur : longueur de la clé secondaire, puis le pointeur.
const SLOT_TAIL: usize = size_of::<u32>() + size_of::<SharedByte>();

/// Alignement d'un bloc emprunté au tas (une ligne de cache).
const STOLEN_ALIGN: usize = 64;

fn stolen_layout() -> Layout {
    Layout::from_size_align(BLOCK, STOLEN_ALIGN).expect("taille de bloc")
}

/// Un bloc et ses octets occupés (depuis le début) : prêté par l'appelant, ou emprunté
/// au tas (`stolen`, libéré ici).
struct Block {
    ptr: NonNull<u8>,
    used: usize,
    stolen: bool,
}

/// Valeur dépilée.
pub(crate) struct Popped {
    pub(crate) ty: u8,
    pub(crate) exp: Option<u64>,
    pub(crate) val: SharedByte,
}

#[derive(Default)]
pub(crate) struct BigStack {
    /// Blocs prêtés ; `0..=top` contiennent des entrées (le sommet dans `top`), ceux
    /// au-delà sont vides (prêts d'avance).
    blocks: Vec<Block>,
    top: usize,
    /// Valeurs gardées, et leurs octets (ce que la pile tient en vie).
    count: usize,
    held: u64,
    /// Blocs empruntés au tas en service.
    stolen: usize,
    /// Emprunts au tas depuis le début de la save.
    steals: u64,
}

impl BigStack {
    /// Prête un bloc de [`BLOCK`] octets.
    ///
    /// # Safety
    /// `ptr` vaut pour [`BLOCK`] octets, à la pile seule jusqu'à ce qu'elle le rende
    /// ([`take_empty`](Self::take_empty), ou l'oubli à [`clear`](Self::clear)).
    pub(crate) unsafe fn lend(&mut self, ptr: NonNull<u8>) {
        self.blocks.push(Block { ptr, used: 0, stolen: false });
    }

    /// Emprunte un bloc au tas : `false` si l'allocation échoue.
    fn steal(&mut self) -> bool {
        // SAFETY: taille non nulle.
        let Some(ptr) = NonNull::new(unsafe { alloc(stolen_layout()) }) else { return false };
        self.blocks.push(Block { ptr, used: 0, stolen: true });
        self.stolen += 1;
        self.steals += 1;
        true
    }

    /// Rend au tas le bloc emprunté `i` (son contenu est parti ou recopié).
    fn free_stolen(&mut self, i: usize) {
        let b = self.blocks.remove(i);
        debug_assert!(b.stolen);
        // SAFETY: alloué par `steal` avec ce layout ; les clones qu'il portait sont partis
        // (dépilés ou recopiés bit à bit ailleurs).
        unsafe { dealloc(b.ptr.as_ptr(), stolen_layout()) };
        self.stolen -= 1;
    }

    /// Blocs empruntés vides (au-delà du sommet, ou le sommet vide de la pile vide)
    /// rendus au tas tout de suite.
    fn free_stolen_empties(&mut self) {
        for i in (0..self.blocks.len()).rev() {
            let b = &self.blocks[i];
            if b.stolen && b.used == 0 && (i > self.top || self.count == 0) {
                self.free_stolen(i);
            }
        }
        if self.top >= self.blocks.len() {
            self.top = self.blocks.len().saturating_sub(1);
        }
    }

    /// Remplace un bloc emprunté par le bloc prêté `ptr` (contenu recopié, emprunt rendu
    /// au tas) : `false` s'il n'y en a pas, `ptr` reste alors à l'appelant.
    ///
    /// # Safety
    /// Comme [`lend`](Self::lend).
    pub(crate) unsafe fn replace_stolen(&mut self, ptr: NonNull<u8>) -> bool {
        let Some(i) = self.blocks.iter().position(|b| b.stolen) else { return false };
        let (old, used) = (self.blocks[i].ptr, self.blocks[i].used);
        // SAFETY: deux blocs distincts de `BLOCK` octets ; les clones sont déplacés bit à
        // bit, l'ancien bloc est libéré sans les rendre.
        unsafe {
            ptr::copy_nonoverlapping(old.as_ptr(), ptr.as_ptr(), used);
            dealloc(old.as_ptr(), stolen_layout());
        }
        self.blocks[i] = Block { ptr, used, stolen: false };
        self.stolen -= 1;
        true
    }

    /// Blocs empruntés au tas en service.
    pub(crate) fn stolen(&self) -> usize {
        self.stolen
    }

    /// Emprunts au tas depuis le début de la save.
    pub(crate) fn steals(&self) -> u64 {
        self.steals
    }

    /// Un bloc de plus serait utile : aucun prêté, ou pas de bloc vide d'avance et le
    /// sommet à moitié plein.
    pub(crate) fn wants_block(&self) -> bool {
        match self.blocks.last() {
            None => true,
            Some(last) => self.top + 1 == self.blocks.len() && last.used >= BLOCK / 2,
        }
    }

    /// Rend un bloc prêté vide en trop (on en garde un) : à rendre à la pioche.
    pub(crate) fn take_empty(&mut self) -> Option<NonNull<u8>> {
        self.free_stolen_empties();
        let spare = self.blocks.len() > self.top + 1 && self.blocks[self.top].used < BLOCK / 2;
        let all_empty = self.blocks.len() > 1 && self.count == 0;
        if !(spare || all_empty) {
            return None;
        }
        let b = self.blocks.pop()?;
        debug_assert!(!b.stolen, "emprunts vides déjà rendus");
        if self.top >= self.blocks.len() {
            self.top = self.blocks.len().saturating_sub(1);
        }
        Some(b.ptr)
    }

    /// Valeurs gardées.
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    /// Octets des valeurs gardées en vie.
    pub(crate) fn held(&self) -> u64 {
        self.held
    }

    /// Blocs prêtés ou empruntés (vides ou non).
    pub(crate) fn blocks(&self) -> usize {
        self.blocks.len()
    }

    fn at(&self, b: usize, off: usize) -> *mut u8 {
        // SAFETY: `off ≤ BLOCK`, dans le bloc prêté (contrat de `lend`).
        unsafe { self.blocks[b].ptr.as_ptr().add(off) }
    }

    fn head(&self) -> Option<Head> {
        let b = self.blocks.get(self.top)?;
        if b.used == 0 {
            return None;
        }
        // SAFETY: une entrée finit par son en-tête, écrit par `push`.
        Some(unsafe { ptr::read_unaligned(self.at(self.top, b.used - HEAD).cast::<Head>()) })
    }

    fn put_head(&mut self, h: Head) {
        let used = self.blocks[self.top].used;
        // SAFETY: `used ≥ HEAD` (place réservée par l'appelant), dans le bloc.
        unsafe { ptr::write_unaligned(self.at(self.top, used - HEAD).cast::<Head>(), h) };
    }

    /// Écrit `bytes` au sommet du bloc `top`, qui a la place.
    fn put(&mut self, bytes: &[u8]) {
        let used = self.blocks[self.top].used;
        debug_assert!(used + bytes.len() <= BLOCK);
        // SAFETY: place vérifiée par l'appelant ; source hors des blocs.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.at(self.top, used), bytes.len()) };
        self.blocks[self.top].used += bytes.len();
    }

    fn put_slot(&mut self, sec: &[u8], val: SharedByte) {
        self.put(sec);
        self.put(&(sec.len() as u32).to_le_bytes());
        let used = self.blocks[self.top].used;
        // SAFETY: place vérifiée ; le clone est déplacé dans le bloc (rendu au dépilage).
        unsafe { ptr::write_unaligned(self.at(self.top, used).cast::<SharedByte>(), val) };
        self.blocks[self.top].used += size_of::<SharedByte>();
    }

    /// Empile la valeur `val` (clone possédé) de `key` : ajoutée à l'entrée du sommet si
    /// elle a la même clé, le même type et la même échéance, sinon dans une entrée neuve.
    /// Pas de place (aucun bloc libre, entrée plus grande qu'un bloc) : la valeur est
    /// rendue, à recopier par l'appelant.
    pub(crate) fn push(&mut self, key: &[u8], ty: u8, exp: Option<u64>, sec: &[u8], val: SharedByte) -> Result<(), SharedByte> {
        let slot = sec.len() + SLOT_TAIL;
        let len = val.len() as u64;
        if let Some(mut h) = self.head()
            && h.ty == ty
            && (h.has_exp != 0) == exp.is_some()
            && { h.exp } == exp.unwrap_or(0)
            && self.blocks[self.top].used + slot <= BLOCK
            && self.top_key(&h) == key
        {
            // la valeur prend la place de l'en-tête, qui remonte
            self.blocks[self.top].used -= HEAD;
            self.put_slot(sec, val);
            self.blocks[self.top].used += HEAD;
            h.body += slot as u32;
            h.count += 1;
            self.put_head(h);
        } else {
            let need = key.len() + slot + HEAD;
            if need > BLOCK {
                return Err(val);
            }
            if self.blocks.get(self.top).is_none_or(|b| b.used + need > BLOCK) {
                // bloc suivant (vide) s'il y en a un, sinon emprunté au tas
                let next = if self.blocks.get(self.top).is_none_or(|b| b.used == 0) { self.top } else { self.top + 1 };
                if next >= self.blocks.len() && !self.steal() {
                    return Err(val);
                }
                let next = next.min(self.blocks.len() - 1);
                self.top = next;
            }
            self.put(key);
            self.put_slot(sec, val);
            self.blocks[self.top].used += HEAD;
            self.put_head(Head { klen: key.len() as u32, body: slot as u32, count: 1, ty, has_exp: exp.is_some() as u8, exp: exp.unwrap_or(0) });
        }
        self.count += 1;
        self.held += len;
        Ok(())
    }

    /// Clé de l'entrée du sommet d'en-tête `h`.
    fn top_key(&self, h: &Head) -> &[u8] {
        let used = self.blocks[self.top].used;
        let start = used - HEAD - h.body as usize - h.klen as usize;
        // SAFETY: entrée écrite par `push` : clé à `start`, `klen` octets.
        unsafe { core::slice::from_raw_parts(self.at(self.top, start), h.klen as usize) }
    }

    /// Dépile la dernière valeur de l'entrée du sommet : sa clé dans `key`, sa clé
    /// secondaire dans `sec`.
    pub(crate) fn pop(&mut self, key: &mut Vec<u8>, sec: &mut Vec<u8>) -> Option<Popped> {
        let mut h = self.head()?;
        key.clear();
        key.extend_from_slice(self.top_key(&h));
        let end = self.blocks[self.top].used - HEAD;
        // SAFETY: la dernière valeur finit juste sous l'en-tête (`push`) ; le pointeur est
        // déplacé hors du bloc, sa place est rendue tout de suite.
        let (val, slen) = unsafe {
            let val = ptr::read_unaligned(self.at(self.top, end - size_of::<SharedByte>()).cast::<SharedByte>());
            let mut l = [0u8; 4];
            ptr::copy_nonoverlapping(self.at(self.top, end - SLOT_TAIL), l.as_mut_ptr(), 4);
            (val, u32::from_le_bytes(l) as usize)
        };
        let slot = slen + SLOT_TAIL;
        sec.clear();
        // SAFETY: clé secondaire juste avant sa longueur.
        sec.extend_from_slice(unsafe { core::slice::from_raw_parts(self.at(self.top, end - slot), slen) });
        h.count -= 1;
        h.body -= slot as u32;
        let b = &mut self.blocks[self.top];
        if h.count == 0 {
            b.used = end - slot - h.klen as usize;
        } else {
            b.used -= slot;
            self.put_head(h);
        }
        if self.blocks[self.top].used == 0 && self.top > 0 {
            self.top -= 1;
        }
        self.count -= 1;
        self.held -= val.len() as u64;
        self.free_stolen_empties();
        Some(Popped { ty: h.ty, exp: (h.has_exp != 0).then_some(h.exp), val })
    }

    /// Fin de save : clones rendus, blocs oubliés (l'appelant les reprend).
    pub(crate) fn clear(&mut self) {
        let (mut k, mut s) = (Vec::new(), Vec::new());
        while self.pop(&mut k, &mut s).is_some() {}
        for i in (0..self.blocks.len()).rev() {
            if self.blocks[i].stolen {
                self.free_stolen(i);
            }
        }
        self.blocks.clear();
        self.top = 0;
        self.steals = 0;
    }
}

impl Drop for BigStack {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(n: usize) -> (Vec<Box<[u8]>>, BigStack) {
        let mem: Vec<Box<[u8]>> = (0..n).map(|_| vec![0u8; BLOCK].into_boxed_slice()).collect();
        let mut s = BigStack::default();
        for m in &mem {
            // SAFETY: boîtes gardées pendant le test, à la pile seule.
            unsafe { s.lend(NonNull::new(m.as_ptr().cast_mut()).unwrap()) };
        }
        (mem, s)
    }

    fn big(i: usize) -> SharedByte {
        SharedByte::from_slice(&vec![(i % 251) as u8; 20_000 + i])
    }

    #[test]
    fn lifo_with_keys_secondary_keys_and_expiry() {
        let (_mem, mut s) = blocks(1);
        s.push(b"a", 1, None, b"", big(0)).unwrap();
        s.push(b"b", 1, Some(7), b"", big(1)).unwrap();
        s.push(b"b", 1, Some(7), b"f2", big(2)).unwrap(); // même entrée
        assert_eq!(s.len(), 3);
        assert_eq!(s.held(), (60_000 + 3) as u64);
        let (mut k, mut sec) = (Vec::new(), Vec::new());
        let p = s.pop(&mut k, &mut sec).unwrap();
        assert_eq!((&k[..], &sec[..], p.exp, p.val.len()), (&b"b"[..], &b"f2"[..], Some(7), 20_002));
        let p = s.pop(&mut k, &mut sec).unwrap();
        assert_eq!((&k[..], &sec[..], p.val.len()), (&b"b"[..], &b""[..], 20_001));
        let p = s.pop(&mut k, &mut sec).unwrap();
        assert_eq!((&k[..], p.exp, p.val[0]), (&b"a"[..], None, 0));
        assert!(s.pop(&mut k, &mut sec).is_none());
        assert_eq!((s.len(), s.held()), (0, 0));
    }

    #[test]
    fn full_block_borrows_from_heap_then_frees_it() {
        let (_mem, mut s) = blocks(1);
        let mut n = 0;
        while s.stolen() == 0 {
            s.push(format!("key{n:0>1000}").as_bytes(), 1, None, b"", big(n)).unwrap();
            n += 1;
        }
        assert!(n > 30, "{n} entrées de 1 Kio dans 64 Kio");
        assert_eq!((s.blocks(), s.steals()), (2, 1));
        s.push(b"y", 3, None, b"", big(1)).unwrap();
        let (mut k, mut sec) = (Vec::new(), Vec::new());
        assert_eq!(s.pop(&mut k, &mut sec).unwrap().ty, 3);
        assert_eq!(k, b"y");
        for i in (0..n).rev() {
            let p = s.pop(&mut k, &mut sec).unwrap();
            assert_eq!(k, format!("key{i:0>1000}").as_bytes());
            assert_eq!(p.val.len(), 20_000 + i);
            if i < n - 1 {
                assert_eq!(s.stolen(), 0, "emprunt rendu dès qu'il est vide");
            }
        }
        assert!(s.pop(&mut k, &mut sec).is_none());
        assert_eq!(s.blocks(), 1, "le bloc prêté reste");
        assert!(s.take_empty().is_none(), "un bloc gardé");
    }

    #[test]
    fn empty_stack_borrows_and_clear_frees() {
        let mut s = BigStack::default();
        s.push(b"a", 1, None, b"", big(0)).unwrap();
        assert_eq!((s.stolen(), s.blocks()), (1, 1));
        s.clear();
        assert_eq!((s.stolen(), s.blocks(), s.len()), (0, 0, 0));
    }

    #[test]
    fn entry_larger_than_a_block_is_refused() {
        let (_mem, mut s) = blocks(1);
        assert!(s.push(&vec![0u8; BLOCK], 1, None, b"", big(0)).is_err());
        assert!(s.push(b"k", 1, None, b"", big(0)).is_ok());
    }
}
