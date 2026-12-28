//! Worker réseau sans io_uring : mêmes [`Order`], mêmes [`Completion`], mais le noyau dit
//! seulement ce qui est prêt et les appels sont faits ici (NET_THREADS_DESIGN.md §12.1).
//!
//! Chaque descripteur est ajouté une fois, en front (`EPOLLET`) : ce que le noyau annonce est
//! retenu dans les bits du slot jusqu'à `EAGAIN`. Pas d'autre `epoll_ctl`, et un manque de
//! tampons ne réveille pas en boucle. Un ordre ne fait que changer ces bits ; les appels
//! viennent après, tant que la file de complétions a de la place.

use core::ptr::NonNull;

use rustix::event::epoll::{self, CreateFlags, Event, EventData, EventFlags};
use rustix::event::{EventfdFlags, Timespec, eventfd};
use rustix::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags, SocketFlags, sockopt};

use super::bell::Bell;
use super::net::{FULL_PAUSE_NS, Order, SPIN, Sizes, signal_master, tune_socket, wake_master};
use super::region::Region;
use super::slots::SlotSet;
use super::spsc::{Consumer, Producer};
use crate::ring::{BufRing, BufReader, transient};
use crate::tsc;
use crate::uring::{Completion, ECANCELED, Slot};

/// Événements pris par appel.
const EVENTS: usize = 128;
/// Connexions acceptées par tour au plus : les clients déjà là passent entre deux.
const ACCEPT_BURST: u32 = 32;
/// Octets d'un envoi au plus, pour que son résultat tienne dans un `i32` ; le cœur renvoie la
/// suite.
const SEND_MAX: u32 = 1 << 30;

/// Étiquettes d'événements qui ne sont pas des slots.
const WAKE: u64 = u64::MAX;
const LISTENER: u64 = u64::MAX - 1;
const SIGNAL: u64 = u64::MAX - 2;

/// Bits d'une connexion. Le noyau a annoncé des octets, la fin ou une erreur.
const READABLE: u32 = 1 << 0;
/// L'autre côté a fini ou coupé : lire jusqu'au bout, aucun front ne viendra plus.
const HUNG_UP: u32 = 1 << 1;
const WRITABLE: u32 = 1 << 2;
/// Réception lancée.
const RECV: u32 = 1 << 3;
const CANCEL_RECV: u32 = 1 << 4;
/// Envoi en cours : `ptr`, `len`, `sent`.
const SEND: u32 = 1 << 5;
/// `ptr` est un `struct msghdr`.
const MSG: u32 = 1 << 6;
const CANCEL_SEND: u32 = 1 << 7;
/// `connect` lancé, puis fini (`sent` : son erreur immédiate, 0 sinon).
const CONNECT: u32 = 1 << 8;
const CONNECTED: u32 = 1 << 9;

/// Connexion d'un slot ; tout à zéro : libre.
#[repr(C)]
#[derive(Clone, Copy)]
struct Conn {
    ptr: *const u8,
    len: u32,
    sent: u32,
    /// Descripteur + 1.
    fd: i32,
    bits: u32,
}

impl Conn {
    fn fd(&self) -> Option<RawFd> {
        (self.fd > 0).then_some(self.fd - 1)
    }

    fn has(&self, bits: u32) -> bool {
        self.bits & bits != 0
    }

    /// Lecture possible, à un tampon près.
    fn reads(&self) -> bool {
        self.has(RECV) && self.has(READABLE) && !self.has(CANCEL_RECV) && self.fd > 0
    }

    /// Autre chose à faire tout de suite.
    fn acts(&self) -> bool {
        let dead = self.fd == 0;
        self.has(CONNECTED) || self.has(RECV) && (dead || self.has(CANCEL_RECV)) || self.has(SEND) && (dead || self.has(CANCEL_SEND | WRITABLE))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Accept {
    Off,
    One,
    Multi,
    Cancelled,
}

pub struct Epoll {
    ep: OwnedFd,
    wake: OwnedFd,
    rx: Consumer<Order>,
    tx: Producer<Completion>,
    conns: NonNull<[Conn]>,
    /// Slots où [`Conn::reads`], où [`Conn::acts`].
    reads: SlotSet,
    acts: SlotSet,
    bufs: BufReader,
    accept: Accept,
    /// Socket d'écoute déjà dans `ep`, et le noyau y a annoncé quelqu'un.
    listener: Option<RawFd>,
    knocked: bool,
    events: NonNull<[Event; EVENTS]>,
}

/// Résultat d'un appel système brut.
fn check(r: usize) -> Result<usize, Errno> {
    let r = r as isize;
    if r < 0 { Err(Errno::from_raw_os_error(-r as i32)) } else { Ok(r as usize) }
}

fn ended(slot: Slot, res: i32) -> Completion {
    Completion::Recv { slot, res, bid: None, buf_more: false, more: false }
}

/// Ce que le métier touche d'un worker : son epoll et l'`eventfd` qui le réveille, fermés
/// après la fin du thread.
#[derive(Clone, Copy)]
pub struct Handle {
    ep: RawFd,
    wake: RawFd,
}

/// Le worker surveille aussi `signals` (`signalfd`) : [`signalled`](super::net::signalled).
pub fn watch_signals(h: Handle, signals: BorrowedFd) -> Result<(), Errno> {
    // SAFETY: epoll du worker, ouvert (contrat de `Handle`).
    let ep = unsafe { BorrowedFd::borrow_raw(h.ep) };
    epoll::add(ep, signals, EventData::new_u64(SIGNAL), EventFlags::IN | EventFlags::ET)
}

/// Réveille le worker.
pub fn ring(h: Handle) {
    // SAFETY: `eventfd` du worker, fermé après la fin du thread.
    let _ = rustix::io::write(unsafe { BorrowedFd::borrow_raw(h.wake) }, &1u64.to_ne_bytes());
}

impl Epoll {
    pub fn cost(slots: u32) -> usize {
        Region::cost::<Conn>(slots as usize + 1) + Region::cost::<[Event; EVENTS]>(1) + 2 * SlotSet::cost(slots)
    }

    pub fn new(region: &mut Region, sizes: &Sizes, bufs: &BufRing, rx: Consumer<Order>, tx: Producer<Completion>) -> Result<Self, Errno> {
        let ep = epoll::create(CreateFlags::CLOEXEC)?;
        let wake = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        // en front : jamais relu, chaque écriture réveille
        epoll::add(&ep, &wake, EventData::new_u64(WAKE), EventFlags::IN | EventFlags::ET)?;
        // un de plus que la table, comme `SlotSet`
        let n = sizes.slots as usize + 1;
        let conns = NonNull::slice_from_raw_parts(region.take::<Conn>(n).ok_or(Errno::NOMEM)?, n);
        let events = region.take::<[Event; EVENTS]>(1).ok_or(Errno::NOMEM)?;
        let mut set = || SlotSet::new(region, sizes.slots).ok_or(Errno::NOMEM);
        Ok(Self {
            ep,
            wake,
            rx,
            tx,
            conns,
            reads: set()?,
            acts: set()?,
            bufs: bufs.reader(),
            accept: Accept::Off,
            listener: None,
            knocked: false,
            events,
        })
    }

    pub fn handle(&self) -> Handle {
        Handle { ep: self.ep.as_raw_fd(), wake: self.wake.as_raw_fd() }
    }

    /// Rend `Ok` sur [`Order::Stop`].
    pub fn serve(&mut self, bell: &Bell) -> Result<(), Errno> {
        loop {
            let mut busy = false;
            while let Some(order) = self.rx.pop() {
                if matches!(order, Order::Stop) {
                    return Ok(());
                }
                self.obey(order);
                busy = true;
            }
            if busy {
                self.rx.release();
            }
            let (any, full) = self.work();
            if any {
                self.tx.publish();
                wake_master();
            }
            if full {
                let _ = rustix::thread::nanosleep(&rustix::time::Timespec { tv_sec: 0, tv_nsec: FULL_PAUSE_NS });
                continue;
            }
            busy |= any | self.poll(Some(&Timespec { tv_sec: 0, tv_nsec: 0 }))?;
            if busy || self.spin() {
                continue;
            }
            bell.announce();
            if self.rx.is_empty() && !self.can_read() {
                self.poll(None)?;
            }
            bell.awake();
        }
    }

    fn spin(&mut self) -> bool {
        let end = tsc::Deadline::after(SPIN);
        loop {
            if !self.rx.is_empty() || self.can_read() {
                return true;
            }
            if end.passed() {
                return false;
            }
            core::hint::spin_loop();
        }
    }

    fn can_read(&self) -> bool {
        !self.reads.is_empty() && self.bufs.any()
    }

    /// Prend ce que le noyau annonce ; vrai s'il y avait quelque chose.
    fn poll(&mut self, timeout: Option<&Timespec>) -> Result<bool, Errno> {
        // SAFETY: dans la région, à zéro au départ (valide), à nous seuls.
        let events = unsafe { self.events.as_mut() };
        let n = match epoll::wait(&self.ep, &mut events[..], timeout) {
            Ok(n) => n,
            Err(e) if transient(e) => 0,
            Err(e) => return Err(e),
        };
        for i in 0..n {
            // SAFETY: idem ; rendu avant de toucher au reste.
            let Event { flags, data } = unsafe { self.events.as_ref() }[i];
            match data.u64() {
                WAKE => {}
                LISTENER => self.knocked = true,
                SIGNAL => signal_master(),
                slot => {
                    let slot = slot as Slot;
                    let c = self.conn(slot);
                    let gone = flags.intersects(EventFlags::RDHUP | EventFlags::HUP | EventFlags::ERR);
                    if gone || flags.contains(EventFlags::IN) {
                        c.bits |= READABLE;
                    }
                    if gone {
                        c.bits |= HUNG_UP;
                    }
                    if flags.intersects(EventFlags::OUT | EventFlags::HUP | EventFlags::ERR) {
                        c.bits |= WRITABLE;
                        if c.has(CONNECT) {
                            c.bits |= CONNECTED;
                        }
                    }
                    self.sort(slot);
                }
            }
        }
        Ok(n > 0)
    }

    fn conn(&mut self, slot: Slot) -> &mut Conn {
        // SAFETY: dans la région, à zéro au départ (valide), à nous seuls.
        let conns = unsafe { self.conns.as_mut() };
        &mut conns[slot as usize]
    }

    /// Remet `slot` dans les bons ensembles après un changement de ses bits.
    fn sort(&mut self, slot: Slot) {
        let c = *self.conn(slot);
        for (set, on) in [(&mut self.reads, c.reads()), (&mut self.acts, c.acts())] {
            if on {
                set.insert(slot);
            } else {
                set.remove(slot);
            }
        }
    }

    // ── Ordres : des bits, pas d'E/S sur les connexions ─────────────────────

    fn obey(&mut self, order: Order) {
        let (slot, on) = match order {
            Order::Accept { listener, multi } => {
                self.listen(listener);
                self.accept = if multi { Accept::Multi } else { Accept::One };
                return;
            }
            Order::CancelAccept => {
                if self.accept != Accept::Off {
                    self.accept = Accept::Cancelled;
                }
                return;
            }
            Order::Open { slot, fd } => {
                self.install(slot, fd, 0);
                (slot, RECV)
            }
            Order::Connect { slot, fd, addr, len } => {
                self.connect(slot, fd, addr, len);
                (slot, 0)
            }
            Order::Recv { slot } => (slot, RECV),
            Order::Send { slot, ptr, len } => {
                let c = self.conn(slot);
                (c.ptr, c.len, c.sent) = (ptr, len, 0);
                (slot, SEND)
            }
            Order::SendMsg { slot, msg } => {
                let c = self.conn(slot);
                (c.ptr, c.len, c.sent) = (msg, 0, 0);
                (slot, SEND | MSG)
            }
            // déjà finis : rien à annuler
            Order::CancelRecv { slot } => (slot, if self.conn(slot).has(RECV) { CANCEL_RECV } else { 0 }),
            Order::CancelSend { slot } => (slot, if self.conn(slot).has(SEND) { CANCEL_SEND } else { 0 }),
            Order::Close { slot } => {
                self.close(slot);
                (slot, 0)
            }
            Order::Stop => return,
        };
        self.conn(slot).bits |= on;
        self.sort(slot);
    }

    fn listen(&mut self, fd: RawFd) {
        if self.listener == Some(fd) {
            return;
        }
        // SAFETY: socket d'écoute du métier, ouvert plus longtemps que le worker.
        let l = unsafe { BorrowedFd::borrow_raw(fd) };
        let _ = fcntl_getfl(l).and_then(|f| fcntl_setfl(l, f | OFlags::NONBLOCK));
        let _ = epoll::add(&self.ep, l, EventData::new_u64(LISTENER), EventFlags::IN | EventFlags::ET);
        self.listener = Some(fd);
        self.knocked = true;
    }

    /// Règle `fd`, le met dans `slot` et le surveille. En échec le slot reste vide : ce qui suit
    /// y finit en `EBADF`.
    fn install(&mut self, slot: Slot, fd: RawFd, bits: u32) {
        // SAFETY: descripteur donné par l'ordre, à nous.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let fits = (slot as usize) < self.conns.len() - 1;
        let on = EventFlags::IN | EventFlags::OUT | EventFlags::RDHUP | EventFlags::ET;
        let ok = fits && epoll::add(&self.ep, &fd, EventData::new_u64(slot as u64), on).is_ok();
        let c = self.conn(slot);
        // un envoi s'essaie tout de suite ; une lecture attend l'annonce
        *c = Conn { ptr: core::ptr::null(), len: 0, sent: 0, fd: 0, bits };
        if ok {
            tune_socket(fd.as_raw_fd());
            self.conn(slot).fd = rustix::fd::IntoRawFd::into_raw_fd(fd) + 1;
        }
    }

    /// `connect` d'abord : un socket pas encore lancé s'annoncerait fini.
    fn connect(&mut self, slot: Slot, fd: RawFd, addr: *const u8, len: u32) {
        // SAFETY: descripteur donné par l'ordre, ouvert pendant l'appel.
        let s = unsafe { BorrowedFd::borrow_raw(fd) };
        let _ = fcntl_getfl(s).and_then(|f| fcntl_setfl(s, f | OFlags::NONBLOCK));
        // SAFETY: adresse intacte jusqu'à la complétion (contrat d'`Order`).
        let r = check(unsafe { sc::syscall!(CONNECT, fd, addr, len) });
        self.install(slot, fd, CONNECT);
        let c = self.conn(slot);
        let failed = match r {
            Ok(_) | Err(Errno::INPROGRESS) if c.fd > 0 => return,
            Ok(_) | Err(Errno::INPROGRESS) => Errno::BADF,
            Err(e) => e,
        };
        c.sent = failed.raw_os_error() as u32;
        c.bits |= CONNECTED;
    }

    /// Fermer le retire aussi de `ep`.
    fn close(&mut self, slot: Slot) {
        let c = self.conn(slot);
        if let Some(fd) = c.fd() {
            // SAFETY: à nous depuis `install`, fermé une fois.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        *c = Conn { ptr: core::ptr::null(), len: 0, sent: 0, fd: 0, bits: 0 };
    }

    // ── Appels ──────────────────────────────────────────────────────────────

    /// Un appel au plus par slot et par genre. Rend : des complétions sont écrites ; la file est
    /// pleine.
    fn work(&mut self) -> (bool, bool) {
        let mut any = false;
        for _ in 0..ACCEPT_BURST {
            if !(self.accept == Accept::Cancelled || self.accept != Accept::Off && self.knocked) {
                break;
            }
            if !self.tx.has_room() {
                return (any, true);
            }
            any |= self.accept().is_some_and(|c| self.tx.push(c).is_ok());
        }
        let mut at = 0;
        while let Some(slot) = self.acts.next(at) {
            if !self.tx.has_room() {
                return (any, true);
            }
            any |= self.act(slot).is_some_and(|c| self.tx.push(c).is_ok());
            self.sort(slot);
            at = slot + 1;
        }
        at = 0;
        while self.bufs.any()
            && let Some(slot) = self.reads.next(at)
        {
            if !self.tx.has_room() {
                return (any, true);
            }
            any |= self.recv(slot).is_some_and(|c| self.tx.push(c).is_ok());
            self.sort(slot);
            at = slot + 1;
        }
        (any, false)
    }

    fn accept(&mut self) -> Option<Completion> {
        if self.accept == Accept::Cancelled {
            self.accept = Accept::Off;
            return Some(Completion::Accept { fd: -ECANCELED, more: false });
        }
        // SAFETY: comme dans `listen`.
        let l = unsafe { BorrowedFd::borrow_raw(self.listener?) };
        let fd = match rustix::net::accept_with(l, SocketFlags::CLOEXEC) {
            Ok(fd) => rustix::fd::IntoRawFd::into_raw_fd(fd),
            Err(Errno::AGAIN) => {
                self.knocked = false;
                return None;
            }
            Err(e) if transient(e) => return None,
            Err(e) => -e.raw_os_error(),
        };
        // une erreur arrête l'accept continu, comme io_uring
        let more = self.accept == Accept::Multi && fd >= 0;
        if !more {
            self.accept = Accept::Off;
        }
        Some(Completion::Accept { fd, more })
    }

    /// Une chose à faire de `slot` : connexion finie, réception arrêtée, envoi.
    fn act(&mut self, slot: Slot) -> Option<Completion> {
        let c = self.conn(slot);
        if c.has(CONNECTED) {
            let res = match (c.sent, c.fd()) {
                (0, Some(fd)) => {
                    // SAFETY: descripteur du slot, ouvert.
                    match sockopt::socket_error(unsafe { BorrowedFd::borrow_raw(fd) }) {
                        Ok(Ok(())) => 0,
                        Ok(Err(e)) | Err(e) => -e.raw_os_error(),
                    }
                }
                (e, _) => -(e as i32),
            };
            c.bits &= !(CONNECT | CONNECTED);
            return Some(Completion::Connect { slot, res });
        }
        if c.has(RECV) && (c.fd == 0 || c.has(CANCEL_RECV)) {
            let res = if c.has(CANCEL_RECV) { -ECANCELED } else { -Errno::BADF.raw_os_error() };
            c.bits &= !(RECV | CANCEL_RECV);
            return Some(ended(slot, res));
        }
        let res = send(c)?;
        c.bits &= !(SEND | MSG | CANCEL_SEND);
        Some(Completion::Send { slot, res })
    }

    /// Un `recv` à la suite dans le tampon courant.
    fn recv(&mut self, slot: Slot) -> Option<Completion> {
        let (bid, ptr, room) = self.bufs.space()?;
        let c = self.conn(slot);
        let fd = c.fd()?;
        // SAFETY: place libre d'un tampon fourni, au worker jusqu'à ce qu'il le rende.
        let r = check(unsafe { sc::syscall!(RECVFROM, fd, ptr, room, RecvFlags::DONTWAIT.bits(), 0, 0) });
        let n = match r {
            Ok(0) => 0,
            Ok(n) => {
                // Tout pris, et l'autre n'a pas fini : la suite s'annoncera.
                if n < room as usize && !c.has(HUNG_UP) {
                    c.bits &= !READABLE;
                }
                let buf_more = self.bufs.took(n as u32);
                return Some(Completion::Recv { slot, res: n as i32, bid: Some(bid), buf_more, more: true });
            }
            Err(Errno::AGAIN) => {
                c.bits &= !READABLE;
                return None;
            }
            Err(Errno::INTR) => return None,
            Err(e) => -e.raw_os_error(),
        };
        c.bits &= !RECV;
        Some(ended(slot, n))
    }
}

/// Avance l'envoi de `c` d'un appel ; son résultat quand il est fini.
fn send(c: &mut Conn) -> Option<i32> {
    const FLAGS: u32 = SendFlags::DONTWAIT.bits() | SendFlags::NOSIGNAL.bits();
    // ce qui est parti compte, même si la suite échoue ou est annulée
    let stopped = |c: &Conn, e: i32| Some(if c.sent > 0 { c.sent as i32 } else { -e });
    if c.has(CANCEL_SEND) {
        return stopped(c, ECANCELED);
    }
    let Some(fd) = c.fd() else { return stopped(c, Errno::BADF.raw_os_error()) };
    let len = c.len.min(SEND_MAX);
    // SAFETY: octets et en-tête intacts jusqu'à la complétion (contrat d'`Order`).
    let r = check(unsafe {
        if c.has(MSG) {
            sc::syscall!(SENDMSG, fd, c.ptr, FLAGS)
        } else {
            sc::syscall!(SENDTO, fd, c.ptr.add(c.sent as usize), len - c.sent, FLAGS, 0, 0)
        }
    });
    match r {
        // en morceaux : le cœur reprend lui-même un envoi partiel
        Ok(n) if c.has(MSG) => Some(n as i32),
        Ok(n) => {
            c.sent += n as u32;
            (c.sent >= len).then_some(c.sent as i32)
        }
        Err(Errno::AGAIN) => {
            c.bits &= !WRITABLE;
            None
        }
        Err(Errno::INTR) => None,
        Err(e) => stopped(c, e.raw_os_error()),
    }
}

impl Drop for Epoll {
    fn drop(&mut self) {
        for slot in 0..self.conns.len() {
            self.close(slot as Slot);
        }
    }
}
