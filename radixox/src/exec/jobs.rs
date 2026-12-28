//! KEYS, d'une seule exécution, et commandes dont la mémoire se libère par tranches
//! (RUNTIME_ARCH.md §8) : UNLINK `prefix*`, FLUSHDB.
//!
//! Une lecture n'est jamais découpée : atomique, ou refusée. Une suppression l'est aussi
//! (les sous-arbres sont détachés d'un coup) ; seule la libération, invisible, avance par
//! tranches ([`UnlinkJob::step`]).

#[allow(unused_imports)]
use crate::prelude::*;

use oxidart::regex::{GlobKind, glob_kind, glob_literal_prefix, glob_match};
use oxidart::{Detached, OxidArt};
use radixox_lib::big_buf::BigBuf;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::encode_array_len;

use super::slices::{Fits, Reply, bounded, buf_max, too_big};
use super::{BIG_REPLY, Tail, put_tail, tail_on};

/// Nœuds libérés par tranche d'UNLINK / FLUSHDB.
pub const FREE_BUDGET: usize = 256;

/// Clés examinées par un KEYS au plus, au-delà refusé : il est atomique, donc rien d'autre
/// n'est servi pendant ce temps (25 ms pour 1 M de clés, mesuré le 2026-12-28).
pub const KEYS_MAX: usize = 1_000_000;
const KEYS_TOO_MANY: &[u8] = b"-ERR KEYS would examine too many keys at once, use SCAN\r\n";
/// Réponse au-delà de la limite de sortie d'un client.
const KEYS_TOO_BIG: &[u8] = b"-ERR reply exceeds output limit, use SCAN\r\n";

/// Limite de sortie d'un client, fixée par le cœur.
static KEYS_LIMIT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(usize::MAX);

pub fn set_keys_limit(bytes: usize) {
    KEYS_LIMIT.store(bytes, core::sync::atomic::Ordering::Relaxed);
}

/// Place réservée en tête de réponse pour l'en-tête `*N\r\n` (N ≤ 20 chiffres).
const HEADER_ROOM: usize = 1 + 20 + 2;

/// KEYS pattern : parcours du sous-arbre du préfixe littéral du motif, en une fois.
pub fn keys_reply(art: &mut OxidArt, pattern: &[u8], out: &mut Vec<u8>) {
    let (prefix, exact) = match glob_kind(pattern) {
        // `KEYS user:1` : la clé exacte seulement (pas user:10, user:100…).
        GlobKind::Exact(key) => {
            let mut expired = Vec::new();
            let mut reply = Reply::new(out, buf_max());
            if art.exists_count(&[key], &mut expired) == 1 {
                reply.array(1);
                reply.bulk(key);
            } else {
                reply.array(0);
            }
            reply.finish();
            if !expired.is_empty() {
                art.purge_expired(&[key], &expired);
            }
            return;
        }
        GlobKind::Prefix(p) => (p, true),
        GlobKind::Pattern => (glob_literal_prefix(pattern), false),
    };
    // Chaque clé retenue est donnée à `f` (rien n'est gardé dans la page) ; `false` : trop de
    // clés à examiner.
    let art = &*art;
    let walk = |f: &mut dyn FnMut(&[u8])| {
        let page = art.scan_keys(prefix, None, 1, KEYS_MAX, usize::MAX, |key, _| {
            if exact || glob_match(pattern, key) {
                f(key);
            }
            false
        });
        page.next.is_none()
    };
    if bounded() {
        // comptée d'abord : `*N` part en tête, et rien n'est construit si elle ne tient pas
        let (mut n, mut fits) = (0, Fits::default());
        let done = walk(&mut |key| {
            n += 1;
            fits.add_copied(key.len());
        });
        if !done {
            return out.extend_from_slice(KEYS_TOO_MANY);
        }
        if !fits.ok() {
            return too_big(out);
        }
        let mut reply = Reply::new(out, buf_max());
        reply.array(n);
        walk(&mut |key| reply.bulk(key));
        return reply.finish();
    }
    // mapping à lui, grandi sans copie (MEMORY_ARCH.md §18.11)
    let mut buf = BigBuf::new();
    buf.extend_from_slice(&[0; HEADER_ROOM]);
    let (mut n, limit) = (0, KEYS_LIMIT.load(core::sync::atomic::Ordering::Relaxed));
    let done = walk(&mut |key| {
        if buf.len() <= limit {
            buf.push_bulk(key);
            n += 1;
        }
    });
    if !done {
        return out.extend_from_slice(KEYS_TOO_MANY);
    }
    if buf.len() > limit {
        return out.extend_from_slice(KEYS_TOO_BIG);
    }
    let start = write_header(buf.as_mut_slice(), n);
    if tail_on() && buf.len() >= BIG_REPLY {
        put_tail(Tail::Big(buf, start));
    } else {
        out.extend_from_slice(&buf.as_slice()[start..]);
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

/// Où en est une libération après une tranche.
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

    fn keys(a: &mut OxidArt, pattern: &str) -> String {
        let mut out = Vec::new();
        keys_reply(a, pattern.as_bytes(), &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn keys_of_a_prefix_and_of_all() {
        let names: Vec<String> = (0..1000).map(|i| format!("user:{i:03}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut a = art(&refs);
        a.set(SharedByte::from_str("other"), Value::from_str("v"));
        let want: String = names.iter().map(|k| format!("$8\r\n{k}\r\n")).collect();
        assert_eq!(keys(&mut a, "user:*"), format!("*1000\r\n{want}"));
        assert_eq!(keys(&mut a, "*").lines().next(), Some("*1001"));
    }

    #[test]
    fn keys_exact_and_pattern() {
        let mut a = art(&["user:1", "user:10", "user:2", "admin:1"]);
        assert_eq!(keys(&mut a, "user:1"), "*1\r\n$6\r\nuser:1\r\n");
        assert_eq!(keys(&mut a, "user:?"), "*2\r\n$6\r\nuser:1\r\n$6\r\nuser:2\r\n");
        assert_eq!(keys(&mut a, "*:1"), "*2\r\n$7\r\nadmin:1\r\n$6\r\nuser:1\r\n");
        assert_eq!(keys(&mut a, "ghost"), "*0\r\n");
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
        assert_eq!(keys(&mut a, "*"), "*1\r\n$7\r\nadmin:1\r\n", "invisible avant la libération");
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
