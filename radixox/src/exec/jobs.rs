//! Commandes longues, découpées en tranches (RUNTIME_ARCH.md §8) : KEYS,
//! UNLINK `prefix*`, libération de FLUSHDB.
//!
//! Un job est un curseur synchrone : [`Job::step`] avance d'une tranche et dit
//! s'il reste du travail. N'importe quelle boucle peut le piloter (la boucle
//! io_uring, les tests). Entre deux tranches, il ne
//! garde rien de daté : une **clé** de reprise (KEYS) ou des sous-arbres
//! détachés qui n'appartiennent qu'à lui (UNLINK, FLUSHDB).
//!
//! La réponse est encodée en octets au fil du parcours, pas reconstruite à la
//! fin depuis des `SharedByte` : la copie de chaque clé se superpose aux accès
//! mémoire du parcours.

#[allow(unused_imports)]
use crate::prelude::*;

use oxidart::regex::{GlobKind, glob_kind, glob_literal_prefix, glob_match};
use oxidart::{Detached, OxidArt};
use radixox_lib::big_buf::BigBuf;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::encode_array_len;

/// Clés examinées par tranche de KEYS (~quelques dizaines de µs).
pub const KEYS_BUDGET: usize = 256;
/// Nœuds libérés par tranche d'UNLINK / FLUSHDB.
pub const FREE_BUDGET: usize = 256;

/// Place réservée en tête de réponse pour l'en-tête `*N\r\n` (N ≤ 20 chiffres).
const HEADER_ROOM: usize = 1 + 20 + 2;

/// Où en est un job après une tranche.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    More,
    Done,
}

impl Step {
    fn from_done(done: bool) -> Self {
        if done { Step::Done } else { Step::More }
    }
}

/// Sortie d'une lecture en flux.
pub trait StreamOut {
    /// Tampon où les octets sont recopiés.
    fn buf(&mut self) -> &mut Vec<u8>;
    /// Valeur de la base, en bulk string : recopiée si elle est petite, tenue par clone
    /// sinon (déjà au registre, rien de plus à payer).
    fn value(&mut self, v: &SharedByte);
    /// Octets pas encore partis.
    fn pending(&self) -> usize;
}

/// Page en octets d'une lecture de clés sous `maxmemory` : une tranche ne recopie guère plus.
const KEYS_PAGE_BYTES: usize = 64 << 10;

/// KEYS pattern : parcours par pages du sous-arbre du préfixe littéral du
/// motif, reprise sur la dernière clé examinée (une clé reste une question
/// valide même si l'arbre a changé entre deux tranches, comme SCAN).
/// Résultat « au mieux », comme le KEYS de Redis découpé.
/// Taille au-delà de laquelle une réponse de KEYS est abandonnée (MEMORY_ARCH.md §10.5) :
/// la limite de sortie d'un client, fixée par le cœur. En RESP2, `*N` part avant la première
/// clé : la réponse est tenue en entier jusqu'au bout, rien n'est encore parti.
static KEYS_LIMIT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(usize::MAX);

pub fn set_keys_limit(bytes: usize) {
    KEYS_LIMIT.store(bytes, core::sync::atomic::Ordering::Relaxed);
}

/// Réponse d'un KEYS trop gros.
const KEYS_TOO_BIG: &[u8] = b"-ERR reply exceeds output limit, use SCAN\r\n";

pub struct KeysJob {
    pattern: SharedByte,
    /// Réponse abandonnée (au-delà de [`KEYS_LIMIT`]) : l'erreur à la place.
    too_big: bool,
    /// Reprendre strictement après cette clé ; `None` au départ.
    from: Option<Vec<u8>>,
    /// Réponse : `HEADER_ROOM` octets réservés, puis les clés en bulk strings ;
    /// mapping à lui, grandi sans copie (MEMORY_ARCH.md §18.11).
    out: BigBuf,
    count: usize,
    done: bool,
    /// En flux (sous `maxmemory`, MEMORY_ARCH.md §10.6) : une passe compte, la suivante
    /// émet `*N` puis les clés tranche par tranche ; ce qui a disparu entre-temps est
    /// complété par des nil, ce qui est apparu n'est pas émis.
    stream: Option<KeysStream>,
}

struct KeysStream {
    total: usize,
    counting: bool,
    started: bool,
}

impl KeysJob {
    pub fn new(pattern: SharedByte) -> Self {
        let mut out = BigBuf::new();
        out.extend_from_slice(&[0; HEADER_ROOM]);
        Self { pattern, too_big: false, from: None, out, count: 0, done: false, stream: None }
    }

    /// Repart de zéro en flux (la première tranche, faite d'un bloc, n'a pas suffi).
    pub fn into_stream(mut self) -> Self {
        self.out = BigBuf::new();
        self.from = None;
        self.count = 0;
        self.done = false;
        self.stream = Some(KeysStream { total: 0, counting: true, started: false });
        self
    }

    pub fn is_stream(&self) -> bool {
        self.stream.is_some()
    }

    pub fn started(&self) -> bool {
        self.stream.as_ref().is_some_and(|s| s.started)
    }

    /// Une tranche en flux : une page comptée, ou des clés écrites dans `out` jusqu'à
    /// `max` octets.
    pub fn step_stream(&mut self, art: &mut OxidArt, out: &mut impl StreamOut, max: usize, budget: usize) -> Step {
        use radixox_lib::shared_frame::encode_bulk;
        let st = self.stream.as_mut().expect("flux");
        let pat = self.pattern.as_slice();
        let (prefix, exact) = match glob_kind(pat) {
            // jamais en flux (répond à la première tranche)
            GlobKind::Exact(_) => unreachable!(),
            GlobKind::Prefix(p) => (p, true),
            GlobKind::Pattern => (glob_literal_prefix(pat), false),
        };
        let budget = budget.max(KEYS_BUDGET);
        if st.counting {
            let from = self.from.as_deref();
            let page = art.scan_keys(prefix, from, budget, budget, KEYS_PAGE_BYTES, |key, _| exact || glob_match(pat, key));
            st.total += page.len();
            self.from = page.next;
            if self.from.is_none() {
                st.counting = false;
            }
            return Step::More;
        }
        if !st.started {
            st.started = true;
            encode_array_len(out.buf(), st.total);
        }
        // pages examinées par tranche : un motif creux ne retient pas la boucle
        let mut pages = 0;
        while !self.done && out.pending() < max && self.count < st.total && pages < 8 {
            let from = self.from.as_deref();
            let n = STREAM_STEP.min(st.total - self.count);
            let page = art.scan_keys(prefix, from, n, budget, max - out.pending(), |key, _| exact || glob_match(pat, key));
            for key in page.iter() {
                encode_bulk(out.buf(), key);
                self.count += 1;
            }
            self.from = page.next;
            self.done = self.from.is_none();
            pages += 1;
        }
        if self.done {
            while self.count < st.total && out.pending() < max {
                out.buf().extend_from_slice(b"$-1\r\n");
                self.count += 1;
            }
        }
        Step::from_done(self.count >= st.total)
    }

    pub fn step(&mut self, art: &mut OxidArt, budget: usize) -> Step {
        if self.done {
            return Step::Done;
        }
        let pat = self.pattern.as_slice();
        let (prefix, exact) = match glob_kind(pat) {
            // `KEYS user:1` : la clé exacte seulement (pas user:10, user:100…).
            GlobKind::Exact(key) => {
                let mut expired = Vec::new();
                if art.exists_count(&[key], &mut expired) == 1 {
                    self.out.push_bulk(key);
                    self.count += 1;
                }
                if !expired.is_empty() {
                    art.purge_expired(&[key], &expired);
                }
                self.done = true;
                return Step::Done;
            }
            GlobKind::Prefix(p) => (p, true),
            GlobKind::Pattern => (glob_literal_prefix(pat), false),
        };
        let from = self.from.as_deref();
        // page coupée : la suite se fera en flux
        let bytes = if super::strict() { KEYS_PAGE_BYTES } else { usize::MAX };
        let page = art.scan_keys(prefix, from, budget, budget, bytes, |key, _| exact || glob_match(pat, key));
        for key in page.iter() {
            self.out.push_bulk(key);
        }
        self.count += page.len();
        self.from = page.next;
        self.done = self.from.is_none();
        if self.out.len() > KEYS_LIMIT.load(core::sync::atomic::Ordering::Relaxed) {
            // rendu tout de suite : la mémoire ne reste pas tenue jusqu'à l'envoi
            self.out = BigBuf::new();
            self.too_big = true;
            self.done = true;
        }
        Step::from_done(self.done)
    }

    /// Réponse complète (tableau RESP), à appeler une fois le job terminé.
    pub fn response(&mut self) -> &[u8] {
        if self.too_big {
            return KEYS_TOO_BIG;
        }
        let start = write_header(self.out.as_mut_slice(), self.count);
        &self.out.as_slice()[start..]
    }

    /// Réponse complète, sans copie : le tampon et le début de la réponse dedans
    /// (après la place non utilisée de l'en-tête).
    pub fn into_response(mut self) -> (BigBuf, usize) {
        if self.too_big {
            let mut b = BigBuf::new();
            b.extend_from_slice(KEYS_TOO_BIG);
            return (b, 0);
        }
        let start = write_header(self.out.as_mut_slice(), self.count);
        (self.out, start)
    }
}

/// Au-delà, LRANGE / ZRANGE (et variantes) répondent par tranches (job).
pub const RANGE_JOB_MIN: usize = 8192;
/// Seuil des plages par tranches : [`STREAM_MIN`] sous `maxmemory` (en flux), sinon
/// [`RANGE_JOB_MIN`].
pub fn range_job_min() -> usize {
    if super::strict() { STREAM_MIN } else { RANGE_JOB_MIN }
}

/// Éléments écrits par tranche d'une lecture de plage.
pub const RANGE_BUDGET: usize = 2048;

/// Lecture de plage géante (LRANGE, ZRANGE et variantes) par tranches, **non atomique**
/// (choix utilisateur, 2026-10-27) : reprise par rang ; une écriture entre deux tranches
/// peut se voir. La clé disparue, changée de type ou trop rétrécie termine la réponse plus
/// tôt (le nombre d'éléments de l'en-tête est celui écrit). Réponse encodée au fil du
/// parcours, comme KEYS.
pub struct RangeJob {
    key: SharedByte,
    kind: Kind,
    zset: bool,
    rev: bool,
    with_scores: bool,
    /// Rang de la prochaine entrée (vers le bas avec `rev`).
    next: usize,
    /// Entrées restant à écrire.
    left: usize,
    out: BigBuf,
    count: usize,
    /// En flux (sous `maxmemory`, MEMORY_ARCH.md §10.6) : `*total` part d'abord, les
    /// éléments suivent tranche par tranche dans la sortie de la connexion, bornée par sa
    /// réserve ; ce qui a disparu entre deux tranches est complété par des nil.
    stream: Option<Stream>,
}

/// Collection lue par un [`RangeJob`].
#[derive(Clone, Copy)]
enum Kind {
    Range,
    Hash { keys: bool, vals: bool },
    Set,
}

struct Stream {
    /// Éléments annoncés par l'en-tête.
    total: usize,
    started: bool,
    /// Hash et Set : reprise strictement après (clé d'ordre, membre) ; `None` au départ.
    from: Option<(u64, Vec<u8>)>,
}

/// Éléments lus par pas d'une tranche en flux : le pas déborde la sortie d'au plus 16
/// éléments.
const STREAM_STEP: usize = 16;
/// Sous `maxmemory`, au-delà de ce nombre d'éléments une lecture de collection part en flux.
pub const STREAM_MIN: usize = 256;

/// Éléments d'un flux, au plus le nombre annoncé.
struct Emit<'a, S> {
    out: &'a mut S,
    count: &'a mut usize,
    total: usize,
    max: usize,
}

impl<S: StreamOut> Emit<'_, S> {
    /// `false` : la sortie est pleine.
    fn value(&mut self, v: &SharedByte) -> bool {
        if *self.count < self.total {
            self.out.value(v);
            *self.count += 1;
        }
        self.out.pending() < self.max
    }
}

impl<S: StreamOut> oxidart::zset::ZEmit for &mut Emit<'_, S> {
    fn member(&mut self, m: &[u8]) {
        if *self.count < self.total {
            radixox_lib::shared_frame::encode_bulk(self.out.buf(), m);
            *self.count += 1;
        }
    }
    fn more(&self) -> bool {
        self.out.pending() < self.max
    }
}

impl RangeJob {
    /// HGETALL / HKEYS / HVALS en flux de `total` éléments.
    pub fn hash_stream(key: &[u8], keys: bool, vals: bool, total: usize) -> Self {
        let mut j = Self::new(key, false, false, false, 0, 0);
        j.kind = Kind::Hash { keys, vals };
        j.stream = Some(Stream { total, started: false, from: None });
        j
    }

    /// SMEMBERS en flux de `total` membres.
    pub fn set_stream(key: &[u8], total: usize) -> Self {
        let mut j = Self::new(key, false, false, false, 0, 0);
        j.kind = Kind::Set;
        j.stream = Some(Stream { total, started: false, from: None });
        j
    }

    /// Plage (LRANGE, ZRANGE) passée en flux.
    pub fn into_stream(mut self) -> Self {
        let per = if self.zset && self.with_scores { 2 } else { 1 };
        self.stream = Some(Stream { total: self.left * per, started: false, from: None });
        self.out = BigBuf::new();
        self
    }

    pub fn started(&self) -> bool {
        self.stream.as_ref().is_some_and(|s| s.started)
    }

    pub fn is_stream(&self) -> bool {
        self.stream.is_some()
    }

    /// Une tranche en flux, écrite dans `out` jusqu'à `max` octets en attente ; `Done` : la
    /// réponse est complète (en-tête, éléments, nil de complément).
    pub fn step_stream(&mut self, art: &mut OxidArt, out: &mut impl StreamOut, max: usize) -> Step {
        let st = self.stream.as_mut().expect("flux");
        if !st.started {
            st.started = true;
            encode_array_len(out.buf(), st.total);
        }
        let mut done = false;
        while !done && out.pending() < max && self.count < st.total {
            let room = st.total - self.count;
            let bytes = max - out.pending();
            let mut emit = Emit { out: &mut *out, count: &mut self.count, total: st.total, max };
            match self.kind {
                Kind::Range => {
                    let n = self.left.min(STREAM_STEP);
                    let (got, more) = if self.zset {
                        let got = art.zrange_part(&self.key, self.next, n, self.rev, self.with_scores, &mut emit);
                        (got, got == n || got > 0 && out.pending() >= max)
                    } else {
                        let (got, more) = art.lrange_part(&self.key, self.next as u32, n as u32, |v| emit.value(v));
                        (got as usize, more)
                    };
                    self.left -= got;
                    self.next = if self.rev { self.next.wrapping_sub(got) } else { self.next + got };
                    done = !more || self.left == 0;
                }
                Kind::Hash { keys, vals } => {
                    let from = st.from.as_ref().map(|(k, m)| (*k, m.as_slice()));
                    let n = STREAM_STEP.min(room);
                    match art.hscan_page(&self.key, from, n, n, bytes, |_| true) {
                        Ok((page, last)) => {
                            for (f, v) in &page {
                                if keys {
                                    emit.value(f);
                                }
                                if vals {
                                    emit.value(v);
                                }
                            }
                            done = last.is_none();
                            st.from = last;
                        }
                        Err(_) => done = true,
                    }
                }
                Kind::Set => {
                    let from = st.from.as_ref().map(|(k, m)| (*k, m.as_slice()));
                    let n = STREAM_STEP.min(room);
                    match art.sscan_page(&self.key, from, n, n, bytes, |_| true) {
                        Ok((page, last)) => {
                            for m in &page {
                                emit.value(m);
                            }
                            done = last.is_none();
                            st.from = last;
                        }
                        Err(_) => done = true,
                    }
                }
            }
        }
        if done || self.count >= st.total {
            // la collection a rétréci : nil à la place de ce qui a disparu
            while self.count < st.total && out.pending() < max {
                out.buf().extend_from_slice(b"$-1\r\n");
                self.count += 1;
            }
            if self.count >= st.total {
                return Step::Done;
            }
            // reste des nil seulement : rien de plus à lire
            self.kind = Kind::Range;
            self.left = 0;
        }
        Step::More
    }

    /// LRANGE des rangs `[a, b]`.
    pub fn list(key: &[u8], a: u32, b: u32) -> Self {
        Self::new(key, false, false, false, a as usize, (b - a + 1) as usize)
    }

    /// ZRANGE et variantes : rangs croissants `[lo, hi)`, parcourus à l'envers avec `rev`.
    pub fn zset(key: &[u8], lo: usize, hi: usize, rev: bool, with_scores: bool) -> Self {
        Self::new(key, true, rev, with_scores, if rev { hi - 1 } else { lo }, hi - lo)
    }

    fn new(key: &[u8], zset: bool, rev: bool, with_scores: bool, next: usize, left: usize) -> Self {
        let mut out = BigBuf::new();
        out.extend_from_slice(&[0; HEADER_ROOM]);
        // externe : vit hors de l'arbre le temps du job (MEMORY_ARCH.md §16.9)
        Self {
            key: SharedByte::from_slice_external(key),
            kind: Kind::Range,
            zset,
            rev,
            with_scores,
            next,
            left,
            out,
            count: 0,
            stream: None,
        }
    }

    pub fn step(&mut self, art: &mut OxidArt, budget: usize) -> Step {
        let n = self.left.min(budget.max(1));
        let (out, count) = (&mut self.out, &mut self.count);
        let mut emit = |b: &[u8]| {
            out.push_bulk(b);
            *count += 1;
        };
        let got = if self.zset {
            art.zrange_part(&self.key, self.next, n, self.rev, self.with_scores, &mut emit)
        } else {
            art.lrange_part(&self.key, self.next as u32, n as u32, |v| {
                emit(v);
                true
            })
            .0 as usize
        };
        self.left -= got;
        if self.rev {
            self.next = self.next.wrapping_sub(got);
        } else {
            self.next += got;
        }
        // plus rien à lire (fin, ou la clé a rétréci / disparu)
        if got < n {
            self.left = 0;
        }
        Step::from_done(self.left == 0)
    }

    pub fn response(&mut self) -> &[u8] {
        let start = write_header(self.out.as_mut_slice(), self.count);
        &self.out.as_slice()[start..]
    }

    pub fn into_response(mut self) -> (BigBuf, usize) {
        let start = write_header(self.out.as_mut_slice(), self.count);
        (self.out, start)
    }
}

/// Écrit `*count\r\n` calé à droite de la place réservée ; rend son début.
fn write_header(out: &mut [u8], count: usize) -> usize {
    let mut head = Vec::with_capacity(HEADER_ROOM);
    encode_array_len(&mut head, count);
    let start = HEADER_ROOM - head.len();
    out[start..HEADER_ROOM].copy_from_slice(&head);
    start
}

/// UNLINK key [key …] : une clé exacte est supprimée tout de suite ; `prefix*`
/// supprime tout le sous-arbre, détaché d'un coup (les clés disparaissent
/// immédiatement) puis libéré par tranches. Pendant une save, la libération
/// attend la fin de la save. Réponse : le nombre de clés supprimées, une fois
/// tout libéré. Pendant la libération, `DBSIZE` compte encore les clés pas
/// encore libérées (la taille d'un sous-arbre n'est connue qu'en le
/// parcourant).
pub struct UnlinkJob {
    detached: Detached,
    exact: usize,
}

impl UnlinkJob {
    pub fn start(art: &mut OxidArt, keys: &[SharedByte]) -> Self {
        let mut job = Self { detached: Detached::default(), exact: 0 };
        for key in keys {
            match key.as_slice().strip_suffix(b"*") {
                Some(prefix) => art.detach_prefix(prefix, &mut job.detached),
                None => job.exact += art.del(key.as_slice()) as usize,
            }
        }
        job
    }

    pub fn step(&mut self, art: &mut OxidArt, budget: usize) -> Step {
        Step::from_done(art.free_detached(&mut self.detached, budget))
    }

    pub fn count(&self) -> usize {
        self.exact + self.detached.freed
    }
}

/// FLUSHDB : toute la base est détachée d'un coup (`DBSIZE` vaut 0 tout de
/// suite, la réponse part sans attendre) ; la mémoire est rendue en fond.
pub struct FlushJob {
    detached: Detached,
}

impl FlushJob {
    pub fn start(art: &mut OxidArt) -> Self {
        let mut detached = Detached::default();
        art.detach_all(&mut detached);
        Self { detached }
    }

    pub fn step(&mut self, art: &mut OxidArt, budget: usize) -> Step {
        Step::from_done(art.free_detached(&mut self.detached, budget))
    }

    pub fn is_done(&self) -> bool {
        self.detached.is_done()
    }
}

/// Le reste d'un UNLINK dont la réponse ne compte plus (rejeu du flux) :
/// seulement de la mémoire à rendre.
impl From<UnlinkJob> for FlushJob {
    fn from(job: UnlinkJob) -> Self {
        Self { detached: job.detached }
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    use super::*;
    use oxidart::value::Value;

    fn art(keys: &[&str]) -> OxidArt {
        let mut a = OxidArt::new();
        for k in keys {
            a.set(SharedByte::from_str(k), Value::from_str("v"));
        }
        a
    }

    fn keys(a: &mut OxidArt, pattern: &str, budget: usize) -> String {
        let mut job = KeysJob::new(SharedByte::from_str(pattern));
        while job.step(a, budget) == Step::More {}
        String::from_utf8(job.response().to_vec()).unwrap()
    }

    #[test]
    fn keys_by_slices_matches_one_shot() {
        let names: Vec<String> = (0..1000).map(|i| format!("user:{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut a = art(&refs);
        a.set(SharedByte::from_str("other"), Value::from_str("v"));
        let one_shot = keys(&mut a, "user:*", usize::MAX);
        assert!(one_shot.starts_with("*1000\r\n"));
        assert_eq!(keys(&mut a, "user:*", 7), one_shot);
        assert_eq!(keys(&mut a, "*", 3).lines().next(), Some("*1001"));
    }

    #[test]
    fn keys_exact_and_pattern() {
        let mut a = art(&["user:1", "user:10", "user:2", "admin:1"]);
        assert_eq!(keys(&mut a, "user:1", 1), "*1\r\n$6\r\nuser:1\r\n");
        assert_eq!(keys(&mut a, "user:?", 1), "*2\r\n$6\r\nuser:1\r\n$6\r\nuser:2\r\n");
        assert_eq!(keys(&mut a, "*:1", 2), "*2\r\n$7\r\nadmin:1\r\n$6\r\nuser:1\r\n");
        assert_eq!(keys(&mut a, "ghost", 1), "*0\r\n");
    }

    /// UNLINK d'une clé exacte ne touche pas les clés qui la prolongent
    /// (avant : `UNLINK user:1` supprimait aussi user:10, user:100…).
    #[test]
    fn unlink_exact_vs_prefix() {
        let mut a = art(&["user:1", "user:10", "user:100", "user:2", "admin:1"]);
        let mut job = UnlinkJob::start(&mut a, &[SharedByte::from_str("user:1")]);
        while job.step(&mut a, 1) == Step::More {}
        assert_eq!(job.count(), 1);
        assert_eq!(a.len(), 4);
        let mut job = UnlinkJob::start(&mut a, &[SharedByte::from_str("user:*"), SharedByte::from_str("ghost")]);
        assert_eq!(keys(&mut a, "*", 10), "*1\r\n$7\r\nadmin:1\r\n", "invisible avant la libération");
        while job.step(&mut a, 1) == Step::More {}
        assert_eq!(job.count(), 3);
        assert_eq!(a.len(), 1);
    }

    #[test]
    fn flush_counts_zero_immediately() {
        let mut a = art(&["a", "b", "c:1", "c:2"]);
        let mut job = FlushJob::start(&mut a);
        assert_eq!(a.len(), 0);
        while job.step(&mut a, 1) == Step::More {}
        assert!(job.is_done());
        assert_eq!(a.len(), 0);
    }
}
