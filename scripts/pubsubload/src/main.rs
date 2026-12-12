//! Charge Pub/Sub RESP2, sans dépendance : éditeurs pipelinés, abonnés (canaux et
//! motifs), motifs leurres qui ne correspondent jamais, abonnés lents qui ne lisent
//! pas, churn SUBSCRIBE/UNSUBSCRIBE. Mesure de bout en bout : chaque message porte
//! son instant d'envoi (8 premiers octets), l'abonné calcule la latence à la lecture.
//!
//!   pubsubload --port 6379 --subs 1000 --channels 1 --pubs 8 --pipeline 16 --time 5
//!
//! Options (défaut) :
//!   --host (127.0.0.1) --port (6379) --time s (5) --size o (128)
//!   --pubs connexions éditrices (8) --pipeline (16) --rate msg/s total (0 = au plus vite)
//!   --channels canaux publiés ch:0.. (10) --subs connexions abonnées (10)
//!   --chans-per-sub (1) : l'abonné i prend ch:(i·k + j) mod C
//!   --psubs connexions en PSUBSCRIBE ch:* (0)
//!   --decoys motifs leurres (0) --decoy-kind prefix|star|other (prefix)
//!     prefix ch:N:evt:*  star *:N:evt  other user:N:*  ; --decoys-per-conn (1000)
//!   --slow abonnés (pris parmi --subs) qui ne lisent plus après l'abonnement (0)
//!   --churn connexions qui enchaînent SUBSCRIBE/UNSUBSCRIBE sur des canaux non publiés (0)
//!   --sub-threads (4) --prefix des canaux (ch) : charges simultanées distinctes
//!
//! Sortie : une ligne `clé=valeur` (lue par scripts/bench_pubsub_stress.sh).
//! `expected` = livraisons dues aux abonnés rapides (comptées par canal côté éditeur),
//! `lost` = expected − delivered après vidange ; `dropped_*` = connexions fermées par
//! le serveur.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

static BASE: OnceLock<Instant> = OnceLock::new();
fn now_ns() -> u64 {
    BASE.get().unwrap().elapsed().as_nanos() as u64
}

#[derive(Clone)]
struct Cfg {
    host: String,
    port: u16,
    time: f64,
    size: usize,
    pubs: usize,
    pipeline: usize,
    rate: f64,
    channels: usize,
    subs: usize,
    chans_per_sub: usize,
    psubs: usize,
    decoys: usize,
    decoy_kind: String,
    decoys_per_conn: usize,
    slow: usize,
    churn: usize,
    sub_threads: usize,
}

/// Préfixe des canaux (`ch` par défaut) : deux charges simultanées sur des canaux
/// distincts (fan-out mélangés).
static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn prefix() -> &'static str {
    PREFIX.get().map_or("ch", |s| s.as_str())
}

fn parse_args() -> Cfg {
    let mut c = Cfg {
        host: "127.0.0.1".into(),
        port: 6379,
        time: 5.0,
        size: 128,
        pubs: 8,
        pipeline: 16,
        rate: 0.0,
        channels: 10,
        subs: 10,
        chans_per_sub: 1,
        psubs: 0,
        decoys: 0,
        decoy_kind: "prefix".into(),
        decoys_per_conn: 1000,
        slow: 0,
        churn: 0,
        sub_threads: 4,
    };
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i + 1 < a.len() {
        let v = &a[i + 1];
        let n = || v.parse::<usize>().unwrap_or_else(|_| panic!("{} : nombre attendu", a[i]));
        match a[i].as_str() {
            "--host" => c.host = v.clone(),
            "--port" => c.port = n() as u16,
            "--time" => c.time = v.parse().unwrap(),
            "--size" => c.size = n().max(8),
            "--pubs" => c.pubs = n(),
            "--pipeline" => c.pipeline = n().max(1),
            "--rate" => c.rate = v.parse().unwrap(),
            "--channels" => c.channels = n().max(1),
            "--subs" => c.subs = n(),
            "--chans-per-sub" => c.chans_per_sub = n().max(1),
            "--psubs" => c.psubs = n(),
            "--decoys" => c.decoys = n(),
            "--decoy-kind" => c.decoy_kind = v.clone(),
            "--prefix" => PREFIX.set(v.clone()).expect("--prefix une seule fois"),
            "--decoys-per-conn" => c.decoys_per_conn = n().max(1),
            "--slow" => c.slow = n(),
            "--churn" => c.churn = n(),
            "--sub-threads" => c.sub_threads = n().max(1),
            o => panic!("option inconnue {o}"),
        }
        i += 2;
    }
    assert!(c.slow <= c.subs, "--slow > --subs");
    c
}

// ─── Histogramme log-linéaire en µs (64 sous-seaux par octave) ──────────────────

const NB: usize = 128 + 40 * 64;
fn bucket(us: u64) -> usize {
    if us < 128 {
        return us as usize;
    }
    let m = 63 - us.leading_zeros() as usize;
    (128 + (m - 7) * 64 + ((us >> (m - 6)) & 63) as usize).min(NB - 1)
}
fn bucket_low(i: usize) -> u64 {
    if i < 128 {
        return i as u64;
    }
    let m = (i - 128) / 64 + 7;
    (1u64 << m) + ((((i - 128) % 64) as u64) << (m - 6))
}
struct Hist(Vec<u64>, u64);
impl Hist {
    fn new() -> Self {
        Hist(vec![0; NB], 0)
    }
    fn add_ns(&mut self, ns: u64) {
        let us = ns / 1000;
        self.0[bucket(us)] += 1;
        self.1 = self.1.max(us);
    }
    fn merge(&mut self, o: &Hist) {
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a += b;
        }
        self.1 = self.1.max(o.1);
    }
    fn pct(&self, p: f64) -> u64 {
        let total: u64 = self.0.iter().sum();
        if total == 0 {
            return 0;
        }
        let target = ((p / 100.0) * total as f64).ceil().max(1.0) as u64;
        let mut acc = 0;
        for (i, &n) in self.0.iter().enumerate() {
            acc += n;
            if acc >= target {
                return bucket_low(i);
            }
        }
        self.1
    }
}

// ─── RESP ───────────────────────────────────────────────────────────────────────

fn cmd(out: &mut Vec<u8>, args: &[&[u8]]) {
    let _ = write!(out, "*{}\r\n", args.len());
    for a in args {
        let _ = write!(out, "${}\r\n", a.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
}

enum El {
    Bulk(usize, usize),
    Int(i64),
    Err(usize, usize),
    Nil,
}

fn line(buf: &[u8], at: usize) -> Option<(usize, usize)> {
    let i = buf.get(at..)?.iter().position(|&c| c == b'\r')?;
    let e = at + i;
    (buf.len() >= e + 2).then_some((e, e + 2))
}
fn int(b: &[u8]) -> i64 {
    std::str::from_utf8(b).ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("entier RESP : {:?}", String::from_utf8_lossy(b)))
}
fn parse_el(buf: &[u8], p: usize, els: &mut Vec<El>) -> Option<usize> {
    match *buf.get(p)? {
        b'$' => {
            let (e, q) = line(buf, p + 1)?;
            let n = int(&buf[p + 1..e]);
            if n < 0 {
                els.push(El::Nil);
                return Some(q);
            }
            let n = n as usize;
            if buf.len() < q + n + 2 {
                return None;
            }
            els.push(El::Bulk(q, q + n));
            Some(q + n + 2)
        }
        b':' => {
            let (e, q) = line(buf, p + 1)?;
            els.push(El::Int(int(&buf[p + 1..e])));
            Some(q)
        }
        b'+' => {
            let (e, q) = line(buf, p + 1)?;
            els.push(El::Bulk(p + 1, e));
            Some(q)
        }
        b'-' => {
            let (e, q) = line(buf, p + 1)?;
            els.push(El::Err(p + 1, e));
            Some(q)
        }
        b'*' => {
            let (e, mut q) = line(buf, p + 1)?;
            for _ in 0..int(&buf[p + 1..e]).max(0) {
                q = parse_el(buf, q, els)?;
            }
            Some(q)
        }
        c => panic!("RESP inattendu : octet {c:#x}"),
    }
}
/// Une trame complète en tête de `buf` : ses éléments (aplatis) dans `els`, rend sa longueur.
fn parse_frame(buf: &[u8], els: &mut Vec<El>) -> Option<usize> {
    els.clear();
    parse_el(buf, 0, els)
}

fn connect(cfg: &Cfg) -> TcpStream {
    let s = TcpStream::connect((cfg.host.as_str(), cfg.port)).unwrap_or_else(|e| {
        println!("error=connect:{e}");
        std::process::exit(2)
    });
    s.set_nodelay(true).ok();
    s
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

// ─── Plan des connexions abonnées ───────────────────────────────────────────────

#[derive(Clone)]
enum Kind {
    Chans(Vec<u32>),
    PAll,
    Decoy(Vec<String>),
}
#[derive(Clone)]
struct Plan {
    kind: Kind,
    slow: bool,
}

fn plans(cfg: &Cfg) -> Vec<Plan> {
    let mut v = Vec::new();
    for i in 0..cfg.subs {
        let chans = (0..cfg.chans_per_sub).map(|j| ((i * cfg.chans_per_sub + j) % cfg.channels) as u32).collect();
        // les lents sont les derniers : les premiers canaux gardent des abonnés rapides
        v.push(Plan { kind: Kind::Chans(chans), slow: i >= cfg.subs - cfg.slow });
    }
    for _ in 0..cfg.psubs {
        v.push(Plan { kind: Kind::PAll, slow: false });
    }
    let mut d = 0;
    while d < cfg.decoys {
        let n = cfg.decoys_per_conn.min(cfg.decoys - d);
        let pats = (d..d + n)
            .map(|k| match cfg.decoy_kind.as_str() {
                "prefix" => format!("{}:{k}:evt:*", prefix()),
                "star" => format!("*:{k}:evt"),
                "other" => format!("user:{k}:*"),
                o => panic!("--decoy-kind {o} : prefix, star ou other"),
            })
            .collect();
        v.push(Plan { kind: Kind::Decoy(pats), slow: false });
        d += n;
    }
    v
}

fn subscribe_cmd(p: &Plan) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let (verb, args): (&[u8], Vec<Vec<u8>>) = match &p.kind {
        Kind::Chans(c) => (b"SUBSCRIBE", c.iter().map(|c| format!("{}:{c}", prefix()).into_bytes()).collect()),
        Kind::PAll => (b"PSUBSCRIBE", vec![format!("{}:*", prefix()).into_bytes()]),
        Kind::Decoy(p) => (b"PSUBSCRIBE", p.iter().map(|s| s.clone().into_bytes()).collect()),
    };
    let mut all: Vec<&[u8]> = vec![verb];
    all.extend(args.iter().map(|a| a.as_slice()));
    cmd(&mut out, &all);
    (out, args.len())
}

// ─── epoll (libc liée par std) ──────────────────────────────────────────────────

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct EpollEvent {
    events: u32,
    data: u64,
}
unsafe extern "C" {
    fn epoll_create1(flags: i32) -> i32;
    fn epoll_ctl(epfd: i32, op: i32, fd: i32, ev: *mut EpollEvent) -> i32;
    fn epoll_wait(epfd: i32, evs: *mut EpollEvent, max: i32, timeout: i32) -> i32;
}
const EPOLLIN: u32 = 1;
const EPOLL_CTL_ADD: i32 = 1;
const EPOLL_CTL_DEL: i32 = 2;

struct Sub {
    id: usize,
    s: TcpStream,
    buf: Vec<u8>,
    len: usize,
    acks: usize,
    want: usize,
    slow: bool,
    recv: u64,
    gone: bool,
    watched: bool,
}

#[derive(Default)]
struct SubOut {
    recv: Vec<(usize, u64)>,
    dropped_fast: usize,
    dropped_slow: usize,
    slow_bytes: u64,
    errors: Vec<String>,
}

struct Shared {
    acks: AtomicUsize,
    delivered: AtomicU64,
    stop_subs: AtomicBool,
    stop_pubs: AtomicBool,
}

fn sub_thread(cfg: Arc<Cfg>, mine: Vec<(usize, Plan)>, sh: Arc<Shared>) -> (Hist, SubOut) {
    let ep = unsafe { epoll_create1(0o2000000) };
    assert!(ep >= 0);
    let mut conns: Vec<Sub> = Vec::with_capacity(mine.len());
    for (id, p) in &mine {
        let mut s = connect(&cfg);
        let (c, want) = subscribe_cmd(p);
        s.write_all(&c).expect("SUBSCRIBE");
        s.set_nonblocking(true).unwrap();
        conns.push(Sub { id: *id, s, buf: vec![0; 16 << 10], len: 0, acks: 0, want, slow: p.slow, recv: 0, gone: false, watched: true });
    }
    for (i, c) in conns.iter().enumerate() {
        let mut ev = EpollEvent { events: EPOLLIN, data: i as u64 };
        assert_eq!(unsafe { epoll_ctl(ep, EPOLL_CTL_ADD, c.s.as_raw_fd(), &mut ev) }, 0);
    }
    let mut hist = Hist::new();
    let mut out = SubOut::default();
    let mut evs = vec![EpollEvent { events: 0, data: 0 }; 512];
    let mut els = Vec::new();
    while !sh.stop_subs.load(Relaxed) {
        let n = unsafe { epoll_wait(ep, evs.as_mut_ptr(), evs.len() as i32, 20) };
        for k in 0..n.max(0) as usize {
            let i = evs[k].data as usize;
            let c = &mut conns[i];
            let mut got = 0u64;
            loop {
                if c.buf.len() - c.len < 4096 {
                    let l = c.buf.len() * 2;
                    c.buf.resize(l, 0);
                }
                match c.s.read(&mut c.buf[c.len..]) {
                    Ok(0) => {
                        c.gone = true;
                        break;
                    }
                    Ok(r) => c.len += r,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        c.gone = true;
                        break;
                    }
                }
                let now = now_ns();
                let mut p = 0;
                while let Some(q) = parse_frame(&c.buf[p..c.len], &mut els) {
                    let b = &c.buf[p..p + q];
                    let bulk = |e: &El| match *e {
                        El::Bulk(x, y) => &b[x..y],
                        _ => &b[0..0],
                    };
                    match els.first().map(bulk) {
                        Some(b"message") | Some(b"pmessage") => {
                            let pl = bulk(els.last().unwrap());
                            if pl.len() >= 8 {
                                hist.add_ns(now.saturating_sub(u64::from_le_bytes(pl[..8].try_into().unwrap())));
                            }
                            c.recv += 1;
                            got += 1;
                        }
                        Some(b"subscribe") | Some(b"psubscribe") => {
                            c.acks += 1;
                            sh.acks.fetch_add(1, Relaxed);
                        }
                        _ => {
                            if let Some(El::Err(x, y)) = els.first()
                                && out.errors.len() < 3
                            {
                                out.errors.push(String::from_utf8_lossy(&b[*x..*y]).into_owned());
                            }
                        }
                    }
                    p += q;
                }
                c.buf.copy_within(p..c.len, 0);
                c.len -= p;
                // un lent arrête de lire une fois abonné
                if c.slow && c.acks == c.want {
                    break;
                }
            }
            if got > 0 {
                sh.delivered.fetch_add(got, Relaxed);
            }
            if c.watched && (c.gone || (c.slow && c.acks == c.want)) {
                unsafe { epoll_ctl(ep, EPOLL_CTL_DEL, c.s.as_raw_fd(), std::ptr::null_mut()) };
                c.watched = false;
            }
        }
    }
    // Lents : vidés jusqu'à la fin (fermés par le serveur) ou jusqu'à ce que plus rien
    // n'arrive pendant 200 ms (vivants), 4 Gio au plus.
    let mut sink = vec![0u8; 1 << 20];
    for c in conns.iter_mut().filter(|c| c.slow && !c.gone) {
        let mut idle = Instant::now();
        let mut total = 0u64;
        loop {
            match c.s.read(&mut sink) {
                Ok(0) => {
                    c.gone = true;
                    break;
                }
                Ok(r) => {
                    total += r as u64;
                    idle = Instant::now();
                    if total > 4 << 30 {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if idle.elapsed() > Duration::from_millis(200) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => {
                    c.gone = true;
                    break;
                }
            }
        }
        out.slow_bytes += total;
    }
    for c in &conns {
        out.recv.push((c.id, c.recv));
        match (c.gone, c.slow) {
            (true, true) => out.dropped_slow += 1,
            (true, false) => out.dropped_fast += 1,
            _ => {}
        }
    }
    (hist, out)
}

// ─── Éditeurs ───────────────────────────────────────────────────────────────────

struct PubOut {
    published: u64,
    receivers: u64,
    per_chan: Vec<u64>,
    rtt: Hist,
    error: Option<String>,
}

fn read_replies(s: &mut TcpStream, buf: &mut Vec<u8>, len: &mut usize, n: usize, els: &mut Vec<El>) -> Result<(u64, Option<String>), String> {
    let mut sum = 0;
    let mut err = None;
    let mut done = 0;
    while done < n {
        let mut p = 0;
        while done < n
            && let Some(q) = parse_frame(&buf[p..*len], els)
        {
            match els.first() {
                Some(El::Int(v)) => sum += *v as u64,
                Some(El::Err(x, y)) => err = Some(String::from_utf8_lossy(&buf[p + x..p + y]).into_owned()),
                _ => {}
            }
            p += q;
            done += 1;
        }
        buf.copy_within(p..*len, 0);
        *len -= p;
        if done == n {
            break;
        }
        if buf.len() - *len < 4096 {
            let l = buf.len() * 2;
            buf.resize(l, 0);
        }
        match s.read(&mut buf[*len..]) {
            Ok(0) => return Err("fermée par le serveur".into()),
            Ok(r) => *len += r,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok((sum, err))
}

fn publisher(cfg: Arc<Cfg>, id: usize, sh: Arc<Shared>) -> PubOut {
    let mut s = connect(&cfg);
    let mut rng = Rng(id as u64 * 7919 + 1);
    let mut o = PubOut { published: 0, receivers: 0, per_chan: vec![0; cfg.channels], rtt: Hist::new(), error: None };
    let payload = vec![b'x'; cfg.size];
    let names: Vec<Vec<u8>> = (0..cfg.channels).map(|c| format!("{}:{c}", prefix()).into_bytes()).collect();
    let mut out = Vec::with_capacity(cfg.pipeline * (cfg.size + 64));
    let mut inb = vec![0u8; 64 << 10];
    let mut ilen = 0;
    let mut els = Vec::new();
    let mut chosen = Vec::with_capacity(cfg.pipeline);
    let interval = (cfg.rate > 0.0).then(|| Duration::from_secs_f64(cfg.pipeline as f64 * cfg.pubs as f64 / cfg.rate));
    let mut next = Instant::now();
    while !sh.stop_pubs.load(Relaxed) {
        if let Some(iv) = interval {
            let now = Instant::now();
            if now < next {
                std::thread::sleep(next - now);
            }
            next += iv;
        }
        out.clear();
        chosen.clear();
        let t0 = now_ns();
        for _ in 0..cfg.pipeline {
            let c = (rng.next() % cfg.channels as u64) as usize;
            chosen.push(c);
            let _ = write!(out, "*3\r\n$7\r\nPUBLISH\r\n${}\r\n", names[c].len());
            out.extend_from_slice(&names[c]);
            let _ = write!(out, "\r\n${}\r\n", cfg.size);
            out.extend_from_slice(&t0.to_le_bytes());
            out.extend_from_slice(&payload[8..]);
            out.extend_from_slice(b"\r\n");
        }
        if let Err(e) = s.write_all(&out) {
            o.error = Some(e.to_string());
            break;
        }
        match read_replies(&mut s, &mut inb, &mut ilen, cfg.pipeline, &mut els) {
            Ok((sum, err)) => {
                o.receivers += sum;
                if err.is_some() && o.error.is_none() {
                    o.error = err;
                }
            }
            Err(e) => {
                o.error = Some(e);
                break;
            }
        }
        o.rtt.add_ns(now_ns() - t0);
        for &c in &chosen {
            o.per_chan[c] += 1;
        }
        o.published += cfg.pipeline as u64;
    }
    o
}

fn churner(cfg: Arc<Cfg>, id: usize, sh: Arc<Shared>) -> (u64, Option<String>) {
    let mut s = connect(&cfg);
    let mut rng = Rng(id as u64 * 104729 + 3);
    let (mut buf, mut len, mut els, mut out) = (vec![0u8; 64 << 10], 0, Vec::new(), Vec::new());
    let mut ops = 0;
    while !sh.stop_pubs.load(Relaxed) {
        out.clear();
        for _ in 0..16 {
            // canaux jamais publiés : la structure bouge, aucun message à lire
            let ch = format!("{}:{}", prefix(), cfg.channels as u64 + rng.next() % 100_000);
            cmd(&mut out, &[b"SUBSCRIBE", ch.as_bytes()]);
            cmd(&mut out, &[b"UNSUBSCRIBE", ch.as_bytes()]);
        }
        if let Err(e) = s.write_all(&out) {
            return (ops, Some(e.to_string()));
        }
        if let Err(e) = read_replies(&mut s, &mut buf, &mut len, 32, &mut els) {
            return (ops, Some(e));
        }
        ops += 32;
    }
    (ops, None)
}

fn main() {
    BASE.get_or_init(Instant::now);
    let cfg = Arc::new(parse_args());
    let plan = plans(&cfg);
    let want_acks: usize = plan.iter().map(|p| subscribe_cmd(p).1).sum();
    let sh = Arc::new(Shared {
        acks: AtomicUsize::new(0),
        delivered: AtomicU64::new(0),
        stop_subs: AtomicBool::new(false),
        stop_pubs: AtomicBool::new(false),
    });
    let mut parts: Vec<Vec<(usize, Plan)>> = vec![Vec::new(); cfg.sub_threads];
    for (i, p) in plan.iter().enumerate() {
        parts[i % cfg.sub_threads].push((i, p.clone()));
    }
    let t_setup = Instant::now();
    let subs: Vec<_> = parts
        .into_iter()
        .map(|m| {
            let (cfg, sh) = (cfg.clone(), sh.clone());
            std::thread::spawn(move || sub_thread(cfg, m, sh))
        })
        .collect();
    while sh.acks.load(Relaxed) < want_acks {
        if t_setup.elapsed() > Duration::from_secs(120) {
            println!("error=abonnements:{}/{}", sh.acks.load(Relaxed), want_acks);
            std::process::exit(2);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let setup_ms = t_setup.elapsed().as_millis();

    let t0 = Instant::now();
    let pubs: Vec<_> = (0..cfg.pubs)
        .map(|i| {
            let (cfg, sh) = (cfg.clone(), sh.clone());
            std::thread::spawn(move || publisher(cfg, i, sh))
        })
        .collect();
    let churns: Vec<_> = (0..cfg.churn)
        .map(|i| {
            let (cfg, sh) = (cfg.clone(), sh.clone());
            std::thread::spawn(move || churner(cfg, i, sh))
        })
        .collect();
    std::thread::sleep(Duration::from_secs_f64(cfg.time));
    sh.stop_pubs.store(true, Relaxed);
    let pub_out: Vec<PubOut> = pubs.into_iter().map(|h| h.join().unwrap()).collect();
    let elapsed = t0.elapsed().as_secs_f64();
    let churn_out: Vec<(u64, Option<String>)> = churns.into_iter().map(|h| h.join().unwrap()).collect();

    let mut per_chan = vec![0u64; cfg.channels];
    let (mut published, mut receivers, mut rtt) = (0u64, 0u64, Hist::new());
    let mut errors: Vec<String> = Vec::new();
    for p in &pub_out {
        published += p.published;
        receivers += p.receivers;
        rtt.merge(&p.rtt);
        for (a, b) in per_chan.iter_mut().zip(&p.per_chan) {
            *a += b;
        }
        errors.extend(p.error.iter().map(|e| format!("pub:{e}")));
    }
    errors.extend(churn_out.iter().filter_map(|c| c.1.as_ref().map(|e| format!("churn:{e}"))));
    let expected_of = |p: &Plan| -> u64 {
        match &p.kind {
            Kind::Chans(c) => c.iter().map(|&c| per_chan[c as usize]).sum(),
            Kind::PAll => published,
            Kind::Decoy(_) => 0,
        }
    };
    let expected: u64 = plan.iter().filter(|p| !p.slow).map(expected_of).sum();
    // vidange : jusqu'à tout reçu, ou 1 s sans progrès, 10 s au plus
    let t_drain = Instant::now();
    let (mut last, mut last_t) = (sh.delivered.load(Relaxed), Instant::now());
    loop {
        let d = sh.delivered.load(Relaxed);
        if d >= expected || last_t.elapsed() > Duration::from_secs(1) || t_drain.elapsed() > Duration::from_secs(10) {
            break;
        }
        if d != last {
            (last, last_t) = (d, Instant::now());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let drain_ms = t_drain.elapsed().as_millis();
    sh.stop_subs.store(true, Relaxed);
    let (mut lat, mut so) = (Hist::new(), SubOut::default());
    for h in subs {
        let (hh, o) = h.join().unwrap();
        lat.merge(&hh);
        so.recv.extend(o.recv);
        so.dropped_fast += o.dropped_fast;
        so.dropped_slow += o.dropped_slow;
        so.slow_bytes += o.slow_bytes;
        errors.extend(o.errors.into_iter().map(|e| format!("sub:{e}")));
    }
    // delivered et lost des seuls rapides (les lents ne lisent pas pendant la mesure)
    let delivered: u64 = so.recv.iter().filter(|(id, _)| !plan[*id].slow).map(|(_, r)| r).sum();
    let churn_ops: u64 = churn_out.iter().map(|c| c.0).sum();
    errors.sort();
    errors.dedup();
    println!(
        "published={published} pub_rate={:.0} receivers={receivers} expected={expected} delivered={delivered} \
         deliv_rate={:.0} lost={} lat_p50_us={} lat_p99_us={} lat_p999_us={} lat_max_us={} \
         rtt_p50_us={} rtt_p99_us={} dropped_fast={} dropped_slow={}/{} slow_mb={} churn_rate={:.0} \
         setup_ms={setup_ms} drain_ms={drain_ms} errors={}",
        published as f64 / elapsed,
        delivered as f64 / elapsed,
        expected.saturating_sub(delivered),
        lat.pct(50.0),
        lat.pct(99.0),
        lat.pct(99.9),
        lat.1,
        rtt.pct(50.0),
        rtt.pct(99.0),
        so.dropped_fast,
        so.dropped_slow,
        cfg.slow,
        so.slow_bytes >> 20,
        churn_ops as f64 / elapsed,
        if errors.is_empty() { "none".to_string() } else { errors.join("|").replace(' ', "_") },
    );
}
