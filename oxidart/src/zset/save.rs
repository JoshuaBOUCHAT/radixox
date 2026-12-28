//! Save des ZSet sans copie (SAVE_DESIGN.md « Conteneurs nœud par nœud ») : la règle des
//! nœuds d'oxidart et de valart.
//!
//! - **bits intacts** : par en-tête (slab des ZSet) et par feuille du B+tree, présents à T0,
//!   ni vidés ni parcourus. Les nœuds internes et l'index ne sont jamais lus (le
//!   rechargement les reconstruit) : pas de bit pour eux.
//! - **vidage** : avant la première écriture (ou libération) d'une feuille intacte, ses
//!   entrées T0 partent dans `parts`, étiquetées par le ZSet en cours d'écriture (posé par
//!   `zset_mut`, seul point de passage des écritures) ; le bit tombe. L'en-tête intact
//!   d'une petite forme vide ses entrées à sa première écriture ; celui d'une grande forme
//!   n'a rien à vider (le contenu est dans les feuilles).
//! - **parcours** ([`ZSer`]) : feuilles dans l'ordre ; une feuille intacte écrit ses entrées
//!   (un morceau) et son bit tombe. Entre deux tranches il ne garde que la dernière clé
//!   `(score, poignée)` vue et redescend jusqu'à la suivante : une feuille libérée
//!   entre-temps n'est jamais relue. Une entrée ne change de feuille qu'après le vidage des
//!   deux, une feuille neuve n'est jamais intacte : chaque entrée T0 est écrite une fois.
//! - **plages coupées** (`cut_middle`, ZREMRANGE*) : feuilles décrochées sans écriture,
//!   gardées jusqu'après la save ; notées ici, vidées à la fin du parcours de leur ZSet.
//! - **différés** : poignées libérées et ZSet supprimés pendant la save restent jusqu'à la
//!   fin (les clés `(score, poignée)` du parcours restent comparables, les feuilles T0
//!   d'un ZSet supprimé restent lisibles), rendus ensuite par [`drain_step`].
//!
//! Format (v7) : morceaux `varint k | k × (f64 LE score | bytes membre)`, fin `varint 0`.
//! `parts` : `u32 LE ZSet | u32 LE longueur | morceau`.
//!
//! **Gros membres** (au-delà de `COW_INLINE_MAX`, grande forme seulement : la petite les
//! borne à 64 o) : pas recopiés dans `parts`, notés par leur poignée dans `big` (gardée
//! jusqu'à la fin de la save, comme toute poignée libérée pendant) ; l'appelant les garde
//! dans la pile des grosses valeurs (SAVE_DESIGN.md, « Pile des grosses valeurs »).

#[allow(unused_imports)]
use crate::prelude::*;
use core::cmp::Ordering;

use radixox_lib::handle;
use radixox_lib::save_barrier::BitSet;
use radixox_lib::varint::{put_bytes, put_varint};

use super::btree::{self, BTree};
use super::large::member;
use super::{ZSet, decode_score};

#[derive(Default)]
struct ZSave {
    active: bool,
    headers: BitSet,
    /// ZSet présents à T0 dont le parcours n'a pas commencé (liaison par les commandes).
    pending: BitSet,
    leaves: BitSet,
    /// ZSet en cours d'écriture (`zset_mut`) : étiquette des feuilles vidées.
    cur: u32,
    parts: Vec<u8>,
    /// Gros membres vidés : `(ZSet, score encodé, poignée)`.
    big: Vec<(u32, u64, u32)>,
    /// Plages coupées pendant la save : ZSet, sous-arbres décrochés.
    cuts: Vec<(u32, Vec<(u32, u8)>)>,
    /// Poignées libérées pendant la save.
    handles: Vec<u32>,
    /// En-têtes des ZSet supprimés pendant la save (idx de la slab des ZSet).
    zsets: Vec<u32>,
}

static mut ZSAVE: Option<ZSave> = None;

/// Lu à chaque écriture de feuille ou d'en-tête : toujours inliné, init à part.
#[inline(always)]
fn zsave() -> &'static mut ZSave {
    #[allow(static_mut_refs)]
    unsafe {
        match ZSAVE.as_mut() {
            Some(z) => z,
            None => init_zsave(),
        }
    }
}

#[cold]
#[inline(never)]
fn init_zsave() -> &'static mut ZSave {
    #[allow(static_mut_refs)]
    unsafe {
        ZSAVE.insert(ZSave::default())
    }
}

/// Une save est en cours (côté ZSet).
#[inline]
pub(crate) fn is_saving() -> bool {
    zsave().active
}

/// Début de save : bits intacts des en-têtes et des feuilles (deux copies de bitmap).
pub(crate) fn begin() {
    let z = zsave();
    assert!(!z.active, "save des ZSet déjà en cours");
    crate::value::zset_slab_occupancy(z.headers.words_mut());
    crate::value::zset_slab_occupancy(z.pending.words_mut());
    btree::slab_occupancy(z.leaves.words_mut());
    z.parts.clear();
    z.big.clear();
    z.active = true;
}

/// Fin de save (normale ou abandon) : les listes différées restent, pour [`drain_step`].
pub(crate) fn end() {
    let z = zsave();
    z.active = false;
    z.headers = BitSet::default();
    z.pending = BitSet::default();
    z.leaves = BitSet::default();
    z.parts = Vec::new();
    z.big = Vec::new();
    z.cuts = Vec::new();
}

/// Une tranche de ce que la save a différé : poignées, puis ZSet supprimés (rendus à la
/// libération par tranches, `super::lazy`). `budget` : 1 par poignée, 1 par ZSet. Rend le
/// budget restant ; vide quand [`deferred_empty`].
pub(crate) fn drain_step(mut budget: u32) -> u32 {
    debug_assert!(!is_saving());
    let z = zsave();
    while budget > 0
        && let Some(h) = z.handles.pop()
    {
        unsafe { handle::free(h) };
        budget -= 1;
    }
    while budget > 0
        && let Some(idx) = z.zsets.pop()
    {
        crate::value::free_zset(idx);
        budget -= 1;
    }
    if z.handles.is_empty() && z.zsets.is_empty() {
        z.handles = Vec::new();
        z.zsets = Vec::new();
    }
    budget
}

pub(crate) fn deferred_empty() -> bool {
    let z = zsave();
    z.handles.is_empty() && z.zsets.is_empty()
}

/// Octets de morceaux vidés pas encore repris.
pub(crate) fn parts_len() -> usize {
    zsave().parts.len()
}

/// Morceaux vidés depuis la dernière reprise (voir le module pour le format).
pub(crate) fn take_parts() -> Vec<u8> {
    core::mem::take(&mut zsave().parts)
}

/// Gros membres vidés en attente.
pub(crate) fn big_len() -> usize {
    zsave().big.len()
}

/// Gros membres vidés depuis la dernière reprise : `(ZSet, score encodé, poignée)`.
pub(crate) fn take_big() -> Vec<(u32, u64, u32)> {
    core::mem::take(&mut zsave().big)
}

/// Le membre de la poignée `h` est gros : noté par sa poignée, pas recopié.
fn is_big(h: u32) -> bool {
    member(h).len() > crate::save::COW_INLINE_MAX
}

/// Feuille vidée du ZSet `zset` : petits membres en un morceau dans `parts` (rien s'il n'y
/// en a pas), gros notés dans `big`.
fn flush_leaf_entries(parts: &mut Vec<u8>, big: &mut Vec<(u32, u64, u32)>, zset: u32, lf: &btree::Leaf) {
    let small = lf.entries().filter(|&(_, h)| !is_big(h)).count();
    if small > 0 {
        push_part(parts, zset, |out| put_chunk(out, small, lf.entries().filter(|&(_, h)| !is_big(h))));
    }
    big.extend(lf.entries().filter(|&(_, h)| is_big(h)).map(|(s, h)| (zset, s, h)));
}

/// Écrit un morceau de `n` entrées dans `out`.
fn put_chunk(out: &mut Vec<u8>, n: usize, entries: impl Iterator<Item = (u64, u32)>) {
    put_varint(out, n as u64);
    for (s, h) in entries {
        out.extend_from_slice(&decode_score(s).to_le_bytes());
        put_bytes(out, member(h));
    }
}

/// Morceau étiqueté par `zset` dans `parts`.
fn push_part(parts: &mut Vec<u8>, zset: u32, f: impl FnOnce(&mut Vec<u8>)) {
    parts.extend_from_slice(&zset.to_le_bytes());
    let at = parts.len();
    parts.extend_from_slice(&[0; 4]);
    f(parts);
    let len = (parts.len() - at - 4) as u32;
    parts[at..at + 4].copy_from_slice(&len.to_le_bytes());
}

/// Le ZSet `idx` était là à T0 et son parcours n'a pas commencé : une écriture doit le lier
/// à sa clé (encore T0, son nœud oxidart n'ayant été ni parcouru ni vidé).
#[inline]
pub(crate) fn unvisited(idx: u32) -> bool {
    let z = zsave();
    z.active && z.pending.get(idx as usize)
}

/// Avant d'écrire le ZSet `idx` (point de passage `zset_mut`) : il devient l'étiquette des
/// feuilles vidées ; l'en-tête intact d'une petite forme vide ses entrées.
#[inline(always)]
pub(crate) fn before_zset_write(idx: u32) {
    let z = zsave();
    if z.active {
        z.cur = idx;
        if z.headers.get(idx as usize) {
            flush_header(z, idx);
        }
    }
}

#[cold]
fn flush_header(z: &mut ZSave, idx: u32) {
    z.headers.clear(idx as usize);
    if let ZSet::Small(s) = crate::value::zset_ref(idx) {
        push_part(&mut z.parts, idx, |out| {
            put_varint(out, s.len() as u64);
            for (s, m) in s.iter() {
                out.extend_from_slice(&decode_score(s).to_le_bytes());
                put_bytes(out, m);
            }
        });
    }
}

/// Avant d'écrire ou de libérer la feuille `i` : vidée si intacte.
#[inline(always)]
pub(crate) fn before_leaf_write(i: u32) {
    let z = zsave();
    if z.active && z.leaves.get(i as usize) {
        flush_leaf(z, i);
    }
}

#[cold]
fn flush_leaf(z: &mut ZSave, i: u32) {
    z.leaves.clear(i as usize);
    let lf = btree::leaf_ref(i);
    flush_leaf_entries(&mut z.parts, &mut z.big, z.cur, lf);
}

/// Plage coupée du ZSet `zset` (sous-arbres décrochés, gardés jusqu'après la save) : ses
/// feuilles intactes seront vidées à la fin du parcours du ZSet.
pub(crate) fn note_cut(zset: u32, stack: &[(u32, u8)]) {
    let z = zsave();
    if z.active {
        z.cuts.push((zset, stack.to_vec()));
    }
}

/// Libère une poignée, ou la diffère pendant une save.
#[inline]
pub(crate) fn free_handle(h: u32) {
    if is_saving() {
        zsave().handles.push(h);
    } else {
        unsafe { handle::free(h) };
    }
}

/// Pendant une save, un ZSet supprimé garde tout jusqu'à la fin : vrai si différé.
#[inline]
pub(crate) fn defer_zset(idx: u32) -> bool {
    if !is_saving() {
        return false;
    }
    zsave().zsets.push(idx);
    true
}

/// Sérialiseur en cours d'un ZSet : la dernière clé vue dans l'ordre, rien d'autre.
pub(crate) struct ZSer {
    idx: u32,
    started: bool,
    last: Option<(u64, u32)>,
}

/// Clé `a` comparée à l'entrée `b` dans l'ordre du ZSet (poignées lisibles : différées).
fn cmp_key(a: (u64, u32), b: (u64, u32)) -> Ordering {
    a.0.cmp(&b.0).then_with(|| if a.1 == b.1 { Ordering::Equal } else { member(a.1).cmp(member(b.1)) })
}

/// Sérialiseur du ZSet `idx` (rien d'écrit : tout se fait par [`ZSer::step`]).
pub(crate) fn ser_begin(idx: u32) -> ZSer {
    ZSer { idx, started: false, last: None }
}

impl ZSer {
    pub(crate) fn idx(&self) -> u32 {
        self.idx
    }

    /// Des feuilles entières jusqu'à épuiser `budget` (1 par feuille + 1 par entrée
    /// écrite) ; vrai à la fin (`varint 0` écrit, feuilles des plages coupées vidées dans
    /// `parts`).
    pub(crate) fn step(&mut self, out: &mut Vec<u8>, budget: &mut u32) -> bool {
        if !self.started {
            self.started = true;
            // en-tête : seule une petite forme y a ses entrées
            let z = zsave();
            z.pending.clear(self.idx as usize);
            let intact = z.headers.get(self.idx as usize);
            z.headers.clear(self.idx as usize);
            if let ZSet::Small(s) = crate::value::zset_ref(self.idx) {
                if intact && !s.is_empty() {
                    put_varint(out, s.len() as u64);
                    for (s, m) in s.iter() {
                        out.extend_from_slice(&decode_score(s).to_le_bytes());
                        put_bytes(out, m);
                    }
                    *budget = budget.saturating_sub(s.len() as u32);
                }
                out.push(0);
                // T0 grand, devenu petit : ses feuilles ont été vidées en partant
                flush_cuts(self.idx);
                return true;
            }
        }
        let tree: BTree = match crate::value::zset_ref(self.idx) {
            ZSet::Large(l) => l.tree,
            // redevenu petit entre deux tranches : ses feuilles T0 ont été vidées en partant
            ZSet::Small(_) => BTree::new(),
        };
        let mut at = match self.last {
            None => tree.first(),
            // première entrée strictement après la dernière vue
            Some(k) => {
                tree.lower_bound(|s, h| match cmp_key(k, (s, h)) {
                    Ordering::Equal => Ordering::Greater,
                    o => o,
                })
                .1
            }
        }
        .map(|c| c.leaf);
        let z = zsave();
        while *budget > 0
            && let Some(l) = at
        {
            let lf = btree::leaf_ref(l);
            let n = lf.len();
            if z.leaves.get(l as usize) {
                z.leaves.clear(l as usize);
                put_chunk(out, n, lf.entries());
                *budget = budget.saturating_sub(1 + n as u32);
            } else {
                *budget -= 1;
            }
            self.last = lf.entries().last().or(self.last);
            let next = lf.next_leaf();
            at = (next != u32::MAX).then_some(next);
            if let Some(next) = at {
                btree::prefetch(next);
            }
        }
        if at.is_some() {
            return false;
        }
        out.push(0);
        flush_cuts(self.idx);
        true
    }
}

/// Fin du parcours du ZSet `idx` : les feuilles intactes de ses plages coupées (décrochées
/// avant d'être parcourues) sont vidées dans `parts`.
fn flush_cuts(idx: u32) {
    let z = zsave();
    let mut i = 0;
    while i < z.cuts.len() {
        if z.cuts[i].0 != idx {
            i += 1;
            continue;
        }
        let (_, stack) = z.cuts.swap_remove(i);
        let (leaves, parts, big) = (&mut z.leaves, &mut z.parts, &mut z.big);
        btree::subtree_leaves(&stack, |l| {
            if leaves.get(l as usize) {
                leaves.clear(l as usize);
                flush_leaf_entries(parts, big, idx, btree::leaf_ref(l));
            }
        });
    }
}
