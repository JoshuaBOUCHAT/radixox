//! Threads de fichiers : font à la place du métier les appels qui bloquent (`write`, `fsync`,
//! `rename`…), un à la fois, dans l'ordre reçu. Ils remplacent io-wq là où io_uring est
//! interdit (NET_THREADS_DESIGN.md §12.2).
//!
//! Aucun tampon ici : un ordre porte les pointeurs du métier, intacts jusqu'à la réponse. Un
//! descripteur n'est retenu que par son numéro : le métier ne le ferme pas avant la réponse
//! (io_uring, lui, prend le fichier à la soumission).

#[allow(unused_imports)]
use crate::prelude::*;

use core::ptr::NonNull;
use core::sync::atomic::Ordering;

use rustix::fd::{AsRawFd, RawFd};
use rustix::io::Errno;

use super::net::{FULL_PAUSE_NS, Shared, wake_master, with_signals_blocked};
use super::region::Region;
use super::spsc::{self, Consumer, Full, Producer};
use crate::thread;
use crate::uring::ECANCELED;

/// Pile : une boucle et un appel système.
const STACK: usize = 16 << 10;
/// Ordres en vol au plus par thread : les écritures d'une save, un cycle de l'AOF et une étape
/// par suite de fichiers en font une dizaine.
const QUEUE: u32 = 64;

/// Appel demandé. Chemins terminés par un zéro.
#[derive(Clone, Copy, Debug)]
pub enum Call {
    /// `link` : l'ordre suivant est annulé (`ECANCELED`) si l'écriture échoue ou reste courte,
    /// comme `IOSQE_IO_LINK`.
    Write { fd: RawFd, ptr: *const u8, len: u32, off: u64, link: bool },
    /// `end` : le fichier est d'abord ramené à cette taille.
    Sync { fd: RawFd, data: bool, end: Option<u64> },
    Open { path: *const u8, flags: u32, mode: u32 },
    Fallocate { fd: RawFd, off: u64, len: u64 },
    Truncate { fd: RawFd, len: u64 },
    Rename { from: *const u8, to: *const u8 },
    Unlink { path: *const u8 },
    Close { fd: RawFd },
    /// Fin du thread, après ce qui précède.
    Stop,
}

#[derive(Clone, Copy, Debug)]
pub struct FileOrder {
    /// Rendu avec le résultat.
    pub user_data: u64,
    pub call: Call,
}

// SAFETY: les pointeurs visent des octets que le métier ne touche plus jusqu'à la réponse.
unsafe impl Send for FileOrder {}

/// Résultat d'un ordre, comme celui d'un CQE : octets, descripteur, 0 ou `-errno`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileDone {
    pub user_data: u64,
    pub res: i32,
}

/// Fait l'appel, recommencé tant qu'un signal l'interrompt.
fn execute(call: Call) -> i32 {
    // SAFETY: pointeurs et descripteurs valides jusqu'à la réponse (contrat de l'ordre).
    let once = |call| unsafe {
        match call {
            Call::Write { fd, ptr, len, off, .. } => sc::syscall!(PWRITE64, fd, ptr, len, off),
            Call::Sync { fd, data: true, .. } => sc::syscall!(FDATASYNC, fd),
            Call::Sync { fd, data: false, .. } => sc::syscall!(FSYNC, fd),
            Call::Open { path, flags, mode } => sc::syscall!(OPENAT, rustix::fs::CWD.as_raw_fd(), path, flags, mode),
            Call::Fallocate { fd, off, len } => sc::syscall!(FALLOCATE, fd, 0, off, len),
            Call::Truncate { fd, len } => sc::syscall!(FTRUNCATE, fd, len),
            Call::Rename { from, to } => sc::syscall!(RENAME, from, to),
            Call::Unlink { path } => sc::syscall!(UNLINK, path),
            Call::Close { fd } => sc::syscall!(CLOSE, fd),
            Call::Stop => 0,
        }
    } as isize as i32;
    let retry = |call| {
        loop {
            let r = once(call);
            // Un `close` interrompu a déjà libéré le numéro : le refaire fermerait un autre fichier.
            if r != -Errno::INTR.raw_os_error() || matches!(call, Call::Close { .. }) {
                return r;
            }
        }
    };
    if let Call::Sync { fd, end: Some(len), .. } = call {
        let r = retry(Call::Truncate { fd, len });
        if r < 0 {
            return r;
        }
    }
    retry(call)
}

struct Thread {
    rx: Consumer<FileOrder>,
    tx: Producer<FileDone>,
    shared: NonNull<Shared>,
}

/// Un thread de fichiers, vu du métier.
pub struct FileThread {
    orders: Producer<FileOrder>,
    done: Consumer<FileDone>,
    /// Ordres sans réponse lue : jamais plus de [`QUEUE`], les deux files ont donc toujours
    /// de la place.
    in_flight: u32,
    dirty: bool,
    shared: NonNull<Shared>,
    // Rendue après `Drop`, qui a attendu la fin du thread.
    _region: Region,
}

impl FileThread {
    pub fn start() -> Result<Self, Errno> {
        // Ailleurs, `thread::spawn` exécute sur place.
        if !cfg!(target_arch = "x86_64") {
            return Err(Errno::NOSYS);
        }
        let size = Region::cost::<Shared>(1)
            + Region::cost::<Thread>(1)
            + spsc::cost::<FileOrder>(QUEUE)
            + spsc::cost::<FileDone>(QUEUE)
            + Region::stack_cost(STACK);
        let mut region = Region::new(size)?;
        let shared = region.take::<Shared>(1).ok_or(Errno::NOMEM)?;
        let state = region.take::<Thread>(1).ok_or(Errno::NOMEM)?;
        // SAFETY: les moitiés des files vivent dans la région, rendue après la fin du thread.
        let ((orders, rx), (tx, done)) =
            unsafe { (spsc::new(&mut region, QUEUE).ok_or(Errno::NOMEM)?, spsc::new(&mut region, QUEUE).ok_or(Errno::NOMEM)?) };
        let stack = region.take_stack(STACK)?;
        let t = Self { orders, done, in_flight: 0, dirty: false, shared, _region: region };
        // SAFETY: `state` est à nous jusqu'à `spawn`, puis au thread ; il n'a rien à détruire.
        // Tout ce qu'il touche vit dans la région. `run` suit les règles de `thread`.
        unsafe {
            state.write(Thread { rx, tx, shared });
            with_signals_blocked(|| thread::spawn(stack, &shared.as_ref().tid, run, state.as_ptr().cast()))?;
        }
        Ok(t)
    }

    fn shared(&self) -> &Shared {
        // SAFETY: dans la région, vivante autant que `self`.
        unsafe { self.shared.as_ref() }
    }

    /// Numéro du thread (affinité).
    pub fn tid(&self) -> i32 {
        self.shared().tid.load(Ordering::Acquire) as i32
    }

    /// Visible du thread au prochain [`flush`](Self::flush). `Err` : trop d'ordres en vol.
    pub fn order(&mut self, order: FileOrder) -> Result<(), Full<FileOrder>> {
        if self.in_flight == QUEUE {
            return Err(Full(order));
        }
        self.orders.push(order)?;
        self.in_flight += 1;
        self.dirty = true;
        Ok(())
    }

    /// Montre les ordres au thread et le réveille s'il dort.
    pub fn flush(&mut self) {
        if core::mem::take(&mut self.dirty) {
            self.orders.publish();
            if self.shared().bell.must_ring() {
                self.shared().bell.ring_now();
            }
        }
    }

    /// Prochaine réponse, dans l'ordre des demandes.
    pub fn poll(&mut self) -> Option<FileDone> {
        let d = self.done.pop()?;
        self.done.release();
        self.in_flight -= 1;
        Some(d)
    }

    pub fn has_work(&mut self) -> bool {
        !self.done.is_empty()
    }

    pub fn busy(&self) -> bool {
        self.in_flight > 0
    }
}

impl Drop for FileThread {
    /// Ce qui est demandé est fait avant la fin.
    fn drop(&mut self) {
        if !thread::exited(&self.shared().tid) {
            // file pleine et pas encore montrée : personne n'y ferait de place
            self.flush();
            let stop = FileOrder { user_data: 0, call: Call::Stop };
            while self.orders.push(stop).is_err() {
                rustix::thread::sched_yield();
            }
            self.orders.publish();
            self.shared().bell.ring_always();
        }
        thread::join(&self.shared().tid);
    }
}

extern "C" fn run(arg: *mut u8) {
    // SAFETY: `state` écrit par `start`, à nous jusqu'à notre sortie.
    let (t, bell) = unsafe {
        let t = &mut *arg.cast::<Thread>();
        let shared = t.shared;
        (t, &(*shared.as_ptr()).bell)
    };
    let mut broken = false;
    loop {
        let Some(FileOrder { user_data, call }) = t.rx.pop() else {
            bell.announce();
            if t.rx.is_empty() {
                bell.wait(None);
            }
            bell.awake();
            continue;
        };
        t.rx.release();
        if matches!(call, Call::Stop) {
            return;
        }
        let res = if core::mem::take(&mut broken) { -ECANCELED } else { execute(call) };
        if let Call::Write { len, link: true, .. } = call {
            broken = res != len as i32;
        }
        while t.tx.push(FileDone { user_data, res }).is_err() {
            // seulement pendant l'arrêt : le métier ne lit plus
            let _ = rustix::thread::nanosleep(&rustix::time::Timespec { tv_sec: 0, tv_nsec: FULL_PAUSE_NS });
        }
        t.tx.publish();
        wake_master();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(t: &mut FileThread) -> FileDone {
        t.flush();
        loop {
            if let Some(d) = t.poll() {
                return d;
            }
            std::thread::yield_now();
        }
    }

    fn order(t: &mut FileThread, user_data: u64, call: Call) {
        t.order(FileOrder { user_data, call }).unwrap();
    }

    #[test]
    fn a_file_is_created_written_synced_renamed_and_removed() {
        let dir = std::env::temp_dir().join(format!("radixox-filethread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |n: &str| std::ffi::CString::new(dir.join(n).to_str().unwrap()).unwrap();
        let (a, b) = (path("a"), path("b"));
        let mut t = FileThread::start().unwrap();
        let flags = rustix::fs::OFlags::CREATE | rustix::fs::OFlags::RDWR;
        order(&mut t, 1, Call::Open { path: a.as_ptr().cast(), flags: flags.bits(), mode: 0o600 });
        let FileDone { user_data: 1, res: fd @ 0.. } = wait(&mut t) else { panic!() };
        // plusieurs ordres à la fois, dans l'ordre ; la fin est tronquée avant le fsync
        order(&mut t, 2, Call::Write { fd, ptr: b"bonjour!!".as_ptr(), len: 9, off: 0, link: true });
        order(&mut t, 3, Call::Sync { fd, data: true, end: Some(7) });
        order(&mut t, 4, Call::Close { fd });
        order(&mut t, 5, Call::Rename { from: a.as_ptr().cast(), to: b.as_ptr().cast() });
        for (user_data, res) in [(2, 9), (3, 0), (4, 0), (5, 0)] {
            assert_eq!(wait(&mut t), FileDone { user_data, res });
        }
        assert!(!t.busy());
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"bonjour");
        order(&mut t, 6, Call::Unlink { path: b.as_ptr().cast() });
        order(&mut t, 7, Call::Unlink { path: b.as_ptr().cast() });
        assert_eq!(wait(&mut t).res, 0);
        assert_eq!(wait(&mut t).res, -Errno::NOENT.raw_os_error());
        drop(t);
        std::fs::remove_dir(&dir).unwrap();
    }

    /// Un fsync lié ne dit jamais « durable » après une écriture ratée, et le suivant repart.
    #[test]
    fn a_failed_write_cancels_its_linked_sync_only() {
        let f = std::fs::File::open("/dev/null").unwrap(); // lecture seule : EBADF
        let ok = std::fs::File::open(std::env::temp_dir()).unwrap();
        let mut t = FileThread::start().unwrap();
        let w = Call::Write { fd: f.as_raw_fd(), ptr: b"x".as_ptr(), len: 1, off: 0, link: true };
        order(&mut t, 1, w);
        order(&mut t, 2, Call::Sync { fd: ok.as_raw_fd(), data: true, end: None });
        order(&mut t, 3, Call::Sync { fd: ok.as_raw_fd(), data: true, end: None });
        assert_eq!(wait(&mut t).res, -Errno::BADF.raw_os_error());
        assert_eq!(wait(&mut t).res, -ECANCELED);
        assert_eq!(wait(&mut t).res, 0);
    }

    #[test]
    fn the_queue_is_bounded_and_stopping_does_what_was_asked() {
        let p = std::env::temp_dir().join(format!("radixox-filestop-{}", std::process::id()));
        let f = std::fs::File::create(&p).unwrap();
        let mut t = FileThread::start().unwrap();
        let w = |i: u32| Call::Write { fd: f.as_raw_fd(), ptr: b"x".as_ptr(), len: 1, off: i as u64, link: false };
        (0..QUEUE).for_each(|i| order(&mut t, i as u64, w(i)));
        assert!(t.order(FileOrder { user_data: 99, call: w(99) }).is_err());
        drop(t);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), QUEUE as u64);
        std::fs::remove_file(&p).unwrap();
    }
}
