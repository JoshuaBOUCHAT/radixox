//! Fuzz du cœur contre un noyau hostile : complétions en retard, envois exécutés dans le
//! désordre, courts ou en erreur, recv multishot arrêté sans raison, annulations perdues ou
//! croisées, clients qui coupent (FIN, RST), qui ne lisent plus, slots repris aussitôt.
//!
//! Vérifié : chaque client reçoit ses réponses, dans l'ordre, une fois (oracle) ; aucun
//! élément de liste servi deux fois, ni perdu sans client coupé ; messages Pub/Sub contigus ;
//! octets d'un envoi en vol inchangés ; à la fin tout le monde est servi et tout est rendu.
//!
//! `CHAOS_SEEDS=5000` pour une passe longue, `CHAOS_FROM=n` pour rejouer une graine.

#[allow(unused_imports)]
use crate::prelude::*;
#[allow(unused_imports)]
use std::{eprintln, println};

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use radixox_lib::sys::Instant;

use oxidart::OxidArt;

use super::bufs::Bid;
use super::core::{Completion, Config, Core, ECANCELED, ENOBUFS, Op, Slot};
use super::tests::{Rng, gather_iov, oracle, random_cmd};

const ECONNRESET: i32 = 104;
const EPIPE: i32 = 32;
const QUEUES: u64 = 3;
const CHANNELS: u64 = 2;
const OOM: &[u8] = b"-OOM command not allowed when used memory > 'maxmemory'.\r\n";
/// Le `fd` d'un accept est le numéro du client plus ceci.
const FD_BASE: i32 = 100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Commandes sur ses propres clés : flux comparé à l'oracle.
    Plain,
    /// `BLPOP` sur les files communes.
    Popper,
    /// `LPUSH` / `RPUSH` d'éléments uniques.
    Pusher,
    Subscriber,
    /// Seul émetteur du canal.
    Publisher(u64),
}

struct Client {
    kind: Kind,
    sent: Vec<u8>,
    inbound: VecDeque<u8>,
    received: Vec<u8>,
    accepted: bool,
    refused: bool,
    eof: bool,
    reset: bool,
    stalled: bool,
    /// Socket fermé par le serveur.
    closed: bool,
}

/// État noyau d'un slot.
struct Sock {
    client: usize,
    armed: bool,
    eof_seen: bool,
    /// Envoi en vol : octets donnés, à revérifier à l'exécution.
    send: Option<(bool, Vec<u8>)>,
}

struct Chaos {
    core: Core,
    rng: Rng,
    clock: Instant,
    ring: VecDeque<Bid>,
    k_off: u32,
    socks: HashMap<Slot, Sock>,
    clients: Vec<Client>,
    backlog: VecDeque<usize>,
    /// Accept en vol (`true` : multishot).
    accept: Option<bool>,
    /// Complétions postées par le noyau, pas encore vues par le cœur.
    cq: VecDeque<Completion>,
    ops: Vec<Op>,
    /// Phase finale : le noyau redevient rapide et fidèle.
    calm: bool,
    next_elem: u64,
    next_msg: [u64; CHANNELS as usize],
}

impl Chaos {
    fn new(cfg: Config, rng: Rng) -> Self {
        Self {
            ring: (0..cfg.bufs).collect(),
            core: Core::new(cfg, OxidArt::new()),
            rng,
            clock: Instant::now(),
            k_off: 0,
            socks: HashMap::new(),
            clients: Vec::new(),
            backlog: VecDeque::new(),
            accept: None,
            cq: VecDeque::new(),
            ops: Vec::new(),
            calm: false,
            next_elem: 0,
            next_msg: [0; CHANNELS as usize],
        }
    }

    /// Une chance sur `n`, jamais en phase finale.
    fn odd(&mut self, n: u64) -> bool {
        !self.calm && self.rng.below(n) == 0
    }

    fn open(&mut self, kind: Kind) -> usize {
        let id = self.clients.len();
        self.clients.push(Client {
            kind,
            sent: Vec::new(),
            inbound: VecDeque::new(),
            received: Vec::new(),
            accepted: false,
            refused: false,
            eof: false,
            reset: false,
            stalled: false,
            closed: false,
        });
        self.backlog.push_back(id);
        id
    }

    fn write(&mut self, id: usize, bytes: &[u8]) {
        if self.alive(id) {
            let c = &mut self.clients[id];
            c.sent.extend_from_slice(bytes);
            c.inbound.extend(bytes);
        }
    }

    /// Le client envoie quelques commandes de son genre.
    fn chatter(&mut self, id: usize) {
        for _ in 0..1 + self.rng.below(12) {
            let bytes = match self.clients[id].kind {
                Kind::Plain if self.rng.below(12) == 0 => {
                    let val = "z".repeat(1 + self.rng.below(600) as usize);
                    format!("SET c{id}:big {val}\r\nGET c{id}:big\r\n").into_bytes()
                }
                Kind::Plain => random_cmd(&mut self.rng, id),
                Kind::Popper => {
                    let (a, b) = (self.rng.below(QUEUES), self.rng.below(QUEUES));
                    let t = ["0", "0.01", "0.2"][self.rng.below(3) as usize];
                    let c = if self.rng.below(2) == 0 { "BLPOP" } else { "BRPOP" };
                    format!("{c} q{a} q{b} {t}\r\n").into_bytes()
                }
                Kind::Pusher => {
                    let q = self.rng.below(QUEUES);
                    let c = if self.rng.below(2) == 0 { "LPUSH" } else { "RPUSH" };
                    self.next_elem += 1;
                    format!("{c} q{q} e{}\r\n", self.next_elem).into_bytes()
                }
                Kind::Subscriber => {
                    let ch = self.rng.below(CHANNELS);
                    let c = if self.rng.below(4) == 0 { "UNSUBSCRIBE" } else { "SUBSCRIBE" };
                    format!("{c} ch{ch}\r\n").into_bytes()
                }
                Kind::Publisher(ch) => {
                    let n = &mut self.next_msg[ch as usize];
                    *n += 1;
                    format!("PUBLISH ch{ch} m{n}\r\n").into_bytes()
                }
            };
            self.write(id, &bytes);
        }
    }

    /// Octets que le cœur a donnés au noyau pour l'envoi en vol de `slot`.
    fn given(&self, slot: Slot, msg: bool) -> Vec<u8> {
        if msg { gather_iov(&self.core, slot) } else { self.core.pending_send(slot).to_vec() }
    }

    /// CQE d'un envoi : n'importe où parmi ceux des autres requêtes.
    fn post_send(&mut self, slot: Slot, res: i32) {
        let at = self.rng.below(self.cq.len() as u64 + 1) as usize;
        self.cq.insert(at, Completion::Send { slot, res });
    }

    fn apply_ops(&mut self) {
        for op in std::mem::take(&mut self.ops) {
            match op {
                Op::AcceptMulti | Op::AcceptOne => {
                    assert!(self.accept.is_none(), "deux accepts en vol");
                    self.accept = Some(op == Op::AcceptMulti);
                }
                Op::CancelAccept => {
                    if self.accept.take().is_some() {
                        self.cq.push_back(Completion::Accept { fd: -ECANCELED, more: false });
                    }
                }
                Op::Install { slot, fd } => {
                    let client = (fd - FD_BASE) as usize;
                    let sock = Sock { client, armed: true, eof_seen: false, send: None };
                    assert!(self.socks.insert(slot, sock).is_none(), "slot {slot} posé deux fois");
                    self.clients[client].accepted = true;
                }
                Op::Reject { fd, .. } => self.clients[(fd - FD_BASE) as usize].refused = true,
                Op::RecvMulti { slot } => {
                    let s = self.socks.get_mut(&slot).expect("recv sur un slot vide");
                    assert!(!s.armed, "deux recv armés, slot {slot}");
                    s.armed = true;
                }
                Op::Send { slot } | Op::SendMsg { slot } => {
                    let msg = matches!(op, Op::SendMsg { .. });
                    let bytes = self.given(slot, msg);
                    assert!(!bytes.is_empty(), "send vide");
                    let s = self.socks.get_mut(&slot).expect("send sur un slot vide");
                    assert!(s.send.replace((msg, bytes)).is_none(), "deux sends en vol, slot {slot}");
                }
                Op::CancelRecv { slot } => {
                    let s = self.socks.get_mut(&slot).expect("annulation sur un slot vide");
                    if std::mem::take(&mut s.armed) {
                        self.cq.push_back(Completion::Recv { slot, res: -ECANCELED, bid: None, buf_more: false, more: false });
                    }
                }
                Op::CancelSend { slot } => {
                    if self.socks.get_mut(&slot).expect("annulation sur un slot vide").send.take().is_some() {
                        self.post_send(slot, -ECANCELED);
                    }
                }
                Op::Close { slot } => {
                    let s = self.socks.remove(&slot).expect("close d'un slot vide");
                    assert!(!s.armed && s.send.is_none(), "close avec une op en vol, slot {slot}");
                    self.clients[s.client].closed = true;
                }
                Op::ProvideBuf { bid } => {
                    assert!(!self.ring.contains(&bid), "tampon {bid} rendu deux fois");
                    self.ring.push_back(bid);
                }
                op => panic!("opération inattendue : {op:?}"),
            }
        }
    }

    fn accepts(&mut self) {
        while let Some(multi) = self.accept {
            let Some(id) = self.backlog.pop_front() else { return };
            let more = multi && !self.odd(6);
            if !more {
                self.accept = None;
            }
            self.cq.push_back(Completion::Accept { fd: FD_BASE + id as i32, more });
        }
    }

    /// Slots ouverts, dans un ordre tiré au sort.
    fn slots(&mut self) -> Vec<Slot> {
        let mut v: Vec<Slot> = self.socks.keys().copied().collect();
        v.sort_unstable();
        for i in (1..v.len()).rev() {
            v.swap(i, self.rng.below(i as u64 + 1) as usize);
        }
        v
    }

    fn sends(&mut self) {
        for slot in self.slots() {
            let s = &self.socks[&slot];
            let Some((msg, bytes)) = s.send.clone() else { continue };
            let id = s.client;
            assert!(self.given(slot, msg) == bytes, "octets d'un envoi en vol modifiés, slot {slot}");
            let reset = self.clients[id].reset;
            if (self.clients[id].stalled && !reset) || self.odd(3) {
                continue;
            }
            let res = if reset {
                if self.rng.below(2) == 0 { -EPIPE } else { -ECONNRESET }
            } else {
                let n = if self.odd(3) { 1 + self.rng.below(bytes.len() as u64) as usize } else { bytes.len() };
                self.clients[id].received.extend_from_slice(&bytes[..n]);
                n as i32
            };
            self.socks.get_mut(&slot).unwrap().send = None;
            self.post_send(slot, res);
        }
    }

    fn recvs(&mut self) {
        let size = self.core.config().buf_size;
        let end = |slot, res| Completion::Recv { slot, res, bid: None, buf_more: false, more: false };
        for slot in self.slots() {
            let id = self.socks[&slot].client;
            while self.socks[&slot].armed && !self.odd(4) {
                let c = &self.clients[id];
                let mut more = false;
                let cqe = if c.reset {
                    end(slot, -ECONNRESET)
                } else if c.inbound.is_empty() {
                    if !c.eof {
                        break;
                    }
                    self.socks.get_mut(&slot).unwrap().eof_seen = true;
                    end(slot, 0)
                } else if let Some(&bid) = self.ring.front() {
                    let max = c.inbound.len().min((size - self.k_off) as usize);
                    let n = if self.odd(2) { 1 + self.rng.below(max as u64) as usize } else { max };
                    let bytes: Vec<u8> = self.clients[id].inbound.drain(..n).collect();
                    self.core.bufs_mut().kernel_write(bid, self.k_off, &bytes);
                    self.k_off += n as u32;
                    let buf_more = self.k_off < size;
                    if !buf_more {
                        self.ring.pop_front();
                        self.k_off = 0;
                    }
                    // multishot parfois arrêté par le noyau avec des données (CQ pleine)
                    more = !self.odd(8);
                    Completion::Recv { slot, res: n as i32, bid: Some(bid), buf_more, more }
                } else {
                    end(slot, -ENOBUFS)
                };
                self.socks.get_mut(&slot).unwrap().armed = more;
                self.cq.push_back(cqe);
            }
        }
    }

    /// Un tour ; `false` si rien ne s'est passé.
    fn step(&mut self) -> bool {
        let ms = if self.odd(10) { self.rng.below(120) } else { self.rng.below(2) };
        self.clock += Duration::from_micros(50 + ms * 1000);
        self.core.set_now(self.clock);
        self.apply_ops();
        self.accepts();
        self.sends();
        self.recvs();
        let n = if self.odd(2) { self.rng.below(self.cq.len() as u64 + 1) as usize } else { self.cq.len() };
        let busy = !self.cq.is_empty() || !self.core.idle();
        for _ in 0..n {
            let c = self.cq.pop_front().unwrap();
            self.core.complete(c);
        }
        self.core.fire_timers();
        self.core.run_batch();
        self.core.run_jobs();
        self.core.flush();
        self.core.end_turn();
        self.core.take_ops(&mut self.ops);
        self.core.check_invariants();
        busy || !self.ops.is_empty()
    }

    /// Jusqu'au repos, délais de blocage (0,2 s) et relevés (100 ms) compris.
    fn settle(&mut self) {
        let mut quiet = 0;
        for _ in 0..200_000 {
            if self.step() {
                quiet = 0;
            } else {
                quiet += 1;
                self.clock += Duration::from_millis(60);
                if quiet == 10 {
                    return;
                }
            }
        }
        panic!("pas de repos");
    }

    fn alive(&self, id: usize) -> bool {
        let c = &self.clients[id];
        !(c.eof || c.reset || c.closed || c.refused)
    }

    fn poppers_waiting(&self) -> bool {
        self.core.blocked_sizes().0 > 0
            || self.clients.iter().enumerate().any(|(i, c)| c.kind == Kind::Popper && self.alive(i) && !c.inbound.is_empty())
    }

    /// `tight` : le serveur n'avait aucune raison de couper le client.
    fn check_client(&self, id: usize, tight: bool) {
        let c = &self.clients[id];
        assert!(!tight || !c.closed || c.eof || c.reset, "client {id} ({:?}) coupé par le serveur", c.kind);
        match c.kind {
            Kind::Plain => {
                let want = oracle(&c.sent);
                // frame trop grosse pour le budget d'entrée : `-OOM`, puis fermeture
                let refused = if c.closed && !tight { c.received.strip_suffix(OOM) } else { None };
                let received = refused.unwrap_or(&c.received);
                let at = received.iter().zip(&want).take_while(|(a, b)| a == b).count();
                assert!(
                    at == received.len(),
                    "client {id} : réponse fausse à l'octet {at} : {:?} au lieu de {:?}",
                    String::from_utf8_lossy(&received[at..received.len().min(at + 60)]),
                    String::from_utf8_lossy(&want[at..want.len().min(at + 60)])
                );
                assert!(at == want.len() || !self.alive(id), "client {id} vivant : {at} octets reçus sur {}", want.len());
            }
            // Parti (FIN) : le serveur le désabonne aussitôt, puis finit ses commandes reçues.
            Kind::Subscriber if self.alive(id) => {
                // par canal, messages contigus entre deux inscriptions
                let got = String::from_utf8_lossy(&c.received);
                let lines: Vec<&str> = got.split("\r\n").collect();
                let mut last: HashMap<&str, u64> = HashMap::new();
                let mut i = 0;
                while i + 5 < lines.len() {
                    match lines[i] {
                        "unsubscribe" => drop(last.remove(lines[i + 2])),
                        "message" => {
                            let n: u64 = lines[i + 4][1..].parse().expect("message entier");
                            if let Some(p) = last.insert(lines[i + 2], n) {
                                assert_eq!(n, p + 1, "client {id}, {} : message manqué ou répété", lines[i + 2]);
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            _ => {}
        }
    }
}

fn run(seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let tight = rng.below(2) == 0;
    let max_conn = 2 + rng.below(7) as u32;
    let mut cfg = Config {
        max_conn,
        reserved: rng.below(2) as u32,
        bufs: 1 + rng.below(4) as Bid,
        buf_size: 16 + rng.below(300) as u32,
        batch_cmds: 1 + rng.below(20) as usize,
        flush_early: 1 + rng.below(300) as usize,
        out_backpressure: 1 + rng.below(500) as usize,
        prefetch: 1 + rng.below(10) as usize,
        job_budget: 1 + rng.below(3) as usize,
        ..Config::default()
    };
    if !tight {
        cfg.input_budget = 1_000 + rng.below(8_000) as usize;
        cfg.output_budget = 2_000 + rng.below(20_000) as usize;
        cfg.client_output_limit = 1_000 + rng.below(10_000) as usize;
    }
    let mut k = Chaos::new(cfg, rng);
    let mut publishers = [false; CHANNELS as usize];
    for _ in 0..60 + k.rng.below(200) {
        let live: Vec<usize> = (0..k.clients.len()).filter(|&i| k.alive(i)).collect();
        if live.len() < max_conn as usize + 1 && k.rng.below(4) == 0 {
            let kind = match k.rng.below(6) {
                0 => Kind::Popper,
                1 => Kind::Pusher,
                2 => Kind::Subscriber,
                3 => {
                    let ch = k.rng.below(CHANNELS);
                    if std::mem::replace(&mut publishers[ch as usize], true) { Kind::Plain } else { Kind::Publisher(ch) }
                }
                _ => Kind::Plain,
            };
            k.open(kind);
        }
        if !live.is_empty() {
            let id = live[k.rng.below(live.len() as u64) as usize];
            match k.rng.below(24) {
                0 => k.clients[id].reset = true,
                1 => k.clients[id].eof = true,
                2 | 3 => k.clients[id].stalled ^= true,
                _ => k.chatter(id),
            }
        }
        for _ in 0..k.rng.below(4) {
            k.step();
        }
    }

    // le noyau se calme, les clients relisent : tout le monde doit être servi
    k.calm = true;
    for c in &mut k.clients {
        c.stalled = false;
    }
    k.settle();
    // les `BLPOP 0` restants : leurs clients partent, un par un
    while k.poppers_waiting() {
        let id = (0..k.clients.len()).find(|&i| k.alive(i) && k.clients[i].kind == Kind::Popper);
        let Some(id) = id else {
            // Bloqué et suspendu par le budget d'entrée : son recv n'est plus armé, le
            // départ du client reste invisible jusqu'à ce qu'il soit servi.
            assert!(!tight, "inscription sans client : {:?}", k.core.blocked_sizes());
            let p = k.open(Kind::Pusher);
            k.settle();
            if !k.alive(p) {
                return;
            }
            for q in 0..QUEUES {
                k.next_elem += 1;
                k.write(p, format!("LPUSH q{q} e{}\r\n", k.next_elem).as_bytes());
            }
            k.settle();
            k.clients[p].eof = true;
            k.settle();
            continue;
        };
        k.clients[id].eof = true;
        k.clients[id].inbound.clear();
        k.settle();
    }
    for id in 0..k.clients.len() {
        k.check_client(id, tight);
    }

    // éléments : jamais deux fois ; perdus seulement avec un client coupé
    let mut seen = HashSet::new();
    for c in k.clients.iter().filter(|c| c.kind == Kind::Popper) {
        for l in String::from_utf8_lossy(&c.received).split_inclusive("\r\n") {
            if let Some(e) = l.strip_prefix('e').and_then(|e| e.strip_suffix("\r\n")) {
                assert!(seen.insert(e.to_string()), "élément e{e} servi deux fois");
            }
        }
    }
    let cut = |c: &Client| c.reset || c.eof || c.closed || c.refused;
    if !k.clients.iter().any(|c| matches!(c.kind, Kind::Popper | Kind::Pusher) && cut(c)) {
        let reader = k.open(Kind::Pusher);
        k.settle();
        if k.alive(reader) {
            let q: String = (0..QUEUES).map(|q| format!("LRANGE q{q} 0 -1\r\n")).collect();
            k.write(reader, q.as_bytes());
            k.settle();
            let got = String::from_utf8_lossy(&k.clients[reader].received).into_owned();
            for e in got.split("\r\n").filter_map(|l| l.strip_prefix('e')) {
                assert!(seen.insert(e.to_string()), "élément e{e} servi et gardé");
            }
            if k.alive(reader) {
                assert_eq!(seen.len() as u64, k.next_elem, "éléments perdus");
            }
        }
    }

    // vivacité : chaque client encore là répond
    for id in 0..k.clients.len() {
        if k.alive(id) {
            assert!(k.clients[id].accepted, "client {id} jamais accepté");
            k.clients[id].received.clear();
            k.write(id, b"PING\r\n");
        }
    }
    k.settle();
    for id in 0..k.clients.len() {
        if k.alive(id) {
            let got = &k.clients[id].received;
            assert!(
                got == b"+PONG\r\n" || got == b"*2\r\n$4\r\npong\r\n$0\r\n\r\n",
                "client {id} sourd : {:?}",
                String::from_utf8_lossy(got)
            );
        }
    }

    // tous partent : tout est rendu, et le serveur accepte encore
    for c in &mut k.clients {
        c.eof = true;
    }
    k.settle();
    assert_eq!(k.core.open_conns(), 0, "connexions gardées");
    assert_eq!(k.core.blocked_sizes(), (0, 0));
    assert_eq!(k.ring.len(), k.core.config().bufs as usize, "tampons perdus");
    let last = k.open(Kind::Plain);
    k.write(last, b"PING\r\n");
    k.settle();
    assert_eq!(k.clients[last].received, b"+PONG\r\n");
}

#[test]
fn hostile_kernel() {
    let var = |n: &str| std::env::var(n).ok().and_then(|v| v.parse::<u64>().ok());
    let (from, seeds) = (var("CHAOS_FROM").unwrap_or(1), var("CHAOS_SEEDS").unwrap_or(150));
    for seed in from..from + seeds {
        if let Err(e) = std::panic::catch_unwind(|| run(seed)) {
            eprintln!("graine {seed}");
            std::panic::resume_unwind(e);
        }
    }
}
