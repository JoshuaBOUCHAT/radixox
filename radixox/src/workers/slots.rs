//! Ensemble de slots, un bit chacun, dans la mémoire fixe d'un worker.

use core::ptr::NonNull;

use super::region::Region;
use crate::uring::Slot;

pub struct SlotSet {
    words: NonNull<[u64]>,
    len: u32,
}

impl SlotSet {
    /// Un slot de plus que la table : une pose ratée y rend sa réception en erreur.
    const fn words(slots: u32) -> usize {
        slots as usize / 64 + 1
    }

    pub fn cost(slots: u32) -> usize {
        Region::cost::<u64>(Self::words(slots))
    }

    /// Vide. Ne doit pas survivre à `region`.
    pub fn new(region: &mut Region, slots: u32) -> Option<Self> {
        let n = Self::words(slots);
        Some(Self { words: NonNull::slice_from_raw_parts(region.take::<u64>(n)?, n), len: 0 })
    }

    fn words_mut(&mut self) -> &mut [u64] {
        // SAFETY: pris à zéro dans la région, qui survit au thread ; à nous seuls.
        unsafe { self.words.as_mut() }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn insert(&mut self, slot: Slot) {
        let (w, bit) = (slot as usize / 64, 1 << (slot % 64));
        let word = &mut self.words_mut()[w];
        let new = *word & bit == 0;
        *word |= bit;
        self.len += new as u32;
    }

    /// Vrai s'il y était.
    pub fn remove(&mut self, slot: Slot) -> bool {
        // cas courant : personne
        if self.len == 0 {
            return false;
        }
        let (w, bit) = (slot as usize / 64, 1 << (slot % 64));
        let word = &mut self.words_mut()[w];
        let had = *word & bit != 0;
        *word &= !bit;
        self.len -= had as u32;
        had
    }

    /// Premier slot à partir de `from`. Un tour (`from` = le dernier rendu + 1) passe une fois
    /// sur chacun, même si on en ajoute et en retire en route.
    pub fn next(&mut self, from: Slot) -> Option<Slot> {
        if self.len == 0 {
            return None;
        }
        let first = from as usize / 64;
        let words = self.words_mut();
        for (w, &word) in words.iter().enumerate().skip(first) {
            let word = if w == first { word & (u64::MAX << (from % 64)) } else { word };
            if word != 0 {
                return Some(w as Slot * 64 + word.trailing_zeros());
            }
        }
        None
    }
}
