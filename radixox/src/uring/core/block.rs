//! Commandes bloquantes (ANALYSE_ART_UNIFIE.md §14.3) : `BLPOP` `BRPOP` `BLMOVE`
//! `BRPOPLPUSH` `BZPOPMIN` `BZPOPMAX`.
//!
//! Principe proactif : celui qui produit sert. Un client n'attend que sur une clé absente
//! (sur une clé non vide il est servi tout de suite) ; une clé qui existe n'a donc jamais
//! d'inscrit vivant, et seule la création d'une clé regarde le registre (rien à payer quand
//! il est vide). Un `LPUSH` / `RPUSH` sur une clé attendue donne ses éléments directement
//! aux inscrits, dans leur ordre d'arrivée, puis pose seulement le reste ; les autres
//! producteurs (`LMOVE`, `ZADD`, `ZINCRBY`…) s'exécutent puis servent aussitôt, dans la
//! même fenêtre. Sémantique et journal de Redis : le push tel qu'envoyé, puis un pop par
//! client servi.

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::collections::VecDeque;

use hashbrown::HashMap;
use radixox_lib::sys::Instant;

use oxidart::OxidArt;
use oxidart::lcommand::End;
use oxidart::value::RedisType;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::{SharedFrame as Frame, encode_array_len, encode_bulk, extend_encode};
use radixox_lib::small_vec::SmallVec;

use crate::exec::journal::Stream;

use super::super::conn::{ConnIn, ConnOut, Mode, Slots};
use super::{Core, Slot};

const WRONGTYPE: &[u8] = b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n";

/// Ce qu'attend un inscrit.
#[derive(Clone)]
pub(in super::super) enum Kind {
    /// BLPOP (`right` faux) / BRPOP.
    Pop { right: bool },
    /// BLMOVE / BRPOPLPUSH : l'élément pris va dans `dst`.
    Move { dst: SharedByte, from_right: bool, to_right: bool },
    /// BZPOPMIN / BZPOPMAX.
    ZPop { max: bool },
}

impl Kind {
    fn wants_list(&self) -> bool {
        !matches!(self, Kind::ZPop { .. })
    }
}

/// Commande bloquante pas servie tout de suite : à inscrire, la connexion attend.
pub(in super::super) struct Block {
    pub keys: SmallVec<2, SharedByte>,
    pub kind: Kind,
    /// Secondes ; 0 : sans fin.
    pub timeout: f64,
}

struct Waiter {
    slot: Slot,
    epoch: u32,
    kind: Kind,
    deadline: Option<Instant>,
    /// Clés attendues : une inscription qui part est retirée de toutes leurs files.
    keys: SmallVec<2, SharedByte>,
}

/// File d'une clé : les inscriptions dans l'ordre d'arrivée, dont des mortes (parties de
/// `waiters`) laissées en place, et le nombre de vivantes.
///
/// Retrait en O(1) amorti, sans chercher l'inscription dans la file : elle y reste morte ;
/// la tête est nettoyée au passage, et la file est compactée quand les mortes y sont plus
/// nombreuses que les vivantes (le parcours est payé par au moins autant de retraits).
/// La clé part quand sa dernière vivante part. Chercher et retirer au milieu coûtait
/// O(longueur) : N expirations dans le désordre sur une même clé, O(N²).
#[derive(Default)]
struct Queue {
    ids: VecDeque<u64>,
    live: usize,
}

/// Registre des attentes. Une inscription servie, échue ou abandonnée quitte `waiters`,
/// et les files de ses clés la comptent morte (une file sans vivante part) : `by_key` ne
/// garde que des clés réellement attendues, sinon une attente sur une clé jamais produite
/// (`BLPOP reply:<uuid> 5` sans réponse) y restait pour toujours, et ses producteurs
/// sortaient de l'AMAC.
#[derive(Default)]
pub(in super::super) struct Blocked {
    by_key: HashMap<SharedByte, Queue>,
    waiters: HashMap<u64, Waiter>,
    next: u64,
}

impl Blocked {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }

    /// Inscriptions en attente.
    pub fn len(&self) -> usize {
        self.waiters.len()
    }

    /// Des inscrits attendent peut-être `key` (vérifié au service).
    #[inline]
    pub fn watched(&self, key: &[u8]) -> bool {
        !self.waiters.is_empty() && self.by_key.contains_key(key)
    }

    pub fn register(&mut self, slot: Slot, epoch: u32, b: Block, now: Instant) -> u64 {
        let id = self.next;
        self.next += 1;
        // externes : vivent hors de l'arbre, le GC ne les voit pas (MEMORY_ARCH.md §16.9)
        let mut keys: SmallVec<2, SharedByte> = SmallVec::new();
        for k in b.keys {
            // BLPOP k k : une seule entrée (le compte des vivantes en dépend). Déjà
            // inscrit = dernier de la file, sans comparer aux autres clés de la commande
            // (quadratique : 100 000 clés gelaient le serveur 10 s).
            if self.by_key.get(&k).is_some_and(|q| q.ids.back() == Some(&id)) {
                continue;
            }
            let k = k.into_external();
            let q = self.by_key.entry(k.clone()).or_default();
            q.ids.push_back(id);
            q.live += 1;
            keys.push(k);
        }
        let deadline = (b.timeout > 0.0).then(|| now + core::time::Duration::from_secs_f64(b.timeout));
        let kind = match b.kind {
            Kind::Move { dst, from_right, to_right } => Kind::Move { dst: dst.into_external(), from_right, to_right },
            k => k,
        };
        self.waiters.insert(id, Waiter { slot, epoch, kind, deadline, keys });
        id
    }

    pub fn deadline(&self, id: u64) -> Option<Instant> {
        self.waiters.get(&id).and_then(|w| w.deadline)
    }

    /// Abandon (connexion fermée).
    pub fn remove(&mut self, id: u64) {
        self.take(id);
    }

    /// Retire l'inscription `id` du registre, O(1) amorti par clé (voir [`Queue`]).
    fn take(&mut self, id: u64) -> Option<Waiter> {
        let w = self.waiters.remove(&id)?;
        let Blocked { by_key, waiters, .. } = self;
        for k in &w.keys {
            let Some(q) = by_key.get_mut(k.as_slice()) else { continue };
            q.live -= 1;
            if q.live == 0 {
                by_key.remove(k.as_slice());
                continue;
            }
            while q.ids.front().is_some_and(|x| !waiters.contains_key(x)) {
                q.ids.pop_front();
            }
            if q.ids.len() > 2 * q.live {
                q.ids.retain(|x| waiters.contains_key(x));
            }
        }
        Some(w)
    }

    /// Inscription `id` toujours en attente.
    pub fn contains(&self, id: u64) -> bool {
        self.waiters.contains_key(&id)
    }

    /// Prochain inscrit vivant de `key` qui attend ce type (liste ou ZSet), retiré du
    /// registre. Les inscriptions d'une connexion fermée, réutilisée ou en fin
    /// (`Closing` : elle ne prend plus rien) partent au passage ; aucune n'est censée en
    /// rester (`block_forget`, `block_park`), filet de sécurité. Les entrées mortes de la
    /// file sont sautées (la tête en est toujours nettoyée par `take`).
    fn next_live(&mut self, key: &[u8], list: bool, outs: &Slots<ConnOut>) -> Option<(u64, Waiter)> {
        let mut i = 0;
        loop {
            let id = *self.by_key.get(key)?.ids.get(i)?;
            let Some(w) = self.waiters.get(&id) else {
                i += 1;
                continue;
            };
            let o = &outs[w.slot as usize];
            if o.epoch != w.epoch || o.block_wait != Some(id) || o.mode != Mode::Normal {
                self.take(id);
                continue;
            }
            if w.kind.wants_list() != list {
                i += 1;
                continue;
            }
            return self.take(id).map(|w| (id, w));
        }
    }

    /// Inscription `id` si elle est échue à `now` (retirée).
    fn take_expired(&mut self, id: u64, now: Instant) -> Option<Waiter> {
        if self.waiters.get(&id)?.deadline.is_some_and(|d| d <= now) { self.take(id) } else { None }
    }

    #[cfg(test)]
    pub fn sizes(&self) -> (usize, usize) {
        for q in self.by_key.values() {
            let live = q.ids.iter().filter(|x| self.waiters.contains_key(*x)).count();
            assert_eq!(live, q.live, "compte des vivantes");
            assert!(q.live > 0 && q.ids.len() <= 2 * q.live, "file : {} entrées pour {} vivantes", q.ids.len(), q.live);
        }
        (self.waiters.len(), self.by_key.len())
    }
}

#[inline]
fn end(right: bool) -> End {
    if right { End::Right } else { End::Left }
}

fn side(right: bool) -> &'static [u8] {
    if right { b"RIGHT" } else { b"LEFT" }
}

/// Ce dont le service a besoin, pris à part dans le cœur (la fenêtre d'exécution en tient
/// déjà d'autres morceaux).
pub(in super::super) struct Serve<'a> {
    pub art: &'a mut OxidArt,
    pub outs: &'a mut Slots<ConnOut>,
    pub ins: &'a Slots<ConnIn>,
    pub journal: Option<&'a mut Stream>,
    /// `appendfsync always` : réponses retenues jusqu'au fsync qui les couvre.
    pub release_upto: Option<u64>,
    pub held: &'a mut Vec<Slot>,
    pub dirty: &'a mut Vec<Slot>,
    pub ready: &'a mut Vec<Slot>,
}

impl Serve<'_> {
    /// Journalise une commande de service (un pop par client servi).
    fn log(&mut self, args: &[&[u8]]) {
        if let Some(j) = self.journal.as_deref_mut() {
            let mut cmd = Vec::with_capacity(16 + args.iter().map(|a| a.len() + 16).sum::<usize>());
            encode_array_len(&mut cmd, args.len());
            for a in args {
                encode_bulk(&mut cmd, a);
            }
            j.push(self.art.now, &cmd);
        }
    }

    /// Réponse au client servi, qui reprend (ce qu'il a reçu entre-temps passe aux tours
    /// suivants).
    fn answer(&mut self, w: &Waiter, write: impl FnOnce(&mut Vec<u8>)) {
        let s = w.slot as usize;
        let o = &mut self.outs[s];
        o.block_wait = None;
        let start = o.out_pos();
        write(&mut o.out);
        if let Some(j) = self.journal.as_deref() {
            let mark = j.end_mark();
            o.write_mark = o.write_mark.max(mark);
            if let Some(durable) = self.release_upto
                && mark > durable
            {
                o.holds.push_back((start, mark));
                if o.holds.len() == 1 {
                    self.held.push(w.slot);
                }
            }
        }
        if !o.dirty {
            o.dirty = true;
            self.dirty.push(w.slot);
        }
        if self.ins[s].has_work() && !o.ready {
            o.ready = true;
            self.ready.push(w.slot);
        }
    }

    /// Destination de BLMOVE d'un autre type : Redis laisse l'élément à la source ; ici
    /// le client reçoit l'erreur (cas sans usage réel).
    fn dst_ok(&mut self, dst: &[u8]) -> bool {
        matches!(self.art.key_type(dst), RedisType::None | RedisType::List)
    }

    /// `LPUSH` / `RPUSH` de `vals` sur `key`, absente et attendue : la liste qu'aurait faite
    /// le push est servie directement aux inscrits, puis seul le reste est posé. Le journal
    /// a déjà le push ; ici, un pop par client servi.
    pub fn push_hand_off(&mut self, blocked: &mut Blocked, key: &[u8], right: bool, vals: &[SharedByte]) {
        let mut d: VecDeque<SharedByte> = VecDeque::with_capacity(vals.len());
        for v in vals {
            if right { d.push_back(v.clone()) } else { d.push_front(v.clone()) }
        }
        let mut next_keys: Vec<SharedByte> = Vec::new();
        while !d.is_empty() {
            let Some((_, w)) = blocked.next_live(key, true, self.outs) else { break };
            match &w.kind {
                Kind::Pop { right } => {
                    let v = if *right { d.pop_back() } else { d.pop_front() }.expect("élément");
                    self.log(&[if *right { b"RPOP" } else { b"LPOP" }, key]);
                    self.answer(&w, |out| {
                        encode_array_len(out, 2);
                        encode_bulk(out, key);
                        encode_bulk(out, &v);
                    });
                }
                Kind::Move { dst, from_right, to_right } => {
                    if dst.as_slice() != key && !self.dst_ok(dst) {
                        self.answer(&w, |out| out.extend_from_slice(WRONGTYPE));
                        continue;
                    }
                    let v = if *from_right { d.pop_back() } else { d.pop_front() }.expect("élément");
                    self.log(&[b"LMOVE", key, dst, side(*from_right), side(*to_right)]);
                    if dst.as_slice() == key {
                        if *to_right { d.push_back(v.clone()) } else { d.push_front(v.clone()) }
                    } else {
                        let _ = self.art.cmd_lpush(dst, end(*to_right), core::slice::from_ref(&v), false);
                        if blocked.watched(dst) {
                            next_keys.push(dst.clone());
                        }
                    }
                    self.answer(&w, |out| encode_bulk(out, &v));
                }
                Kind::ZPop { .. } => unreachable!("inscrit de liste attendu"),
            }
        }
        if !d.is_empty() {
            let rest: Vec<SharedByte> = d.into();
            let _ = self.art.cmd_lpush(key, End::Right, &rest, false);
        }
        for k in next_keys {
            self.serve_key(blocked, &k);
        }
    }

    /// `key` vient d'être créée ou remplie : ses inscrits sont servis tant qu'elle a de quoi
    /// (liste ou ZSet), en chaîne pour les BLMOVE.
    pub fn serve_key(&mut self, blocked: &mut Blocked, key: &[u8]) {
        let mut work = vec![SharedByte::from_slice(key)];
        while let Some(k) = work.pop() {
            loop {
                let list = match self.art.key_type(&k) {
                    RedisType::List => true,
                    RedisType::ZSet => false,
                    _ => break,
                };
                let Some((_, w)) = blocked.next_live(&k, list, self.outs) else { break };
                match &w.kind {
                    Kind::Pop { right } => {
                        let v = self.art.cmd_lpop_one(&k, end(*right)).ok().flatten().expect("élément");
                        self.log(&[if *right { b"RPOP" } else { b"LPOP" }, &k]);
                        self.answer(&w, |out| {
                            encode_array_len(out, 2);
                            encode_bulk(out, &k);
                            encode_bulk(out, &v);
                        });
                    }
                    Kind::Move { dst, from_right, to_right } => {
                        if *dst != k && !self.dst_ok(dst) {
                            self.answer(&w, |out| out.extend_from_slice(WRONGTYPE));
                            continue;
                        }
                        let v = self.art.cmd_lmove(&k, dst, end(*from_right), end(*to_right)).ok().flatten().expect("élément");
                        self.log(&[b"LMOVE", &k, dst, side(*from_right), side(*to_right)]);
                        self.answer(&w, |out| encode_bulk(out, &v));
                        if *dst != k && blocked.watched(dst) {
                            work.push(dst.clone());
                        }
                    }
                    Kind::ZPop { max } => {
                        let (m, s) = self.art.cmd_zpop(&k, *max, 1).ok().and_then(|mut v| v.pop()).expect("membre");
                        self.log(&[if *max { b"ZPOPMAX" } else { b"ZPOPMIN" }, &k]);
                        self.answer(&w, |out| {
                            encode_array_len(out, 3);
                            encode_bulk(out, &k);
                            encode_bulk(out, &m);
                            oxidart::zset::push_score_bulk(out, s);
                        });
                    }
                }
            }
        }
    }
}

impl Core {
    /// Fin de la frame bloquante : si l'inscription attend encore (aucun producteur ne l'a
    /// servie dans la fenêtre), la connexion se parque et le délai est posé.
    ///
    /// Une connexion en fin (`Closing` : EOF du client reçu avant ou pendant la fenêtre)
    /// n'attend pas : comme Redis, qui libère un client à l'EOF, l'attente est abandonnée
    /// et la connexion fermée sans exécuter la suite. Sinon un client parti pouvait encore
    /// prendre un élément (perdu) s'il avait envoyé d'autres commandes après le BLPOP.
    pub(super) fn block_park(&mut self, slot: Slot) {
        let Some(id) = self.outs[slot as usize].block_wait else { return };
        if self.outs[slot as usize].mode != Mode::Normal {
            self.drain(slot);
            return;
        }
        self.spans_to_rx(slot);
        if let Some(d) = self.blocked.deadline(id) {
            self.push_wait_timer(d, super::Timer::Block(id));
        }
    }

    /// Timer de l'inscription `id` : réponse nulle si elle attend encore (servie ou
    /// abandonnée entre-temps : rien). Une entrée de tas par inscription, pas de
    /// parcours du registre.
    pub(super) fn block_timeout(&mut self, id: u64) {
        if let Some(w) = self.blocked.take_expired(id, self.now) {
            let s = w.slot as usize;
            let o = &mut self.outs[s];
            if o.epoch != w.epoch || o.block_wait != Some(id) || o.mode != Mode::Normal {
                return;
            }
            o.block_wait = None;
            // BLMOVE / BRPOPLPUSH : nul ; BLPOP / BRPOP / BZPOP* : tableau nul (comme Redis)
            extend_encode(&mut o.out, &Frame::NullArray);
            if !o.dirty {
                o.dirty = true;
                self.dirty.push(w.slot);
            }
            if self.ins[s].has_work() && !o.ready {
                o.ready = true;
                self.ready.push(w.slot);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn blocked_sizes(&self) -> (usize, usize) {
        self.blocked.sizes()
    }

    /// Fermeture d'une connexion : son inscription part.
    pub(super) fn block_forget(&mut self, slot: Slot) {
        if let Some(id) = self.outs[slot as usize].block_wait.take() {
            self.blocked.remove(id);
        }
    }
}
