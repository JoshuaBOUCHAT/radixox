//! Le worker réseau contre de vraies sockets TCP, sans le serveur : le test joue le métier.

use core::time::Duration;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::IntoRawFd;
use std::{boxed::Box, vec, vec::Vec};
use std::time::Instant;

use rustix::io::Errno;

use super::bell::Sleeper;
use super::net::{Engine, Order, Pool, Sizes};
use crate::ring::{Builder, Ring, WaitArgs, enter};
use crate::uring::{Bid, Completion, ECANCELED, Slot};

const BELL: u64 = 1;
const BUF: usize = 4096;
/// Un réveil perdu se voit : rien ne doit attendre aussi longtemps.
const LOST: Duration = Duration::from_secs(5);

/// Files et tampons au plus juste : pleins et vides sans arrêt.
const TIGHT: Sizes = Sizes { orders: 4, done: 4, sq: 4, cq: 8, slots: 64, bufs: 2 };
const ROOMY: Sizes = Sizes { orders: 1024, done: 1024, sq: 256, cq: 1024, slots: 64, bufs: 16 };

#[derive(Default)]
struct Conn {
    worker: usize,
    /// Octets à renvoyer, et l'envoi en vol : intact jusqu'à sa complétion.
    out: Vec<u8>,
    sending: Box<[u8]>,
    sent: usize,
    in_flight: bool,
    recv_armed: bool,
    eof: bool,
}

/// Le métier du test : renvoie ce qu'il reçoit.
struct Rig {
    // avant les tampons : attend les threads
    pool: Pool,
    ring: Ring,
    sleeper: Sleeper<'static>,
    bufs: Vec<Box<[u8]>>,
    heads: Vec<usize>,
    per_worker: Bid,
    conns: Vec<Option<Conn>>,
    listener: TcpListener,
    seen: VecDeque<Completion>,
    /// Tampons que le noyau n'a pas finis, par worker, et fois où il n'en restait pas.
    left: Vec<Bid>,
    starvations: u64,
}

impl Rig {
    fn new(engine: Engine, workers: usize, sizes: Sizes) -> Self {
        crate::tsc::init();
        let mut pool = Pool::start(workers, sizes, engine).unwrap();
        let mut bufs: Vec<Box<[u8]>> = (0..workers * sizes.bufs as usize).map(|_| vec![0; BUF].into_boxed_slice()).collect();
        for (i, b) in bufs.iter_mut().enumerate() {
            pool.provide(i / sizes.bufs as usize, i as Bid, b.as_mut_ptr(), BUF as u32);
        }
        Self {
            pool,
            ring: Builder::new().single_issuer().defer_taskrun().taskrun_flag().build(8).unwrap(),
            sleeper: Pool::sleeper(BELL),
            heads: vec![0; bufs.len()],
            bufs,
            per_worker: sizes.bufs,
            conns: (0..sizes.slots).map(|_| None).collect(),
            listener: TcpListener::bind("127.0.0.1:0").unwrap(),
            seen: VecDeque::new(),
            left: vec![sizes.bufs; workers],
            starvations: 0,
        }
    }

    /// Nouveau client, installé dans `slot` du worker `worker`.
    fn open(&mut self, slot: Slot, worker: usize) -> TcpStream {
        let client = TcpStream::connect(self.listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(LOST)).unwrap();
        let fd = self.listener.accept().unwrap().0.into_raw_fd();
        self.conns[slot as usize] = Some(Conn { worker, recv_armed: true, ..Conn::default() });
        self.pool.order(worker, Order::Open { slot, fd }).unwrap();
        client
    }

    /// Montre les ordres et réveille.
    fn kick(&mut self) {
        self.pool.flush(Some(&mut self.ring));
        if self.ring.needs_enter() {
            self.ring.submit().unwrap();
        }
    }

    /// Un tour : montre les ordres, dort s'il n'y a rien, rend la prochaine complétion.
    fn next(&mut self) -> Completion {
        let start = Instant::now();
        loop {
            self.kick();
            while let Some(c) = self.ring.next_cqe() {
                assert_eq!(c.user_data, BELL, "réveil en échec : {c:?}");
                self.sleeper.rang();
            }
            let seen = &mut self.seen;
            let (left, per_worker, starvations) = (&mut self.left, self.per_worker, &mut self.starvations);
            self.pool
                .poll(|c| {
                    if let Completion::Recv { bid: Some(bid), buf_more: false, res: 1.., .. } = c {
                        let left = &mut left[(bid / per_worker) as usize];
                        *left -= 1;
                        *starvations += (*left == 0) as u64;
                    }
                    seen.push_back(c)
                })
                .unwrap();
            if let Some(c) = self.seen.pop_front() {
                return c;
            }
            assert!(start.elapsed() < LOST, "plus rien n'arrive");
            let pool = &mut self.pool;
            let wait = |r: &Ring| r.enter(r.sq_len() as u32, 1, enter::GETEVENTS | enter::EXT_ARG, &mut WaitArgs::new(LOST, 0));
            match self.sleeper.sleep(&mut self.ring, || !pool.has_work(), wait) {
                Ok(()) | Err(Errno::INTR) => {}
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// Prend un morceau reçu, rend le tampon s'il est fini.
    fn take(&mut self, bid: Bid, len: usize, buf_more: bool) -> Vec<u8> {
        let b = bid as usize;
        let at = self.heads[b];
        let data = self.bufs[b][at..at + len].to_vec();
        self.heads[b] += len;
        if !buf_more {
            self.heads[b] = 0;
            let worker = b / self.per_worker as usize;
            self.left[worker] += 1;
            let ptr = self.bufs[b].as_mut_ptr();
            self.pool.provide(worker, bid, ptr, BUF as u32);
        }
        data
    }

    fn send(&mut self, slot: Slot) {
        let c = self.conns[slot as usize].as_mut().unwrap();
        if c.in_flight || c.out.is_empty() {
            return;
        }
        c.sending = core::mem::take(&mut c.out).into_boxed_slice();
        (c.sent, c.in_flight) = (0, true);
        let order = Order::Send { slot, ptr: c.sending.as_ptr(), len: c.sending.len() as u32 };
        self.pool.order(c.worker, order).unwrap();
    }

    /// Traite une complétion en écho ; vrai quand la connexion est fermée.
    fn echo(&mut self, c: Completion) -> bool {
        let slot = match c {
            Completion::Recv { slot, res, bid, buf_more, more } => {
                // une fin sans annulation : le client a fermé, rien d'autre
                assert!(res >= 0 && more == (res > 0), "recv {slot} : {res}, more {more}");
                if res > 0 {
                    let data = self.take(bid.unwrap(), res as usize, buf_more);
                    self.conns[slot as usize].as_mut().unwrap().out.extend(data);
                }
                let c = self.conns[slot as usize].as_mut().unwrap();
                c.recv_armed = more;
                c.eof = res == 0;
                slot
            }
            Completion::Send { slot, res } => {
                let c = self.conns[slot as usize].as_mut().unwrap();
                assert!(res > 0, "send {slot} : {res}");
                c.sent += res as usize;
                if c.sent < c.sending.len() {
                    let rest = &c.sending[c.sent..];
                    self.pool.order(c.worker, Order::Send { slot, ptr: rest.as_ptr(), len: rest.len() as u32 }).unwrap();
                } else {
                    c.in_flight = false;
                }
                slot
            }
            c => panic!("{c:?}"),
        };
        self.send(slot);
        let c = self.conns[slot as usize].as_ref().unwrap();
        if c.eof && !c.in_flight && !c.recv_armed {
            self.pool.order(c.worker, Order::Close { slot }).unwrap();
            self.conns[slot as usize] = None;
            return true;
        }
        false
    }
}

/// Suite d'octets propre à chaque client.
fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Client : envoie des morceaux de toutes tailles, relit la même chose.
fn client(mut s: TcpStream, seed: u64, total: usize) {
    let data = pattern(seed, total);
    let (mut w, sent) = (s.try_clone().unwrap(), data.clone());
    let writer = std::thread::spawn(move || {
        let (mut at, mut step) = (0, seed as usize % 97 + 1);
        while at < sent.len() {
            let end = (at + step).min(sent.len());
            w.write_all(&sent[at..end]).unwrap();
            at = end;
            step = step * 7 % 20_011 + 1;
        }
        w.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let mut back = Vec::new();
    s.read_to_end(&mut back).unwrap();
    writer.join().unwrap();
    assert!(back == data, "client {seed} : {} octets relus sur {total}, ou différents", back.len());
}

fn echo_all(engine: Engine, workers: usize, sizes: Sizes, conns: u32, total: usize) -> Rig {
    let mut rig = Rig::new(engine, workers, sizes);
    let clients: Vec<_> = (0..conns)
        .map(|slot| {
            let s = rig.open(slot, slot as usize % workers);
            std::thread::spawn(move || client(s, slot as u64 + 1, total))
        })
        .collect();
    let mut open = conns;
    while open > 0 {
        let c = rig.next();
        open -= rig.echo(c) as u32;
    }
    rig.kick();
    for c in clients {
        c.join().unwrap();
    }
    rig
}

fn echo_with_room(engine: Engine) {
    echo_all(engine, 2, ROOMY, 32, 1 << 20);
}

/// Files de 4 cases et 2 tampons par worker : chaque file se remplit, les tampons manquent,
/// et rien ne se perd ni ne se bloque.
fn echo_with_queues_and_buffers_full(engine: Engine) {
    let rig = echo_all(engine, 3, TIGHT, 24, 256 << 10);
    assert!(rig.starvations > 0, "les tampons n'ont jamais manqué");
}

/// Un client qui ne lit pas : l'envoi reste en vol, s'annule, et le slot resservi aussitôt
/// appartient au nouveau client.
fn a_stuck_send_is_cancelled_and_its_slot_reused(engine: Engine) {
    const SLOT: Slot = 3;
    let mut rig = Rig::new(engine, 1, ROOMY);
    for round in 0..50u8 {
        let mut stuck = rig.open(SLOT, 0);
        let big = vec![round; 32 << 20];
        rig.pool.order(0, Order::Send { slot: SLOT, ptr: big.as_ptr(), len: big.len() as u32 }).unwrap();
        // une partie est arrivée : l'envoi est bien en cours
        rig.kick();
        let mut first = [0u8; 1];
        stuck.read_exact(&mut first).unwrap();
        assert_eq!(first[0], round);
        rig.pool.order(0, Order::CancelSend { slot: SLOT }).unwrap();
        rig.pool.order(0, Order::CancelRecv { slot: SLOT }).unwrap();
        let (mut send, mut recv) = (None, None);
        while send.is_none() || recv.is_none() {
            match rig.next() {
                Completion::Send { slot: SLOT, res } => send = Some(res),
                Completion::Recv { slot: SLOT, res, more: false, .. } => recv = Some(res),
                c => panic!("{c:?}"),
            }
        }
        // coupé : une partie envoyée, ou rien de plus
        assert!(send.is_some_and(|n| n == -ECANCELED || n < big.len() as i32), "{send:?}");
        assert_eq!(recv, Some(-ECANCELED));
        rig.pool.order(0, Order::Close { slot: SLOT }).unwrap();
        // le nouveau dans le même slot, sans attendre la fermeture
        let mut fresh = rig.open(SLOT, 0);
        fresh.write_all(b"ping").unwrap();
        fresh.shutdown(std::net::Shutdown::Write).unwrap();
        while {
            let c = rig.next();
            !rig.echo(c)
        } {}
        rig.kick();
        let mut back = Vec::new();
        fresh.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"ping", "tour {round}");
        // l'ancien est bien fermé
        let _ = std::io::copy(&mut stuck, &mut std::io::sink());
    }
}

fn sendmsg_gathers_its_pieces(engine: Engine) {
    #[repr(C)]
    struct IoVec(*const u8, usize);
    /// `struct msghdr` du noyau.
    #[repr(C)]
    struct MsgHdr {
        name: usize,
        namelen: u32,
        iov: *const IoVec,
        iovlen: usize,
        control: usize,
        controllen: usize,
        flags: u32,
    }
    let mut rig = Rig::new(engine, 1, ROOMY);
    let mut client = rig.open(0, 0);
    let (a, b) = (pattern(1, 100_000), pattern(2, 77));
    let total = a.len() + b.len();
    let reader = std::thread::spawn(move || {
        let mut back = vec![0; total];
        client.read_exact(&mut back).unwrap();
        (back, client)
    });
    // un envoi peut être partiel : la suite repart du bon octet, comme dans le cœur
    let mut sent = 0;
    while sent < total {
        let (i, j) = (sent.min(a.len()), sent.saturating_sub(a.len()));
        let iov = [IoVec(a[i..].as_ptr(), a.len() - i), IoVec(b[j..].as_ptr(), b.len() - j)];
        let msg = MsgHdr { name: 0, namelen: 0, iov: iov.as_ptr(), iovlen: iov.len(), control: 0, controllen: 0, flags: 0 };
        rig.pool.order(0, Order::SendMsg { slot: 0, msg: (&raw const msg).cast() }).unwrap();
        match rig.next() {
            Completion::Send { slot: 0, res: res @ 1.. } => sent += res as usize,
            c => panic!("{c:?}"),
        }
        assert!(engine == Engine::Epoll || sent == total, "io_uring attend la fin");
    }
    assert!(reader.join().unwrap().0 == [a, b].concat());
}

/// Un descripteur qui ne s'installe pas : la réception finit en erreur, le worker continue.
fn a_failed_open_ends_its_reception(engine: Engine) {
    let mut rig = Rig::new(engine, 1, ROOMY);
    let out_of_table = ROOMY.slots;
    let fd = TcpStream::connect(rig.listener.local_addr().unwrap()).unwrap().into_raw_fd();
    rig.pool.order(0, Order::Open { slot: out_of_table, fd }).unwrap();
    match rig.next() {
        Completion::Recv { slot, res, more: false, .. } => assert_eq!((slot, res), (out_of_table, -Errno::BADF.raw_os_error())),
        c => panic!("{c:?}"),
    }
}

/// Réception affamée (tampons gardés par le métier) : pas de bruit, elle s'annule, se relance,
/// et reprend toute seule quand un tampon revient, sans octet perdu.
fn a_starved_reception_waits_cancels_and_resumes(engine: Engine) {
    for round in 0..50 {
        let mut rig = Rig::new(engine, 1, Sizes { bufs: 2, ..ROOMY });
        let (mut greedy, mut hungry) = (rig.open(0, 0), rig.open(1, 0));
        greedy.write_all(&pattern(1, 2 * BUF)).unwrap();
        let mut held = Vec::new();
        while held.len() < 2 {
            match rig.next() {
                Completion::Recv { slot: 0, res: 1.., bid: Some(bid), buf_more, more: true } => held.extend((!buf_more).then_some(bid)),
                c => panic!("{c:?}"),
            }
        }
        hungry.write_all(b"ping").unwrap();
        if round % 2 == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        rig.pool.order(0, Order::CancelRecv { slot: 1 }).unwrap();
        match rig.next() {
            Completion::Recv { slot: 1, res, more: false, .. } => assert_eq!(res, -ECANCELED),
            c => panic!("{c:?}"),
        }
        rig.pool.order(0, Order::Recv { slot: 1 }).unwrap();
        rig.kick();
        std::thread::sleep(Duration::from_millis(1));
        let quiet = rig.pool.has_work();
        assert!(!quiet, "le manque de tampons ne concerne que le worker");
        for bid in held {
            let ptr = rig.bufs[bid as usize].as_mut_ptr();
            rig.pool.provide(0, bid, ptr, BUF as u32);
            rig.left[0] += 1;
        }
        match rig.next() {
            Completion::Recv { slot: 1, res: 4, bid: Some(bid), more: true, .. } => assert_eq!(&rig.bufs[bid as usize][..4], b"ping"),
            c => panic!("{c:?}"),
        }
    }
}

/// Connexion sortante : établie puis reçue, ou refusée ; le slot ressert.
fn connects_out(engine: Engine) {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, addr::SocketAddrArg, socket_with};
    let mut rig = Rig::new(engine, 1, ROOMY);
    let live = rig.listener.local_addr().unwrap();
    // port libéré tout de suite : personne n'écoute
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    for _ in 0..20 {
        for (addr, up) in [(live, true), (dead, false)] {
            let fd = socket_with(AddressFamily::INET, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap().into_raw_fd();
            let addr = addr.as_any();
            rig.pool.order(0, Order::Connect { slot: 5, fd, addr: addr.as_ptr().cast(), len: addr.addr_len() }).unwrap();
            match rig.next() {
                Completion::Connect { slot: 5, res } => assert_eq!(res, if up { 0 } else { -Errno::CONNREFUSED.raw_os_error() }),
                c => panic!("{c:?}"),
            }
            if up {
                rig.pool.order(0, Order::Recv { slot: 5 }).unwrap();
                let mut far = rig.listener.accept().unwrap().0;
                far.write_all(b"ping").unwrap();
                drop(far);
                rig.conns[5] = Some(Conn { recv_armed: true, ..Conn::default() });
                match rig.next() {
                    Completion::Recv { slot: 5, res: 4, bid: Some(bid), buf_more, more: true } => assert_eq!(rig.take(bid, 4, buf_more), b"ping"),
                    c => panic!("{c:?}"),
                }
                assert!(matches!(rig.next(), Completion::Recv { slot: 5, more: false, .. }));
            }
            rig.pool.order(0, Order::Close { slot: 5 }).unwrap();
        }
    }
}

/// Le worker accepte : une à une, puis en continu jusqu'à l'annulation.
fn accepts_one_then_many(engine: Engine) {
    use std::os::fd::AsRawFd;
    let mut rig = Rig::new(engine, 1, ROOMY);
    let (addr, listener) = (rig.listener.local_addr().unwrap(), rig.listener.as_raw_fd());
    let _clients: Vec<_> = (0..5).map(|_| TcpStream::connect(addr).unwrap()).collect();
    let accepted = |rig: &mut Rig, want_more: bool| match rig.next() {
        Completion::Accept { fd, more } => {
            assert!(fd >= 0 && more == want_more, "{fd} {more}");
            rig.pool.order(0, Order::Open { slot: fd as Slot % 64, fd }).unwrap();
        }
        c => panic!("{c:?}"),
    };
    rig.pool.order(0, Order::Accept { listener, multi: false }).unwrap();
    accepted(&mut rig, false);
    rig.pool.order(0, Order::Accept { listener, multi: true }).unwrap();
    (0..4).for_each(|_| accepted(&mut rig, true));
    rig.pool.order(0, Order::CancelAccept).unwrap();
    match rig.next() {
        Completion::Accept { fd, more: false } => assert_eq!(fd, -ECANCELED),
        c => panic!("{c:?}"),
    }
}

/// Arrêt avec des opérations en vol : tout est annulé, attendu, et la mémoire rendue. Le
/// thread ne reçoit aucun signal.
fn stopping_waits_for_what_is_in_flight(engine: Engine) {
    crate::tsc::init();
    let before = radixox_lib::pages::charged();
    for _ in 0..20 {
        let mut rig = Rig::new(engine, 2, ROOMY);
        let status = std::fs::read_to_string(std::format!("/proc/self/task/{}/status", rig.pool.tid(1))).unwrap();
        let blocked = status.lines().find_map(|l| l.strip_prefix("SigBlk:")).unwrap().trim();
        // tous, sauf SIGKILL (9) et SIGSTOP (19), que le noyau ne laisse pas bloquer
        assert_eq!(u64::from_str_radix(blocked, 16).unwrap(), !(1 << 8 | 1 << 18));
        let big = vec![7u8; 32 << 20];
        let mut stuck = rig.open(0, 0);
        let _idle = rig.open(1, 1);
        rig.pool.order(0, Order::Send { slot: 0, ptr: big.as_ptr(), len: big.len() as u32 }).unwrap();
        rig.kick();
        stuck.read_exact(&mut [0u8; 1]).unwrap();
        // des réveils dus, jamais soumis : l'arrêt ne compte pas dessus
        std::thread::sleep(Duration::from_millis(1));
        rig.pool.order(0, Order::CancelRecv { slot: 0 }).unwrap();
        rig.pool.order(1, Order::CancelRecv { slot: 1 }).unwrap();
        rig.pool.flush(Some(&mut rig.ring));
        let start = Instant::now();
        drop(rig);
        assert!(start.elapsed() < Duration::from_secs(1), "arrêt en {:?}", start.elapsed());
    }
    let after = radixox_lib::pages::charged();
    assert!(after <= before + (1 << 20), "mémoire non rendue : {before} -> {after}");
}

/// Chaque test sur les deux moteurs : même contrat.
macro_rules! on_both {
    ($($name:ident)*) => {
        mod uring {
            $(#[test] fn $name() { super::$name(super::Engine::Uring) })*
        }
        mod epoll {
            $(#[test] fn $name() { super::$name(super::Engine::Epoll) })*
        }
    };
}

on_both! {
    echo_with_room
    echo_with_queues_and_buffers_full
    a_stuck_send_is_cancelled_and_its_slot_reused
    sendmsg_gathers_its_pieces
    a_failed_open_ends_its_reception
    a_starved_reception_waits_cancels_and_resumes
    connects_out
    accepts_one_then_many
    stopping_waits_for_what_is_in_flight
}
