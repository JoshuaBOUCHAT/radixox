//! Save des List sans copie (SAVE_DESIGN.md « Conteneurs nœud par nœud ») : la règle des
//! nœuds d'oxidart, bloc par bloc, en gardant l'ordre T0.
//!
//! - **bits intacts** par bloc et par en-tête, présents à T0, ni vidés ni parcourus.
//! - **vidage d'un bloc** (`block_mut`, `free_block`) : ses valeurs T0 partent dans
//!   `parts`, étiquetées par le numéro du bloc ; `flushed` garde son successeur T0 (son
//!   `next`, encore T0 puisqu'il était intact), son nombre de valeurs et les deux sommes
//!   de son condensé. Le bloc peut ensuite changer, être libéré, sa case réutilisée.
//! - **vidage d'un en-tête** (`list_mut`, `free_list`) : seul son premier bloc T0 compte,
//!   gardé dans `heads`.
//! - **parcours** ([`LSer`]) : la **chaîne T0**, quoi que la List soit devenue : premier
//!   bloc T0, puis le `next` d'un bloc intact ou celui noté au vidage. Un bloc intact écrit
//!   ses valeurs (un morceau), un bloc vidé un **trou** `(bloc, nombre, sommes)` que le
//!   chargeur remplit avec son morceau des correctifs : l'ordre T0 est exact. Position =
//!   prochain bloc T0, rien d'autre. Les morceaux sont reconnus par leur bloc (unique dans
//!   une save) : pas de liaison à une clé ; ceux d'une List qui n'est pas écrite (expirée
//!   à T0) n'ont pas de trou et sont ignorés.
//! - **condensé** (v9) : `K × Σ h(valeur) · (2·rang + 1)` (mod 2⁶⁴, `K` impair tiré de la
//!   clé), plus un terme de présence. Linéaire dans le rang : un bloc vidé de rang de
//!   départ `r` compte `A + 2·r·S` avec `A = Σ h_j·(2j + 1)`, `S = Σ h_j`, connus au vidage ;
//!   le parcours l'ajoute au trou. Le rang compte : l'ordre est vérifié.
//! - Une List supprimée pendant la save garde ses blocs jusqu'à la fin (liste différée,
//!   rendue par tranches ensuite) ; la libération par tranches (`lazy`) est gelée.
//!
//! **Bloc à grosse valeur** (au-delà de `COW_INLINE_MAX`) : ses valeurs ne sont pas
//! recopiées dans `parts` mais clonées (rc + 1) dans `big` ; l'appelant les garde en une
//! entrée de la pile des grosses valeurs, écrite en un seul morceau (SAVE_DESIGN.md,
//! « Pile des grosses valeurs »).
//!
//! Format (v9) : `varint t` répétés ; `t = 0` fin ; `t = 1` trou : `varint bloc | varint
//! nombre | u64 LE A | u64 LE S` ; `t ≥ 2` : `t − 1` valeurs `bytes`. `parts` : `u32 LE
//! bloc | u32 LE longueur | varint k | k bytes`.

#[allow(unused_imports)]
use crate::prelude::*;
use alloc::collections::BTreeMap;

use radixox_lib::save_barrier::BitSet;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::varint::{put_bytes, put_varint};

use super::{List, block, is_end};
use crate::digest;

/// Ce que la save garde d'un bloc vidé.
#[derive(Clone, Copy)]
struct Flushed {
    next: u32,
    count: u32,
    a: u64,
    s: u64,
}

#[derive(Default)]
struct LSave {
    active: bool,
    blocks: BitSet,
    headers: BitSet,
    /// Premier bloc T0 des en-têtes vidés.
    heads: BTreeMap<u32, u32>,
    flushed: BTreeMap<u32, Flushed>,
    parts: Vec<u8>,
    /// Blocs à grosse valeur vidés : `(bloc, valeurs clonées dans l'ordre)`.
    big: Vec<(u32, Vec<SharedByte>)>,
    /// List supprimées pendant la save (blocs intacts pour la vue T0).
    deferred: Vec<List>,
}

static mut LSAVE: Option<LSave> = None;

#[inline(always)]
fn lsave() -> &'static mut LSave {
    #[allow(static_mut_refs)]
    unsafe {
        match LSAVE.as_mut() {
            Some(s) => s,
            None => init_lsave(),
        }
    }
}

#[cold]
#[inline(never)]
fn init_lsave() -> &'static mut LSave {
    #[allow(static_mut_refs)]
    unsafe {
        LSAVE.insert(LSave::default())
    }
}

/// Une save est en cours (côté List).
#[inline]
pub(crate) fn is_saving() -> bool {
    lsave().active
}

/// Début de save : bits intacts des en-têtes et des blocs.
pub(crate) fn begin() {
    let s = lsave();
    assert!(!s.active, "save des List déjà en cours");
    crate::value::list_slab_occupancy(s.headers.words_mut());
    super::slab_occupancy(s.blocks.words_mut());
    s.parts.clear();
    s.big.clear();
    s.active = true;
}

/// Fin de save (normale ou abandon) : les List différées restent, pour [`drain_step`].
pub(crate) fn end() {
    let s = lsave();
    s.active = false;
    s.blocks = BitSet::default();
    s.headers = BitSet::default();
    s.heads = BTreeMap::new();
    s.flushed = BTreeMap::new();
    s.parts = Vec::new();
    s.big = Vec::new();
}

/// Terme d'une valeur, sans son rang.
#[inline]
pub(crate) fn item_hash(v: &[u8]) -> u64 {
    let mut h = crc32fast::Hasher::new();
    digest::part(&mut h, v);
    h.finalize() as u64
}

/// Avant d'écrire ou de libérer le bloc `i` : vidé s'il est intact.
#[inline(always)]
pub(crate) fn before_block_write(i: u32) {
    let s = lsave();
    if s.active && s.blocks.get(i as usize) {
        flush_block(s, i);
    }
}

#[cold]
fn flush_block(s: &mut LSave, i: u32) {
    s.blocks.clear(i as usize);
    let b = block(i);
    let (mut count, mut a, mut sum) = (0u32, 0u64, 0u64);
    for v in b.values() {
        let h = item_hash(v);
        a = a.wrapping_add(h.wrapping_mul(2 * count as u64 + 1));
        sum = sum.wrapping_add(h);
        count += 1;
    }
    if b.values().any(|v| v.len() > crate::save::COW_INLINE_MAX) {
        // un seul morceau par bloc : toutes ses valeurs, clonées
        s.big.push((i, b.values().cloned().collect()));
    } else {
        s.parts.extend_from_slice(&i.to_le_bytes());
        let at = s.parts.len();
        s.parts.extend_from_slice(&[0; 4]);
        put_varint(&mut s.parts, b.live() as u64);
        for v in b.values() {
            put_bytes(&mut s.parts, v);
        }
        let len = (s.parts.len() - at - 4) as u32;
        s.parts[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
    s.flushed.insert(i, Flushed { next: b.next_block(), count, a, s: sum });
}

/// Avant de modifier ou de libérer l'en-tête `idx` : son premier bloc T0 est gardé.
#[inline]
pub(crate) fn before_header_write(idx: u32) {
    let s = lsave();
    if s.active && s.headers.get(idx as usize) {
        s.headers.clear(idx as usize);
        s.heads.insert(idx, crate::value::list_ref(idx).first_block());
    }
}

/// Octets de morceaux vidés pas encore repris.
pub(crate) fn parts_len() -> usize {
    lsave().parts.len()
}

/// Morceaux vidés depuis la dernière reprise (voir le module pour le format).
pub(crate) fn take_parts() -> Vec<u8> {
    core::mem::take(&mut lsave().parts)
}

/// Blocs à grosse valeur vidés en attente.
pub(crate) fn big_len() -> usize {
    lsave().big.len()
}

/// Blocs à grosse valeur vidés depuis la dernière reprise.
pub(crate) fn take_big() -> Vec<(u32, Vec<SharedByte>)> {
    core::mem::take(&mut lsave().big)
}

/// Pendant une save, une List supprimée garde ses blocs jusqu'à la fin : `None` si
/// différée.
#[inline]
pub(crate) fn defer_list(l: List) -> Option<List> {
    if !is_saving() {
        return Some(l);
    }
    lsave().deferred.push(l);
    None
}

/// Après la save : les List différées partent à la libération (par tranches au-delà de
/// `lazy::LAZY_MIN`). `budget` : 1 par List. Rend le budget restant.
pub(crate) fn drain_step(mut budget: u32) -> u32 {
    debug_assert!(!is_saving());
    let s = lsave();
    while budget > 0
        && let Some(l) = s.deferred.pop()
    {
        super::lazy::release(l);
        budget -= 1;
    }
    if s.deferred.is_empty() {
        s.deferred = Vec::new();
    }
    budget
}

pub(crate) fn deferred_empty() -> bool {
    lsave().deferred.is_empty()
}

/// Facteur du condensé d'une List : impair, tiré de la clé et de l'échéance.
pub(crate) fn key_factor(key: &[u8], exp: Option<u64>) -> u64 {
    digest::prefix(key, crate::save::format::T_LIST, exp).finalize() as u64 | 1
}

/// Sérialiseur en cours d'une List : prochain bloc de la chaîne T0, rang, somme.
pub(crate) struct LSer {
    idx: u32,
    at: Option<u32>,
    rank: u64,
    sum: u64,
    key: Vec<u8>,
    exp: Option<u64>,
}

pub(crate) fn ser_begin(idx: u32, key: &[u8], exp: Option<u64>) -> LSer {
    LSer { idx, at: None, rank: 0, sum: 0, key: key.to_vec(), exp }
}

impl LSer {
    /// Des blocs entiers jusqu'à épuiser `budget` (1 par bloc + 1 par valeur écrite). Vrai
    /// à la fin (fin écrite, termes du condensé ajoutés à `d`).
    pub(crate) fn step(&mut self, out: &mut Vec<u8>, budget: &mut u32, d: &mut digest::Digest) -> bool {
        let s = lsave();
        let mut at = match self.at {
            Some(at) => at,
            None => {
                if s.headers.get(self.idx as usize) {
                    s.headers.clear(self.idx as usize);
                    crate::value::list_ref(self.idx).first_block()
                } else {
                    *s.heads.get(&self.idx).expect("premier bloc T0 d'une List vidée")
                }
            }
        };
        while *budget > 0 && !is_end(at) {
            let next = if s.blocks.get(at as usize) {
                s.blocks.clear(at as usize);
                let b = block(at);
                put_varint(out, b.live() as u64 + 1);
                for v in b.values() {
                    put_bytes(out, v);
                    self.sum = self.sum.wrapping_add(item_hash(v).wrapping_mul(2 * self.rank + 1));
                    self.rank += 1;
                }
                *budget = budget.saturating_sub(1 + b.live());
                b.next_block()
            } else {
                let f = *s.flushed.get(&at).expect("bloc T0 ni intact ni vidé");
                put_varint(out, 1);
                put_varint(out, at as u64);
                put_varint(out, f.count as u64);
                out.extend_from_slice(&f.a.to_le_bytes());
                out.extend_from_slice(&f.s.to_le_bytes());
                self.sum = self.sum.wrapping_add(f.a).wrapping_add((2 * self.rank).wrapping_mul(f.s));
                self.rank += f.count as u64;
                *budget -= 1;
                f.next
            };
            if !is_end(next) {
                super::prefetch(next);
            }
            at = next;
        }
        self.at = Some(at);
        if !is_end(at) {
            return false;
        }
        out.push(0);
        d.add_raw(self.sum.wrapping_mul(key_factor(&self.key, self.exp)));
        d.add(digest::presence_term(&self.key, crate::save::format::T_LIST, self.exp));
        true
    }
}
