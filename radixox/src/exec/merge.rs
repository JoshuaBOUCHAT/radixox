//! Thread de fusion d'une save (SAVE_DESIGN.md, « Save brute + thread de fusion ») : le
//! thread métier écrit deux fichiers bruts (`<tmp>.main` : en-tête et section principale,
//! `<tmp>.cow` : correctifs et pied), ce thread les met bout à bout, puis `fdatasync`.
//! Bout à bout, la paire est le format v5 : le chargeur ne change pas.
//! - avec zstd : les deux dans `<tmp>`, une trame zstd (contexte statique, aucune
//!   allocation) ;
//! - sans zstd : `<tmp>.cow` ajouté au bout de `<tmp>.main` (`copy_file_range`), qui
//!   devient le dump : le principal n'est pas réécrit.
//!
//! **En parallèle** ([`Parallel`], avec zstd) : le thread démarre dès que les fichiers existent, lit
//! ce que le parcours a déjà écrit ([`Merge::publish`]) et attend la suite sur un futex. La save
//! dure ce que dure le plus long des deux temps, au prix d'un second budget (deux arènes).
//! Dans tous les cas, sa sortie est lisible au fur et à mesure ([`Merge::written`]) : la
//! réplication l'envoie pendant qu'elle grandit (DURABILITY_DESIGN.md §17.4).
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
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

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

/// `RADIXOX_SAVE_PARALLEL` : compresser pendant le parcours plutôt qu'après.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parallel {
    /// Selon les CPU et la mémoire ([`Parallel::on`]).
    Auto { cpus: u32 },
    Yes,
    No,
}

/// Limite `maxmemory` à partir de laquelle le second budget est réservé d'office.
pub const PARALLEL_MAXMEMORY_MIN: u64 = 512 << 20;
/// CPU en dessous desquels la compression attend la fin du parcours.
pub const PARALLEL_CPUS_MIN: u32 = 2;
/// Niveau zstd quand la compression en parallèle n'a qu'un CPU à elle, partagé avec le reste
/// de la machine (`RADIXOX_SAVE_ZSTD` posé : ce niveau).
pub const LIGHT_LEVEL: i32 = 1;

impl Parallel {
    /// `io` : threads d'E/S du réseau (SQPOLL, workers d'I/O).
    pub fn from_env(io: u32) -> Self {
        let auto = || Self::Auto { cpus: cpus(io) };
        match radixox_lib::sys::env("RADIXOX_SAVE_PARALLEL").map(str::trim) {
            None | Some("" | "auto") => auto(),
            Some("yes" | "1") => Self::Yes,
            Some("no" | "0") => Self::No,
            Some(v) => {
                radixox_lib::rx_eprintln!("[bgsave] RADIXOX_SAVE_PARALLEL={v} invalide (auto, yes, no), automatique");
                auto()
            }
        }
    }

    /// Compresser pendant le parcours, sous cette limite (0 : sans limite).
    pub fn on(self, maxmemory: u64) -> bool {
        // sans `clone(2)` direct, le « thread » tourne sur place : il attendrait sans fin
        cfg!(target_arch = "x86_64")
            && match self {
                Self::Auto { cpus } => cpus >= PARALLEL_CPUS_MIN && (maxmemory == 0 || maxmemory >= PARALLEL_MAXMEMORY_MIN),
                Self::Yes => true,
                Self::No => false,
            }
    }

    /// Niveau zstd par défaut allégé : la compression prend le seul CPU libre.
    pub fn light(self) -> bool {
        matches!(self, Self::Auto { cpus: PARALLEL_CPUS_MIN })
    }
}

/// CPU utilisables par ce processus : affinité (y compris `RADIXOX_CPU_PIN`, dont le thread
/// hérite, et `RADIXOX_FILE_CPUS`, où il va) et quota du cgroup v2 (`cpu.max`), le plus petit,
/// moins ceux des `io` threads d'E/S du réseau.
fn cpus(io: u32) -> u32 {
    let mine = rustix::thread::sched_getaffinity(None).map_or(1, |s| s.count());
    let given: u32 = file_cpus().iter().map(|w| w.count_ones()).sum();
    // le thread métier, l'E/S du réseau et les CPU donnés au thread
    let mine = if given > 0 { 1 + io + given } else { mine };
    quota().map_or(mine, |q| mine.min(q)).saturating_sub(io).max(1)
}

/// Quota de CPU entier du cgroup v2 de ce processus et de ses parents ; `None` sans quota.
fn quota() -> Option<u32> {
    let read = |p: &str| crate::fs::read(p).ok().and_then(|b| String::from_utf8(b).ok());
    let own = read("/proc/self/cgroup")?;
    let mut path = own.lines().find_map(|l| l.strip_prefix("0::"))?.trim_end_matches('/');
    let mut min: Option<u32> = None;
    loop {
        if let Some(q) = read(&format!("/sys/fs/cgroup{path}/cpu.max")).and_then(|s| parse_quota(&s)) {
            min = Some(min.map_or(q, |m| m.min(q)));
        }
        let Some(i) = path.rfind('/') else { return min };
        path = &path[..i];
    }
}

/// `cpu.max` : « max 100000 » ou « <quota> <période> » ; CPU entiers, au moins 1.
fn parse_quota(s: &str) -> Option<u32> {
    let (quota, period) = s.trim().split_once(' ')?;
    let (quota, period): (u64, u64) = (quota.parse().ok()?, period.parse().ok()?);
    Some(quota.checked_div(period)?.max(1) as u32)
}

/// Mémoire d'une save, compression en parallèle comprise (un second budget).
pub fn save_mem_total(maxmemory: u64, parallel: bool) -> u64 {
    save_mem(maxmemory) as u64 * if parallel { 2 } else { 1 }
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
    /// Fichiers bruts, dans l'ordre du flux.
    src: [RawFd; 2],
    /// Leurs octets lisibles depuis le début, et leur longueur logique ([`UNKNOWN`] tant que
    /// la save les écrit).
    avail: [AtomicU64; 2],
    total: [AtomicU64; 2],
    /// Change à chaque nouvelle de `avail`, `total` ou `cancel` : le thread y dort.
    bell: AtomicU32,
    /// Octets de la sortie déjà écrits, à leur valeur finale.
    written: AtomicU64,
    /// La save écrit encore les fichiers bruts : leurs drapeaux sont à elle.
    parallel: bool,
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
    err: AtomicI32,
    out_len: AtomicU64,
}

/// Longueur d'un fichier brut encore en écriture.
const UNKNOWN: u64 = u64::MAX;

impl Job {
    fn ring(&self) {
        self.bell.fetch_add(1, Ordering::Release);
        let _ = rustix::thread::futex::wake(&self.bell, rustix::thread::futex::Flags::PRIVATE, 1);
    }

    /// Octets de `src[i]` à lire à partir de `off`, [`Job::io`] au plus ; attend qu'il y en ait
    /// autant, ou que la fin soit connue. 0 : fin du fichier.
    fn wait_input(&self, i: usize, off: u64) -> Result<usize, Errno> {
        use rustix::thread::futex;
        loop {
            let bell = self.bell.load(Ordering::Acquire);
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Errno::CANCELED);
            }
            // `total` d'abord : connu, tout est lisible
            let total = self.total[i].load(Ordering::Acquire);
            let end = if total == UNKNOWN { self.avail[i].load(Ordering::Acquire) } else { total };
            let n = (end - off).min(self.io as u64) as usize;
            if total != UNKNOWN || n == self.io {
                return Ok(n);
            }
            let _ = futex::wait(&self.bell, futex::Flags::PRIVATE, bell, None);
        }
    }
}

/// Fusion en cours : attendue (bloquant) au drop si elle tourne encore.
pub struct Merge {
    job: Box<Job>,
    /// Octets du principal annoncés au dernier réveil.
    told: u64,
    /// Son second budget, en parallèle (rendu après la sortie du thread).
    _arena: Option<Arena>,
}

impl Merge {
    /// Lance le thread de fusion : la pioche doit être toute rendue (plus rien en vol), le
    /// thread prend la même mémoire. `src` (principal puis correctifs) bout à bout, compressés
    /// dans `out` ; sans zstd (plan), les correctifs ajoutés au bout du principal (`out`
    /// ignoré). L'arène doit survivre à la fusion (la [`Merge`] est rendue avant elle).
    pub fn spawn(arena: &Arena, src: [(RawFd, u64); 2], out: RawFd) -> Result<Self, Errno> {
        let lens = src.map(|(_, len)| len);
        Self::launch(arena, src.map(|(fd, _)| fd), lens, out, false)
    }

    /// Lance le thread pendant que la save écrit encore `src` (avec zstd seulement), dans une
    /// arène à lui : la suite par [`publish`](Self::publish) puis [`close`](Self::close).
    pub fn spawn_parallel(plan: Plan, src: [RawFd; 2], out: RawFd) -> Result<Self, Errno> {
        debug_assert!(plan.zstd.is_some());
        let arena = Arena::new(plan)?;
        let mut m = Self::launch(&arena, src, [UNKNOWN; 2], out, true)?;
        m._arena = Some(arena);
        Ok(m)
    }

    fn launch(arena: &Arena, src: [RawFd; 2], lens: [u64; 2], out: RawFd, parallel: bool) -> Result<Self, Errno> {
        let job = Box::new(Job {
            tid: AtomicU32::new(0),
            cancel: AtomicBool::new(false),
            src,
            avail: lens.map(|n| AtomicU64::new(if n == UNKNOWN { 0 } else { n })),
            total: lens.map(AtomicU64::new),
            bell: AtomicU32::new(0),
            written: AtomicU64::new(0),
            parallel,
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
            err: AtomicI32::new(0),
            out_len: AtomicU64::new(0),
        });
        let arg = (&*job as *const Job).cast_mut().cast::<u8>();
        // SAFETY: pile dans l'arène (garde dessous), alignée ; boîte et arène gardées jusqu'à
        // la sortie du thread (drop de `Merge` : attente) ; `merge_main` suit les règles de
        // `thread` (appels système et zstd statique seulement).
        unsafe { thread::spawn(arena.stack_top(), &job.tid, merge_main, arg)? };
        Ok(Self { job, told: 0, _arena: None })
    }

    /// Le principal est écrit sans trou jusqu'à `len`.
    pub fn publish(&mut self, len: u64) {
        self.job.avail[0].store(len, Ordering::Release);
        // un réveil par lecture du thread, pas par écriture de la save
        if len - self.told >= self.job.io as u64 {
            self.told = len;
            self.job.ring();
        }
    }

    /// Les deux fichiers sont écrits en entier.
    pub fn close(&mut self, lens: [u64; 2]) {
        for (t, len) in self.job.total.iter().zip(lens) {
            t.store(len, Ordering::Release);
        }
        self.job.ring();
    }

    /// Octets de la sortie déjà écrits, qui ne changeront plus (avec zstd).
    pub fn written(&self) -> u64 {
        self.job.written.load(Ordering::Acquire)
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
        self.job.ring();
    }

    /// Résultat, le thread sorti : octets écrits dans `out`.
    pub fn result(&self) -> Result<u64, Errno> {
        debug_assert!(self.exited());
        match self.job.err.load(Ordering::Acquire) {
            0 => Ok(self.job.out_len.load(Ordering::Acquire)),
            e => Err(Errno::from_raw_os_error(e)),
        }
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
    let job = unsafe { &*arg.cast::<Job>() };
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
        Ok(n) => job.out_len.store(n, Ordering::Release),
        Err(e) => job.err.store(e.raw_os_error(), Ordering::Release),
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
    let ([main, cow], [main_len, cow_len]) = (job.src, job.total.each_ref().map(|t| t.load(Ordering::Acquire)));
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
    for (i, &src) in job.src.iter().enumerate() {
        let mut off = 0u64;
        loop {
            let n = job.wait_input(i, off)?;
            if n == 0 {
                break;
            }
            read_exact(src, rbuf, off, n)?;
            if job.parallel {
                let _ = rustix::fs::fadvise(fd(src), off, core::num::NonZeroU64::new(n as u64), rustix::fs::Advice::DontNeed);
            }
            off += n as u64;
            let mut input = zs::ZSTD_inBuffer { src: rbuf.as_ptr().cast(), size: n, pos: 0 };
            while input.pos < n {
                let spare = sink.spare();
                let mut output = zs::ZSTD_outBuffer { dst: spare.as_mut_ptr().cast(), size: spare.len(), pos: 0 };
                // SAFETY: contexte statique valide, tampons dans l'arène.
                zcheck(unsafe { zs::ZSTD_compressStream2(cctx, &mut output, &mut input, zs::ZSTD_EndDirective::ZSTD_e_continue) })?;
                sink.advance(output.pos)?;
                job.written.store(sink.off, Ordering::Release);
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
    // En parallèle, la save les écrit encore, à sa façon : lus tels quels.
    for raw in job.src.into_iter().filter(|_| !job.parallel) {
        let _ = rustix::fs::fadvise(fd(raw), 0, None, rustix::fs::Advice::DontNeed);
        set_direct(raw, true);
    }
    let n = match &job.zstd {
        Some(z) => compress(job, z, rbuf, wbuf)?,
        None => append(job, rbuf, wbuf)?,
    };
    for raw in [job.out, job.src[0], job.src[1]] {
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
    fn parallel_follows_cpus_and_memory() {
        const MIB: u64 = 1 << 20;
        let auto = |cpus| Parallel::Auto { cpus };
        assert!(!auto(1).on(0) && auto(2).on(0) && auto(8).on(0));
        assert!(!auto(8).on(511 * MIB) && auto(8).on(512 * MIB));
        assert!(Parallel::Yes.on(64 * MIB) && !Parallel::No.on(0));
        assert!(auto(2).light() && !auto(3).light() && !Parallel::Yes.light());
        assert_eq!(save_mem_total(0, true), 8 << 20);
        for (s, want) in [("max 100000\n", None), ("150000 100000\n", Some(1)), ("200000 100000", Some(2)), ("50000 100000", Some(1)), ("", None), ("5 0", None)] {
            assert_eq!(parse_quota(s), want, "{s:?}");
        }
        assert!(cpus(0) >= 1 && cpus(1) >= 1);
    }

    /// Le thread compresse pendant que les fichiers s'écrivent : ce qui est annoncé seulement,
    /// et la sortie déjà lisible est le début de la sortie finale.
    #[test]
    fn parallel_merge_follows_the_writer() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let (dir, mut files, want) = pair("par");
        // contenu incompressible : la sortie avance avec l'entrée
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let want: Vec<u8> = want.iter().map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
        let (main, cow) = want.split_at(5_000_123);
        files[0].set_len(0).unwrap();
        files[1].set_len(0).unwrap();
        let mut m = Merge::spawn_parallel(Plan::new(1 << 20, Some(3), None), [files[0].as_raw_fd(), files[1].as_raw_fd()], files[2].as_raw_fd()).unwrap();
        let mut early = Vec::new();
        let mut len = 0;
        for piece in main.chunks(64 << 10) {
            files[0].write_all(piece).unwrap();
            len += piece.len() as u64;
            m.publish(len);
            std::thread::sleep(std::time::Duration::from_millis(1));
            assert!(!m.exited());
            let n = m.written() as usize;
            if n > early.len() {
                early = std::fs::read(dir.join("o")).unwrap()[..n].to_vec();
            }
        }
        files[1].write_all(cow).unwrap();
        m.close([main.len() as u64, cow.len() as u64]);
        thread::join(m.tid());
        let n = m.result().unwrap();
        let out = std::fs::read(dir.join("o")).unwrap();
        assert_eq!(out.len() as u64, n);
        assert!(!early.is_empty() && out.starts_with(&early), "{} octets lus en route", early.len());
        let mut got = vec![0u8; want.len() + 1];
        let k = zstd_safe::decompress(&mut got[..], &out).unwrap();
        assert_eq!(&got[..k], &want[..]);
        // abandonné pendant qu'il attend la suite : il sort
        let m = Merge::spawn_parallel(Plan::new(1 << 20, Some(3), None), [files[0].as_raw_fd(), files[1].as_raw_fd()], files[2].as_raw_fd()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(m);
        let _ = std::fs::remove_dir_all(&dir);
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
