//! Débit du thread métier seul, sur un faux noyau instantané : sans TCP, sans
//! syscall, sans io_uring. Les clients répondent aussitôt (RTT nul) : le cœur a
//! toujours du travail, la mesure est son plafond. Tests ignorés par défaut
//! (lancés seulement avec `--ignored`).
//!
//! Deux chronos : le temps passé dans le cœur (exactement les appels d'un tour
//! de `Server::run`) et le temps du faux noyau (génération des requêtes, copie
//! dans les tampons, lecture des réponses). Débit « cœur » = commandes / temps
//! du cœur.
//!
//! - `memtier_core` : scénario de base de memtier (SET:GET 1:10, clés
//!   `memtier-<n>` uniformes, valeurs de 32 o, 200 clients, pipeline 1) ;
//! - `uuid_core` : pire cas du radix, clés UUIDv4 (entropie maximale dès le
//!   premier octet) chargées jusqu'à ~1 Gio de `used_memory`, puis accès
//!   aléatoires (GET seuls, puis SET:GET 1:10 sur des clés existantes).
//!
//! ```text
//! cargo test --release -p radixox --lib memtier_core -- --ignored --nocapture
//! cargo test --release -p radixox --lib uuid_core -- --ignored --nocapture
//! # communs : BENCH_SECS=5 BENCH_CLIENTS=200 BENCH_PIPELINE=1 BENCH_DATA=32
//! # memtier : BENCH_KEYS=1000000 BENCH_RATIO=1:10 BENCH_PRELOAD=0
//! # uuid    : BENCH_LOAD_MB=1024 BENCH_RATIO=1:10 (phase mixte)
//! #           BENCH_UUID_ENC=hex|b64|raw (36, 22 ou 16 o) BENCH_UUID_KEYS=0 (0 : jusqu'à LOAD_MB)
//! ```
//!
//! `BENCH_CENSUS=0` : sans le recensement des formes de nœud après le chargement.
//! Profil d'une phase : `BENCH_PERF_CTL=<fifo>` avec `perf record --control fifo:<fifo> -D -1`.
//!
//! Lancer sous `systemd-run --user --scope -p MemoryMax=…` et `taskset -c <cœur>`.

#[allow(unused_imports)]
use crate::prelude::*;
#[allow(unused_imports)]
use std::{eprintln, format, println};

use std::collections::VecDeque;
use std::time::{Duration, Instant as StdInstant};

use radixox_lib::sys::Instant;

use oxidart::OxidArt;

use super::bufs::Bid;
use super::core::{Completion, Config, Core, ENOBUFS, Op, Slot};

/// Comme `server.rs` : tranches de `run_batch` par tour, au plus.
const MAX_SLICES: u32 = 32;

fn env<T: core::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn ratio() -> (u64, u64) {
    let r: String = env("BENCH_RATIO", String::from("1:10"));
    let (s, g) = r
        .split_once(':')
        .and_then(|(s, g)| Some((s.parse::<u64>().ok()?, g.parse::<u64>().ok()?)))
        .expect("BENCH_RATIO=<set>:<get>");
    assert!(s + g > 0);
    (s, g)
}

/// Finaliseur de splitmix64 : bijectif sur u64.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// splitmix64 : assez bon pour tirer des clés, sans dépendance.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix(self.0)
    }

    fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.next()) * u128::from(n)) >> 64) as u64
    }
}

// ---------------------------------------------------------------------------
// Génération des requêtes (côté faux noyau, hors du temps du cœur)

fn push_dec(b: &mut Vec<u8>, mut n: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    b.extend_from_slice(&tmp[i..]);
}

fn push_bulk(b: &mut Vec<u8>, s: &[u8]) {
    b.push(b'$');
    push_dec(b, s.len() as u64);
    b.extend_from_slice(b"\r\n");
    b.extend_from_slice(s);
    b.extend_from_slice(b"\r\n");
}

fn push_cmd(b: &mut Vec<u8>, set: bool, key: &[u8], value: &[u8]) {
    if set {
        b.extend_from_slice(b"*3\r\n$3\r\nSET\r\n");
        push_bulk(b, key);
        push_bulk(b, value);
    } else {
        b.extend_from_slice(b"*2\r\n$3\r\nGET\r\n");
        push_bulk(b, key);
    }
}

/// Commande RESP quelconque.
fn push_args(b: &mut Vec<u8>, args: &[&[u8]]) {
    b.push(b'*');
    push_dec(b, args.len() as u64);
    b.extend_from_slice(b"\r\n");
    for a in args {
        push_bulk(b, a);
    }
}

/// `<prefix><n>` en décimal dans `out`.
fn num_key<'a>(prefix: &[u8], n: u64, out: &'a mut [u8; 32]) -> &'a [u8] {
    out[..prefix.len()].copy_from_slice(prefix);
    let mut v = Vec::new();
    push_dec(&mut v, n);
    out[prefix.len()..prefix.len() + v.len()].copy_from_slice(&v);
    &out[..prefix.len() + v.len()]
}

/// Opération de la phase ZSet.
#[derive(Clone, Copy, Debug)]
enum ZOp {
    /// ZADD d'un membre existant, nouveau score (déplacement dans l'ordre).
    Add,
    Score,
    Rank,
    /// ZRANGE key a a+RANGE-1 WITHSCORES.
    Range,
}

/// `memtier-<n>`, comme le `--key-prefix` par défaut de memtier.
fn memtier_key(n: u64, out: &mut [u8; 32]) -> &[u8] {
    let p = b"memtier-";
    out[..p.len()].copy_from_slice(p);
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    let mut n = n;
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let len = tmp.len() - i;
    out[p.len()..p.len() + len].copy_from_slice(&tmp[i..]);
    &out[..p.len() + len]
}

/// Encodage des UUID (`BENCH_UUID_ENC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Enc {
    /// Texte canonique, 36 o : `xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx` (16 valeurs par octet).
    Hex,
    /// base64 URL sans remplissage, 22 o (64 valeurs par octet).
    B64,
    /// Les 16 octets bruts (256 valeurs par octet : fan-out maximal).
    Raw,
}

impl Enc {
    fn from_env() -> Self {
        match env("BENCH_UUID_ENC", String::from("hex")).as_str() {
            "hex" => Enc::Hex,
            "b64" | "base64" => Enc::B64,
            "raw" | "bin" | "256" => Enc::Raw,
            e => panic!("BENCH_UUID_ENC={e} : hex, b64 ou raw"),
        }
    }
}

/// UUIDv4 déterminé par `i` : on retrouve la clé d'un index sans la stocker.
/// 122 bits pseudo-aléatoires, version 4 et variante RFC 4122.
fn uuid_key(i: u64, enc: Enc, out: &mut [u8; 36]) -> &[u8] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hi = (mix(i ^ 0x5555_AAAA_0F0F_F0F0) & !0xF000) | 0x4000;
    let lo = (mix(i.wrapping_add(0x1234_5678_9ABC_DEF1)) & !(0b11 << 62)) | (0b10 << 62);
    let v = (u128::from(hi) << 64) | u128::from(lo);
    match enc {
        Enc::Hex => {
            let mut nib = 32;
            for (j, c) in out.iter_mut().enumerate() {
                if matches!(j, 8 | 13 | 18 | 23) {
                    *c = b'-';
                } else {
                    nib -= 1;
                    *c = HEX[((v >> (nib * 4)) & 0xF) as usize];
                }
            }
            &out[..]
        }
        Enc::B64 => {
            // 128 bits = 21 × 6 + 2 : 22 caractères, le dernier porte 2 bits.
            for (j, c) in out[..22].iter_mut().enumerate() {
                let shift = 128i32 - 6 * (j as i32 + 1);
                let d = if shift >= 0 { (v >> shift) & 0x3F } else { (v << -shift) & 0x3F };
                *c = B64[d as usize];
            }
            &out[..22]
        }
        Enc::Raw => {
            out[..16].copy_from_slice(&v.to_be_bytes());
            &out[..16]
        }
    }
}

/// Ce que les clients envoient.
enum Workload {
    /// SET:GET aléatoires sur `memtier-0..keys`.
    Memtier { keys: u64, set_w: u64, get_w: u64, rng: Rng },
    /// SET de `memtier-0..keys`, dans l'ordre.
    MemtierFill { next: u64, keys: u64 },
    /// SET de `uuid(0), uuid(1)…` jusqu'à `stop`.
    UuidLoad { next: u64, enc: Enc },
    /// SET:GET aléatoires sur `uuid(0..n)` (clés existantes).
    UuidRandom { n: u64, set_w: u64, get_w: u64, rng: Rng, enc: Enc },
    /// ZADD `z:<k>` score `m:<i>`, `keys × members` en tout, ZSet remplis de front.
    ZFill { next: u64, keys: u64, members: u64 },
    /// Une opération ZSet sur un ZSet et un membre tirés uniformément.
    Zset { op: ZOp, keys: u64, members: u64, range: u64, rng: Rng },
}

impl Workload {
    /// Ajoute jusqu'à `max` commandes à `b` ; rend leur nombre (0 : fini).
    fn fill(&mut self, b: &mut Vec<u8>, max: usize, value: &[u8]) -> usize {
        let mut kb = [0u8; 32];
        let mut ub = [0u8; 36];
        for k in 0..max {
            match self {
                Workload::Memtier { keys, set_w, get_w, rng } => {
                    let set = rng.below(*set_w + *get_w) < *set_w;
                    let key = memtier_key(rng.below(*keys), &mut kb);
                    push_cmd(b, set, key, value);
                }
                Workload::MemtierFill { next, keys } => {
                    if *next == *keys {
                        return k;
                    }
                    push_cmd(b, true, memtier_key(*next, &mut kb), value);
                    *next += 1;
                }
                Workload::UuidLoad { next, enc } => {
                    push_cmd(b, true, uuid_key(*next, *enc, &mut ub), value);
                    *next += 1;
                }
                Workload::UuidRandom { n, set_w, get_w, rng, enc } => {
                    let set = rng.below(*set_w + *get_w) < *set_w;
                    let key = uuid_key(rng.below(*n), *enc, &mut ub);
                    push_cmd(b, set, key, value);
                }
                Workload::ZFill { next, keys, members } => {
                    if *next == *keys * *members {
                        return k;
                    }
                    let (mut zb, mut mb, mut sb) = ([0u8; 32], [0u8; 32], [0u8; 32]);
                    let z = num_key(b"z:", *next % *keys, &mut zb);
                    let m = num_key(b"m:", *next / *keys, &mut mb);
                    let sc = num_key(b"", mix(*next) % 1_000_000_000, &mut sb);
                    push_args(b, &[b"ZADD", z, sc, m]);
                    *next += 1;
                }
                Workload::Zset { op, keys, members, range, rng } => {
                    let (mut zb, mut mb, mut sb, mut eb) = ([0u8; 32], [0u8; 32], [0u8; 32], [0u8; 32]);
                    let z = num_key(b"z:", rng.below(*keys), &mut zb);
                    match op {
                        ZOp::Add => {
                            let m = num_key(b"m:", rng.below(*members), &mut mb);
                            let sc = num_key(b"", rng.below(1_000_000_000), &mut sb);
                            push_args(b, &[b"ZADD", z, sc, m]);
                        }
                        ZOp::Score => push_args(b, &[b"ZSCORE", z, num_key(b"m:", rng.below(*members), &mut mb)]),
                        ZOp::Rank => push_args(b, &[b"ZRANK", z, num_key(b"m:", rng.below(*members), &mut mb)]),
                        ZOp::Range => {
                            let a = rng.below(members.saturating_sub(*range).max(1));
                            let s = num_key(b"", a, &mut sb);
                            let e = num_key(b"", a + *range - 1, &mut eb);
                            if env("BENCH_ZSCORES", 1u8) != 0 {
                                push_args(b, &[b"ZRANGE", z, s, e, b"WITHSCORES"]);
                            } else {
                                push_args(b, &[b"ZRANGE", z, s, e]);
                            }
                        }
                    }
                }
            }
        }
        max
    }
}

// ---------------------------------------------------------------------------
// Faux noyau

#[derive(Default, Clone)]
struct Peer {
    installed: bool,
    armed: bool,
    /// Requêtes du client ; `inbound[pos..]` pas encore livré au serveur.
    inbound: Vec<u8>,
    pos: usize,
    /// Réponses attendues (pipeline en cours).
    outstanding: u32,
}

#[derive(Default)]
struct Counts {
    cmds: u64,
    replies: u64,
    hits: u64,
    misses: u64,
    oks: u64,
    errors: u64,
}

/// Faux noyau minimal : tout ce que le serveur soumet s'exécute à la fin du
/// tour, les clients renvoient leur pipeline dès qu'ils ont toutes leurs réponses.
struct Bench {
    core: Core,
    ring: VecDeque<Bid>,
    k_off: u32,
    peers: Vec<Peer>,
    fd_slot: Vec<Slot>,
    ops: Vec<Op>,
    completions: Vec<Completion>,
    value: Vec<u8>,
    /// Les clients n'envoient plus rien (fin de phase : on vide).
    stop: bool,
    counts: Counts,
    core_time: Duration,
    kernel_time: Duration,
    turns: u64,
    /// Temps du cœur par tour, en ns (percentiles).
    turn_ns: Vec<u32>,
    pmu: Option<Pmu>,
}

impl Bench {
    fn new(clients: u32, data: usize) -> Self {
        let cfg = Config { max_conn: clients + 16, ..Config::default() };
        let ring = (0..cfg.bufs).collect();
        Self {
            core: Core::new(cfg, OxidArt::new()),
            ring,
            k_off: 0,
            peers: Vec::new(),
            fd_slot: Vec::new(),
            ops: Vec::new(),
            completions: Vec::new(),
            value: vec![b'x'; data],
            stop: false,
            counts: Counts::default(),
            core_time: Duration::ZERO,
            kernel_time: Duration::ZERO,
            turns: 0,
            turn_ns: Vec::new(),
            pmu: if env("BENCH_PMU", 1u8) != 0 { Pmu::open() } else { None },
        }
    }

    fn peer(&mut self, slot: Slot) -> &mut Peer {
        let i = slot as usize;
        if i >= self.peers.len() {
            self.peers.resize(i + 1, Peer::default());
        }
        &mut self.peers[i]
    }

    /// Un tour du thread métier : les appels de `Server::run`, dans l'ordre.
    fn core_turn(&mut self) {
        let c0 = self.pmu.as_ref().map(Pmu::read);
        let t0 = StdInstant::now();
        let core = &mut self.core;
        core.tick();
        core.set_now(Instant::now());
        for c in self.completions.drain(..) {
            core.complete(c);
        }
        core.fire_timers();
        let mut slices = 0;
        while core.run_batch() && slices < MAX_SLICES {
            core.flush();
            slices += 1;
        }
        if core.has_jobs() {
            core.flush();
            core.run_jobs();
        }
        core.flush();
        // Pas de travail de fond : le noyau a toujours une requête qui attend
        // (`work_waiting`), comme sous saturation.
        core.end_turn();
        core.take_ops(&mut self.ops);
        let dt = t0.elapsed();
        if let (Some(pmu), Some(c0)) = (self.pmu.as_mut(), c0) {
            let c1 = pmu.read();
            pmu.add(&c0, &c1);
        }
        self.core_time += dt;
        self.turns += 1;
        self.turn_ns.push(dt.as_nanos().min(u32::MAX as u128) as u32);
    }

    /// Le noyau exécute les opérations du tour.
    fn apply_ops(&mut self) {
        let mut ops = core::mem::take(&mut self.ops);
        for &op in &ops {
            match op {
                Op::AcceptMulti | Op::AcceptOne | Op::CancelAccept => {}
                Op::Install { slot, fd } => {
                    self.fd_slot[(fd - 100) as usize] = slot;
                    let p = self.peer(slot);
                    p.installed = true;
                    p.armed = true;
                }
                Op::RecvMulti { slot } => self.peer(slot).armed = true,
                Op::ProvideBuf { bid } => self.ring.push_back(bid),
                Op::Send { slot } | Op::SendMsg { slot } => {
                    let gathered;
                    let bytes = if matches!(op, Op::SendMsg { .. }) {
                        gathered = self
                            .core
                            .pending_iov(slot)
                            .iter()
                            // SAFETY: segments tenus par le cœur jusqu'au CQE.
                            .flat_map(|e| unsafe { core::slice::from_raw_parts(e.base as *const u8, e.len) })
                            .copied()
                            .collect::<Vec<u8>>();
                        &gathered[..]
                    } else {
                        self.core.pending_send(slot)
                    };
                    let n = bytes.len();
                    let got = count_replies(bytes, &mut self.counts);
                    let p = &mut self.peers[slot as usize];
                    assert!(got <= p.outstanding, "réponses en trop sur {slot}");
                    p.outstanding -= got;
                    self.completions.push(Completion::Send { slot, res: n as i32 });
                }
                other => panic!("op inattendue dans le bench : {other:?}"),
            }
        }
        ops.clear();
        self.ops = ops;
    }

    /// Chaque client qui a toutes ses réponses envoie ses `pipeline` commandes suivantes.
    fn clients_send(&mut self, w: &mut Workload, pipeline: usize) {
        if self.stop {
            return;
        }
        for p in self.peers.iter_mut().filter(|p| p.installed && p.outstanding == 0) {
            p.inbound.clear();
            p.pos = 0;
            let n = w.fill(&mut p.inbound, pipeline, &self.value);
            if n == 0 {
                self.stop = true;
                return;
            }
            p.outstanding = n as u32;
            self.counts.cmds += n as u64;
        }
    }

    /// Livre les requêtes en attente, morceau par morceau dans le tampon de
    /// tête (mode incrémental), connexions entrelacées.
    fn deliver(&mut self) {
        let size = self.core.config().buf_size;
        for slot in 0..self.peers.len() {
            loop {
                let p = &self.peers[slot];
                if !p.armed || p.pos == p.inbound.len() {
                    break;
                }
                let Some(&bid) = self.ring.front() else {
                    self.peers[slot].armed = false;
                    self.completions.push(Completion::Recv {
                        slot: slot as Slot,
                        res: -ENOBUFS,
                        bid: None,
                        buf_more: false,
                        more: false,
                    });
                    break;
                };
                let n = (p.inbound.len() - p.pos).min((size - self.k_off) as usize);
                self.core.bufs_mut().kernel_write(bid, self.k_off, &p.inbound[p.pos..p.pos + n]);
                self.peers[slot].pos += n;
                self.k_off += n as u32;
                let buf_more = self.k_off < size;
                if !buf_more {
                    self.ring.pop_front();
                    self.k_off = 0;
                }
                self.completions.push(Completion::Recv {
                    slot: slot as Slot,
                    res: n as i32,
                    bid: Some(bid),
                    buf_more,
                    more: true,
                });
            }
        }
    }

    fn kernel_turn(&mut self, w: &mut Workload, pipeline: usize) {
        let t0 = StdInstant::now();
        self.apply_ops();
        self.clients_send(w, pipeline);
        self.deliver();
        self.kernel_time += t0.elapsed();
    }

    fn turn(&mut self, w: &mut Workload, pipeline: usize) {
        self.core_turn();
        self.kernel_turn(w, pipeline);
    }

    fn connect_all(&mut self, clients: u32) {
        self.fd_slot = vec![Slot::MAX; clients as usize];
        for i in 0..clients {
            self.completions.push(Completion::Accept { fd: 100 + i as i32, more: true });
        }
        let mut none = Workload::MemtierFill { next: 0, keys: 0 };
        for _ in 0..1000 {
            self.turn(&mut none, 1);
            if self.fd_slot.iter().all(|&s| s != Slot::MAX) && self.core.connections() >= clients as usize {
                self.stop = false;
                self.reset_stats();
                return;
            }
        }
        panic!("connexions pas toutes installées");
    }

    fn in_flight(&self) -> bool {
        self.peers.iter().any(|p| p.outstanding > 0)
    }

    /// Fin de phase : plus de nouvelles commandes, les réponses en cours arrivent.
    fn drain(&mut self, w: &mut Workload, pipeline: usize) {
        self.stop = true;
        let sent = self.counts.cmds;
        while self.in_flight() {
            self.turn(w, pipeline);
        }
        assert_eq!(self.counts.cmds, sent);
        self.stop = false;
    }

    /// Phase de durée fixe.
    fn run_for(&mut self, w: &mut Workload, pipeline: usize, secs: f64) -> Duration {
        let start = StdInstant::now();
        let budget = Duration::from_secs_f64(secs);
        while start.elapsed() < budget {
            self.turn(w, pipeline);
        }
        self.drain(w, pipeline);
        start.elapsed()
    }

    fn reset_stats(&mut self) {
        self.counts = Counts::default();
        self.core_time = Duration::ZERO;
        self.kernel_time = Duration::ZERO;
        self.turns = 0;
        self.turn_ns.clear();
        if let Some(p) = self.pmu.as_mut() {
            p.acc = [0; PMU_EVENTS.len()];
        }
    }

    /// Résultats de la phase, puis remise à zéro des compteurs.
    fn report(&mut self, title: &str, wall: Duration) {
        let c = &self.counts;
        assert_eq!(c.replies, c.cmds, "une réponse par commande");
        assert_eq!(c.errors, 0, "aucune erreur");
        let core_s = self.core_time.as_secs_f64();
        let kern_s = self.kernel_time.as_secs_f64();
        let wall_s = wall.as_secs_f64();
        let mut t = core::mem::take(&mut self.turn_ns);
        t.sort_unstable();
        println!("\n{title}");
        println!(
            "  commandes        {} (SET {}, GET {} : {} touchés, {} ratés)",
            c.cmds,
            c.oks,
            c.hits + c.misses,
            c.hits,
            c.misses
        );
        println!(
            "  temps            mur {wall_s:.3} s = cœur {core_s:.3} s ({:.1} %) + faux noyau {kern_s:.3} s",
            100.0 * core_s / wall_s
        );
        println!(
            "  débit cœur       {:.0} ops/s  ({:.1} ns/commande)",
            c.cmds as f64 / core_s,
            core_s * 1e9 / c.cmds as f64
        );
        println!(
            "  tours            {} ({:.1} commandes/tour) ; µs/tour p50 {:.1}  p99 {:.1}  p99.9 {:.1}  max {:.1}",
            self.turns,
            c.cmds as f64 / self.turns as f64,
            pct(&t, 0.5),
            pct(&t, 0.99),
            pct(&t, 0.999),
            pct(&t, 1.0)
        );
        let cmds = c.cmds;
        if let Some(p) = self.pmu.as_mut() {
            p.report(cmds);
        }
        println!(
            "  mémoire          used_memory {:.1} Mo, RSS {:.1} Mo",
            self.core.used_memory() as f64 / MB,
            rss() as f64 / MB
        );
        self.reset_stats();
    }
}

const MB: f64 = (1u64 << 20) as f64;

// ---------------------------------------------------------------------------
// Compteurs matériels (perf_event_open), espace utilisateur seul, autour du cœur

/// Événements du groupe, dans l'ordre de lecture.
const PMU_EVENTS: [(&str, u32, u64); 5] = [
    ("cycles", 0, 0),           // PERF_COUNT_HW_CPU_CYCLES
    ("instructions", 0, 1),     // PERF_COUNT_HW_INSTRUCTIONS
    ("branch-misses", 0, 5),    // PERF_COUNT_HW_BRANCH_MISSES
    ("L1d-misses", 3, 0x10000), // HW_CACHE : L1D | READ | MISS
    ("cache-misses", 0, 3),     // PERF_COUNT_HW_CACHE_MISSES (dernier niveau)
];

/// Groupe de compteurs lus au début et à la fin de chaque tour du cœur.
/// `None` si le noyau refuse (perf_event_paranoid, machine virtuelle).
struct Pmu {
    leader: i32,
    acc: [u64; PMU_EVENTS.len()],
}

impl Pmu {
    fn open() -> Option<Self> {
        let mut leader = -1;
        for &(_, ty, config) in &PMU_EVENTS {
            // perf_event_attr (taille VER5 = 112 o), champs par position.
            let mut attr = [0u64; 14];
            attr[0] = u64::from(ty) | (112u64 << 32);
            attr[1] = config;
            attr[4] = 8; // read_format = PERF_FORMAT_GROUP
            attr[5] = (1 << 5) | (1 << 6); // exclude_kernel | exclude_hv
            // SAFETY: attr vit pendant l'appel ; pid 0 = ce thread, cpu -1.
            let fd = unsafe { libc::syscall(libc::SYS_perf_event_open, attr.as_ptr(), 0, -1, leader, 0) } as i32;
            if fd < 0 {
                eprintln!("perf_event_open refusé : sans compteurs matériels");
                return None;
            }
            if leader < 0 {
                leader = fd;
            }
        }
        Some(Self { leader, acc: [0; PMU_EVENTS.len()] })
    }

    fn read(&self) -> [u64; PMU_EVENTS.len()] {
        let mut buf = [0u64; 1 + PMU_EVENTS.len()];
        // SAFETY: tampon de la taille du groupe.
        let n = unsafe { libc::read(self.leader, buf.as_mut_ptr().cast(), size_of_val(&buf)) };
        assert_eq!(n as usize, size_of_val(&buf), "lecture du groupe perf");
        let mut v = [0; PMU_EVENTS.len()];
        v.copy_from_slice(&buf[1..]);
        v
    }

    fn add(&mut self, a: &[u64; PMU_EVENTS.len()], b: &[u64; PMU_EVENTS.len()]) {
        for i in 0..PMU_EVENTS.len() {
            self.acc[i] += b[i] - a[i];
        }
    }

    fn report(&mut self, cmds: u64) {
        let [cyc, ins, br, l1, llc] = self.acc;
        let per = |x: u64| x as f64 / cmds as f64;
        println!(
            "  cœur, par cmd    {:.0} instr, {:.0} cycles, IPC {:.2} ; br-miss {:.2}, L1d-miss {:.2}, LLC-miss {:.2}",
            per(ins),
            per(cyc),
            ins as f64 / cyc as f64,
            per(br),
            per(l1),
            per(llc)
        );
        self.acc = [0; PMU_EVENTS.len()];
    }
}

fn rss() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * 4096)
}

/// Saute une réponse RESP2 commençant en `i` ; rend la position suivante.
fn skip_reply(b: &[u8], i: usize, c: &mut Counts) -> usize {
    let line_end = i + b[i..].iter().position(|&x| x == b'\n').expect("réponse coupée") + 1;
    let num = || -> i64 { core::str::from_utf8(&b[i + 1..line_end - 2]).unwrap().parse().unwrap() };
    match b[i] {
        b'+' => c.oks += 1,
        b'-' => c.errors += 1,
        b':' => {}
        b'$' => match num() {
            -1 => c.misses += 1,
            len => {
                c.hits += 1;
                return line_end + len as usize + 2;
            }
        },
        b'*' => {
            let mut j = line_end;
            let mut tmp = Counts::default();
            for _ in 0..num().max(0) {
                j = skip_reply(b, j, &mut tmp);
            }
            c.errors += tmp.errors;
            c.hits += 1;
            return j;
        }
        t => panic!("type de réponse inattendu {:?}", t as char),
    }
    line_end
}

/// Compte les réponses complètes de `b` (le send part entier : jamais coupées).
fn count_replies(b: &[u8], c: &mut Counts) -> u32 {
    let mut i = 0;
    let mut n = 0;
    while i < b.len() {
        if b[i] == b'*' {
            i = skip_reply(b, i, c);
            n += 1;
            continue;
        }
        let line_end = i + b[i..].iter().position(|&x| x == b'\n').expect("réponse coupée") + 1;
        match b[i] {
            b'+' => c.oks += 1,
            b'-' => c.errors += 1,
            b':' => {}
            b'$' => {
                let len = &b[i + 1..line_end - 2];
                if len == b"-1" {
                    c.misses += 1;
                } else {
                    let len: usize = core::str::from_utf8(len).unwrap().parse().unwrap();
                    c.hits += 1;
                    i = line_end + len + 2;
                    n += 1;
                    continue;
                }
            }
            t => panic!("type de réponse inattendu {:?}", t as char),
        }
        i = line_end;
        n += 1;
    }
    c.replies += u64::from(n);
    n
}

fn pct(sorted: &[u32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    f64::from(sorted[i]) / 1000.0
}

/// Formes de nœud par étage, et ce que lit un GET uniforme (`OxidArt::form_census`).
fn print_census(art: &OxidArt) {
    use oxidart::census::{ACCESS, FORMS};
    let c = art.form_census();
    println!("\nformes de nœud ({} clés, profondeur moyenne {:.2} nœuds)", c.keys, c.depth_sum as f64 / c.keys as f64);
    println!("  étage  {:>10} {:>10} {:>10} {:>10}   entrées : {} / {} / {} / {}", FORMS[0], FORMS[1], FORMS[2], FORMS[3], ACCESS[0], ACCESS[1], ACCESS[2], ACCESS[3]);
    for (d, (n, e)) in c.nodes.iter().zip(&c.entries).enumerate() {
        println!("  {d:>5}  {:>10} {:>10} {:>10} {:>10}   {} / {} / {} / {}", n[0], n[1], n[2], n[3], e[0], e[1], e[2], e[3]);
    }
    let k = c.keys as f64;
    println!(
        "  par GET : {:.2} {} + {:.2} {} + {:.2} {} + {:.2} {}",
        c.per_key[0] as f64 / k,
        ACCESS[0],
        c.per_key[1] as f64 / k,
        ACCESS[1],
        c.per_key[2] as f64 / k,
        ACCESS[2],
        c.per_key[3] as f64 / k,
        ACCESS[3]
    );
}

/// `BENCH_PERF_CTL=<fifo>` : commande à `perf record/stat --control fifo:<fifo> -D -1`,
/// pour ne profiler qu'une phase (ici les GET aléatoires de `uuid_core`).
fn perf_ctl(cmd: &str) {
    use std::io::Write;
    if let Ok(path) = std::env::var("BENCH_PERF_CTL") {
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).expect("fifo de perf");
        writeln!(f, "{cmd}").expect("écriture dans la fifo de perf");
    }
}

fn debug_warning() {
    if cfg!(debug_assertions) {
        eprintln!("⚠ build debug : lancer avec --release");
    }
}

#[test]
#[ignore = "bench : cargo test --release -p radixox --lib memtier_core -- --ignored --nocapture"]
fn memtier_core() {
    debug_warning();
    let secs: f64 = env("BENCH_SECS", 5.0);
    let clients: u32 = env("BENCH_CLIENTS", 200);
    let pipeline: usize = env("BENCH_PIPELINE", 1);
    let keys: u64 = env("BENCH_KEYS", 1_000_000);
    let data: usize = env("BENCH_DATA", 32);
    let preload: bool = env("BENCH_PRELOAD", 0u8) != 0;
    let (set_w, get_w) = ratio();

    let mut b = Bench::new(clients, data);
    b.connect_all(clients);
    if preload {
        let mut fill = Workload::MemtierFill { next: 0, keys };
        let t = StdInstant::now();
        while !b.stop {
            b.turn(&mut fill, 256);
        }
        b.drain(&mut fill, 256);
        b.report(&format!("préchargement : {keys} clés memtier-<n>, pipeline 256"), t.elapsed());
    }
    let mut w = Workload::Memtier { keys, set_w, get_w, rng: Rng(0x5EED) };
    let wall = b.run_for(&mut w, pipeline, secs);
    b.report(
        &format!(
            "memtier (cœur seul) : {clients} clients, pipeline {pipeline}, SET:GET {set_w}:{get_w}, {keys} clés, {data} o{}",
            if preload { ", préchargé" } else { "" }
        ),
        wall,
    );
}

/// Pire cas du radix : UUIDv4 aléatoires, ~1 Gio chargé, puis accès aléatoires
/// sur tout le jeu (chaque GET touche une clé existante, hors cache).
#[test]
#[ignore = "bench : cargo test --release -p radixox --lib uuid_core -- --ignored --nocapture"]
fn uuid_core() {
    debug_warning();
    let secs: f64 = env("BENCH_SECS", 5.0);
    let clients: u32 = env("BENCH_CLIENTS", 200);
    let pipeline: usize = env("BENCH_PIPELINE", 1);
    let data: usize = env("BENCH_DATA", 32);
    let load_mb: u64 = env("BENCH_LOAD_MB", 1024);
    // Nombre de clés fixe (0 : jusqu'à BENCH_LOAD_MB) : pour comparer les encodages à jeu égal.
    let want_keys: u64 = env("BENCH_UUID_KEYS", 0);
    let enc = Enc::from_env();
    let (set_w, get_w) = ratio();

    let mut b = Bench::new(clients, data);
    b.connect_all(clients);

    // Chargement : SET de uuid(0), uuid(1)… jusqu'à `load_mb` de used_memory
    // ou `want_keys` clés.
    let mut load = Workload::UuidLoad { next: 0, enc };
    let target = load_mb << 20;
    let t = StdInstant::now();
    let mut n = 0;
    let loaded = |b: &Bench, load: &Workload| match (want_keys, load) {
        (0, _) => b.core.used_memory() >= target,
        (k, Workload::UuidLoad { next, .. }) => *next >= k,
        _ => unreachable!(),
    };
    while !loaded(&b, &load) {
        // Contrôle tous les 64 tours : `used_memory` est O(1) mais hors du cœur.
        for _ in 0..64 {
            b.turn(&mut load, pipeline);
            if want_keys > 0 && loaded(&b, &load) {
                break;
            }
        }
        n += 1;
        if n % 2048 == 0 {
            eprintln!("  … {} clés, {:.0} Mo", b.counts.cmds, b.core.used_memory() as f64 / MB);
        }
    }
    b.drain(&mut load, pipeline);
    let Workload::UuidLoad { next: keys, .. } = load else { unreachable!() };
    if env("BENCH_CENSUS", 1u8) != 0 {
        print_census(&b.core.art);
    }
    b.report(&format!("chargement UUIDv4 ({enc:?}) : {keys} clés, {data} o, {clients} clients, pipeline {pipeline}"), t.elapsed());

    let mut gets = Workload::UuidRandom { n: keys, set_w: 0, get_w: 1, rng: Rng(0xA11CE), enc };
    perf_ctl("enable");
    let wall = b.run_for(&mut gets, pipeline, secs);
    perf_ctl("disable");
    assert_eq!(b.counts.misses, 0, "toutes les clés chargées existent");
    b.report(&format!("GET aléatoires sur {keys} UUID (tous existants)"), wall);

    let mut mixed = Workload::UuidRandom { n: keys, set_w, get_w, rng: Rng(0xB0B), enc };
    let wall = b.run_for(&mut mixed, pipeline, secs);
    b.report(&format!("SET:GET {set_w}:{get_w} aléatoires sur {keys} UUID (SET = écrasement)"), wall);
}

/// ZSet : `BENCH_ZKEYS` ZSet de `BENCH_ZMEMBERS` membres (scores entiers aléatoires),
/// puis une phase par opération : ZSCORE, ZRANK, ZADD (nouveau score d'un membre
/// existant), ZRANGE de `BENCH_ZRANGE` éléments WITHSCORES.
#[test]
#[ignore = "bench : cargo test --release -p radixox --lib zset_core -- --ignored --nocapture"]
fn zset_core() {
    debug_warning();
    let secs: f64 = env("BENCH_SECS", 5.0);
    let clients: u32 = env("BENCH_CLIENTS", 200);
    let pipeline: usize = env("BENCH_PIPELINE", 1);
    let keys: u64 = env("BENCH_ZKEYS", 1000);
    let members: u64 = env("BENCH_ZMEMBERS", 1000);
    let range: u64 = env("BENCH_ZRANGE", 10);

    let mut b = Bench::new(clients, 0);
    b.connect_all(clients);
    let mut fill = Workload::ZFill { next: 0, keys, members };
    let t = StdInstant::now();
    while !b.stop {
        b.turn(&mut fill, pipeline.max(16));
    }
    b.drain(&mut fill, pipeline.max(16));
    b.report(&format!("chargement ZADD : {keys} ZSet × {members} membres, pipeline {}", pipeline.max(16)), t.elapsed());

    // BENCH_ZOPS=score,rank,add,range : phases à lancer (toutes par défaut)
    let only: String = env("BENCH_ZOPS", String::from("score,rank,add,range"));
    for (i, op) in [ZOp::Score, ZOp::Rank, ZOp::Add, ZOp::Range].into_iter().enumerate() {
        if !only.split(',').any(|o| o.eq_ignore_ascii_case(&format!("{op:?}"))) {
            continue;
        }
        perf_ctl("enable");
        let mut w = Workload::Zset { op, keys, members, range, rng: Rng(0x2E7 + i as u64) };
        let wall = b.run_for(&mut w, pipeline, secs);
        perf_ctl("disable");
        let what = if matches!(op, ZOp::Range) { format!("ZRANGE {range} WITHSCORES") } else { format!("{op:?}") };
        b.report(&format!("{what} : {clients} clients, pipeline {pipeline}"), wall);
    }
}
