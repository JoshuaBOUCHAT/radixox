//! Worker réseau : reçoit, envoie et ferme pour le métier, un ordre à la fois, sans rien
//! interpréter. Il parle la langue du cœur : [`Order`] est la partie « sockets » de ses `Op`,
//! et il rend ses [`Completion`]. Les invariants du cœur valent donc tels quels : tampon
//! intact jusqu'à la complétion, un envoi en vol par connexion, `Close` quand plus rien n'est
//! en vol.
//!
//! Les tampons de réception sont au métier, un groupe par worker : il les remet lui-même dans
//! l'anneau que lit le noyau ([`Pool::provide`]), sans message. Le métier ne voit qu'un flux de
//! morceaux reçus : ce contrat ne dépend pas d'io_uring.

#[allow(unused_imports)]
use crate::prelude::*;

use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use core::time::Duration;

use rustix::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};
use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags, sockopt};

use super::bell::{Bell, Sleeper};
use super::epoll::{self, Epoll};
use super::region::Region;
use super::slots::SlotSet;
use super::spsc::{self, Consumer, Producer};
use crate::ring::{BufRing, Builder, Cqe, Ring, Sqe, Target, flags, transient};
use crate::uring::{Bid, Completion, ECANCELED, ENOBUFS, Slot};
use crate::{thread, tsc};

/// Pile d'un worker : quelques appels imbriqués, aucun tableau.
const STACK: usize = 32 << 10;
/// Groupe de tampons, le même dans chaque anneau de worker.
const BGID: u16 = 0;
/// Attente à vide d'un worker avant de dormir. Mesuré (2 workers, 2026-12-28) : à 0, −12 % de
/// débit avec 6 clients (un sommeil par requête) ; à 10 µs, même débit qu'à 2 mais 61 % de CPU
/// par worker au lieu de 45 en pipeline 16. `MWAITX` à la place de `pause` : aucun gain.
pub(super) const SPIN: Duration = Duration::from_micros(2);
/// Celle du métier.
pub const MASTER_SPIN: Duration = Duration::from_micros(10);
/// File de complétions pleine (le métier est dans une longue commande) : pause entre deux
/// essais.
pub(super) const FULL_PAUSE_NS: i64 = 50_000;

/// Ce que le métier demande. Les pointeurs restent valides jusqu'à la complétion de l'envoi.
#[derive(Clone, Copy, Debug)]
pub enum Order {
    /// Accepte sur `listener`, une connexion ou jusqu'à [`CancelAccept`](Self::CancelAccept).
    Accept { listener: RawFd, multi: bool },
    CancelAccept,
    /// Socket accepté : réglé, installé dans `slot`, `fd` fermé, réception lancée. En échec, la
    /// réception finit en erreur.
    Open { slot: Slot, fd: RawFd },
    /// Socket sortant : réglé, installé dans `slot`, `fd` fermé, `connect` lancé. `addr` :
    /// `struct sockaddr`, intact jusqu'à la complétion. Sans réception.
    Connect { slot: Slot, fd: RawFd, addr: *const u8, len: u32 },
    /// Relance une réception finie. Lancée, elle rend des complétions avec `more` tant qu'il
    /// n'y a ni fin du flux, ni erreur, ni [`CancelRecv`](Self::CancelRecv) : les réarmements
    /// et le manque de tampons sont l'affaire du worker. La dernière, sans `more`, arrive
    /// toujours, une fois.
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

/// Ce qu'un worker utilise pour ses sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Uring,
    /// Là où io_uring est interdit ou trop vieux : un appel système par `recv` et `send`.
    Epoll,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Self::Uring => "io_uring",
            Self::Epoll => "epoll",
        }
    }
}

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

    fn region(&self, engine: Engine) -> usize {
        let own = match engine {
            Engine::Uring => Region::cost::<Thread>(1) + 2 * SlotSet::cost(self.slots),
            Engine::Epoll => Region::cost::<Epoll>(1) + Epoll::cost(self.slots),
        };
        own + Region::cost::<Shared>(1)
            + Region::cost::<Start>(1)
            + spsc::cost::<Order>(self.orders)
            + spsc::cost::<Completion>(self.done)
            + Region::stack_cost(STACK)
    }
}

/// Mots partagés entre un worker et le métier ; tout à zéro au départ.
#[repr(C)]
pub(super) struct Shared {
    pub(super) bell: Bell,
    /// Numéro du thread, 0 une fois sorti ([`thread::exited`]).
    pub(super) tid: AtomicU32,
    /// Code de l'erreur qui l'a arrêté.
    failed: AtomicU32,
}

// ── Côté métier ─────────────────────────────────────────────────────────────

/// Sommeil du métier : un seul par processus.
static MASTER: Bell = Bell::new();

/// Un signal attend dans la `signalfd` confiée à un worker.
static SIGNALLED: AtomicBool = AtomicBool::new(false);

pub fn signalled() -> bool {
    SIGNALLED.load(Ordering::Acquire)
}

/// Comme [`signalled`], une seule fois par annonce : lire deux fois la `signalfd` bloquerait.
pub fn take_signal() -> bool {
    signalled() && SIGNALLED.swap(false, Ordering::AcqRel)
}

/// Côté worker : le métier a un signal à lire.
pub(super) fn signal_master() {
    SIGNALLED.store(true, Ordering::Release);
    wake_master();
}

struct Worker {
    orders: Producer<Order>,
    done: Consumer<Completion>,
    /// Ordres ou tampons écrits depuis le dernier [`Pool::flush`].
    dirty: bool,
    shared: NonNull<Shared>,
    thread: State,
    /// Worker epoll : ce qui le réveille, à la place du futex.
    wake: Option<epoll::Handle>,
    // Rendus après `Drop`, qui a attendu la fin du thread et fermé l'anneau.
    bufs: BufRing,
    _region: Region,
}

impl Worker {
    fn start(sizes: &Sizes, engine: Engine) -> Result<Self, Errno> {
        let mut region = Region::new(sizes.region(engine))?;
        let shared = region.take::<Shared>(1).ok_or(Errno::NOMEM)?;
        // SAFETY: les moitiés des files, la pile et l'état vivent dans la région, rendue après
        // la fin du thread (`Drop`).
        let ((orders, rx), (tx, done)) = unsafe {
            (spsc::new(&mut region, sizes.orders).ok_or(Errno::NOMEM)?, spsc::new(&mut region, sizes.done).ok_or(Errno::NOMEM)?)
        };
        let (thread, bufs, wake) = match engine {
            Engine::Uring => {
                let (t, bufs) = Thread::new(&mut region, sizes, rx, tx)?;
                (State::Uring(put(&mut region, t)?), bufs, None)
            }
            Engine::Epoll => {
                let bufs = BufRing::unregistered(sizes.bufs)?;
                let t = Epoll::new(&mut region, sizes, &bufs, rx, tx)?;
                let wake = t.handle();
                (State::Epoll(put(&mut region, t)?), bufs, Some(wake))
            }
        };
        let stack = region.take_stack(STACK)?;
        let start = region.take::<Start>(1).ok_or(Errno::NOMEM)?;
        let w = Self { orders, done, dirty: false, shared, thread, wake, bufs, _region: region };
        // SAFETY: `thread` est à nous jusqu'à `spawn`, puis au thread jusqu'à sa sortie ; tout
        // ce qu'il touche vit dans la région. `run` suit les règles de `thread`.
        unsafe {
            start.write(Start { state: thread, shared });
            // En cas d'échec, `Drop` de `w` trouve `tid` à 0 : il ferme seulement l'anneau.
            with_signals_blocked(|| thread::spawn(stack, &shared.as_ref().tid, run, start.as_ptr().cast()))?;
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

    /// Réveil immédiat, après [`Bell::must_ring`].
    fn ring_now(&self) {
        match self.wake {
            None => self.shared().bell.ring_now(),
            Some(h) => epoll::ring(h),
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
                self.ring_now();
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
            self.ring_now();
        }
        thread::join(&self.shared().tid);
        // SAFETY: thread sorti (ou jamais lancé) : son état est à nous, écrit dans `start`.
        unsafe {
            match self.thread {
                State::Uring(t) => t.drop_in_place(),
                State::Epoll(t) => t.drop_in_place(),
            }
        }
    }
}

/// Les workers, vus du métier. Rien ne part avant [`flush`](Self::flush).
pub struct Pool {
    workers: Vec<Worker>,
}

impl Pool {
    pub fn start(workers: usize, sizes: Sizes, engine: Engine) -> Result<Self, Errno> {
        // Ailleurs, `thread::spawn` exécute sur place : le worker ne rendrait jamais la main.
        if !cfg!(target_arch = "x86_64") {
            return Err(Errno::NOSYS);
        }
        Ok(Self { workers: (0..workers).map(|_| Worker::start(&sizes, engine)).collect::<Result<_, _>>()? })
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
    /// L'appelant **doit** soumettre `ring` ensuite : un réveil n'est dû qu'une fois. Sans
    /// anneau, toujours tout de suite.
    pub fn flush(&mut self, mut ring: Option<&mut Ring>) {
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
            let Some(ring) = ring.as_deref_mut().filter(|_| w.wake.is_none()) else {
                w.ring_now();
                continue;
            };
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

    /// Un worker epoll surveille les signaux d'arrêt ([`signalled`]).
    pub fn watch_signals(&self, signals: BorrowedFd) -> Result<(), Errno> {
        let h = self.workers.iter().find_map(|w| w.wake).ok_or(Errno::NOSYS)?;
        epoll::watch_signals(h, signals)
    }

    /// Sommeil du métier sans anneau, si `idle` le confirme une fois annoncé : jusqu'à ce
    /// qu'un thread le réveille, ou `timeout`.
    pub fn sleep(idle: impl FnOnce() -> bool, timeout: Duration) {
        MASTER.announce();
        if idle() {
            MASTER.wait(Some(timeout));
        }
        MASTER.awake();
    }

    /// Sommeil du métier dans son anneau, réveillé aussi par les workers.
    pub fn sleeper(user_data: u64) -> Sleeper<'static> {
        Sleeper::new(&MASTER, user_data)
    }
}

/// Un worker ne doit recevoir aucun signal du processus (son action par défaut tuerait le
/// serveur alors que le métier la lit dans une `signalfd`) : il hérite d'un masque plein.
pub(super) fn with_signals_blocked<T>(f: impl FnOnce() -> T) -> T {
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
const K_ACCEPT: u64 = 4;
const K_CONNECT: u64 = 5;

fn ud(kind: u64, slot: Slot) -> u64 {
    kind << 32 | slot as u64
}

struct Thread {
    ring: Ring,
    rx: Consumer<Order>,
    tx: Producer<Completion>,
    /// Complétion prise au noyau, sans place dans `tx`.
    held: Option<Completion>,
    /// Un `close` est en SQ : à exécuter avant de réutiliser son slot.
    close_queued: bool,
    /// Réceptions arrêtées faute de tampon : relancées quand il en revient.
    starving: SlotSet,
    /// Réceptions que le métier annule : la prochaine fin est la bonne, on ne relance pas.
    cancelled: SlotSet,
    /// Queue de l'anneau de tampons, écrite par le métier : tampons donnés en tout (modulo).
    provided: NonNull<AtomicU16>,
    /// Tampons que le noyau a finis, en tout (modulo).
    taken: u16,
}

/// État d'un worker, dans sa région.
#[derive(Clone, Copy)]
enum State {
    Uring(NonNull<Thread>),
    Epoll(NonNull<Epoll>),
}

/// Pose `v` dans la région ; à détruire à la main (`Worker::drop`).
fn put<T>(region: &mut Region, v: T) -> Result<NonNull<T>, Errno> {
    let at = region.take::<MaybeUninit<T>>(1).ok_or(Errno::NOMEM)?.cast::<T>();
    // SAFETY: emplacement aligné, à nous.
    unsafe { at.write(v) };
    Ok(at)
}

/// Argument du thread.
struct Start {
    state: State,
    shared: NonNull<Shared>,
}

/// Après avoir publié pour le métier : le réveille s'il dort.
pub(super) fn wake_master() {
    if MASTER.must_ring() {
        MASTER.ring_now();
    }
}

extern "C" fn run(arg: *mut u8) {
    // SAFETY: état à ce thread seul jusqu'à sa sortie ; les mots partagés lui survivent.
    let (end, shared) = unsafe {
        let start = &*arg.cast::<Start>();
        let shared = start.shared.as_ref();
        let end = match start.state {
            State::Uring(mut t) => t.as_mut().serve(&shared.bell),
            State::Epoll(mut t) => t.as_mut().serve(&shared.bell),
        };
        (end, shared)
    };
    if let Err(e) = end {
        shared.failed.store(e.raw_os_error() as u32, Ordering::Release);
        wake_master();
    }
}

impl Thread {
    fn new(region: &mut Region, sizes: &Sizes, rx: Consumer<Order>, tx: Producer<Completion>) -> Result<(Self, BufRing), Errno> {
        // Désactivé jusqu'à ce que le thread en prenne possession (`SINGLE_ISSUER`).
        let ring = Builder::new().single_issuer().defer_taskrun().taskrun_flag().cqsize(sizes.cq).disabled().build(sizes.sq)?;
        ring.register_files_sparse(sizes.slots)?;
        let bufs = BufRing::new(&ring, sizes.bufs, BGID)?;
        let mut set = || SlotSet::new(region, sizes.slots).ok_or(Errno::NOMEM);
        let (starving, cancelled) = (set()?, set()?);
        let provided = bufs.tail();
        Ok((Self { ring, rx, tx, held: None, close_queued: false, starving, cancelled, provided, taken: 0 }, bufs))
    }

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
            self.feed()?;
            if self.ring.needs_enter() {
                self.submit()?;
            }
            busy |= self.hand_over(&mut sleeper)?;
            if self.held.is_some() {
                let _ = rustix::thread::nanosleep(&rustix::time::Timespec { tv_sec: 0, tv_nsec: FULL_PAUSE_NS });
                continue;
            }
            if busy || self.spin() {
                continue;
            }
            let (rx, starving) = (&mut self.rx, !self.starving.is_empty());
            let (provided, taken) = (self.provided, self.taken);
            // un tampon rendu nous réveille comme un ordre (`Pool::flush`)
            let idle = || rx.is_empty() && !(starving && buffers_left(provided, taken));
            match sleeper.sleep(&mut self.ring, idle, |r| r.submit_and_wait(1)) {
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
            if !self.rx.is_empty() || self.ring.needs_enter() || !self.ring.cq_is_empty() || self.can_feed() {
                return true;
            }
            if end.passed() {
                return false;
            }
            core::hint::spin_loop();
        }
    }

    /// Des réceptions attendent un tampon et il y en a un.
    fn can_feed(&self) -> bool {
        !self.starving.is_empty() && buffers_left(self.provided, self.taken)
    }

    /// Relance les réceptions affamées si des tampons sont revenus.
    fn feed(&mut self) -> Result<(), Errno> {
        if self.can_feed() {
            let mut at = 0;
            while let Some(slot) = self.starving.next(at) {
                self.starving.remove(slot);
                self.push(&recv(slot))?;
                at = slot;
            }
        }
        Ok(())
    }

    /// Suite d'une complétion de réception ; `None` : rien à dire au métier.
    fn received(&mut self, slot: Slot, res: i32, bid: Option<Bid>, buf_more: bool, more: bool) -> Result<Option<Completion>, Errno> {
        if res > 0 && !buf_more {
            self.taken = self.taken.wrapping_add(1);
        }
        let (mut res, mut more) = (res, more);
        if !more {
            let cancelled = self.cancelled.remove(slot);
            match res {
                e if e == -ENOBUFS && cancelled => res = -ECANCELED,
                e if e == -ENOBUFS => {
                    self.starving.insert(slot);
                    return Ok(None);
                }
                // finie par le noyau seul (CQ pleine…)
                1.. if !cancelled => {
                    self.push(&recv(slot))?;
                    more = true;
                }
                _ => {}
            }
        }
        Ok(Some(Completion::Recv { slot, res, bid, buf_more, more }))
    }

    /// Complétions du noyau vers le métier, réveillé s'il dort ; vrai s'il y en avait.
    fn hand_over(&mut self, sleeper: &mut Sleeper<'_>) -> Result<bool, Errno> {
        let mut any = false;
        loop {
            let next = match self.held.take() {
                Some(c) => c,
                None => match self.ring.next_cqe() {
                    Some(cqe) => match completion(&cqe) {
                        Some(Completion::Recv { slot, res, bid, buf_more, more }) => match self.received(slot, res, bid, buf_more, more)? {
                            Some(c) => c,
                            None => continue,
                        },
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
            wake_master();
        }
        Ok(any)
    }

    fn obey(&mut self, order: Order) -> Result<(), Errno> {
        const SEND: u32 = RecvFlags::WAITALL.bits() | SendFlags::NOSIGNAL.bits();
        let sqe = match order {
            Order::Accept { listener, multi } => {
                let sqe = if multi { Sqe::accept_multi(Target::Fd(listener)) } else { Sqe::accept(Target::Fd(listener)) };
                sqe.user_data(ud(K_ACCEPT, 0))
            }
            Order::CancelAccept => quiet(Sqe::cancel(ud(K_ACCEPT, 0)), 0),
            Order::Open { slot, fd } => {
                self.install(slot, fd)?;
                recv(slot)
            }
            Order::Connect { slot, fd, addr, len } => {
                self.install(slot, fd)?;
                Sqe::connect(Target::Fixed(slot), addr, len).user_data(ud(K_CONNECT, slot))
            }
            Order::Recv { slot } => {
                self.cancelled.remove(slot);
                recv(slot)
            }
            Order::Send { slot, ptr, len } => Sqe::send(Target::Fixed(slot), ptr, len, SEND).user_data(ud(K_SEND, slot)),
            Order::SendMsg { slot, msg } => Sqe::sendmsg(Target::Fixed(slot), msg, SEND).user_data(ud(K_SEND, slot)),
            Order::CancelRecv { slot } => {
                self.cancelled.insert(slot);
                // Affamée, le noyau ne l'a plus : relancée pour être annulée, la fin vient de lui.
                if self.starving.remove(slot) {
                    self.push(&recv(slot))?;
                }
                quiet(Sqe::cancel(ud(K_RECV, slot)), slot)
            }
            Order::CancelSend { slot } => quiet(Sqe::cancel(ud(K_SEND, slot)), slot),
            Order::Close { slot } => {
                self.close_queued = true;
                quiet(Sqe::close(Target::Fixed(slot)), slot)
            }
            Order::Stop => return Ok(()),
        };
        self.push(&sqe)
    }

    /// Règle `fd` et le met dans `slot`. En échec, le slot reste vide : ce qui suit y finit en
    /// `EBADF`.
    fn install(&mut self, slot: Slot, fd: RawFd) -> Result<(), Errno> {
        // La pose est immédiate, un `close` du même slot encore en SQ fermerait le nouveau
        // socket.
        while self.close_queued && !self.ring.sq_is_empty() {
            self.submit()?;
        }
        self.close_queued = false;
        self.cancelled.remove(slot);
        tune_socket(fd);
        let _ = self.ring.register_files_update(slot, &[fd]);
        // SAFETY: descripteur donné par l'ordre, fermé une fois ; la table a le sien.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(())
    }

    fn push(&mut self, sqe: &Sqe) -> Result<(), Errno> {
        // SAFETY: tampons intacts jusqu'à la complétion (contrat d'`Order`).
        while unsafe { self.ring.push(sqe) }.is_err() {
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

/// Le noyau a encore un tampon à remplir.
fn buffers_left(provided: NonNull<AtomicU16>, taken: u16) -> bool {
    // SAFETY: anneau de tampons du worker, rendu après la fin du thread.
    unsafe { provided.as_ref() }.load(Ordering::Acquire) != taken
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
        K_CONNECT => Some(Completion::Connect { slot, res }),
        K_ACCEPT => Some(Completion::Accept { fd: res, more: cqe.more() }),
        K_RECV => Some(Completion::Recv { slot, res, bid: cqe.buffer(), buf_more: cqe.buffer_more(), more: cqe.more() }),
        K_SEND => Some(Completion::Send { slot, res }),
        _ => None,
    }
}

/// Réglages d'un socket accepté (RUNTIME_ARCH.md §4.1, §4.2).
pub fn tune_socket(fd: RawFd) {
    // SAFETY: fd ouvert par l'appelant pendant l'appel.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let opt = |name: &str, r: rustix::io::Result<()>| {
        if let Err(e) = r {
            radixox_lib::rx_eprintln!("[uring] setsockopt({name}) : {e}");
        }
    };
    // Sans Nagle : le p99.99 en pipeline passait de 43 ms à ~8 ms.
    opt("TCP_NODELAY", sockopt::set_tcp_nodelay(fd, true));
    // Client qui ne lit plus et ne ferme pas : le noyau coupe au bout de 60 s
    // (sinon un send resterait en vol à jamais).
    opt("TCP_USER_TIMEOUT", sockopt::set_tcp_user_timeout(fd, 60_000));
    opt("SO_KEEPALIVE", sockopt::set_socket_keepalive(fd, true));
    opt("TCP_KEEPIDLE", sockopt::set_tcp_keepidle(fd, Duration::from_secs(300)));
}
