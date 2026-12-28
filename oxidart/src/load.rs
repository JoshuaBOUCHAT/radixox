//! Reload d'un dump (SAVE_DESIGN.md §5 « Contiguïté des préfixes et reload en
//! masse »).
//!
//! # Construction ascendante
//!
//! Le dump est en ordre DFS : chaque sous-arbre est d'un bloc, et chaque clé
//! est codée par `lcp` (préfixe commun avec la précédente) + suffixe. L'arbre
//! se reconstruit en un seul passage, sans recherche ni split, comme un arbre
//! des suffixes à partir d'un tableau LCP :
//!
//! - la pile contient les nœuds **ouverts** du chemin de la dernière clé
//!   gardée, chacun connu par sa profondeur de fin (`end`), sa valeur et ses
//!   enfants déjà construits (dans un `Vec` partagé) ;
//! - une nouvelle clé de lcp `l` **ferme** tous les nœuds ouverts dont
//!   `end > l` : aucune clé suivante ne peut plus passer par eux (en ordre
//!   DFS, `lcp(a, c) = min(lcp(a, b), lcp(b, c))`) ;
//! - un nœud n'est alloué qu'à sa fermeture : son début est alors connu,
//!   `max(fin du nœud ouvert en dessous, l)`, donc sa compression est
//!   définitive. Si `l` tombe au milieu de lui, un nœud de branchement
//!   (sans valeur) est ouvert à la profondeur `l` et devient son parent.
//!
//! Une lecture d'un seul enregistrement d'avance ne suffirait pas à créer les
//! nœuds de haut en bas sans split : avec `abcd, abcx, ab_`, rien n'annonce
//! le branchement à la profondeur 2 quand on crée `abc`.
//!
//! Les nœuds sont alloués en post-ordre (enfants avant parents), à la suite
//! dans le HiSlab : chaque sous-arbre est contigu en mémoire. Le seul retour
//! sur un nœud déjà alloué est l'écriture de `parent_idx` sur ses enfants.
//!
//! # Lecture par fragments
//!
//! [`DumpReader`] lit n'importe quel [`Read`] par morceaux de 1 MB dans une
//! fenêtre réutilisée : seul l'enregistrement en cours doit y tenir (la plus
//! grande valeur l'agrandit). Le crc du pied est calculé au fil de la lecture
//! et vérifié en fin de flux (`OxidArt::load_file`). La compression (§5
//! « Compression ») est un `Read` qui décompresse
//! ([`ZstdReader`](crate::compress::ZstdReader)) : le constructeur ne voit que
//! le flux brut.
//!
//! Clés expirées (expiration `t0 + ttl` < `now`) : sautées. Le chemin
//! construit (`kept`) ne contient que des clés gardées ; le lcp effectif avec
//! la dernière clé gardée est le minimum des lcp lus depuis.

#[allow(unused_imports)]
use crate::prelude::*;
use alloc::collections::{BTreeMap, VecDeque};
use hashbrown::HashMap;
use core::mem::ManuallyDrop;

use radixox_lib::shared_byte::SharedByte;
use radixox_lib::varint::{get_bytes, get_varint, unzigzag};

use crate::compact_path::CompactPath;
use crate::node::{Entry, Leaf, Node};
use crate::digest::{Digest, value_terms};
use crate::save::{DumpError, JournalPos, format};
use crate::small::{self, SMALL_MAX};
use crate::value::{Cont, RawVal, Tag, ValUnion, alloc_list, alloc_zset, valart};
use crate::zset::{ZSet, encode_score};
use crate::{OxidArt, Value, Walk};

const TRUNC: DumpError = DumpError("dump tronqué");

// ─── Lecture du flux ─────────────────────────────────────────────────────────

/// Taille visée d'une lecture dans la source : la fenêtre ne garde que
/// l'enregistrement en cours plus ce qui suit (la plus grande valeur seule
/// peut l'agrandir), jamais le fichier entier.
const READ_CHUNK: usize = 1 << 20;
/// Garde-fou contre une longueur aberrante (dump corrompu sans pied) : une
/// valeur Redis fait au plus 512 MB.
const MAX_LEN: u64 = 1 << 32;

/// Erreur de reload : lecture de la source, ou dump invalide.
#[derive(Debug)]
pub enum LoadError {
    #[cfg(feature = "std")]
    Io(std::io::Error),
    /// Lecture d'une source sans `std` (descripteur lu par appel direct).
    Os(radixox_lib::sys::OsError),
    Dump(DumpError),
}

impl From<DumpError> for LoadError {
    fn from(e: DumpError) -> Self {
        Self::Dump(e)
    }
}
#[cfg(feature = "std")]
impl From<std::io::Error> for LoadError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl core::fmt::Display for LoadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            #[cfg(feature = "std")]
            Self::Io(e) => write!(f, "lecture : {e}"),
            Self::Os(e) => write!(f, "lecture : {e}"),
            Self::Dump(e) => write!(f, "dump invalide : {}", e.0),
        }
    }
}
impl core::error::Error for LoadError {}

/// Source d'octets du rechargement : tout `std::io::Read` sous `std` (fichier), une
/// tranche en mémoire sans ; un appelant `no_std` l'implémente sur son lecteur de
/// fichier ([`LoadError::Os`]). `Interrupted` est réessayé ici.
pub trait Source {
    /// Comme `Read::read` : 0 à la fin de la source.
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, LoadError>;
}

#[cfg(feature = "std")]
impl<R: std::io::Read> Source for R {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, LoadError> {
        loop {
            match self.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                r => return Ok(r?),
            }
        }
    }
}

#[cfg(not(feature = "std"))]
impl Source for &[u8] {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, LoadError> {
        let n = buf.len().min(self.len());
        buf[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
}

/// Premiers octets déjà lus (détection du magic zstd), rendus avant la suite.
struct Prefixed<R> {
    head: [u8; 4],
    pos: usize,
    len: usize,
    src: R,
}

impl<R: Source> Source for Prefixed<R> {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, LoadError> {
        if self.pos < self.len {
            let n = buf.len().min(self.len - self.pos);
            buf[..n].copy_from_slice(&self.head[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.src.read_some(buf)
    }
}

/// Corps d'un dump : brut, ou décompressé au fil de la lecture.
enum Body<R> {
    Raw(Prefixed<R>),
    #[cfg(feature = "zstd")]
    Zstd(crate::compress::ZstdReader<Prefixed<R>>),
}

impl<R: Source> Source for Body<R> {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, LoadError> {
        match self {
            Self::Raw(r) => r.read_some(buf),
            #[cfg(feature = "zstd")]
            Self::Zstd(r) => r.read_some(buf),
        }
    }
}

/// Premiers octets d'une frame zstd (magic 0xFD2FB528, little-endian).
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Le flux se termine-t-il par le pied du fichier (crc32 + `RXDE`) ?
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Footer {
    /// Flux brut (en mémoire, tests) : `T_END` puis fin.
    None,
    /// Fichier : `T_END`, pied, fin ; le crc est calculé au fil de la lecture.
    Crc,
}

/// En-tête d'un enregistrement ; la clé complète est dans
/// [`DumpReader::key`], la valeur reste à lire.
pub(crate) struct Head {
    pub(crate) ty: u8,
    pub(crate) ttl: Option<u64>,
    pub(crate) lcp: usize,
}

/// Lecteur séquentiel d'un dump, par fragments : il lit la source par
/// morceaux de [`READ_CHUNK`] dans une fenêtre et n'en garde que le reste non
/// consommé. La source est n'importe quel [`Read`] : fichier, tranche en
/// mémoire, et plus tard décompresseur (le constructeur ne voit que le flux
/// brut). Usage : `next_head`, puis exactement une lecture de valeur.
pub(crate) struct DumpReader<R> {
    src: R,
    /// Fenêtre allouée une fois (agrandie seulement pour une valeur plus
    /// grande) : `buf[pos..end]` reste à lire, `buf[end..]` est libre.
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
    footer: Footer,
    /// crc des octets déjà sortis de la fenêtre (mode `Footer::Crc`).
    crc: crc32fast::Hasher,
    /// Nombre d'octets déjà sortis de la fenêtre.
    gone: u64,
    pub(crate) t0: u64,
    pub(crate) seed: u64,
    /// Position du flux de commandes (v2 ; défaut en v1).
    pub(crate) jpos: JournalPos,
    /// Condensé du pied (v2, mode `Footer::Crc`), lu après `T_END`.
    pub(crate) footer_digest: Option<u32>,
    /// v9 : trous de la dernière List lue (blocs vidés pendant la save).
    pub(crate) holes: Vec<ListHole>,
    /// v9 : bloc du dernier `T_LIST_PART` lu.
    pub(crate) part_block: u32,
    key: Vec<u8>,
    /// Aucune clé lue : la première peut être vide.
    first_key: bool,
    /// v5 : section principale lue, la suite est la section de correctifs.
    pub(crate) main_done: bool,
    /// Marqueur de fin lu, pied vérifié.
    pub(crate) done: bool,
}

impl<R: Source> DumpReader<R> {
    /// Lit l'en-tête.
    pub(crate) fn new(src: R, footer: Footer) -> Result<Self, LoadError> {
        let mut rd = Self {
            src,
            buf: Vec::new(),
            pos: 0,
            end: 0,
            eof: false,
            footer,
            crc: crc32fast::Hasher::new(),
            gone: 0,
            t0: 0,
            seed: 0,
            jpos: JournalPos::default(),
            footer_digest: None,
            holes: Vec::new(),
            part_block: 0,
            key: Vec::new(),
            first_key: true,
            main_done: false,
            done: false,
        };
        if rd.fixed(4)? != format::MAGIC {
            return Err(DumpError("magic invalide").into());
        }
        if rd.byte()? != format::VERSION {
            return Err(DumpError("dump d'une autre version de RadixOx : ce binaire ne lit que la sienne").into());
        }
        rd.t0 = rd.u64_le()?;
        rd.seed = rd.u64_le()?;
        rd.jpos.seq = rd.u64_le()?;
        rd.jpos.replid = rd.fixed(20)?.try_into().unwrap();
        rd.jpos.offset = rd.u64_le()?;
        Ok(rd)
    }

    /// Garantit `n` octets lisibles à `pos`.
    #[inline]
    fn ensure(&mut self, n: usize) -> Result<(), LoadError> {
        if self.end - self.pos >= n { Ok(()) } else { self.refill(n) }
    }

    /// Sort les octets consommés de la fenêtre (crc), ramène le reste au
    /// début, puis lit la source jusqu'à avoir `n` octets.
    #[cold]
    fn refill(&mut self, n: usize) -> Result<(), LoadError> {
        if self.footer == Footer::Crc {
            self.crc.update(&self.buf[..self.pos]);
        }
        self.buf.copy_within(self.pos..self.end, 0);
        self.gone += self.pos as u64;
        self.end -= self.pos;
        self.pos = 0;
        while self.end < n {
            if self.end == self.buf.len() {
                // une longueur lue dans un dump corrompu ne réserve rien : la fenêtre double
                // au fil des octets vraiment reçus
                self.buf.resize(n.min(2 * self.end).max(READ_CHUNK), 0);
            }
            if self.eof {
                return Err(match self.footer {
                    Footer::Crc => DumpError("fichier tronqué"),
                    Footer::None => TRUNC,
                }
                .into());
            }
            match self.src.read_some(&mut self.buf[self.end..])? {
                0 => self.eof = true,
                k => self.end += k,
            }
        }
        Ok(())
    }

    #[inline]
    fn fixed(&mut self, n: usize) -> Result<&[u8], LoadError> {
        self.ensure(n)?;
        let b = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(b)
    }
    #[inline]
    fn byte(&mut self) -> Result<u8, LoadError> {
        Ok(self.fixed(1)?[0])
    }
    #[inline]
    fn u64_le(&mut self) -> Result<u64, LoadError> {
        Ok(u64::from_le_bytes(self.fixed(8)?.try_into().unwrap()))
    }
    #[inline]
    fn varint(&mut self) -> Result<u64, LoadError> {
        // Chemin rapide : décodage direct dans la fenêtre.
        if let Some(v) = get_varint(&self.buf[..self.end], &mut self.pos) {
            return Ok(v);
        }
        self.varint_slow()
    }
    #[cold]
    fn varint_slow(&mut self) -> Result<u64, LoadError> {
        self.ensure(1)?;
        // Longueur lue dans le premier octet (radixox_lib::varint).
        let extra = self.buf[self.pos].leading_ones() as usize;
        self.ensure(if extra == 8 { 9 } else { 1 + extra })?;
        Ok(get_varint(&self.buf[..self.end], &mut self.pos).expect("octets garantis"))
    }
    #[inline]
    fn len(&mut self) -> Result<usize, LoadError> {
        let n = self.varint()?;
        if n > MAX_LEN {
            return Err(DumpError("longueur aberrante").into());
        }
        Ok(n as usize)
    }
    /// Comme [`bytes`](Self::bytes), emprunté à la fenêtre (valable jusqu'à la lecture
    /// suivante) : pour une donnée recopiée ailleurs, sans `SharedByte` temporaire.
    #[inline]
    fn bytes_ref(&mut self) -> Result<&[u8], LoadError> {
        let mut p = self.pos;
        if let Some(n) = get_bytes(&self.buf[..self.end], &mut p).map(<[u8]>::len) {
            self.pos = p;
            return Ok(&self.buf[p - n..p]);
        }
        let n = self.len()?;
        self.fixed(n)
    }
    #[inline]
    fn bytes(&mut self) -> Result<SharedByte, LoadError> {
        let p0 = self.pos;
        if let Some(b) = get_bytes(&self.buf[..self.end], &mut self.pos) {
            return Ok(SharedByte::from_slice(b));
        }
        self.pos = p0;
        let n = self.len()?;
        Ok(SharedByte::from_slice(self.fixed(n)?))
    }

    /// Enregistrement suivant (`None` au marqueur de fin d'une section ; après la
    /// dernière, le pied éventuel et la fin de la source sont vérifiés et `done` est
    /// posé). Met à jour [`key`](Self::key).
    pub(crate) fn next_head(&mut self) -> Result<Option<Head>, LoadError> {
        if self.done {
            return Ok(None);
        }
        let tag = self.byte()?;
        if tag == format::T_END {
            if !self.main_done {
                self.main_done = true;
                return Ok(None);
            }
            self.finish()?;
            self.done = true;
            return Ok(None);
        }
        let lcp = self.varint()? as usize;
        let suffix_len = self.len()?;
        let ttl = if tag & format::TTL_BIT != 0 { Some(self.varint()?) } else { None };
        if lcp > self.key.len() {
            return Err(DumpError("lcp plus long que la clé précédente").into());
        }
        self.ensure(suffix_len)?;
        // Section principale : ordre strict (constructeur ascendant). Le lcp est exact, la
        // clé prolonge donc la précédente ou la dépasse à son premier octet propre.
        if !self.main_done {
            let ordered = match (self.key.get(lcp), self.buf[self.pos..self.pos + suffix_len].first()) {
                (_, None) => self.first_key,
                (None, Some(_)) => true,
                (Some(prev), Some(new)) => new > prev,
            };
            if !ordered {
                return Err(DumpError("clés hors d'ordre").into());
            }
            self.first_key = false;
        }
        self.key.truncate(lcp);
        self.key.extend_from_slice(&self.buf[self.pos..self.pos + suffix_len]);
        self.pos += suffix_len;
        Ok(Some(Head { ty: tag & format::TYPE_MASK, ttl, lcp }))
    }

    /// Après `T_END` : pied (crc de tout ce qui précède), puis fin de source.
    fn finish(&mut self) -> Result<(), LoadError> {
        if self.footer == Footer::Crc {
            self.crc.update(&self.buf[..self.pos]);
            self.buf.copy_within(self.pos..self.end, 0);
            self.gone += self.pos as u64;
            self.end -= self.pos;
            self.pos = 0;
            let crc = self.crc.clone().finalize();
            // Le pied lui-même n'entre pas dans le crc.
            self.footer = Footer::None;
            let len = format::FOOTER_LEN;
            self.ensure(len).map_err(|_| DumpError("fichier tronqué (pied absent)"))?;
            let foot = self.fixed(len)?;
            if foot[len - 4..] != format::FOOTER_MAGIC {
                return Err(DumpError("fichier tronqué (pied absent)").into());
            }
            if crc != u32::from_le_bytes(foot[..4].try_into().unwrap()) {
                return Err(DumpError("crc invalide").into());
            }
            self.footer_digest = Some(u32::from_le_bytes(foot[4..8].try_into().unwrap()));
        }
        if self.pos != self.end {
            return Err(DumpError("octets après le marqueur de fin").into());
        }
        while !self.eof {
            let mut probe = [0u8; 1];
            match self.src.read_some(&mut probe)? {
                0 => self.eof = true,
                _ => return Err(DumpError("octets après le marqueur de fin").into()),
            }
        }
        Ok(())
    }

    /// Octets du flux brut déjà consommés.
    fn consumed(&self) -> u64 {
        self.gone + self.pos as u64
    }

    /// Clé de l'enregistrement courant.
    pub(crate) fn key(&self) -> &[u8] {
        &self.key
    }

    /// Entrée suivante d'un ZSet en morceaux (v7) : `left` entrées restent dans le morceau
    /// en cours ; `None` à la fin (`varint 0`).
    fn zset_next(&mut self, left: &mut u64) -> Result<Option<(u64, SharedByte)>, LoadError> {
        if *left == 0 {
            *left = self.varint()?;
            if *left == 0 {
                return Ok(None);
            }
        }
        *left -= 1;
        let score = f64::from_bits(self.u64_le()?);
        if score.is_nan() {
            return Err(DumpError("score NaN").into());
        }
        Ok(Some((encode_score(score), self.bytes()?)))
    }

    /// ZSet en morceaux (v7) : les premières entrées en tampon tant qu'elles tiennent dans
    /// la petite forme ; au-delà, la grande forme au fil de la lecture (`zset_large`).
    fn zset_chunks(&mut self) -> Result<ZSet, LoadError> {
        let mut left = 0;
        let mut entries: Vec<(u64, SharedByte)> = Vec::new();
        while entries.len() <= crate::zset::small::MAX_MEMBERS {
            let Some((s, m)) = self.zset_next(&mut left)? else {
                return ZSet::from_sorted(entries.iter().map(|(s, m)| (*s, m.as_slice())))
                    .ok_or(DumpError("ZSet : membre en double ou hors d'ordre, ou table des poignées pleine").into());
            };
            if entries.last().is_some_and(|(ps, pm)| (*ps, pm.as_slice()) >= (s, m.as_slice())) {
                return Err(DumpError("ZSet hors d'ordre").into());
            }
            entries.push((s, m));
        }
        self.zset_large(left, entries)
    }

    /// Grande forme (plus de [`MAX_MEMBERS`](crate::zset::small::MAX_MEMBERS) membres) : chaque
    /// membre devient sa poignée dès sa lecture, emprunté à la fenêtre, et va droit dans
    /// le B+tree construit au fil de la lecture ; l'index suit, sur les feuilles. Aucune
    /// copie intermédiaire : le pic du rechargement est la taille finale. L'ordre est
    /// vérifié contre le membre précédent, déjà en poignée ; en cas d'erreur, l'arbre
    /// partiel et ses poignées sont rendus.
    ///
    /// `head` (entrées déjà lues, dans l'ordre) d'abord, puis `left`
    /// entrées du morceau en cours et les morceaux suivants jusqu'à `varint 0`.
    fn zset_large(&mut self, mut left: u64, head: Vec<(u64, SharedByte)>) -> Result<ZSet, LoadError> {
        use crate::zset::btree::BTree;
        let mut err: Option<LoadError> = None;
        let mut prev: Option<(u64, u32)> = None;
        let mut head = head.into_iter();
        let mut end = false;
        let entries = core::iter::from_fn(|| {
            if err.is_some() || end {
                return None;
            }
            let r = (|| {
                if let Some((s, m)) = head.next() {
                    let h = crate::zset::large::new_member(s, &m).ok_or(DumpError("table des poignées pleine"))?;
                    return Ok(Some((s, h)));
                }
                if left == 0 {
                    left = self.varint()?;
                    if left == 0 {
                        return Ok(None);
                    }
                }
                left -= 1;
                let score = f64::from_bits(self.u64_le()?);
                if score.is_nan() {
                    return Err(DumpError("score NaN").into());
                }
                let s = encode_score(score);
                let m = self.bytes_ref()?;
                let h = crate::zset::large::new_member(s, m).ok_or(DumpError("table des poignées pleine"))?;
                Ok(Some((s, h)))
            })();
            match r {
                Ok(Some(e)) => {
                    if prev.is_some_and(|(ps, ph)| (ps, crate::zset::large::member(ph)) >= (e.0, crate::zset::large::member(e.1))) {
                        crate::zset::save::free_handle(e.1);
                        err = Some(DumpError("ZSet hors d'ordre").into());
                        return None;
                    }
                    prev = Some(e);
                    Some(e)
                }
                Ok(None) => {
                    end = true;
                    None
                }
                Err(e) => {
                    err = Some(e);
                    None
                }
            }
        });
        let mut tree = BTree::from_sorted(entries);
        if let Some(e) = err {
            for (_, h) in tree.iter() {
                crate::zset::save::free_handle(h);
            }
            tree.free_all();
            return Err(e);
        }
        // from_tree rend lui-même les poignées s'il refuse
        Ok(ZSet::from_tree(tree).ok_or(DumpError("ZSet : membre en double"))?)
    }

    fn list(&mut self) -> Result<VecDeque<SharedByte>, LoadError> {
        self.holes.clear();
        // morceaux et trous dans l'ordre T0, jusqu'à `varint 0`
        let mut out = VecDeque::new();
        loop {
            match self.varint()? {
                0 => return Ok(out),
                1 => {
                    let b = u32::try_from(self.varint()?).map_err(|_| DumpError("List : bloc invalide"))?;
                    let count = u32::try_from(self.varint()?).map_err(|_| DumpError("List : trou invalide"))?;
                    let (a, s) = (self.u64_le()?, self.u64_le()?);
                    self.holes.push(ListHole { pos: out.len(), b, count, a, s });
                }
                t => {
                    for _ in 1..t {
                        out.push_back(self.bytes()?);
                    }
                }
            }
        }
    }

    /// Offsets d'un bitset en morceaux (v8) : `varint k | k offsets` (le premier tel quel,
    /// puis les écarts) jusqu'à `varint 0`, strictement croissants d'un morceau à l'autre
    /// (vide permis : ses morceaux sont dans les correctifs).
    fn bitset_chunks(&mut self) -> Result<Vec<u32>, LoadError> {
        let mut v: Vec<u32> = Vec::new();
        loop {
            let n = self.varint()?;
            if n == 0 {
                return Ok(v);
            }
            if n > crate::bitset::END {
                return Err(DumpError("bitset : nombre de bits invalide").into());
            }
            v.reserve(n.min(1 << 20) as usize);
            let mut prev: Option<u64> = None;
            for _ in 0..n {
                let d = self.varint()?;
                let k = match prev {
                    None => d,
                    Some(_) if d == 0 => return Err(DumpError("bitset hors d'ordre").into()),
                    Some(p) => p.checked_add(d).ok_or(DumpError("bitset : offset invalide"))?,
                };
                if k >= crate::bitset::END || v.last().is_some_and(|&l| l as u64 >= k) {
                    return Err(DumpError("bitset : offset invalide ou hors d'ordre").into());
                }
                v.push(k as u32);
                prev = Some(k);
            }
        }
    }

    /// Entrées d'un Hash/Set : morceaux `varint k | k entrées` jusqu'à `varint 0`. `f` lit une entrée.
    fn entries(&mut self, mut f: impl FnMut(&mut Self) -> Result<(), LoadError>) -> Result<(), LoadError> {
        loop {
            let k = self.varint()?;
            if k == 0 {
                return Ok(());
            }
            for _ in 0..k {
                f(self)?;
            }
        }
    }

    /// Valeur de l'enregistrement courant, en `Value` (tests, outils).
    pub(crate) fn value(&mut self, ty: u8) -> Result<Value, LoadError> {
        Ok(match ty {
            format::T_STRING => Value::String(self.bytes()?),
            format::T_INT => Value::Int(unzigzag(self.varint()?)),
            format::T_HASH | format::T_HASH_PART => {
                let mut pairs = Vec::new();
                self.entries(|r| {
                    pairs.push((r.bytes()?, r.bytes()?));
                    Ok(())
                })?;
                Value::Hash(pairs)
            }
            format::T_SET | format::T_SET_PART => {
                let mut members = Vec::new();
                self.entries(|r| {
                    members.push(r.bytes()?);
                    Ok(())
                })?;
                Value::Set(members)
            }
            format::T_ZSET => Value::ZSet(self.zset_chunks()?),
            format::T_ZSET_PART => Value::ZSet(self.zset_chunks()?),
            format::T_BITSET_PART => Value::Bitset(self.bitset_chunks()?),
            format::T_LIST_PART => {
                self.part_block = u32::try_from(self.varint()?).map_err(|_| DumpError("morceau de List : bloc invalide"))?;
                let mut vals = VecDeque::new();
                self.entries(|r| {
                    vals.push_back(r.bytes()?);
                    Ok(())
                })?;
                Value::List(vals)
            }
            format::T_LIST => Value::List(self.list()?),
            format::T_BITSET => Value::Bitset(self.bitset_chunks()?),
            _ => return Err(DumpError("type inconnu").into()),
        })
    }

    /// Valeur de l'enregistrement courant, construite directement dans sa
    /// représentation de nœud (Hash/Set insérés dans valart sans `Vec`
    /// intermédiaire).
    fn raw_value(&mut self, ty: u8) -> Result<RawVal, LoadError> {
        Ok(match ty {
            format::T_STRING => RawVal::new(
                Tag::Bytes,
                ValUnion { bytes: ManuallyDrop::new(self.bytes()?) },
            ),
            format::T_INT => RawVal::new(Tag::Int, ValUnion { integer: unzigzag(self.varint()?) }),
            format::T_HASH => {
                // les premières entrées en tampon tant qu'elles tiennent dans un bloc
                // compact ; au-delà, l'arbre valart (sans `Vec` de tout le Hash)
                let mut pairs = Vec::new();
                let mut raw: Option<RawVal> = None;
                self.entries(|r| {
                    let (field, val) = (r.bytes()?, r.bytes()?);
                    match &mut raw {
                        Some(raw) => unsafe { raw.val.cont.card += valart().hash_set(raw.val.idx, field, val) as u32 },
                        None if pairs.len() < crate::packed::MAX_ENTRIES => pairs.push((field, val)),
                        None => {
                            let root = valart().hash_create();
                            // Possédée dès maintenant : libérée si la suite est illisible.
                            let mut t = RawVal::new(Tag::Hash, ValUnion { cont: Cont { idx: root, card: 0 } });
                            for (f, v) in pairs.drain(..).chain(core::iter::once((field, val))) {
                                unsafe { t.val.cont.card += valart().hash_set(root, f, v) as u32 };
                            }
                            raw = Some(t);
                        }
                    }
                    Ok(())
                })?;
                match raw {
                    Some(raw) => raw,
                    None => {
                        let (tag, val) = crate::value::hash_into_raw(pairs);
                        RawVal::new(tag, val)
                    }
                }
            }
            format::T_SET => {
                let mut members = Vec::new();
                let mut raw: Option<RawVal> = None;
                self.entries(|r| {
                    let member = r.bytes()?;
                    match &mut raw {
                        Some(raw) => unsafe { raw.val.cont.card += valart().set_add(raw.val.idx, member) as u32 },
                        None if members.len() < SMALL_MAX => members.push([member]),
                        None => {
                            let root = valart().set_create();
                            let mut t = RawVal::new(Tag::Set, ValUnion { cont: Cont { idx: root, card: 0 } });
                            for [m] in members.drain(..).chain(core::iter::once([member])) {
                                unsafe { t.val.cont.card += valart().set_add(root, m) as u32 };
                            }
                            raw = Some(t);
                        }
                    }
                    Ok(())
                })?;
                match raw {
                    Some(raw) => raw,
                    None => RawVal::new(Tag::SetSmall, ValUnion { ptr: small::from_entries::<1>(members.into_iter()) }),
                }
            }
            format::T_ZSET => {
                let z = self.zset_chunks()?;
                RawVal::new(Tag::ZSet, ValUnion { idx: alloc_zset(z) })
            }
            format::T_LIST => {
                let l = self.list()?;
                RawVal::new(Tag::List, ValUnion { idx: alloc_list(l) })
            }
            format::T_BITSET => {
                let v = self.bitset_chunks()?;
                RawVal::new(Tag::Bitset, ValUnion { idx: crate::bitset::alloc(crate::bitset::Bitset::from_sorted(&v)) })
            }
            _ => return Err(DumpError("type inconnu").into()),
        })
    }
}

// ─── Construction ────────────────────────────────────────────────────────────

/// Bilan d'un reload.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LoadStats {
    /// Clés chargées.
    pub keys: u64,
    /// Clés expirées entre la save et le reload, sautées.
    pub expired: u64,
    /// T0 du dump.
    pub t0: u64,
    /// Position du flux de commandes contenue (v2 ; défaut en v1).
    pub pos: JournalPos,
    /// Le condensé du pied (v2) a été vérifié sur l'arbre rechargé.
    pub digest_checked: bool,
}

/// Nœud ouvert : chemin `kept[..end]`, entrées dans `childs[childs_start..]`.
struct Open {
    end: usize,
    val: Option<(RawVal, Option<u64>)>,
    childs_start: usize,
}

/// Entrée construite, en attente de son nœud parent.
type Built = (u8, Entry);

/// Octets de budget que coûte un nœud à la vérification du condensé.
const DIGEST_NODE_COST: u64 = 256;

/// Où en est un [`Loader`].
enum Phase {
    /// Section principale : l'arbre se construit, détaché de la racine.
    Main,
    /// Correctifs (v5) : l'arbre est accroché, les clés sont insérées une par une.
    Patches,
    /// Condensé de l'arbre construit.
    Digest(Walk, Digest),
    Over,
}

/// Chargement d'un dump par tranches ([`step`](Self::step)). Entre deux tranches, rien ne
/// doit modifier, déplacer ou évincer les clés de l'arbre : les nœuds en construction ne sont
/// tenus que d'ici.
pub struct Loader<R> {
    rd: DumpReader<Body<R>>,
    phase: Phase,
    now: u64,
    stats: LoadStats,
    /// Termes des clés sautées (expirées depuis la save), pour le condensé.
    skipped: Skipped,
    /// v9 : List à trous (clé, trous) et morceaux des blocs vidés, assemblés à la fin.
    holed: Vec<(Vec<u8>, Vec<ListHole>)>,
    list_parts: BTreeMap<u32, VecDeque<SharedByte>>,
    /// Morceaux arrivés avant l'enregistrement de leur conteneur (pile des grosses valeurs).
    early: BTreeMap<Vec<u8>, Vec<(u8, Value)>>,
    kept: Vec<u8>,
    stack: Vec<Open>,
    childs: Vec<Built>,
    /// lcp avec la dernière clé gardée = min des lcp lus depuis.
    lcp: usize,
}

impl<R: Source> Loader<R> {
    /// Fichier de dump (flux + pied), brut ou compressé (une frame zstd, reconnue à son
    /// magic). Sans la feature `zstd`, un fichier compressé est refusé (dump invalide).
    /// `art` doit être vide ; les clés expirées à `art.now` seront sautées.
    pub fn open(art: &mut OxidArt, mut src: R) -> Result<Self, LoadError> {
        art.check_empty()?;
        let mut head = [0u8; 4];
        let mut got = 0;
        while got < head.len() {
            match src.read_some(&mut head[got..])? {
                0 => break,
                k => got += k,
            }
        }
        let src = Prefixed { head, pos: 0, len: got, src };
        if got == head.len() && head == ZSTD_MAGIC {
            #[cfg(feature = "zstd")]
            return Self::new(art, Body::Zstd(crate::compress::ZstdReader::new(src)), Footer::Crc);
            #[cfg(not(feature = "zstd"))]
            return Err(DumpError("dump compressé (zstd), oxidart construit sans la feature zstd").into());
        }
        Self::new(art, Body::Raw(src), Footer::Crc)
    }

    fn new(art: &mut OxidArt, src: Body<R>, footer: Footer) -> Result<Self, LoadError> {
        let rd = DumpReader::new(src, footer)?;
        art.loading = true;
        Ok(Self {
            rd,
            phase: Phase::Main,
            now: art.now,
            stats: LoadStats::default(),
            skipped: Skipped::default(),
            holed: Vec::new(),
            list_parts: BTreeMap::new(),
            early: BTreeMap::new(),
            kept: Vec::new(),
            stack: vec![Open { end: 0, val: None, childs_start: 0 }],
            childs: Vec::new(),
            lcp: usize::MAX,
        })
    }

    /// Une tranche d'environ `budget` octets du flux brut (un enregistrement n'est pas
    /// coupé ; à appeler jusqu'au bilan ou à l'erreur) ; le bilan une fois tout chargé et vérifié. En cas d'erreur, le contenu de
    /// l'arbre est indéterminé, mais entier : le vider rend tout.
    pub fn step(&mut self, art: &mut OxidArt, budget: u64) -> Result<Option<LoadStats>, LoadError> {
        let res = self.advance(art, budget);
        if res.is_err() && matches!(self.phase, Phase::Main) {
            self.attach_root(art);
            self.phase = Phase::Over;
        }
        if !matches!(res, Ok(None)) {
            art.loading = false;
        }
        res
    }

    fn advance(&mut self, art: &mut OxidArt, budget: u64) -> Result<Option<LoadStats>, LoadError> {
        let stop = self.rd.consumed().saturating_add(budget);
        match &mut self.phase {
            Phase::Main => {
                while self.rd.consumed() < stop {
                    let Some(head) = self.rd.next_head()? else {
                        self.attach_root(art);
                        self.phase = Phase::Patches;
                        break;
                    };
                    self.main_record(art, head)?;
                }
                Ok(None)
            }
            Phase::Patches => {
                while self.rd.consumed() < stop {
                    let Some(head) = self.rd.next_head()? else {
                        self.fill_lists(art)?;
                        self.stats.t0 = self.rd.t0;
                        self.stats.pos = self.rd.jpos;
                        // Condensé (DURABILITY_DESIGN.md §6.4) : parcours de l'arbre construit,
                        // un autre code que le DFS de la save qui l'a calculé.
                        self.phase = Phase::Digest(Walk::new(crate::KEYS, 0), Digest::default());
                        break;
                    };
                    self.patch_record(art, head)?;
                }
                Ok(None)
            }
            Phase::Digest(walk, got) => {
                if let Some(want) = self.rd.footer_digest {
                    let nodes = (budget / DIGEST_NODE_COST).max(1);
                    if art.digest_step(walk, &mut self.kept, got, 0, nodes) {
                        return Ok(None);
                    }
                    let mut got = core::mem::take(got);
                    got.merge(core::mem::take(&mut self.skipped).finish());
                    if got.value() != want {
                        return Err(DumpError("condensé du contenu invalide : l'arbre rechargé diffère de l'arbre sauvé").into());
                    }
                    self.stats.digest_checked = true;
                }
                self.phase = Phase::Over;
                Ok(Some(self.stats))
            }
            Phase::Over => unreachable!("chargement déjà fini"),
        }
    }

    /// Échéance d'un enregistrement ; `Err(exp)` : expirée, la clé est à sauter.
    fn deadline(&self, head: &Head) -> Result<Option<u64>, u64> {
        match head.ttl.map(|ttl| self.rd.t0.saturating_add(ttl)) {
            Some(exp) if exp < self.now => Err(exp),
            exp => Ok(exp),
        }
    }

    fn main_record(&mut self, art: &mut OxidArt, head: Head) -> Result<(), LoadError> {
        self.lcp = self.lcp.min(head.lcp);
        let exp = match self.deadline(&head) {
            Ok(exp) => exp,
            Err(exp) => {
                let v = self.rd.value(head.ty)?;
                self.skipped.record(self.rd.key(), exp, &v, &self.rd.holes);
                self.rd.holes.clear(); // pas à la clé gardée suivante
                self.stats.expired += 1;
                return Ok(());
            }
        };
        let val = self.rd.raw_value(head.ty)?;
        if !self.rd.holes.is_empty() {
            self.holed.push((self.rd.key().to_vec(), core::mem::take(&mut self.rd.holes)));
        }
        let l = self.lcp.min(self.kept.len());
        self.lcp = usize::MAX;

        art.load_close(&mut self.stack, &mut self.childs, &self.kept, l);
        self.kept.truncate(l);
        self.kept.extend_from_slice(&self.rd.key()[l..]);

        let top = self.stack.last_mut().expect("racine toujours ouverte");
        if top.end == self.kept.len() {
            // Racine (clé vide) ou nœud de branchement : impossible pour
            // un autre nœud en ordre DFS (un préfixe précède ses suites).
            if top.val.is_some() {
                return Err(DumpError("clé en double").into());
            }
            top.val = Some((val, exp));
        } else {
            self.stack.push(Open { end: self.kept.len(), val: Some((val, exp)), childs_start: self.childs.len() });
        }
        self.stats.keys += 1;
        Ok(())
    }

    /// Fin de la section principale : la racine existe déjà, on y pose sa valeur et ses
    /// entrées.
    fn attach_root(&mut self, art: &mut OxidArt) {
        art.load_close(&mut self.stack, &mut self.childs, &self.kept, 0);
        let root = self.stack.pop().expect("racine");
        debug_assert!(self.stack.is_empty() && root.childs_start == 0);
        let root_idx = crate::KEYS;
        if let Some((val, exp)) = root.val {
            let (tag, val) = val.into_parts();
            let node = art.node_mut(root_idx);
            node.tag = tag;
            node.val = val;
            if let Some(exp) = exp {
                node.exp_and_radix.set_exp(exp);
            }
        }
        let kids: Vec<(u8, u32)> = self
            .childs
            .iter()
            .filter_map(|(r, e)| match e {
                Entry::Child(c) => Some((*r, *c)),
                Entry::Leaf(_) => None,
            })
            .collect();
        let node = art.node_mut(root_idx);
        for (radix, entry) in self.childs.drain(..) {
            node.insert(radix, entry);
        }
        for (radix, child) in kids {
            art.set_parent(child, root_idx, radix);
        }
        if art.node(root_idx).has_any_ttl() {
            art.map.tag(root_idx);
        }
        art.hint_containers(root_idx);
        art.key_count += self.stats.keys as usize;
        (self.stack, self.childs, self.kept) = Default::default();
    }

    /// v5 : correctif (clé réglée pendant la save), inséré seul ; aucun n'existe déjà
    /// (sections disjointes).
    fn patch_record(&mut self, art: &mut OxidArt, head: Head) -> Result<(), LoadError> {
        let exp = match self.deadline(&head) {
            Ok(exp) => exp,
            Err(exp) => {
                let v = self.rd.value(head.ty)?;
                if is_part(head.ty) {
                    self.skipped.part(self.rd.key(), exp, &v);
                } else {
                    self.skipped.record(self.rd.key(), exp, &v, &self.rd.holes);
                    self.rd.holes.clear(); // pas à la clé gardée suivante
                    self.stats.expired += 1;
                }
                return Ok(());
            }
        };
        if head.ty == format::T_LIST_PART {
            // v9 : valeurs d'un bloc de List vidé, pour son trou
            let Value::List(vals) = self.rd.value(head.ty)? else { unreachable!("morceau de List") };
            if self.list_parts.insert(self.rd.part_block, vals).is_some() {
                return Err(DumpError("morceau de List en double").into());
            }
            return Ok(());
        }
        if is_part(head.ty) {
            // v6 : entrées T0 d'un conteneur. Sa clé est d'habitude déjà chargée ; un
            // conteneur écrit par la pile des grosses valeurs peut venir après ses
            // morceaux : gardés jusqu'à son enregistrement.
            let v = self.rd.value(head.ty)?;
            if art.part_ready(self.rd.key(), head.ty) {
                art.apply_part(self.rd.key(), v)?;
            } else {
                self.early.entry(self.rd.key().to_vec()).or_default().push((head.ty, v));
            }
            return Ok(());
        }
        let val = self.rd.raw_value(head.ty)?;
        if !self.rd.holes.is_empty() {
            self.holed.push((self.rd.key().to_vec(), core::mem::take(&mut self.rd.holes)));
        }
        if !art.set_raw(self.rd.key(), val, exp, Some(false)) {
            return Err(DumpError("clé en double").into());
        }
        self.stats.keys += 1;
        if !self.early.is_empty()
            && let Some(parts) = self.early.remove(self.rd.key())
        {
            let key = self.rd.key().to_vec();
            for (ty, v) in parts {
                if !art.part_ready(&key, ty) {
                    return Err(DumpError("morceau d'un autre type").into());
                }
                art.apply_part(&key, v)?;
            }
        }
        Ok(())
    }

    /// v9 : trous remplis dans l'ordre T0 (les morceaux restants sont ceux de List
    /// expirées, à T0 ou depuis).
    fn fill_lists(&mut self, art: &mut OxidArt) -> Result<(), LoadError> {
        if !self.early.is_empty() {
            return Err(DumpError("morceau de conteneur sans sa clé").into());
        }
        for (key, holes) in core::mem::take(&mut self.holed) {
            let idx = art.get_ref(&key).and_then(|v| v.list_idx().ok()).expect("List à trous chargée");
            let l = crate::value::list_mut(idx);
            let mut vals = VecDeque::with_capacity(l.len() as usize);
            while let Some(v) = l.pop_front() {
                vals.push_back(v);
            }
            for v in fill_holes(vals, &holes, &mut self.list_parts)? {
                l.push_back(v);
            }
        }
        self.list_parts = BTreeMap::new();
        Ok(())
    }

    fn run(mut self, art: &mut OxidArt) -> Result<LoadStats, LoadError> {
        loop {
            if let Some(stats) = self.step(art, u64::MAX)? {
                return Ok(stats);
            }
        }
    }
}

impl OxidArt {
    /// Charge un fichier de dump (flux + pied) depuis n'importe quelle
    /// [`Source`], par fragments : seule une fenêtre de lecture est en
    /// mémoire, et le crc du pied est vérifié à la fin ([`Loader::open`]). Voir
    /// [`load_dump`](Self::load_dump) pour le reste.
    pub fn load_file<R: Source>(&mut self, src: R) -> Result<LoadStats, LoadError> {
        Loader::open(self, src)?.run(self)
    }

    /// Charge un dump (flux brut, sans pied) dans un arbre vide, en un seul
    /// passage (voir le module). Les clés dont l'expiration (`t0 + ttl`) est
    /// passée à `self.now` sont sautées : appeler `tick()` / `set_now()` avant.
    ///
    /// En cas d'erreur, le contenu de l'arbre est indéterminé : le jeter.
    pub fn load_dump(&mut self, buf: &[u8]) -> Result<LoadStats, LoadError> {
        self.check_empty()?;
        let src = Body::Raw(Prefixed { head: [0; 4], pos: 0, len: 0, src: buf });
        Loader::new(self, src, Footer::None)?.run(self)
    }

    fn check_empty(&self) -> Result<(), DumpError> {
        assert!(!self.is_saving(), "reload pendant une save");
        let root = self.node(crate::KEYS);
        if root.has_val() || root.len() > 0 {
            return Err(DumpError("arbre non vide"));
        }
        Ok(())
    }

    /// Morceau d'un Hash/Set (correctifs v6) : ses entrées vont dans le conteneur de la
    /// clé, chargé avant (enregistrement de tête dans la section principale ou plus haut
    /// dans les correctifs).
    /// La clé du morceau de type `ty` est chargée, avec un conteneur de ce type.
    fn part_ready(&mut self, key: &[u8], ty: u8) -> bool {
        let want = match ty {
            format::T_HASH_PART => [Tag::Hash, Tag::HashSmall],
            format::T_SET_PART => [Tag::Set, Tag::SetSmall],
            format::T_BITSET_PART => [Tag::Bitset, Tag::Bitset],
            _ => [Tag::ZSet, Tag::ZSet],
        };
        self.get_ref(key).is_some_and(|v| want.contains(&v.tag))
    }

    /// Entrées d'un morceau (`part_ready`) ajoutées au conteneur de `key`.
    fn apply_part(&mut self, key: &[u8], v: Value) -> Result<(), LoadError> {
        let key = key.to_vec();
        match v {
            Value::Hash(pairs) => {
                if !pairs.is_empty() {
                    self.cmd_hset(&key, &pairs, None).map_err(|_| DumpError("morceau de Hash : type"))?;
                }
            }
            Value::Set(members) => {
                if !members.is_empty() {
                    self.cmd_sadd(&key, &members, None).map_err(|_| DumpError("morceau de Set : type"))?;
                }
            }
            Value::ZSet(z) => {
                let items: Vec<(f64, &[u8])> = z.iter().map(|(s, m)| (crate::zset::decode_score(s), m)).collect();
                if !items.is_empty() {
                    let zset = self.zset_for_write(&key).ok_or(DumpError("morceau de ZSet : type"))?;
                    for (s, m) in items {
                        // une entrée T0 n'est écrite qu'une fois : jamais déjà présente
                        match zset.add(crate::zset::encode_score(s), m) {
                            Some(crate::zset::Added::New) => {}
                            Some(_) => return Err(DumpError("morceau de ZSet : membre en double").into()),
                            None => return Err(DumpError("table des poignées pleine").into()),
                        }
                    }
                }
            }
            Value::Bitset(offs) => {
                let idx = self.get_ref(&key).and_then(|v| v.bitset_idx().ok()).ok_or(DumpError("morceau de bitset : type"))?;
                for o in offs {
                    // un offset T0 n'est écrit qu'une fois : jamais déjà à 1
                    if crate::bitset::get_mut(idx, o).set(o, true) {
                        return Err(DumpError("morceau de bitset : offset en double").into());
                    }
                }
                crate::bitset::note_migration(idx);
            }
            _ => unreachable!("morceau de conteneur"),
        }
        Ok(())
    }

    /// Ferme les nœuds ouverts au-delà de la profondeur `l` (voir le module).
    fn load_close(&mut self, stack: &mut Vec<Open>, childs: &mut Vec<Built>, kept: &[u8], l: usize) {
        while stack.last().expect("racine").end > l {
            let p = stack.pop().expect("au-dessus de la racine");
            let below = stack.last().expect("racine").end;
            let start = below.max(l);
            let entry = if childs.len() == p.childs_start {
                // aucune clé ne prolonge p : feuille inline de son parent
                let (val, exp) = p.val.expect("nœud ouvert sans valeur ni enfant");
                let (tag, val) = val.into_parts();
                let sfx = &kept[start + 1..p.end];
                Entry::Leaf(Leaf {
                    tag,
                    val,
                    ttl: exp,
                    sfx: (!sfx.is_empty()).then(|| CompactPath::from_slice(sfx)),
                })
            } else {
                Entry::Child(self.load_node(p, start, kept, childs))
            };
            if below < l {
                // `l` coupe p : nœud de branchement, parent de p.
                stack.push(Open { end: l, val: None, childs_start: childs.len() });
            }
            childs.push((kept[start], entry));
        }
    }

    /// Alloue le nœud fermé `p`, qui commence à `start` (son radix est
    /// `kept[start]`), avec ses entrées.
    fn load_node(&mut self, p: Open, start: usize, kept: &[u8], childs: &mut Vec<Built>) -> u32 {
        let radix = kept[start];
        let mut node = Node::new(CompactPath::from_slice(&kept[start + 1..p.end]), u32::MAX, radix);
        if let Some((val, exp)) = p.val {
            let (tag, val) = val.into_parts();
            node.tag = tag;
            node.val = val;
            if let Some(exp) = exp {
                node.exp_and_radix.set_exp(exp);
            }
        }
        debug_assert!(
            node.has_val() || childs.len() - p.childs_start >= 2,
            "nœud sans valeur à une seule entrée"
        );
        let mut kids: radixox_lib::small_vec::SmallVec<16, (u8, u32)> = radixox_lib::small_vec::SmallVec::new();
        for (r, entry) in childs.drain(p.childs_start..) {
            if let Entry::Child(c) = entry {
                kids.push((r, c));
            }
            node.insert(r, entry);
        }
        let idx = if node.has_any_ttl() { self.map.insert_tagged(node) } else { self.map.insert(node) };
        for (r, c) in kids {
            self.set_parent(c, idx, r);
        }
        self.hint_containers(idx);
        idx
    }
}

/// Morceau de conteneur (correctifs, v6+) : ajouté au conteneur de sa clé.
fn is_part(ty: u8) -> bool {
    matches!(ty, format::T_HASH_PART | format::T_SET_PART | format::T_ZSET_PART | format::T_BITSET_PART)
}

/// Clés sautées au reload (expirées depuis la save), pour le condensé.
#[derive(Default)]
struct Skipped {
    terms: Digest,
    /// Hash et Set sautés : type, échéance, entrées lues. Leur terme de tête est leur
    /// cardinal T0, réparti entre leur enregistrement et leurs morceaux (nœuds vidés
    /// pendant la save) : connu à la fin seulement.
    cards: HashMap<Vec<u8>, (u8, u64, u64)>,
}

impl Skipped {
    /// Enregistrement d'une clé ; une List v9 compte ses trous par leurs sommes.
    fn record(&mut self, key: &[u8], exp: u64, v: &Value, holes: &[ListHole]) {
        match v {
            Value::List(vals) => {
                crate::digest::list_terms(&mut self.terms, key, Some(exp), vals.iter().map(|b| b.as_slice()), holes)
            }
            Value::Hash(_) | Value::Set(_) => self.part(key, exp, v),
            _ => value_terms(&mut self.terms, key, Some(exp), v),
        }
    }

    /// Entrées d'un morceau, sans la tête (comptée avec l'enregistrement de la clé, ou à
    /// la fin pour un Hash ou un Set).
    fn part(&mut self, key: &[u8], exp: u64, v: &Value) {
        crate::digest::entry_terms(&mut self.terms, key, Some(exp), v);
        let (ty, n) = match v {
            Value::Hash(f) => (format::T_HASH, f.len()),
            Value::Set(m) => (format::T_SET, m.len()),
            _ => return,
        };
        self.cards.entry_ref(key).or_insert((ty, exp, 0)).2 += n as u64;
    }

    /// Somme de tous les termes.
    fn finish(mut self) -> Digest {
        for (key, (ty, exp, n)) in &self.cards {
            self.terms.add(crate::digest::head_term(key, *ty, Some(*exp), *n));
        }
        self.terms
    }
}

/// Trou d'une List (v9) : bloc vidé pendant la save, à remplir par son `T_LIST_PART`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ListHole {
    /// Position dans les valeurs lues (avant la valeur de cet indice).
    pub(crate) pos: usize,
    pub(crate) b: u32,
    pub(crate) count: u32,
    /// Sommes du condensé du bloc (`list::save`).
    pub(crate) a: u64,
    pub(crate) s: u64,
}

/// Valeurs d'une List avec ses trous remplis par les morceaux `parts` (bloc → valeurs).
pub(crate) fn fill_holes(
    vals: impl IntoIterator<Item = SharedByte>,
    holes: &[ListHole],
    parts: &mut BTreeMap<u32, VecDeque<SharedByte>>,
) -> Result<VecDeque<SharedByte>, DumpError> {
    let mut out = VecDeque::new();
    let mut vals = vals.into_iter();
    let mut at = 0;
    for h in holes {
        while at < h.pos {
            out.push_back(vals.next().ok_or(DumpError("List : trou hors des valeurs"))?);
            at += 1;
        }
        let part = parts.remove(&h.b).ok_or(DumpError("List : morceau d'un bloc vidé manquant"))?;
        if part.len() != h.count as usize {
            return Err(DumpError("List : morceau de taille inattendue"));
        }
        out.extend(part);
    }
    out.extend(vals);
    Ok(out)
}
