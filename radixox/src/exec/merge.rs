//! Thread de fusion d'une save (SAVE_DESIGN.md, « Save brute + thread de fusion ») : le
//! thread métier écrit deux fichiers bruts (`<tmp>.main` : en-tête et section principale,
//! `<tmp>.cow` : correctifs et pied), ce thread les met bout à bout, puis `fdatasync`.
//! Bout à bout, la paire est le format v5 : le chargeur ne change pas.
//! - avec zstd : les deux dans `<tmp>`, une trame zstd (contexte statique, aucune
//!   allocation) ;
//! - sans zstd : `<tmp>.cow` ajouté au bout de `<tmp>.main` (`copy_file_range`), qui
//!   devient le dump : le principal n'est pas réécrit.
//!
//! Le thread est épinglé sur `RADIXOX_FILE_CPUS` s'il est donné (avec les workers io-wq des
//! écritures : hors du cœur du serveur).
//!
//! **Mémoire de la save** ([`Plan`]) : un budget fixé au démarrage d'après `maxmemory`
//! ([`save_mem`] : 1 Mio au moins, 2 Mio à 256 Mio, 4 Mio dès 512 Mio et sans limite),
//! le même pour les deux temps de la save :
//! - parcours : tout le budget en pioche de tampons d'E/S de [`IO_BUF`] ;
//! - fusion (les tampons sont tous rendus) : pile du thread, tampons de lecture et de
//!   sortie, et le reste à la fenêtre zstd (plus grande fenêtre et tables qui tiennent, de
//!   [`WLOG_FORCED_MIN`] à [`WLOG_MAX`]).
//!
//! Une seule région anonyme ([`Arena`], sans huge pages) comptée au registre des pages tant
//! qu'elle vit ; hors save, `maxmemory` garde le budget libre (`Core::data_limit`). Rien ne
//! le dépasse, pas même une fenêtre imposée (`RADIXOX_SAVE_ZSTD_WINDOW`, réduite).

#[allow(unused_imports)]
use crate::prelude::*;

use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rustix::fd::{BorrowedFd, RawFd};
use rustix::io::Errno;
use zstd_safe::zstd_sys as zs;

use crate::direct::BLOCK;
use crate::thread::{self, GUARD, Mapping};

/// Taille d'un tampon de la pioche (écrit en `O_DIRECT` sans recopie).
pub const IO_BUF: usize = 64 << 10;
/// Budget minimal d'une save (pioche de 16 tampons, puis la fusion dans la même mémoire) :
/// assez pour finir proprement sous `maxmemory`, aussi petit qu'il soit.
pub const SAVE_MEM_MIN: usize = 1 << 20;
/// Plafond : 64 tampons, fenêtre zstd de 2^[`WLOG_MAX`] à la fusion. Au-delà, plus de débit
/// disque mesuré (64 Kio × 8 en vol saturent le SSD) ni de ratio (fenêtre).
pub const SAVE_MEM_MAX: usize = 4 << 20;
/// Part de `maxmemory` donnée à la save, arrondie à la puissance de deux en dessous :
/// 256 Mio → 2 Mio, 512 Mio → 4 Mio.
pub const SAVE_MEM_DIV: u64 = 128;
/// Part de la pioche toujours laissée aux correctifs : le principal ne prend un tampon que
/// s'il en reste plus de libres. La save s'arrête d'elle-même quand les correctifs ont
/// besoin de place.
pub const COW_RESERVE_DIV: usize = 4;
/// Écritures d'une save en vol au plus (un worker io-wq chacune sous `RADIXOX_FILE_CPUS`).
pub const WRITES_IN_FLIGHT: usize = 8;
/// Tampons de lecture et de sortie de la fusion : chacun budget / `MERGE_IO_DIV`
/// (128 Kio à 1 Mio, 512 Kio à 4 Mio ; 512 Kio et 1 Mio mesurés au même débit disque).
pub const MERGE_IO_DIV: usize = 8;
/// `setpriority` : la cible est un processus (un thread sous Linux, 0 = l'appelant).
const PRIO_PROCESS: usize = 0;
/// Pile du thread de fusion (zstd en flux en demande peu ; à réduire après mesure).
pub const STACK: usize = 256 << 10;
/// Fenêtre zstd automatique : 1 Mio au plus (en dessous, la plus grande qui tient au budget). Mesuré au niveau 3 sur 100 Mo
/// d'enregistrements JSON : 64 Kio → 41,4 % du brut, 256 Kio → 39,6 %, 1 Mio → 37,8 %,
/// 4 Mio → 37,6 %, 16 Mio → 37,5 % ; au-delà de 1 Mio, 0,3 % gagné pour 15 Mio de plus.
pub const WLOG_MAX: u32 = 20;
/// Fenêtres possibles : 1 Kio au moins ; imposée (`RADIXOX_SAVE_ZSTD_WINDOW`), au plus
/// 128 Mio, la limite par défaut d'un décodeur zstd (le chargement doit pouvoir lire le
/// dump), et toujours réduite à ce qui tient au budget.
pub const WLOG_FORCED_MIN: u32 = 10;
pub const WLOG_FORCED_MAX: u32 = 27;

/// Paramètres zstd retenus pour une save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZParams {
    pub level: i32,
    pub wlog: u32,
    pub hlog: u32,
    pub clog: u32,
    /// Contexte statique (`ZSTD_estimateCStreamSize_usingCParams`), arrondi à la page.
    pub ws: usize,
}

/// Paramètres de compression au niveau `level` avec une fenêtre de 2^`wlog` : les tables
/// suivent la fenêtre (grandies d'autant quand elle dépasse celle du niveau, bornées par
/// elle sinon).
fn zparams(level: i32, wlog: u32) -> ZParams {
    // SAFETY: fonction pure de libzstd (paramètres du niveau, taille de source inconnue).
    let mut p = unsafe { zs::ZSTD_getCParams(level, 0, 0) };
    let extra = wlog.saturating_sub(p.windowLog);
    p.windowLog = wlog;
    p.hashLog = (p.hashLog + extra).min(wlog);
    p.chainLog = (p.chainLog + extra).min(wlog + 1);
    // SAFETY: fonction pure.
    let ws = unsafe { zs::ZSTD_estimateCStreamSize_usingCParams(p) }.next_multiple_of(GUARD);
    ZParams { level, wlog, hlog: p.hashLog, clog: p.chainLog, ws }
}

/// Mémoire d'une save sous `maxmemory` (0 : sans limite) : `maxmemory` / [`SAVE_MEM_DIV`]
/// à la puissance de deux en dessous, entre [`SAVE_MEM_MIN`] et [`SAVE_MEM_MAX`].
pub fn save_mem(maxmemory: u64) -> usize {
    if maxmemory == 0 {
        return SAVE_MEM_MAX;
    }
    let share = (maxmemory / SAVE_MEM_DIV).min(SAVE_MEM_MAX as u64) as usize;
    if share == 0 { SAVE_MEM_MIN } else { (1 << share.ilog2()).clamp(SAVE_MEM_MIN, SAVE_MEM_MAX) }
}

/// Mémoire d'une save, choisie au démarrage d'après `maxmemory`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Budget ([`save_mem`]) : la pioche entière, puis la fusion dedans.
    pub budget: usize,
    /// Tampons de la pioche (budget / [`IO_BUF`]).
    pub bufs: usize,
    /// Tampon de lecture et tampon de sortie de la fusion, chacun.
    pub merge_io: usize,
    /// `None` : sortie brute (`RADIXOX_SAVE_ZSTD=0`).
    pub zstd: Option<ZParams>,
}

impl Plan {
    /// Tout tient dans le budget, contexte zstd compris : la plus grande fenêtre jusqu'à
    /// 2^[`WLOG_MAX`] (ou jusqu'à la fenêtre imposée, `RADIXOX_SAVE_ZSTD_WINDOW`) dont le
    /// contexte tient dans ce que laissent la pile et les deux tampons de la fusion ; aucune
    /// ne tient : sortie brute (n'arrive pas dès [`SAVE_MEM_MIN`]).
    pub fn new(maxmemory: u64, level: Option<i32>, wlog: Option<u32>) -> Self {
        let budget = save_mem(maxmemory);
        let merge_io = budget / MERGE_IO_DIV;
        let rest = budget.saturating_sub(STACK + 2 * merge_io);
        let top = wlog.map_or(WLOG_MAX, |w| w.clamp(WLOG_FORCED_MIN, WLOG_FORCED_MAX));
        let zstd = level.and_then(|l| (WLOG_FORCED_MIN..=top).rev().map(|w| zparams(l, w)).find(|z| z.ws <= rest));
        Self { budget, bufs: budget / IO_BUF, merge_io, zstd }
    }

    /// Tampons toujours laissés aux correctifs.
    pub fn cow_reserve(&self) -> usize {
        self.bufs / COW_RESERVE_DIV
    }

    /// Mémoire de la fusion : pile, lecture, sortie, contexte zstd.
    fn merge_len(&self) -> usize {
        STACK + 2 * self.merge_io + self.zstd.map_or(0, |z| z.ws)
    }

    /// Taille de l'arène : garde, puis le budget (la fusion tient dedans).
    pub fn arena_len(&self) -> usize {
        debug_assert!(self.merge_len() <= self.budget, "{self:?}");
        GUARD + self.budget
    }
}

/// Région de la save, après la page de garde. Parcours : `[tampons de la pioche]` ; fusion,
/// dans la même mémoire : `[pile | lecture | sortie | contexte zstd]`.
pub struct Arena {
    map: Mapping,
    pub plan: Plan,
}

impl Arena {
    /// Comptée au registre des pages entière (surestimé : rien n'est résident avant
    /// d'être touché), jusqu'au drop.
    pub fn new(plan: Plan) -> Result<Self, Errno> {
        let map = Mapping::new(plan.arena_len())?;
        map.guard(0, GUARD)?;
        // SAFETY: la région vient d'être créée, à nous ; un conseil seulement.
        unsafe { radixox_lib::sys::advise(map.ptr().as_ptr().add(GUARD).cast(), map.len() - GUARD, radixox_lib::sys::Advice::LinuxNoHugepage) };
        radixox_lib::pages::charge(map.len() - GUARD);
        Ok(Self { map, plan })
    }

    fn at(&self, off: usize) -> NonNull<u8> {
        // SAFETY: `off` dans la région (offsets calculés d'après le plan).
        unsafe { self.map.ptr().add(off) }
    }

    fn stack_top(&self) -> NonNull<u8> {
        self.at(GUARD + STACK)
    }

    /// Tampons de lecture et de sortie de la fusion.
    fn merge_bufs(&self) -> (NonNull<u8>, NonNull<u8>) {
        (self.at(GUARD + STACK), self.at(GUARD + STACK + self.plan.merge_io))
    }

    fn ws(&self) -> (NonNull<u8>, usize) {
        (self.at(GUARD + STACK + 2 * self.plan.merge_io), self.plan.zstd.map_or(0, |z| z.ws))
    }

    /// Le tampon `i` de la pioche (`< plan.bufs`), aligné sur la page.
    pub fn buf(&self, i: usize) -> NonNull<u8> {
        debug_assert!(i < self.plan.bufs);
        self.at(GUARD + i * IO_BUF)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        radixox_lib::pages::credit(self.map.len() - GUARD);
    }
}

/// Ce que le thread lit, écrit et rend. À adresse fixe (boîte) tant qu'il tourne ; le
/// thread métier ne lit les résultats qu'après sa sortie (`tid` à 0).
#[repr(C)]
struct Job {
    tid: AtomicU32,
    cancel: AtomicBool,
    /// Fichiers bruts et leur longueur logique, dans l'ordre du flux.
    src: [(RawFd, u64); 2],
    out: RawFd,
    zstd: Option<ZParams>,
    ws: (*mut u8, usize),
    read: *mut u8,
    write: *mut u8,
    io: usize,
    /// Masque d'affinité (`cpu_set_t` de 1024 CPU), vide : inchangée.
    cpus: [u64; 16],
    /// `nice` du thread (`RADIXOX_SAVE_MERGE_NICE`, 0 : inchangé).
    nice: i32,
    /// Résultat : 0 ou errno.
    err: i32,
    out_len: u64,
}

/// Fusion en cours : attendue (bloquant) au drop si elle tourne encore.
pub struct Merge {
    job: Box<Job>,
}

impl Merge {
    /// Lance le thread de fusion : la pioche doit être toute rendue (plus rien en vol), le
    /// thread prend la même mémoire. `src` (principal puis correctifs) bout à bout, compressés
    /// dans `out` ; sans zstd (plan), les correctifs ajoutés au bout du principal (`out`
    /// ignoré). L'arène doit survivre à la fusion (la [`Merge`] est rendue avant elle).
    pub fn spawn(arena: &Arena, src: [(RawFd, u64); 2], out: RawFd) -> Result<Self, Errno> {
        let job = Box::new(Job {
            tid: AtomicU32::new(0),
            cancel: AtomicBool::new(false),
            src,
            out,
            zstd: arena.plan.zstd,
            ws: {
                let (p, n) = arena.ws();
                (p.as_ptr(), n)
            },
            read: arena.merge_bufs().0.as_ptr(),
            write: arena.merge_bufs().1.as_ptr(),
            io: arena.plan.merge_io,
            cpus: file_cpus(),
            nice: merge_nice(),
            err: 0,
            out_len: 0,
        });
        let arg = (&*job as *const Job).cast_mut().cast::<u8>();
        // SAFETY: pile dans l'arène (garde dessous), alignée ; boîte et arène gardées jusqu'à
        // la sortie du thread (drop de `Merge` : attente) ; `merge_main` suit les règles de
        // `thread` (appels système et zstd statique seulement).
        unsafe { thread::spawn(arena.stack_top(), &job.tid, merge_main, arg)? };
        Ok(Self { job })
    }

    /// Mot `tid` : à 0 quand le thread est sorti (attente par futex dans la boucle).
    pub fn tid(&self) -> &AtomicU32 {
        &self.job.tid
    }

    pub fn exited(&self) -> bool {
        thread::exited(&self.job.tid)
    }

    /// Demande l'arrêt au prochain morceau (abandon de la save).
    pub fn cancel(&self) {
        self.job.cancel.store(true, Ordering::Relaxed);
    }

    /// Résultat, le thread sorti : octets écrits dans `out`.
    pub fn result(&self) -> Result<u64, Errno> {
        debug_assert!(self.exited());
        if self.job.err != 0 { Err(Errno::from_raw_os_error(self.job.err)) } else { Ok(self.job.out_len) }
    }
}

impl Drop for Merge {
    fn drop(&mut self) {
        self.cancel();
        thread::join(&self.job.tid);
    }
}

/// `RADIXOX_SAVE_MERGE_NICE` (-20 à 19), 0 sans la variable. Un nice haut protège le débit
/// des clients pendant la fusion, mais sous une charge qui sature le CPU du thread, la
/// fusion n'avance presque plus (19 : pas finie en 95 s sur 2 cœurs, 8 Gio).
fn merge_nice() -> i32 {
    radixox_lib::sys::env("RADIXOX_SAVE_MERGE_NICE").and_then(|v| v.trim().parse::<i32>().ok()).map_or(0, |n| n.clamp(-20, 19))
}

/// `RADIXOX_FILE_CPUS` (« 1 », « 1,7 ») en masque ; vide sans la variable.
fn file_cpus() -> [u64; 16] {
    let mut set = [0u64; 16];
    if let Some(v) = radixox_lib::sys::env("RADIXOX_FILE_CPUS") {
        for c in v.split(',').filter_map(|c| c.trim().parse::<usize>().ok()).filter(|&c| c < 1024) {
            set[c / 64] |= 1 << (c % 64);
        }
    }
    set
}

extern "C" fn merge_main(arg: *mut u8) {
    // SAFETY: `Job` de `Merge::spawn`, vivant jusqu'à notre sortie ; le thread métier n'y
    // touche plus (sauf `cancel`, atomique) avant.
    let job = unsafe { &mut *arg.cast::<Job>() };
    if job.cpus.iter().any(|&w| w != 0) {
        // SAFETY: masque à nous, 128 octets ; pid 0 = ce thread. Échec sans conséquence.
        let _ = unsafe { sc::syscall!(SCHED_SETAFFINITY, 0, core::mem::size_of_val(&job.cpus), job.cpus.as_ptr()) };
    }
    // `RADIXOX_SAVE_MERGE_NICE` : cède le CPU aux envois et au reste du serveur (nice par
    // thread sous Linux : `PRIO_PROCESS` et 0 = ce thread). Échec sans conséquence.
    if job.nice != 0 {
        // SAFETY: appel sans pointeur.
        let _ = unsafe { sc::syscall!(SETPRIORITY, PRIO_PROCESS, 0, job.nice as isize as usize) };
    }
    match run(job) {
        Ok(n) => job.out_len = n,
        Err(e) => job.err = e.raw_os_error(),
    }
}

fn fd(raw: RawFd) -> BorrowedFd<'static> {
    // SAFETY: descripteurs tenus par le BGSAVE jusqu'à la sortie du thread.
    unsafe { BorrowedFd::borrow_raw(raw) }
}

fn write_all(out: RawFd, mut buf: &[u8], off: &mut u64) -> Result<(), Errno> {
    while !buf.is_empty() {
        let n = rustix::io::pwrite(fd(out), buf, *off)?;
        if n == 0 {
            return Err(Errno::IO);
        }
        *off += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

/// Lit `[off, off + n)` de `src` dans `buf`. Lecture arrondie au bloc : le fichier peut
/// avoir `O_DIRECT` (posé par la boucle pour l'écrire), sa fin est tronquée à la fin
/// logique, la lecture s'arrête là.
fn read_exact(src: RawFd, buf: &mut [u8], off: u64, n: usize) -> Result<(), Errno> {
    let want = n.next_multiple_of(BLOCK).min(buf.len());
    let mut got = 0;
    while got < n {
        let r = rustix::io::pread(fd(src), &mut buf[got..want], off + got as u64)?;
        if r == 0 {
            return Err(Errno::IO);
        }
        got += r;
    }
    Ok(())
}

fn zcheck(r: usize) -> Result<usize, Errno> {
    // SAFETY: fonction pure.
    if unsafe { zs::ZSTD_isError(r) } != 0 { Err(Errno::IO) } else { Ok(r) }
}

/// Contexte zstd statique dans `ws`, aux paramètres du plan.
fn zinit(z: &ZParams, ws: (*mut u8, usize)) -> Result<*mut zs::ZSTD_CCtx, Errno> {
    // SAFETY: `ws` : région de l'arène à nous, alignée sur la page, de la taille estimée.
    let cctx = unsafe { zs::ZSTD_initStaticCStream(ws.0.cast(), ws.1) };
    if cctx.is_null() {
        return Err(Errno::NOMEM);
    }
    for (p, v) in [
        (zs::ZSTD_cParameter::ZSTD_c_compressionLevel, z.level),
        (zs::ZSTD_cParameter::ZSTD_c_windowLog, z.wlog as i32),
        (zs::ZSTD_cParameter::ZSTD_c_hashLog, z.hlog as i32),
        (zs::ZSTD_cParameter::ZSTD_c_chainLog, z.clog as i32),
    ] {
        // SAFETY: contexte valide.
        zcheck(unsafe { zs::ZSTD_CCtx_setParameter(cctx, p, v) })?;
    }
    Ok(cctx)
}

/// Pose ou retire `O_DIRECT` ; `false` si le système de fichiers le refuse.
fn set_direct(raw: RawFd, on: bool) -> bool {
    use rustix::fs::OFlags;
    let Ok(fl) = rustix::fs::fcntl_getfl(fd(raw)) else { return false };
    if fl.contains(OFlags::DIRECT) == on {
        return true;
    }
    let fl = if on { fl | OFlags::DIRECT } else { fl - OFlags::DIRECT };
    rustix::fs::fcntl_setfl(fd(raw), fl).is_ok()
}

/// Sortie séquentielle par un tampon aligné de l'arène. En `O_DIRECT` (hors du cache de
/// pages, que le cgroup compte et dont la réclamation freinait l'ajout : 80 Mo/s mesurés),
/// les écritures partent par tampons entiers ; une sortie qui commence au milieu d'un bloc
/// relit d'abord ce bloc, la fin est complétée de zéros puis tronquée.
struct Sink<'a> {
    out: RawFd,
    buf: &'a mut [u8],
    len: usize,
    /// Offset du fichier de `buf[0]`.
    off: u64,
    direct: bool,
}

impl<'a> Sink<'a> {
    fn new(out: RawFd, buf: &'a mut [u8], start: u64) -> Result<Self, Errno> {
        let direct = set_direct(out, true);
        let mut s = Self { out, buf, len: 0, off: start, direct };
        let head = (start % BLOCK as u64) as usize;
        if direct && head > 0 {
            s.off = start - head as u64;
            read_exact(out, s.buf, s.off, head)?;
            s.len = head;
        }
        Ok(s)
    }

    /// Place libre du tampon (sortie de zstd), à valider par [`Sink::advance`].
    fn spare(&mut self) -> &mut [u8] {
        &mut self.buf[self.len..]
    }

    fn advance(&mut self, n: usize) -> Result<(), Errno> {
        self.len += n;
        if self.len == self.buf.len() {
            write_all(self.out, self.buf, &mut self.off)?;
            self.len = 0;
        }
        Ok(())
    }

    fn put(&mut self, mut src: &[u8]) -> Result<(), Errno> {
        while !src.is_empty() {
            let n = src.len().min(self.buf.len() - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&src[..n]);
            src = &src[n..];
            self.advance(n)?;
        }
        Ok(())
    }

    /// Fin écrite, fichier à sa taille, `fdatasync` : la taille du fichier.
    fn finish(mut self) -> Result<u64, Errno> {
        let end = self.off + self.len as u64;
        if self.len > 0 {
            let n = if self.direct { self.len.next_multiple_of(BLOCK) } else { self.len };
            self.buf[self.len..n].fill(0);
            write_all(self.out, &self.buf[..n], &mut self.off)?;
        }
        if self.direct {
            rustix::fs::ftruncate(fd(self.out), end)?;
        }
        rustix::fs::fdatasync(fd(self.out))?;
        Ok(end)
    }
}

/// Sans zstd : les correctifs au bout du principal, qui devient le dump.
fn append(job: &Job, rbuf: &mut [u8], wbuf: &mut [u8]) -> Result<u64, Errno> {
    let [(main, main_len), (cow, cow_len)] = job.src;
    let mut sink = Sink::new(main, wbuf, main_len)?;
    if !sink.direct {
        // sans `O_DIRECT` : copie dans le noyau
        let (mut off_in, mut off_out) = (0u64, main_len);
        while off_in < cow_len {
            if job.cancel.load(Ordering::Relaxed) {
                return Err(Errno::CANCELED);
            }
            let want = ((cow_len - off_in) as usize).min(job.io);
            match rustix::fs::copy_file_range(fd(cow), Some(&mut off_in), fd(main), Some(&mut off_out), want) {
                Ok(0) => return Err(Errno::IO),
                Ok(_) => {}
                Err(Errno::XDEV | Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
                    read_exact(cow, rbuf, off_in, want)?;
                    write_all(main, &rbuf[..want], &mut off_out)?;
                    off_in += want as u64;
                }
                Err(e) => return Err(e),
            }
        }
        rustix::fs::fdatasync(fd(main))?;
        return Ok(off_out);
    }
    let mut off = 0u64;
    while off < cow_len {
        if job.cancel.load(Ordering::Relaxed) {
            return Err(Errno::CANCELED);
        }
        let n = ((cow_len - off) as usize).min(job.io);
        read_exact(cow, rbuf, off, n)?;
        sink.put(&rbuf[..n])?;
        off += n as u64;
    }
    sink.finish()
}

/// Avec zstd : les deux fichiers dans `out`, une trame.
fn compress(job: &Job, z: &ZParams, rbuf: &mut [u8], wbuf: &mut [u8]) -> Result<u64, Errno> {
    let cctx = zinit(z, job.ws)?;
    let mut sink = Sink::new(job.out, wbuf, 0)?;
    for &(src, len) in &job.src {
        let mut off = 0u64;
        while off < len {
            if job.cancel.load(Ordering::Relaxed) {
                return Err(Errno::CANCELED);
            }
            let n = ((len - off) as usize).min(job.io);
            read_exact(src, rbuf, off, n)?;
            off += n as u64;
            let mut input = zs::ZSTD_inBuffer { src: rbuf.as_ptr().cast(), size: n, pos: 0 };
            while input.pos < n {
                let spare = sink.spare();
                let mut output = zs::ZSTD_outBuffer { dst: spare.as_mut_ptr().cast(), size: spare.len(), pos: 0 };
                // SAFETY: contexte statique valide, tampons dans l'arène.
                zcheck(unsafe { zs::ZSTD_compressStream2(cctx, &mut output, &mut input, zs::ZSTD_EndDirective::ZSTD_e_continue) })?;
                sink.advance(output.pos)?;
            }
        }
    }
    loop {
        let spare = sink.spare();
        let mut input = zs::ZSTD_inBuffer { src: core::ptr::null(), size: 0, pos: 0 };
        let mut output = zs::ZSTD_outBuffer { dst: spare.as_mut_ptr().cast(), size: spare.len(), pos: 0 };
        // SAFETY: comme plus haut.
        let rem = zcheck(unsafe { zs::ZSTD_compressStream2(cctx, &mut output, &mut input, zs::ZSTD_EndDirective::ZSTD_e_end) })?;
        sink.advance(output.pos)?;
        if rem == 0 {
            break;
        }
    }
    sink.finish()
}

fn run(job: &Job) -> Result<u64, Errno> {
    // SAFETY: deux tampons distincts de l'arène, `io` octets chacun, à ce thread seul tant
    // qu'il tourne.
    let (rbuf, wbuf) = unsafe { (core::slice::from_raw_parts_mut(job.read, job.io), core::slice::from_raw_parts_mut(job.write, job.io)) };
    // La paire vient d'être écrite et `fsync` : son cache de pages (propre) part tout de
    // suite, et elle est relue en `O_DIRECT` si possible (lectures alignées, `read_exact`).
    for (raw, _) in job.src {
        let _ = rustix::fs::fadvise(fd(raw), 0, None, rustix::fs::Advice::DontNeed);
        set_direct(raw, true);
    }
    let n = match &job.zstd {
        Some(z) => compress(job, z, rbuf, wbuf)?,
        None => append(job, rbuf, wbuf)?,
    };
    for raw in [job.out, job.src[0].0, job.src[1].0] {
        let _ = rustix::fs::fadvise(fd(raw), 0, None, rustix::fs::Advice::DontNeed);
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_mem_follows_maxmemory() {
        const MIB: u64 = 1 << 20;
        assert_eq!(save_mem(0), SAVE_MEM_MAX, "sans limite");
        for (max, want) in [(1, 1), (16, 1), (128, 1), (255, 1), (256, 2), (300, 2), (512, 4), (1024, 4), (1 << 20, 4)] {
            assert_eq!(save_mem(max * MIB), want << 20, "maxmemory {max} Mio");
        }
    }

    #[test]
    fn plan_fits_in_budget_then_caps() {
        let mut last = 0;
        for mib in [1u64, 64, 256, 512, 1024, 0] {
            let p = Plan::new(mib << 20, Some(3), None);
            assert_eq!(p.bufs * IO_BUF, p.budget);
            assert!(p.arena_len() <= GUARD + p.budget, "fusion hors budget à {mib} Mio : {p:?}");
            let w = p.zstd.unwrap().wlog;
            assert!(w >= last, "fenêtre décroissante à {mib} Mio : {p:?}");
            last = w;
        }
        assert_eq!(Plan::new(1 << 20, Some(3), None).bufs, 16);
        assert_eq!(Plan::new(1 << 20, Some(3), None).cow_reserve(), 4);
        assert_eq!(Plan::new(0, Some(3), None).zstd.unwrap().wlog, WLOG_MAX);
        assert_eq!(Plan::new(1 << 30, None, None).zstd, None);
        // fenêtre imposée : réduite à ce qui tient au budget, jamais au-delà
        assert_eq!(Plan::new(0, Some(3), Some(12)).zstd.unwrap().wlog, 12);
        for (max, forced) in [(1u64 << 20, 24), (0, 24), (0, 40)] {
            let p = Plan::new(max, Some(3), Some(forced));
            assert!(p.zstd.unwrap().wlog <= WLOG_MAX, "{p:?}");
            assert!(p.merge_len() <= p.budget, "{p:?}");
        }
    }

    #[test]
    fn arena_is_charged_while_alive() {
        let c0 = radixox_lib::pages::charged();
        let a = Arena::new(Plan::new(1 << 20, Some(3), None)).unwrap();
        assert_eq!(radixox_lib::pages::charged() - c0, (a.len() - GUARD) as u64);
        drop(a);
        assert_eq!(radixox_lib::pages::charged(), c0);
    }

    /// Paire écrite dans un dossier temporaire : (principal, correctifs, sortie), contenu
    /// attendu bout à bout.
    fn pair(name: &str) -> (std::path::PathBuf, [std::fs::File; 3], Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("radixox-merge-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main: Vec<u8> = (0..3_000_000u32).flat_map(|i| (i % 251).to_le_bytes()).take(5_000_123).collect();
        let cow: Vec<u8> = (0..700_001u32).map(|i| (i * 7 % 256) as u8).collect();
        std::fs::write(dir.join("m"), &main).unwrap();
        std::fs::write(dir.join("c"), &cow).unwrap();
        let rw = |n: &str| std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join(n)).unwrap();
        let files = [rw("m"), rw("c"), rw("o")];
        (dir, files, [main, cow].concat())
    }

    fn merge(plan: Plan, files: &[std::fs::File; 3], lens: [u64; 2]) -> u64 {
        use std::os::fd::AsRawFd;
        let arena = Arena::new(plan).unwrap();
        let m = Merge::spawn(&arena, [(files[0].as_raw_fd(), lens[0]), (files[1].as_raw_fd(), lens[1])], files[2].as_raw_fd()).unwrap();
        thread::join(m.tid());
        m.result().unwrap()
    }

    #[test]
    fn raw_merge_appends_patches_to_main() {
        let (dir, files, want) = pair("raw");
        let lens = [5_000_123, 700_001];
        let n = merge(Plan::new(1 << 20, None, None), &files, lens);
        assert_eq!(n, want.len() as u64);
        assert_eq!(std::fs::read(dir.join("m")).unwrap(), want, "principal complété");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zstd_merge_is_one_frame_of_both_files() {
        let (dir, files, want) = pair("zstd");
        let lens = [5_000_123, 700_001];
        let n = merge(Plan::new(1 << 20, Some(3), None), &files, lens);
        let out = std::fs::read(dir.join("o")).unwrap();
        assert_eq!(out.len() as u64, n);
        assert!(out.len() < want.len() / 4, "compressé : {} octets", out.len());
        let mut got = vec![0u8; want.len() + 1];
        let k = zstd_safe::decompress(&mut got[..], &out).unwrap();
        assert_eq!(&got[..k], &want[..]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
