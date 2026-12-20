//! valart : Hash et Set de RadixOx, sur des tries de hash dans une HiSlab
//! unique (nœuds de 128 B, union [`ValNode`]).
//!
//! Voir `set.rs` pour la structure et ses invariants ; `hash.rs` en est le
//! miroir avec une valeur par entrée.

#![no_std]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

/// Ce que le prélude de `std` donnait, pour un module `no_std`.
#[allow(unused_imports)]
pub(crate) mod prelude {
    pub use alloc::borrow::ToOwned;
    pub use alloc::boxed::Box;
    pub use alloc::string::{String, ToString};
    pub use alloc::vec::Vec;
    pub use alloc::{format, vec};
}

#[allow(unused_imports)]
use prelude::*;
use core::mem::{ManuallyDrop, offset_of};

use radixox_lib::hislab::HiSlab;
use radixox_lib::shared_byte::SharedByte;

mod common;
mod compact;
mod hash;
mod overflow;
mod save;
mod scan;
mod set;

use common::CollisionBuckets;
use hash::HashNode;
pub use compact::ValCompaction;
pub use overflow::{HashOverflow, SetOverflow};
pub use save::{BigPart, PART_HASH, PART_SET, SAVE_BIG_MIN, ValSer};
use set::SetNode;

// Toutes les variantes doivent porter leur `node_type` au même offset : c'est
// ce qui permet de lire le tag depuis l'union sans savoir quelle variante est
// active (common initial sequence, comme un tagged union en C).
const NODE_TYPE_OFFSET: usize = offset_of!(HashNode, node_type);
const _: () = assert!(NODE_TYPE_OFFSET == offset_of!(SetNode, node_type));

union ValNode {
    hash: ManuallyDrop<HashNode>,
    set: ManuallyDrop<SetNode>,
}

impl ValNode {
    /// Lit le tag sans passer par le champ `NodeType` typé : un `u8` n'a pas
    /// de bit pattern invalide, donc c'est toujours sound même si la
    /// variante "active" de l'union n'est pas celle qu'on relit ici.
    #[inline]
    fn tag_u8(&self) -> u8 {
        unsafe { *(self as *const ValNode as *const u8).add(NODE_TYPE_OFFSET) }
    }
    fn tag(&self) -> NodeType {
        if self.tag_u8() & !ROOT_BIT == NodeType::Hash as u8 { NodeType::Hash } else { NodeType::Set }
    }
    /// Racine d'un conteneur (bit [`ROOT_BIT`] de l'étiquette).
    fn is_root(&self) -> bool {
        self.tag_u8() & ROOT_BIT != 0
    }
}

/// Bit de l'étiquette d'un nœud : racine d'un conteneur. Une racine n'a pas de parent :
/// son `parent_or_card` porte l'**indice** du nœud oxidart qui tient la valeur de la clé
/// (compactage : vérifié par l'appelant avant de déplacer la racine) ; le cardinal du
/// conteneur est tenu par l'appelant (la valeur de la clé), pas par valart.
pub(crate) const ROOT_BIT: u8 = 0x80;
/// Indice inconnu.
pub const NO_HINT: u32 = u32::MAX;

impl Drop for ValNode {
    fn drop(&mut self) {
        match self.tag() {
            NodeType::Hash => unsafe { ManuallyDrop::drop(&mut self.hash) },
            NodeType::Set => unsafe { ManuallyDrop::drop(&mut self.set) },
        }
    }
}

/// Prefetch des 128 B d'un nœud du slab (occupé ou non : la zone est mappée).
#[inline(always)]
fn prefetch_slot(nodes: &HiSlab<ValNode>, idx: u32) {
    let p = unsafe { nodes.get_unchecked(idx) } as *const ValNode as *const u8;
    radixox_lib::prefetch::prefetch_l1(p);
    radixox_lib::prefetch::prefetch_l1(unsafe { p.add(64) });
}

/// Ce que le GC voit dans valart (MEMORY_ARCH.md §16.6, §17.4) : les `SharedByte` (clés,
/// valeurs, membres) et les blocs de débordement (objets de structure alignés sur 8). Une
/// closure sur `&mut SharedByte` est un visiteur qui ignore les blocs.
pub trait ValVisitor {
    fn bytes(&mut self, sb: &mut SharedByte);
    /// Bloc de débordement : pointeur (sans tag) en place et taille ; peut être déplacé.
    fn block(&mut self, _ptr: &mut *mut u8, _size: usize) {}
}

impl<F: FnMut(&mut SharedByte)> ValVisitor for F {
    fn bytes(&mut self, sb: &mut SharedByte) {
        self(sb)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum NodeType {
    Hash,
    Set,
}

pub struct ValTrees {
    nodes: HiSlab<ValNode>,
    /// Zones de collision (hors de l'union `ValNode`), atteintes quand les 7
    /// octets de dispatch du hash sont épuisés.
    set_collisions: CollisionBuckets<SharedByte>,
    hash_collisions: CollisionBuckets<(SharedByte, SharedByte)>,
    /// Seed du hash des membres. Globale à tous les Hash et Set, et à
    /// persister dans le dump : la position de chaque entrée en dépend.
    seed: u64,
    hasher: foldhash::quality::FixedState,
    /// Save sans copie : bits intacts et morceaux vidés (`save.rs`).
    save: save::ValSave,
    /// Conteneurs supprimés pendant une save : gardés (le parcours de leur clé T0 les
    /// lit encore), détruits après, par tranches (`drain_deferred`).
    deferred_drops: Vec<(NodeType, u32)>,
    /// Conteneur différé en cours de destruction (pile d'idx valart).
    draining: Option<(NodeType, Vec<(u32, usize)>)>,
    /// Tests : masque appliqué au hash pour forcer des collisions.
    #[cfg(test)]
    hash_mask: u64,
}

impl ValTrees {
    /// Virtual capacity par défaut du slab : 2^26 nœuds × 128 B = 8 GiB
    /// réservés en virtuel, committés à la demande.
    pub const DEFAULT_VIRTUAL_CAPACITY: u32 = 1 << 26;

    pub fn new() -> Self {
        // graine tirée du noyau (radixox_lib::rng) : contre les collisions provoquées
        let seed = radixox_lib::rng::u64();
        Self::with_seed(seed, Self::DEFAULT_VIRTUAL_CAPACITY)
    }

    /// Seed explicite : rechargement d'un dump, tests reproductibles.
    pub fn with_seed(seed: u64, virtual_capacity: u32) -> Self {
        Self {
            nodes: HiSlab::new(0, virtual_capacity).expect("valart: mmap du slab impossible"),
            set_collisions: CollisionBuckets::default(),
            hash_collisions: CollisionBuckets::default(),
            seed,
            hasher: foldhash::quality::FixedState::with_seed(seed),
            save: save::ValSave::default(),
            deferred_drops: Vec::new(),
            draining: None,
            #[cfg(test)]
            hash_mask: u64::MAX,
        }
    }

    // ─── Points de passage ─────────────────────────────────────────────────
    //
    // `hash_node_mut` / `set_node_mut` sont les seuls accès `&mut` à un nœud,
    // `free_hash_node` / `free_set_node` les seules libérations : le vidage de save y est
    // branché (`before_write`, `save.rs`). Les seaux de collision passent par
    // `hbucket_touch` / `sbucket_touch` avant toute modification.

    /// GC (MEMORY_ARCH.md §16.6, §17.4) : visite les blocs de débordement et les `SharedByte` des slots occupés à partir
    /// de `from`, au plus `budget` slots ; rend le slot où reprendre, `None` à la fin.
    /// Les zones de collision (rares) sont visitées d'un coup, une fois les slots finis.
    ///
    /// Accès sans `before_write` : réécrire un pointeur vers les mêmes octets n'est pas
    /// une mutation. Pas pendant une save (gelé par l'appelant).
    pub fn gc_visit(&mut self, from: u32, budget: u32, f: &mut impl ValVisitor) -> Option<u32> {
        debug_assert!(!self.save.active, "GC de valart pendant une save");
        let mut at = from;
        for _ in 0..budget {
            let Some(i) = self.nodes.next_occupied(at) else {
                self.hash_collisions.for_each_mut(|(k, v)| {
                    f.bytes(k);
                    f.bytes(v);
                });
                self.set_collisions.for_each_mut(|m| f.bytes(m));
                return None;
            };
            let node = unsafe { self.nodes.get_unchecked_mut(i) };
            match node.tag() {
                NodeType::Hash => unsafe { &mut node.hash }.for_each_sb_mut(f),
                NodeType::Set => unsafe { &mut node.set }.for_each_sb_mut(f),
                }
            at = i + 1;
        }
        Some(at)
    }

    /// Slots couverts par le slab des nœuds (budget du GC).
    pub fn slot_span(&self) -> u32 {
        self.nodes.slot_span()
    }

    /// Seul point où une clé/valeur sortie du nœud `node` est détruite : son nœud a été
    /// vidé avant (`before_write`), elle est détruite tout de suite.
    #[inline]
    fn dispose(&mut self, node: u32, bytes: SharedByte) {
        let _ = (node, bytes);
    }

    /// Une tranche de la destruction des conteneurs supprimés pendant la save : coût 1 par
    /// nœud et 1 par entrée ; un nœud est toujours détruit en entier. `true` quand tout
    /// est détruit.
    pub fn drain_deferred(&mut self, mut budget: u32) -> bool {
        debug_assert!(!self.save.active, "vidage pendant une save");
        while budget > 0 {
            let (kind, mut stack) = match self.draining.take() {
                Some(d) => d,
                None => match self.deferred_drops.pop() {
                    Some((kind, root)) => (kind, vec![(root, 0)]),
                    None => break,
                },
            };
            match kind {
                NodeType::Hash => self.hash_drop_step(&mut stack, &mut budget),
                NodeType::Set => self.set_drop_step(&mut stack, &mut budget),
            }
            if !stack.is_empty() {
                self.draining = Some((kind, stack));
            }
        }
        if self.deferred_drops.capacity() > 0 && self.deferred_drops.is_empty() {
            // Une grosse liste ne garde pas sa mémoire jusqu'à la save suivante.
            self.deferred_drops = Vec::new();
        }
        self.deferred_drops.is_empty() && self.draining.is_none()
    }

    /// Conteneurs supprimés pendant la save pas encore détruits (dont un en cours).
    pub fn deferred_len(&self) -> usize {
        self.deferred_drops.len() + self.draining.is_some() as usize
    }

    /// Prefetch de la racine d'un conteneur (128 B), avant de le sérialiser.
    #[inline]
    pub fn prefetch_root(&self, root: u32) {
        prefetch_slot(&self.nodes, root);
    }

    /// Prefetch des entrées de la racine d'un conteneur (à appeler quand la racine est
    /// en cache : `prefetch_root` une visite plus tôt). Au plus 8 entrées.
    pub fn prefetch_root_entries(&self, root: u32) {
        let node = unsafe { self.nodes.get_unchecked(root) };
        match node.tag() {
            NodeType::Hash => unsafe { &node.hash }.prefetch_entries(),
            NodeType::Set => unsafe { &node.set }.prefetch_entries(),
        }
    }

    /// Descente préchargée d'un champ de Hash ou d'un membre de Set (moteur
    /// AMAC d'oxidart) : lecture pure, rien n'est gardé, l'exécution refait sa
    /// descente dans un cache chaud. `probe_hash`, puis `probe_step` un pas par
    /// tour jusqu'à `true` : chaque pas lit le nœud `idx` préchargé au pas
    /// d'avant (la racine : par [`prefetch_root`](Self::prefetch_root)) et
    /// précharge le suivant, puis le champ et sa valeur. `depth` et `ovf` partent
    /// de 0 / `false`.
    #[inline]
    pub fn probe_hash(&self, member: &[u8]) -> u64 {
        self.member_hash(member).0
    }

    /// Voir [`probe_hash`](Self::probe_hash) ; `set` : un Set, sinon un Hash.
    #[inline]
    pub fn probe_step(&self, set: bool, h: u64, idx: &mut u32, depth: &mut u8, ovf: &mut bool) -> bool {
        if set { self.set_probe_step(h, idx, depth, ovf) } else { self.hash_probe_step(h, idx, depth, ovf) }
    }

    /// Rend la fin touchée de la slab des nœuds au-dessus du dernier occupé, si elle
    /// dépasse `2 Mio + seuil` (2 Mio gardés libres) ; rend les octets rendus. Rien ne
    /// bouge : sûr hors save. Le compactage ne voit que les trous sous le dernier occupé.
    pub fn trim_tail(&self, threshold: usize) -> usize {
        if self.is_saving() {
            return 0;
        }
        let size = size_of::<ValNode>();
        let from = self.nodes.last_occupied().map_or(0, |l| l + 1) + ((2 << 20) / size) as u32;
        if self.nodes.touched_bytes() < from as usize * size + threshold {
            return 0;
        }
        // SAFETY: rien n'est occupé au-dessus du dernier occupé.
        unsafe { self.nodes.release_above(from) }
    }

    /// Slab des nœuds : `(octets touchés, octets des nœuds vivants, octets résidents)`
    /// (comptabilité mémoire).
    pub fn slab_mem(&self) -> (u64, u64, u64) {
        let t = self.nodes.touched_bytes();
        (t as u64, self.nodes.len() as u64 * size_of::<ValNode>() as u64, self.nodes.resident_bytes() as u64)
    }

    /// Comme [`slab_mem`](Self::slab_mem) sans la mesure de résidence (`mincore`) :
    /// `(octets touchés, octets vivants)`, en O(1).
    pub fn slab_usage(&self) -> (u64, u64) {
        (self.nodes.touched_bytes() as u64, self.nodes.len() as u64 * size_of::<ValNode>() as u64)
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Octets occupés dans le slab (nœuds vivants × 128 B). Le slab est un
    /// mmap : invisible pour l'allocateur global, à ajouter à part, comme les
    /// overflows (pool).
    pub fn slab_bytes(&self) -> usize {
        self.nodes.count_occupied() * size_of::<ValNode>()
    }
}

impl Default for ValTrees {
    fn default() -> Self {
        Self::new()
    }
}

// Sondes de taille, vérifiées par le compilateur à chaque build.
const _: () = assert!(size_of::<SharedByte>() == 8);
const _: () = assert!(size_of::<HashNode>() == 128);
const _: () = assert!(size_of::<SetNode>() == 128);
const _: () = assert!(size_of::<ValNode>() == 128);
