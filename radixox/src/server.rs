//! Serveur RESP sur la boucle io_uring maison, sans runtime (RUNTIME_ARCH.md), sans
//! `std` : la logique vit dans le cœur sans I/O ([`crate::uring::Core`]) ; ce module ne
//! fait que la traduction `Op` → SQE, CQE → `Completion`, plus l'attente, la
//! configuration (`RADIXOX_*`, lue par `radixox_lib::sys::env`) et les signaux.
//! Les binaires (`radixox` sous `std`, `radixox-nostd` sans) appellent [`main`].
//!
//! Accept, recv multishot sur anneau incrémental, send, toutes les commandes,
//! parquage (KEYS, UNLINK), BGSAVE et SAVE, Pub/Sub, timers (évicteur,
//! inactivité), arrêt sur signal avec save (`signalfd`).

#[allow(unused_imports)]
use crate::prelude::*;

use core::time::Duration;

use oxidart::OxidArt;
use radixox_lib::sys::{self, Instant};
use radixox_lib::{rx_eprintln, rx_println};
use rustix::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags, SocketAddrAny, sockopt};

use crate::error::{Error, Result};
use crate::exec::fs_task::StepRef;
use crate::exec::{aof, autosave};
use crate::ring::{self, BufRing, Cqe, Ring, Sqe, Target, WaitArgs, flags as sqf, transient};
use crate::tsc;
use crate::uring::{self, Bid, Completion, Config, Core, Op, Slot};
use crate::workers::bell::Sleeper;
use crate::workers::files::{Call, FileDone, FileOrder, FileThread};
use crate::workers::net::{self, Engine, Order, Pool};
use crate::workers::spsc::Full;

/// Configuration de démarrage (`/proc/self/environ`, lu une fois).
fn env(name: &str) -> Option<&'static str> {
    sys::env(name)
}

/// Groupe de tampons du recv multishot.
const BGID: u16 = 0;
const SQ_ENTRIES: u32 = 4096;
const CQ_ENTRIES: u32 = 16384;
/// Tranches de lot par tour au plus (une tranche = `Config::batch_cmds`).
const MAX_SLICES: u32 = 32;

// ── user_data : kind << 32 | slot (RUNTIME_ARCH.md §3) ──────────────────────

const K_ACCEPT: u64 = 1;
const K_RECV: u64 = 2;
const K_SEND: u64 = 3;
const K_CANCEL: u64 = 4;
const K_CLOSE: u64 = 5;
const K_SIGNAL: u64 = 6;
const K_FILE: u64 = 7;
const K_JWRITE: u64 = 8;
const K_JSYNC: u64 = 9;
const K_CONNECT: u64 = 10;
const K_FS: u64 = 11;
/// `ftruncate` à la fin logique avant le fsync d'un fichier écrit en `O_DIRECT` : CQE
/// seulement en cas d'échec (le fsync lié est alors annulé et le signale).
const K_TRUNC: u64 = 12;
/// Écriture d'un BGSAVE ; plusieurs en vol : leur emplacement (`lane`) est dans les bits
/// 8.. du genre (`user_data` distinct par écriture).
const K_FILE_W: u64 = 13;
/// Un worker d'I/O nous a réveillés.
const K_BELL: u64 = 14;
const KIND_BITS: u64 = 0xff;

fn ud(kind: u64, slot: Slot) -> u64 {
    kind << 32 | slot as u64
}

// ── Anneau de tampons fournis (incrémental) ─────────────────────────────────

fn new_buf_ring(ring: &Ring, count: Bid) -> Result<BufRing> {
    BufRing::new(ring, count, BGID)
        .map_err(|e| Error::new(Some(e.into()), format!("anneau de tampons incrémental refusé ({e}) : noyau 6.12 ou plus récent requis")))
}

// ── Workers d'I/O (RUNTIME_ARCH.md §6.6) ────────────────────────────────────

/// Workers d'I/O au plus.
const IO_THREADS_MAX: u8 = 16;

/// Worker qui accepte les connexions ; le métier choisit ensuite celui qui les sert.
const ACCEPT_WORKER: usize = 0;

/// Tous les sockets sont aux workers ; le reste (fichiers, signaux) est dans notre anneau.
struct Net {
    pool: Pool,
    /// Anneau de chaque slot : 0 le nôtre, `w + 1` celui du worker `w`. Une copie de
    /// [`Core::io_group`] : un `Close` arrive ici quand le cœur a peut-être déjà resservi le slot.
    io: Vec<u8>,
}

impl Net {
    fn start(workers: u8, cfg: &Config, engine: Engine) -> Result<Self> {
        let pool = Pool::start(workers as usize, net::Sizes::new(cfg.max_conn, cfg.bufs), engine)
            .map_err(|e| Error::new(Some(e.into()), format!("workers d'I/O : {e}")))?;
        Ok(Self { pool, io: vec![0; cfg.max_conn as usize] })
    }

    /// Confie `op` au worker de sa connexion, ou la rend si elle est à nous.
    fn delegate(&mut self, core: &mut Core, listener: RawFd, op: Op) -> Result<Option<Op>> {
        let accept = match op {
            Op::AcceptMulti => Some(Order::Accept { listener, multi: true }),
            Op::AcceptOne => Some(Order::Accept { listener, multi: false }),
            Op::CancelAccept => Some(Order::CancelAccept),
            _ => None,
        };
        if let Some(order) = accept {
            self.pool.order(ACCEPT_WORKER, order)?;
            return Ok(None);
        }
        let slot = match op {
            Op::Install { slot, .. } => {
                self.io[slot as usize] = core.io_group(slot);
                slot
            }
            Op::RecvMulti { slot }
            | Op::Send { slot }
            | Op::SendMsg { slot }
            | Op::CancelRecv { slot }
            | Op::CancelSend { slot }
            | Op::Close { slot } => slot,
            _ => return Ok(Some(op)),
        };
        let Some(w) = self.io[slot as usize].checked_sub(1) else { return Ok(Some(op)) };
        let order = match op {
            Op::Install { slot, fd } => Order::Open { slot, fd },
            Op::RecvMulti { slot } => Order::Recv { slot },
            // Tampon, en-tête et iovecs restent intacts jusqu'à la complétion (invariant du
            // cœur).
            Op::Send { slot } => {
                let buf = core.pending_send(slot);
                Order::Send { slot, ptr: buf.as_ptr(), len: buf.len() as u32 }
            }
            Op::SendMsg { slot } => Order::SendMsg { slot, msg: core.pending_msg(slot) },
            Op::CancelRecv { slot } => Order::CancelRecv { slot },
            Op::CancelSend { slot } => Order::CancelSend { slot },
            Op::Close { slot } => Order::Close { slot },
            op => return Ok(Some(op)),
        };
        self.pool.order(w as usize, order)?;
        Ok(None)
    }

    /// Connexion sortante, confiée à l'anneau `io` ([`Core::io_group`], jamais le nôtre).
    fn connect(&mut self, io: u8, order: Order) -> Result<()> {
        if let Order::Connect { slot, .. } = order {
            self.io[slot as usize] = io;
        }
        Ok(self.pool.order(io as usize - 1, order)?)
    }
}

/// Threads de fichiers (`workers/files.rs`) à la place d'io-wq.
struct Files {
    /// Écritures et fsync des saves : une grosse écriture n'y retarde pas un fsync de l'AOF.
    saves: FileThread,
    /// Suites de fichiers (création, renommage, suppression, réservation) : plusieurs ms
    /// chacune, pendant lesquelles les correctifs d'une save n'auraient plus de tampon et les
    /// écritures des clients attendraient.
    suites: FileThread,
    /// Écritures du journal, et le fsync lié à l'une d'elles (`continuous`), si l'AOF est activé.
    journal: Option<FileThread>,
    /// Autres fsync du journal : sur le thread des écritures, un fsync lent n'en laissait passer
    /// qu'une par fsync, et les clients attendaient (NET_THREADS_DESIGN.md §12.2). Ils ne
    /// couvrent que des écritures finies : rien à ordonner entre les deux threads.
    syncs: Option<FileThread>,
    /// La dernière écriture du journal est liée au fsync qui vient.
    linked: bool,
}

impl Files {
    fn start(aof: bool) -> Result<Self> {
        let start = || FileThread::start().map_err(|e| Error::new(Some(e.into()), format!("thread de fichiers : {e}")));
        let journal = || if aof { start().map(Some) } else { Ok(None) };
        Ok(Self { saves: start()?, suites: start()?, journal: journal()?, syncs: journal()?, linked: false })
    }

    fn each(&mut self) -> impl Iterator<Item = &mut FileThread> {
        [&mut self.saves, &mut self.suites].into_iter().chain(&mut self.journal).chain(&mut self.syncs)
    }

    fn poll(&mut self) -> Option<FileDone> {
        self.each().find_map(FileThread::poll)
    }

    /// File pleine : l'ordre est rendu.
    fn order(&mut self, user_data: u64, call: Call) -> core::result::Result<(), Full<FileOrder>> {
        let kind = (user_data >> 32) & KIND_BITS;
        let t = match kind {
            K_JSYNC if !self.linked => self.syncs.as_mut().unwrap_or(&mut self.suites),
            K_JWRITE | K_JSYNC => self.journal.as_mut().unwrap_or(&mut self.suites),
            K_FS => &mut self.suites,
            _ => &mut self.saves,
        };
        t.order(FileOrder { user_data, call })?;
        if matches!(kind, K_JWRITE | K_JSYNC) {
            self.linked = matches!(call, Call::Write { link: true, .. });
        }
        Ok(())
    }
}

/// `RADIXOX_FILE_THREADS=yes` : fichiers sur nos threads au lieu d'io_uring.
fn file_threads() -> bool {
    env_yes("RADIXOX_FILE_THREADS", false)
}

/// `RADIXOX_IO_THREADS` : nombre de workers d'I/O (0 par défaut).
fn io_threads() -> Result<u8> {
    let Some(v) = env("RADIXOX_IO_THREADS").map(str::trim).filter(|v| !v.is_empty()) else { return Ok(0) };
    let n = v
        .parse::<u8>()
        .ok()
        .filter(|&n| n <= IO_THREADS_MAX)
        .ok_or_else(|| Error::msg(format!("RADIXOX_IO_THREADS : {v:?} (attendu 0 à {IO_THREADS_MAX})")))?;
    // Ces modes déplacent aussi les sends et recv de notre anneau : l'un ou l'autre.
    let other = ["RADIXOX_SQPOLL_CPU", "RADIXOX_SEND_ASYNC", "RADIXOX_RECV_ASYNC"]
        .into_iter()
        .find(|k| if *k == "RADIXOX_SQPOLL_CPU" { env(k).is_some() } else { env_yes(k, false) });
    match other {
        Some(k) if n > 0 => Err(Error::msg(format!("RADIXOX_IO_THREADS et {k} : l'un ou l'autre"))),
        _ => Ok(n),
    }
}

/// Moteur d'E/S et nombre de workers réseau. `RADIXOX_IO_ENGINE` : `io_uring`, `epoll` (pas
/// d'io_uring du tout : au moins un worker, fichiers sur des threads), ou absent : io_uring
/// s'il s'ouvre, sinon epoll.
fn io_engine(workers: u8) -> Result<(Engine, u8)> {
    let epoll = (Engine::Epoll, workers.max(1));
    // réglages de l'anneau : les ignorer en silence tromperait
    let ring_only = ["RADIXOX_SQPOLL_CPU", "RADIXOX_SEND_ASYNC", "RADIXOX_RECV_ASYNC"].into_iter().find(|k| env(k).is_some_and(|v| !v.trim().is_empty()));
    match env("RADIXOX_IO_ENGINE").map(str::trim) {
        Some("io_uring") => probe_ring().map(|()| (Engine::Uring, workers)),
        Some("epoll") => match ring_only {
            Some(k) => Err(Error::msg(format!("RADIXOX_IO_ENGINE=epoll et {k} : l'un ou l'autre"))),
            None => Ok(epoll),
        },
        None | Some("") => match probe_ring() {
            Ok(()) => Ok((Engine::Uring, workers)),
            Err(e) if ring_only.is_some() => Err(e),
            Err(e) => {
                rx_eprintln!("WARNING: {e}");
                rx_eprintln!("WARNING: repli sur epoll (RADIXOX_IO_ENGINE=io_uring pour refuser de démarrer ainsi)");
                Ok(epoll)
            }
        },
        Some(v) => Err(Error::msg(format!("RADIXOX_IO_ENGINE : {v:?} (attendu io_uring ou epoll)"))),
    }
}

/// io_uring s'ouvre et sait faire ce qu'on lui demande (noyau 6.12).
fn probe_ring() -> Result<()> {
    let ring = build_ring(None)?;
    let bufs = new_buf_ring(&ring, 1)?;
    // l'anneau d'abord : le noyau lit les tampons
    drop(ring);
    drop(bufs);
    Ok(())
}

/// CPU des workers : `RADIXOX_IO_CPUS` (« 1,2 » : un par worker, en boucle) ; sinon, si le
/// métier est épinglé, tous les autres CPU de `all` (le masque d'avant), jamais le sien.
fn place_workers(pool: &Pool, workers: u8, all: &rustix::thread::CpuSet) {
    place((0..workers as usize).map(|w| pool.tid(w)), "RADIXOX_IO_CPUS", all)
}

/// Un CPU de la liste `var` par thread de `tids`.
fn place(tids: impl Iterator<Item = i32>, var: &str, all: &rustix::thread::CpuSet) {
    use rustix::thread::{CpuSet, Pid, sched_setaffinity};
    let given: Vec<usize> = env(var)
        .map(|v| v.split(',').filter_map(|c| c.trim().parse().ok()).filter(|&c| c < CpuSet::MAX_CPU).collect())
        .unwrap_or_default();
    let pinned = env("RADIXOX_CPU_PIN").and_then(|v| v.parse::<usize>().ok()).filter(|&c| c < CpuSet::MAX_CPU);
    for (w, tid) in tids.enumerate() {
        let mut set = CpuSet::new();
        if !given.is_empty() {
            set.set(given[w % given.len()]);
        } else if let Some(cpu) = pinned {
            set = *all;
            set.unset(cpu);
        } else {
            return;
        }
        if let Err(e) = sched_setaffinity(Pid::from_raw(tid), &set) {
            rx_eprintln!("[io] {var}, affinité du thread {w} : {e}");
        }
    }
}

// ── Serveur ─────────────────────────────────────────────────────────────────

struct Server {
    /// Workers d'I/O, s'il y en a : avant `core`, leur fin attend les opérations en vol.
    net: Option<Net>,
    /// Threads de fichiers, s'il y en a ; avant `core` aussi.
    files: Option<Files>,
    /// Sommeil dans l'anneau, réveillé aussi par nos threads.
    sleeper: Option<Sleeper<'static>>,
    /// `None` : io_uring interdit ou refusé. Workers epoll pour le réseau, threads pour les
    /// fichiers, sommeil sur futex (NET_THREADS_DESIGN.md §12).
    ring: Option<Ring>,
    bufring: Option<BufRing>,
    /// Sans anneau : fin de la fusion d'un BGSAVE attendue (mot, valeur, save).
    merge_wait: Option<(usize, u32, u32)>,
    /// CQE récoltées (réutilisé d'un tour à l'autre).
    cqes: Vec<Cqe>,
    core: Core,
    listener: OwnedFd,
    ops: Vec<Op>,
    no_iowait: bool,
    /// Sends délégués aux workers io-wq (`IOSQE_ASYNC`, RUNTIME_ARCH.md §6.4).
    send_async: bool,
    /// Recv simples délégués aux workers io-wq au lieu du multishot
    /// (`RADIXOX_RECV_ASYNC`, RUNTIME_ARCH.md §6.4) : la réception TCP et la copie
    /// dans nos tampons tournent sur le worker.
    recv_async: bool,
    /// Écritures du dump sur io-wq, épinglé hors de notre cœur (`RADIXOX_FILE_CPUS`).
    file_async: bool,
    /// Attente groupée (RUNTIME_ARCH.md §12.5) : le noyau attend `want` complétions
    /// pendant au plus `µs` avant de rendre la main pour une seule.
    min_wait: MinWait,
    /// Anneau en SQPOLL (`RADIXOX_SQPOLL_CPU`, RUNTIME_ARCH.md §6.4 bis) : un thread
    /// noyau lit la SQ et fait tourner nos recv ; sans `DEFER_TASKRUN`, les CQE
    /// arrivent dans la CQ sans `enter` de notre part.
    sqpoll: bool,
    /// SQPOLL : au repos, la boucle surveille la CQ pendant au plus cette durée
    /// avant de s'endormir dans `enter` (`RADIXOX_SQPOLL_SPIN_US`). Sinon chaque
    /// CQE coûte au thread SQPOLL un réveil de la boucle.
    spin: Duration,
    /// `signalfd` de SIGINT / SIGTERM (save à l'arrêt).
    signals: Option<Signals>,
    /// Adresses des `connect` en vol (liens de réplication) : lues par le
    /// noyau jusqu'au CQE.
    connects: hashbrown::HashMap<Slot, Box<SocketAddrAny>>,
    /// Écritures de fichiers en `O_DIRECT` (`direct.rs`).
    direct: crate::direct::Direct,
    /// Signal d'arrêt reçu (`true` : save à l'arrêt) : traité en fin de récolte.
    stop: Option<bool>,
    /// Un `close` de slot a été écrit en SQ depuis le dernier [`Server::settle_closes`].
    close_queued: bool,
}

/// Arrêt propre sur signal : la `signalfd` est lue par io_uring ; à réception,
/// SAVE bloquante puis sortie. Un second signal pendant la save sort tout de
/// suite.
struct Signals {
    fd: RawFd,
    /// `struct signalfd_siginfo` (128 octets), lu et ignoré.
    buf: Box<[u8; 128]>,
    /// Save à l'arrêt (sinon : seulement le flux de l'AOF sur disque).
    save: bool,
}

impl Signals {
    /// Save à l'arrêt : `RADIXOX_SAVE_ON_EXIT`, sinon `default` (des règles de
    /// save automatique sont actives : Redis sauve aussi à l'arrêt dans ce cas).
    /// Avec l'AOF, toujours installé : le flux en mémoire part sur disque.
    fn install(default: bool, aof: bool) -> Result<Option<Self>> {
        let save = env("RADIXOX_SAVE_ON_EXIT").map_or(default, |v| {
            matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        });
        if !save && !aof {
            return Ok(None);
        }
        sigprocmask(SIG_BLOCK, STOP_SIGNALS);
        // `signalfd4` en appel direct (absent de rustix).
        // SAFETY: masque valide pendant l'appel.
        let r = unsafe { sc::syscall!(SIGNALFD4, -1isize, &STOP_SIGNALS as *const u64, 8usize, SFD_CLOEXEC) } as isize;
        if r < 0 {
            return Err(Error::from(sys::OsError(-r as i32)));
        }
        Ok(Some(Self { fd: r as RawFd, buf: Box::new([0; 128]), save }))
    }

    fn fd(&self) -> BorrowedFd<'_> {
        // SAFETY: `signalfd` ouverte pour la vie du serveur.
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }

    /// Retire le signal annoncé : débloqué ensuite, il tuerait le processus.
    fn read(&mut self) {
        // SAFETY: comme dans `fd`.
        let _ = rustix::io::read(unsafe { BorrowedFd::borrow_raw(self.fd) }, &mut self.buf[..]);
    }

    fn read_sqe(&mut self) -> Sqe {
        Sqe::read(Target::Fd(self.fd), self.buf.as_mut_ptr(), 128).user_data(ud(K_SIGNAL, 0))
    }
}

// Signaux sans libc : masques du noyau sur 8 octets, bit `n - 1` pour le signal `n`.
const SIGINT: u32 = 2;
const SIGPIPE: u32 = 13;
const SIGTERM: u32 = 15;
const STOP_SIGNALS: u64 = (1 << (SIGINT - 1)) | (1 << (SIGTERM - 1));
const SIG_BLOCK: usize = 0;
const SIG_UNBLOCK: usize = 1;
/// `SFD_CLOEXEC` = `O_CLOEXEC`.
const SFD_CLOEXEC: usize = 0o2000000;

/// `rt_sigprocmask` du thread (le seul du processus).
fn sigprocmask(how: usize, mask: u64) {
    // SAFETY: masque valide pendant l'appel, ancien masque non demandé.
    unsafe { sc::syscall!(RT_SIGPROCMASK, how, &mask as *const u64, 0usize, 8usize) };
}

/// SIGPIPE ignoré, comme le fait le runtime de `std` : une écriture directe sur un
/// socket déjà fermé (`Op::Reject`) rend `EPIPE` au lieu de tuer le serveur. Pas de
/// gestionnaire, donc pas de trampoline `rt_sigreturn` à fournir.
fn ignore_sigpipe() {
    /// `struct kernel_sigaction` (x86_64) : gestionnaire, drapeaux, restaurateur, masque.
    #[repr(C)]
    struct KSigaction {
        handler: usize,
        flags: u64,
        restorer: usize,
        mask: u64,
    }
    const SIG_IGN: usize = 1;
    let act = KSigaction { handler: SIG_IGN, flags: 0, restorer: 0, mask: 0 };
    // SAFETY: structure valide pendant l'appel, ancienne action non demandée.
    unsafe { sc::syscall!(RT_SIGACTION, SIGPIPE as usize, &act as *const KSigaction, 0usize, 8usize) };
}

/// Signal reçu : flux de l'AOF sur disque, save si demandée, puis sortie.
/// La boucle ne lira plus la signalfd : SIGINT / SIGTERM débloqués, l'action par défaut
/// d'un second signal termine le processus tout de suite (sans gestionnaire).
fn exit_on_second_signal() {
    sigprocmask(SIG_UNBLOCK, STOP_SIGNALS);
}

fn shutdown(core: &mut Core, save: bool) -> ! {
    exit_on_second_signal();
    let e = try_shutdown(core, save);
    rx_eprintln!("[shutdown] {e}");
    sys::exit(1)
}

/// Flux de l'AOF sur disque, save si demandée, puis sortie. Rend l'erreur sans sortir.
fn try_shutdown(core: &mut Core, save: bool) -> String {
    if let Err(e) = core.flush_journal_sync() {
        return format!("échec de l'écriture de l'AOF : {e}");
    }
    if !save {
        sys::exit(0)
    }
    // Réplica en plein chargement : l'arbre est incomplet, ce qui est sur disque vaut mieux.
    if core.sync_loading() {
        rx_eprintln!("[shutdown] dump de synchronisation en cours de chargement : pas de save");
        sys::exit(0)
    }
    // BGSAVE en cours : abandonné (la save d'arrêt le remplace).
    core.abort_bgsave();
    match crate::exec::persist::save_sync(&mut core.art, crate::exec::persist::sync_level()) {
        Ok(st) => {
            rx_eprintln!(
                "[shutdown] {:.1} MB ({:.1} MB bruts) en {:.2?} (DFS {:.2?})",
                st.written as f64 / 1e6,
                st.raw as f64 / 1e6,
                st.total,
                st.walk
            );
            sys::exit(0)
        }
        Err(e) => format!("échec de la save : {e}"),
    }
}

impl Server {
    /// Traduit les opérations du cœur en SQE (ou en appels directs).
    fn submit_ops(&mut self) -> Result<()> {
        self.core.take_ops(&mut self.ops);
        let mut provided = false;
        for mut op in core::mem::take(&mut self.ops) {
            if let Some(net) = &mut self.net {
                match net.delegate(&mut self.core, self.listener.as_raw_fd(), op)? {
                    Some(ours) => op = ours,
                    None => continue,
                }
            }
            let sqe = match op {
                Op::AcceptMulti => Sqe::accept_multi(Target::Fd(self.listener.as_raw_fd())).user_data(ud(K_ACCEPT, 0)),
                Op::AcceptOne => Sqe::accept(Target::Fd(self.listener.as_raw_fd())).user_data(ud(K_ACCEPT, 0)),
                Op::CancelAccept => Sqe::cancel(ud(K_ACCEPT, 0)).flags(sqf::SKIP_SUCCESS).user_data(ud(K_CANCEL, 0)),
                Op::Install { slot, fd } => {
                    // Accept classique (§4.1) : réglages sur le fd, puis le socket
                    // passe dans la table des fichiers enregistrés et le fd est fermé.
                    let res = self.install(slot, fd)?;
                    if let Err(e) = res {
                        rx_eprintln!("[uring] installation du slot {slot} : {e}");
                        // Le cœur attend la fin du recv chaîné : on la simule.
                        self.core.complete(Completion::Recv { slot, res: -Errno::BADF.raw_os_error(), bid: None, buf_more: false, more: false });
                        continue;
                    }
                    self.recv_sqe(slot)
                }
                Op::Reject { fd, oom } => {
                    let msg: &[u8] = if oom {
                        b"-OOM command not allowed when used memory > 'maxmemory'.\r\n"
                    } else {
                        b"-ERR max number of clients reached\r\n"
                    };
                    // SAFETY: fd accepté, fermé juste après.
                    let _ = rustix::io::write(unsafe { BorrowedFd::borrow_raw(fd) }, msg);
                    close(fd);
                    continue;
                }
                Op::RecvMulti { slot } => self.recv_sqe(slot),
                Op::Send { slot } => {
                    // Le tampon reste intact jusqu'au CQE (invariant du cœur).
                    let buf = self.core.pending_send(slot);
                    let sqe = Sqe::send(Target::Fixed(slot), buf.as_ptr(), buf.len() as u32, RecvFlags::WAITALL.bits() | SendFlags::NOSIGNAL.bits())
                        .user_data(ud(K_SEND, slot));
                    // Délégué : la pile TCP de l'envoi tourne sur un worker io-wq,
                    // pas pendant notre `enter`.
                    if self.send_async { sqe.flags(sqf::ASYNC) } else { sqe }
                }
                Op::SendMsg { slot } => {
                    // En-tête et iovecs intacts jusqu'au CQE (invariant du cœur) ; même
                    // user_data qu'un send : une seule op d'envoi en vol par connexion.
                    let msg = self.core.pending_msg(slot);
                    let sqe = Sqe::sendmsg(Target::Fixed(slot), msg, RecvFlags::WAITALL.bits() | SendFlags::NOSIGNAL.bits())
                        .user_data(ud(K_SEND, slot));
                    if self.send_async { sqe.flags(sqf::ASYNC) } else { sqe }
                }
                Op::CancelRecv { slot } => Sqe::cancel(ud(K_RECV, slot)).flags(sqf::SKIP_SUCCESS).user_data(ud(K_CANCEL, slot)),
                Op::CancelSend { slot } => Sqe::cancel(ud(K_SEND, slot)).flags(sqf::SKIP_SUCCESS).user_data(ud(K_CANCEL, slot)),
                Op::Close { slot } => {
                    self.close_queued = true;
                    Sqe::close(Target::Fixed(slot)).flags(sqf::SKIP_SUCCESS).user_data(ud(K_CLOSE, slot))
                }
                // Numéro du BGSAVE dans le champ slot du user_data.
                Op::FileWrite { fd, off, save, lane } => {
                    // Le tampon reste intact jusqu'au CQE (invariant du BGSAVE) ; aligné et
                    // complété de zéros jusqu'au bloc : en `O_DIRECT` sans recopie.
                    let buf = self.core.pending_file_write(save, lane);
                    let (ptr, len) = (buf.as_ptr(), buf.len());
                    let user_data = ud(K_FILE_W | (lane as u64) << 8, save);
                    // Toujours en `O_DIRECT` : par le cache de pages, des centaines de Mio partaient
                    // d'un coup sur le disque et les `fsync` de l'AOF attendaient derrière.
                    // SAFETY: tampon du BGSAVE (`BgSave::writing`) : aligné, zéros après la
                    // fin jusqu'au bloc, intact jusqu'au CQE.
                    let direct = unsafe { self.direct.prepare_padded(user_data, fd, off, ptr, len) };
                    let write = if let Some((p, n, at)) = direct {
                        self.core.file_cache_add(self.direct.held(user_data));
                        (p, n, at)
                    } else {
                        // refusé par le système de fichiers
                        (ptr, len as u32, off)
                    };
                    let (ptr, len, off) = write;
                    if self.files.is_some() {
                        self.call(user_data, Call::Write { fd, ptr, len, off, link: false });
                        continue;
                    }
                    let sqe = Sqe::write(Target::Fd(fd), ptr, len, off).user_data(user_data);
                    // Sinon la copie dans le cache de pages se fait dans notre `enter`.
                    if self.file_async { sqe.flags(sqf::ASYNC) } else { sqe }
                }
                Op::FutexWait { addr, val, save } if self.ring.is_none() => {
                    self.merge_wait = Some((addr, val, save));
                    continue;
                }
                Op::FutexWait { addr, val, save } => Sqe::futex_wait(addr as *const u32, val).user_data(ud(K_FILE, save)),
                Op::FileSync { fd, save } if self.files.is_some() => {
                    let end = self.direct.take_end(fd);
                    self.call(ud(K_FILE, save), Call::Sync { fd, data: true, end });
                    continue;
                }
                Op::FileSync { fd, save } => {
                    let sqe = Sqe::fsync(Target::Fd(fd), ring::FSYNC_DATASYNC).user_data(ud(K_FILE, save));
                    match self.direct.take_end(fd) {
                        // dernier bloc complété de zéros : le fichier revient à sa taille
                        Some(end) => {
                            self.reserve_sqes(2)?;
                            let t = Sqe::ftruncate(Target::Fd(fd), end).flags(sqf::IO_LINK | sqf::SKIP_SUCCESS).user_data(ud(K_TRUNC, save));
                            self.push_sqe(&t)?;
                            sqe
                        }
                        None => sqe,
                    }
                }
                // Second canal de fichiers : le segment de l'AOF (DURABILITY_DESIGN.md §7.3).
                // Génération de l'écrivain dans le champ slot du user_data.
                Op::JournalWrite { fd, off, writer, link } => {
                    // Le tampon reste intact jusqu'au CQE (invariant de l'écrivain).
                    let buf = self.core.pending_journal_write(writer);
                    let user_data = ud(K_JWRITE, writer);
                    let (ptr, len, off) = self.file_write(user_data, fd, off, (buf.as_ptr(), buf.len()));
                    if self.files.is_some() {
                        self.call(user_data, Call::Write { fd, ptr, len, off, link });
                        continue;
                    }
                    let sqe = Sqe::write(Target::Fd(fd), ptr, len, off).user_data(user_data);
                    let sqe = if self.file_async { sqe.flags(sqf::ASYNC) } else { sqe };
                    if link {
                        // Le fsync lié suit dans la même soumission : une chaîne
                        // coupée par une SQ pleine laisserait le fsync partir seul.
                        self.reserve_sqes(2)?;
                        sqe.flags(sqf::IO_LINK)
                    } else {
                        sqe
                    }
                }
                Op::JournalSync { fd, writer } if self.files.is_some() => {
                    self.call(ud(K_JSYNC, writer), Call::Sync { fd, data: true, end: None });
                    continue;
                }
                Op::JournalSync { fd, writer } => {
                    let sqe = Sqe::fsync(Target::Fd(fd), ring::FSYNC_DATASYNC).user_data(ud(K_JSYNC, writer));
                    if self.file_async { sqe.flags(sqf::ASYNC) } else { sqe }
                }
                Op::ProvideBuf { bid } => {
                    self.provide(bid);
                    provided = true;
                    continue;
                }
                // Lien de réplication (DURABILITY_DESIGN.md §10) : socket créé ici,
                // installé dans le slot comme un accept, puis `connect` asynchrone.
                Op::Connect { slot, addr } => {
                    let sa = Box::new(SocketAddrAny::from(addr));
                    let fam = sa.address_family();
                    let fd = match rustix::net::socket_with(fam, rustix::net::SocketType::STREAM, rustix::net::SocketFlags::CLOEXEC, None) {
                        Ok(fd) => fd.into_raw_fd(),
                        Err(e) => {
                            self.core.complete(Completion::Connect { slot, res: -e.raw_os_error() });
                            continue;
                        }
                    };
                    let (ptr, len) = (sa.as_ptr().cast::<u8>(), sa.addr_len());
                    self.connects.insert(slot, sa);
                    if let Some(net) = &mut self.net {
                        net.connect(self.core.io_group(slot), Order::Connect { slot, fd, addr: ptr, len })?;
                        continue;
                    }
                    let res = self.install(slot, fd)?;
                    if let Err(e) = res {
                        self.connects.remove(&slot);
                        self.core.complete(Completion::Connect { slot, res: -e.raw_os_error() });
                        continue;
                    }
                    Sqe::connect(Target::Fixed(slot), ptr, len).user_data(ud(K_CONNECT, slot))
                }
                // Suites de fichiers (DURABILITY_DESIGN.md §8.6) : toujours sur un
                // worker io-wq (`IOSQE_ASYNC`), jamais dans notre `enter`.
                Op::Fs { id } => {
                    let Some(step) = self.core.fs_step(id) else { continue };
                    if self.files.is_some() {
                        let call = step_call(step);
                        self.call(ud(K_FS, id), call);
                        continue;
                    }
                    let cwd = rustix::fs::CWD.as_raw_fd();
                    let sqe = match step {
                        StepRef::Open { path, flags, mode } => Sqe::openat(cwd, path.as_ptr(), flags.bits(), mode.bits()),
                        StepRef::Fallocate { fd, off, len } => Sqe::fallocate(Target::Fd(fd), off, len),
                        StepRef::Fsync { fd, data } => Sqe::fsync(Target::Fd(fd), if data { ring::FSYNC_DATASYNC } else { 0 }),
                        StepRef::Write { fd, buf, off } => {
                            let len = buf.len().min(u32::MAX as usize) as u32;
                            Sqe::write(Target::Fd(fd), buf.as_ptr(), len, off)
                        }
                        StepRef::Ftruncate { fd, len } => Sqe::ftruncate(Target::Fd(fd), len),
                        StepRef::Rename { from, to } => Sqe::renameat(cwd, from.as_ptr(), cwd, to.as_ptr()),
                        StepRef::Unlink { path } => Sqe::unlinkat(cwd, path.as_ptr()),
                        StepRef::Close { fd } => Sqe::close(Target::Fd(fd)),
                    };
                    sqe.flags(sqf::ASYNC).user_data(ud(K_FS, id))
                }
            };
            self.push_sqe(&sqe)?;
        }
        if provided {
            self.bufring.iter().for_each(BufRing::publish);
        }
        // Les ordres du tour d'un coup, et un réveil par worker qui dort : chaque appelant
        // soumet l'anneau ensuite.
        if let Some(net) = &mut self.net {
            net.pool.flush(self.ring.as_mut());
        }
        self.files.iter_mut().flat_map(Files::each).for_each(FileThread::flush);
        Ok(())
    }

    /// Donne `call` à un thread de fichiers. File pleine (une dizaine d'ordres en vol
    /// d'ordinaire) : attend une réponse, jamais d'exécution sur place, l'ordre compte.
    fn call(&mut self, user_data: u64, call: Call) {
        while let Some(files) = &mut self.files
            && files.order(user_data, call).is_err()
        {
            files.each().for_each(FileThread::flush);
            match files.poll() {
                Some(d) => self.file_done(d.user_data, d.res),
                None => rustix::thread::sched_yield(),
            }
        }
    }

    /// Tampon de réception rendu à son anneau.
    fn provide(&mut self, bid: Bid) {
        let bufs = self.core.bufs_mut();
        let (ptr, len) = (bufs.ptr(bid), bufs.size());
        match (bufs.group(bid).checked_sub(1), &mut self.net) {
            (Some(w), Some(net)) => net.pool.provide(w, bid, ptr, len),
            _ => self.bufring.iter_mut().for_each(|b| b.push(bid, ptr, len)),
        }
    }

    /// Tous les tampons, au démarrage.
    fn provide_all(&mut self) {
        for bid in 0..self.core.bufs_mut().count() {
            self.provide(bid);
        }
        self.bufring.iter().for_each(BufRing::publish);
    }

    /// Écriture du journal, en `O_DIRECT` (rien dans le cache de pages : jamais relu en
    /// marche, et compté dans le cgroup), depuis un tampon aligné compté par le cœur jusqu'au CQE.
    /// Rend (tampon, longueur, offset) à écrire.
    fn file_write(&mut self, user_data: u64, fd: i32, off: u64, (ptr, len): (*const u8, usize)) -> (*const u8, u32, u64) {
        // SAFETY: tampon de l'écrivain, intact jusqu'au CQE (invariant du cœur) ; le cœur
        // n'est pas touché pendant ce temps.
        let buf = unsafe { core::slice::from_raw_parts(ptr, len) };
        if let Some(write) = self.direct.prepare(user_data, fd, off, buf) {
            self.core.file_cache_add(write.1 as u64);
            return write;
        }
        // refusé par le système de fichiers
        (buf.as_ptr(), buf.len() as u32, off)
    }

    /// Recv d'une connexion : multishot (défaut), ou simple sur io-wq. Le recv
    /// simple rend `more = false` à chaque CQE : le cœur le réarme comme un
    /// multishot terminé. Les deux choisissent leur tampon dans notre anneau.
    fn recv_sqe(&self, slot: Slot) -> Sqe {
        if self.recv_async {
            Sqe::recv_select(Target::Fixed(slot), BGID).flags(sqf::ASYNC).user_data(ud(K_RECV, slot))
        } else {
            Sqe::recv_multi(Target::Fixed(slot), BGID).user_data(ud(K_RECV, slot))
        }
    }

    /// Soumet et récolte sans attendre (`GETEVENTS` ajouté quand des complétions attendent,
    /// `Ring::submit`). Avec des workers, souvent rien : le réseau n'y passe plus.
    fn enter(&self) -> ring::Result<usize> {
        match &self.ring {
            Some(r) if self.net.is_none() || r.needs_enter() => r.submit(),
            _ => Ok(0),
        }
    }

    /// Soumet la SQ sans attendre ; un échec passager laisse les SQE en file.
    fn submit(&self) -> Result<()> {
        match self.enter() {
            Err(e) if !transient(e) => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Avant de poser un fichier dans un slot : les `close` écrits en SQ sont exécutés. La
    /// pose est immédiate (`register`), un `close` du même slot encore en file (connexion
    /// finie puis accept dans la même récolte) fermerait la nouvelle connexion.
    fn settle_closes(&mut self) -> Result<()> {
        if self.close_queued {
            while self.ring.as_ref().is_some_and(|r| !r.sq_is_empty()) {
                self.submit()?;
            }
            self.close_queued = false;
        }
        Ok(())
    }

    /// Règle `fd`, le met dans la table de l'anneau et le ferme.
    fn install(&mut self, slot: Slot, fd: RawFd) -> Result<ring::Result<()>> {
        net::tune_socket(fd);
        self.settle_closes()?;
        let res = self.ring.as_ref().map_or(Err(Errno::NOSYS), |r| r.register_files_update(slot, &[fd]).map(drop));
        close(fd);
        Ok(res)
    }

    /// Place pour `n` SQE consécutives (une chaîne liée) sans soumission entre.
    fn reserve_sqes(&mut self, n: usize) -> Result<()> {
        while self.ring.as_ref().is_some_and(|r| r.sq_capacity() - r.sq_len() < n) {
            self.submit()?;
        }
        Ok(())
    }

    fn push_sqe(&mut self, sqe: &Sqe) -> Result<()> {
        loop {
            // Sans anneau, rien n'arrive ici : tout est parti chez un thread avant.
            let Some(ring) = &mut self.ring else {
                debug_assert!(false, "SQE sans anneau");
                return Ok(());
            };
            // SAFETY: les tampons visés (envoi, fds) vivent jusqu'au CQE.
            if unsafe { ring.push(sqe) }.is_ok() {
                return Ok(());
            }
            // SQ pleine en plein tour : on soumet et on continue (§16).
            self.submit()?;
        }
    }

    /// Récolte les CQE et les passe au cœur ; rend leur nombre. Erreur : un worker d'I/O s'est
    /// arrêté.
    fn harvest(&mut self) -> Result<u32> {
        let mut any = 0;
        // Recopiés d'abord : `complete` peut vouloir soumettre (rien ici, mais
        // le cœur ne doit pas dépendre de l'ordre des emprunts).
        let mut cqes = core::mem::take(&mut self.cqes);
        if let Some(ring) = &mut self.ring {
            ring.harvest(&mut cqes);
        }
        for cqe in cqes.drain(..) {
            any += 1;
            let (kind, slot, res) = ((cqe.user_data >> 32) & KIND_BITS, cqe.user_data as u32, cqe.res);
            let c = match kind {
                K_ACCEPT => Completion::Accept { fd: res, more: cqe.more() },
                K_RECV => Completion::Recv { slot, res, bid: cqe.buffer(), buf_more: cqe.buffer_more(), more: cqe.more() },
                K_SEND => Completion::Send { slot, res },
                K_SIGNAL => {
                    self.stop = Some(self.signals.as_ref().is_some_and(|s| s.save));
                    continue;
                }
                K_FILE | K_FILE_W | K_JWRITE | K_JSYNC | K_FS => {
                    self.file_done(cqe.user_data, res);
                    continue;
                }
                K_CONNECT => {
                    self.connects.remove(&slot);
                    Completion::Connect { slot, res }
                }
                K_BELL => {
                    self.sleeper.iter_mut().for_each(Sleeper::rang);
                    continue;
                }
                K_TRUNC => {
                    rx_eprintln!("[uring] ftruncate du fichier en O_DIRECT : erreur {res}");
                    continue;
                }
                // Annulation d'une op déjà finie, close d'un slot : rien à faire.
                K_CANCEL | K_CLOSE => {
                    if res < 0 && res != -Errno::NOENT.raw_os_error() && res != -Errno::ALREADY.raw_os_error() {
                        rx_eprintln!("[uring] kind {kind} slot {slot} : erreur {res}");
                    }
                    continue;
                }
                _ => unreachable!("user_data inconnu {:#x}", cqe.user_data),
            };
            self.core.complete(c);
        }
        self.cqes = cqes;
        if let Some(net) = &mut self.net {
            let complete = |c| {
                if let Completion::Connect { slot, .. } = c {
                    self.connects.remove(&slot);
                }
                self.core.complete(c)
            };
            any += net.pool.poll(complete).map_err(|e| Error::new(Some(e.into()), format!("worker d'I/O arrêté : {e}")))?;
        }
        if let Some((addr, val, save)) = self.merge_wait {
            // SAFETY: le mot reste à l'adresse jusqu'à la complétion (invariant du BGSAVE).
            let word = unsafe { &*(addr as *const core::sync::atomic::AtomicU32) };
            if word.load(core::sync::atomic::Ordering::Acquire) != val {
                self.merge_wait = None;
                self.file_done(ud(K_FILE, save), 0);
                any += 1;
            }
        }
        if self.ring.is_none()
            && let Some(sig) = &mut self.signals
            && net::take_signal()
        {
            sig.read();
            self.stop = Some(sig.save);
        }
        while let Some(d) = self.files.as_mut().and_then(Files::poll) {
            self.file_done(d.user_data, d.res);
            any += 1;
        }
        Ok(any)
    }

    /// Fin d'une opération de fichier, par l'anneau ou par un thread.
    fn file_done(&mut self, user_data: u64, mut res: i32) {
        let (kind, id) = (user_data >> 32, user_data as u32);
        let (kind, lane) = (kind & KIND_BITS, (kind >> 8) as u8);
        // écriture en `O_DIRECT` : résultat ramené aux données du demandeur
        if matches!(kind, K_FILE | K_FILE_W | K_JWRITE)
            && let Some((r, held)) = self.direct.complete(user_data, res)
        {
            res = r;
            self.core.file_cache_sub(held);
        }
        self.core.complete(match kind {
            K_FILE => Completion::File { res, save: id, lane: crate::exec::bgsave::NOT_A_WRITE },
            K_FILE_W => Completion::File { res, save: id, lane },
            K_JWRITE => Completion::JournalWrite { res, writer: id },
            K_JSYNC => Completion::JournalSync { res, writer: id },
            _ => Completion::Fs { id, res },
        });
    }

    /// Arrêt : les suites de fichiers en cours (rotation de l'AOF, renommage
    /// d'un dump), l'écriture et le fsync du journal en vol vont à leur terme
    /// avant l'écriture finale du journal.
    fn finish_fs(&mut self) -> Result<()> {
        loop {
            self.submit_ops()?;
            if !self.core.fs_pending() && !self.core.aof_op_in_flight() {
                break;
            }
            let res = match &self.ring {
                Some(r) if self.sleeper.is_none() => r.submit_and_wait(1),
                _ => self.wait(),
            };
            if let Err(e) = res
                && !transient(e)
            {
                return Err(e.into());
            }
            self.harvest()?;
        }
        // Une save en cours sera abandonnée et ses fichiers fermés : aucun ordre ne doit rester
        // en file avec leurs numéros, que la save d'arrêt pourrait reprendre.
        while self.files.iter_mut().flat_map(Files::each).any(|t| t.busy()) {
            self.harvest()?;
            rustix::thread::sched_yield();
        }
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        if let Some(sig) = self.signals.as_mut() {
            match &self.net {
                Some(net) if self.ring.is_none() => net.pool.watch_signals(sig.fd())?,
                _ => {
                    let sqe = sig.read_sqe();
                    self.push_sqe(&sqe)?;
                }
            }
        }
        loop {
            // Deux horloges par tour : murale pour le TTL, monotone pour les timers.
            self.core.tick();
            let now = Instant::now();
            self.core.set_now(now);
            let cqes = self.harvest()?;
            if let MinWait::Auto(auto) = &mut self.min_wait {
                auto.tick(now, cqes, self.core.open_conns());
            }
            if let Some(save) = self.stop.take() {
                rx_eprintln!("[shutdown] signal reçu : arrêt (second signal : sortie immédiate)");
                exit_on_second_signal();
                self.finish_fs()?;
                shutdown(&mut self.core, save);
            }
            // SHUTDOWN : comme un signal (réglage par défaut identique) ; échec sans
            // FORCE : erreur au client, le serveur continue.
            if let Some((save, force)) = self.core.take_shutdown() {
                rx_eprintln!("[shutdown] SHUTDOWN reçu : arrêt");
                for (line, n, b) in radixox_lib::pages::violation_sites() {
                    rx_eprintln!("[maxmemory] infractions au plafond : ligne {line}, {n} charges, {} Kio", b >> 10);
                }
                self.finish_fs()?;
                let save = save.unwrap_or(self.signals.as_ref().is_some_and(|s| s.save));
                let e = try_shutdown(&mut self.core, save);
                rx_eprintln!("[shutdown] {e}");
                if force {
                    sys::exit(1)
                }
                self.core.shutdown_failed(&e);
            }
            self.core.fire_timers();
            // Par tranches : les réponses des connexions qui ont fini partent
            // entre deux tranches au lieu d'attendre la fin du tour.
            let mut slices = 0;
            while self.core.run_batch() && slices < MAX_SLICES {
                self.core.flush();
                self.submit_ops()?;
                self.submit()?;
                slices += 1;
            }
            if self.core.has_jobs() {
                // Les réponses du tour partent avant la tranche de fond : sinon
                // chacune attendrait la tranche (p99 sous BGSAVE ×1,6 mesuré).
                self.core.flush();
                self.submit_ops()?;
                self.submit()?;
                self.core.run_jobs();
            }
            self.core.flush();
            self.submit_ops()?;
            if self.core.quiet() && self.core.has_background() {
                // Les réponses du tour partent avant : le travail de fond peut
                // durer jusqu'à IDLE_WORK_MAX.
                if self.ring.as_ref().is_some_and(|r| !r.sq_is_empty()) {
                    self.submit()?;
                }
                self.idle_work();
            }
            // Le bloc du tour se ferme ici, travail au repos compris ; ses
            // écritures (AOF) et ses envois (réplicas) partent avec ce tour.
            self.core.end_turn();
            self.submit_ops()?;
            let res = if self.core.idle() {
                self.wait()
            } else {
                // Encore du travail.
                self.enter()
            };
            if let Err(e) = res
                && !transient(e)
            {
                return Err(e.into());
            }
        }
    }

    /// Travail de fond tant que personne n'attend : ni client côté cœur, ni
    /// complétion côté noyau. Avec `DEFER_TASKRUN`, le noyau lève
    /// `IORING_SQ_TASKRUN` dès qu'un recv ou un send a du travail pour nous
    /// (RUNTIME_ARCH.md §8.2) : une requête qui arrive attend au plus la fin
    /// de l'étape en cours. Borné par la prochaine échéance de timer et
    /// `IDLE_WORK_MAX`, pour que l'horloge et les timers avancent.
    fn idle_work(&mut self) {
        let budget = self
            .core
            .next_deadline()
            .map_or(IDLE_WORK_MAX, |t| t.saturating_duration_since(Instant::now()).min(IDLE_WORK_MAX));
        let end = tsc::Deadline::after(budget);
        while !self.work_waiting() && self.core.quiet() && self.core.idle_step() && !end.passed() {}
    }

    /// Le noyau a du travail pour nous. Avec `DEFER_TASKRUN` : `IORING_SQ_TASKRUN`
    /// (les complétions n'existent qu'à notre `enter`) ; en SQPOLL, le thread
    /// noyau les écrit lui-même : la CQ n'est pas vide.
    fn work_waiting(&mut self) -> bool {
        if threads_have_work(&mut self.net, &mut self.files) {
            return true;
        }
        self.ring.as_ref().is_some_and(|r| if self.sqpoll { !r.cq_is_empty() } else { r.taskrun() })
    }

    /// Sans anneau : attend un de nos threads, au plus jusqu'à la prochaine échéance.
    fn wait_on_futex(&mut self) {
        let mut timeout = self.core.next_deadline().map_or(Duration::from_secs(1), |t| t.saturating_duration_since(Instant::now()));
        if self.merge_wait.is_some() {
            timeout = timeout.min(MERGE_POLL);
        }
        let (net, files) = (&mut self.net, &mut self.files);
        let end = tsc::Deadline::after(net::MASTER_SPIN.min(timeout));
        while !end.passed() {
            if threads_have_work(net, files) {
                return;
            }
            core::hint::spin_loop();
        }
        Pool::sleep(|| !threads_have_work(net, files), timeout);
    }

    /// Soumet et attend au moins une complétion, au plus jusqu'à la prochaine
    /// échéance de timer.
    fn wait(&mut self) -> ring::Result<usize> {
        let Some(ring) = &mut self.ring else {
            self.wait_on_futex();
            return Ok(0);
        };
        if self.sqpoll && !self.spin.is_zero() {
            let budget = self.core.next_deadline().map_or(self.spin, |t| t.saturating_duration_since(Instant::now()).min(self.spin));
            let end = tsc::Deadline::after(budget);
            while !end.passed() {
                if !ring.cq_is_empty() || threads_have_work(&mut self.net, &mut self.files) {
                    return Ok(0);
                }
                core::hint::spin_loop();
            }
        }
        let timeout = self
            .core
            .next_deadline()
            .map_or(Duration::from_secs(1), |t| t.saturating_duration_since(Instant::now()));
        let (want, usec) = self.min_wait.on_wait();
        let mut args = WaitArgs::new(timeout, usec);
        let mut flags = ring::enter::GETEVENTS | ring::enter::EXT_ARG;
        if self.no_iowait {
            flags |= ring::enter::NO_IOWAIT;
        }
        // Le thread noyau s'est endormi (`sq_thread_idle` sans SQE) : le réveiller
        // pour qu'il prenne ce qu'on vient d'écrire (barrière dans `need_wakeup`).
        if self.sqpoll && ring.need_wakeup() {
            flags |= ring::enter::SQ_WAKEUP;
        }
        let Some(sleeper) = &mut self.sleeper else {
            return ring.enter(ring.sq_len() as u32, want, flags, &mut args);
        };
        // Les réveils des workers partent avant l'attente active, sinon ils la passeraient à
        // dormir. Un worker qui répond pendant ce temps n'a pas à nous réveiller.
        if self.net.is_some() && ring.needs_enter() {
            ring.submit()?;
        }
        let end = tsc::Deadline::after(net::MASTER_SPIN.min(timeout));
        // Réseau dans notre anneau : le noyau attend aussi bien que nous.
        while self.net.is_some() && !end.passed() {
            if threads_have_work(&mut self.net, &mut self.files) || ring.needs_enter() || !ring.cq_is_empty() {
                return Ok(0);
            }
            core::hint::spin_loop();
        }
        let (net, files) = (&mut self.net, &mut self.files);
        sleeper
            .sleep(ring, || !threads_have_work(net, files), |r| r.enter(r.sq_len() as u32, want, flags, &mut args))
            .map(|()| 0)
    }
}

/// Sans anneau, délai entre deux regards sur la fin de la fusion (elle dure des secondes, et
/// son thread ne connaît pas le métier).
const MERGE_POLL: Duration = Duration::from_millis(10);

/// Un signal attend, un de nos threads a répondu, ou un worker s'est arrêté.
fn threads_have_work(net: &mut Option<Net>, files: &mut Option<Files>) -> bool {
    net::signalled() || net.as_mut().is_some_and(|n| n.pool.has_work()) || files.iter_mut().flat_map(Files::each).any(|t| t.has_work())
}

/// Étape d'une suite de fichiers, pour un thread.
fn step_call(step: StepRef) -> Call {
    match step {
        StepRef::Open { path, flags, mode } => Call::Open { path: path.as_ptr().cast(), flags: flags.bits(), mode: mode.bits() },
        StepRef::Fallocate { fd, off, len } => Call::Fallocate { fd, off, len },
        StepRef::Fsync { fd, data } => Call::Sync { fd, data, end: None },
        StepRef::Write { fd, buf, off } => {
            Call::Write { fd, ptr: buf.as_ptr(), len: buf.len().min(i32::MAX as usize) as u32, off, link: false }
        }
        StepRef::Ftruncate { fd, len } => Call::Truncate { fd, len },
        StepRef::Rename { from, to } => Call::Rename { from: from.as_ptr().cast(), to: to.as_ptr().cast() },
        StepRef::Unlink { path } => Call::Unlink { path: path.as_ptr().cast() },
        StepRef::Close { fd } => Call::Close { fd },
    }
}

/// Durée maximale d'une passe de travail de fond sans repasser par le tour
/// (horloges, timers).
const IDLE_WORK_MAX: Duration = Duration::from_millis(1);

/// Socket d'écoute TCP, comme `TcpListener::bind` de `std` (`SO_REUSEADDR`, file de
/// 128) ; `localhost` = 127.0.0.1 (pas de résolution de noms). `rcvbuf` / `sndbuf` (0 =
/// noyau) : hérités par chaque socket accepté, posés avant `listen` pour que la fenêtre
/// annoncée au SYN en tienne compte.
fn listen(bind: &str, port: u16, rcvbuf: u32, sndbuf: u32, backlog: u32) -> Result<OwnedFd> {
    use core::net::{IpAddr, SocketAddr};
    use rustix::net::{AddressFamily, SocketFlags, SocketType};
    let ip: IpAddr = if bind == "localhost" {
        IpAddr::from([127, 0, 0, 1])
    } else {
        bind.parse().map_err(|_| Error::msg(format!("RADIXOX_BIND : {bind:?} n'est pas une adresse IP")))?
    };
    let fam = if ip.is_ipv4() { AddressFamily::INET } else { AddressFamily::INET6 };
    let fd = rustix::net::socket_with(fam, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
    sockopt::set_socket_reuseaddr(&fd, true)?;
    if rcvbuf > 0 {
        sockopt::set_socket_recv_buffer_size(&fd, rcvbuf as usize)?;
    }
    if sndbuf > 0 {
        sockopt::set_socket_send_buffer_size(&fd, sndbuf as usize)?;
    }
    if sndbuf > 0 && sndbuf < SNDBUF_ANY_MSS {
        clamp_mss(&fd, sndbuf / MIN_SEGMENTS)?;
    }
    rustix::net::bind(&fd, &SocketAddr::new(ip, port))?;
    rustix::net::listen(&fd, backlog as i32)?;
    Ok(fd)
}

/// `SO_SNDBUF` à partir duquel la taille des segments n'importe plus (2 × 64 Kio dans le
/// noyau : deux segments de la boucle locale).
const SNDBUF_ANY_MSS: u32 = 64 << 10;
/// Segments pleins que `SO_SNDBUF` doit contenir.
const MIN_SEGMENTS: u32 = 2;

/// Borne les segments TCP des sockets acceptés (`TCP_MAXSEG`, absent de rustix ; à poser avant
/// `listen`). Sur la boucle locale un segment fait 64 Kio : un `SO_SNDBUF` plus petit n'en
/// contient jamais un plein, le client retarde donc chaque accusé (40 ms) et l'envoi attend.
/// Mesuré à 16 Kio, réponses de 1 Mo : 2 Mio/s, 1 700 avec des segments de 8 Kio. Sans effet
/// sur un vrai réseau (1 460 ou 8 960 o).
fn clamp_mss(fd: &OwnedFd, mss: u32) -> Result<()> {
    const IPPROTO_TCP: usize = 6;
    const TCP_MAXSEG: usize = 2;
    // SAFETY: `mss` vit pendant l'appel, sa taille est donnée.
    let r = unsafe { sc::syscall!(SETSOCKOPT, fd.as_raw_fd(), IPPROTO_TCP, TCP_MAXSEG, &mss as *const u32, size_of::<u32>()) } as isize;
    if r < 0 {
        return Err(rustix::io::Errno::from_raw_os_error(-r as i32).into());
    }
    Ok(())
}

fn close(fd: RawFd) {
    // SAFETY: fd possédé, fermé une fois.
    drop(unsafe { OwnedFd::from_raw_fd(fd) });
}

/// `RADIXOX_REPLICATE="h1:p1,h2:p2"` : cibles de réplication au démarrage
/// (`RADIXOX_REPLICATE_AUTH` : mot de passe des cibles). IPv6 entre crochets.
fn replicate_from_env(core: &mut Core) -> Result<()> {
    let Some(list) = env("RADIXOX_REPLICATE") else { return Ok(()) };
    let auth = env("RADIXOX_REPLICATE_AUTH").filter(|p| !p.is_empty()).map(|p| p.as_bytes().to_vec());
    for t in list.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let (host, port) = t
            .rsplit_once(':')
            .and_then(|(h, p)| Some((h.trim_start_matches('[').trim_end_matches(']'), p.parse::<u16>().ok()?)))
            .ok_or_else(|| Error::msg(format!("RADIXOX_REPLICATE : cible {t:?} (attendu host:port)")))?;
        core.replicate(host.to_string(), port, auth.clone()).map_err(Error::msg)?;
    }
    Ok(())
}

/// `SO_RCVBUF` / `SO_SNDBUF` par défaut sous `maxmemory` (sans : 256 Kio, `Config`) :
/// taille des tampons de socket sous `maxmemory`, par défaut : `maxmemory / 4096`, entre
/// 16 et 64 Kio (48 Mo → 16 Kio, 256 Mo et plus → 64 Kio). Chaque connexion en
/// réserve le pire cas ; sous 64 Kio les grosses valeurs ralentissent, mesuré
/// (MEMORY_ARCH.md §10.6).
fn sock_buf_maxmem(max: u64) -> u32 {
    ((max / SOCK_BUF_DIV) as u32).clamp(SOCK_BUF_MIN, SOCK_BUF_MAX) & !(PAGE - 1)
}

/// `SO_*BUF` sous `maxmemory` : `maxmemory / SOCK_BUF_DIV`, entre `SOCK_BUF_MIN` (sous 64 Kio
/// les grosses valeurs ralentissent, mais la réserve pire cas pèse sous une petite limite)
/// et `SOCK_BUF_MAX`, arrondi à la page.
const SOCK_BUF_DIV: u64 = 4096;
const SOCK_BUF_MIN: u32 = 16 << 10;
const SOCK_BUF_MAX: u32 = 64 << 10;
const PAGE: u32 = 4096;
/// Plafond de sortie par client sous `maxmemory` (sans : 2 Mio, `Config`).
const OUT_CAP_MAXMEM: usize = 64 << 10;

/// Troisième valeur de `/proc/sys/net/ipv4/<name>` (taille maximale d'un tampon sous
/// réglage automatique) ; 32 Mio si illisible (valeur courante des distributions).
fn tcp_mem_max(name: &str) -> u64 {
    crate::fs::read(&format!("/proc/sys/net/ipv4/{name}"))
        .ok()
        .and_then(|s| core::str::from_utf8(&s).ok()?.split_whitespace().nth(2)?.parse().ok())
        .unwrap_or(32 << 20)
}

fn pin_cpu() {
    let Some(v) = env("RADIXOX_CPU_PIN") else { return };
    match v.parse::<usize>() {
        Ok(cpu) if cpu < rustix::thread::CpuSet::MAX_CPU => {
            let mut set = rustix::thread::CpuSet::new();
            set.set(cpu);
            match rustix::thread::sched_setaffinity(None, &set) {
                Ok(()) => rx_println!("CPU pinned: {cpu}"),
                Err(e) => rx_eprintln!("RADIXOX_CPU_PIN={cpu} : {e}"),
            }
        }
        _ => rx_eprintln!("RADIXOX_CPU_PIN invalide : {v}"),
    }
}

/// La table des fichiers enregistrés est bornée par `RLIMIT_NOFILE` (souvent
/// 1024 en limite souple) : on remonte la limite souple jusqu'à la dure, et si
/// ça ne suffit pas on réduit le nombre de connexions, comme Redis pour
/// `maxclients`. Rend le nombre de slots utilisables.
fn raise_nofile(wanted: u32) -> u32 {
    // Marge pour les autres fd du processus (écoute, signalfd, dump, anneau…).
    const SPARE: u64 = 32;
    use rustix::process::{Resource, getrlimit, setrlimit};
    {
        // `None` : illimité.
        let mut lim = getrlimit(Resource::Nofile);
        let cur = |l: &rustix::process::Rlimit| l.current.unwrap_or(u64::MAX);
        let need = wanted as u64 + SPARE;
        if cur(&lim) < need {
            let want = rustix::process::Rlimit { current: Some(need.min(lim.maximum.unwrap_or(u64::MAX))), maximum: lim.maximum };
            if setrlimit(Resource::Nofile, want).is_ok() {
                lim = want;
            } else {
                lim = getrlimit(Resource::Nofile);
            }
        }
        let max = cur(&lim).saturating_sub(SPARE).min(wanted as u64) as u32;
        if max < wanted {
            rx_eprintln!(
                "WARNING: RLIMIT_NOFILE = {} : connexions limitées à {max} au lieu de {wanted} \
                 (ulimit -n ou LimitNOFILE= pour en avoir plus)",
                cur(&lim)
            );
        }
        max
    }
}

/// Attente groupée : au repos, attendre jusqu'à `want` complétions pendant au plus
/// `usec` µs, pour regrouper le travail en lots au lieu de se réveiller pour une seule
/// (RUNTIME_ARCH.md §12.5 : −20 % de cycles user, −12 % noyau par commande à 10 µs / 16).
enum MinWait {
    Off,
    Fixed { want: u32, usec: u32 },
    Auto(AutoWait),
}

impl MinWait {
    /// `(want, µs)` de l'`enter` qui attend ; compte le réveil en mode automatique.
    fn on_wait(&mut self) -> (u32, u32) {
        match self {
            MinWait::Off => (1, 0),
            MinWait::Fixed { want, usec } => (*want, *usec),
            MinWait::Auto(a) => {
                a.waits += 1;
                if a.on { (a.want, a.usec) } else { (1, 0) }
            }
        }
    }
}

/// Fenêtre de décision du mode automatique.
const AUTO_WINDOW: Duration = Duration::from_millis(100);
/// Activation : au moins ce nombre de complétions par fenêtre (100 K/s), et moins de
/// `want` complétions par réveil (au-delà, le noyau rend déjà la main avec des lots
/// pleins : sans envois délégués, ~80 par réveil à 84 connexions p1).
const AUTO_ON_CQES: u32 = 10_000;
/// Désactivation sous ce nombre de complétions par fenêtre (50 K/s) : hystérésis.
const AUTO_OFF_CQES: u32 = 5_000;

/// Mode automatique : actif seulement quand beaucoup de connexions (au moins `2 × want`)
/// font réveiller la boucle souvent pour peu de complétions. Un client seul, ou une charge
/// faible, garde le réveil à la première complétion : l'attente coûterait jusqu'à `usec`
/// de latence par requête. Saturée, la boucle n'attend plus et les lots grossissent seuls.
struct AutoWait {
    want: u32,
    usec: u32,
    on: bool,
    since: Instant,
    waits: u32,
    cqes: u32,
}

impl AutoWait {
    fn tick(&mut self, now: Instant, cqes: u32, conns: usize) {
        self.cqes += cqes;
        if now.saturating_duration_since(self.since) < AUTO_WINDOW {
            return;
        }
        let many = conns >= 2 * self.want as usize;
        let on = if self.on {
            conns >= self.want as usize && self.cqes >= AUTO_OFF_CQES
        } else {
            many && self.cqes >= AUTO_ON_CQES && self.cqes < self.want * self.waits
        };
        if on != self.on {
            rx_eprintln!(
                "[uring] attente groupée {} ({conns} connexions, {} complétions / {} réveils en 100 ms)",
                if on { "activée" } else { "désactivée" },
                self.cqes,
                self.waits
            );
            self.on = on;
        }
        (self.since, self.waits, self.cqes) = (now, 0, 0);
    }
}

/// `RADIXOX_MIN_WAIT_US` : absent = automatique (10 µs), `0` = jamais, une valeur =
/// toujours, ce délai. `RADIXOX_WAIT_NR` : complétions attendues (défaut 16).
fn min_wait(ring: &Ring) -> MinWait {
    let usec: Option<u32> = env("RADIXOX_MIN_WAIT_US").and_then(|v| v.parse().ok());
    if usec == Some(0) {
        return MinWait::Off;
    }
    if !ring.feature_min_timeout() {
        if usec.is_some() {
            rx_eprintln!("[uring] RADIXOX_MIN_WAIT_US ignoré : noyau sans IORING_FEAT_MIN_TIMEOUT");
        }
        return MinWait::Off;
    }
    let want = env("RADIXOX_WAIT_NR").and_then(|v| v.parse().ok()).unwrap_or(16u32).max(1);
    match usec {
        Some(usec) => MinWait::Fixed { want, usec },
        None => MinWait::Auto(AutoWait { want, usec: 10, on: false, since: Instant::now(), waits: 0, cqes: 0 }),
    }
}

/// Délégation à io-wq (RUNTIME_ARCH.md §6.4), version statique ; rend
/// `(sends, fichiers)` délégués.
/// - `RADIXOX_SEND_ASYNC=1` : sends en `IOSQE_ASYNC` ; `RADIXOX_RECV_ASYNC=1` :
///   recv simples en `IOSQE_ASYNC` au lieu du multishot ; `RADIXOX_IOWQ_WORKERS`
///   fixe le plafond de workers réseau (1 par défaut : sans plafond, le noyau
///   peut en créer des dizaines) ; `RADIXOX_IOWQ_CPUS` (« 1,7 ») les épingle.
/// - `RADIXOX_FILE_CPUS` (« 1 ») : écritures du dump en `IOSQE_ASYNC`, autant de
///   workers fichiers que d'écritures de save en vol, épinglés sur ces CPU. La copie dans le cache de pages et le fsync
///   ne prennent plus notre cœur (l'équivalent du fils de Valkey sur un autre
///   cœur, §8.2).
///
/// L'affinité vaut pour tous les workers du ring : c'est l'union des deux listes.
fn setup_iowq(ring: &Ring) -> Result<(bool, bool, bool)> {
    let send = env_yes("RADIXOX_SEND_ASYNC", false);
    let recv = env_yes("RADIXOX_RECV_ASYNC", false);
    let net = send || recv;
    // avec nos threads de fichiers, rien ne passe par io-wq
    let file_cpus = env("RADIXOX_FILE_CPUS").filter(|v| !v.trim().is_empty() && !file_threads());
    if !net && file_cpus.is_none() {
        return Ok((false, false, false));
    }
    let workers: u32 = env("RADIXOX_IOWQ_WORKERS").and_then(|v| v.parse().ok()).unwrap_or(1);
    // [bounded (disque), unbounded (réseau)] ; 0 = inchangé. Un worker par écriture
    // du dump en vol : avec un seul, elles passaient l'une après l'autre.
    let files = if file_cpus.is_some() { crate::exec::bgsave::WRITES_IN_FLIGHT as u32 } else { 0 };
    let mut max = [files, if net { workers.max(1) } else { 0 }];
    ring.register_iowq_max_workers(&mut max)?;
    let mut parts = Vec::new();
    if net {
        let what = match (send, recv) {
            (true, true) => "sends et recv",
            (true, false) => "sends",
            _ => "recv",
        };
        parts.push(format!("{what} délégués à io-wq : {} worker(s) réseau", workers.max(1)));
    }
    let cpus: Vec<&str> = [env("RADIXOX_IOWQ_CPUS").filter(|_| net), file_cpus]
        .into_iter()
        .flatten()
        .collect();
    if let Some(f) = &file_cpus {
        parts.push(format!("écritures du dump sur io-wq (CPU {f})"));
    }
    if !cpus.is_empty() {
        // Masque de 1024 CPU, comme un `cpu_set_t`.
        let mut set = [0u64; 16];
        for c in cpus.iter().flat_map(|l| l.split(',')).filter_map(|c| c.trim().parse::<usize>().ok()).filter(|&c| c < 1024) {
            set[c / 64] |= 1 << (c % 64);
        }
        ring.register_iowq_aff(&set)?;
        parts.push(format!("affinité io-wq : CPU {}", cpus.join(",")));
    }
    rx_println!("{}", parts.join(" ; "));
    Ok((send, recv, file_cpus.is_some()))
}

/// Taille : octets, ou suffixe `kb` / `mb` / `gb` (puissances de 1024, comme Valkey).
fn parse_size(v: &str) -> Option<u64> {
    let v = v.trim().to_ascii_lowercase();
    let (num, mul) = match v.strip_suffix("gb").or_else(|| v.strip_suffix('g')) {
        Some(n) => (n, 1u64 << 30),
        None => match v.strip_suffix("mb").or_else(|| v.strip_suffix('m')) {
            Some(n) => (n, 1 << 20),
            None => match v.strip_suffix("kb").or_else(|| v.strip_suffix('k')) {
                Some(n) => (n, 1 << 10),
                None => (v.as_str(), 1),
            },
        },
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mul)
}

/// Variable booléenne (`yes`/`no`, `1`/`0`, `true`/`false`, `on`/`off`).
fn env_yes(name: &str, default: bool) -> bool {
    env(name).map_or(default, |v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// `RADIXOX_SQPOLL_CPU=<cpu>` : SQPOLL épinglé sur ce CPU (`RADIXOX_SQPOLL_IDLE_MS`,
/// défaut 1000, avant qu'il ne s'endorme ; la boucle, elle, surveille la CQ
/// `RADIXOX_SQPOLL_SPIN_US`, défaut 1000, avant de s'endormir). Le thread noyau tourne en attente active
/// et prend la soumission et la réception (copie comprise) ; à combiner avec
/// `RADIXOX_SEND_ASYNC` pour que les envois partent sur io-wq.
fn sqpoll_from_env() -> Option<(u32, u32)> {
    let cpu = env("RADIXOX_SQPOLL_CPU")?.trim().parse().ok()?;
    let idle = env("RADIXOX_SQPOLL_IDLE_MS").and_then(|v| v.parse().ok()).unwrap_or(1000);
    Some((cpu, idle))
}

fn build_ring(sqpoll: Option<(u32, u32)>) -> Result<Ring> {
    let mut b = ring::Builder::new();
    b.single_issuer().cqsize(CQ_ENTRIES);
    match sqpoll {
        // Incompatible avec `DEFER_TASKRUN` et `TASKRUN_FLAG` : le travail des
        // complétions tourne dans le thread SQPOLL.
        Some((cpu, idle)) => b.sqpoll(idle).sqpoll_cpu(cpu),
        None => b.defer_taskrun().taskrun_flag(),
    };
    b.build(SQ_ENTRIES)
        .map_err(|e| {
            Error::new(
                Some(e.into()),
                format!(
                    "io_uring indisponible ({e}). Noyau 6.12 ou plus récent requis ; en conteneur, \
                     le profil seccomp par défaut de Docker bloque io_uring \
                     (--security-opt seccomp=unconfined ou un profil qui l'autorise) ; \
                     vérifier aussi sysctl kernel.io_uring_disabled"
                ),
            )
        })
}

/// Démarre le serveur ; ne rend la main qu'en cas d'erreur (l'arrêt sort du processus).
pub fn main() -> Result<()> {
    ignore_sigpipe();
    tsc::init();
    let all_cpus = rustix::thread::sched_getaffinity(None)?;
    pin_cpu();
    let port: u16 = env("RADIXOX_PORT").and_then(|p| p.parse().ok()).unwrap_or(6379);
    // 127.0.0.1 par défaut : sans `RADIXOX_BIND`, pas joignable depuis le réseau.
    let bind = env("RADIXOX_BIND").unwrap_or("127.0.0.1");
    let addr = if bind.contains(':') { format!("[{bind}]:{port}") } else { format!("{bind}:{port}") };
    if crate::exec::auth::password().is_none() && !matches!(bind, "127.0.0.1" | "::1" | "localhost") {
        rx_eprintln!("WARNING: listening on {bind} without RADIXOX_PASSWORD: anyone who can reach this port has full access");
    }

    let mut art = OxidArt::new();
    art.tick();
    // AOF (DURABILITY_DESIGN.md §9) : reprise depuis `appendonlydir`, ou premier
    // démarrage depuis `dump.rxd` suivi de la création de la base.
    let aof = if env_yes("RADIXOX_APPENDONLY", false) {
        let fsync = env("RADIXOX_APPENDFSYNC")
            .map_or(Ok(aof::Fsync::EverySec), aof::Fsync::parse)
            .map_err(|e| Error::msg(format!("RADIXOX_APPENDFSYNC : {e}")))?;
        let dir = aof::aof_dir();
        let start = Instant::now();
        let damaged = env("RADIXOX_AOF_LOAD_TRUNCATED")
            .map_or(Ok(aof::Damaged::Unsynced), aof::Damaged::parse)
            .map_err(|e| Error::msg(format!("RADIXOX_AOF_LOAD_TRUNCATED : {e}")))?;
        let res = match aof::recover(&mut art, &dir, damaged)? {
            Some(res) => {
                rx_println!(
                    "[aof] {} : base {} + {} segment(s), {} blocs, {:.1} MB de flux, en {:.2?}",
                    dir,
                    res.manifest.base,
                    res.manifest.incrs.len(),
                    res.cursor.seq,
                    res.cursor.offset as f64 / 1e6,
                    start.elapsed()
                );
                res
            }
            None => {
                crate::exec::persist::load_at_startup(&mut art)?;
                let res = aof::create(&mut art, &dir)?;
                rx_println!("[aof] {} créé (base.1.rxdb, journal.1.rxj)", dir);
                res
            }
        };
        aof::remove_unlisted(&dir, &res.manifest)?;
        let writer = aof::AofWriter::open(&dir, &res, fsync)?;
        art.tick();
        Some((crate::exec::journal::Stream::new(res.cursor), writer))
    } else {
        crate::exec::persist::load_at_startup(&mut art)?;
        None
    };

    let (engine, io_workers) = io_engine(io_threads()?)?;
    let sqpoll = sqpoll_from_env();
    let ring = if engine == Engine::Uring { Some(build_ring(sqpoll)?) } else { None };
    if let Some((cpu, idle)) = sqpoll {
        rx_println!("SQPOLL : thread noyau sur le CPU {cpu}, endormi après {idle} ms sans travail");
    }
    let mut cfg = Config::default();
    // Après `pin_cpu` : le thread de compression hérite de l'affinité. Sans zstd, rien à faire
    // pendant le parcours.
    if crate::exec::bgsave::zstd_conf().is_some() {
        cfg.save_parallel = crate::exec::merge::Parallel::from_env(sqpoll.is_some() as u32 + io_workers as u32);
    }
    if let Some(w) = env("RADIXOX_PREFETCH").and_then(|v| v.parse::<usize>().ok()) {
        cfg.prefetch = w.max(1);
    }
    if let Some(k) = env("RADIXOX_AMAC").and_then(|v| v.parse::<usize>().ok()) {
        cfg.amac = k;
    }
    if let Some(p) = env("RADIXOX_AMAC_PF").and_then(|v| v.parse::<u8>().ok()) {
        cfg.amac_pf = p;
    }
    // Anneau de réception (RUNTIME_ARCH.md §5.1) : nombre et taille des tampons.
    // Recv simples sur io-wq : chaque recv en vol réserve un tampon entier, il en
    // faut au moins un par connexion active ; plus nombreux et plus petits.
    if env_yes("RADIXOX_RECV_ASYNC", false) {
        cfg.recv_oneshot = true;
        cfg.bufs = 1024;
        cfg.buf_size = 4 << 10;
    }
    if let Some(n) = env("RADIXOX_RING_BUFS").and_then(|v| v.parse::<u16>().ok()) {
        cfg.bufs = n.max(1);
    }
    cfg.io_workers = io_workers;
    cfg.io_engine = engine.name();
    cfg.bufs = cfg.bufs.max(uring::min_bufs(io_workers));
    if let Some(kb) = env("RADIXOX_RING_BUF_KB").and_then(|v| v.parse::<u32>().ok()) {
        cfg.buf_size = kb.max(4) << 10;
    }
    // Sortie bornée (RUNTIME_ARCH.md §6.2 bis) : par client normal, et pour tous.
    if let Some(mb) = env("RADIXOX_CLIENT_OUTPUT_LIMIT_MB").and_then(|v| v.parse::<usize>().ok()) {
        cfg.client_output_limit = if mb == 0 { usize::MAX } else { mb << 20 };
    }
    if let Some(n) = env("RADIXOX_MAXMEMORY_MIN_CLIENTS").and_then(|v| v.parse::<u32>().ok()) {
        cfg.min_clients = n;
        cfg.min_clients_auto = false;
    }
    // Tampons noyau des sockets clients (RUNTIME_ARCH.md §6.2 bis) : bornés par défaut,
    // plus petits sous `maxmemory` (chaque connexion y réserve leur pire cas, §10.6).
    let sock_kb = |k: &str| env(k).and_then(|v| v.parse::<u32>().ok()).map(|kb| kb.saturating_mul(1 << 10));
    let (rcv_set, snd_set) = (sock_kb("RADIXOX_SOCKET_RCVBUF_KB"), sock_kb("RADIXOX_SOCKET_SNDBUF_KB"));
    if let Some(mb) = env("RADIXOX_INPUT_BUDGET_MB").and_then(|v| v.parse::<usize>().ok()) {
        cfg.input_budget = if mb == 0 { usize::MAX } else { mb << 20 };
    }
    if let Some(mb) = env("RADIXOX_OUTPUT_BUDGET_MB").and_then(|v| v.parse::<usize>().ok()) {
        cfg.output_budget = if mb == 0 { usize::MAX } else { mb << 20 };
    }
    // maxmemory (MEMORY_ARCH.md §10.5) : total du processus, découpé en budgets.
    {
        use crate::exec::maxmem::{Policy, parse_size};
        let size = |k: &str| -> Result<Option<u64>> {
            match env(k) {
                Some(v) if v.trim().is_empty() => Ok(None),
                Some(v) => parse_size(v).map(Some).ok_or_else(|| Error::msg(format!("{k} : taille invalide '{v}'"))),
                None => Ok(None),
            }
        };
        if let Some(p) = env("RADIXOX_MAXMEMORY_POLICY") {
            cfg.maxmemory_policy = Policy::parse(p).map_err(|e| Error::msg(format!("RADIXOX_MAXMEMORY_POLICY : {e}")))?;
        }
        cfg.save_reserve = size("RADIXOX_SAVE_RESERVE")?.unwrap_or(0);
        let max = size("RADIXOX_MAXMEMORY")?.unwrap_or(0);
        let (input_set, output_set) =
            (env("RADIXOX_INPUT_BUDGET_MB").is_some(), env("RADIXOX_OUTPUT_BUDGET_MB").is_some());
        // même sans limite au démarrage : un `CONFIG SET maxmemory` plus tard les dérive
        cfg.io_budgets_auto = !input_set && !output_set;
        if max > 0 {
            if !input_set {
                cfg.input_budget = crate::uring::io_budget_for(max);
            }
            if !output_set {
                cfg.output_budget = crate::uring::io_budget_for(max);
            }
            let parts = cfg.input_budget as u64 + cfg.output_budget as u64 + cfg.save_reserve + cfg.save_mem(max);
            if parts >= max {
                return Err(Error::msg(format!(
                    "RADIXOX_MAXMEMORY ({max} o) : budgets d'entrée et de sortie et réserves de save ({parts} o) ne laissent rien aux données"
                )));
            }
        }
        cfg.maxmemory = max;
        let dflt = if max > 0 { sock_buf_maxmem(max) } else { cfg.sock_rcvbuf };
        cfg.sock_rcvbuf = rcv_set.unwrap_or(dflt);
        cfg.sock_sndbuf = snd_set.unwrap_or(dflt);
        // Plafonds noyau d'un socket pour la réserve : le noyau double la valeur posée ;
        // sous réglage automatique, le maximum du système.
        cfg.sock_rcv_cap = if cfg.sock_rcvbuf > 0 { 2 * cfg.sock_rcvbuf as u64 } else { tcp_mem_max("tcp_rmem") };
        cfg.sock_snd_cap = if cfg.sock_sndbuf > 0 { 2 * cfg.sock_sndbuf as u64 } else { tcp_mem_max("tcp_wmem") };
        cfg.derive_min_clients();
        if max > 0 {
            // plafond de sortie par client : chaque connexion tirée réserve deux fois le sien
            // dans le budget de sortie (MEMORY_ARCH.md §10.6)
            cfg.out_backpressure = OUT_CAP_MAXMEM;
            cfg.backlog = crate::uring::MAXMEM_BACKLOG;
        }
    }
    // Commandes par tour au plus (RUNTIME_ARCH.md §2.1, §2.3).
    if let Some(n) = env("RADIXOX_BATCH_CMDS").and_then(|v| v.parse::<usize>().ok()) {
        cfg.batch_cmds = n.max(1);
    }
    // `timeout` de Redis : 0 ou absent = jamais.
    if let Some(secs) = env("RADIXOX_TIMEOUT").and_then(|v| v.parse::<u64>().ok()) {
        cfg.idle_timeout = (secs > 0).then(|| Duration::from_secs(secs));
    }
    // `save` de Valkey : mêmes règles par défaut, `RADIXOX_SAVE=""` désactive.
    cfg.save_rules = autosave::rules_from_env().map_err(|e| Error::msg(format!("RADIXOX_SAVE : {e}")))?;
    cfg.stop_writes_on_bgsave_error = autosave::stop_writes_from_env();
    // `maxclients` de Redis : slots réservés en virtuel (rien de résident avant l'accept),
    // mais une case de la table des fichiers du noyau par slot.
    if let Some(n) = env("RADIXOX_MAXCLIENTS").and_then(|v| v.parse::<u32>().ok()) {
        cfg.max_conn = n.max(cfg.reserved + 1);
    }
    cfg.max_conn = raise_nofile(cfg.max_conn);
    // Avec des workers, aucun socket dans cet anneau : ni table, ni tampons.
    if let Some(ring) = ring.as_ref().filter(|_| io_workers == 0) {
        ring.register_files_sparse(cfg.max_conn)?;
    }
    let no_iowait = ring.as_ref().is_some_and(Ring::feature_no_iowait);
    let (send_async, recv_async, file_async) = ring.as_ref().map_or(Ok((false, false, false)), setup_iowq)?;
    // Avec des workers, notre anneau ne voit plus passer que leurs réveils : rien à grouper.
    let min_wait = ring.as_ref().filter(|_| io_workers == 0).map_or(MinWait::Off, min_wait);
    if let Some(mb) = env("RADIXOX_AOF_MAX_PENDING_MB").and_then(|v| v.parse::<u64>().ok()) {
        cfg.aof_max_pending = mb.max(1) << 20;
    }
    if let Some(ms) = env("RADIXOX_AOF_CYCLE_MS").and_then(|v| v.parse::<u64>().ok()) {
        cfg.aof_cycle = Duration::from_millis(ms.max(1));
    }
    if let Some(kb) = env("RADIXOX_AOF_CYCLE_MIN_KB").and_then(|v| v.parse::<u64>().ok()) {
        cfg.aof_cycle_min = kb.max(1) << 10;
    }
    if let Some(mb) = env("RADIXOX_AOF_SYNC_MB").and_then(|v| v.parse::<u64>().ok()) {
        cfg.aof_sync_bytes = mb.max(1) << 20;
    }
    // `auto-aof-rewrite-percentage` (0 = jamais) et `auto-aof-rewrite-min-size`.
    if let Some(p) = env("RADIXOX_AUTO_AOF_REWRITE_PERCENTAGE").and_then(|v| v.parse::<u64>().ok()) {
        cfg.aof_rewrite_percentage = p;
    }
    if let Some(v) = env("RADIXOX_AUTO_AOF_REWRITE_MIN_SIZE") {
        cfg.aof_rewrite_min_size =
            parse_size(v).ok_or_else(|| Error::msg(format!("RADIXOX_AUTO_AOF_REWRITE_MIN_SIZE : {v:?}")))?;
    }
    if let Some(mb) = env("RADIXOX_REPL_BACKLOG_MB").and_then(|v| v.parse::<u64>().ok()) {
        cfg.repl_backlog = mb << 20;
        cfg.repl_backlog_auto = false;
    }
    if let Some(mb) = env("RADIXOX_REPL_MAX_LAG_MB").and_then(|v| v.parse::<u64>().ok()) {
        cfg.repl_max_lag = mb.max(1) << 20;
    }
    cfg.repl_allow_smaller = env("RADIXOX_REPL_ALLOW_SMALLER").is_some_and(|v| v.trim() == "yes");
    if let Some(mb) = env("RADIXOX_REPL_ONLINE_LAG_MB").and_then(|v| v.parse::<u64>().ok()) {
        cfg.repl_online_lag = mb.max(1) << 20;
    }
    let aof_on = aof.is_some();
    let (rcvbuf, sndbuf, backlog) = (cfg.sock_rcvbuf, cfg.sock_sndbuf, cfg.backlog);
    // Avant le cœur : leur mémoire est au registre quand `maxmemory` y est vérifié.
    let net = match io_workers {
        0 => None,
        n => {
            let net = Net::start(n, &cfg, engine)?;
            place_workers(&net.pool, n, &all_cpus);
            rx_println!("I/O : {n} worker(s), {}", engine.name());
            Some(net)
        }
    };
    let files = if file_threads() || ring.is_none() {
        let mut files = Files::start(aof_on)?;
        place(files.each().map(|t| t.tid()).collect::<Vec<_>>().into_iter(), "RADIXOX_FILE_CPUS", &all_cpus);
        rx_println!("fichiers : {} thread(s)", files.each().count());
        Some(files)
    } else {
        None
    };
    let mut core = Core::new(cfg, art);
    core.check_maxmemory().map_err(|e| Error::msg(format!("maxmemory : {e}")))?;
    core.load_epoch()?;
    if let Some((stream, writer)) = aof {
        core.set_aof(stream, writer);
    }
    replicate_from_env(&mut core)?;
    let bufs = if net.is_some() { 0 } else { core.bufs_mut().count() };
    let bufring = ring.as_ref().map(|r| new_buf_ring(r, bufs)).transpose()?;
    let listener = listen(bind, port, rcvbuf, sndbuf, backlog).map_err(|e| e.ctx(&addr))?;
    rx_println!("RadixOx RESP Server ({} loop) listening on {addr}", engine.name());

    // Avec l'AOF, le flux suffit à l'arrêt : pas de save par défaut.
    let signals = Signals::install(core.autosave_on() && !aof_on, aof_on)?;
    let sleeper = (ring.is_some() && (net.is_some() || files.is_some())).then(|| Pool::sleeper(ud(K_BELL, 0)));
    let mut server = Server { net, files, sleeper, ring, bufring, merge_wait: None, cqes: Vec::new(), core, listener, ops: Vec::new(), no_iowait, send_async, recv_async, file_async, min_wait, sqpoll: sqpoll.is_some(),
        spin: Duration::from_micros(env("RADIXOX_SQPOLL_SPIN_US").and_then(|v| v.parse().ok()).unwrap_or(1000)),
        signals,
        connects: Default::default(),
        direct: Default::default(),
        stop: None,
        close_queued: false,
    };
    server.provide_all();
    server.run()
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// Un fsync seul ne retient pas les écritures ; lié à l'une d'elles, il la suit.
    #[test]
    fn only_a_linked_journal_sync_follows_the_writes() {
        let mut f = Files::start(true).unwrap();
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        let fd = null.as_raw_fd();
        let write = |link| Call::Write { fd, ptr: b"x".as_ptr(), len: 1, off: 0, link };
        let sync = Call::Sync { fd, data: true, end: None };
        // (écriture liée, le fsync va sur le thread des fsync) ; un second fsync n'est jamais lié
        for (link, alone) in [(false, true), (true, false), (false, true)] {
            f.order(ud(K_JWRITE, 0), write(link)).unwrap();
            f.order(ud(K_JSYNC, 0), sync).unwrap();
            assert_eq!(f.syncs.as_ref().unwrap().busy(), alone, "écriture liée : {link}");
            f.order(ud(K_JSYNC, 0), sync).unwrap();
            assert!(f.syncs.as_ref().unwrap().busy());
            f.each().for_each(FileThread::flush);
            while f.each().any(|t| t.busy()) {
                f.poll();
                std::thread::yield_now();
            }
        }
    }
}
