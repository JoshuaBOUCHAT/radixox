//! Bits intacts de la save (SAVE_DESIGN.md « Conteneurs nœud par nœud ») : un bit par slot,
//! copié du bitmap d'occupation au début de la save (un memcpy), baissé quand le slot est
//! vidé ou parcouru. (Ancienne barrière à images `SaveBarrier` retirée le 2026-12-19 : plus
//! aucune image.)

#[allow(unused_imports)]
use crate::prelude::*;

/// Bitset 1 bit par slot sur `Vec<u64>` (`Vec<bool>` coûterait 1 octet/slot).
/// Même layout que le bitmap de niveau 1 de HiSlab : slot `i` = bit `i % 64`
/// du mot `i / 64`.
#[derive(Default)]
pub struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    /// Nombre de bits couverts.
    #[inline]
    pub fn len(&self) -> usize {
        self.words.len() * 64
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Buffer brut, pour le remplir par memcpy (`HiSlab::copy_occupancy`).
    pub fn words_mut(&mut self) -> &mut Vec<u64> {
        &mut self.words
    }

    /// Hors bornes = 0 (slot inexistant à T0).
    #[inline]
    pub fn get(&self, idx: usize) -> bool {
        self.words
            .get(idx >> 6)
            .is_some_and(|w| w & (1 << (idx & 63)) != 0)
    }

    #[inline]
    pub fn set(&mut self, idx: usize) {
        self.words[idx >> 6] |= 1 << (idx & 63);
    }

    /// Hors bornes : rien (déjà 0).
    #[inline]
    pub fn clear(&mut self, idx: usize) {
        if let Some(w) = self.words.get_mut(idx >> 6) {
            *w &= !(1 << (idx & 63));
        }
    }

    /// Premier bit à 1 à partir de `from` (inclus).
    #[inline]
    pub fn next_set(&self, from: usize) -> Option<usize> {
        let mut w = from >> 6;
        let mut word = *self.words.get(w)? & (u64::MAX << (from & 63));
        loop {
            if word != 0 {
                return Some((w << 6) | word.trailing_zeros() as usize);
            }
            w += 1;
            word = *self.words.get(w)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitset_basics() {
        let mut b = BitSet::default();
        b.words_mut().resize(3, 0);
        assert_eq!(b.len(), 192);
        assert_eq!(b.next_set(0), None);
        for i in [0, 63, 64, 129] {
            assert!(!b.get(i));
            b.set(i);
            assert!(b.get(i));
        }
        assert!(!b.get(10_000)); // hors bornes = 0
        assert_eq!(b.next_set(0), Some(0));
        assert_eq!(b.next_set(1), Some(63));
        assert_eq!(b.next_set(64), Some(64));
        assert_eq!(b.next_set(65), Some(129));
        assert_eq!(b.next_set(130), None);
        assert_eq!(b.next_set(10_000), None);
        b.clear(64);
        b.clear(10_000); // hors bornes : rien
        assert_eq!(b.next_set(64), Some(129));
    }
}
