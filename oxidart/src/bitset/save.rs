//! Save des bitsets sans copie (SAVE_DESIGN.md « Conteneurs nœud par nœud ») : la règle
//! des nœuds d'oxidart, sur des **tranches logiques** de [`UNIT`] offsets.
//!
//! Une seule écriture change le contenu d'un bitset : SETBIT, un bit. Les bascules entre
//! forme classique et compacte (et la libération des formes) ne changent aucun bit : la
//! save lit le contenu logique (`Bitset::scan`), pas les nœuds d'une forme.
//!
//! - **vidage** : avant d'écrire l'offset `k` d'un bitset présent à T0 dont la tranche
//!   `k / UNIT` n'est ni parcourue ni vidée, ses offsets (encore ceux de T0) partent dans
//!   `parts` ; la tranche entre dans `flushed`.
//! - **parcours** ([`BSer`]) : tranche par tranche dans l'ordre, en sautant les vides et
//!   les vidées ; une tranche est écrite entière (un morceau). Position = numéro de
//!   tranche, rien d'autre.
//! - **différés** : un bitset supprimé pendant la save garde sa case jusqu'à la fin.
//!
//! Format (v8) : morceaux `varint k | k offsets` (le premier tel quel, puis les écarts),
//! fin `varint 0`. `parts` : `u32 LE bitset | u32 LE longueur | morceau`.

#[allow(unused_imports)]
use crate::prelude::*;
use alloc::collections::BTreeSet;

use radixox_lib::save_barrier::BitSet;
use radixox_lib::varint::put_varint;

use super::END;

/// Offsets par tranche (512 o en forme classique).
pub(crate) const UNIT: u64 = 4096;

#[derive(Default)]
struct BSave {
    active: bool,
    /// Bitsets présents à T0.
    t0: BitSet,
    /// Bitsets présents à T0 dont le parcours n'a pas commencé.
    pending: BitSet,
    /// Bitsets en cours de parcours, et leur première tranche pas encore écrite : deux au
    /// plus, celui du parcours principal et celui de la pile des grosses valeurs.
    walking: Vec<(u32, u64)>,
    /// Tranches vidées `(bitset, tranche)`.
    flushed: BTreeSet<(u32, u64)>,
    parts: Vec<u8>,
    deferred: Vec<u32>,
}

static mut BSAVE: Option<BSave> = None;

#[inline(always)]
fn bsave() -> &'static mut BSave {
    #[allow(static_mut_refs)]
    unsafe {
        BSAVE.get_or_insert_with(BSave::default)
    }
}

/// Une save est en cours (côté bitsets).
#[inline]
pub(crate) fn is_saving() -> bool {
    bsave().active
}

pub(crate) fn begin() {
    let s = bsave();
    assert!(!s.active, "save des bitsets déjà en cours");
    super::slab_occupancy(s.t0.words_mut());
    super::slab_occupancy(s.pending.words_mut());
    s.walking.clear();
    s.parts.clear();
    s.active = true;
}

pub(crate) fn end() {
    let s = bsave();
    s.active = false;
    s.t0 = BitSet::default();
    s.pending = BitSet::default();
    s.walking = Vec::new();
    s.flushed = BTreeSet::new();
    s.parts = Vec::new();
}

/// Le bitset `idx` était là à T0 et son parcours n'a pas commencé : une écriture doit le
/// lier à sa clé (encore T0).
#[inline]
pub(crate) fn unvisited(idx: u32) -> bool {
    let s = bsave();
    s.active && s.pending.get(idx as usize)
}

/// Écrit dans `out` le morceau des offsets de `[from, to)` du bitset `idx` ; rend leur
/// nombre (rien d'écrit si 0).
fn put_unit(out: &mut Vec<u8>, idx: u32, from: u64, to: u64) -> u64 {
    let b = super::get(idx);
    let k = b.count_in(from, to);
    if k > 0 {
        put_varint(out, k);
        let mut prev: Option<u32> = None;
        b.scan(from, to, |o| {
            put_varint(out, prev.map_or(o, |p| o - p) as u64);
            prev = Some(o);
            true
        });
    }
    k
}

/// Avant d'écrire l'offset `off` du bitset `idx` : sa tranche, si T0 et ni parcourue ni
/// vidée, est vidée.
#[inline]
pub(crate) fn before_write(idx: u32, off: u32) {
    let s = bsave();
    if s.active && s.t0.get(idx as usize) {
        flush_unit(s, idx, off as u64 / UNIT);
    }
}

#[cold]
fn flush_unit(s: &mut BSave, idx: u32, u: u64) {
    let unwalked = s.pending.get(idx as usize) || s.walking.iter().any(|&(w, next)| w == idx && u >= next);
    if !unwalked || !s.flushed.insert((idx, u)) {
        return;
    }
    s.parts.extend_from_slice(&idx.to_le_bytes());
    let at = s.parts.len();
    s.parts.extend_from_slice(&[0; 4]);
    if put_unit(&mut s.parts, idx, u * UNIT, (u + 1) * UNIT) == 0 {
        // tranche vide à T0 : rien à écrire
        s.parts.truncate(at - 4);
        return;
    }
    let len = (s.parts.len() - at - 4) as u32;
    s.parts[at..at + 4].copy_from_slice(&len.to_le_bytes());
}

/// Octets de morceaux vidés pas encore repris.
pub(crate) fn parts_len() -> usize {
    bsave().parts.len()
}

/// Morceaux vidés depuis la dernière reprise (voir le module pour le format).
pub(crate) fn take_parts() -> Vec<u8> {
    core::mem::take(&mut bsave().parts)
}

/// Pendant une save, un bitset supprimé garde sa case : vrai si différé.
pub(crate) fn defer(idx: u32) -> bool {
    if !is_saving() {
        return false;
    }
    bsave().deferred.push(idx);
    true
}

/// Après la save : libère les bitsets différés (`budget` : 1 par bitset). Rend le reste.
pub(crate) fn drain_step(mut budget: u32) -> u32 {
    debug_assert!(!is_saving());
    let s = bsave();
    while budget > 0
        && let Some(idx) = s.deferred.pop()
    {
        super::free(idx);
        budget -= 1;
    }
    if s.deferred.is_empty() {
        s.deferred = Vec::new();
    }
    budget
}

pub(crate) fn deferred_empty() -> bool {
    bsave().deferred.is_empty()
}

/// Sérialiseur en cours d'un bitset : prochaine tranche à écrire.
pub(crate) struct BSer {
    idx: u32,
    next: u64,
    started: bool,
}

pub(crate) fn ser_begin(idx: u32) -> BSer {
    BSer { idx, next: 0, started: false }
}

impl BSer {
    pub(crate) fn idx(&self) -> u32 {
        self.idx
    }

    /// Des tranches entières jusqu'à épuiser `budget` (1 par tranche + 1 par offset
    /// écrit). Vrai à la fin (`varint 0` écrit).
    pub(crate) fn step(&mut self, out: &mut Vec<u8>, budget: &mut u32) -> bool {
        let s = bsave();
        if !self.started {
            self.started = true;
            s.pending.clear(self.idx as usize);
        }
        let b = super::get(self.idx);
        while *budget > 0 {
            // première tranche non vide à partir de `next`
            let mut first = None;
            b.scan(self.next * UNIT, END, |o| {
                first = Some(o as u64 / UNIT);
                false
            });
            let Some(u) = first else {
                self.next = END / UNIT;
                break;
            };
            let k = if s.flushed.contains(&(self.idx, u)) { 0 } else { put_unit(out, self.idx, u * UNIT, (u + 1) * UNIT) };
            *budget = budget.saturating_sub(1 + k as u32);
            self.next = u + 1;
        }
        // aucune écriture ne passe pendant la tranche : la position suffit à sa fin
        s.walking.retain(|&(w, _)| w != self.idx);
        if self.next < END / UNIT {
            s.walking.push((self.idx, self.next));
            return false;
        }
        out.push(0);
        true
    }
}
