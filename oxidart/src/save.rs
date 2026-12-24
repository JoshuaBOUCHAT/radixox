//! Save progressive, côté oxidart (SAVE_DESIGN.md, « Save sans COW ») : parcours
//! lexicographique de l'arbre vivant qui sérialise directement le format binaire
//! (§4, §5), vidage des nœuds modifiés pendant la save dans une section de
//! correctifs, et lecture du dump.
//!
//! # Save sans COW
//!
//! Au début, le bitmap d'occupation du slab des nœuds est copié dans `intact` :
//! « présent à T0, pas encore réglé ». Aucune image n'est gardée :
//! - **première modification d'un nœud intact** (`before_write`) : ses feuilles T0
//!   (et sa valeur propre) encore devant le parcours sont écrites tout de suite dans
//!   les correctifs (`OxidSave::cow`), puis le bit tombe. Les grandes chaînes vont dans
//!   la pile des grosses valeurs (`OxidSave::big`, clone dans des blocs prêtés, dépilée
//!   en priorité par [`OxidArt::save_cow_move`]), les conteneurs aussi (idx, sérialisés
//!   par tranches dans le flux des correctifs ; `OxidSave::heavy` en secours) ;
//! - **le parcours** lit l'arbre vivant en ordre lexicographique strict ; il écrit les
//!   feuilles d'un nœud dont le bit est encore à 1 et baisse le bit quand il a fini
//!   le nœud ; un nœud à 0 a déjà ses feuilles T0 dans les correctifs (ou n'existait
//!   pas à T0) ;
//! - **position** (`OxidSave::pos`) : dernière clé traitée par le parcours. Toute clé
//!   T0 ≤ `pos` est écrite (ou en attente) ; un vidage n'écrit que les clés > `pos`.
//!   Entre deux tranches, le parcours ne garde aucun idx : il redescend de la racine
//!   jusqu'à `pos` (`seek`). Une restructuration ne déplace jamais une clé dans l'ordre
//!   lexicographique, et tout nœud dont le contenu change est vidé avant ;
//! - **sous-arbre détaché** (UNLINK préfixe, FLUSHDB) pendant le parcours : gardé
//!   (sa libération attend la fin de la save) et parcouru à sa place dans la section
//!   principale, comme s'il était encore attaché (`DetachedRoot`, règle du propriétaire :
//!   SAVE_DESIGN.md « Sous-arbres détachés dans l'ordre »).
//!
//! # Pipeline d'écriture (SAVE_DESIGN.md §4bis)
//!
//! Un enregistrement est visité (prefetch de la valeur, en-tête encodé) puis mis en
//! attente dans `SaveCursor::pending` ; il est écrit (`emit_oldest`) `PIPE_DEPTH`
//! enregistrements plus tard, quand sa valeur est en cache. Pour un Hash/Set, la
//! visite intermédiaire prefetch les entrées de la racine (`warm`).
//!
//! Invariants :
//! - **I1 ordre** : FIFO + conteneur bloquant ⇒ écriture dans l'ordre de visite ; le
//!   lcp est calculé à la visite.
//! - **I2** : aucune mutation de la base pendant une tranche (`save_step`).
//! - **I3** : `PVal::Bytes { owned: false }` (copie sans refcount d'une valeur du slab)
//!   ne vit que pendant la tranche ; `own_pending()` avant chaque pause.
//! - **I6** : conteneur en attente = idx de racine ; sa vue T0 est gardée par sa
//!   propre barrière jusqu'à la fin de la save.
//! - **I10** : dropper un `SaveCursor` entre deux tranches est sûr.

#[allow(unused_imports)]
use crate::prelude::*;
use core::mem::ManuallyDrop;

use radixox_lib::save_barrier::BitSet;

use crate::node::{EntryRef, Node};
use crate::save_big::{BigStack, Claim, Val};
use crate::value::{Tag, ValUnion};

/// Chaîne écrite telle quelle dans les correctifs au vidage d'un nœud : au-delà, elle
/// est clonée (rc + 1, aucune copie) et sérialisée par les tranches de la save à la fin
/// (SAVE_DESIGN.md, « grosse valeur »). Même seuil que les chaînes du pool.
pub const COW_INLINE_MAX: usize = SharedByte::POOL_MAX_LEN;

/// Valeur que la section de correctifs écrira à la fin : grande chaîne clonée (rc + 1),
/// ou conteneur (idx copié bit à bit : sa vue T0 reste gardée par sa propre barrière
/// jusqu'à la fin de la save, ses libérations sont différées).
pub(crate) struct Heavy {
    pub(crate) key: Vec<u8>,
    pub(crate) tag: Tag,
    pub(crate) val: ValUnion,
    pub(crate) exp: Option<u64>,
}

impl Drop for Heavy {
    fn drop(&mut self) {
        if self.tag == Tag::Bytes {
            // SAFETY: tag Bytes ⇒ clone possédé pris au vidage.
            unsafe { ManuallyDrop::drop(&mut self.val.bytes) };
        }
    }
}

/// Niveau de parcours d'un détaché (son chemin : `OxidSave::walking`) : sa pile (survit
/// aux pauses), le `pos` de sa coupe, son rang de coupe, et le chemin du parcours
/// interrompu (ses cadres en dépendent).
pub(crate) struct DetLevel {
    stack: Vec<Frame>,
    after: Option<Vec<u8>>,
    seq: u64,
    resume: Vec<u8>,
}

/// Sous-arbre détaché pendant le parcours. Parcouru à sa place dans l'ordre lexicographique, comme s'il était
/// encore attaché (il ne bouge plus jusqu'à la fin de la save).
pub(crate) struct DetachedRoot {
    pub(crate) idx: u32,
    /// Préfixe exact de ses clés : chemin du parent, radix, préfixe du nœud (fixe
    /// une fois détaché). Deux détachés sont disjoints ou l'un dans l'autre.
    pub(crate) path: Vec<u8>,
    /// Longueur du chemin du parent dans `path`.
    pub(crate) parent_len: u32,
    /// Rang de la coupe (1, 2, …) : sous le chemin d'un détaché, tout ce qui a été coupé
    /// ou créé après lui est neuf.
    pub(crate) seq: u64,
    /// `pos` au moment de la coupe s'il tombait dans le sous-arbre : les clés jusque-là
    /// sont déjà écrites (nœuds à moitié parcourus), son parcours ne reprend qu'après.
    pub(crate) after: Option<Vec<u8>>,
}

/// Le parcours, arrivé à la position `q` (une clé, ou le chemin d'un enfant s'il va y
/// descendre), doit d'abord parcourir le détaché `d` : `d` est avant `q` et pas dessous
/// (on y descend). `walking` = rang de coupe du détaché en cours de parcours (arbre
/// vivant : `u64::MAX`). Si `q` est dans la région de `d`, le plus ancien des deux y
/// tient le T0 (sous le chemin d'une coupe, tout ce qui vient après est neuf) :
/// - parcours plus récent que `d` : rien de T0 ici, `d` passe dès l'entrée ;
/// - plus ancien (morceau de la région coupé avant `d`) : `d` attend la sortie.
fn det_due(d: &DetachedRoot, q: &[u8], child: bool, walking: u64) -> bool {
    d.path.as_slice() < q
        && !(child && d.path.starts_with(q))
        && (walking > d.seq || !q.starts_with(&d.path))
}

/// Le détaché à parcourir avant la position `q`, s'il y en a un : parmi ceux dont le
/// chemin est avant `q` (la fin de la liste), le premier dû. Un englobant pas encore dû
/// ne masque pas un plus petit de sa région.
fn det_due_at(list: &[DetachedRoot], q: &[u8], child: bool, walking: u64) -> Option<usize> {
    list.iter()
        .enumerate()
        .rev()
        .take_while(|(_, d)| d.path.as_slice() < q)
        .find(|(_, d)| det_due(d, q, child, walking))
        .map(|(i, _)| i)
}

/// Correctifs en mémoire : morceaux de [`CowBuf::CHUNK`] octets (un enregistrement ne
/// change pas de morceau, un gros peut en dépasser la taille). Un morceau vidé est
/// rendu : ni doublement d'un seul tampon (recopie, ancien et nouveau ensemble), ni gros
/// blocs libres restés résidents après la save ; la mémoire suit ce qui attend le disque.
#[derive(Default)]
pub(crate) struct CowBuf {
    chunks: VecDeque<Vec<u8>>,
    /// Octets déjà partis du premier morceau.
    head: usize,
    len: usize,
}

impl CowBuf {
    const CHUNK: usize = 64 << 10;

    /// Morceau où écrire le prochain enregistrement ; [`grew`](Self::grew) ensuite.
    pub(crate) fn tail(&mut self) -> &mut Vec<u8> {
        if self.chunks.back().is_none_or(|c| c.len() >= Self::CHUNK) {
            self.chunks.push_back(Vec::with_capacity(Self::CHUNK));
        }
        self.chunks.back_mut().unwrap()
    }

    /// `n` octets ajoutés par l'appelant au morceau rendu par [`tail`](Self::tail).
    pub(crate) fn grew(&mut self, n: usize) {
        self.len += n;
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Déplace le début dans `dst` : octets déplacés. Les morceaux vidés sont rendus.
    pub(crate) fn move_to(&mut self, dst: &mut [u8]) -> usize {
        let mut done = 0;
        while done < dst.len() {
            let Some(c) = self.chunks.front() else { break };
            let n = (c.len() - self.head).min(dst.len() - done);
            dst[done..done + n].copy_from_slice(&c[self.head..self.head + n]);
            done += n;
            self.head += n;
            if self.head == c.len() {
                self.chunks.pop_front();
                self.head = 0;
            }
        }
        self.len -= done;
        done
    }

    /// Tout le reste ajouté à `out`, puis vidé.
    pub(crate) fn drain_into(&mut self, out: &mut Vec<u8>) {
        for (i, c) in self.chunks.iter().enumerate() {
            out.extend_from_slice(&c[if i == 0 { self.head } else { 0 }..]);
        }
        *self = Self::default();
    }
}

/// État de save d'un `OxidArt`.
#[derive(Default)]
pub(crate) struct OxidSave {
    pub(crate) active: bool,
    /// Présent à T0, ni vidé ni fini par le parcours.
    pub(crate) intact: BitSet,
    /// Dernière clé traitée par le parcours (valable si `started`).
    pub(crate) pos: Vec<u8>,
    pub(crate) started: bool,
    /// Parcours principal fini : plus aucun nœud intact sous la racine des clés.
    pub(crate) walk_done: bool,
    /// Correctifs encodés (clé complète, lcp 0), recopiés à la fin du dump.
    pub(crate) cow: CowBuf,
    /// Condensé des correctifs de `cow`.
    pub(crate) cow_digest: Digest,
    pub(crate) heavy: Vec<Heavy>,
    /// Grandes chaînes gardées (clones), dépilées vers les correctifs en priorité.
    pub(crate) big: BigStack,
    /// Grande chaîne dépilée en cours d'écriture dans le flux des correctifs : finie
    /// avant tout autre octet de ce flux.
    pub(crate) big_out: Option<BigOut>,
    /// Sous-arbres détachés pas encore parcourus, triés par chemin décroissant (le
    /// prochain à la fin).
    pub(crate) detached: Vec<DetachedRoot>,
    /// Chemins des détachés en cours de parcours (un par niveau du curseur).
    pub(crate) walking: Vec<Vec<u8>>,
    /// Racines valart des Hash/Set T0 pas encore finis (visités par le parcours ou gardés
    /// pour la fin) → clé et échéance T0 : étiquette des morceaux vidés par valart.
    /// Racines (`bind_key`) des conteneurs T0 pas encore finis (visités par le parcours,
    /// gardés pour la fin, ou écrits avant d'être visités) → clé et échéance T0 : étiquette
    /// des morceaux vidés.
    pub(crate) binds: alloc::collections::BTreeMap<u64, (Vec<u8>, Option<u64>)>,
    /// Sous-arbres supprimés par `deln` pendant la save : libérés après.
    pub(crate) free_after: Vec<u32>,
    /// `now` au begin : une clé expirée à T0 n'est pas écrite.
    pub(crate) t0: u64,
    /// Coût de la save en cours (relevé dans `last_cow` à `end_save`).
    pub(crate) stats: SaveCow,
    /// Coût de la dernière save terminée.
    pub(crate) last_cow: SaveCow,
}

/// Coût des vidages d'oxidart pendant une save (mesure, SAVE_DESIGN.md).
#[derive(Clone, Copy, Default, Debug)]
pub struct SaveCow {
    /// Nœuds vidés avant leur première modification.
    pub captures: u64,
    /// Clés écrites dans les correctifs au vidage.
    pub leaves: u64,
    /// Octets des correctifs écrits au vidage.
    pub cow_bytes: u64,
    /// Grandes chaînes et conteneurs gardés pour la fin.
    pub heavy: u64,
    /// Octets des grandes chaînes gardées.
    pub heavy_bytes: u64,
    /// Grandes chaînes recopiées faute de place dans la pile des grosses valeurs (entrée
    /// plus grande qu'un bloc, ou tas épuisé).
    pub big_inline: u64,
    /// Blocs de la pile empruntés au tas faute de bloc prêté libre.
    pub big_stolen: u64,
    /// Sous-arbres détachés notés pour être parcourus à leur place.
    pub detached: u64,
    /// Alloué (net) par les vidages : tas et pool.
    pub heap_bytes: i64,
    pub pool_bytes: i64,
}

impl OxidSave {
    /// Fin de save : correctifs, valeurs gardées et sous-arbres oubliés (les clones des
    /// grandes chaînes sont rendus ici).
    pub(crate) fn clear(&mut self) {
        self.last_cow = self.stats;
        self.stats = SaveCow::default();
        self.active = false;
        self.started = false;
        self.walk_done = false;
        self.pos = Vec::new();
        self.cow = CowBuf::default();
        self.cow_digest = Digest::default();
        self.heavy = Vec::new();
        self.big.clear();
        self.big_out = None;
        self.detached = Vec::new();
        self.walking = Vec::new();
        self.binds = Default::default();
    }

    /// Le conteneur de `tag`/`val` est T0 sous `key` : ses morceaux vidés porteront cette
    /// clé. Déjà expiré à T0, il n'est pas dans le dump : pas lié, ses morceaux sont ignorés
    /// (l'horloge murale peut reculer : il redevient vivant, donc écrit, pendant la save).
    fn bind(&mut self, tag: Tag, val: &ValUnion, key: &[u8], exp: Option<u64>) {
        if exp.is_none_or(|e| e >= self.t0)
            && let Some(ns) = bind_ns(tag)
        {
            // SAFETY: conteneur : `idx` est sa racine.
            self.binds.insert(bind_key(ns, unsafe { val.idx }), (key.to_vec(), exp));
        }
    }

    /// Une commande va écrire le conteneur `idx` de `key` : s'il n'est pas lié, son nœud
    /// oxidart n'a été ni parcouru ni vidé, donc `key` et `exp` sont encore T0 (un
    /// conteneur créé depuis T0 n'a rien d'intact : le lier ne coûte rien). Même
    /// règle que [`bind`](Self::bind) pour un conteneur expiré à T0.
    pub(crate) fn bind_live(&mut self, tag: Tag, idx: u32, key: &[u8], exp: Option<u64>) {
        if self.active
            && exp.is_none_or(|e| e >= self.t0)
            && let Some(ns) = bind_ns(tag)
        {
            self.binds.entry(bind_key(ns, idx)).or_insert_with(|| (key.to_vec(), exp));
        }
    }

    /// Morceaux vidés depuis la dernière reprise (valart, ZSet) → correctifs.
    fn absorb_parts(&mut self) {
        self.absorb_val_parts();
        self.absorb_zset_parts();
        self.absorb_bitset_parts();
        self.absorb_list_parts();
        self.absorb_big_parts();
    }

    /// Des morceaux vidés attendent d'être repris (hors du budget de la save).
    fn parts_pending(&self) -> bool {
        valart().save_parts_len() > 0
            || valart().save_big_len() > 0
            || crate::zset::save::parts_len() > 0
            || crate::zset::save::big_len() > 0
            || crate::bitset::save::parts_len() > 0
            || crate::list::save::parts_len() > 0
            || crate::list::save::big_len() > 0
    }

    /// Grosses entrées vidées par les conteneurs → pile des grosses valeurs (clé T0 de leur
    /// racine ; une racine sans clé, conteneur expiré à T0 : rendues).
    fn absorb_big_parts(&mut self) {
        if valart().save_big_len() > 0 {
            for p in valart().save_take_big() {
                let Some((key, exp)) = self.binds.get(&bind_key(NS_VAL, p.root)).cloned() else { continue };
                match p.val {
                    Some(v) => self.stack_part(&key, exp, format::T_HASH_PART, &p.field, Val::Bytes(v)),
                    None => self.stack_part(&key, exp, format::T_SET_PART, &[], Val::Bytes(p.field)),
                }
            }
        }
        if crate::zset::save::big_len() > 0 {
            for (zset, score, h) in crate::zset::save::take_big() {
                let Some((key, exp)) = self.binds.get(&bind_key(NS_ZSET, zset)).cloned() else { continue };
                let len = crate::zset::large::member(h).len() as u32;
                let sec = crate::zset::decode_score(score).to_le_bytes();
                self.stack_part(&key, exp, format::T_ZSET_PART, &sec, Val::Handle { h, len });
            }
        }
        if crate::list::save::big_len() > 0 {
            for (b, vals) in crate::list::save::take_big() {
                self.stack_list_block(b, vals);
            }
        }
    }

    /// Bloc de List vidé à grosse valeur : toutes ses valeurs (clonées) en une entrée de la
    /// pile, un seul morceau ; pas de place : recopié dans les correctifs.
    fn stack_list_block(&mut self, b: u32, vals: Vec<SharedByte>) {
        let body = vals.len() * crate::save_big::slot_len(0);
        let held: u64 = vals.iter().map(|v| v.len() as u64).sum();
        let n = vals.len() as u64;
        let steals = self.big.steals();
        // une seule entrée : rien n'est pris si elle ne tient pas
        let mut it = vals.iter();
        if self.big.push_entry(&b.to_le_bytes(), format::T_LIST_PART, None, body, it.by_ref().map(|v| (Vec::new(), Val::Bytes(v.clone())))) {
            self.stats.big_stolen += self.big.steals() - steals;
            self.stats.heavy += n;
            self.stats.heavy_bytes += held;
            return;
        }
        self.stats.big_inline += n;
        let t = self.cow.tail();
        let before = t.len();
        put_head(t, format::T_LIST_PART, 0, b"", None);
        put_varint(t, b as u64);
        put_varint(t, n);
        for v in &vals {
            put_bytes(t, v);
        }
        t.push(0);
        let k = t.len() - before;
        self.cow.grew(k);
        self.stats.cow_bytes += k as u64;
    }

    /// Blocs de List vidés → correctifs `T_LIST_PART` (clé vide : le bloc désigne son trou ;
    /// condensé compté par le parcours, au trou).
    fn absorb_list_parts(&mut self) {
        if crate::list::save::parts_len() == 0 {
            return;
        }
        let parts = crate::list::save::take_parts();
        let mut pos = 0;
        while pos < parts.len() {
            let b = u32::from_le_bytes(parts[pos..pos + 4].try_into().expect("bloc"));
            let len = u32::from_le_bytes(parts[pos + 4..pos + 8].try_into().expect("longueur")) as usize;
            let chunk = &parts[pos + 8..pos + 8 + len];
            pos += 8 + len;
            let t = self.cow.tail();
            let before = t.len();
            put_head(t, format::T_LIST_PART, 0, b"", None);
            put_varint(t, b as u64);
            t.extend_from_slice(chunk);
            t.push(0);
            let n = t.len() - before;
            self.cow.grew(n);
            self.stats.cow_bytes += n as u64;
        }
    }

    /// Morceaux vidés par les ZSet → correctifs `T_ZSET_PART`, avec la clé T0.
    fn absorb_zset_parts(&mut self) {
        if crate::zset::save::parts_len() > 0 {
            self.absorb_idx_parts(crate::zset::save::take_parts(), NS_ZSET, format::T_ZSET, format::T_ZSET_PART, Ent::ZSet);
        }
    }

    /// Morceaux vidés par les bitsets → correctifs `T_BITSET_PART`, avec la clé T0.
    fn absorb_bitset_parts(&mut self) {
        if crate::bitset::save::parts_len() > 0 {
            self.absorb_idx_parts(crate::bitset::save::take_parts(), NS_BITSET, format::T_BITSET, format::T_BITSET_PART, Ent::Bitset);
        }
    }

    /// `parts` : `u32 LE idx | u32 LE longueur | morceau`, répétés.
    fn absorb_idx_parts(&mut self, parts: Vec<u8>, ns: u64, ty: u8, part: u8, ent: Ent) {
        let mut pos = 0;
        while pos < parts.len() {
            let idx = u32::from_le_bytes(parts[pos..pos + 4].try_into().expect("idx"));
            let len = u32::from_le_bytes(parts[pos + 4..pos + 8].try_into().expect("longueur")) as usize;
            let chunk = &parts[pos + 8..pos + 8 + len];
            pos += 8 + len;
            let Some((key, exp)) = self.binds.get(&bind_key(ns, idx)) else { continue };
            let t = self.cow.tail();
            let before = t.len();
            put_head(t, part, 0, key, exp.map(|e| e.saturating_sub(self.t0)));
            t.extend_from_slice(chunk);
            t.push(0);
            let n = t.len() - before;
            self.cow.grew(n);
            let p = digest::prefix(key, ty, *exp);
            self.stats.leaves += digest_entries(&mut self.cow_digest, &p, chunk, ent);
            self.stats.cow_bytes += n as u64;
        }
    }

    /// Morceaux vidés par valart depuis la dernière reprise → correctifs, avec la clé T0
    /// de leur racine (`T_*_PART`). Une racine sans clé (conteneur expiré à T0) : rien.
    fn absorb_val_parts(&mut self) {
        if valart().save_parts_len() == 0 {
            return;
        }
        use radixox_lib::varint::{get_bytes, get_varint};
        let parts = valart().save_take_parts();
        let mut pos = 0;
        while pos < parts.len() {
            let root = u32::from_le_bytes(parts[pos..pos + 4].try_into().expect("racine"));
            let set = parts[pos + 4] == valart::PART_SET;
            pos += 5;
            let start = pos;
            let k = get_varint(&parts, &mut pos).expect("morceau valart");
            for _ in 0..k {
                get_bytes(&parts, &mut pos).expect("entrée valart");
                if !set {
                    get_bytes(&parts, &mut pos).expect("entrée valart");
                }
            }
            let Some((key, exp)) = self.binds.get(&bind_key(NS_VAL, root)) else { continue };
            let (ty, part) = if set { (format::T_SET, format::T_SET_PART) } else { (format::T_HASH, format::T_HASH_PART) };
            let t = self.cow.tail();
            let before = t.len();
            // échéance T0 : le chargeur saute (et compte) les morceaux d'une clé expirée
            put_head(t, part, 0, key, exp.map(|e| e.saturating_sub(self.t0)));
            t.extend_from_slice(&parts[start..pos]);
            t.push(0);
            let n = t.len() - before;
            self.cow.grew(n);
            digest_entries(&mut self.cow_digest, &digest::prefix(key, ty, *exp), &parts[start..pos], if set { Ent::Set } else { Ent::Hash });
            self.stats.leaves += k;
            self.stats.cow_bytes += n as u64;
        }
    }
}

/// Espaces des racines liées (`OxidSave::binds`).
const NS_VAL: u64 = 0;
const NS_ZSET: u64 = 1;
const NS_BITSET: u64 = 2;

fn bind_ns(tag: Tag) -> Option<u64> {
    match tag {
        Tag::Hash | Tag::Set => Some(NS_VAL),
        Tag::ZSet => Some(NS_ZSET),
        Tag::Bitset => Some(NS_BITSET),
        _ => None,
    }
}

fn bind_key(ns: u64, idx: u32) -> u64 {
    ns << 32 | idx as u64
}

/// Type d'enregistrement d'une valeur.
fn ty_of(tag: Tag) -> u8 {
    match tag {
        Tag::Bytes => format::T_STRING,
        Tag::Int => format::T_INT,
        Tag::Hash | Tag::HashSmall => format::T_HASH,
        Tag::Set | Tag::SetSmall => format::T_SET,
        Tag::ZSet => format::T_ZSET,
        Tag::List => format::T_LIST,
        Tag::Bitset => format::T_BITSET,
        Tag::None | Tag::Subs | Tag::Pos => unreachable!("espace interne dans la save"),
    }
}

/// Valeur écrite en ligne (chaîne, entier, petit Hash/Set) : `true` si `tag` en est une.
fn is_inline(tag: Tag) -> bool {
    matches!(tag, Tag::Bytes | Tag::Int | Tag::HashSmall | Tag::SetSmall)
}

/// La valeur est recopiée dans les correctifs quand son nœud est vidé : ce qu'elle tient
/// est rendu dès qu'elle est retirée, même pendant une save. Les autres (grandes chaînes,
/// conteneurs) restent tenus jusqu'à la fin de la save (clone, ou barrière du conteneur) :
/// les évincer pendant une save perdrait la clé sans rien rendre.
///
/// # Safety
/// `tag` est le tag actif de `val`.
pub(crate) unsafe fn written_in_patches(tag: Tag, val: &ValUnion) -> bool {
    is_inline(tag) && (tag != Tag::Bytes || unsafe { val.bytes.len() } <= COW_INLINE_MAX)
}

/// Termes du condensé d'une valeur en ligne de clé `key`.
///
/// # Safety
/// `val` est la valeur active de `tag`, `is_inline(tag)`.
unsafe fn inline_terms(d: &mut Digest, key: &[u8], tag: Tag, val: &ValUnion, exp: Option<u64>) {
    let ty = ty_of(tag);
    let p = || digest::prefix(key, ty, exp);
    unsafe {
        match tag {
            Tag::Bytes => {
                let mut h = p();
                digest::part(&mut h, &val.bytes);
                d.add(h);
            }
            Tag::Int => {
                let mut h = p();
                digest::part(&mut h, &val.integer.to_le_bytes());
                d.add(h);
            }
            Tag::HashSmall => {
                let pre = p();
                for (f, v) in crate::packed::iter(val.ptr) {
                    let mut h = pre.clone();
                    digest::part(&mut h, f);
                    digest::part(&mut h, v);
                    d.add(h);
                }
                d.add(digest::head_term(key, ty, exp, crate::packed::len(val.ptr) as u64));
            }
            Tag::SetSmall => {
                let members = crate::small::entries::<1>(val.ptr);
                let pre = p();
                for [m] in members {
                    let mut h = pre.clone();
                    digest::part(&mut h, m);
                    d.add(h);
                }
                d.add(digest::head_term(key, ty, exp, members.len() as u64));
            }
            _ => unreachable!("valeur en ligne"),
        }
    }
}

/// Encodage d'une valeur en ligne.
///
/// # Safety
/// Comme [`inline_terms`].
unsafe fn encode_inline(out: &mut Vec<u8>, tag: Tag, val: &ValUnion) {
    unsafe {
        match tag {
            Tag::Bytes => put_bytes(out, &val.bytes),
            Tag::Int => put_varint(out, zigzag(val.integer)),
            // v6 : un morceau, puis la fin
            Tag::HashSmall => {
                let n = crate::packed::len(val.ptr);
                if n > 0 {
                    put_varint(out, n as u64);
                    for (f, v) in crate::packed::iter(val.ptr) {
                        put_bytes(out, f);
                        put_bytes(out, v);
                    }
                }
                out.push(0);
            }
            Tag::SetSmall => {
                let members = crate::small::entries::<1>(val.ptr);
                if !members.is_empty() {
                    put_varint(out, members.len() as u64);
                    for [m] in members {
                        put_bytes(out, m);
                    }
                }
                out.push(0);
            }
            _ => unreachable!("valeur en ligne"),
        }
    }
}

/// En-tête d'un enregistrement : `lcp` avec la clé précédente, reste de `key`.
fn put_head(out: &mut Vec<u8>, ty: u8, lcp: usize, key: &[u8], ttl: Option<u64>) {
    out.push(ty | if ttl.is_some() { format::TTL_BIT } else { 0 });
    put_varint(out, lcp as u64);
    put_varint(out, (key.len() - lcp) as u64);
    if let Some(ttl) = ttl {
        put_varint(out, ttl);
    }
    out.extend_from_slice(&key[lcp..]);
}

/// Quelles clés d'un nœud un vidage doit écrire, d'après la position du parcours.
enum Ahead<'a> {
    /// Tout le nœud est devant le parcours.
    All,
    /// Valeur propre déjà traitée ; feuilles de radix > `r`, ou = `r` de suffixe > `rest`.
    After(Option<(u8, &'a [u8])>),
    /// Tout le nœud est derrière (déjà réglé).
    Nothing,
}

impl OxidSave {
    fn ahead<'a>(&'a self, path: &[u8]) -> Ahead<'a> {
        if !self.started {
            return Ahead::All;
        }
        let pos = &self.pos[..];
        if pos.starts_with(path) {
            let d = path.len();
            return Ahead::After(pos.get(d).map(|&r| (r, &pos[d + 1..])));
        }
        if path > pos { Ahead::All } else { Ahead::Nothing }
    }

    /// Clé T0 `key` à régler : écrite dans les correctifs, ou gardée pour la fin.
    fn patch(&mut self, key: &[u8], tag: Tag, val: &ValUnion, exp: Option<u64>) {
        if exp.is_some_and(|e| e < self.t0) {
            return;
        }
        // SAFETY: `tag` est le tag actif de `val`.
        if !unsafe { written_in_patches(tag, val) } {
            if tag == Tag::Bytes {
                // SAFETY: tag Bytes.
                let b = unsafe { (*val.bytes).clone() };
                let len = b.len() as u64;
                let steals = self.big.steals();
                match self.big.push(key, format::T_STRING, exp, &[], Val::Bytes(b)) {
                    Ok(()) => {
                        // SAFETY: tag Bytes, valeur active (le clone a les mêmes octets).
                        unsafe { inline_terms(&mut self.cow_digest, key, tag, val, exp) };
                        self.stats.leaves += 1;
                        self.stats.big_stolen += self.big.steals() - steals;
                        self.stats.heavy += 1;
                        self.stats.heavy_bytes += len;
                        return;
                    }
                    // entrée plus grande qu'un bloc, ou tas épuisé : recopiée comme une petite
                    Err(b) => {
                        drop(b);
                        self.stats.big_inline += 1;
                        self.put_patch(key, tag, val, exp);
                        return;
                    }
                }
            }
            // SAFETY: conteneur : idx (et cardinal) copiés bit à bit, sans ressource possédée.
            let val = unsafe { core::ptr::read(val) };
            self.stats.heavy += 1;
            self.bind(tag, &val, key, exp);
            // SAFETY: conteneur : `idx` actif, `cont.card` pour un Hash/Set.
            let (idx, card) = unsafe { (val.idx, if matches!(tag, Tag::Hash | Tag::Set) { val.cont.card } else { 0 }) };
            let steals = self.big.steals();
            let one = core::iter::once((Vec::new(), Val::Cont { idx, card }));
            if self.big.push_entry(key, ty_of(tag), exp, crate::save_big::slot_len(0), one) {
                self.stats.big_stolen += self.big.steals() - steals;
                return;
            }
            // pas de place (clé plus grande qu'un bloc, tas épuisé) : écrit à la fin du
            // parcours, dans le flux principal
            self.stats.big_inline += 1;
            self.heavy.push(Heavy { key: key.to_vec(), tag, val, exp });
            return;
        }
        self.put_patch(key, tag, val, exp);
    }

    /// Écrit `key` → `val` (en ligne, ou grande chaîne recopiée) dans les correctifs.
    fn put_patch(&mut self, key: &[u8], tag: Tag, val: &ValUnion, exp: Option<u64>) {
        let t = self.cow.tail();
        let before = t.len();
        put_head(t, ty_of(tag), 0, key, exp.map(|e| e - self.t0));
        // SAFETY: comme plus haut.
        unsafe {
            encode_inline(t, tag, val);
        }
        let n = t.len() - before;
        self.cow.grew(n);
        // SAFETY: comme plus haut.
        unsafe { inline_terms(&mut self.cow_digest, key, tag, val, exp) };
        self.stats.leaves += 1;
        self.stats.cow_bytes += n as u64;
    }
}

/// Entrée de la pile des grosses valeurs en cours d'écriture, en **un** enregistrement :
/// en-tête (clé complète, nombre de valeurs), chaque valeur (son début, puis ses octets
/// lus en place), la fin. Les valeurs sortent de la pile une à une ([`BigStack::next`]).
pub(crate) struct BigOut {
    claim: Claim,
    /// Clé complète (termes du condensé d'un conteneur, List).
    key: Vec<u8>,
    /// Octets à écrire avant la valeur en cours : en-tête, début d'entrée, fin, ou
    /// dernière tranche d'un conteneur.
    buf: Vec<u8>,
    buf_off: usize,
    val: Option<Val>,
    val_off: usize,
    /// Conteneur en cours de sérialisation (sa vue T0, par tranches).
    ctr: Option<CtrOut>,
    /// Conteneur écrit : sa liaison (`binds`) à retirer après les derniers morceaux.
    ctr_done: Option<u64>,
    /// Fin de l'enregistrement mise dans `buf`.
    ended: bool,
    sec: Vec<u8>,
}

/// Sérialiseur d'un conteneur écrit dans le flux des correctifs (le même que celui du
/// parcours : chacun garde son état, deux conteneurs avancent indépendamment).
enum CtrSer {
    Val(ValSer),
    ZSet(ZSer),
    List(crate::list::save::LSer),
    Bitset(crate::bitset::save::BSer),
}

struct CtrOut {
    ser: CtrSer,
    /// Préfixe des termes de ses entrées (sauf List : son sérialiseur compte les siens).
    prefix: Option<(crc32fast::Hasher, Ent)>,
    /// Sa liaison dans `binds` (rien pour une List).
    bind: Option<u64>,
}

/// Entrées d'un conteneur sérialisées par appel (le reste au suivant).
const CTR_STEP_BUDGET: u32 = 256;

/// Type d'enregistrement d'un conteneur entier (sa valeur dans la pile : `Val::Cont`).
fn is_container_ty(ty: u8) -> bool {
    matches!(ty, format::T_HASH | format::T_SET | format::T_ZSET | format::T_LIST | format::T_BITSET)
}

/// Octets d'une valeur de la pile.
fn val_bytes(v: &Val) -> &[u8] {
    match v {
        Val::Bytes(b) => b,
        // SAFETY: poignée gardée jusqu'à la fin de la save ; relue à chaque appel (le GC
        // peut déplacer son objet entre deux).
        Val::Handle { h, .. } => crate::zset::large::member(*h),
        Val::Cont { .. } => unreachable!("conteneur : sérialisé, pas copié"),
    }
}

impl CtrOut {
    /// Début du conteneur `idx` de `key` : son sérialiseur, son terme de tête.
    fn begin(ty: u8, idx: u32, card: u32, key: &[u8], exp: Option<u64>, d: &mut Digest) -> Self {
        let pre = digest::prefix(key, ty, exp);
        match ty {
            format::T_HASH | format::T_SET => {
                let set = ty == format::T_SET;
                let mut ser = ValSer::default();
                valart().ser_begin(idx, set, &mut ser);
                d.add(digest::head_term(key, ty, exp, card as u64));
                CtrOut { ser: CtrSer::Val(ser), prefix: Some((pre, if set { Ent::Set } else { Ent::Hash })), bind: Some(bind_key(NS_VAL, idx)) }
            }
            format::T_ZSET => {
                d.add(digest::presence_term(key, ty, exp));
                CtrOut { ser: CtrSer::ZSet(crate::zset::save::ser_begin(idx)), prefix: Some((pre, Ent::ZSet)), bind: Some(bind_key(NS_ZSET, idx)) }
            }
            format::T_BITSET => {
                d.add(digest::presence_term(key, ty, exp));
                CtrOut { ser: CtrSer::Bitset(crate::bitset::save::ser_begin(idx)), prefix: Some((pre, Ent::Bitset)), bind: Some(bind_key(NS_BITSET, idx)) }
            }
            _ => CtrOut { ser: CtrSer::List(crate::list::save::ser_begin(idx, key, exp)), prefix: None, bind: None },
        }
    }

    /// Une tranche dans `out` (vide) : vrai quand le conteneur est fini (fin écrite).
    fn step(&mut self, out: &mut Vec<u8>, d: &mut Digest) -> bool {
        let mut budget = CTR_STEP_BUDGET;
        let done = match &mut self.ser {
            CtrSer::Val(s) => valart().ser_step(s, out, &mut budget),
            CtrSer::ZSet(s) => s.step(out, &mut budget),
            CtrSer::List(s) => s.step(out, &mut budget, d),
            CtrSer::Bitset(s) => s.step(out, &mut budget),
        };
        if let Some((p, ent)) = &self.prefix {
            digest_entries(d, p, out, *ent);
        }
        done
    }
}

impl BigOut {
    fn new(claim: Claim, key: &[u8], t0: u64) -> Self {
        let mut buf = Vec::with_capacity(key.len() + 24);
        let ttl = claim.exp.map(|e| e.saturating_sub(t0));
        match claim.ty {
            format::T_STRING => put_head(&mut buf, claim.ty, 0, key, ttl),
            // conteneur entier : son sérialiseur écrit le reste, fin comprise
            ty if is_container_ty(ty) => put_head(&mut buf, ty, 0, key, ttl),
            format::T_LIST_PART => {
                // clé = numéro du bloc ; l'enregistrement n'a pas de clé
                put_head(&mut buf, claim.ty, 0, b"", None);
                put_varint(&mut buf, u32::from_le_bytes(key.try_into().expect("bloc de List")) as u64);
                put_varint(&mut buf, claim.count as u64);
            }
            _ => {
                put_head(&mut buf, claim.ty, 0, key, ttl);
                put_varint(&mut buf, claim.count as u64);
            }
        }
        BigOut { claim, key: key.to_vec(), buf, buf_off: 0, val: None, val_off: 0, ctr: None, ctr_done: None, ended: false, sec: Vec::new() }
    }

    /// Octets de la valeur en cours pas encore partis.
    fn left(&self) -> usize {
        self.val.as_ref().map_or(0, |v| v.len() - self.val_off)
    }

    fn done(&self) -> bool {
        self.ended && self.buf_off == self.buf.len()
    }

    /// Début de l'entrée de la valeur `len` (clé secondaire `sec`), selon le type.
    fn put_prefix(&mut self, len: usize) {
        self.buf.clear();
        self.buf_off = 0;
        match self.claim.ty {
            format::T_HASH_PART => put_bytes(&mut self.buf, &self.sec),
            // score f64 LE
            format::T_ZSET_PART => self.buf.extend_from_slice(&self.sec),
            _ => {}
        }
        put_varint(&mut self.buf, len as u64);
    }

    /// Copie la suite dans `dst` : octets copiés. Les termes du condensé d'un conteneur
    /// vont dans `d`.
    fn move_to(&mut self, stack: &mut BigStack, dst: &mut [u8], d: &mut Digest) -> usize {
        let mut n = 0;
        loop {
            if self.buf_off < self.buf.len() {
                let k = (self.buf.len() - self.buf_off).min(dst.len() - n);
                dst[n..n + k].copy_from_slice(&self.buf[self.buf_off..self.buf_off + k]);
                n += k;
                self.buf_off += k;
                if self.buf_off < self.buf.len() {
                    return n;
                }
            } else if let Some(v) = &self.val {
                let src = val_bytes(v);
                let k = (src.len() - self.val_off).min(dst.len() - n);
                dst[n..n + k].copy_from_slice(&src[self.val_off..self.val_off + k]);
                n += k;
                self.val_off += k;
                if self.val_off < src.len() {
                    return n;
                }
                // clone rendu ici (hors des commandes)
                self.val = None;
            } else if self.ended {
                return n;
            } else if let Some(c) = &mut self.ctr {
                self.buf.clear();
                self.buf_off = 0;
                if c.step(&mut self.buf, d) {
                    self.ctr_done = c.bind;
                    self.ctr = None;
                }
            } else {
                match stack.next(&self.claim, &mut self.sec) {
                    Some(Val::Cont { idx, card }) => {
                        self.ctr = Some(CtrOut::begin(self.claim.ty, idx, card, &self.key, self.claim.exp, d));
                    }
                    Some(v) => {
                        self.put_prefix(v.len());
                        self.val = Some(v);
                        self.val_off = 0;
                    }
                    None => {
                        self.buf.clear();
                        self.buf_off = 0;
                        if self.claim.ty != format::T_STRING && !is_container_ty(self.claim.ty) {
                            self.buf.push(0);
                        }
                        self.ended = true;
                    }
                }
            }
        }
    }
}

impl OxidSave {
    /// Réserve l'entrée suivante de la pile dans `big_out` : `false` s'il n'y en a plus.
    fn start_big(&mut self) -> bool {
        let mut key = Vec::new();
        let Some(c) = self.big.claim(&mut key) else { return false };
        self.big_out = Some(BigOut::new(c, &key, self.t0));
        true
    }

    /// Avance l'entrée en cours dans `dst` (pour la finir avant tout autre octet du flux) :
    /// octets copiés ; finie, sa place est rendue à la pile.
    fn move_big(&mut self, dst: &mut [u8]) -> usize {
        let Some(o) = &mut self.big_out else { return 0 };
        let n = o.move_to(&mut self.big, dst, &mut self.cow_digest);
        self.stats.cow_bytes += n as u64;
        if o.done() {
            let o = self.big_out.take().expect("entrée en cours");
            if let Some(b) = o.ctr_done {
                // conteneur écrit : ses derniers morceaux (plages coupées d'un ZSet) repris
                // avec sa clé, puis plus rien pour lui
                self.absorb_parts();
                self.binds.remove(&b);
            }
            self.big.release(o.claim);
        }
        n
    }

    /// Tout ce qui reste au flux des correctifs dans `out`, dans l'ordre de
    /// [`OxidArt::save_cow_move`], qui a pu s'arrêter au milieu d'un enregistrement :
    /// l'entrée en cours, les correctifs ordinaires, puis une entrée de la pile (finir un
    /// ZSet peut encore produire des correctifs).
    fn drain_cow(&mut self, out: &mut Vec<u8>) {
        loop {
            while self.big_out.is_some() {
                let at = out.len();
                out.resize(at + CowBuf::CHUNK, 0);
                let n = self.move_big(&mut out[at..]);
                out.truncate(at + n);
            }
            self.cow.drain_into(out);
            if !self.start_big() {
                return;
            }
        }
    }

    /// Grosse valeur d'un conteneur vidé (`part` : `T_*_PART`) gardée dans la pile, avec
    /// son terme du condensé ; pas de place : recopiée en un morceau d'une entrée.
    fn stack_part(&mut self, key: &[u8], exp: Option<u64>, part: u8, sec: &[u8], val: Val) {
        let (ty, ent) = match part {
            format::T_HASH_PART => (format::T_HASH, Ent::Hash),
            format::T_SET_PART => (format::T_SET, Ent::Set),
            _ => (format::T_ZSET, Ent::ZSet),
        };
        let bytes = val_bytes(&val);
        let mut h = digest::prefix(key, ty, exp);
        if ent == Ent::Hash {
            digest::part(&mut h, sec);
        }
        digest::part(&mut h, bytes);
        if ent == Ent::ZSet {
            digest::part(&mut h, sec);
        }
        self.cow_digest.add(h);
        self.stats.leaves += 1;
        let len = bytes.len() as u64;
        let steals = self.big.steals();
        let pushed = match val {
            // un enregistrement de ZSet est trié : un gros membre par entrée (ceux d'un même
            // ZSet viennent de feuilles différentes, dans n'importe quel ordre)
            Val::Handle { h, len } => {
                let one = core::iter::once((sec.to_vec(), Val::Handle { h, len }));
                if self.big.push_entry(key, part, exp, crate::save_big::slot_len(sec.len()), one) { Ok(()) } else { Err(Val::Handle { h, len }) }
            }
            val => self.big.push(key, part, exp, sec, val),
        };
        match pushed {
            Ok(()) => {
                self.stats.big_stolen += self.big.steals() - steals;
                self.stats.heavy += 1;
                self.stats.heavy_bytes += len;
            }
            Err(val) => {
                self.stats.big_inline += 1;
                let t = self.cow.tail();
                let before = t.len();
                put_head(t, part, 0, key, exp.map(|e| e.saturating_sub(self.t0)));
                put_varint(t, 1);
                match ent {
                    Ent::Hash => put_bytes(t, sec),
                    Ent::ZSet => t.extend_from_slice(sec),
                    _ => {}
                }
                put_bytes(t, val_bytes(&val));
                t.push(0);
                let n = t.len() - before;
                self.cow.grew(n);
                self.stats.cow_bytes += n as u64;
            }
        }
    }
}

impl OxidArt {
    /// Octets de correctifs en mémoire (save en cours).
    pub fn save_cow_len(&self) -> usize {
        self.save.cow.len()
    }

    /// Déplace le début des correctifs en mémoire dans `dst` (tampon d'écriture du flux
    /// des correctifs) : ils seront à réinjecter dans le flux à [`SaveCursor::at_tail`],
    /// avant ceux restés en mémoire. Leur condensé reste compté. Rend les octets déplacés ;
    /// vidé, le tampon des correctifs est rendu.
    ///
    /// Ordre : la grande chaîne en cours (un enregistrement ne se coupe pas), les
    /// correctifs ordinaires (chemin chaud), puis la pile des grosses valeurs.
    pub fn save_cow_move(&mut self, dst: &mut [u8]) -> usize {
        let mut n = 0;
        loop {
            n += self.save.move_big(&mut dst[n..]);
            if self.save.big_out.is_some() {
                return n;
            }
            n += self.save.cow.move_to(&mut dst[n..]);
            if n == dst.len() || !self.save.start_big() {
                return n;
            }
        }
    }

    /// Morceaux vidés par les conteneurs repris tout de suite (correctifs, pile des grosses
    /// valeurs) : ils n'attendent pas la prochaine tranche du parcours hors du budget, et
    /// comptent pour garer les écrivains.
    pub fn save_absorb_parts(&mut self) {
        if self.save.active && self.save.parts_pending() {
            self.save.absorb_parts();
        }
    }

    /// Quelque chose attend le flux des correctifs : correctifs en mémoire, morceaux des
    /// conteneurs pas encore repris, grosses valeurs.
    pub fn save_cow_pending(&self) -> bool {
        self.save.active
            && (self.save.cow.len() > 0 || self.save.parts_pending() || self.save_big_pending() > 0)
    }

    /// Grosses valeurs pas encore écrites (pile, et celle en cours) : la save les dépile
    /// avant de reprendre son parcours.
    pub fn save_big_pending(&self) -> usize {
        self.save.big.len() + self.save.big_out.is_some() as usize
    }

    /// Octets tenus en vie par les grosses valeurs pas encore écrites.
    pub fn save_big_held(&self) -> u64 {
        self.save.big.held() + self.save.big_out.as_ref().map_or(0, |o| o.left() as u64)
    }

    /// La pile des grosses valeurs voudrait un bloc de plus.
    pub fn save_big_wants_block(&self) -> bool {
        self.save.active && self.save.big.wants_block()
    }

    /// Prête un bloc de [`save_big_block_len`](Self::save_big_block_len) octets à la pile
    /// des grosses valeurs de la save en cours.
    ///
    /// # Safety
    /// `ptr` vaut pour ce nombre d'octets, à la pile seule jusqu'à ce qu'elle le rende
    /// ([`save_big_take_empty`](Self::save_big_take_empty)) ou que la save finisse
    /// ([`end_save`](Self::end_save), [`finish_save`](Self::finish_save) : tous oubliés).
    pub unsafe fn save_big_lend(&mut self, ptr: core::ptr::NonNull<u8>) {
        debug_assert!(self.save.active);
        // SAFETY: contrat de l'appelant.
        unsafe { self.save.big.lend(ptr) };
    }

    /// Blocs de la pile des grosses valeurs empruntés au tas (faute de bloc prêté libre) :
    /// tant qu'il y en a, les écrivains attendent que la save dépile.
    pub fn save_big_stolen(&self) -> usize {
        self.save.big.stolen()
    }

    /// Remplace un bloc emprunté au tas par le bloc prêté `ptr` : `false` s'il n'y en a
    /// pas (`ptr` reste à l'appelant).
    ///
    /// # Safety
    /// Comme [`save_big_lend`](Self::save_big_lend).
    pub unsafe fn save_big_replace_stolen(&mut self, ptr: core::ptr::NonNull<u8>) -> bool {
        debug_assert!(self.save.active);
        // SAFETY: contrat de l'appelant.
        unsafe { self.save.big.replace_stolen(ptr) }
    }

    /// Un bloc vide en trop, rendu au prêteur.
    pub fn save_big_take_empty(&mut self) -> Option<core::ptr::NonNull<u8>> {
        self.save.big.take_empty()
    }

    /// Blocs prêtés à la pile des grosses valeurs.
    pub fn save_big_blocks(&self) -> usize {
        self.save.big.blocks()
    }

    /// Taille d'un bloc prêté.
    pub const fn save_big_block_len() -> usize {
        crate::save_big::BLOCK
    }

    /// Chemin complet (clé) du nœud `idx` par ses `parent_idx`. `false` s'il n'est pas
    /// sous la racine des clés (espace interne, sous-arbre détaché).
    pub(crate) fn node_path(&self, idx: u32, out: &mut Vec<u8>) -> bool {
        let mut chain = Vec::new();
        let mut x = idx;
        while x >= crate::ROOTS {
            chain.push(x);
            x = self.node(x).parent_idx;
            if x == crate::DETACHED {
                return false;
            }
        }
        if x != crate::KEYS {
            return false;
        }
        out.clear();
        out.extend_from_slice(&self.node(crate::KEYS).prefix);
        for &n in chain.iter().rev() {
            let node = self.node(n);
            out.push(node.exp_and_radix.parent_radix());
            out.extend_from_slice(&node.prefix);
        }
        true
    }

    /// Vidage du nœud intact `idx` (bit déjà baissé), de chemin complet `path` : ses
    /// clés T0 encore devant le parcours vont dans les correctifs.
    pub(crate) fn flush_node_at(&mut self, idx: u32, path: &mut Vec<u8>) {
        let OxidArt { map, save, .. } = self;
        let node = map.get(idx).expect("intact ⇒ occupé");
        save.stats.captures += 1;
        let ahead = save.ahead(path);
        let (all, after) = match ahead {
            Ahead::All => (true, None),
            Ahead::After(a) => (false, a.map(|(r, rest)| (r, rest.to_vec()))),
            Ahead::Nothing => {
                debug_assert!(false, "nœud intact derrière le parcours");
                return;
            }
        };
        if all && node.has_val() {
            save.patch(path, node.tag, &node.val, node.exp_and_radix.exp());
        }
        let len = path.len();
        for (radix, e) in node.iter() {
            let EntryRef::Leaf { tag, val, ttl, sfx } = e else { continue };
            let sfx: &[u8] = sfx.map_or(&[], |p| p);
            if let Some((r, rest)) = &after
                && (radix < *r || (radix == *r && sfx <= &rest[..]))
            {
                continue;
            }
            path.push(radix);
            path.extend_from_slice(sfx);
            save.patch(path, tag, val, ttl);
            path.truncate(len);
        }
    }

    /// Avant la première modification d'un nœud intact pendant la save (`before_write`).
    #[cold]
    #[inline(never)]
    pub(crate) fn save_flush(&mut self, idx: u32) {
        let mut path = Vec::new();
        if self.node_path(idx, &mut path) {
            self.flush_node_at(idx, &mut path);
        }
    }

    /// Le sous-arbre `idx`, encore rattaché, va être détaché pendant la save : noté pour
    /// être parcouru à sa place (dans l'ordre), sauf s'il est entièrement derrière le
    /// parcours. Rien n'est vidé : un nœud à moitié parcouru (sur le chemin de `pos`) est
    /// fini par le parcours du détaché, qui n'écrit que les clés après `pos`. À appeler
    /// avant de toucher à son parent.
    pub(crate) fn save_detach(&mut self, idx: u32) {
        if !self.save.active || self.save.walk_done || self.cow_off {
            return;
        }
        let node = self.node(idx);
        let (p, radix) = (node.parent_idx, node.exp_and_radix.parent_radix());
        let mut parent_path = Vec::new();
        if !self.node_path(p, &mut parent_path) {
            return;
        }
        let parent_len = parent_path.len() as u32;
        let mut path = parent_path;
        path.push(radix);
        path.extend_from_slice(&self.node(idx).prefix);
        if self.save.started && path < self.save.pos && !self.save.pos.starts_with(&path) {
            // entièrement derrière le parcours : plus rien d'intact dedans
            return;
        }
        // Le T0 d'une clé est dans la plus ancienne coupe qui la contient : sous le chemin
        // d'un détaché pas fini (en attente ou en cours de parcours), tout est neuf.
        let s = &self.save;
        if s.detached
            .iter()
            .map(|d| &d.path)
            .chain(&s.walking)
            .any(|e| path.starts_with(e))
        {
            return;
        }
        self.save.stats.detached += 1;
        let seq = self.save.stats.detached;
        let after =
            (self.save.started && self.save.pos.starts_with(&path)).then(|| self.save.pos.clone());
        let at = self.save.detached.partition_point(|d| d.path > path);
        self.save.detached.insert(
            at,
            DetachedRoot {
                idx,
                path,
                parent_len,
                after,
                seq,
            },
        );
    }
}

#[cfg(test)]
pub(crate) mod reference {
    //! Outils de test : dump complet décodé, comparé à l'état attendu.

    #[allow(unused_imports)]
    use crate::prelude::*;
    #[allow(unused_imports)]
    use std::{dbg, eprintln, print, println, thread_local};

    use radixox_lib::shared_byte::SharedByte;

    use crate::value::Value;
    use crate::{OxidArt, TtlResult, parse_dump};

    #[derive(Debug, Clone, PartialEq)]
    pub(crate) enum DumpVal {
        Str(Vec<u8>),
        Hash(Vec<(Vec<u8>, Vec<u8>)>),
        Set(Vec<Vec<u8>>),
        ZSet(Vec<(u64, Vec<u8>)>),
        List(Vec<Vec<u8>>),
        Bitset(Vec<u32>),
    }

    impl DumpVal {
        /// Forme canonique (String et Int confondus, Hash/Set triés).
        pub(crate) fn from_value(v: &Value) -> Self {
            match v {
                Value::String(b) => Self::Str(b.to_vec()),
                Value::Int(n) => Self::Str(n.to_string().into_bytes()),
                Value::Hash(h) => {
                    let mut h: Vec<_> = h.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
                    h.sort();
                    Self::Hash(h)
                }
                Value::Set(s) => {
                    let mut s: Vec<_> = s.iter().map(|m| m.to_vec()).collect();
                    s.sort();
                    Self::Set(s)
                }
                Value::ZSet(z) => Self::ZSet(
                    z.iter()
                        .map(|(s, m)| (crate::zset::decode_score(s).to_bits(), m.to_vec()))
                        .collect(),
                ),
                Value::List(l) => Self::List(l.iter().map(|i| i.to_vec()).collect()),
                Value::Bitset(v) => Self::Bitset(v.clone()),
            }
        }
    }

    pub(crate) type Entries = Vec<(Vec<u8>, DumpVal, Option<u64>)>;

    /// État courant (clé, valeur, TTL restant), trié par clé.
    pub(crate) fn expected(art: &OxidArt) -> Entries {
        let mut out: Vec<_> = art
            .getn(SharedByte::from_str(""))
            .iter()
            .map(|(k, v)| {
                let ttl = match art.get_ttl(k.clone()) {
                    TtlResult::KeyWithTtl(s) => Some(s),
                    _ => None,
                };
                (k.to_vec(), DumpVal::from_value(v), ttl)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Dump décodé, trié par clé.
    pub(crate) fn decoded(buf: &[u8]) -> Entries {
        let dump = parse_dump(buf).expect("dump illisible");
        let mut out: Vec<_> = dump
            .entries
            .iter()
            .map(|e| (e.key.clone(), DumpVal::from_value(&e.value), e.ttl))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Save complète par tranches de `budget`, `between` appelé entre deux
    /// tranches ; renvoie le dump décodé.
    pub(crate) fn save_all(
        art: &mut OxidArt,
        mut budget: impl FnMut() -> u32,
        mut between: impl FnMut(&mut OxidArt),
    ) -> Entries {
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, budget()) {
            between(art);
        }
        art.finish_save();
        decoded(&out)
    }
}

// ─── Format (SAVE_DESIGN.md §5) ──────────────────────────────────────────────

/// Position du flux de commandes que contient un dump (DURABILITY_DESIGN.md
/// §6.3) : opaque pour oxidart, écrite dans l'en-tête v2 et rendue au reload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JournalPos {
    /// Le dump contient exactement les blocs `≤ seq` (0 : aucun flux).
    pub seq: u64,
    /// Octets du flux jusqu'à la fin du bloc `seq`.
    pub offset: u64,
    /// Identifiant d'histoire.
    pub replid: [u8; 20],
}

/// Constantes du format de dump.
///
/// ```text
/// en-tête  : "RXDB" | u8 version | u8 unité TTL | u64 LE t0 | u64 LE seed valart
///            | v2 : u64 LE seq | [u8; 20] replid | u64 LE offset (`JournalPos`)
/// section  : varint nb_zsets | (varint idx | varint n | (f64 LE | bytes membre)*)*
///            varint nb_lists | (varint idx | varint n | bytes élément*)*
/// records  : u8 tag | varint lcp | varint len_suffixe | [varint ttl] | suffixe | valeur
///            tag : bits 0-3 = type, bit 7 = TTL présent
///            String → bytes ; Int → varint zigzag ;
///            Hash → varint nb | (bytes champ | bytes valeur)* ;
///            Set → varint nb | bytes membre* ;
///            v3 : ZSet → varint n | (f64 LE | bytes membre)* (v1, v2 : varint idx, section) ;
///            v4 : List → varint n | bytes élément* (v1 à v3 : varint idx, section)
/// fin      : u8 T_END
/// v5       : correctifs (mêmes enregistrements, lcp avec la clé précédente du flux) | u8 T_END
/// pied     : u32 LE crc32 (IEEE) de tout ce qui précède | v2 : u32 LE condensé
///            (`digest.rs`) | "RXDE"   (fichier seulement)
/// ```
/// `bytes` = varint len | octets. `lcp` = préfixe commun avec la clé
/// précédente (le DFS écrit chaque sous-arbre d'un bloc).
pub mod format {
    pub const MAGIC: [u8; 4] = *b"RXDB";
    /// Écrite : 5 (section de correctifs après le premier `T_END` : clés réglées pendant
    /// la save, insérées après la construction en masse, terminée par un second `T_END`).
    /// 4 : List aussi dans l'enregistrement de sa clé, en flux sur sa vue T0 ;
    /// section vide). 3 : ZSet dans l'enregistrement de sa clé, List dans la section.
    /// 2 : position du journal dans l'en-tête, condensé dans le pied (DURABILITY_DESIGN.md
    /// §6.3), ZSet dans la section du début. Lues : 1 à 4.
    /// 6 : Hash/Set en morceaux (`varint k | k entrées`, fin `varint 0`), morceaux vidés
    /// pendant la save dans les correctifs (`T_HASH_PART`, `T_SET_PART`, fusionnés au
    /// chargement dans le conteneur de la clé).
    /// 7 : ZSet en morceaux (`varint k | k × (f64 LE | bytes)`, fin `varint 0`), morceaux
    /// vidés dans les correctifs (`T_ZSET_PART`) ; condensé des ZSet entrée par entrée.
    /// 8 : bitsets en morceaux (`varint k | k offsets`, le premier tel quel puis les
    /// écarts ; fin `varint 0`), morceaux vidés dans les correctifs (`T_BITSET_PART`) ;
    /// condensé des bitsets offset par offset.
    /// 9 : List dans l'ordre de leur chaîne T0, blocs vidés en trous (`varint 1 | bloc |
    /// nombre | A | S`) remplis par les correctifs `T_LIST_PART` ; condensé des List
    /// linéaire dans le rang (`list::save`).
    pub const VERSION: u8 = 9;
    pub const VERSION_9: u8 = 9;
    pub const VERSION_8: u8 = 8;
    pub const VERSION_7: u8 = 7;
    pub const VERSION_6: u8 = 6;
    pub const VERSION_5: u8 = 5;
    pub const VERSION_4: u8 = 4;
    pub const VERSION_3: u8 = 3;
    pub const VERSION_2: u8 = 2;
    pub const VERSION_1: u8 = 1;
    pub const TTL_UNIT_SECONDS: u8 = 0;
    pub const T_STRING: u8 = 1;
    pub const T_INT: u8 = 2;
    pub const T_HASH: u8 = 3;
    pub const T_SET: u8 = 4;
    pub const T_ZSET: u8 = 5;
    pub const T_LIST: u8 = 6;
    /// Bitset : offsets en deltas varint (le premier tel quel), en morceaux depuis la v8.
    pub const T_BITSET: u8 = 7;
    /// Morceaux d'un Hash / Set (v6, correctifs seulement) : entrées T0 de nœuds valart
    /// modifiés pendant la save, à ajouter au conteneur de la clé.
    pub const T_HASH_PART: u8 = 8;
    pub const T_SET_PART: u8 = 9;
    /// Morceaux d'un ZSet (v7, correctifs seulement) : entrées T0 de feuilles modifiées.
    pub const T_ZSET_PART: u8 = 10;
    /// Morceaux d'un bitset (v8, correctifs seulement) : offsets T0 de tranches écrites.
    pub const T_BITSET_PART: u8 = 11;
    /// Morceau d'un bloc de List vidé (v9, correctifs seulement, clé vide) : `varint bloc |
    /// varint k | k valeurs | 0`, pour le trou de ce bloc.
    pub const T_LIST_PART: u8 = 12;
    pub const T_END: u8 = 0x0F;
    pub const TYPE_MASK: u8 = 0x0F;
    pub const TTL_BIT: u8 = 0x80;
    /// Pied du fichier, ajouté par l'écrivain après `T_END` : détecte un
    /// fichier tronqué ou corrompu (`check_footer`).
    pub const FOOTER_MAGIC: [u8; 4] = *b"RXDE";
    /// v2 : `u32 crc | u32 condensé | "RXDE"`.
    pub const FOOTER_LEN: usize = 12;
    /// v1 : `u32 crc | "RXDE"`.
    pub const FOOTER_LEN_V1: usize = 8;

    pub fn footer_len(version: u8) -> usize {
        if version == VERSION_1 { FOOTER_LEN_V1 } else { FOOTER_LEN }
    }

    /// `crc` : de tout ce qui précède ; `digest` : [`SaveCursor::digest`](super::SaveCursor::digest).
    pub fn footer(crc: u32, digest: u32) -> [u8; FOOTER_LEN] {
        let mut f = [0u8; FOOTER_LEN];
        f[..4].copy_from_slice(&crc.to_le_bytes());
        f[4..8].copy_from_slice(&digest.to_le_bytes());
        f[8..].copy_from_slice(&FOOTER_MAGIC);
        f
    }
}

use alloc::collections::VecDeque;

use radixox_lib::prefetch::prefetch_l1;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::varint::{put_bytes, put_varint, zigzag};
use valart::ValSer;


use crate::OxidArt;
use crate::digest::{self, Digest};
use crate::value::valart;
use crate::zset::save::ZSer;

const ROOT_RADIX: u16 = u16::MAX;
/// `Frame::next` : plus aucune entrée à traiter.
const NEXT_END: u16 = 256;

/// Nœud oxidart à traiter : `depth` = longueur du chemin au parent (après sa
/// compression), `radix` = octet qui y mène (`ROOT_RADIX` pour la racine), `next` =
/// premier radix d'entrée encore à traiter, `self_done` : valeur propre déjà traitée.
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    idx: u32,
    depth: u32,
    radix: u16,
    next: u16,
    self_done: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    None,
    Hash,
    Set,
    ZSet,
    List,
    Bitset,
}

/// Étape de la save.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Parcours de l'arbre vivant (section principale).
    Walk,
    /// Section de correctifs : grandes chaînes et conteneurs gardés au vidage.
    Heavy,
    /// Section de correctifs : correctifs encodés au vidage, puis fin.
    Tail,
}

/// Curseur d'une save en cours, reprenable d'une tranche à l'autre. Pendant le
/// parcours, il ne garde aucun idx entre deux tranches : la pile est reconstruite
/// depuis `OxidSave::pos` (`seek`).
pub struct SaveCursor {
    pub(crate) stack: Vec<Frame>,
    /// Sous-arbres détachés en cours de parcours (un niveau par détaché imbriqué, le
    /// dernier en cours) : leurs piles restent valides d'une tranche à l'autre.
    pub(crate) det: Vec<DetLevel>,
    /// Le parcours s'est arrêté devant ce détaché, à parcourir d'abord.
    det_due: Option<DetachedRoot>,
    /// La pile décrit l'arbre actuel (faux après une pause du parcours).
    stack_valid: bool,
    /// L'appelant vide les correctifs sur disque (`save_cow_move`) : la save s'arrête
    /// avant d'écrire ceux restés en mémoire (`at_tail`), le temps qu'il réinjecte les
    /// siens dans le flux, puis `release_tail`.
    hold: bool,
    /// Le parcours a avancé `pos` dans cette tranche : une pause n'y est permise
    /// qu'ensuite (sinon la tranche suivante, repartie de `pos`, referait la même
    /// descente sans fin).
    moved: bool,
    phase: Phase,
    /// Clé du nœud courant.
    path: Vec<u8>,
    /// Dernière clé écrite (lcp de la suivante).
    prev: Vec<u8>,
    container: Container,
    ser: ValSer,
    /// Grand ZSet en cours d'écriture (`Container::ZSet`).
    zser: Option<ZSer>,
    /// List en cours d'écriture (`Container::List`).
    lser: Option<crate::list::save::LSer>,
    /// Bitset en cours d'écriture (`Container::Bitset`).
    bser: Option<crate::bitset::save::BSer>,
    /// Enregistrements visités pas encore écrits (au plus `PIPE_DEPTH + 1`),
    /// dans l'ordre du parcours. Voir `PIPE_DEPTH`.
    pending: VecDeque<Pending>,
    /// Buffers d'en-tête recyclés.
    spare: Vec<Vec<u8>>,
    done: bool,
    /// Condensé du contenu écrit (DURABILITY_DESIGN.md §6.4).
    digest: Digest,
    /// Grande chaîne en cours de copie (au-delà de `COPY_PIECE`) et octets déjà écrits :
    /// elle part par morceaux, une tranche peut s'arrêter au milieu.
    copying: Option<(SharedByte, usize)>,
    /// Taille de sortie à partir de laquelle une tranche s'arrête
    /// ([`OxidArt::save_step_limited`]).
    limit: usize,
    /// Préfixe des termes du conteneur valart en cours.
    ctr_prefix: Option<crc32fast::Hasher>,
}

impl SaveCursor {
    /// Empile sur la pile en cours : celle du détaché parcouru, sinon celle du parcours.
    fn stack_push(&mut self, f: Frame) {
        match self.det.last_mut() {
            Some(level) => level.stack.push(f),
            None => self.stack.push(f),
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Les correctifs vidés sur disque seront réinjectés par l'appelant : la save
    /// s'arrêtera à [`at_tail`](Self::at_tail).
    pub fn hold_tail(&mut self) {
        self.hold = true;
    }

    /// Arrêtée avant les derniers correctifs : plus aucun vidage, ceux pris par
    /// `save_cow_move` sont complets ; à réinjecter dans le flux, puis
    /// [`release_tail`](Self::release_tail).
    pub fn at_tail(&self) -> bool {
        self.hold && self.phase == Phase::Tail
    }

    pub fn release_tail(&mut self) {
        self.hold = false;
    }

    /// Condensé de ce qui a été écrit ; complet quand la save est finie.
    pub fn digest(&self) -> Digest {
        self.digest
    }

    /// Début d'un conteneur valart : terme de tête (cardinal T0, tenu par la valeur de
    /// la clé), préfixe gardé pour ses entrées.
    fn begin_container_digest(&mut self, key: Option<(crc32fast::Hasher, Vec<u8>, Option<u64>)>, card: u32, ty: u8) {
        let (pre, key, exp) = key.expect("clé d'un conteneur valart");
        self.digest.add(digest::head_term(&key, ty, exp, card as u64));
        self.ctr_prefix = Some(pre);
    }

    /// Avant de rendre la main : plus aucun pointeur emprunté au slab dans les
    /// enregistrements en attente (I3), et pendant le parcours, pile à reconstruire.
    /// Une pause est permise : hors du parcours, ou après qu'il a avancé.
    fn may_pause(&self) -> bool {
        self.phase != Phase::Walk || self.moved
    }

    fn pause(&mut self) {
        for p in self.pending.iter_mut() {
            p.val.own();
        }
        if self.phase == Phase::Walk {
            self.stack_valid = false;
        }
    }
}

/// Une chaîne plus longue part par morceaux de cette taille au moins.
const COPY_PIECE: usize = 64 << 10;

/// Profondeur du pipeline d'écriture : un enregistrement est écrit
/// `PIPE_DEPTH` enregistrements après sa visite.
/// - visite k : prefetch de la valeur (bloc `SharedByte`, ou racine valart) ;
/// - visite k+1 : conteneur → racine en cache, prefetch de ses entrées ;
/// - visite k+2 : écriture (tout est en cache).
///
/// L'en-tête (tag, lcp, suffixe, TTL) est encodé à la visite : l'ordre des
/// enregistrements reste celui du parcours.
const PIPE_DEPTH: usize = 2;

/// Valeur d'un enregistrement en attente.
enum PVal {
    /// `owned == false` : copie bit à bit d'une `SharedByte` du slab, sans
    /// refcount, valide tant que la tranche n'est pas finie (aucune mutation
    /// pendant une tranche). Rendue possédée (clone) avant une pause.
    Bytes { sb: ManuallyDrop<SharedByte>, owned: bool },
    Int(i64),
    /// Racine, cardinal T0 (tenu dans la valeur de la clé).
    Hash(u32, u32),
    Set(u32, u32),
    /// List : idx de son en-tête (vue T0 lue à l'écriture, comme un ZSet).
    List(u32),
    /// Bitset : idx de son en-tête (vue T0 lue à l'écriture).
    Bitset(u32),
    /// ZSet : idx de son en-tête (vue T0 lue à l'écriture, comme une racine valart, I6).
    ZSet(u32),
    /// Valeur déjà encodée (petit Hash/Set : sérialisé à la visite, aucun
    /// pointeur vers le bloc ne survit à la tranche).
    Encoded(Vec<u8>),
}

impl PVal {
    fn own(&mut self) {
        if let PVal::Bytes { sb, owned } = self
            && !*owned
        {
            *sb = ManuallyDrop::new((**sb).clone());
            *owned = true;
        }
    }
}

impl Drop for PVal {
    fn drop(&mut self) {
        if let PVal::Bytes { sb, owned: true } = self {
            unsafe { ManuallyDrop::drop(sb) };
        }
    }
}

struct Pending {
    head: Vec<u8>,
    val: PVal,
    /// Hash / Set valart : clé, type et échéance des termes de ses entrées.
    key: Option<(crc32fast::Hasher, Vec<u8>, Option<u64>)>,
}

/// Visite k+1 d'un conteneur : sa racine est en cache, prefetch des entrées.
#[inline(always)]
fn warm(p: &Pending) {
    match p.val {
        PVal::Hash(root, _) | PVal::Set(root, _) => valart().prefetch_root_entries(root),
        _ => {}
    }
}

/// Prefetch de la valeur d'un nœud dès sa lecture : le traitement de ses
/// enfants masque la latence. String : bloc `SharedByte` ; Hash/Set : racine
/// valart.
#[inline(always)]
pub(crate) fn prefetch_value(tag: Tag, val: &ValUnion) {
    unsafe {
        match tag {
            Tag::Bytes => val.bytes.prefetch(),
            Tag::Hash | Tag::Set => valart().prefetch_root(val.idx),
            Tag::HashSmall | Tag::SetSmall => prefetch_l1(val.ptr),
            _ => {}
        }
    }
}

#[inline(always)]
fn sub(budget: &mut u32, n: u32) {
    *budget = budget.saturating_sub(n);
}

#[inline]
fn common_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

impl OxidArt {
    /// Démarre une save : fige la vue T0, écrit l'en-tête et la section
    /// ZSet/List (vide depuis v4) dans `out`. Avancer ensuite avec
    /// [`OxidArt::save_step`] puis terminer par [`OxidArt::finish_save`].
    pub fn save_start(&mut self, out: &mut Vec<u8>) -> SaveCursor {
        self.save_start_at(out, &JournalPos::default())
    }

    /// [`save_start`](Self::save_start), le dump contenant le flux de
    /// commandes jusqu'à `pos` (écrit dans l'en-tête).
    pub fn save_start_at(&mut self, out: &mut Vec<u8>, pos: &JournalPos) -> SaveCursor {
        self.begin_save();
        out.extend_from_slice(&format::MAGIC);
        out.push(format::VERSION);
        out.push(format::TTL_UNIT_SECONDS);
        out.extend_from_slice(&self.save.t0.to_le_bytes());
        out.extend_from_slice(&valart().seed().to_le_bytes());
        out.extend_from_slice(&pos.seq.to_le_bytes());
        out.extend_from_slice(&pos.replid);
        out.extend_from_slice(&pos.offset.to_le_bytes());

        // v4 : section vide (ZSet et List sont écrits dans leur enregistrement)
        put_varint(out, 0);
        put_varint(out, 0);

        SaveCursor {
            stack: Vec::new(),
            det: Vec::new(),
            det_due: None,
            stack_valid: false,
            hold: false,
            moved: false,
            phase: Phase::Walk,
            path: Vec::new(),
            prev: Vec::new(),
            container: Container::None,
            ser: ValSer::default(),
            zser: None,
            pending: VecDeque::with_capacity(PIPE_DEPTH + 1),
            spare: Vec::new(),
            done: false,
            digest: Digest::default(),
            ctr_prefix: None,
            lser: None,
            bser: None,
            copying: None,
            limit: usize::MAX,
        }
    }

    /// Une tranche de save : écrit dans `out` jusqu'à épuiser `budget`
    /// (1 par nœud, 1 par valeur ou entrée, +1 par 4 KB). Retourne `true` quand le
    /// dump est complet (marqueur de fin écrit).
    pub fn save_step(&mut self, cur: &mut SaveCursor, out: &mut Vec<u8>, budget: u32) -> bool {
        self.save_step_limited(cur, out, budget, usize::MAX)
    }

    /// Comme [`Self::save_step`], en s'arrêtant aussi dès que `out` atteint `limit` octets
    /// (au premier point d'arrêt permis) : l'appelant écrit dans des tampons de taille fixe
    /// (SAVE_DESIGN.md, « Tampons prêtés par la réserve du GC »). Une grande chaîne part par
    /// morceaux ; une entrée de conteneur part entière (peut dépasser `limit`).
    pub fn save_step_limited(&mut self, cur: &mut SaveCursor, out: &mut Vec<u8>, mut budget: u32, limit: usize) -> bool {
        if cur.done {
            return true;
        }
        cur.moved = false;
        cur.limit = limit;
        self.save.absorb_parts();
        loop {
            if let Some((sb, off)) = &mut cur.copying {
                // au moins un morceau par appel : la copie avance toujours
                let room = limit.saturating_sub(out.len()).max(COPY_PIECE);
                let n = (sb.len() - *off).min(room);
                out.extend_from_slice(&sb[*off..*off + n]);
                *off += n;
                sub(&mut budget, 1 + (n >> 12) as u32);
                if *off < sb.len() {
                    // la copie elle-même est le progrès : pause permise
                    cur.pause();
                    return false;
                }
                cur.copying = None;
            }
            let mark = out.len();
            let finished = match cur.container {
                Container::None => true,
                Container::Hash | Container::Set => valart().ser_step(&mut cur.ser, out, &mut budget),
                Container::ZSet => cur.zser.as_mut().expect("ZSet en cours").step(out, &mut budget),
                Container::List => cur.lser.as_mut().expect("List en cours").step(out, &mut budget, &mut cur.digest),
                Container::Bitset => cur.bser.as_mut().expect("bitset en cours").step(out, &mut budget),
            };
            if let Some(p) = &cur.ctr_prefix {
                let ent = match cur.container {
                    Container::Hash => Some(Ent::Hash),
                    Container::Set => Some(Ent::Set),
                    Container::ZSet => Some(Ent::ZSet),
                    Container::Bitset => Some(Ent::Bitset),
                    _ => None,
                };
                if let Some(ent) = ent {
                    digest_entries(&mut cur.digest, p, &out[mark..], ent);
                }
            }
            if !finished {
                cur.pause();
                return false;
            }
            // fini : plus aucun nœud intact, plus de morceau pour cette racine (ceux du
            // parcours, plages coupées des ZSet, repris d'abord)
            match cur.container {
                Container::Hash | Container::Set => {
                    self.save.binds.remove(&bind_key(NS_VAL, cur.ser.root()));
                }
                Container::ZSet => {
                    // morceaux et gros membres des plages coupées, avec la clé
                    self.save.absorb_parts();
                    let idx = cur.zser.as_ref().expect("ZSet en cours").idx();
                    self.save.binds.remove(&bind_key(NS_ZSET, idx));
                }
                Container::Bitset => {
                    let idx = cur.bser.as_ref().expect("bitset en cours").idx();
                    self.save.binds.remove(&bind_key(NS_BITSET, idx));
                }
                _ => {}
            }
            cur.container = Container::None;
            cur.zser = None;
            cur.lser = None;
            cur.bser = None;
            if (budget == 0 || out.len() >= limit) && cur.may_pause() {
                cur.pause();
                return false;
            }
            if cur.pending.len() > PIPE_DEPTH {
                if let Some(next) = cur.pending.get(1) {
                    warm(next);
                }
                emit_oldest(cur, out, &mut budget);
                continue;
            }
            if let Some(d) = cur.det_due.take() {
                self.start_detached(cur, d);
                continue;
            }
            if let Some(level) = cur.det.last_mut() {
                // la pile d'un détaché survit aux pauses : elle avance toujours
                cur.moved = true;
                match level.stack.pop() {
                    Some(frame) => self.save_node(cur, frame, &mut budget),
                    None => {
                        let level = cur.det.pop().expect("niveau en cours");
                        self.save.walking.pop();
                        cur.path = level.resume;
                    }
                }
                continue;
            }
            if cur.phase == Phase::Walk && !cur.stack_valid {
                self.seek(cur);
                cur.stack_valid = true;
            }
            if let Some(frame) = cur.stack.pop() {
                self.save_node(cur, frame, &mut budget);
                continue;
            }
            if cur.phase == Phase::Walk
                && let Some(d) = self.save.detached.pop()
            {
                // fin de l'arbre vivant : les détachés restants sont tous après (le plus
                // petit chemin d'abord ; ceux de sa région passent pendant son parcours)
                self.start_detached(cur, d);
                continue;
            }
            if !cur.pending.is_empty() {
                if let Some(next) = cur.pending.get(1) {
                    warm(next);
                }
                emit_oldest(cur, out, &mut budget);
                continue;
            }
            match cur.phase {
                Phase::Walk => {
                    // Fin de la section principale : tous les nœuds sous la racine des
                    // clés sont réglés, plus aucun vidage.
                    out.push(format::T_END);
                    self.save.walk_done = true;
                    cur.phase = Phase::Heavy;
                }
                Phase::Heavy => match self.save.heavy.pop() {
                    Some(h) => {
                        cur.path.clear();
                        cur.path.extend_from_slice(&h.key);
                        prefetch_value(h.tag, &h.val);
                        sub(&mut budget, 1);
                        cur.record(h.tag, &h.val, h.exp, true, self.save.t0);
                        // (lié depuis `patch`)
                        // le clone d'une grande chaîne est rendu ici, hors des commandes
                    }
                    None => cur.phase = Phase::Tail,
                },
                Phase::Tail if cur.hold => {
                    self.save.absorb_parts();
                    cur.pause();
                    return false;
                }
                Phase::Tail => {
                    self.save.absorb_parts();
                    self.save.drain_cow(out);
                    cur.digest.merge(core::mem::take(&mut self.save.cow_digest));
                    out.push(format::T_END);
                    cur.done = true;
                    return true;
                }
            }
        }
    }

    /// Commence le parcours du détaché `d`, par-dessus ce qui est en cours.
    fn start_detached(&mut self, cur: &mut SaveCursor, d: DetachedRoot) {
        let parent = d.parent_len as usize;
        let resume = core::mem::replace(&mut cur.path, d.path[..parent].to_vec());
        let root = Frame {
            idx: d.idx,
            depth: d.parent_len,
            radix: d.path[parent] as u16,
            next: 0,
            self_done: false,
        };
        self.save.walking.push(d.path);
        cur.det.push(DetLevel {
            stack: vec![root],
            after: d.after,
            seq: d.seq,
            resume,
        });
    }

    /// Pile du parcours reconstruite depuis la racine : toutes les positions
    /// strictement après `pos`, la plus proche en haut.
    fn seek(&self, cur: &mut SaveCursor) {
        cur.stack.clear();
        cur.path.clear();
        let root = Frame { idx: crate::KEYS, depth: 0, radix: ROOT_RADIX, next: 0, self_done: false };
        if !self.save.started {
            cur.stack.push(root);
            return;
        }
        let k = &self.save.pos[..];
        let mut f = root;
        loop {
            let node = self.node(f.idx);
            let start = f.depth as usize + (f.radix != ROOT_RADIX) as usize;
            let p: &[u8] = &node.prefix;
            let rest = &k[start..];
            let c = common_len(p, rest);
            if c < p.len() {
                // `pos` sort du préfixe : nœud entier devant ou derrière
                if c == rest.len() || rest[c] < p[c] {
                    cur.stack.push(f);
                }
                break;
            }
            let end = start + p.len();
            if k.len() == end {
                cur.stack.push(Frame { self_done: true, ..f });
                break;
            }
            let r = k[end];
            match node.get(r) {
                None => cur.stack.push(Frame { next: r as u16 + 1, self_done: true, ..f }),
                Some(EntryRef::Leaf { sfx, .. }) => {
                    let sfx: &[u8] = sfx.map_or(&[], |s| s);
                    let next = if sfx > &k[end + 1..] { r as u16 } else { r as u16 + 1 };
                    cur.stack.push(Frame { next, self_done: true, ..f });
                }
                Some(EntryRef::Child(c)) => {
                    cur.stack.push(Frame { next: r as u16 + 1, self_done: true, ..f });
                    f = Frame { idx: c, depth: end as u32, radix: r as u16, next: 0, self_done: false };
                    continue;
                }
            }
            break;
        }
        cur.path.extend_from_slice(k);
    }

    /// Traite le nœud de `f` à partir de son entrée `f.next` : valeur propre puis
    /// feuilles en ordre de radix, jusqu'au premier enfant (empilé avec la suite du
    /// nœud) ou à l'épuisement du budget. Un nœud intact n'écrit que tant que son bit
    /// est à 1 ; fini, son bit tombe.
    fn save_node(&mut self, cur: &mut SaveCursor, f: Frame, budget: &mut u32) {
        let depth = f.depth as usize;
        cur.path.truncate(depth);
        if f.radix != ROOT_RADIX {
            cur.path.push(f.radix as u8);
        }
        if !f.self_done && f.next == 0 {
            sub(budget, 1);
        }
        let walk = cur.phase == Phase::Walk;
        let t0 = self.save.t0;
        let OxidArt { map, save, .. } = self;
        let n = map.get(f.idx).expect("nœud du parcours");
        let intact = save.intact.get(f.idx as usize);
        cur.path.extend_from_slice(&n.prefix);
        let node_len = cur.path.len();
        // `pos` = position globale du parcours, vivant ou détaché, qui n'avance que vers
        // l'avant (un détaché coupé en plein parcours revisite des positions déjà réglées).
        // Un détaché coupé derrière n'est pas parcouru ; devant, il l'est à sa place.
        let mark = |save: &mut OxidSave, moved: &mut bool, path: &[u8]| {
            if walk && (!save.started || path > save.pos.as_slice()) {
                save.pos.clear();
                save.pos.extend_from_slice(path);
                save.started = true;
                *moved = true;
            }
        };
        if !f.self_done
            && n.has_val()
            && let Some(i) = det_due_at(
                &save.detached,
                &cur.path,
                false,
                cur.det.last().map_or(u64::MAX, |l| l.seq),
            )
        {
            cur.path.truncate(depth);
            cur.stack_push(f);
            cur.det_due = Some(save.detached.remove(i));
            return;
        }
        // Dans un détaché, un nœud peut avoir été à moitié parcouru avant la coupe : seules
        // les clés après le `pos` de la coupe restent à écrire.
        // (copie : rare, seulement dans un détaché coupé en plein parcours)
        let after = cur.det.last().and_then(|l| l.after.clone());
        let fresh = |_: &OxidSave, key: &[u8]| after.as_deref().is_none_or(|a| key > a);
        if !f.self_done && n.has_val() {
            if intact && fresh(save, &cur.path) {
                prefetch_value(n.tag, &n.val);
                cur.record(n.tag, &n.val, n.exp_and_radix.exp(), false, t0);
                save.bind(n.tag, &n.val, &cur.path, n.exp_and_radix.exp());
            }
            mark(save, &mut cur.moved, &cur.path);
        }
        let len = n.len();
        let mut e = match f.next {
            NEXT_END => len,
            r => match n.search(r as u8) {
                Ok(e) | Err(e) => e,
            },
        };
        while e < len {
            let radix = n.radix_at(e);
            if !save.detached.is_empty() {
                // position de l'entrée : la clé de la feuille, ou le chemin de l'enfant
                cur.path.push(radix);
                let child = matches!(n.entry_ref(e), EntryRef::Child(_));
                if let EntryRef::Leaf { sfx: Some(sfx), .. } = n.entry_ref(e) {
                    cur.path.extend_from_slice(sfx);
                }
                let due = det_due_at(
                    &save.detached,
                    &cur.path,
                    child,
                    cur.det.last().map_or(u64::MAX, |l| l.seq),
                );
                cur.path.truncate(node_len);
                if let Some(i) = due {
                    cur.stack_push(Frame {
                        next: radix as u16,
                        self_done: true,
                        ..f
                    });
                    cur.det_due = Some(save.detached.remove(i));
                    return;
                }
            }
            if *budget == 0 && cur.may_pause() {
                // pause : suite du nœud empilée (le parcours principal la retrouve aussi
                // par `pos` ; les sous-arbres détachés ne bougent plus)
                cur.stack_push(Frame {
                    next: radix as u16,
                    self_done: true,
                    ..f
                });
                return;
            }
            match n.entry_ref(e) {
                EntryRef::Child(c) => {
                    cur.stack_push(Frame {
                        next: radix as u16 + 1,
                        self_done: true,
                        ..f
                    });
                    cur.stack_push(Frame {
                        idx: c,
                        depth: node_len as u32,
                        radix: radix as u16,
                        next: 0,
                        self_done: false,
                    });
                    if let Some(next) = map.get(c) {
                        prefetch_l1(next as *const Node as *const u8);
                        next.prefetch_body();
                    }
                    return;
                }
                EntryRef::Leaf { tag, val, ttl, sfx } => {
                    cur.path.push(radix);
                    if let Some(sfx) = sfx {
                        cur.path.extend_from_slice(sfx);
                    }
                    sub(budget, 1);
                    if intact && fresh(save, &cur.path) {
                        prefetch_value(tag, val);
                        cur.record(tag, val, ttl, false, t0);
                        save.bind(tag, val, &cur.path, ttl);
                    }
                    mark(save, &mut cur.moved, &cur.path);
                    cur.path.truncate(node_len);
                }
            }
            e += 1;
        }
        if intact {
            save.intact.clear(f.idx as usize);
        }
    }
}

impl SaveCursor {
    /// Met en attente l'enregistrement de la clé `self.path` (valeur `tag` /
    /// `val`), sauf si elle est expirée à T0. `own` : clone possédé tout de suite
    /// (valeur gardée pour les correctifs, rendue après l'appel).
    fn record(&mut self, tag: Tag, val: &ValUnion, exp: Option<u64>, own: bool, t0: u64) {
        if exp.is_some_and(|e| e < t0) {
            return;
        }
        let ty = ty_of(tag);
        // I1 : lcp calculé à la visite, valide à l'écriture (ordre FIFO).
        let lcp = common_len(&self.prev, &self.path);
        let ttl = exp.map(|e| e - t0);
        let mut head = self.spare.pop().unwrap_or_default();
        head.clear();
        put_head(&mut head, ty, lcp, &self.path, ttl);
        let mut key = None;
        let val = unsafe {
            match tag {
                _ if is_inline(tag) => {
                    inline_terms(&mut self.digest, &self.path, tag, val, exp);
                    match tag {
                        Tag::Bytes if own => PVal::Bytes { sb: ManuallyDrop::new((*val.bytes).clone()), owned: true },
                        // I3 : copie sans refcount, valide jusqu'à la fin de la tranche.
                        Tag::Bytes => PVal::Bytes { sb: ManuallyDrop::new(core::ptr::read(&*val.bytes)), owned: false },
                        Tag::Int => PVal::Int(val.integer),
                        _ => {
                            let mut enc = Vec::new();
                            encode_inline(&mut enc, tag, val);
                            PVal::Encoded(enc)
                        }
                    }
                }
                // ZSet, List, Bitset : terme ajouté par leur sérialiseur, qui lit la vue T0
                _ => {
                    key = Some((digest::prefix(&self.path, ty, exp), self.path.clone(), exp));
                    match tag {
                        Tag::Hash => PVal::Hash(val.idx, val.cont.card),
                        Tag::Set => PVal::Set(val.idx, val.cont.card),
                        Tag::ZSet => PVal::ZSet(val.idx),
                        Tag::List => PVal::List(val.idx),
                        Tag::Bitset => PVal::Bitset(val.idx),
                        _ => unreachable!("espace interne dans la save"),
                    }
                }
            }
        };
        self.pending.push_back(Pending { head, val, key });
        self.prev.clear();
        self.prev.extend_from_slice(&self.path);
    }
}

/// Termes des entrées de morceaux `varint k | k entrées` (jusqu'à `varint 0` ou la fin
/// de `b`), de préfixe `p`.
fn digest_entries(d: &mut Digest, p: &crc32fast::Hasher, b: &[u8], ent: Ent) -> u64 {
    use radixox_lib::varint::{get_bytes, get_varint};
    let mut pos = 0;
    let mut n = 0;
    while pos < b.len() {
        let k = get_varint(b, &mut pos).expect("morceau écrit");
        // bitset : offsets en écarts, le premier de chaque morceau tel quel
        let mut prev: Option<u64> = None;
        for _ in 0..k {
            let mut h = p.clone();
            if ent == Ent::Bitset {
                let delta = get_varint(b, &mut pos).expect("offset écrit");
                let o = prev.map_or(delta, |p| p + delta);
                prev = Some(o);
                digest::part(&mut h, &(o as u32).to_le_bytes());
                d.add(h);
                continue;
            }
            let score = (ent == Ent::ZSet).then(|| {
                pos += 8;
                &b[pos - 8..pos]
            });
            digest::part(&mut h, get_bytes(b, &mut pos).expect("entrée écrite"));
            if ent == Ent::Hash {
                digest::part(&mut h, get_bytes(b, &mut pos).expect("entrée écrite"));
            }
            if let Some(score) = score {
                digest::part(&mut h, score);
            }
            d.add(h);
        }
        n += k;
    }
    n
}

/// Forme d'une entrée de morceau (`digest_entries`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ent {
    Hash,
    Set,
    ZSet,
    Bitset,
}

/// Écrit l'enregistrement en attente le plus ancien. Un conteneur démarre son
/// sérialiseur ; `save_step` le termine avant toute autre écriture.
fn emit_oldest(cur: &mut SaveCursor, out: &mut Vec<u8>, budget: &mut u32) {
    let mut p = cur.pending.pop_front().expect("enregistrement en attente");
    out.extend_from_slice(&p.head);
    match &p.val {
        PVal::Bytes { sb, .. } if sb.len() > COPY_PIECE => {
            // longueur puis octets par morceaux (`SaveCursor::copying`) : la sortie ne
            // grossit jamais d'une grande valeur entière
            put_varint(out, sb.len() as u64);
            cur.copying = Some(((**sb).clone(), 0));
            sub(budget, 1);
        }
        PVal::Bytes { sb, .. } => {
            put_bytes(out, sb);
            sub(budget, 1 + (sb.len() >> 12) as u32);
        }
        PVal::Int(n) => put_varint(out, zigzag(*n)),
        PVal::Hash(root, card) => {
            valart().ser_begin(*root, false, &mut cur.ser);
            cur.begin_container_digest(p.key.take(), *card, format::T_HASH);
            cur.container = Container::Hash;
        }
        PVal::Set(root, card) => {
            valart().ser_begin(*root, true, &mut cur.ser);
            cur.begin_container_digest(p.key.take(), *card, format::T_SET);
            cur.container = Container::Set;
        }
        PVal::List(idx) => {
            let (_, key, exp) = p.key.take().expect("clé d'une List");
            cur.lser = Some(crate::list::save::ser_begin(*idx, &key, exp));
            cur.container = Container::List;
            sub(budget, 1);
        }
        PVal::Bitset(idx) => {
            let (pre, key, exp) = p.key.take().expect("clé d'un bitset");
            cur.digest.add(digest::presence_term(&key, format::T_BITSET, exp));
            cur.ctr_prefix = Some(pre);
            cur.bser = Some(crate::bitset::save::ser_begin(*idx));
            cur.container = Container::Bitset;
            sub(budget, 1);
        }
        PVal::ZSet(idx) => {
            let (pre, key, exp) = p.key.take().expect("clé d'un ZSet");
            cur.digest.add(digest::presence_term(&key, format::T_ZSET, exp));
            cur.ctr_prefix = Some(pre);
            cur.zser = Some(crate::zset::save::ser_begin(*idx));
            cur.container = Container::ZSet;
            sub(budget, 1);
        }
        PVal::Encoded(buf) => {
            out.extend_from_slice(buf);
            sub(budget, 1 + (buf.len() >> 12) as u32);
        }
    }
    cur.spare.push(core::mem::take(&mut p.head));
}

// ─── Lecture d'un dump ───────────────────────────────────────────────────────

/// Une clé lue dans un dump.
#[derive(Debug, Clone, PartialEq)]
pub struct DumpEntry {
    pub key: Vec<u8>,
    /// Secondes restantes au T0 du dump.
    pub ttl: Option<u64>,
    pub value: crate::Value,
}

#[derive(Debug)]
pub struct Dump {
    pub t0: u64,
    pub seed: u64,
    pub pos: JournalPos,
    pub entries: Vec<DumpEntry>,
    /// Les `main` premières entrées forment la section principale (avant le premier
    /// `T_END`), en ordre lexicographique strict.
    pub main: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DumpError(pub &'static str);

/// Vérifie le pied d'un fichier de dump et renvoie le flux qui le précède,
/// à passer à `parse_dump`.
pub fn check_footer(file: &[u8]) -> Result<&[u8], DumpError> {
    let len = format::footer_len(file.get(4).copied().unwrap_or(format::VERSION));
    let Some(body_len) = file.len().checked_sub(len) else {
        return Err(DumpError("fichier tronqué (pas de pied)"));
    };
    let (body, foot) = file.split_at(body_len);
    if foot[len - 4..] != format::FOOTER_MAGIC {
        return Err(DumpError("fichier tronqué (pied absent)"));
    }
    if crc32fast::hash(body) != u32::from_le_bytes(foot[..4].try_into().unwrap()) {
        return Err(DumpError("crc invalide"));
    }
    Ok(body)
}

/// Entrées d'un morceau de conteneur ajoutées à la valeur de sa clé.
fn merge_part(into: &mut crate::value::Value, value: crate::value::Value) -> Result<(), crate::load::LoadError> {
    match (into, value) {
        (crate::value::Value::Hash(a), crate::value::Value::Hash(b)) => a.extend(b),
        (crate::value::Value::Set(a), crate::value::Value::Set(b)) => a.extend(b),
        (crate::value::Value::Bitset(a), crate::value::Value::Bitset(b)) => {
            a.extend(b);
            a.sort_unstable();
            if a.windows(2).any(|w| w[0] == w[1]) {
                return Err(DumpError("morceau de bitset : offset en double").into());
            }
        }
        (crate::value::Value::ZSet(a), crate::value::Value::ZSet(b)) => {
            for (s, m) in b.iter() {
                if !matches!(a.add(s, m), Some(crate::zset::Added::New)) {
                    return Err(DumpError("morceau de ZSet : membre en double").into());
                }
            }
        }
        _ => return Err(DumpError("morceau d'un autre type").into()),
    }
    Ok(())
}

/// Décode un dump complet (en-tête, section ZSet/List, enregistrements).
///
/// Sert aux tests et aux outils ; le reload du serveur passe par
/// [`OxidArt::load_dump`](crate::OxidArt::load_dump), qui construit l'arbre
/// sans passer par des `DumpEntry`.
pub fn parse_dump(buf: &[u8]) -> Result<Dump, DumpError> {
    use crate::load::{DumpReader, Footer, LoadError};
    let parse = || -> Result<Dump, LoadError> {
        let mut rd = DumpReader::new(buf, Footer::None)?;
        let mut entries: Vec<DumpEntry> = Vec::new();
        let mut main = None;
        // v6 : les morceaux de Hash/Set rejoignent l'entrée de leur clé
        let mut index: Option<alloc::collections::BTreeMap<Vec<u8>, usize>> = None;
        // v9 : List à trous et morceaux des blocs vidés
        let mut holed: Vec<(usize, Vec<crate::load::ListHole>)> = Vec::new();
        let mut list_parts = alloc::collections::BTreeMap::new();
        // morceaux arrivés avant l'enregistrement de leur conteneur
        let mut early: alloc::collections::BTreeMap<Vec<u8>, Vec<crate::value::Value>> = alloc::collections::BTreeMap::new();
        while !rd.done {
            while let Some(head) = rd.next_head()? {
                let value = rd.value(head.ty)?;
                if head.ty == format::T_LIST_PART {
                    let crate::value::Value::List(vals) = value else { unreachable!("morceau de List") };
                    if list_parts.insert(rd.part_block, vals).is_some() {
                        return Err(DumpError("morceau de List en double").into());
                    }
                    continue;
                }
                if !rd.holes.is_empty() {
                    holed.push((entries.len(), core::mem::take(&mut rd.holes)));
                }
                if matches!(head.ty, format::T_HASH_PART | format::T_SET_PART | format::T_ZSET_PART | format::T_BITSET_PART) {
                    let index = index.get_or_insert_with(|| {
                        entries.iter().enumerate().map(|(i, e)| (e.key.clone(), i)).collect()
                    });
                    match index.get(rd.key()) {
                        Some(&at) => merge_part(&mut entries[at].value, value)?,
                        // conteneur écrit par la pile des grosses valeurs, après ses morceaux
                        None => early.entry(rd.key().to_vec()).or_insert_with(Vec::new).push(value),
                    }
                    continue;
                }
                if let Some(index) = &mut index {
                    index.insert(rd.key().to_vec(), entries.len());
                }
                let mut value = value;
                if let Some(parts) = early.remove(rd.key()) {
                    for p in parts {
                        merge_part(&mut value, p)?;
                    }
                }
                entries.push(DumpEntry { key: rd.key().to_vec(), ttl: head.ttl, value });
            }
            main.get_or_insert(entries.len());
        }
        if !early.is_empty() {
            return Err(DumpError("morceau de conteneur sans sa clé").into());
        }
        for (at, holes) in holed {
            let crate::value::Value::List(vals) = &mut entries[at].value else { unreachable!("trous d'une List") };
            *vals = crate::load::fill_holes(core::mem::take(vals), &holes, &mut list_parts)?;
        }
        Ok(Dump {
            t0: rd.t0,
            seed: rd.seed,
            pos: rd.jpos,
            main: main.unwrap_or(entries.len()),
            entries,
        })
    };
    parse().map_err(|e| match e {
        LoadError::Dump(e) => e,
        #[cfg(feature = "std")]
        LoadError::Io(_) => unreachable!("lecture d'une tranche en mémoire"),
        LoadError::Os(_) => unreachable!("lecture d'une tranche en mémoire"),
    })
}
