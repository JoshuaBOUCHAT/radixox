//! Préchargement par lots (expérimental) : superposer les miss de K descentes.
//!
//! Une descente suit une chaîne de lectures dépendantes (nœud → enfant →
//! overflow → valeur) : seule, elle attend chaque miss l'un après l'autre.
//! `prefetch_keys` fait avancer K clés d'un étage par tour : chaque clé lit
//! son nœud courant, préchargé au tour précédent, et précharge le suivant.
//! Les K miss d'un tour sont donc en vol en même temps.
//!
//! Rien n'est gardé ni écrit (pas de TTL, pas de suppression d'expiré) : les
//! commandes refont ensuite leur descente normale, dans un cache chaud. Un
//! résultat faux (clé créée ou supprimée entre-temps) ne coûte qu'un miss.
//!
//! Les commandes à plusieurs clés en lecture (MGET, EXISTS) utilisent
//! directement le nœud trouvé par la descente entrelacée (`descend_batch`) :
//! pas de seconde descente.

#[allow(unused_imports)]
use crate::prelude::*;
use radixox_lib::prefetch::prefetch_l1;

use crate::krange::{OwnedVal, RangeVal, str_val};
use crate::node::{EntryRef, Probe};
use crate::save::prefetch_value;
use crate::value::{RawVal, Tag, Value, valart, value_from_raw_ref};
use crate::counter::CounterError;
use crate::zset::amac::Lane;
use crate::{Loc, OxidArt, Slot, TtlResult, eq_fast, expired as is_expired, starts_with_fast};

/// Nombre maximal de clés suivies ensemble.
pub const PREFETCH_BATCH: usize = 64;

/// Emplacement d'une valeur trouvée par la descente entrelacée, encodé sur
/// 64 bits : `nœud << 9 | 0x100 | radix` pour une feuille, `nœud << 9` pour
/// une self-val.
const NOT_FOUND: u64 = u64::MAX;

/// Bit d'une clé absente (tous les bits de [`NOT_FOUND`] l'ont aussi) : trouvée
/// si et seulement si `x & MISS == 0`. Sans les autres bits de `NOT_FOUND`,
/// c'est un point d'insertion : la descente s'est arrêtée au nœud `x >> 16`
/// (u32), `x & 0xFFFF` octets de la clé consommés, préfixe du nœud compris ;
/// `set_raw` peut reprendre là.
const MISS: u64 = 1 << 61;

#[inline(always)]
fn miss_at(idx: u32, cursor: usize) -> u64 {
    if cursor > u16::MAX as usize { NOT_FOUND } else { MISS | (idx as u64) << 16 | cursor as u64 }
}

#[inline(always)]
fn is_hit(x: u64) -> bool {
    x & MISS == 0
}

#[inline]
fn encode(loc: Loc) -> u64 {
    (loc.node as u64) << 9
        | match loc.slot {
            Slot::SelfVal => 0,
            Slot::Leaf(r) => 0x100 | r as u64,
        }
}

/// Bit de l'emplacement trouvé : la valeur est un trie valart (Hash ou Set
/// au-delà du petit bloc) ou un ZSet. Hors du nœud (bits 9..40) : `decode` l'ignore.
const TREE: u64 = 1 << 62;

#[inline(always)]
fn tree_bit(tag: Tag) -> u64 {
    if matches!(tag, Tag::Hash | Tag::Set | Tag::ZSet) { TREE } else { 0 }
}

/// Feuilles du B+tree d'un ZSet trouvées par la chaîne de la phase 1 bis : celle de
/// l'entrée du membre, celle de la place d'insertion (≥ [`ZTouch::PENDING`] : aucune).
/// Rechargées en L1 deux commandes avant l'exécution (la fenêtre les a chassées de la L1
/// entre-temps), puis posées comme doigts du B+tree ([`ZTouch::set_finger`]) : la
/// redescente de `update` / `insert` est évitée (ANALYSE_ART_UNIFIE.md §13).
#[derive(Clone, Copy, Debug)]
pub struct ZTouch(pub [u32; 2]);

impl ZTouch {
    pub const NONE: Self = Self([u32::MAX; 2]);
    /// Descente vers l'entrée en cours (feuille pas encore atteinte).
    pub(crate) const PENDING: u32 = u32::MAX - 1;

    #[inline]
    fn get(&self, i: usize) -> Option<u32> {
        Some(self.0[i]).filter(|&x| x < Self::PENDING)
    }

    /// Une feuille au moins (chaîne descendue dans le B+tree).
    #[inline]
    pub fn has_leaf(&self) -> bool {
        self.get(0).is_some() || self.get(1).is_some()
    }

    #[inline]
    pub fn prefetch(&self) {
        for i in [0, 1] {
            if let Some(l) = self.get(i) {
                crate::zset::btree::prefetch(l);
            }
        }
    }

    /// Pose les feuilles comme doigts de la commande qu'on va exécuter (revérifiés par
    /// le B+tree) ; [`ZTouch::NONE`] pour les retirer.
    #[inline]
    pub fn set_finger(&self) {
        let none = u32::MAX;
        crate::zset::btree::set_finger(self.get(0).unwrap_or(none), self.get(1).unwrap_or(none));
    }
}

/// Ce que la phase 1 bis précharge dans un ZSet après l'index (ANALYSE_ART_UNIFIE.md
/// §13.6). Sans effet pour un Hash ou un Set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZProbe {
    /// L'index seul (ZSCORE, ZMSCORE).
    Index,
    /// Puis la descente du B+tree vers l'entrée actuelle du membre (ZREM, ZINCRBY,
    /// ZRANK).
    Tree,
    /// ZADD : vers l'entrée actuelle si le membre est là, sinon vers `(score, membre)`,
    /// puis (membre présent, score changé) vers sa nouvelle place.
    Add(f64),
    /// ZADD NX : membre présent, rien ne bouge (chaîne arrêtée à l'objet) ; absent, comme
    /// [`Add`](Self::Add).
    AddNx(f64),
    /// ZADD XX : membre absent, rien n'est inséré (chaîne arrêtée à l'index) ; présent,
    /// comme [`Add`](Self::Add).
    AddXx(f64),
    /// ZRANGE par rang (indices de Redis, négatifs depuis la fin) : descente par les
    /// comptes jusqu'à la feuille du premier rang rendu, puis les cases des poignées de
    /// la plage (au plus [`RANK_AHEAD`]) ; les octets des membres sont préchargés par
    /// l'exécution en entrant dans la feuille (cases alors en cache : une étape de plus
    /// ici ne gagnait rien, mesuré).
    Rank { start: i64, stop: i64, rev: bool },
    /// ZRANGE par score (ZRANGEBYSCORE, ZREVRANGEBYSCORE) : descente du B+tree vers la
    /// borne de départ (`s` encodé, `after_equal` comme `ZLarge::score_bound` ; REV : la
    /// borne haute), puis, dans sa feuille, les cases des poignées des `cnt` premières
    /// entrées rendues (après `offset`, celui de LIMIT ; au plus [`RANK_AHEAD`]), puis les
    /// octets de leurs membres. Rien au-delà de cette feuille.
    Score { s: u64, after_equal: bool, rev: bool, offset: u32, cnt: u8 },
}

/// Membres d'une plage ZRANGE préchargés par la chaîne AMAC.
pub const RANK_AHEAD: u32 = 16;

#[inline]
fn decode(x: u64) -> Loc {
    Loc {
        node: (x >> 9) as u32,
        slot: if x & 0x100 == 0 { Slot::SelfVal } else { Slot::Leaf(x as u8) },
    }
}

/// Étape d'une clé dans la descente : chacune ne lit que de la mémoire
/// préchargée au tour précédent.
#[derive(Clone, Copy)]
enum Step {
    /// Nœud courant préchargé (deux lignes) : comparer son préfixe, chercher
    /// le radix suivant.
    Enter,
    /// Cellule de l'entrée de ce rang préchargée (dans la page).
    Entry(u16),
    /// Suffixe sur le tas préchargé : comparer la feuille de ce rang.
    LeafSfx(u16),
    Done,
}

/// Étape de la descente préchargée d'un champ ([`OxidArt::amac_fields`]).
#[derive(Clone, Copy)]
pub(crate) enum FieldStep {
    /// Nœud oxidart de l'indice préchargé : lire le conteneur.
    Start,
    /// Trie valart (`ValTrees::probe_step`), nœud courant préchargé.
    Tree { set: bool, depth: u8, ovf: bool },
    /// ZSet : case de la slab des ZSet préchargée (`idx` = son idx).
    ZHead,
    /// Index du ZSet, nœud `idx` du niveau `level` préchargé.
    ZIdx { level: u8 },
    /// Seau `idx`, candidat de rang `i` : case de sa poignée préchargée.
    ZSlot { i: u8 },
    /// Seau `idx`, candidat de rang `i` : octets du membre préchargés.
    ZObj { i: u8 },
    /// B+tree, nœud `idx` à `left` niveaux des feuilles préchargé.
    ZTree { left: u8 },
    /// B+tree, descente par rang (`zscore` = rang restant) : nœud `idx` à `left`
    /// niveaux des feuilles préchargé.
    ZSel { left: u8 },
    /// Feuille `idx` de la plage préchargée (`zscore` = position dans la feuille).
    ZLeaf,
    /// Plage de la feuille `idx` (`zscore`, comme [`ZLeaf`](Self::ZLeaf)) : cases des
    /// poignées préchargées, précharger les octets des membres.
    ZBytes,
    /// ZADD : feuille d'insertion `idx` préchargée (`zscore` = score) : départager les
    /// entrées de même score ([`ZTieSlot`](Self::ZTieSlot)).
    ZTieLeaf,
    /// Ex-aequo `[lo, hi)` du nœud `idx` (séparateurs d'un interne à `left` niveaux des
    /// feuilles, ou entrées de la feuille d'insertion si `left` = 0) : cases des
    /// poignées des pivots (`btree::tie_pivots`) préchargées, précharger leurs membres.
    ZTieSlot { left: u8, lo: u8, hi: u8 },
    /// Séparateurs de même score `[lo, hi)` du nœud interne `idx` : lignes de leurs
    /// poignées (`sep_h`, hors des lignes d'une descente) préchargées.
    ZTieSep { left: u8, lo: u8, hi: u8 },
    /// Comme [`ZTieSlot`](Self::ZTieSlot), membres des pivots préchargés : les comparer,
    /// puis l'enfant ou la ronde suivante.
    ZTieCmp { left: u8, lo: u8, hi: u8 },
    /// ZRANGE par score : nœud `idx` vers la borne de départ (`fh` = score encodé,
    /// `zidx` = drapeaux, voir `zset::amac::score_start`), `left` niveaux des feuilles.
    ZScore { left: u8 },
    /// ZRANGE par score : feuille de la borne de départ préchargée.
    ZScoreLeaf,

    Done,
}

#[inline(always)]
fn prefetch_node(art: &OxidArt, idx: u32) {
    let node = art.node(idx);
    prefetch_l1(node as *const _ as *const u8);
    node.prefetch_body();
}

impl OxidArt {
    /// Précharge les chemins de `keys` (au plus [`PREFETCH_BATCH`], le reste
    /// est ignoré) et, pour les clés trouvées, le début de leur valeur.
    pub fn prefetch_keys(&self, keys: &[&[u8]]) {
        let mut found = [NOT_FOUND; PREFETCH_BATCH];
        let n = keys.len().min(PREFETCH_BATCH);
        self.descend_batch(&keys[..n], &mut found[..n]);
    }

    /// Descente entrelacée de `keys` (≤ [`PREFETCH_BATCH`]) : `found[i]` reçoit
    /// l'emplacement de la valeur de `keys[i]` ([`NOT_FOUND`] sinon), valeur
    /// préchargée. Elle peut être expirée : à l'appelant de vérifier.
    fn descend_batch(&self, keys: &[&[u8]], found: &mut [u64]) {
        debug_assert!(keys.len() <= PREFETCH_BATCH && found.len() == keys.len());
        let n = keys.len();
        if n == 1 {
            // Rien à entrelacer : descente directe, sans initialiser les états
            // des 64 voies (~1 Ko de pile, +20 % sur un MGET d'une clé).
            found[0] = self.locate(keys[0]).map_or(NOT_FOUND, encode);
            return;
        }
        let mut idx = [crate::KEYS; PREFETCH_BATCH];
        let mut cursor = [0usize; PREFETCH_BATCH];
        let mut step = [Step::Enter; PREFETCH_BATCH];
        found[..n].fill(NOT_FOUND);
        let mut active = n;
        while active > 0 {
            for i in 0..n {
                let next = match step[i] {
                    Step::Done => continue,
                    Step::Enter => self.batch_enter(keys[i], &mut idx[i], &mut cursor[i], &mut found[i]),
                    Step::Entry(e) => self.batch_entry(keys[i], &mut idx[i], &mut cursor[i], e as usize, &mut found[i]),
                    Step::LeafSfx(e) => {
                        self.batch_leaf(keys[i], idx[i], cursor[i], e as usize, &mut found[i]);
                        Step::Done
                    }
                };
                if matches!(next, Step::Done) {
                    active -= 1;
                }
                step[i] = next;
            }
        }
    }

    /// Nœud en cache : préfixe, puis self-val (clé finie) ou recherche du radix.
    #[inline(always)]
    fn batch_enter(&self, key: &[u8], idx: &mut u32, cursor: &mut usize, found: &mut u64) -> Step {
        let node = self.node(*idx);
        let p: &[u8] = &node.prefix;
        if !starts_with_fast(&key[*cursor..], p) {
            // l'insertion coupera ce préfixe depuis le parent (`split_child`),
            // qui y voit l'entrée de ce nœud au radix d'avant
            if *idx != crate::KEYS {
                *found = miss_at(node.parent_idx, *cursor - 1);
            }
            return Step::Done;
        }
        *cursor += p.len();
        if key.len() <= *cursor {
            *found = if node.has_val() {
                prefetch_value(node.tag, &node.val);
                encode(Loc { node: *idx, slot: Slot::SelfVal }) | tree_bit(node.tag)
            } else {
                miss_at(*idx, *cursor)
            };
            return Step::Done;
        }
        self.batch_search(key, idx, cursor, found)
    }

    /// Recherche du radix (les radixs sont tous dans le nœud, en cache).
    /// Entrée dans le nœud : traitée tout de suite ; dans la page : sa cellule
    /// est préchargée pour le tour suivant.
    #[inline(always)]
    fn batch_search(&self, key: &[u8], idx: &mut u32, cursor: &mut usize, found: &mut u64) -> Step {
        match self.node(*idx).probe(key[*cursor]) {
            Probe::Miss => {
                *found = miss_at(*idx, *cursor);
                Step::Done
            }
            Probe::Page(e, addr) => {
                prefetch_l1(addr);
                Step::Entry(e as u16)
            }
            Probe::Here(entry) => self.batch_entry_ref(key, idx, cursor, entry, found),
        }
    }

    /// Entrée de la page (cellule préchargée au tour précédent).
    #[inline(always)]
    fn batch_entry(&self, key: &[u8], idx: &mut u32, cursor: &mut usize, e: usize, found: &mut u64) -> Step {
        let entry = self.node(*idx).entry_ref(e);
        self.batch_entry_ref(key, idx, cursor, entry, found)
    }

    /// Entrée en cache : enfant → on le précharge ; feuille → comparaison du
    /// suffixe (après préchargement s'il est sur le tas).
    #[inline(always)]
    fn batch_entry_ref(&self, key: &[u8], idx: &mut u32, cursor: &mut usize, entry: EntryRef<'_>, found: &mut u64) -> Step {
        match entry {
            EntryRef::Child(c) => {
                prefetch_node(self, c);
                *idx = c;
                *cursor += 1;
                Step::Enter
            }
            // `is_heap` et pas `len() > 7` : la longueur est sur le tas, la lire
            // ferait attendre le défaut que l'on veut précharger
            EntryRef::Leaf { sfx: Some(sfx), .. } if sfx.is_heap() => {
                sfx.prefetch();
                let e = self.node(*idx).find(key[*cursor]).expect("feuille trouvée");
                Step::LeafSfx(e as u16)
            }
            EntryRef::Leaf { tag, val, sfx, .. } => {
                let s: &[u8] = sfx.map_or(&[], |p| p);
                *found = if eq_fast(s, &key[*cursor + 1..]) {
                    prefetch_value(tag, val);
                    encode(Loc { node: *idx, slot: Slot::Leaf(key[*cursor]) }) | tree_bit(tag)
                } else {
                    miss_at(*idx, *cursor)
                };
                Step::Done
            }
        }
    }

    /// Feuille de rang `e` dont le suffixe (sur le tas) est en cache.
    #[inline(always)]
    fn batch_leaf(&self, key: &[u8], idx: u32, cursor: usize, e: usize, found: &mut u64) {
        if let EntryRef::Leaf { tag, val, sfx, .. } = self.node(idx).entry_ref(e) {
            let s: &[u8] = sfx.map_or(&[], |p| p);
            *found = if eq_fast(s, &key[cursor + 1..]) {
                prefetch_value(tag, val);
                encode(Loc { node: idx, slot: Slot::Leaf(key[cursor]) }) | tree_bit(tag)
            } else {
                miss_at(idx, cursor)
            };
        }
    }
}

// ── Moteur AMAC (prototype, `RADIXOX_AMAC`) ──────────────────────────────────
//
// Deux phases par fenêtre, sans jamais refaire une descente à cause d'une autre
// commande :
// 1. `amac_descend` : toutes les descentes, en lecture pure (au plus `lanes` en
//    vol, une voie libérée prend la clé suivante) → un indice par clé ;
// 2. entre `begin_window` et `end_window`, les commandes s'exécutent dans
//    l'ordre avec leur indice. Aucun nœud n'est libéré ni fusionné, et l'arbre
//    reste canonique : une suppression qui garde la forme (racine, ou nœud qui
//    garde au moins deux choses) est faite tout de suite ; sinon la valeur
//    reçoit une échéance passée (expirée = absente, DET2) et son emplacement
//    attend `end_window`, qui ne retire que ce qui est encore expiré. Un indice
//    ne vaut plus que pour deux raisons, propres à sa clé : la clé a été
//    ajoutée ou retirée plus tôt dans la fenêtre (`touched`), ou un
//    `split_leaf` a déplacé sa feuille (`moved`) ; seule cette commande
//    redescend.

/// Emplacement de la valeur d'une clé (ou son absence) trouvé par
/// [`OxidArt::amac_descend`], valable dans la fenêtre qui suit.
#[derive(Clone, Copy, Debug)]
pub struct Hint {
    found: u64,
}

impl Hint {
    pub const NONE: Hint = Hint { found: NOT_FOUND };

    /// La valeur trouvée est un trie valart (Hash ou Set au-delà du petit
    /// bloc) : la descente de son champ vaut d'être préchargée
    /// ([`OxidArt::amac_fields`]).
    #[inline]
    pub fn has_tree(self) -> bool {
        is_hit(self.found) && self.found & TREE != 0
    }
}

/// Compteurs du moteur : commandes servies par indice, et commandes
/// redescendues (clé touchée plus tôt dans la fenêtre, feuille déplacée).
#[derive(Clone, Copy, Debug, Default)]
pub struct AmacStats {
    pub cmds: u64,
    pub redescents: u64,
}

/// Capacité des listes de clés de la fenêtre (`touched`, `dead`) : une série porte au plus
/// 64 clés indicées (`B` de `radixox::uring::core::window`), et une clé peut y être notée
/// deux fois (expirée retirée, puis recréée).
const W_KEYS: usize = 128;
/// Capacité des listes de nœuds (`moved`, `reprefixed`) : au plus un `split_leaf` ou un
/// `split_child` par insertion.
const W_SPLITS: usize = 64;

/// État de la fenêtre AMAC (voir l'en-tête du moteur). Une seule fenêtre est ouverte à la
/// fois (mono-thread) : tableaux fixes dans `OxidArt`, réutilisés de fenêtre en fenêtre,
/// sans allocation. Une liste pleine a un repli correct sans mémoire de plus (drapeaux
/// `*_all`, valeur morte laissée expirée) : jamais de panique.
pub(crate) struct WindowState {
    open: bool,
    /// `touched` a débordé : toute clé est vue touchée (chaque indice redescend).
    touched_all: bool,
    /// `moved` a débordé : toute feuille a pu bouger.
    moved_all: bool,
    /// `reprefixed` a débordé : aucun point d'insertion n'est repris.
    reprefixed_all: bool,
    /// `dead` a débordé : une valeur morte reste dans l'arbre, expirée (donc absente),
    /// pour l'expiration paresseuse ou l'évicteur TTL.
    dead_lost: bool,
    n_touched: u8,
    n_dead: u8,
    n_moved: u8,
    n_reprefixed: u8,
    /// Clé et indice de [`OxidArt::with_hint`] en cours.
    scoped: Option<(*const u8, usize, Hint)>,
    /// Empreintes des clés ajoutées ou retirées dans la fenêtre. Sert aussi de tampon de
    /// tri à `end_window` (`profondeur << 32 | nœud`), une fois la fenêtre fermée.
    touched: [u64; W_KEYS],
    /// Valeurs mortes (expirées) dont le retrait changerait la forme.
    dead: [Loc; W_KEYS],
    /// Nœuds dont une feuille est partie dans un nouveau nœud (`split_leaf`).
    moved: [u32; W_SPLITS],
    /// Nœuds dont le préfixe a été coupé (`split_child`) : un point d'insertion sur eux ne
    /// vaut plus (la clé n'y passe plus à ce rang).
    reprefixed: [u32; W_SPLITS],
}

impl WindowState {
    pub(crate) const fn new() -> Self {
        Self {
            open: false,
            touched_all: false,
            moved_all: false,
            reprefixed_all: false,
            dead_lost: false,
            n_touched: 0,
            n_dead: 0,
            n_moved: 0,
            n_reprefixed: 0,
            scoped: None,
            touched: [0; W_KEYS],
            dead: [Loc { node: 0, slot: Slot::SelfVal }; W_KEYS],
            moved: [0; W_SPLITS],
            reprefixed: [0; W_SPLITS],
        }
    }

    /// Une fenêtre est ouverte.
    #[inline]
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// Ouvre : compteurs et drapeaux à zéro, tableaux laissés tels quels.
    #[inline]
    fn open(&mut self) {
        debug_assert!(!self.open);
        self.open = true;
        self.touched_all = false;
        self.moved_all = false;
        self.reprefixed_all = false;
        self.dead_lost = false;
        self.n_touched = 0;
        self.n_dead = 0;
        self.n_moved = 0;
        self.n_reprefixed = 0;
        self.scoped = None;
    }

    #[inline]
    fn push_touched(&mut self, tag: u64) {
        let n = self.n_touched as usize;
        if n < W_KEYS {
            self.touched[n] = tag;
            self.n_touched += 1;
        } else {
            self.touched_all = true;
        }
    }

    #[inline]
    fn is_touched(&self, tag: u64) -> bool {
        self.touched_all || self.touched[..self.n_touched as usize].contains(&tag)
    }

    #[inline]
    fn push_dead(&mut self, loc: Loc) {
        let n = self.n_dead as usize;
        if n < W_KEYS {
            self.dead[n] = loc;
            self.n_dead += 1;
        } else {
            self.dead_lost = true;
        }
    }

    #[inline]
    fn is_moved(&self, node: u32) -> bool {
        self.moved_all || self.moved[..self.n_moved as usize].contains(&node)
    }

    #[inline]
    fn is_reprefixed(&self, node: u32) -> bool {
        self.reprefixed_all || self.reprefixed[..self.n_reprefixed as usize].contains(&node)
    }

    /// `split_child` a raccourci le préfixe de `idx`.
    pub(crate) fn prefix_cut(&mut self, idx: u32) {
        let n = self.n_reprefixed as usize;
        if n < W_SPLITS {
            self.reprefixed[n] = idx;
            self.n_reprefixed += 1;
        } else {
            self.reprefixed_all = true;
        }
    }

    /// `split_leaf` a déplacé la feuille `from` en `to` : seul déplacement de
    /// valeur possible dans une fenêtre.
    pub(crate) fn leaf_moved(&mut self, from: Loc, to: Loc) {
        let n = self.n_moved as usize;
        if n < W_SPLITS {
            self.moved[n] = from.node;
            self.n_moved += 1;
        } else {
            self.moved_all = true;
        }
        for d in &mut self.dead[..self.n_dead as usize] {
            if *d == from {
                *d = to;
            }
        }
    }
}

/// Empreinte d'une clé : une collision ne coûte qu'une redescente.
#[inline]
fn key_tag(key: &[u8]) -> u64 {
    let mut h = 0x9E37_79B9_7F4A_7C15u64 ^ key.len() as u64;
    for c in key.chunks(8) {
        let mut b = [0u8; 8];
        b[..c.len()].copy_from_slice(c);
        h = (h ^ u64::from_le_bytes(b)).wrapping_mul(0x0000_0100_0000_01B3).rotate_left(29);
    }
    h
}

impl OxidArt {
    /// Phase 1 : descentes de `keys` en AMAC, lecture pure. `hints[i]` reçoit
    /// l'emplacement de la valeur de `keys[i]` (préchargée), expirée ou non.
    pub fn amac_descend(&self, keys: &[&[u8]], lanes: usize, hints: &mut [Hint]) {
        let n = keys.len();
        debug_assert_eq!(hints.len(), n);
        if n == 0 {
            return;
        }
        let k = lanes.clamp(1, PREFETCH_BATCH).min(n);
        let root = crate::KEYS;
        let mut idx = [root; PREFETCH_BATCH];
        let mut cursor = [0usize; PREFETCH_BATCH];
        let mut step = [Step::Enter; PREFETCH_BATCH];
        let mut found = [NOT_FOUND; PREFETCH_BATCH];
        let mut key_of = [0usize; PREFETCH_BATCH];
        for (s, slot) in key_of[..k].iter_mut().enumerate() {
            *slot = s;
        }
        let (mut issued, mut active) = (k, k);
        while active > 0 {
            for s in 0..k {
                let key = keys[key_of[s]];
                let next = match step[s] {
                    Step::Done => continue,
                    Step::Enter => self.batch_enter(key, &mut idx[s], &mut cursor[s], &mut found[s]),
                    Step::Entry(e) => self.batch_entry(key, &mut idx[s], &mut cursor[s], e as usize, &mut found[s]),
                    Step::LeafSfx(e) => {
                        self.batch_leaf(key, idx[s], cursor[s], e as usize, &mut found[s]);
                        Step::Done
                    }
                };
                if !matches!(next, Step::Done) {
                    step[s] = next;
                    continue;
                }
                hints[key_of[s]] = Hint { found: found[s] };
                if issued < n {
                    key_of[s] = issued;
                    (idx[s], cursor[s], step[s], found[s]) = (root, 0, Step::Enter, NOT_FOUND);
                    issued += 1;
                } else {
                    step[s] = Step::Done;
                    active -= 1;
                }
            }
        }
    }

    /// Phase 1 bis, après [`amac_descend`](Self::amac_descend) et seulement si
    /// des commandes portent un champ dans un trie valart ([`Hint::has_tree`]) :
    /// descentes préchargées des champs de Hash et membres de Set `(indice de la
    /// clé, champ)`, en AMAC, lecture pure. Rien n'est gardé : l'exécution refait
    /// sa descente dans le conteneur, cache chaud. À part de `amac_descend`, dont
    /// la boucle ne paie rien pour les commandes sans champ. Petit bloc : rien
    /// (mesuré perdant, l'exécution superpose déjà ses défauts).
    pub fn amac_fields(&self, items: &[(Hint, &[u8], ZProbe)], lanes: usize) {
        let mut touch = [ZTouch::NONE; PREFETCH_BATCH];
        self.amac_fields_touch(items, lanes, &mut touch);
    }

    /// [`amac_fields`](Self::amac_fields), et les lignes de chaque ZSet à recharger
    /// avant l'exécution ([`ZTouch`], `touch[i]` pour `items[i]`).
    pub fn amac_fields_touch(&self, items: &[(Hint, &[u8], ZProbe)], lanes: usize, touch: &mut [ZTouch]) {
        let n = items.len();
        assert!(touch.len() >= n);
        if n == 0 {
            return;
        }
        let k = lanes.clamp(1, PREFETCH_BATCH).min(n);
        let mut step = [FieldStep::Done; PREFETCH_BATCH];
        let mut idx = [0u32; PREFETCH_BATCH];
        // hash du champ (trie, index du ZSet)
        let mut fh = [0u64; PREFETCH_BATCH];
        // ZSet : idx de son en-tête, score de la descente du B+tree
        let mut zidx = [0u32; PREFETCH_BATCH];
        let mut zscore = [0u64; PREFETCH_BATCH];
        let mut item_of = [0usize; PREFETCH_BATCH];
        let (mut issued, mut active) = (0, 0);
        // une voie libre prend l'élément suivant (indice trouvé seulement)
        let issue = |s: usize, issued: &mut usize, item_of: &mut [usize], step: &mut [FieldStep]| -> bool {
            while *issued < n {
                let i = *issued;
                *issued += 1;
                if items[i].0.has_tree() {
                    self.prefetch_hint_node(items[i].0);
                    item_of[s] = i;
                    step[s] = FieldStep::Start;
                    return true;
                }
            }
            false
        };
        for s in 0..k {
            active += issue(s, &mut issued, &mut item_of, &mut step) as usize;
        }
        while active > 0 {
            for s in 0..k {
                let (hint, field, zp) = items[item_of[s]];
                step[s] = match step[s] {
                    FieldStep::Done => continue,
                    FieldStep::Start => self.field_start(hint.found, field, &mut idx[s], &mut fh[s]),
                    FieldStep::Tree { set, mut depth, mut ovf } => {
                        if valart().probe_step(set, fh[s], &mut idx[s], &mut depth, &mut ovf) {
                            FieldStep::Done
                        } else {
                            FieldStep::Tree { set, depth, ovf }
                        }
                    }
                    z => {
                        let lane = Lane { idx: &mut idx[s], fh: &mut fh[s], zidx: &mut zidx[s], zscore: &mut zscore[s] };
                        crate::zset::amac::step(z, field, zp, lane, &mut touch[item_of[s]])
                    }
                };
                if matches!(step[s], FieldStep::Done) && !issue(s, &mut issued, &mut item_of, &mut step) {
                    active -= 1;
                }
            }
        }
    }

    /// Trie de l'indice (nœud oxidart en cache) : précharge sa racine.
    #[inline]
    fn field_start(&self, found: u64, field: &[u8], idx: &mut u32, fh: &mut u64) -> FieldStep {
        let (tag, val, _) = self.loc_value(decode(found));
        if tag == Tag::ZSet {
            // SAFETY: ZSet ⇒ champ idx actif.
            *idx = unsafe { val.idx };
            crate::value::prefetch_zset(*idx);
            return FieldStep::ZHead;
        }
        if !matches!(tag, Tag::Hash | Tag::Set) {
            return FieldStep::Done;
        }
        // SAFETY: Hash / Set ⇒ champ idx actif.
        let root = unsafe { val.idx };
        valart().prefetch_root(root);
        *idx = root;
        *fh = valart().probe_hash(field);
        FieldStep::Tree { set: tag == Tag::Set, depth: 0, ovf: false }
    }

    /// Phase 2, en avance sur l'exécution : précharge le nœud de l'indice
    /// (les premiers de la fenêtre ont pu quitter la L1 pendant les autres
    /// descentes).
    #[inline]
    pub fn prefetch_hint_node(&self, hint: Hint) {
        if is_hit(hint.found) {
            prefetch_node(self, decode(hint.found).node);
        } else if hint.found != NOT_FOUND {
            prefetch_node(self, (hint.found >> 16) as u32);
        }
    }

    /// Comme [`prefetch_hint_node`](Self::prefetch_hint_node), pour la valeur
    /// (le nœud doit déjà être en cache : une recherche du radix).
    #[inline]
    pub fn prefetch_hint_value(&self, hint: Hint) {
        if !is_hit(hint.found) {
            return;
        }
        let loc = decode(hint.found);
        let node = self.node(loc.node);
        match loc.slot {
            Slot::SelfVal if node.has_val() => prefetch_value(node.tag, &node.val),
            // une feuille déplacée par un split : rien à précharger
            Slot::Leaf(r) => {
                if let Some(EntryRef::Leaf { tag, val, .. }) = node.get(r) {
                    prefetch_value(tag, val);
                }
            }
            Slot::SelfVal => {}
        }
    }

    /// Phase 2 : ouvre la fenêtre (voir l'en-tête du moteur).
    #[inline]
    pub fn begin_window(&mut self) {
        self.window.open();
    }

    /// Une fenêtre est ouverte.
    #[inline]
    pub fn in_window(&self) -> bool {
        self.window.open
    }

    /// Ferme la fenêtre : retire les valeurs mortes encore expirées (une
    /// valeur recréée entre-temps est vivante : sautée). Par nœud, toutes ses
    /// valeurs mortes puis une seule normalisation (ce qui remonte n'est pas
    /// en attente) ; les ancêtres d'abord : une normalisation ne déplace que
    /// vers le haut, et la fusion avec un enfant garde l'idx de l'enfant, donc
    /// aucune valeur en attente ne bouge. Le garde-fou `is_occupied` ne devrait
    /// jamais servir ; on ne retire de toute façon qu'une valeur expirée.
    pub fn end_window(&mut self) {
        if !self.window.open {
            return;
        }
        // fermée d'abord : `take_loc` et `normalize` travaillent hors fenêtre
        self.window.open = false;
        self.window.scoped = None;
        let n = self.window.n_dead as usize;
        if n == 0 {
            return;
        }
        let depth = |art: &OxidArt, mut x: u32| {
            let mut d = 0u32;
            while x >= crate::ROOTS {
                x = art.node(x).parent_idx;
                d += 1;
            }
            d
        };
        // nœuds par profondeur croissante, sans doublon, dans le tampon de `touched`
        // (inutile une fois la fenêtre fermée)
        for i in 0..n {
            let x = self.window.dead[i].node;
            self.window.touched[i] = (depth(self, x) as u64) << 32 | x as u64;
        }
        let keys = &mut self.window.touched[..n];
        keys.sort_unstable();
        let mut m = 0;
        for i in 0..n {
            if m == 0 || keys[i] != keys[m - 1] {
                keys[m] = keys[i];
                m += 1;
            }
        }
        for j in 0..m {
            let x = self.window.touched[j] as u32;
            if !self.map.is_occupied(x) {
                continue;
            }
            let mut took = false;
            for i in 0..n {
                let loc = self.window.dead[i];
                if loc.node != x {
                    continue;
                }
                let node = self.node(x);
                let exp = match loc.slot {
                    Slot::SelfVal if node.has_val() => node.exp_and_radix.exp(),
                    Slot::Leaf(r) => match node.get(r) {
                        Some(EntryRef::Leaf { ttl, .. }) => ttl,
                        _ => continue,
                    },
                    Slot::SelfVal => continue,
                };
                if is_expired(exp, self.now) {
                    drop(self.take_loc(loc));
                    took = true;
                }
            }
            if took {
                self.normalize(x);
            }
        }
        #[cfg(debug_assertions)]
        if !self.window.dead_lost {
            self.assert_no_dead();
        }
    }

    /// Debug : aucune valeur marquée morte (`exp = 0`) ne reste dans l'arbre.
    #[cfg(debug_assertions)]
    fn assert_no_dead(&self) {
        if self.len() > 5000 {
            return;
        }
        let mut path = Vec::new();
        self.walk(crate::KEYS, &mut path, |k: &[u8], _, _, exp: Option<u64>| {
            assert_ne!(exp, Some(0), "valeur morte restée après end_window : {}", k.escape_ascii());
        });
    }

    /// Retire la valeur à `loc` si la forme de l'arbre n'en dépend pas ;
    /// sinon la laisse (expirée) pour [`end_window`](Self::end_window).
    pub(crate) fn remove_in_window(&mut self, loc: Loc) {
        let node = self.node(loc.node);
        if loc.node == crate::KEYS || node.len() + node.has_val() as usize > 2 {
            // la forme reste canonique : pas de `normalize`
            drop(self.take_loc(loc));
            return;
        }
        if !is_expired(self.loc_value(loc).2, self.now) {
            self.set_loc_exp(loc, Some(0));
        }
        debug_assert!(self.window.open, "remove_in_window hors fenêtre");
        self.window.push_dead(loc);
    }

    /// Note que la présence de `key` a changé (ajout, suppression) ou que son
    /// indice n'a pas servi.
    #[inline]
    pub(crate) fn touch(&mut self, key: &[u8]) {
        if self.window.open {
            self.window.push_touched(key_tag(key));
        }
    }

    /// `Some(emplacement ou absence)` si l'indice est encore valable.
    fn resolve(&mut self, key: &[u8], hint: Hint) -> Option<Option<Loc>> {
        let w = &self.window;
        debug_assert!(w.open, "indice AMAC hors fenêtre");
        let touched = (w.n_touched != 0 || w.touched_all) && w.is_touched(key_tag(key));
        let loc = is_hit(hint.found).then(|| decode(hint.found));
        let moved = matches!(loc, Some(Loc { node, slot: Slot::Leaf(_) }) if w.is_moved(node));
        if touched || moved {
            self.amac_stats.redescents += 1;
            return None;
        }
        self.amac_stats.cmds += 1;
        debug_assert_eq!(loc, self.locate(key), "indice AMAC faux pour {}", key.escape_ascii());
        Some(loc)
    }

    /// Point d'insertion d'une clé absente que [`resolve`](Self::resolve) a
    /// validée (`Some(None)`) : `(nœud, octets consommés)` d'où `set_raw` peut
    /// reprendre, sauf si le préfixe de ce nœud a été coupé dans la fenêtre.
    fn insert_point(&self, hint: Hint) -> Option<(u32, usize)> {
        if is_hit(hint.found) || hint.found == NOT_FOUND {
            return None;
        }
        let idx = (hint.found >> 16) as u32;
        debug_assert!(self.window.open, "indice AMAC hors fenêtre");
        (!self.window.is_reprefixed(idx)).then_some((idx, (hint.found & 0xFFFF) as usize))
    }

    /// Emplacement de `key`, expirée ou non : l'indice s'il vaut encore,
    /// sinon une descente.
    fn hinted_loc(&mut self, key: &[u8], hint: Hint) -> Option<Loc> {
        match self.resolve(key, hint) {
            Some(loc) => loc,
            None => self.locate(key),
        }
    }

    /// `live_loc` dans la fenêtre : une valeur expirée est retirée par
    /// `remove_in_window` (sauf pendant une save) et vue absente.
    pub(crate) fn live_hinted(&mut self, key: &[u8], hint: Hint) -> Option<Loc> {
        let loc = self.hinted_loc(key, hint)?;
        if is_expired(self.loc_value(loc).2, self.now) {
            self.drop_expired(loc, key);
            return None;
        }
        Some(loc)
    }

    /// Exécute `f` avec l'indice de `key` : pendant `f`, toute recherche de
    /// `key` par `live_loc` (donc `get_ref`, `value_mut`, et les commandes Hash,
    /// Set, ZSet) part de l'indice. Les autres accès restent sûrs dans la
    /// fenêtre (`set_raw` note la clé, `del` et les expirées croisées passent
    /// par `remove_in_window`) ; une suppression qui changerait la forme
    /// déclenche le `debug_assert` de `normalize`.
    pub fn with_hint<R>(&mut self, key: &[u8], hint: Hint, f: impl FnOnce(&mut OxidArt) -> R) -> R {
        debug_assert!(self.window.open, "with_hint hors fenêtre");
        debug_assert!(self.window.scoped.is_none());
        self.window.scoped = Some((key.as_ptr(), key.len(), hint));
        let r = f(self);
        self.window.scoped = None;
        r
    }

    /// L'indice de [`with_hint`](Self::with_hint), si `key` est sa clé.
    #[inline]
    pub(crate) fn scoped_hint(&self, key: &[u8]) -> Option<Hint> {
        // `scoped` n'est posé que fenêtre ouverte, pendant `with_hint`
        let (ptr, len, hint) = self.window.scoped?;
        // SAFETY: `with_hint` emprunte la clé pendant tout `f`, seul moment où
        // `scoped` est posé.
        (len == key.len() && unsafe { core::slice::from_raw_parts(ptr, len) } == key).then_some(hint)
    }

    // Les commandes avec l'indice de `amac_descend`, dans une fenêtre ouverte :
    // mêmes réponses et mêmes effets que leur version sans indice.

    /// [`get`](Self::get).
    pub fn get_hinted(&mut self, key: &[u8], hint: Hint) -> Option<Value> {
        // `live_hinted` en ligne : une seule lecture de la valeur
        let loc = self.hinted_loc(key, hint)?;
        let (tag, val, exp) = self.loc_value(loc);
        if is_expired(exp, self.now) {
            self.drop_expired(loc, key);
            return None;
        }
        #[cfg(feature = "eviction")]
        crate::value::touch_raw(tag, val);
        // SAFETY: tag != None (valeur trouvée).
        Some(unsafe { value_from_raw_ref(tag, val) })
    }

    /// Une clé de MGET : la valeur string par référence (`None` : absente,
    /// expirée ou pas une string), sans clone.
    pub fn str_hinted(&mut self, key: &[u8], hint: Hint) -> Option<RangeVal<'_>> {
        let loc = self.hinted_loc(key, hint)?;
        if is_expired(self.loc_value(loc).2, self.now) {
            self.drop_expired(loc, key);
            return None;
        }
        let (tag, val, exp) = self.loc_value(loc);
        #[cfg(feature = "eviction")]
        crate::value::touch_raw(tag, val);
        str_val(tag, val, exp, self.now)
    }

    /// EXISTS d'une clé.
    pub fn exists_hinted(&mut self, key: &[u8], hint: Hint) -> bool {
        self.live_hinted(key, hint).is_some()
    }

    /// [`get_ttl`](Self::get_ttl) (une expirée reste en place, comme sans indice).
    pub fn ttl_hinted(&mut self, key: &[u8], hint: Hint) -> TtlResult {
        let Some(loc) = self.hinted_loc(key, hint) else {
            return TtlResult::KeyNotExist;
        };
        match self.loc_value(loc).2 {
            Some(exp) if is_expired(Some(exp), self.now) => TtlResult::KeyNotExist,
            Some(exp) => TtlResult::KeyWithTtl(exp - self.now),
            None => TtlResult::KeyWithoutTtl,
        }
    }

    /// [`expire`](Self::expire) : l'échéance change sur place.
    pub fn expire_hinted(&mut self, key: &[u8], ttl: core::time::Duration, hint: Hint) -> bool {
        let Some(loc) = self.hinted_loc(key, hint) else {
            return false;
        };
        if is_expired(self.loc_value(loc).2, self.now) {
            return false;
        }
        self.set_loc_exp(loc, Some(self.now.saturating_add(crate::ttl_ms(ttl))));
        true
    }

    /// [`persist`](Self::persist).
    pub fn persist_hinted(&mut self, key: &[u8], hint: Hint) -> bool {
        let Some(loc) = self.hinted_loc(key, hint) else {
            return false;
        };
        let exp = self.loc_value(loc).2;
        if exp.is_none() || is_expired(exp, self.now) {
            return false;
        }
        self.set_loc_exp(loc, None);
        true
    }

    /// [`incrby`](Self::incrby) : une clé présente change sur place.
    pub fn incrby_hinted(&mut self, key: &[u8], delta: i64, hint: Hint) -> Result<i64, CounterError> {
        if let Some(loc) = self.live_hinted(key, hint) {
            return Ok(self.val_mut_at(loc).incr(delta)?);
        }
        self.set_raw(key, RawVal::from_value(Value::Int(delta)), None, None);
        Ok(delta)
    }

    /// [`del`](Self::del).
    pub fn del_hinted(&mut self, key: &[u8], hint: Hint) -> bool {
        let Some(loc) = self.hinted_loc(key, hint) else {
            return false;
        };
        let live = !is_expired(self.loc_value(loc).2, self.now);
        self.remove_in_window(loc);
        self.touch(key);
        live
    }

    /// [`set_cond`](Self::set_cond) : une clé présente est écrasée sur place,
    /// sans descente ; une clé absente est insérée depuis le point où la phase 1
    /// s'est arrêtée.
    pub fn set_cond_hinted(
        &mut self,
        key: &[u8],
        ttl: Option<core::time::Duration>,
        val: Value,
        if_exists: Option<bool>,
        hint: Hint,
    ) -> bool {
        let exp = ttl.map(|d| self.now.saturating_add(crate::ttl_ms(d)));
        let raw = RawVal::from_value(val);
        let loc = match self.resolve(key, hint) {
            Some(Some(loc)) => loc,
            Some(None) => {
                let (idx, cur) = self.insert_point(hint).unwrap_or((crate::KEYS, 0));
                return self.set_raw_from(key, idx, cur, raw, exp, if_exists);
            }
            // indice inutilisable : descente normale
            None => return self.set_raw(key, raw, exp, if_exists),
        };
        let live = !is_expired(self.loc_value(loc).2, self.now);
        if !if_exists.is_none_or(|want| want == live) {
            return false;
        }
        self.write_at(loc, raw, exp);
        true
    }
}

// ── Lectures à plusieurs clés ────────────────────────────────────────────────

const _: () = {
    assert!(size_of::<Option<RangeVal<'static>>>() == size_of::<Option<OwnedVal>>());
    assert!(align_of::<Option<RangeVal<'static>>>() == align_of::<Option<OwnedVal>>());
};

impl OxidArt {
    /// MGET par références : la valeur string de chaque clé, dans l'ordre
    /// (`None` : absente, expirée ou pas une string, comme Redis).
    ///
    /// Descentes entrelacées par paquets de [`PREFETCH_BATCH`] (les miss des
    /// clés se chevauchent), valeurs préchargées, aucune seconde descente.
    /// Lecture pure : rien n'est cloné (pas de refcount) ni supprimé. Une clé
    /// expirée est vue absente et sa position ajoutée à `expired` : après avoir
    /// relâché les références, [`purge_expired`](Self::purge_expired) la
    /// supprime (suppression à la volée, comme GET).
    pub fn mget_ref<'a>(&'a self, keys: &[&[u8]], expired: &mut Vec<u32>) -> Vec<Option<RangeVal<'a>>> {
        let mut out = Vec::with_capacity(keys.len());
        let mut found = [NOT_FOUND; PREFETCH_BATCH];
        for (c, chunk) in keys.chunks(PREFETCH_BATCH).enumerate() {
            let found = &mut found[..chunk.len()];
            self.descend_batch(chunk, found);
            for (i, &x) in found.iter().enumerate() {
                if !is_hit(x) {
                    out.push(None);
                    continue;
                }
                let (tag, val, exp) = self.loc_value(decode(x));
                if is_expired(exp, self.now) {
                    expired_push(expired, c, i);
                }
                out.push(str_val(tag, val, exp, self.now));
            }
        }
        out
    }

    /// Supprime les clés expirées repérées par [`mget_ref`](Self::mget_ref) ou
    /// [`exists_count`](Self::exists_count) (`expired` = positions dans `keys`).
    /// Revérifie chaque clé (elle a pu être réécrite entre-temps) ; pendant une
    /// save, ne supprime rien (comme GET).
    pub fn purge_expired(&mut self, keys: &[&[u8]], expired: &[u32]) {
        for &pos in expired {
            let _ = self.live_loc(keys[pos as usize]);
        }
    }

    /// Comme [`mget_ref`](Self::mget_ref), en valeurs possédées (refcount +1)
    /// qui survivent à l'emprunt de l'arbre. Conversion sur place, sans
    /// nouvelle allocation ; les clés expirées croisées sont supprimées.
    pub fn mget_owned(&mut self, keys: &[&[u8]]) -> Vec<Option<OwnedVal>> {
        let mut expired = Vec::new();
        let owned = Self::to_owned_vals(self.mget_ref(keys, &mut expired));
        if !expired.is_empty() {
            self.purge_expired(keys, &expired);
        }
        owned
    }

    fn to_owned_vals(v: Vec<Option<RangeVal<'_>>>) -> Vec<Option<OwnedVal>> {
        let v = core::mem::ManuallyDrop::new(v);
        let (ptr, len, cap) = (v.as_ptr() as *mut Option<RangeVal<'_>>, v.len(), v.capacity());
        let dst = ptr as *mut Option<OwnedVal>;
        for i in 0..len {
            // SAFETY: même schéma que `RangeOut::into_owned` : case i lue en
            // ancien type puis réécrite en nouveau type de même taille/alignement
            // (const assert) ; clone = refcount +1, sans panique possible.
            unsafe {
                let owned = match ptr.add(i).read() {
                    None => None,
                    Some(RangeVal::Bytes(b)) => Some(OwnedVal::Bytes(b.clone())),
                    Some(RangeVal::Int(n)) => Some(OwnedVal::Int(n)),
                };
                dst.add(i).write(owned);
            }
        }
        // SAFETY: même allocation, `len` cases converties.
        unsafe { Vec::from_raw_parts(dst, len, cap) }
    }

    /// EXISTS : nombre de `keys` présentes et non expirées (tout type ; une clé
    /// répétée compte autant de fois). Descentes entrelacées, lecture pure ;
    /// les positions des clés expirées vont dans `expired` (voir
    /// [`purge_expired`](Self::purge_expired)).
    pub fn exists_count(&self, keys: &[&[u8]], expired: &mut Vec<u32>) -> usize {
        let mut found = [NOT_FOUND; PREFETCH_BATCH];
        let mut n = 0;
        for (c, chunk) in keys.chunks(PREFETCH_BATCH).enumerate() {
            let found = &mut found[..chunk.len()];
            self.descend_batch(chunk, found);
            for (i, &x) in found.iter().enumerate() {
                if !is_hit(x) {
                    continue;
                }
                if is_expired(self.loc_value(decode(x)).2, self.now) {
                    expired_push(expired, c, i);
                } else {
                    n += 1;
                }
            }
        }
        n
    }
}

#[inline]
fn expired_push(expired: &mut Vec<u32>, chunk: usize, i: usize) {
    expired.push((chunk * PREFETCH_BATCH + i) as u32);
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    #[allow(unused_imports)]
    use std::{dbg, eprintln, print, println, thread_local};
    use radixox_lib::shared_byte::SharedByte;

    use crate::OxidArt;
    use crate::value::Value;

    fn val(s: &str) -> Value {
        Value::String(SharedByte::from_str(s))
    }

    /// Formes variées (overflow léger et huge, compressions longues sur le
    /// tas, préfixes, clé vide, absentes) : pas de panique, arbre inchangé.
    #[test]
    fn prefetch_keys_shapes_leave_tree_intact() {
        let mut art = OxidArt::new();
        let mut keys: Vec<String> = Vec::new();
        for i in 0..2000 {
            keys.push(format!("user:{i}"));
        }
        for c in 33u8..127 {
            keys.push(format!("k{}", c as char));
        }
        keys.push("a-very-long-compressed-path-well-beyond-seven-bytes:1".into());
        keys.push("a-very-long-compressed-path-well-beyond-seven-bytes:2".into());
        keys.push("ab".into());
        for k in &keys {
            art.set(SharedByte::from_str(k), val(k));
        }
        let mut probes: Vec<String> = keys.clone();
        probes.extend(["", "missing", "user:", "user:99999", "a-very-long", "a-very-long-compressed-path-x"].map(String::from));
        for chunk in probes.chunks(crate::PREFETCH_BATCH + 3) {
            let refs: Vec<&[u8]> = chunk.iter().map(|s| s.as_bytes()).collect();
            art.prefetch_keys(&refs);
        }
        for k in &keys {
            assert_eq!(art.get(k.as_bytes()).and_then(|v| v.as_bytes()).as_deref(), Some(k.as_bytes()));
        }
        assert!(art.get(b"missing").is_none());
    }

    /// mget_ref / mget_owned / exists_count == get clé par clé : absentes,
    /// expirées, hash (non string), Int, clé vide, doublons, > PREFETCH_BATCH.
    #[test]
    fn multi_key_reads_match_get() {
        use crate::krange::{OwnedVal, RangeVal};
        let mut art = OxidArt::new();
        art.set_now(1_000);
        for i in 0..300 {
            let k = format!("user:{i}");
            match i % 6 {
                0 => art.set(SharedByte::from_str(&k), Value::Int(i)),
                1 => {
                    let _ = art.cmd_hset(k.as_bytes(), &[(SharedByte::from_str("f"), SharedByte::from_str("v"))], None);
                }
                2 => art.set_ttl(SharedByte::from_str(&k), core::time::Duration::from_millis(5), val(&k)),
                _ => art.set(SharedByte::from_str(&k), val(&k)),
            }
        }
        art.set(SharedByte::from_str(""), val("root"));
        art.set_now(1_000 + 10_000); // les clés à TTL de 5 s sont expirées
        let mut probes: Vec<String> = (0..330).map(|i| format!("user:{i}")).collect();
        probes.extend(["", "user:", "user:7", "nope"].map(String::from));
        let refs: Vec<&[u8]> = probes.iter().map(|s| s.as_bytes()).collect();

        let want: Vec<Option<Vec<u8>>> = refs
            .iter()
            .map(|k| art.clone_get_for_test(k))
            .collect();
        assert_eq!(want[2], None, "user:2 (TTL) doit être expirée");
        assert_eq!(want[1], None, "user:1 est un hash");
        assert_eq!(want[3].as_deref(), Some(&b"user:3"[..]));
        assert_eq!(want[0].as_deref(), Some(&b"0"[..]));
        assert_eq!(want[330].as_deref(), Some(&b"root"[..]));
        let mut expired = Vec::new();
        let got: Vec<Option<Vec<u8>>> = art
            .mget_ref(&refs, &mut expired)
            .into_iter()
            .map(|v| v.map(|v| match v {
                RangeVal::Bytes(b) => b.as_slice().to_vec(),
                RangeVal::Int(n) => n.to_string().into_bytes(),
            }))
            .collect();
        assert_eq!(got, want);
        let want_expired: Vec<u32> = (0..330).filter(|i| i % 6 == 2 && *i < 300).collect();
        assert_eq!(expired, want_expired);
        let mut expired2 = Vec::new();
        let exists = refs.iter().filter(|k| art.exists_for_test(k)).count();
        assert_eq!(art.exists_count(&refs, &mut expired2), exists);
        assert_eq!(expired2, want_expired);
        let nodes_before = art.node_count();
        let owned: Vec<Option<Vec<u8>>> = art
            .mget_owned(&refs)
            .into_iter()
            .map(|v| v.map(|v| match v {
                OwnedVal::Bytes(b) => b.as_slice().to_vec(),
                OwnedVal::Int(n) => n.to_string().into_bytes(),
            }))
            .collect();
        assert_eq!(owned, want);
        // mget_owned a supprimé les 50 valeurs expirées croisées (souvent des
        // feuilles inline : le nombre de nœuds ne baisse pas forcément)
        assert!(art.node_count() <= nodes_before);
        art.check();
        let mut expired3 = Vec::new();
        art.mget_ref(&refs, &mut expired3);
        assert!(expired3.is_empty(), "plus aucune expirée : {expired3:?}");
        assert_eq!(art.mget_owned(&refs).len(), refs.len());
    }

    /// AMAC contre l'arbre ordinaire : GET / SET (avec ou sans TTL) / SET NX /
    /// DEL tirés sur des clés à préfixes partagés (splits, nouvelles clés,
    /// suppressions et expirations en pleine fenêtre), 1 à 64 voies. Les
    /// indices utilisés sont vérifiés dans `resolve` ; l'arbre est canonique
    /// après chaque fenêtre.
    /// Listes de la fenêtre saturées (tableaux fixes, W_KEYS / W_SPLITS) : replis sans
    /// mémoire de plus, mêmes réponses que sans indice.
    #[test]
    fn amac_window_overflow_falls_back() {
        use super::{PREFETCH_BATCH, W_KEYS, W_SPLITS};
        let mut a = OxidArt::new();
        let mut b = OxidArt::new();
        a.set_now(1000);
        b.set_now(1000);
        // paires `p{i}:x` / `p{i}:y` : un nœud à deux feuilles chacune, la suppression
        // d'une d'elles est mise en attente (dead) ; `r{i}:abcd…` : préfixe long à couper
        let n = W_KEYS + 40;
        for i in 0..n {
            for k in [format!("p{i}:x"), format!("p{i}:y"), format!("r{i}:abcdefgh1"), format!("r{i}:abcdefgh2")] {
                a.set_cond(k.as_bytes(), None, val("v"), None);
                b.set_cond(k.as_bytes(), None, val("v"), None);
            }
            // une feuille seule à suffixe : la clé voisine la fera descendre (split_leaf)
            for k in [format!("q{i}:leaf")] {
                a.set_cond(k.as_bytes(), None, val("v"), None);
                b.set_cond(k.as_bytes(), None, val("v"), None);
            }
        }
        // ops : (0 = DEL, 1 = SET, 2 = GET)
        let mut ops: Vec<(u8, String)> = Vec::new();
        for i in 0..n {
            ops.push((0, format!("p{i}:x")));
            ops.push((1, format!("q{i}:lex")));
            ops.push((1, format!("r{i}:abcZ")));
        }
        for i in 0..n {
            for k in [format!("p{i}:x"), format!("p{i}:y"), format!("q{i}:leaf"), format!("q{i}:lex"), format!("r{i}:abcdefgh1"), format!("r{i}:abcZ")] {
                ops.push((2, k));
            }
        }
        for chunk in ops.chunks(PREFETCH_BATCH * 8) {
            let keys: Vec<&[u8]> = chunk.iter().map(|(_, k)| k.as_bytes()).collect();
            let mut hints = vec![super::Hint::NONE; keys.len()];
            for (ks, hs) in keys.chunks(PREFETCH_BATCH).zip(hints.chunks_mut(PREFETCH_BATCH)) {
                a.amac_descend(ks, 16, hs);
            }
            a.begin_window();
            let got: Vec<String> = chunk
                .iter()
                .zip(&hints)
                .map(|((op, k), &h)| match op {
                    0 => format!("{}", a.del_hinted(k.as_bytes(), h)),
                    1 => format!("{}", a.set_cond_hinted(k.as_bytes(), None, val("w"), None, h)),
                    _ => format!("{:?}", a.clone_get_for_test(k.as_bytes())),
                })
                .collect();
            let w = &a.window;
            let saturated = (w.touched_all, w.moved_all, w.reprefixed_all, w.dead_lost);
            a.end_window();
            let want: Vec<String> = chunk
                .iter()
                .map(|(op, k)| match op {
                    0 => format!("{}", b.del(k.as_bytes())),
                    1 => format!("{}", b.set_cond(k.as_bytes(), None, val("w"), None)),
                    _ => format!("{:?}", b.clone_get_for_test(k.as_bytes())),
                })
                .collect();
            assert_eq!(got, want, "saturation {saturated:?}");
            if chunk[0].0 != 2 {
                assert_eq!(saturated, (true, true, true, true), "le test doit saturer chaque liste");
            }
        }
        let _ = W_SPLITS;
        a.assert_canonical();
        // valeurs mortes perdues : expirées, absentes ; le reste identique
        for i in 0..n {
            for k in [format!("p{i}:x"), format!("p{i}:y"), format!("q{i}:lex"), format!("r{i}:abcZ")] {
                assert_eq!(a.clone_get_for_test(k.as_bytes()), b.clone_get_for_test(k.as_bytes()), "{k}");
            }
        }
    }

    #[test]
    fn amac_matches_plain_tree() {
        use rand::{Rng, SeedableRng, rngs::StdRng};
        use radixox_lib::shared_byte::SharedByte;
        use core::time::Duration;
        // chaque commande avec indice, et sa version sans indice
        // 15..=18 : Hash / Set sous `with_hint`, champ préchargé par la phase 1
        // 19..=22 : ZSet (ZADD, ZSCORE, ZREM, ZINCRBY), chaînes de `zset::amac`
        fn zs(v: &crate::value::Value) -> f64 {
            match v {
                crate::value::Value::String(b) => b.len() as f64 % 7.0,
                _ => 3.0,
            }
        }
        fn hinted(art: &mut OxidArt, op: u8, k: &[u8], f: &str, v: &str, h: super::Hint) -> String {
            let ttl = Some(Duration::from_millis(1));
            let (fb, vb) = (SharedByte::from_str(f), SharedByte::from_str(v));
            let v = val(v);
            match op {
                15 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_hset(k, &[(fb, vb)], None))),
                16 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_hget(k, f.as_bytes()))),
                17 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_sadd(k, &[fb], None))),
                18 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_sismember(k, fb))),
                19 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_zadd(SharedByte::from_slice(k), &[(zs(&v), fb)], None))),
                20 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_zscore(k, fb))),
                21 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_zrem(k, &[fb]))),
                22 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_zincrby(SharedByte::from_slice(k), 1.5, fb))),
                23 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_hdel(k, &[fb]))),
                24 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_srem(k, &[fb]))),
                25 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_lpush(k, crate::lcommand::End::Left, &[fb], false))),
                26 => art.with_hint(k, h, |art| format!("{:?}", art.cmd_lpop(k, crate::lcommand::End::Right, 1))),
                27 => format!("{:?}", art.str_hinted(k, h).map(|v| match v {
                    crate::krange::RangeVal::Bytes(b) => b.as_slice().to_vec(),
                    crate::krange::RangeVal::Int(n) => n.to_string().into_bytes(),
                })),
                0..=2 => format!("{:?}", art.get_hinted(k, h)),
                3..=4 => format!("{}", art.set_cond_hinted(k, None, v, None, h)),
                5 => format!("{}", art.set_cond_hinted(k, ttl, v, None, h)),
                6 => format!("{}", art.set_cond_hinted(k, None, v, Some(false), h)),
                7 => format!("{}", art.set_cond_hinted(k, None, v, Some(true), h)),
                8..=9 => format!("{}", art.del_hinted(k, h)),
                10 => format!("{}", art.exists_hinted(k, h)),
                11 => format!("{:?}", art.ttl_hinted(k, h)),
                12 => format!("{}", art.expire_hinted(k, Duration::from_millis(2), h)),
                13 => format!("{}", art.persist_hinted(k, h)),
                _ => format!("{:?}", art.incrby_hinted(k, 3, h)),
            }
        }
        fn plain(art: &mut OxidArt, op: u8, k: &[u8], f: &str, v: &str) -> String {
            let ttl = Some(Duration::from_millis(1));
            let sb = SharedByte::from_slice(k);
            let (fb, vb) = (SharedByte::from_str(f), SharedByte::from_str(v));
            let v = val(v);
            match op {
                15 => format!("{:?}", art.cmd_hset(k, &[(fb, vb)], None)),
                16 => format!("{:?}", art.cmd_hget(k, f.as_bytes())),
                17 => format!("{:?}", art.cmd_sadd(k, &[fb], None)),
                18 => format!("{:?}", art.cmd_sismember(k, fb)),
                19 => format!("{:?}", art.cmd_zadd(SharedByte::from_slice(k), &[(zs(&v), fb)], None)),
                20 => format!("{:?}", art.cmd_zscore(k, fb)),
                21 => format!("{:?}", art.cmd_zrem(k, &[fb])),
                22 => format!("{:?}", art.cmd_zincrby(SharedByte::from_slice(k), 1.5, fb)),
                23 => format!("{:?}", art.cmd_hdel(k, &[fb])),
                24 => format!("{:?}", art.cmd_srem(k, &[fb])),
                25 => format!("{:?}", art.cmd_lpush(k, crate::lcommand::End::Left, &[fb], false)),
                26 => format!("{:?}", art.cmd_lpop(k, crate::lcommand::End::Right, 1)),
                27 => format!("{:?}", art.mget_owned(&[k])[0].as_ref().map(|v| match v {
                    crate::krange::OwnedVal::Bytes(b) => b.as_slice().to_vec(),
                    crate::krange::OwnedVal::Int(n) => n.to_string().into_bytes(),
                })),
                0..=2 => format!("{:?}", art.get(k)),
                3..=4 => format!("{}", art.set_cond(k, None, v, None)),
                5 => format!("{}", art.set_cond(k, ttl, v, None)),
                6 => format!("{}", art.set_cond(k, None, v, Some(false))),
                7 => format!("{}", art.set_cond(k, None, v, Some(true))),
                8..=9 => format!("{}", art.del(k)),
                10 => format!("{}", art.get(k).is_some()),
                11 => format!("{:?}", art.get_ttl(sb)),
                12 => format!("{}", art.expire(sb, Duration::from_millis(2))),
                13 => format!("{}", art.persist(sb)),
                _ => format!("{:?}", art.incrby(sb, 3)),
            }
        }
        for (seed, lanes) in [(1u64, 1usize), (2, 2), (3, 8), (4, 16), (5, 64)] {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut a = OxidArt::new();
            let mut b = OxidArt::new();
            // préfixes partagés courts (splits fréquents), et nœuds larges à
            // profondeurs variées (étapes de page)
            let key = |rng: &mut StdRng| -> Vec<u8> {
                if rng.gen_bool(0.5) {
                    let len = rng.gen_range(0..6);
                    let mut k = b"user:".to_vec();
                    k.extend((0..len).map(|_| b"abc"[rng.gen_range(0..3)]));
                    k
                } else {
                    let len = rng.gen_range(1..9);
                    let mut k = b"k:".to_vec();
                    k.extend((0..len).map(|i| b"abcdefghijklmnopqrst"[rng.gen_range(0..if i < 2 { 20 } else { 3 })]));
                    k
                }
            };
            for round in 0..1000u64 {
                // horloge à 0 les 100 premiers tours : la marque de mort doit valoir quand même
                a.set_now(round.saturating_sub(100));
                b.set_now(round.saturating_sub(100));
                let n = rng.gen_range(1..=64);
                // ZSet sur 4 clés à eux (assez de membres pour la grande forme), parfois
                // écrasées ou supprimées par les autres commandes
                let ops: Vec<(u8, Vec<u8>)> = (0..n)
                    .map(|_| {
                        let op = match rng.gen_range(0..34) {
                            o @ 0..=22 => o,
                            o @ 23..=28 => 23 + (o - 23) % 5,
                            _ => 22,
                        };
                        let k = if (19..=22).contains(&op) || rng.gen_ratio(1, 200) { format!("z{}", rng.gen_range(0..4)).into_bytes() } else { key(&mut rng) };
                        (op, k)
                    })
                    .collect();
                // 20 champs : au-delà de 8 le petit bloc passe en trie valart ; 400 membres
                // de ZSet : au-delà de 128 la petite forme passe en grande
                let fields: Vec<String> = (0..n)
                    .map(|i| if (19..=22).contains(&ops[i].0) { format!("m{}", rng.gen_range(0..400)) } else { format!("f{}", rng.gen_range(0..20)) })
                    .collect();
                // valeurs : entiers (INCRBY) ou texte
                let vals: Vec<String> =
                    (0..n).map(|i| if rng.gen_bool(0.3) { format!("{i}") } else { format!("{round}:{i}") }).collect();
                let keys: Vec<&[u8]> = ops.iter().map(|(_, k)| k.as_slice()).collect();
                let mut hints = vec![super::Hint::NONE; n];
                a.amac_descend(&keys, lanes, &mut hints);
                // préchargement seul : la chaîne n'a pas à correspondre à la commande ;
                // un ZSet sur cinq tire une chaîne de plage (rang ou score, REV, offset)
                let mut zp = |op: u8| match op {
                    _ if (19..=22).contains(&op) && rng.gen_ratio(1, 5) => {
                        if rng.gen_bool(0.5) {
                            super::ZProbe::Rank { start: rng.gen_range(-50..300), stop: rng.gen_range(-50..300), rev: rng.gen_bool(0.5) }
                        } else {
                            super::ZProbe::Score {
                                s: crate::zset::encode_score(rng.gen_range(0..5) as f64),
                                after_equal: rng.gen_bool(0.5),
                                rev: rng.gen_bool(0.5),
                                offset: rng.gen_range(0..40),
                                cnt: rng.gen_range(0..=super::RANK_AHEAD as u8),
                            }
                        }
                    }
                    19 => match rng.gen_range(0..3) {
                        0 => super::ZProbe::Add(2.0),
                        1 => super::ZProbe::AddNx(2.0),
                        _ => super::ZProbe::AddXx(2.0),
                    },
                    21 | 22 => super::ZProbe::Tree,
                    _ => super::ZProbe::Index,
                };
                let probe: Vec<(super::Hint, &[u8], super::ZProbe)> =
                    (0..n).filter(|&i| (15..=24).contains(&ops[i].0)).map(|i| (hints[i], fields[i].as_bytes(), zp(ops[i].0))).collect();
                a.amac_fields(&probe, lanes);
                a.begin_window();
                let got: Vec<String> = (0..n).map(|i| hinted(&mut a, ops[i].0, &ops[i].1, &fields[i], &vals[i], hints[i])).collect();
                a.end_window();
                let want: Vec<String> = (0..n).map(|i| plain(&mut b, ops[i].0, &ops[i].1, &fields[i], &vals[i])).collect();
                assert_eq!(got, want, "seed {seed} lanes {lanes} round {round}");
                assert_eq!(a.len(), b.len());
                a.assert_canonical();
            }
            let mut large = 0;
            crate::value::for_each_zset(|_, z| large += matches!(z, crate::zset::ZSet::Large(_)) as u32);
            eprintln!("seed {seed} : {large} ZSet en grande forme");
            let st = a.amac_stats;
            // peu de clés : une même clé revient souvent dans la fenêtre
            assert!(st.cmds > st.redescents && st.redescents > 0, "{st:?}");
        }
    }
}

#[cfg(test)]
mod purge_tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    #[allow(unused_imports)]
    use std::{dbg, eprintln, print, println, thread_local};
    use alloc::collections::BTreeMap;

    use radixox_lib::shared_byte::SharedByte;

    use crate::OxidArt;
    use crate::value::Value;

    impl OxidArt {
        /// Forme canonique : voir [`OxidArt::check`].
        pub(crate) fn assert_canonical(&self) -> usize {
            self.check()
        }
    }

    fn rng(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    fn listing(art: &OxidArt) -> Vec<(Vec<u8>, Vec<u8>)> {
        art.krange(b"", b"", usize::MAX, false)
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    crate::krange::RangeVal::Bytes(b) => b.as_slice().to_vec(),
                    crate::krange::RangeVal::Int(n) => n.to_string().into_bytes(),
                };
                (k.to_vec(), v)
            })
            .collect()
    }

    /// Le vérificateur détecte un nœud sans valeur à un seul enfant : c'est
    /// l'état intermédiaire pendant une save (suppression sans recompression).
    #[test]
    #[should_panic(expected = "non nécessaire")]
    fn assert_canonical_detects_uncompressed_node() {
        let mut art = OxidArt::new();
        art.set(SharedByte::from_str("ab"), Value::String(SharedByte::from_str("1")));
        art.set(SharedByte::from_str("abcd"), Value::String(SharedByte::from_str("2")));
        art.assert_canonical();
        // self-val de « ab » retirée sans normalisation : nœud à une seule entrée
        let loc = art.locate(b"ab").unwrap();
        let node = art.node_mut(loc.node);
        unsafe { crate::value::drop_raw(node.tag, &mut node.val) };
        node.tag = crate::value::Tag::None;
        art.assert_canonical();
    }

    /// Clés imbriquées (user:1 / user:10 / user:100 / user:1:x…) dont une
    /// partie expire au même instant ; purge par MGET / EXISTS en paquets
    /// mélangés avec doublons. L'arbre doit finir identique (valeurs, ordre,
    /// nombre de nœuds) à un arbre neuf construit avec les seules survivantes.
    #[test]
    fn purge_nested_expired_recompresses() {
        for round in 0..12u64 {
            let mut rnd = rng(0x51F1_5EED ^ (round * 0x9E37_79B9));
            let mut art = OxidArt::new();
            art.set_now(1_000);
            let mut live: BTreeMap<Vec<u8>, Value> = BTreeMap::new();
            let mut all: Vec<Vec<u8>> = Vec::new();
            let alphabet = b"01:x";
            // familles entièrement expirées (sous-arbres qui disparaissent)
            for fam in ["fam:1", "fam:10", "fam:100", "fam:1:a", "fam:1:ab", "fam:11"] {
                all.push(fam.as_bytes().to_vec());
            }
            for _ in 0..1500 {
                let len = 1 + rnd() as usize % 5;
                let mut k = b"user:".to_vec();
                k.extend((0..len).map(|_| alphabet[rnd() as usize % alphabet.len()]));
                all.push(k);
            }
            all.sort();
            all.dedup();
            for k in &all {
                let expiring = k.starts_with(b"fam:") || rnd() % 2 == 0;
                let val = if rnd() % 5 == 0 {
                    Value::Int(rnd() as i64 % 1000)
                } else {
                    Value::String(SharedByte::from_slice(k))
                };
                if expiring {
                    art.set_ttl(SharedByte::from_slice(k), core::time::Duration::from_millis(5), val);
                } else {
                    art.set(SharedByte::from_slice(k), val.clone());
                    live.insert(k.clone(), val);
                }
            }
            art.set(SharedByte::from_str("fam:2"), Value::String(SharedByte::from_str("reste")));
            live.insert(b"fam:2".to_vec(), Value::String(SharedByte::from_str("reste")));
            art.set_now(1_000 + 60_000); // toutes les clés à TTL expirent ensemble

            let nodes_before = art.node_count();
            // purge : ordre mélangé, paquets de 1..=150, doublons
            let mut order: Vec<Vec<u8>> = all.clone();
            order.extend(all.iter().step_by(7).cloned());
            for i in (1..order.len()).rev() {
                order.swap(i, rnd() as usize % (i + 1));
            }
            let mut pos = 0;
            let mut by_mget = true;
            while pos < order.len() {
                let n = (1 + rnd() as usize % 150).min(order.len() - pos);
                let refs: Vec<&[u8]> = order[pos..pos + n].iter().map(Vec::as_slice).collect();
                if by_mget {
                    let got = art.mget_owned(&refs);
                    assert_eq!(got.len(), n);
                } else {
                    let mut expired = Vec::new();
                    art.exists_count(&refs, &mut expired);
                    art.purge_expired(&refs, &expired);
                }
                by_mget = !by_mget;
                pos += n;
            }

            // arbre neuf avec les seules survivantes, ordre d'insertion mélangé
            let mut fresh = OxidArt::new();
            let mut live_keys: Vec<&Vec<u8>> = live.keys().collect();
            for i in (1..live_keys.len()).rev() {
                live_keys.swap(i, rnd() as usize % (i + 1));
            }
            for k in live_keys {
                fresh.set(SharedByte::from_slice(k), live[k].clone());
            }

            let n_art = art.assert_canonical();
            let n_fresh = fresh.assert_canonical();
            assert_eq!(listing(&art), listing(&fresh), "round {round} : contenu");
            assert_eq!(n_art, n_fresh, "round {round} : nœuds après purge vs arbre neuf");
            // avec les feuilles inline, une clé purgée n'est souvent qu'une cellule :
            // on compte les clés, pas les nœuds
            assert!(nodes_before >= n_fresh, "round {round} : nœuds {nodes_before} → {n_fresh}");
            assert!(all.len() > live.len() + 100, "round {round} : purge non exercée");
            let mut expired = Vec::new();
            let refs: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
            assert_eq!(art.exists_count(&refs, &mut expired), live.len() - 1, "round {round}");
            assert!(expired.is_empty(), "round {round} : expirées restantes {expired:?}");
        }
    }
}

#[cfg(test)]
impl OxidArt {
    /// Valeur string via la lecture pure (sans suppression d'expirée), format MGET.
    fn clone_get_for_test(&self, key: &[u8]) -> Option<Vec<u8>> {
        let (tag, val, exp) = self.loc_value(self.locate(key)?);
        if is_expired(exp, self.now) {
            return None;
        }
        let v = unsafe { crate::value::value_from_raw_ref(tag, val) };
        v.as_bytes().map(|b| b.as_slice().to_vec())
    }
    fn exists_for_test(&self, key: &[u8]) -> bool {
        self.locate(key).is_some_and(|loc| !is_expired(self.loc_value(loc).2, self.now))
    }
}
