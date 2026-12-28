//! Worker réseau : reçoit, envoie et ferme pour le métier, un ordre à la fois, sans rien
//! interpréter. Il parle la langue du cœur : [`Order`] est la partie « sockets » de ses `Op`,
//! et il rend ses [`Completion`]. Les invariants du cœur valent donc tels quels : tampon
//! intact jusqu'à la complétion, un envoi en vol par connexion, `Close` quand plus rien n'est
//! en vol.
//!
//! Les tampons de réception sont au métier, un groupe par worker : il les remet lui-même dans
//! l'anneau que lit le noyau ([`Pool::provide`]), sans message.

#[allow(unused_imports)]
use crate::prelude::*;

use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use rustix::fd::{FromRawFd, OwnedFd, RawFd};
use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags};

use super::bell::{Bell, Sleeper};
use super::region::Region;
use super::spsc::{self, Consumer, Producer};
use crate::ring::{BufRing, Builder, Cqe, Ring, Sqe, Target, flags, transient};
use crate::uring::{Bid, Completion, Slot};
use crate::{thread, tsc};

/// Pile d'un worker : quelques appels imbriqués, aucun tableau.
const STACK: usize = 32 << 10;
/// Groupe de tampons, le même dans chaque anneau de worker.
const BGID: u16 = 0;
/// Attente à vide d'un worker avant de dormir. Mesuré (2 workers, 2026-12-28) : à 0, −12 % de
/// débit avec 6 clients (un sommeil par requête) ; à 10 µs, même débit qu'à 2 mais 61 % de CPU
/// par worker au lieu de 45 en pipeline 16. `MWAITX` à la place de `pause` : aucun gain.
const SPIN: Duration = Duration::from_micros(2);
/// Celle du métier.
pub const MASTER_SPIN: Duration = Duration::from_micros(10);
/// File de complétions pleine (le métier est dans une longue commande) : pause entre deux
/// essais.
const FULL_PAUSE_NS: i64 = 50_000;

/// Ce que le métier demande. Les pointeurs restent valides jusqu'à la complétion de l'envoi.
#[derive(Clone, Copy, Debug)]
pub enum Order {
    /// Socket accepté : installé dans `slot`, `fd` fermé, réception armée. En échec, la
    /// réception finit en erreur.
    Open { slot: Slot, fd: RawFd },
    /// Réarme la réception (elle rend des complétions jusqu'à une sans `more`).
    Recv { slot: Slot },
    /// `send` jusqu'au bout (`MSG_WAITALL`).
    Send { slot: Slot, ptr: *const u8, len: u32 },
    /// `sendmsg` d'un `struct msghdr`.
    SendMsg { slot: Slot, msg: *const u8 },
    CancelRecv { slot: Slot },
    CancelSend { slot: Slot },
    /// Plus rien en vol sur ce slot. Sans réponse.
    Close { slot: Slot },
    /// Fin du thread : le noyau annule et attend ce qui est en vol.
    Stop,
}

// SAFETY: les pointeurs visent des octets que le métier ne touche plus jusqu'à la complétion,
// et que seul le noyau lit.
unsafe impl Send for Order {}

/// Tailles d'un worker, fixées au lancement.
#[derive(Clone, Copy, Debug)]
pub struct Sizes {
    /// Cases des files d'ordres et de complétions (puissances de deux). Pleine, celle des
    /// ordres fait attendre le métier, celle des complétions le worker : jamais les deux, le
    /// worker prend toujours les ordres.
    pub orders: u32,
    pub done: u32,
    /// Entrées de l'anneau io_uring.
    pub sq: u32,
    pub cq: u32,
    /// Slots : la table des fichiers de chaque anneau les a tous, le même numéro partout.
    pub slots: u32,
    /// Tampons de réception d'un worker.
    pub bufs: Bid,
}

impl Sizes {
    pub fn new(slots: u32, bufs: Bid) -> Self {
        // Une tranche de lot (`Config::batch_cmds`) tient dans chaque file. Le reste au plus
        // juste : ~120 Kio par worker au registre, ~240 dans le noyau, dont la moitié pour la
        // table des 10 000 slots.
        Self { orders: 2048, done: 2048, sq: 256, cq: 2048, slots, bufs }
    }

    fn region(&self) -> usize {
        Region::cost::<Shared>(1)
            + Region::cost::<Thread>(1)
            + spsc::cost::<Order>(self.orders)
            + spsc::cost::<Completion>(self.done)
            + Region::stack_cost(STACK)
    }
}

/// Mots partagés entre un worker et le métier ; tout à zéro au départ.
#[repr(C)]
struct Shared {
    bell: Bell,
    /// Numéro du thread, 0 une fois sorti ([`thread::exited`]).
    tid: AtomicU32,
    /// Code de l'erreur qui l'a arrêté.
    failed: AtomicU32,
}

// ── Côté métier ─────────────────────────────────────────────────────────────

/// Sommeil du métier : un seul par processus.
static MASTER: Bell = Bell::new();

struct Worker {
    orders: Producer<Order>,
    done: Consumer<Completion>,
    /// Ordres ou tampons écrits depuis le dernier [`Pool::flush`].
    dirty: bool,
    shared: NonNull<Shared>,
    thread: NonNull<Thread>,
    // Rendus après `Drop`, qui a attendu la fin du thread et fermé l'anneau.
    bufs: BufRing,
    _region: Region,
}

impl Worker {
    fn start(sizes: &Sizes) -> Result<Self, Errno> {
        let mut region = Region::new(sizes.region())?;
        // Désactivé jusqu'à ce que le thread en prenne possession (`SINGLE_ISSUER`).
        let ring = Builder::new().single_issuer().defer_taskrun().taskrun_flag().cqsize(sizes.cq).disabled().build(sizes.sq)?;
        ring.register_files_sparse(sizes.slots)?;
        let bufs = BufRing::new(&ring, sizes.bufs, BGID)?;

        let shared = region.take::<Shared>(1).ok_or(Errno::NOMEM)?;
        let state = region.take::<MaybeUninit<Thread>>(1).ok_or(Errno::NOMEM)?.cast::<Thread>();
        // SAFETY: les moitiés des files, la pile et l'état vivent dans la région, rendue après
        // la fin du thread (`Drop`).
        let ((orders, rx), (tx, done)) = unsafe {
            (spsc::new(&mut region, sizes.orders).ok_or(Errno::NOMEM)?, spsc::new(&mut region, sizes.done).ok_or(Errno::NOMEM)?)
        };
        let stack = region.take_stack(STACK)?;
        let w = Self { orders, done, dirty: false, shared, thread: state, bufs, _region: region };
        // SAFETY: `state` est à nous jusqu'à `spawn`, puis au thread jusqu'à sa sortie ; tout
        // ce qu'il touche vit dans la région. `run` suit les règles de `thread`.
        unsafe {
            state.write(Thread { ring, rx, tx, shared, held: None, close_queued: false });
            // En cas d'échec, `Drop` de `w` trouve `tid` à 0 : il ferme seulement l'anneau.
            with_signals_blocked(|| thread::spawn(stack, &shared.as_ref().tid, run, state.as_ptr().cast()))?;
        }
        Ok(w)
    }

    fn shared(&self) -> &Shared {
        // SAFETY: dans la région, vivante autant que `self`.
        unsafe { self.shared.as_ref() }
    }

    fn check(&self) -> Result<(), Errno> {
        match self.shared().failed.load(Ordering::Acquire) {
            0 => Ok(()),
            e => Err(Errno::from_raw_os_error(e as i32)),
        }
    }

    fn order(&mut self, order: Order) -> Result<(), Errno> {
        self.dirty = true;
        while self.orders.push(order).is_err() {
            // Pleine : il la vide dès qu'il tourne, même s'il ne peut rien nous rendre.
            self.check()?;
            self.bufs.publish();
            self.orders.publish();
            if self.shared().bell.must_ring() {
                self.shared().bell.ring_now();
            }
            rustix::thread::sched_yield();
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !thread::exited(&self.shared().tid) && self.order(Order::Stop).is_ok() {
            self.orders.publish();
            // Un réveil déjà dû est peut-être resté dans une SQ que personne ne soumettra plus.
            self.shared().bell.ring_always();
        }
        thread::join(&self.shared().tid);
        // SAFETY: thread sorti (ou jamais lancé) : son état est à nous, écrit dans `start`.
        unsafe { self.thread.drop_in_place() };
    }
}

/// Les workers, vus du métier. Rien ne part avant [`flush`](Self::flush).
pub struct Pool {
    workers: Vec<Worker>,
}

impl Pool {
    pub fn start(workers: usize, sizes: Sizes) -> Result<Self, Errno> {
        // Ailleurs, `thread::spawn` exécute sur place : le worker ne rendrait jamais la main.
        if !cfg!(target_arch = "x86_64") {
            return Err(Errno::NOSYS);
        }
        Ok(Self { workers: (0..workers).map(|_| Worker::start(&sizes)).collect::<Result<_, _>>()? })
    }

    /// Numéro de thread du worker `w` (affinité).
    pub fn tid(&self, w: usize) -> i32 {
        self.workers[w].shared().tid.load(Ordering::Acquire) as i32
    }

    /// Ordre au worker `w`. Erreur : il s'est arrêté.
    pub fn order(&mut self, w: usize, order: Order) -> Result<(), Errno> {
        self.workers[w].order(order)
    }

    /// Remet le tampon `bid` à la réception du worker `w`.
    pub fn provide(&mut self, w: usize, bid: Bid, ptr: *mut u8, len: u32) {
        let w = &mut self.workers[w];
        w.bufs.push(bid, ptr, len);
        w.dirty = true;
    }

    /// Montre aux workers ce qui est écrit et réveille ceux qui dorment : par des SQE dans
    /// l'`enter` qui suit s'il y en a un à faire ou s'ils sont plusieurs, sinon tout de suite.
    /// L'appelant **doit** soumettre `ring` ensuite : un réveil n'est dû qu'une fois.
    pub fn flush(&mut self, ring: &mut Ring) {
        // Celui qu'il ne reste qu'à réveiller, gardé tant qu'on ne sait pas s'il est seul.
        let mut alone: Option<&Bell> = None;
        for w in &mut self.workers {
            if !core::mem::take(&mut w.dirty) {
                continue;
            }
            // Les tampons d'abord : un ordre `Recv` compte dessus.
            w.bufs.publish();
            w.orders.publish();
            let bell = &w.shared().bell;
            if !bell.must_ring() {
                continue;
            }
            if alone.is_none() && ring.sq_is_empty() {
                alone = Some(bell);
                continue;
            }
            for b in alone.take().into_iter().chain([bell]) {
                // SAFETY: la cloche vit dans la région du worker, plus longtemps que l'`enter`.
                if unsafe { ring.push(&b.ring_sqe()) }.is_err() {
                    b.ring_now();
                }
            }
        }
        if let Some(b) = alone {
            b.ring_now();
        }
    }

    /// Complétions arrivées, dans l'ordre pour chaque connexion ; rend leur nombre. Erreur :
    /// un worker s'est arrêté.
    pub fn poll(&mut self, mut complete: impl FnMut(Completion)) -> Result<u32, Errno> {
        let mut n = 0;
        for w in &mut self.workers {
            let before = n;
            while let Some(c) = w.done.pop() {
                complete(c);
                n += 1;
            }
            if n > before {
                w.done.release();
            }
            w.check()?;
        }
        Ok(n)
    }

    /// Des complétions attendent, ou un worker s'est arrêté : [`poll`](Self::poll) les rend.
    pub fn has_work(&mut self) -> bool {
        self.workers.iter_mut().any(|w| !w.done.is_empty() || w.check().is_err())
    }

    /// Sommeil du métier dans son anneau, réveillé aussi par les workers.
    pub fn sleeper(user_data: u64) -> Sleeper<'static> {
        Sleeper::new(&MASTER, user_data)
    }
}

/// Un worker ne doit recevoir aucun signal du processus (son action par défaut tuerait le
/// serveur alors que le métier la lit dans une `signalfd`) : il hérite d'un masque plein.
fn with_signals_blocked<T>(f: impl FnOnce() -> T) -> T {
    const SIG_SETMASK: usize = 2;
    const SET: usize = size_of::<u64>();
    let (all, mut old) = (u64::MAX, 0u64);
    // SAFETY: masques valides pendant les appels.
    unsafe {
        sc::syscall!(RT_SIGPROCMASK, SIG_SETMASK, &all as *const u64, &mut old as *mut u64, SET);
        let r = f();
        sc::syscall!(RT_SIGPROCMASK, SIG_SETMASK, &old as *const u64, 0usize, SET);
        r
    }
}

// ── Côté worker ─────────────────────────────────────────────────────────────

/// `user_data` : genre << 32 | slot.
const K_BELL: u64 = 0;
const K_RECV: u64 = 1;
const K_SEND: u64 = 2;
/// Annulation ou fermeture : une complétion seulement en échec, sans objet (déjà fini).
const K_QUIET: u64 = 3;

fn ud(kind: u64, slot: Slot) -> u64 {
    kind << 32 | slot as u64
}

struct Thread {
    ring: Ring,
    rx: Consumer<Order>,
    tx: Producer<Completion>,
    shared: NonNull<Shared>,
    /// Complétion prise au noyau, sans place dans `tx`.
    held: Option<Completion>,
    /// Un `close` est en SQ : à exécuter avant de réutiliser son slot.
    close_queued: bool,
}

extern "C" fn run(arg: *mut u8) {
    // SAFETY: état à ce thread seul jusqu'à sa sortie ; les mots partagés lui survivent.
    let (t, shared) = unsafe {
        let t = &mut *arg.cast::<Thread>();
        let shared = t.shared.as_ref();
        (t, shared)
    };
    if let Err(e) = t.serve(&shared.bell) {
        shared.failed.store(e.raw_os_error() as u32, Ordering::Release);
        if MASTER.must_ring() {
            MASTER.ring_now();
        }
    }
}

impl Thread {
    /// Rend `Ok` sur [`Order::Stop`].
    fn serve(&mut self, bell: &Bell) -> Result<(), Errno> {
        self.ring.enable()?;
        let mut sleeper = Sleeper::new(bell, ud(K_BELL, 0));
        loop {
            let mut busy = false;
            while let Some(order) = self.rx.pop() {
                if matches!(order, Order::Stop) {
                    return Ok(());
                }
                self.obey(order)?;
                busy = true;
            }
            if busy {
                self.rx.release();
            }
            if self.ring.needs_enter() {
                self.submit()?;
            }
            busy |= self.hand_over(&mut sleeper);
            if self.held.is_some() {
                let _ = rustix::thread::nanosleep(&rustix::time::Timespec { tv_sec: 0, tv_nsec: FULL_PAUSE_NS });
                continue;
            }
            if busy || self.spin() {
                continue;
            }
            let rx = &mut self.rx;
            match sleeper.sleep(&mut self.ring, || rx.is_empty(), |r| r.submit_and_wait(1)) {
                Err(e) if !transient(e) => return Err(e),
                _ => {}
            }
        }
    }

    /// Du travail est arrivé avant la fin de [`SPIN`].
    fn spin(&mut self) -> bool {
        let end = tsc::Deadline::after(SPIN);
        loop {
            // le noyau ne finit nos opérations que dans notre `enter` : il le demande par un
            // drapeau
            if !self.rx.is_empty() || self.ring.needs_enter() || !self.ring.cq_is_empty() {
                return true;
            }
            if end.passed() {
                return false;
            }
            core::hint::spin_loop();
        }
    }

    /// Complétions du noyau vers le métier, réveillé s'il dort ; vrai s'il y en avait.
    fn hand_over(&mut self, sleeper: &mut Sleeper<'_>) -> bool {
        let mut any = false;
        loop {
            let next = match self.held.take() {
                Some(c) => c,
                None => match self.ring.next_cqe() {
                    Some(cqe) => match completion(&cqe) {
                        Some(c) => c,
                        None => {
                            if cqe.user_data == ud(K_BELL, 0) {
                                sleeper.rang();
                            }
                            continue;
                        }
                    },
                    None => break,
                },
            };
            if self.tx.push(next).is_err() {
                self.held = Some(next);
                break;
            }
            any = true;
        }
        if any {
            self.tx.publish();
            if MASTER.must_ring() {
                MASTER.ring_now();
            }
        }
        any
    }

    fn obey(&mut self, order: Order) -> Result<(), Errno> {
        const SEND: u32 = RecvFlags::WAITALL.bits() | SendFlags::NOSIGNAL.bits();
        let sqe = match order {
            Order::Open { slot, fd } => {
                // La pose est immédiate, un `close` du même slot encore en SQ fermerait le
                // nouveau socket.
                while self.close_queued && !self.ring.sq_is_empty() {
                    self.submit()?;
                }
                self.close_queued = false;
                // En échec, la réception armée sur un slot vide finit en `EBADF`.
                let _ = self.ring.register_files_update(slot, &[fd]);
                // SAFETY: descripteur donné par l'ordre, fermé une fois ; la table a le sien.
                drop(unsafe { OwnedFd::from_raw_fd(fd) });
                recv(slot)
            }
            Order::Recv { slot } => recv(slot),
            Order::Send { slot, ptr, len } => Sqe::send(Target::Fixed(slot), ptr, len, SEND).user_data(ud(K_SEND, slot)),
            Order::SendMsg { slot, msg } => Sqe::sendmsg(Target::Fixed(slot), msg, SEND).user_data(ud(K_SEND, slot)),
            Order::CancelRecv { slot } => quiet(Sqe::cancel(ud(K_RECV, slot)), slot),
            Order::CancelSend { slot } => quiet(Sqe::cancel(ud(K_SEND, slot)), slot),
            Order::Close { slot } => {
                self.close_queued = true;
                quiet(Sqe::close(Target::Fixed(slot)), slot)
            }
            Order::Stop => return Ok(()),
        };
        // SAFETY: tampons intacts jusqu'à la complétion (contrat d'`Order`).
        while unsafe { self.ring.push(&sqe) }.is_err() {
            self.submit()?;
        }
        Ok(())
    }

    fn submit(&mut self) -> Result<(), Errno> {
        match self.ring.submit() {
            Err(e) if !transient(e) => Err(e),
            _ => Ok(()),
        }
    }
}

fn recv(slot: Slot) -> Sqe {
    Sqe::recv_multi(Target::Fixed(slot), BGID).user_data(ud(K_RECV, slot))
}

fn quiet(sqe: Sqe, slot: Slot) -> Sqe {
    sqe.flags(flags::SKIP_SUCCESS).user_data(ud(K_QUIET, slot))
}

fn completion(cqe: &Cqe) -> Option<Completion> {
    let (slot, res) = (cqe.user_data as Slot, cqe.res);
    match cqe.user_data >> 32 {
        K_RECV => Some(Completion::Recv { slot, res, bid: cqe.buffer(), buf_more: cqe.buffer_more(), more: cqe.more() }),
        K_SEND => Some(Completion::Send { slot, res }),
        _ => None,
    }
}
