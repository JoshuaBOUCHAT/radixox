//! Save de valart sans copie (SAVE_DESIGN.md « Conteneurs nœud par nœud ») : même règle
//! que les nœuds d'oxidart.
//!
//! - **bit intact** par nœud du slab (présent à T0, ni vidé ni parcouru) et par seau de
//!   collision ;
//! - **vidage** : avant la première modification (ou libération) d'un nœud intact, ses
//!   entrées T0 sont écrites dans [`ValSave::parts`], étiquetées par la racine de leur
//!   conteneur ; le bit tombe. Plus d'images : ce qui sort d'un nœud est détruit tout de
//!   suite (il a été écrit avant) ;
//! - **parcours** d'un conteneur ([`ValSer`]) : DFS préfixe des nœuds dans l'ordre des
//!   radix ; un nœud intact écrit ses entrées (un morceau) et son bit tombe. Entre deux
//!   appels il ne garde que le chemin de radix du dernier nœud entré et redescend de la
//!   racine : un nœud libéré entre-temps n'est jamais relu. Une entrée ne change de nœud
//!   qu'après le vidage des deux nœuds, et un nœud neuf n'est jamais intact : chaque
//!   entrée T0 est écrite une fois, par le parcours ou par un vidage.
//!
//! Format d'un conteneur (racine stable pendant la save : les conteneurs supprimés ne
//! sont détruits qu'après) : morceaux `varint k | k entrées`, fin `varint 0` ; entrée =
//! `bytes champ | bytes valeur` (Hash) ou `bytes membre` (Set).
//!
//! `parts` : `u32 LE racine | u8 sorte (0 Hash, 1 Set) | varint k | k entrées`, à reprendre
//! par l'appelant ([`ValTrees::save_take_parts`]), qui connaît la clé T0 de la racine.
//!
//! **Grosses entrées** (valeur de Hash, membre de Set au-delà de [`SAVE_BIG_MIN`]) : pas
//! recopiées dans `parts` mais clonées (rc + 1) dans [`ValSave::big`]
//! ([`ValTrees::save_take_big`]) ; l'appelant les garde dans la pile des grosses valeurs
//! de sa save (SAVE_DESIGN.md, « Pile des grosses valeurs »).

#[allow(unused_imports)]
use crate::prelude::*;

use radixox_lib::save_barrier::BitSet;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::varint::{put_bytes, put_varint};

use crate::common::{DISPATCH_LEVELS, Slot};
use crate::hash::HashNode;
use crate::overflow::NO_CHILD;
use crate::set::SetNode;
use crate::{NodeType, ValNode, ValTrees, prefetch_slot};

/// Au-delà, une valeur de Hash ou un membre de Set vidé est cloné, pas recopié (seuil des
/// chaînes du pool, comme les chaînes d'oxidart).
pub const SAVE_BIG_MIN: usize = SharedByte::POOL_MAX_LEN;

/// Grosse entrée vidée : champ et valeur clonée (Hash), ou membre cloné (Set, `val`
/// vide).
pub struct BigPart {
    pub root: u32,
    pub kind: u8,
    pub field: SharedByte,
    pub val: Option<SharedByte>,
}

/// Sorte d'un morceau dans `parts`.
pub const PART_HASH: u8 = 0;
pub const PART_SET: u8 = 1;

#[derive(Default)]
pub(crate) struct ValSave {
    pub(crate) active: bool,
    /// Nœuds présents à T0, ni vidés ni parcourus.
    intact: BitSet,
    /// Seaux de collision présents à T0 (Hash, Set), ni vidés ni parcourus.
    hb_intact: BitSet,
    sb_intact: BitSet,
    /// Morceaux vidés, à reprendre par l'appelant.
    pub(crate) parts: Vec<u8>,
    /// Grosses entrées vidées, clonées, à reprendre par l'appelant.
    pub(crate) big: Vec<BigPart>,
}

/// Ce que le parcours et le vidage lisent d'un nœud, Hash ou Set.
pub(crate) trait WalkNode {
    const KIND: u8;
    fn of(v: &ValNode) -> &Self;
    fn n(&self) -> usize;
    fn slot_at(&self, n: usize) -> Slot;
    fn radix_of(&self, s: Slot) -> u8;
    fn child(&self, s: Slot) -> u32;
    fn up(&self) -> u32;
    fn put_entry(&self, s: Slot, out: &mut Vec<u8>);
    /// Grosse entrée (clonée, pas recopiée) : `Some` avec le champ et la valeur clonés.
    fn big_entry(&self, s: Slot) -> Option<(SharedByte, Option<SharedByte>)>;
}

impl WalkNode for HashNode {
    const KIND: u8 = PART_HASH;
    #[inline]
    fn of(v: &ValNode) -> &Self {
        unsafe { &v.hash }
    }
    fn n(&self) -> usize {
        self.len()
    }
    fn slot_at(&self, n: usize) -> Slot {
        HashNode::slot_at(self, n)
    }
    fn radix_of(&self, s: Slot) -> u8 {
        HashNode::radix_of(self, s)
    }
    fn child(&self, s: Slot) -> u32 {
        HashNode::child(self, s)
    }
    fn up(&self) -> u32 {
        self.parent_or_card()
    }
    fn put_entry(&self, s: Slot, out: &mut Vec<u8>) {
        put_bytes(out, self.key(s));
        put_bytes(out, self.val(s));
    }
    fn big_entry(&self, s: Slot) -> Option<(SharedByte, Option<SharedByte>)> {
        (self.val(s).len() > SAVE_BIG_MIN).then(|| (self.key(s).clone(), Some(self.val(s).clone())))
    }
}

impl WalkNode for SetNode {
    const KIND: u8 = PART_SET;
    #[inline]
    fn of(v: &ValNode) -> &Self {
        unsafe { &v.set }
    }
    fn n(&self) -> usize {
        self.len()
    }
    fn slot_at(&self, n: usize) -> Slot {
        SetNode::slot_at(self, n)
    }
    fn radix_of(&self, s: Slot) -> u8 {
        SetNode::radix_of(self, s)
    }
    fn child(&self, s: Slot) -> u32 {
        SetNode::child(self, s)
    }
    fn up(&self) -> u32 {
        self.parent_or_card()
    }
    fn put_entry(&self, s: Slot, out: &mut Vec<u8>) {
        put_bytes(out, self.key(s));
    }
    fn big_entry(&self, s: Slot) -> Option<(SharedByte, Option<SharedByte>)> {
        (self.key(s).len() > SAVE_BIG_MIN).then(|| (self.key(s).clone(), None))
    }
}

/// Entrées d'un nœud en un morceau (`varint k | entrées`) ; rien s'il est vide. Toutes
/// recopiées (parcours : le flux principal).
fn put_node<N: WalkNode>(node: &N, out: &mut Vec<u8>) -> usize {
    let n = node.n();
    if n > 0 {
        put_varint(out, n as u64);
        for i in 0..n {
            node.put_entry(node.slot_at(i), out);
        }
    }
    n
}

fn put_hash_bucket(b: &[(SharedByte, SharedByte)], out: &mut Vec<u8>) {
    if !b.is_empty() {
        put_varint(out, b.len() as u64);
        for (k, v) in b {
            put_bytes(out, k);
            put_bytes(out, v);
        }
    }
}

fn put_set_bucket(b: &[SharedByte], out: &mut Vec<u8>) {
    if !b.is_empty() {
        put_varint(out, b.len() as u64);
        for m in b {
            put_bytes(out, m);
        }
    }
}

/// Entrées vidées de la racine `root` : les petites en un morceau étiqueté dans `parts`
/// (rien si aucune), les grosses clonées dans `big`. `entries` : `(champ, valeur)`
/// (valeur vide pour un Set).
fn flush_entries<'a>(
    parts: &mut Vec<u8>,
    big: &mut Vec<BigPart>,
    root: u32,
    kind: u8,
    entries: impl Iterator<Item = (&'a SharedByte, Option<&'a SharedByte>)> + Clone,
) {
    let is_big = |e: &(&SharedByte, Option<&SharedByte>)| match e.1 {
        Some(v) => v.len() > SAVE_BIG_MIN,
        None => e.0.len() > SAVE_BIG_MIN,
    };
    let small = entries.clone().filter(|e| !is_big(e)).count();
    if small > 0 {
        parts.extend_from_slice(&root.to_le_bytes());
        parts.push(kind);
        put_varint(parts, small as u64);
        for (k, v) in entries.clone().filter(|e| !is_big(e)) {
            put_bytes(parts, k);
            if let Some(v) = v {
                put_bytes(parts, v);
            }
        }
    }
    for (k, v) in entries.filter(is_big) {
        big.push(BigPart { root, kind, field: k.clone(), val: v.cloned() });
    }
}

/// Plus petit radix ≥ `from` d'un enfant du nœud, et l'enfant.
fn next_child<N: WalkNode>(node: &N, from: u16) -> Option<(u8, u32)> {
    let mut best: Option<(u8, u32)> = None;
    for i in 0..node.n() {
        let s = node.slot_at(i);
        let r = node.radix_of(s);
        if (r as u16) < from || best.is_some_and(|(b, _)| r >= b) {
            continue;
        }
        let c = node.child(s);
        if c != NO_CHILD {
            best = Some((r, c));
        }
    }
    best
}

/// Enfant au radix `r`, s'il y en a un.
fn child_at<N: WalkNode>(node: &N, r: u8) -> Option<u32> {
    (0..node.n()).map(|i| node.slot_at(i)).find(|&s| node.radix_of(s) == r).map(|s| node.child(s)).filter(|&c| c != NO_CHILD)
}

#[derive(Clone, Copy)]
struct WFrame {
    idx: u32,
    depth: u8,
    /// Radix qui mène au nœud (sans objet à la racine).
    radix: u8,
    /// Premier radix d'enfant encore à voir.
    next: u16,
    /// Entrées du nœud déjà réglées.
    entered: bool,
}

/// Curseur du parcours d'un conteneur, reprenable d'un appel à l'autre : seuls la racine
/// et le chemin de radix du dernier nœud entré survivent (la pile est refaite à chaque
/// appel). Réutilisable.
#[derive(Default)]
pub struct ValSer {
    root: u32,
    set: bool,
    started: bool,
    path: [u8; DISPATCH_LEVELS],
    plen: u8,
    stack: Vec<WFrame>,
}

impl ValSer {
    /// Racine du conteneur parcouru.
    pub fn root(&self) -> u32 {
        self.root
    }
}

impl ValTrees {
    /// Démarre une save : tous les nœuds et seaux vivants sont intacts.
    pub fn begin_save(&mut self) {
        // Normalement déjà vide (le serveur attend la fin du vidage avant d'accepter une
        // nouvelle save) : filet de sécurité, d'un coup.
        while !self.drain_deferred(u32::MAX) {}
        let Self { nodes, save, hash_collisions, set_collisions, .. } = self;
        assert!(!save.active, "save valart déjà en cours");
        nodes.copy_occupancy(save.intact.words_mut());
        hash_collisions.live_bits(&mut save.hb_intact);
        set_collisions.live_bits(&mut save.sb_intact);
        save.parts.clear();
        save.big.clear();
        save.active = true;
    }

    /// Ferme la save. Les conteneurs supprimés pendant la save restent à détruire par
    /// [`drain_deferred`](Self::drain_deferred). Les morceaux pas repris sont perdus
    /// (abandon).
    pub fn end_save(&mut self) {
        let s = &mut self.save;
        s.active = false;
        s.intact = BitSet::default();
        s.hb_intact = BitSet::default();
        s.sb_intact = BitSet::default();
        s.parts = Vec::new();
        s.big = Vec::new();
    }

    /// Termine la save (fin normale ou abandon) et détruit d'un coup les conteneurs
    /// supprimés pendant la save. Le serveur utilise plutôt `end_save` + `drain_deferred`.
    pub fn finish_save(&mut self) {
        self.end_save();
        while !self.drain_deferred(u32::MAX) {}
    }

    pub fn is_saving(&self) -> bool {
        self.save.active
    }

    /// Octets de morceaux en attente.
    pub fn save_parts_len(&self) -> usize {
        self.save.parts.len()
    }

    /// Grosses entrées vidées en attente.
    pub fn save_big_len(&self) -> usize {
        self.save.big.len()
    }

    /// Reprend les grosses entrées vidées depuis le dernier appel (clonées).
    pub fn save_take_big(&mut self) -> Vec<BigPart> {
        core::mem::take(&mut self.save.big)
    }

    /// Reprend les morceaux vidés depuis le dernier appel (format : doc du module).
    pub fn save_take_parts(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.save.parts)
    }

    /// Racine du conteneur du nœud `idx` (remontée des pointeurs retour).
    fn root_of<N: WalkNode>(&self, mut idx: u32) -> u32 {
        loop {
            let v = unsafe { self.nodes.get_unchecked(idx) };
            if v.is_root() {
                return idx;
            }
            idx = N::of(v).up();
        }
    }

    /// Avant toute modification ou libération du nœud `idx` : s'il est intact, ses
    /// entrées T0 partent dans les morceaux.
    #[inline]
    pub(crate) fn before_write(&mut self, idx: u32) {
        if self.save.active && self.save.intact.get(idx as usize) {
            self.flush_node(idx);
        }
    }

    #[cold]
    #[inline(never)]
    fn flush_node(&mut self, idx: u32) {
        self.save.intact.clear(idx as usize);
        match unsafe { self.nodes.get_unchecked(idx) }.tag() {
            NodeType::Hash => self.flush_typed::<HashNode>(idx),
            NodeType::Set => self.flush_typed::<SetNode>(idx),
        }
    }

    fn flush_typed<N: WalkNode>(&mut self, idx: u32) {
        let root = self.root_of::<N>(idx);
        let Self { nodes, save, .. } = self;
        let node = N::of(unsafe { nodes.get_unchecked(idx) });
        let n = node.n();
        if n == 0 {
            return;
        }
        // petites recopiées en un morceau, grosses clonées
        let at = save.parts.len();
        save.parts.extend_from_slice(&root.to_le_bytes());
        save.parts.push(N::KIND);
        let small = (0..n).filter(|&i| node.big_entry(node.slot_at(i)).is_none()).count();
        if small == 0 {
            save.parts.truncate(at);
        } else {
            put_varint(&mut save.parts, small as u64);
        }
        for i in 0..n {
            let s = node.slot_at(i);
            match node.big_entry(s) {
                None => node.put_entry(s, &mut save.parts),
                Some((field, val)) => save.big.push(BigPart { root, kind: N::KIND, field, val }),
            }
        }
    }

    /// Avant toute modification ou libération du seau de Hash `b` (de racine `root`).
    #[inline]
    pub(crate) fn hbucket_touch(&mut self, b: u32, root: u32) {
        let s = &mut self.save;
        if s.active && s.hb_intact.get(b as usize) {
            s.hb_intact.clear(b as usize);
            let bucket = self.hash_collisions.get(b);
            flush_entries(&mut s.parts, &mut s.big, root, PART_HASH, bucket.iter().map(|(k, v)| (k, Some(v))));
        }
    }

    /// Avant toute modification ou libération du seau de Set `b` (de racine `root`).
    #[inline]
    pub(crate) fn sbucket_touch(&mut self, b: u32, root: u32) {
        let s = &mut self.save;
        if s.active && s.sb_intact.get(b as usize) {
            s.sb_intact.clear(b as usize);
            let bucket = self.set_collisions.get(b);
            flush_entries(&mut s.parts, &mut s.big, root, PART_SET, bucket.iter().map(|m| (m, None)));
        }
    }

    /// Démarre le parcours du conteneur de racine `root` (`set` : un Set).
    pub fn ser_begin(&self, root: u32, set: bool, ser: &mut ValSer) {
        ser.root = root;
        ser.set = set;
        ser.started = false;
        ser.plen = 0;
        ser.stack.clear();
    }

    /// Écrit des nœuds du conteneur jusqu'à épuiser `budget` (1 par nœud + 1 par entrée ;
    /// un nœud est toujours traité en entier). `true` quand il est fini (`varint 0` écrit).
    pub fn ser_step(&mut self, ser: &mut ValSer, out: &mut Vec<u8>, budget: &mut u32) -> bool {
        if ser.set { self.ser_step_typed::<SetNode>(ser, out, budget) } else { self.ser_step_typed::<HashNode>(ser, out, budget) }
    }

    fn ser_step_typed<N: WalkNode>(&mut self, ser: &mut ValSer, out: &mut Vec<u8>, budget: &mut u32) -> bool {
        self.ser_seek::<N>(ser);
        let Self { nodes, save, hash_collisions, set_collisions, .. } = self;
        let node_at = |idx: u32| N::of(unsafe { nodes.get_unchecked(idx) });
        while let Some(f) = ser.stack.pop() {
            let node = node_at(f.idx);
            if !f.entered {
                if f.depth > 0 {
                    ser.path[f.depth as usize - 1] = f.radix;
                }
                ser.plen = f.depth;
                ser.started = true;
                let mut n = 0;
                if save.intact.get(f.idx as usize) {
                    save.intact.clear(f.idx as usize);
                    n = put_node(node, out);
                }
                *budget = budget.saturating_sub(1 + n as u32);
            }
            if let Some((r, c)) = next_child(node, f.next) {
                ser.stack.push(WFrame { next: r as u16 + 1, entered: true, ..f });
                if f.depth as usize + 1 == DISPATCH_LEVELS {
                    // seau de collision : une feuille, réglée tout de suite
                    ser.path[f.depth as usize] = r;
                    ser.plen = f.depth + 1;
                    let (bits, len) = if N::KIND == PART_SET {
                        (&mut save.sb_intact, set_collisions.get(c).len())
                    } else {
                        (&mut save.hb_intact, hash_collisions.get(c).len())
                    };
                    if bits.get(c as usize) {
                        bits.clear(c as usize);
                        if N::KIND == PART_SET {
                            put_set_bucket(set_collisions.get(c), out);
                        } else {
                            put_hash_bucket(hash_collisions.get(c), out);
                        }
                    }
                    *budget = budget.saturating_sub(1 + len as u32);
                } else {
                    prefetch_slot(nodes, c);
                    ser.stack.push(WFrame { idx: c, depth: f.depth + 1, radix: r, next: 0, entered: false });
                }
            }
            if *budget == 0 && !ser.stack.is_empty() {
                return false;
            }
        }
        put_varint(out, 0);
        true
    }

    /// Pile refaite depuis la racine, d'après le chemin du dernier nœud entré : ses
    /// ancêtres reprennent après le radix suivi, lui à son premier enfant.
    fn ser_seek<N: WalkNode>(&self, ser: &mut ValSer) {
        ser.stack.clear();
        if !ser.started {
            ser.stack.push(WFrame { idx: ser.root, depth: 0, radix: 0, next: 0, entered: false });
            return;
        }
        let mut idx = ser.root;
        for d in 0..ser.plen {
            let r = ser.path[d as usize];
            ser.stack.push(WFrame { idx, depth: d, radix: 0, next: r as u16 + 1, entered: true });
            let node = N::of(unsafe { self.nodes.get_unchecked(idx) });
            match child_at(node, r) {
                // nœud (ou seau) disparu, ou seau : rien de plus à reprendre dessous
                None => return,
                Some(_) if d as usize + 1 == DISPATCH_LEVELS => return,
                Some(c) => idx = c,
            }
        }
        ser.stack.push(WFrame { idx, depth: ser.plen, radix: 0, next: 0, entered: true });
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    use super::*;
    use radixox_lib::varint::{get_bytes, get_varint};
    use std::collections::BTreeMap;

    type Entry = (Vec<u8>, Vec<u8>);

    fn sb(s: impl AsRef<[u8]>) -> SharedByte {
        SharedByte::from_slice(s)
    }

    /// Morceaux `varint k | entrées` jusqu'à `varint 0` (ou la fin de `b`).
    fn chunks(b: &[u8], pos: &mut usize, set: bool, until_zero: bool, out: &mut Vec<Entry>) {
        while *pos < b.len() {
            let k = get_varint(b, pos).unwrap();
            if k == 0 {
                assert!(until_zero);
                return;
            }
            for _ in 0..k {
                let f = get_bytes(b, pos).unwrap().to_vec();
                let v = if set { Vec::new() } else { get_bytes(b, pos).unwrap().to_vec() };
                out.push((f, v));
            }
            if !until_zero {
                return;
            }
        }
        assert!(!until_zero, "fin sans varint 0");
    }

    /// Morceaux vidés, par racine.
    fn parts(t: &mut ValTrees, acc: &mut BTreeMap<u32, Vec<Entry>>) {
        let p = t.save_take_parts();
        let mut pos = 0;
        while pos < p.len() {
            let root = u32::from_le_bytes(p[pos..pos + 4].try_into().unwrap());
            let kind = p[pos + 4];
            pos += 5;
            chunks(&p, &mut pos, kind == PART_SET, false, acc.entry(root).or_default());
        }
    }

    fn content(t: &ValTrees, root: u32, set: bool) -> Vec<Entry> {
        let mut v = Vec::new();
        if set {
            t.set_for_each(root, |m| v.push((m.to_vec(), Vec::new())));
        } else {
            t.hash_for_each(root, |k, x| v.push((k.to_vec(), x.to_vec())));
        }
        v.sort();
        v
    }

    /// Mutations au hasard sur plusieurs conteneurs pendant le parcours de l'un d'eux,
    /// tranche par tranche : parcours + morceaux de chaque racine = son T0, sans doublon.
    fn run(set: bool, mask: u64, seed: u64) {
        let mut t = ValTrees::with_seed(seed, 1 << 22);
        t.hash_mask = mask;
        let mut rng = fastrand::Rng::with_seed(seed);
        let roots: Vec<u32> = (0..3).map(|_| if set { t.set_create() } else { t.hash_create() }).collect();
        let key = |rng: &mut fastrand::Rng| format!("m{}", rng.u32(0..400));
        for &r in &roots {
            for _ in 0..300 {
                let k = key(&mut rng);
                if set {
                    t.set_add(r, sb(&k));
                } else {
                    t.hash_set(r, sb(&k), sb(format!("v{}", rng.u32(..))));
                }
            }
        }
        let t0: Vec<Vec<Entry>> = roots.iter().map(|&r| content(&t, r, set)).collect();
        t.begin_save();
        let mut acc = BTreeMap::new();
        let mut walked: Vec<Vec<Entry>> = vec![Vec::new(); roots.len()];
        for (i, &r) in roots.iter().enumerate() {
            let mut ser = ValSer::default();
            t.ser_begin(r, set, &mut ser);
            let mut out = Vec::new();
            loop {
                let mut budget = 1 + rng.u32(0..6);
                let done = t.ser_step(&mut ser, &mut out, &mut budget);
                if done {
                    break;
                }
                for _ in 0..rng.u32(0..20) {
                    let r = roots[rng.usize(0..roots.len())];
                    let k = key(&mut rng);
                    match (set, rng.u32(0..4)) {
                        (true, 0 | 1) => drop(t.set_add(r, sb(&k))),
                        (true, 2) => drop(t.set_remove(r, k.as_bytes())),
                        (true, _) => drop(t.set_pop(r, rng.u64(..))),
                        (false, 0 | 1) => drop(t.hash_set(r, sb(&k), sb(format!("n{}", rng.u32(..))))),
                        (false, _) => drop(t.hash_remove(r, k.as_bytes())),
                    }
                }
            }
            let mut pos = 0;
            chunks(&out, &mut pos, set, true, &mut walked[i]);
            assert_eq!(pos, out.len());
        }
        parts(&mut t, &mut acc);
        t.finish_save();
        for (i, &r) in roots.iter().enumerate() {
            let mut got = walked[i].clone();
            got.extend(acc.remove(&r).unwrap_or_default());
            got.sort();
            assert_eq!(got, t0[i], "racine {i}, graine {seed}");
            if set { t.set_check(r) } else { t.hash_check(r) };
        }
        assert!(acc.is_empty(), "morceaux d'une racine inconnue");
    }

    #[test]
    fn hash_walk_and_parts_are_t0() {
        for seed in 0..40 {
            run(false, u64::MAX, seed);
        }
    }

    #[test]
    fn set_walk_and_parts_are_t0() {
        for seed in 0..40 {
            run(true, u64::MAX, seed);
        }
    }

    /// Hash tronqué : chaînes profondes et seaux de collision.
    #[test]
    fn collisions_walk_and_parts_are_t0() {
        for seed in 0..40 {
            run(false, 0xFF00_0000_0000_0003, seed);
            run(true, 0xFF00_0000_0000_0003, seed);
            run(false, 0, seed);
        }
    }

    /// Un conteneur supprimé pendant la save reste lisible jusqu'à la fin, puis est
    /// détruit par tranches.
    #[test]
    fn dropped_container_kept_until_end() {
        let mut t = ValTrees::with_seed(7, 1 << 22);
        let r = t.hash_create();
        for i in 0..2000 {
            t.hash_set(r, sb(format!("f{i}")), sb("v"));
        }
        let t0 = content(&t, r, false);
        t.begin_save();
        t.hash_drop(r);
        let mut ser = ValSer::default();
        t.ser_begin(r, false, &mut ser);
        let mut out = Vec::new();
        while !t.ser_step(&mut ser, &mut out, &mut 7) {}
        let mut got = Vec::new();
        chunks(&out, &mut 0, false, true, &mut got);
        got.sort();
        assert_eq!(got, t0);
        t.end_save();
        assert_eq!(t.deferred_len(), 1);
        while !t.drain_deferred(64) {}
        assert_eq!(t.deferred_len(), 0);
    }
}
