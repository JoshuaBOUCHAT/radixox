//! Grande forme du ZSet (ANALYSE_ART_UNIFIE.md §13.4) : index (membre → score) + B+tree
//! compté (ordre, rangs), membres = objets à poignée (une seule copie des octets).

#[allow(unused_imports)]
use crate::prelude::*;
use core::cmp::Ordering;

use radixox_lib::handle;

use super::btree::{BTree, Cursor};
use super::index::Index;
use crate::value::valart;

/// Hash d'un membre : celui de valart (graine du processus).
#[inline]
pub fn member_hash(m: &[u8]) -> u64 {
    valart().probe_hash(m)
}

/// Octets du membre `h`. L'objet est `score (8 o, LE) ++ membre`.
#[inline]
pub fn member(h: u32) -> &'static [u8] {
    // SAFETY: poignée tenue par le ZSet ; lue avant toute libération ou pas du GC.
    unsafe { handle::bytes(h).get_unchecked(SCORE..) }
}

/// Octets du score devant le membre dans son objet.
const SCORE: usize = 8;

/// Score (encodé) du membre `h`, lu dans son objet : l'index ne garde que la poignée, et
/// une recherche lit l'objet de toute façon pour comparer le membre.
#[inline]
pub fn score_of(h: u32) -> u64 {
    // SAFETY: comme `member` ; un objet de ZSet a toujours ses 8 o de score.
    unsafe { u64::from_le_bytes(*(handle::bytes(h).as_ptr() as *const [u8; SCORE])) }
}

#[inline]
fn set_score(h: u32, s: u64) {
    // SAFETY: comme `member` ; la save lit les scores dans les feuilles, pas ici.
    unsafe { handle::bytes_mut(h)[..SCORE].copy_from_slice(&s.to_le_bytes()) }
}

/// Nouvel objet du membre `m` de score `s`. `None` : table des poignées pleine.
#[inline]
pub fn new_member(s: u64, m: &[u8]) -> Option<u32> {
    handle::new_obj_with(&s.to_le_bytes(), m)
}

#[inline]
fn tie(a: u32, b: u32) -> Ordering {
    member(a).cmp(member(b))
}

#[inline]
pub(crate) fn rehash(h: u32) -> u64 {
    member_hash(member(h))
}

/// Membres lus d'avance dans une feuille (leur case est déjà préchargée).
const AHEAD: u16 = 4;
/// Plage restante dans la feuille jusqu'à laquelle tous ses membres sont préchargés en y
/// entrant.
const RANGE_WARM: usize = 16;

/// Parcours d'une plage avec pipeline dans la commande (ANALYSE_ART_UNIFIE.md §13.6) : en
/// entrant dans une feuille, la suivante est préchargée, puis les cases de toutes ses
/// poignées ; chaque entrée précharge les octets du membre [`AHEAD`] rangs plus loin.
pub struct Range {
    c: Option<Cursor>,
    back: bool,
    /// Feuille dont les cases ont été préchargées.
    warmed: u32,
    /// Entrées qui restent à rendre (`u32::MAX` : jusqu'au bout) : rien n'est préchargé
    /// au-delà (une plage de 10 ne paie pas les cases de toute la feuille).
    left: u32,
}

impl Range {
    fn new(c: Option<Cursor>, back: bool) -> Self {
        Self { c, back, warmed: u32::MAX, left: u32::MAX }
    }

    /// Au plus `n` entrées.
    #[inline]
    pub fn limit(mut self, n: u32) -> Self {
        self.left = n;
        self
    }

    #[inline]
    fn warm(&mut self, c: Cursor) {
        if self.warmed == c.leaf {
            return;
        }
        self.warmed = c.leaf;
        let hs = BTree::leaf_handles(c.leaf);
        let pos = c.pos as usize;
        // entrées de la plage dans cette feuille
        let here = if self.back { pos + 1 } else { hs.len() - pos };
        let need = (self.left as usize).min(here);
        if (self.left as usize) > here {
            let (prev, next) = BTree::leaf_links(c.leaf);
            let other = if self.back { prev } else { next };
            if other != u32::MAX {
                super::btree::prefetch(other);
            }
        }
        let span = if self.back { &hs[pos + 1 - need..=pos] } else { &hs[pos..pos + need] };
        for &h in span {
            radixox_lib::prefetch::prefetch_l1(handle::slot_ptr(h) as *const u8);
        }
        // plage bornée et courte : ses membres tout de suite (cases déjà en cache si la
        // chaîne AMAC est passée) ; sinon les premiers, les suivants à `AHEAD` d'avance
        if need <= RANGE_WARM {
            for &h in span {
                radixox_lib::prefetch::prefetch_l1(handle::addr(h) as *const u8);
            }
        } else {
            for k in 0..AHEAD {
                if let Some(&h) = self.ahead(hs, c.pos, k) {
                    radixox_lib::prefetch::prefetch_l1(handle::addr(h) as *const u8);
                }
            }
        }
    }

    #[inline]
    fn ahead<'a>(&self, hs: &'a [u32], pos: u16, k: u16) -> Option<&'a u32> {
        if u32::from(k) >= self.left {
            return None;
        }
        if self.back { pos.checked_sub(k).and_then(|p| hs.get(p as usize)) } else { hs.get((pos + k) as usize) }
    }
}

impl Iterator for Range {
    type Item = (u64, &'static [u8]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        let c = self.c?;
        // `left` compte encore l'entrée courante pendant les préchargements
        self.warm(c);
        if let Some(&h) = self.ahead(BTree::leaf_handles(c.leaf), c.pos, AHEAD) {
            radixox_lib::prefetch::prefetch_l1(handle::addr(h) as *const u8);
        }
        let (s, h) = BTree::entry(c);
        self.c = if self.back { BTree::prev(c) } else { BTree::next(c) };
        if self.left != u32::MAX {
            self.left -= 1;
        }
        Some((s, member(h)))
    }
}

/// Résultat d'un ajout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
    New,
    /// Ancien score (encodé).
    Updated(u64),
    Unchanged,
}

/// En-tête de la grande forme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZLarge {
    pub(crate) tree: BTree,
    pub(crate) index: Index,
    /// Entrées de l'index dont le membre a été décroché par un retrait de plage
    /// ([`remove_range`](Self::remove_range)) et pas encore nettoyé (`lazy`) : tant qu'il
    /// y en a, une entrée trouvée n'est valable que si le B+tree la contient.
    pub(crate) stale: u32,
}

/// Plage à partir de laquelle un retrait décroche les feuilles du milieu au lieu de
/// retirer membre par membre.
pub const CUT_MIN: u32 = 256;

impl ZLarge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Depuis des `(score, membre)` triés (passage petite → grande, rechargement). `None` :
    /// table des poignées pleine (rien n'est gardé).
    pub fn from_sorted<'a>(entries: impl ExactSizeIterator<Item = (u64, &'a [u8])>) -> Option<Self> {
        let mut hs = Vec::with_capacity(entries.len());
        for (s, m) in entries {
            match new_member(s, m) {
                Some(h) => hs.push((s, h)),
                None => {
                    for (_, h) in hs {
                        super::save::free_handle(h);
                    }
                    return None;
                }
            }
        }
        Self::from_tree(BTree::from_sorted(hs))
    }

    /// Grande forme sur un B+tree construit dans l'ordre (rechargement : poignées créées
    /// au fil de la lecture, sans copie intermédiaire des membres) ; l'index est rempli en
    /// parcourant ses feuilles. Prend la propriété des poignées ; `None` (toutes rendues)
    /// si un membre est en double.
    pub fn from_tree(tree: BTree) -> Option<Self> {
        let mut index = Index::new();
        let dup = tree.iter().any(|(s, h)| {
            let hm = rehash(h);
            if index.find(hm, |x| member(x) == member(h)).is_some() {
                return true;
            }
            debug_assert_eq!(score_of(h), s);
            let _ = s;
            index.insert(hm, h, rehash);
            false
        });
        let mut z = Self { tree, index, stale: 0 };
        if dup {
            // membre en double (dump corrompu) : tout est rendu (l'arbre tient toutes les
            // poignées)
            z.release();
            return None;
        }
        Some(z)
    }

    #[inline]
    pub fn len(&self) -> u32 {
        self.tree.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    /// `(poignée, score)` de `m`.
    #[inline]
    pub fn get(&self, m: &[u8]) -> Option<(u32, u64)> {
        self.find_live(member_hash(m), m).map(|l| {
            let h = Index::entry(l);
            (h, score_of(h))
        })
    }

    /// Entrée de `m` (hash `hm`) dans l'index, sauf entrée périmée (membre décroché pas
    /// encore nettoyé : sa poignée vit encore, le B+tree ne la contient plus).
    #[inline]
    fn find_live(&self, hm: u64, m: &[u8]) -> Option<super::index::Loc> {
        self.index.find(hm, |h| member(h) == m && (self.stale == 0 || self.tree.find(score_of(h), h, &tie).is_some()))
    }

    /// Retire les rangs `[lo, hi)` ; `zset` : idx de l'en-tête. Au-delà de [`CUT_MIN`], les
    /// feuilles du milieu sont décrochées d'un coup (leurs entrées d'index deviennent
    /// périmées) et rendues par tranches (`lazy`) ; les bouts, membre par membre.
    pub fn remove_range(&mut self, zset: u32, lo: u32, hi: u32) -> u32 {
        let mut cut = 0;
        if hi - lo >= CUT_MIN
            && let Some((stack, n)) = self.tree.cut_middle(lo, hi)
        {
            cut = n;
            self.stale += n;
            super::lazy::bury(zset, stack);
        }
        for _ in 0..(hi - lo) - cut {
            let (s, h) = BTree::entry(self.tree.select(lo).expect("rang de la plage"));
            self.index.remove(rehash(h), |x| x == h).expect("entrée d'index");
            let ok = self.tree.remove(s, h, &tie);
            debug_assert!(ok);
            super::save::free_handle(h);
        }
        hi - lo
    }

    /// Ajoute `m` ou change son score. `None` : table des poignées pleine.
    pub fn add(&mut self, s: u64, m: &[u8]) -> Option<Added> {
        self.upsert(m, |_| Some(s))
    }

    /// Ajoute ou met à jour `m` en une seule recherche dans l'index : `f(ancien score)`
    /// donne le nouveau, ou `None` pour ne rien changer (`Added::Unchanged`). `None` :
    /// table des poignées pleine.
    pub fn upsert(&mut self, m: &[u8], f: impl FnOnce(Option<u64>) -> Option<u64>) -> Option<Added> {
        let hm = member_hash(m);
        if let Some(loc) = self.find_live(hm, m) {
            let h = Index::entry(loc);
            let old = score_of(h);
            let Some(s) = f(Some(old)).filter(|&s| s != old) else { return Some(Added::Unchanged) };
            self.tree.update(old, h, s, &tie);
            set_score(h, s);
            return Some(Added::Updated(old));
        }
        let Some(s) = f(None) else { return Some(Added::Unchanged) };
        let h = new_member(s, m)?;
        self.tree.insert(s, h, &tie);
        self.index.insert(hm, h, rehash);
        Some(Added::New)
    }

    /// Retire `m` ; rend son score.
    pub fn remove(&mut self, m: &[u8]) -> Option<u64> {
        let stale = self.stale;
        let tree = self.tree;
        let h = self
            .index
            .remove(member_hash(m), |h| member(h) == m && (stale == 0 || tree.find(score_of(h), h, &tie).is_some()))?;
        let s = score_of(h);
        let ok = self.tree.remove(s, h, &tie);
        debug_assert!(ok);
        super::save::free_handle(h);
        Some(s)
    }

    /// Rang de `m` (croissant).
    pub fn rank(&self, m: &[u8]) -> Option<u32> {
        let (h, s) = self.get(m)?;
        Some(self.tree.rank(s, h, &tie))
    }

    /// Position du rang `r`.
    #[inline]
    pub fn select(&self, r: u32) -> Option<Cursor> {
        self.tree.select(r)
    }

    /// `(score, membre)` à partir du rang `r`, croissants.
    pub fn iter_from(&self, r: u32) -> Range {
        Range::new(self.tree.select(r), false)
    }

    /// `(score, membre)` à partir du rang `r`, décroissants.
    pub fn iter_back_from(&self, r: u32) -> Range {
        Range::new(self.tree.select(r), true)
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &'static [u8])> {
        self.iter_from(0)
    }

    /// Premier rang dont le score est `> s` (`after_equal`) ou `>= s` : bornes par score,
    /// nœuds balayés sans branche.
    pub fn score_bound(&self, s: u64, after_equal: bool) -> u32 {
        let o = if after_equal { Ordering::Greater } else { Ordering::Less };
        self.tree.lower_bound_key(s, |_| o).0
    }

    /// Premier rang dont l'entrée n'est pas avant la sonde (`probe(score, membre)`).
    pub fn lower_bound(&self, mut probe: impl FnMut(u64, &[u8]) -> Ordering) -> u32 {
        self.tree.lower_bound(|s, h| probe(s, member(h))).0
    }

    /// Rend tout : membres, nœuds de l'arbre et de l'index ; reste vide.
    pub fn release(&mut self) {
        for (_, h) in self.tree.iter() {
            super::save::free_handle(h);
        }
        self.tree.free_all();
        self.index.free_all();
    }

    /// Vérificateur : arbre et index cohérents entre eux (mêmes couples), chacun valide.
    pub fn verify(&self) -> Result<(), String> {
        self.tree.verify(&tie)?;
        self.index.verify(rehash)?;
        if self.tree.len() + self.stale != self.index.len() {
            return Err(format!("arbre {} entrées + {} périmées, index {}", self.tree.len(), self.stale, self.index.len()));
        }
        for (s, h) in self.tree.iter() {
            match self.index.find(rehash(h), |x| x == h).map(|l| score_of(Index::entry(l))) {
                Some(is) if is == s => {}
                other => return Err(format!("poignée {h} : arbre {s}, index {other:?}")),
            }
        }
        Ok(())
    }
}
