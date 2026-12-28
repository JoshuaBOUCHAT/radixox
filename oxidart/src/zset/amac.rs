//! Chaînes AMAC du ZSet (ANALYSE_ART_UNIFIE.md §13.6), phase 1 bis de
//! `OxidArt::amac_fields` : préchargement seul, rien n'est gardé (l'exécution refait ses
//! descentes, cache chaud ; une mutation plus tôt dans la fenêtre est vue par la
//! redescente). Une étape ne lit que ce que l'étape précédente a préchargé.
//!
//! ```text
//! en-tête (slab des ZSet) ─┬─ petite forme : lignes du bloc
//!                          └─ grande : index (répertoires → seau) → case de la poignée
//!                             → octets du membre → [ancien score] → B+tree jusqu'à la feuille
//! ```
//! Membre absent : la descente du B+tree part de `(score, membre)` pour un ZADD, rien sinon.

#[allow(unused_imports)]
use crate::prelude::*;
use core::cmp::Ordering;

use radixox_lib::handle;
use radixox_lib::prefetch::prefetch_l1;

use super::btree::{self, BTree};
use super::index::{self, Index};
use super::large::{member, member_hash, score_of};
use super::{ZSet, encode_score};
use crate::prefetch_batch::{FieldStep, RANK_AHEAD, ZProbe, ZTouch};
use crate::value::zset_ref;

/// Registres d'une voie, d'un pas à l'autre.
pub(crate) struct Lane<'a> {
    /// Nœud courant (en-tête, index ou B+tree).
    pub idx: &'a mut u32,
    /// Hash du membre, ou score encodé de la borne ([`score_start`]).
    pub fh: &'a mut u64,
    /// Idx de l'en-tête, ou drapeaux ([`score_start`]).
    pub zidx: &'a mut u32,
    /// Score de la descente du B+tree, ou plage de rangs ([`rank_window`]).
    pub zscore: &'a mut u64,
}

/// Un pas de la chaîne de la voie.
#[inline]
pub(crate) fn step(
    s: FieldStep,
    field: &[u8],
    zp: ZProbe,
    lane: Lane<'_>,
    t: &mut ZTouch,
) -> FieldStep {
    let Lane { idx, fh, zidx, zscore } = lane;
    match s {
        FieldStep::ZHead => match zset_ref(*idx) {
            ZSet::Small(z) => {
                let (p, size) = (z.0 as *const u8, z.block_bytes());
                for off in (0..size.min(256)).step_by(64) {
                    prefetch_l1(unsafe { p.add(off) });
                }
                FieldStep::Done
            }
            ZSet::Large(z) => {
                if let ZProbe::Rank { start, stop, rev } = zp {
                    return rank_start(z.tree, start, stop, rev, idx, zscore);
                }
                if let ZProbe::Score { s, after_equal, rev, offset, cnt } = zp {
                    return score_start(z.tree, s, after_equal, rev, offset, cnt, Lane { idx, fh, zidx, zscore });
                }
                *zidx = *idx;
                *fh = member_hash(field);
                let root = z.index.root();
                if z.index.is_empty() {
                    return absent(field, zp, *zidx, idx, zscore);
                }
                index::prefetch(root);
                *idx = root;
                FieldStep::ZIdx { level: 0 }
            }
        },
        FieldStep::ZIdx { level } => {
            if let Some(next) = Index::probe_step(*idx, *fh, level as usize) {
                index::prefetch(next);
                *idx = next;
                return FieldStep::ZIdx { level: level + 1 };
            }
            match Index::candidate(*idx, Index::fingerprint(*fh), 0) {
                Some((i, h)) => {
                    handle::prefetch_slot(h);
                    FieldStep::ZSlot { i: i as u8 }
                }
                None => absent(field, zp, *zidx, idx, zscore),
            }
        }
        FieldStep::ZSlot { i } => {
            let (_, h) = Index::candidate(*idx, Index::fingerprint(*fh), i as usize).expect("candidat");
            handle::prefetch_obj(h);
            FieldStep::ZObj { i }
        }
        FieldStep::ZObj { i } => {
            let f = Index::fingerprint(*fh);
            let (_, h) = Index::candidate(*idx, f, i as usize).expect("candidat");
            if member(h) == field {
                return match zp {
                    ZProbe::Index | ZProbe::Rank { .. } | ZProbe::Score { .. } | ZProbe::AddNx(_) => FieldStep::Done,
                    // même score : l'arbre ne bouge pas (`upsert` rend `Unchanged`)
                    ZProbe::Add(f) | ZProbe::AddXx(f) if encode_score(f) == score_of(h) => FieldStep::Done,
                    ZProbe::Tree | ZProbe::Add(_) | ZProbe::AddXx(_) => {
                        t.0[0] = ZTouch::PENDING;
                        tree(field, score_of(h), *zidx, idx, zscore)
                    }
                };
            }
            match Index::candidate(*idx, f, i as usize + 1) {
                Some((j, h)) => {
                    handle::prefetch_slot(h);
                    FieldStep::ZSlot { i: j as u8 }
                }
                None => absent(field, zp, *zidx, idx, zscore),
            }
        }
        FieldStep::ZTree { left } => {
            let (lt, le) = BTree::sep_score_counts(*idx, *zscore);
            if lt != le {
                btree::prefetch_sep_h(*idx, lt, le);
                return FieldStep::ZTieSep { left, lo: lt as u8, hi: le as u8 };
            }
            *idx = BTree::child_pf(*idx, lt, left == 1);
            after_child(left, field, zp, idx, *zidx, zscore, t)
        }
        FieldStep::ZTieLeaf => {
            let (lt, le) = BTree::leaf_score_counts(*idx, *zscore);
            if lt == le { FieldStep::Done } else { tie_start(*idx, true, lt, le, 0) }
        }
        FieldStep::ZTieSep { left, lo, hi } => tie_start(*idx, false, lo as usize, hi as usize, left),
        FieldStep::ZTieSlot { left, lo, hi } => {
            let mut piv = [0; btree::TIE_K];
            let k = btree::tie_pivots(lo as usize, hi as usize, &mut piv);
            for &j in &piv[..k] {
                handle::prefetch_obj(BTree::tie_handle(*idx, left == 0, j));
            }
            FieldStep::ZTieCmp { left, lo, hi }
        }
        FieldStep::ZTieCmp { left, lo, hi } => {
            let leaf = left == 0;
            let mut piv = [0; btree::TIE_K];
            let k = btree::tie_pivots(lo as usize, hi as usize, &mut piv);
            // même prédicat que `btree::search` : interne `upper`, feuille d'insertion non
            let pred = |j: usize| {
                let o = field.cmp(member(BTree::tie_handle(*idx, leaf, j)));
                if leaf { o == Ordering::Greater } else { o != Ordering::Less }
            };
            match btree::tie_narrow(lo as usize, hi as usize, &piv[..k], pred) {
                Err((a, b)) => tie_start(*idx, leaf, a, b, left),
                Ok(_) if leaf => FieldStep::Done,
                Ok(ci) => {
                    *idx = BTree::child_pf(*idx, ci, left == 1);
                    after_child(left, field, zp, idx, *zidx, zscore, t)
                }
            }
        }
        FieldStep::ZScore { left } => {
            let o = if *zidx & AFTER_EQUAL != 0 { Ordering::Greater } else { Ordering::Less };
            *idx = BTree::child_toward(*idx, *fh, left == 1, |_| o);
            if left > 1 { FieldStep::ZScore { left: left - 1 } } else { FieldStep::ZScoreLeaf }
        }
        // feuille déjà en cache : ses cases tout de suite
        FieldStep::ZScoreLeaf => match score_leaf(*idx, *fh, *zidx, zscore) {
            FieldStep::ZLeaf => leaf_slots(*idx, *zscore),
            d => d,
        },
        FieldStep::ZSel { left } => {
            let mut r = (*zscore & 0xFFFF_FFFF) as u32;
            *idx = BTree::child_by_rank(*idx, &mut r);
            *zscore = (*zscore & !0xFFFF_FFFF) | u64::from(r);
            if left == 1 { FieldStep::ZLeaf } else { FieldStep::ZSel { left: left - 1 } }
        }
        FieldStep::ZLeaf => leaf_slots(*idx, *zscore),
        FieldStep::ZBytes => {
            let (lo, hi) = rank_window(BTree::leaf_handles(*idx).len(), *zscore);
            for &h in &BTree::leaf_handles(*idx)[lo..hi] {
                handle::prefetch_obj(h);
            }
            FieldStep::Done
        }
        _ => FieldStep::Done,
    }
}

/// Feuille `l` en cache : cases des poignées de la plage `z` (voir [`rank_window`]).
#[inline]
fn leaf_slots(l: u32, z: u64) -> FieldStep {
    let (lo, hi) = rank_window(BTree::leaf_handles(l).len(), z);
    let hs = &BTree::leaf_handles(l)[lo..hi];
    if hs.is_empty() {
        return FieldStep::Done;
    }
    for &h in hs {
        handle::prefetch_slot(h);
    }
    FieldStep::ZBytes
}

/// `zscore` d'une plage par rang : position (32 bits bas), nombre de membres (16 bits),
/// sens (bit 48).
#[inline]
fn rank_window(n: usize, z: u64) -> (usize, usize) {
    let pos = ((z & 0xFFFF_FFFF) as usize).min(n.saturating_sub(1));
    let cnt = ((z >> 32) & 0xFFFF) as usize;
    if z >> 48 & 1 == 1 { (pos + 1 - cnt.min(pos + 1), pos + 1) } else { (pos, (pos + cnt).min(n)) }
}

/// ZRANGE par rang : premier rang rendu, puis descente par les comptes.
#[inline]
fn rank_start(tree: BTree, start: i64, stop: i64, rev: bool, idx: &mut u32, zscore: &mut u64) -> FieldStep {
    let len = i64::from(tree.len());
    let norm = |i: i64| if i < 0 { (len + i).max(0) } else { i };
    let (a, b) = (norm(start), norm(stop).min(len - 1));
    if tree.is_empty() || a > b || a >= len {
        return FieldStep::Done;
    }
    let first = if rev { len - 1 - a } else { a } as u64;
    let cnt = ((b - a + 1) as u64).min(u64::from(RANK_AHEAD));
    *zscore = first | (cnt << 32) | (u64::from(rev) << 48);
    *idx = tree.root();
    btree::prefetch(*idx);
    match tree.height() {
        0 => FieldStep::ZLeaf,
        h => FieldStep::ZSel { left: h },
    }
}

/// Drapeaux de la chaîne par score, dans `zidx` (l'en-tête n'y sert plus) : bit 0
/// `after_equal`, bit 1 REV, bits 2–7 nombre d'entrées, bits 8–31 offset de LIMIT.
const AFTER_EQUAL: u32 = 1;
const REV: u32 = 2;

/// ZRANGE par score : descente vers la borne de départ (`fh` = son score encodé).
#[inline]
fn score_start(tree: BTree, s: u64, after_equal: bool, rev: bool, offset: u32, cnt: u8, lane: Lane<'_>) -> FieldStep {
    let Lane { idx, fh, zidx, .. } = lane;
    if tree.is_empty() || cnt == 0 {
        return FieldStep::Done;
    }
    *fh = s;
    *zidx = u32::from(after_equal) | u32::from(rev) << 1 | u32::from(cnt.min(RANK_AHEAD as u8)) << 2 | offset.min(0xFF_FFFF) << 8;
    *idx = tree.root();
    if tree.height() == 0 { btree::prefetch(*idx) } else { btree::prefetch_route(*idx) }
    match tree.height() {
        0 => FieldStep::ZScoreLeaf,
        h => FieldStep::ZScore { left: h },
    }
}

/// Feuille de la borne de départ en cache : plage rendue dans cette feuille (`zscore`,
/// comme pour ZRANGE par rang), puis ses cases. Premier rang rendu : `pos + offset`, ou
/// en REV `pos − 1 − offset` (`pos` = premier rang après la borne haute).
#[inline]
fn score_leaf(l: u32, s: u64, flags: u32, zscore: &mut u64) -> FieldStep {
    let (lt, le) = BTree::leaf_score_counts(l, s);
    let pos = if flags & AFTER_EQUAL != 0 { le } else { lt } as u64;
    let (cnt, offset, rev) = (u64::from(flags >> 2 & 0x3F), u64::from(flags >> 8), flags & REV != 0);
    let first = if rev {
        match pos.checked_sub(1 + offset) {
            Some(f) => f,
            None => return FieldStep::Done,
        }
    } else {
        pos + offset
    };
    if first >= BTree::leaf_handles(l).len() as u64 {
        return FieldStep::Done;
    }
    *zscore = first | cnt << 32 | u64::from(rev) << 48;
    FieldStep::ZLeaf
}

/// Membre absent de l'index : un ZADD descend vers sa future place.
#[inline]
fn absent(field: &[u8], zp: ZProbe, zidx: u32, idx: &mut u32, zscore: &mut u64) -> FieldStep {
    match zp {
        ZProbe::Add(f) | ZProbe::AddNx(f) if !f.is_nan() => tree(field, encode_score(f), zidx, idx, zscore),
        _ => FieldStep::Done,
    }
}

/// Ex-aequo `[lo, hi)` du nœud `i` : cases des poignées des pivots préchargées.
#[inline]
fn tie_start(i: u32, leaf: bool, lo: usize, hi: usize, left: u8) -> FieldStep {
    let mut piv = [0; btree::TIE_K];
    let k = btree::tie_pivots(lo, hi, &mut piv);
    for &j in &piv[..k] {
        handle::prefetch_slot(BTree::tie_handle(i, leaf, j));
    }
    FieldStep::ZTieSlot { left, lo: lo as u8, hi: hi as u8 }
}

/// Enfant `*idx` atteint depuis un nœud interne à `left` niveaux des feuilles : niveau
/// suivant, ou fin de la descente sur la feuille.
#[inline]
fn after_child(left: u8, field: &[u8], zp: ZProbe, idx: &mut u32, zidx: u32, zscore: &mut u64, t: &mut ZTouch) -> FieldStep {
    if left > 1 {
        return FieldStep::ZTree { left: left - 1 };
    }
    // `*idx` : la feuille, de l'entrée (descente partie de l'objet) ou de la place
    // d'insertion
    if t.0[0] == ZTouch::PENDING {
        t.0[0] = *idx;
    } else {
        t.0[1] = *idx;
    }
    // ZADD d'un membre présent : sa nouvelle place, après l'ancienne (le retrait puis
    // l'insertion de `update` les lisent toutes les deux)
    match zp {
        ZProbe::Add(f) | ZProbe::AddXx(f) if !f.is_nan() && encode_score(f) != *zscore => tree(field, encode_score(f), zidx, idx, zscore),
        // feuille d'insertion (membre nouveau, ou nouvelle place)
        ZProbe::Add(_) | ZProbe::AddNx(_) | ZProbe::AddXx(_) => FieldStep::ZTieLeaf,
        _ => FieldStep::Done,
    }
}

/// Début de la descente du B+tree vers `(score, membre)`.
#[inline]
fn tree(_field: &[u8], score: u64, zidx: u32, idx: &mut u32, zscore: &mut u64) -> FieldStep {
    let ZSet::Large(z) = zset_ref(zidx) else { return FieldStep::Done };
    if z.tree.is_empty() {
        return FieldStep::Done;
    }
    *zscore = score;
    *idx = z.tree.root();
    if z.tree.height() > 0 {
        btree::prefetch_route(*idx);
    }
    match z.tree.height() {
        0 => FieldStep::Done,
        h => FieldStep::ZTree { left: h },
    }
}
