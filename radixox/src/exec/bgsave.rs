//! BGSAVE indépendant du runtime (SAVE_DESIGN.md §4, §5) : une machine à états
//! synchrone, avancée d'une tranche à la fois par la boucle, qui demande ses
//! écritures de fichier au lieu de les faire.
//!
//! Déroulé : parcours par tranches (save sans COW : les nœuds modifiés avant leur passage
//! sont vidés dans les correctifs) → fermeture de la barrière et vidage par tranches de la
//! liste différée valart → fin de la compression zstd → dernières écritures → fsync →
//! `rename` sur `dump.rxd` → fsync du dossier. La création des fichiers et le renommage
//! final sont des suites [`FsTask`] exécutées hors de la boucle (DURABILITY_DESIGN.md §8.6).
//!
//! **Tampons prêtés par la réserve du GC** (SAVE_DESIGN.md) : [`SAVE_BUFS`] tampons de
//! taille fixe taillés dans des pages de la réserve du pool ([`radixox_lib::pool::lend_page`]),
//! déjà retirée de la limite des données : la save ne prend aucune mémoire de plus. Alignés,
//! de taille multiple du bloc : écrits en `O_DIRECT` sans recopie. Le parcours produit au
//! plus [`STAGE_LIMIT`] octets bruts à la fois, compressés ou recopiés tout de suite dans le
//! tampon du dump ; tous les tampons en attente du disque, la production s'arrête. Les
//! correctifs passent d'oxidart à leur tampon à chaque tranche ; plein, il part dans
//! `<tmp>.cow`. À la fin du parcours : le fichier relu, puis le tampon en cours, puis ce
//! qui reste en mémoire.

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::collections::VecDeque;
use core::alloc::Layout;
use core::ptr::NonNull;
use core::time::Duration;
use radixox_lib::rx_eprintln;
use radixox_lib::sys::{self, Instant};

use oxidart::compress::ZstdStream;
use oxidart::save::format;
use oxidart::{OxidArt, SaveCursor};
use rustix::fd::{AsRawFd, OwnedFd, RawFd};

use crate::direct::BLOCK;
use crate::error::{Error, Result};
use crate::fs;

use super::fs_task::FsTask;
use super::persist::Target;

/// Budget d'une tranche de parcours ou de vidage (nœuds).
const TRANCHE_BUDGET: u32 = 512;
/// Tampons d'écriture d'une save : un en vol, un par flux qui se remplit (dump,
/// correctifs), un d'avance.
pub const SAVE_BUFS: usize = 4;
/// Taille d'un tampon quand la réserve prête assez de pages (une page chacun).
const BUF_MAX: usize = radixox_lib::pool::PAGE;
/// Taille d'un tampon sans pool (tampons alignés sur le tas).
const BUF_HEAP: usize = 1 << 20;
/// Octets bruts produits par le parcours avant d'être passés au tampon du dump.
const STAGE_LIMIT: usize = 64 << 10;
/// Niveau zstd par défaut (`RADIXOX_SAVE_ZSTD`, 0 = brut).
const DEFAULT_ZSTD_LEVEL: i32 = 3;
/// Part du thread que le BGSAVE s'accorde sous charge (`RADIXOX_SAVE_CPU_SHARE`).
pub const DEFAULT_CPU_SHARE: f64 = 0.1;

/// Paramètres de compression (`RADIXOX_SAVE_ZSTD`).
#[derive(Clone, Copy)]
pub struct ZstdConf {
    level: i32,
}

pub fn zstd_conf() -> Option<ZstdConf> {
    let level = match sys::env("RADIXOX_SAVE_ZSTD") {
        Some(v) => v.parse().unwrap_or_else(|_| {
            rx_eprintln!("[bgsave] RADIXOX_SAVE_ZSTD={v} invalide, niveau {DEFAULT_ZSTD_LEVEL}");
            DEFAULT_ZSTD_LEVEL
        }),
        None => DEFAULT_ZSTD_LEVEL,
    };
    if level == 0 {
        return None;
    }
    Some(ZstdConf { level: level.clamp(zstd_safe::min_c_level(), zstd_safe::max_c_level()) })
}

/// Part du thread accordée au BGSAVE sous charge (entre 0 et 1).
pub fn cpu_share() -> f64 {
    match sys::env("RADIXOX_SAVE_CPU_SHARE") {
        None => DEFAULT_CPU_SHARE,
        Some(v) => match v.parse::<f64>() {
            Ok(x) if x > 0.0 && x <= 1.0 => x,
            _ => {
                rx_eprintln!("[bgsave] RADIXOX_SAVE_CPU_SHARE={v} invalide, {DEFAULT_CPU_SHARE}");
                DEFAULT_CPU_SHARE
            }
        },
    }
}

/// Tampon d'écriture de taille fixe : `[start, len)` reste à écrire.
struct Buf {
    ptr: NonNull<u8>,
    cap: usize,
    len: usize,
    start: usize,
}

impl Buf {
    fn room(&self) -> usize {
        self.cap - self.len
    }

    fn spare(&mut self) -> &mut [u8] {
        // SAFETY: `[len, cap)` est dans le tampon, à nous seuls (pas en vol).
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr().add(self.len), self.cap - self.len) }
    }

    fn data(&self) -> &[u8] {
        // SAFETY: `[start, len)` est écrit.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr().add(self.start), self.len - self.start) }
    }

    fn whole(&mut self) -> &mut [u8] {
        // SAFETY: tout le tampon, à nous seuls (pas en vol).
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.cap) }
    }

    /// Zéros après la fin jusqu'au bloc : une écriture `O_DIRECT` part arrondie au bloc
    /// sans recopie (`Direct::prepare_padded`).
    fn pad(&mut self) {
        let end = self.len.next_multiple_of(BLOCK).min(self.cap);
        // SAFETY: `[len, end)` est dans le tampon.
        unsafe { core::ptr::write_bytes(self.ptr.as_ptr().add(self.len), 0, end - self.len) };
    }
}

/// Les tampons de la save : pages prêtées par la réserve du GC (rendues à la fin), ou
/// tas aligné sans pool.
struct Bufs {
    free: Vec<Buf>,
    pages: Vec<NonNull<u8>>,
    heap: Option<(NonNull<u8>, Layout)>,
    size: usize,
}

impl Bufs {
    fn new() -> Self {
        let lend = radixox_lib::pool::lendable_pages().min(SAVE_BUFS);
        let pages: Vec<NonNull<u8>> = (0..lend).map_while(|_| radixox_lib::pool::lend_page()).collect();
        let mut free = Vec::with_capacity(SAVE_BUFS);
        if pages.is_empty() {
            let layout = Layout::from_size_align(BUF_HEAP * SAVE_BUFS, BLOCK).expect("tampons de save");
            // SAFETY: taille non nulle.
            let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) }).expect("tampons de save");
            for i in 0..SAVE_BUFS {
                // SAFETY: `i * BUF_HEAP` dans l'allocation.
                free.push(Buf { ptr: unsafe { ptr.add(i * BUF_HEAP) }, cap: BUF_HEAP, len: 0, start: 0 });
            }
            return Self { free, pages, heap: Some((ptr, layout)), size: BUF_HEAP };
        }
        // 4 tampons : une page chacun, ou des parts égales des pages prêtées (multiples du
        // bloc : 1 Mio à 2 pages, 512 Kio à 1)
        let size = (pages.len() * radixox_lib::pool::PAGE / SAVE_BUFS).min(BUF_MAX);
        let per_page = radixox_lib::pool::PAGE / size;
        for &p in &pages {
            for j in 0..per_page {
                if free.len() < SAVE_BUFS {
                    // SAFETY: `j * size` dans la page.
                    free.push(Buf { ptr: unsafe { p.add(j * size) }, cap: size, len: 0, start: 0 });
                }
            }
        }
        Self { free, pages, heap: None, size }
    }

    fn take(&mut self) -> Option<Buf> {
        self.free.pop()
    }

    fn give(&mut self, mut b: Buf) {
        b.len = 0;
        b.start = 0;
        self.free.push(b);
    }
}

impl Drop for Bufs {
    fn drop(&mut self) {
        for &p in &self.pages {
            // SAFETY: pages prêtées à cette save ; plus rien en vol (le cœur garde un BGSAVE
            // abandonné tant qu'une opération est en vol).
            unsafe { radixox_lib::pool::take_back(p) };
        }
        if let Some((ptr, layout)) = self.heap {
            // SAFETY: alloué par `Bufs::new` avec ce `layout`.
            unsafe { alloc::alloc::dealloc(ptr.as_ptr(), layout) };
        }
    }
}

/// Flux visé par un tampon plein.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Dump,
    Cow,
}

/// Opération de fichier demandée par le BGSAVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOp {
    /// Écrire [`BgSave::writing`] à l'offset donné.
    Write { fd: RawFd, off: u64 },
    /// Lire dans [`BgSave::reading_mut`] à l'offset donné (relecture des correctifs).
    Read { fd: RawFd, off: u64 },
    /// fsync (données) du fichier.
    Sync { fd: RawFd },
}

/// Où en est le BGSAVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Parcours (barrière ouverte), compression au fil de l'eau.
    Walk,
    /// Barrière fermée, liste différée valart vidée par tranches.
    Drain,
    /// Fin de la compression et des écritures.
    Flush,
    /// fsync en vol.
    Sync,
    /// `rename` et fsync du dossier en vol.
    Finalize,
    Done,
}

pub struct BgSave {
    /// Numéro donné par le cœur : reconnaît les CQE d'un BGSAVE abandonné.
    pub id: u32,
    /// Fichier visé (`dump.rxd`, ou une base de l'AOF) et position du flux.
    target: Target,
    /// Fichier temporaire, une fois créé (suite demandée au démarrage).
    file: Option<OwnedFd>,
    /// Fichier où partent les correctifs pendant la save, une fois créé.
    cow_file: Option<OwnedFd>,
    bufs: Bufs,
    /// Tampon du dump qui se remplit.
    dump: Option<Buf>,
    /// Tampon des correctifs qui se remplit.
    cow: Option<Buf>,
    /// Tampons pleins à écrire, dans l'ordre.
    ready: VecDeque<(Buf, Stream)>,
    /// Écriture en vol : le noyau lit le tampon jusqu'au CQE, jamais modifié avant.
    writing: Option<(Buf, Stream)>,
    /// Lecture des correctifs en vol.
    reading: Option<Buf>,
    /// Correctifs relus (ou dernier tampon des correctifs) à réinjecter dans le flux.
    replay: Option<Buf>,
    /// Octets écrits dans `cow_file`.
    cow_len: u64,
    /// Octets relus de `cow_file`.
    cow_read: u64,
    /// Sortie brute du parcours pas encore passée au tampon du dump : `stage[stage_pos..]`.
    stage: Vec<u8>,
    stage_pos: usize,
    /// Suite de fichiers à lancer (création, puis renommage final).
    fs_req: Option<FsTask>,
    /// Une suite de fichiers est en vol.
    fs_in_flight: bool,
    /// Octets écrits dans le dump.
    pos: u64,
    cur: Option<SaveCursor>,
    z: Option<ZstdStream>,
    /// Frame zstd terminée.
    z_done: bool,
    /// crc du flux brut (pied du dump).
    crc: crc32fast::Hasher,
    /// Condensé du contenu, connu à la fin du parcours (pied, DURABILITY_DESIGN.md §6.4).
    digest: u32,
    phase: Phase,
    err: Option<Error>,
    /// Temps passé dans les tranches, au repos compris (plancher de CPU).
    work: Duration,
    start: Instant,
    walk: Duration,
    writes: u64,
    /// Durées notables (diagnostic : pics de latence pendant une save).
    max_slice: Duration,
    start_took: Duration,
    finalize_took: Duration,
}

impl BgSave {
    /// Ouvre la barrière de save ; les fichiers temporaires de `target` sont créés
    /// hors de la boucle ([`take_fs`](Self::take_fs)).
    pub fn start(art: &mut OxidArt, zstd: Option<ZstdConf>, target: Target) -> Result<Self> {
        if art.save_busy() {
            return Err(Error::msg("Background save already in progress"));
        }
        let t0 = Instant::now();
        let mut create = FsTask::new();
        create.open(
            &fs::join(&target.dir, &target.tmp),
            rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::CREATE | rustix::fs::OFlags::TRUNC,
            rustix::fs::Mode::from_raw_mode(0o644),
        );
        create.open(
            &cow_path(&target),
            rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CREATE | rustix::fs::OFlags::TRUNC,
            rustix::fs::Mode::from_raw_mode(0o600),
        );
        let mut stage = Vec::with_capacity(STAGE_LIMIT);
        let mut cur = art.save_start_at(&mut stage, &target.pos);
        cur.hold_tail();
        let mut crc = crc32fast::Hasher::new();
        crc.update(&stage);
        let start_took = t0.elapsed();
        Ok(Self {
            id: 0,
            target,
            file: None,
            cow_file: None,
            bufs: Bufs::new(),
            dump: None,
            cow: None,
            ready: VecDeque::with_capacity(SAVE_BUFS),
            writing: None,
            reading: None,
            replay: None,
            cow_len: 0,
            cow_read: 0,
            stage,
            stage_pos: 0,
            fs_req: Some(create),
            fs_in_flight: false,
            pos: 0,
            cur: Some(cur),
            z: zstd.map(|c| ZstdStream::new(c.level)),
            z_done: false,
            crc,
            digest: 0,
            phase: Phase::Walk,
            err: None,
            work: Duration::ZERO,
            start: Instant::now(),
            walk: Duration::ZERO,
            writes: 0,
            max_slice: Duration::ZERO,
            start_took,
            finalize_took: Duration::ZERO,
        })
    }

    /// Temps de CPU pris par les tranches depuis le début.
    pub fn work(&self) -> Duration {
        self.work
    }

    pub fn started(&self) -> Instant {
        self.start
    }

    /// Le tampon du dump a de la place, ou un tampon libre peut le remplacer.
    fn dump_room(&self) -> bool {
        self.dump.as_ref().is_some_and(|b| b.room() > 0) || !self.bufs.free.is_empty()
    }

    /// Une tranche ferait avancer la save (sinon on attend seulement le disque).
    pub fn wants_slice(&self) -> bool {
        if self.err.is_some() {
            return false;
        }
        let input = self.stage_pos < self.stage.len() || self.replay.is_some();
        match self.phase {
            // à la queue, en attente de la relecture : rien à produire
            Phase::Walk if self.tail_wait() && !input => false,
            Phase::Walk => self.dump_room(),
            Phase::Drain => true,
            Phase::Flush => self.dump_room() && (input || (self.z.is_some() && !self.z_done)),
            Phase::Sync | Phase::Finalize | Phase::Done => false,
        }
    }

    /// Arrêtée avant les derniers correctifs, en attente de la relecture des siens.
    fn tail_wait(&self) -> bool {
        self.cur.as_ref().is_some_and(|c| c.at_tail()) && !self.readback_done()
    }

    /// Correctifs vidés sur disque tous écrits, relus et réinjectés, dernier tampon des
    /// correctifs compris.
    fn readback_done(&self) -> bool {
        self.cow.is_none()
            && self.replay.is_none()
            && self.reading.is_none()
            && self.cow_read == self.cow_len
            && !self.ready.iter().any(|(_, s)| *s == Stream::Cow)
            && !self.writing.as_ref().is_some_and(|(_, s)| *s == Stream::Cow)
    }

    /// Passe `src` au tampon du dump (compressé ou recopié) : octets consommés. S'arrête
    /// quand plus aucun tampon n'a de place.
    fn pump(&mut self, src: &[u8]) -> usize {
        let mut used = 0;
        while used < src.len() {
            if self.dump_buf().is_none() {
                break;
            }
            let b = self.dump.as_mut().unwrap();
            let (i, o) = match &mut self.z {
                Some(z) => z.compress_into(&src[used..], b.spare()),
                None => {
                    let n = (src.len() - used).min(b.room());
                    b.spare()[..n].copy_from_slice(&src[used..used + n]);
                    (n, n)
                }
            };
            b.len += o;
            used += i;
            self.full_dump();
        }
        used
    }

    /// Tampon du dump avec de la place (un libre pris s'il le faut).
    fn dump_buf(&mut self) -> Option<&mut Buf> {
        if self.dump.as_ref().is_none_or(|b| b.room() == 0) {
            self.full_dump();
            self.dump = Some(self.bufs.take()?);
        }
        self.dump.as_mut()
    }

    /// Tampon du dump plein : à écrire.
    fn full_dump(&mut self) {
        if self.dump.as_ref().is_some_and(|b| b.room() == 0) {
            self.ready.push_back((self.dump.take().unwrap(), Stream::Dump));
        }
    }

    /// Entrée en attente (sortie du parcours, correctifs relus) passée au dump ; `true` si
    /// tout est passé.
    fn pump_pending(&mut self) -> bool {
        if self.stage_pos < self.stage.len() {
            let stage = core::mem::take(&mut self.stage);
            self.stage_pos += self.pump(&stage[self.stage_pos..]);
            self.stage = stage;
            if self.stage_pos < self.stage.len() {
                return false;
            }
            self.stage.clear();
            self.stage_pos = 0;
        }
        if let Some(mut r) = self.replay.take() {
            let n = self.pump(r.data());
            r.start += n;
            if r.start < r.len {
                self.replay = Some(r);
                return false;
            }
            self.bufs.give(r);
        }
        true
    }

    /// Correctifs d'oxidart passés à leur tampon ; plein, il part.
    fn move_cow(&mut self, art: &mut OxidArt) {
        while art.save_cow_len() > 0 {
            if self.cow.is_none() {
                match self.bufs.take() {
                    Some(b) => self.cow = Some(b),
                    None => return,
                }
            }
            let b = self.cow.as_mut().unwrap();
            b.len += art.save_cow_move(b.spare());
            if b.room() == 0 {
                self.ready.push_back((self.cow.take().unwrap(), Stream::Cow));
            }
        }
    }

    /// Une tranche de calcul : parcours, vidage ou compression.
    pub fn slice(&mut self, art: &mut OxidArt) {
        if self.err.is_some() {
            return;
        }
        let t = Instant::now();
        match self.phase {
            Phase::Walk => {
                if self.cur.as_ref().is_some_and(|c| !c.at_tail()) {
                    self.move_cow(art);
                }
                if self.pump_pending() {
                    let readback = self.readback_done();
                    let room = self.dump_room();
                    let cur = self.cur.as_mut().expect("curseur pendant le parcours");
                    if cur.at_tail() && readback {
                        cur.release_tail();
                    }
                    if !cur.at_tail() && room {
                        let before = self.stage.len();
                        let done = art.save_step_limited(cur, &mut self.stage, TRANCHE_BUDGET, STAGE_LIMIT);
                        self.crc.update(&self.stage[before..]);
                        if done {
                            // Le curseur ne contient que des idx et des valeurs possédées :
                            // libéré avant de fermer la barrière.
                            self.digest = cur.digest().value();
                            self.cur = None;
                            art.end_save();
                            self.walk = self.start.elapsed();
                            let foot = format::footer(self.crc.clone().finalize(), self.digest);
                            self.stage.extend_from_slice(&foot);
                            self.phase = Phase::Drain;
                        }
                        self.pump_pending();
                    }
                }
            }
            Phase::Drain => {
                self.pump_pending();
                if art.drain_deferred(TRANCHE_BUDGET) {
                    self.phase = Phase::Flush;
                }
            }
            Phase::Flush => {
                if self.pump_pending() && !self.z_done && self.z.is_some() && self.dump_buf().is_some() {
                    let b = self.dump.as_mut().unwrap();
                    let (o, done) = self.z.as_mut().unwrap().finish_into(b.spare());
                    b.len += o;
                    self.z_done = done;
                    self.full_dump();
                }
            }
            Phase::Sync | Phase::Finalize | Phase::Done => {}
        }
        let el = t.elapsed();
        self.work += el;
        self.max_slice = self.max_slice.max(el);
    }

    /// Production terminée (parcours, vidage et compression) : il ne reste qu'à écrire.
    fn produced(&self) -> bool {
        self.phase == Phase::Flush && self.stage_pos == self.stage.len() && self.replay.is_none() && (self.z.is_none() || self.z_done)
    }

    /// Prochaine opération de fichier à soumettre, s'il y en a une (au plus une en vol).
    /// `None` aussi quand le BGSAVE est fini ou en erreur.
    pub fn next_file_op(&mut self) -> Option<FileOp> {
        if self.writing.is_some() || self.reading.is_some() || matches!(self.phase, Phase::Sync | Phase::Finalize | Phase::Done) {
            return None;
        }
        let fd = self.file.as_ref()?.as_raw_fd();
        let cfd = self.cow_file.as_ref()?.as_raw_fd();
        if self.err.is_some() {
            return None;
        }
        if self.produced()
            && let Some(b) = self.dump.take()
        {
            // dernier tampon du dump, partiel
            if b.len > 0 {
                self.ready.push_back((b, Stream::Dump));
            } else {
                self.bufs.give(b);
            }
        }
        if let Some((mut b, s)) = self.ready.pop_front() {
            b.pad();
            let off = if s == Stream::Dump { self.pos } else { self.cow_len };
            self.writing = Some((b, s));
            return Some(FileOp::Write { fd: if s == Stream::Dump { fd } else { cfd }, off });
        }
        if self.cur.as_ref().is_some_and(|c| c.at_tail()) && self.replay.is_none() {
            if self.cow_read < self.cow_len {
                let b = self.bufs.take()?;
                self.reading = Some(b);
                return Some(FileOp::Read { fd: cfd, off: self.cow_read });
            }
            // fichier relu : le dernier tampon des correctifs suit (dans le crc comme les
            // morceaux relus)
            if let Some(b) = self.cow.take() {
                self.crc.update(b.data());
                self.replay = Some(b);
            }
        }
        if self.produced() && self.dump.is_none() {
            self.phase = Phase::Sync;
            return Some(FileOp::Sync { fd });
        }
        None
    }

    /// Octets de l'écriture en vol. Le tampon est aligné sur [`BLOCK`] et complété de zéros
    /// jusqu'au bloc suivant (écriture `O_DIRECT` sans recopie).
    pub fn writing(&self) -> &[u8] {
        self.writing.as_ref().map_or(&[], |(b, _)| b.data())
    }

    /// Fin d'une écriture (`res` : octets écrits ou `-errno`).
    pub fn write_done(&mut self, res: i32) {
        let Some((mut b, s)) = self.writing.take() else { return };
        if res < 0 {
            self.err = Some(Error::from(radixox_lib::sys::OsError(-res)));
            self.bufs.give(b);
            return;
        }
        let n = res as usize;
        match s {
            Stream::Dump => self.pos += n as u64,
            Stream::Cow => self.cow_len += n as u64,
        }
        b.start += n;
        if b.start < b.len {
            // Écriture courte (disque plein…) : le reste repart.
            self.writing = Some((b, s));
            return;
        }
        self.writes += 1;
        self.bufs.give(b);
    }

    /// Correctifs en mémoire (tas, comptés dans les données) que le parcours passera à
    /// leur tampon dès qu'un sera libre. Une écriture refusée faute de place peut attendre
    /// qu'ils partent plutôt qu'évincer (évincer viderait des nœuds : plus de correctifs).
    pub fn draining(&self, art: &OxidArt) -> u64 {
        if self.cur.as_ref().is_some_and(|c| !c.at_tail()) { art.save_cow_len() as u64 } else { 0 }
    }

    /// Correctifs vidés sur disque pendant cette save (octets).
    pub fn cow_spilled(&self) -> u64 {
        self.cow_len
    }

    /// Taille des tampons de cette save (diagnostic).
    pub fn buf_size(&self) -> usize {
        self.bufs.size
    }

    /// Une lecture des correctifs est en vol.
    pub fn reading_in_flight(&self) -> bool {
        self.reading.is_some()
    }

    /// Tampon de la lecture en vol (multiple du bloc : les correctifs partent par tampons
    /// pleins).
    pub fn reading_mut(&mut self) -> &mut [u8] {
        let left = (self.cow_len - self.cow_read) as usize;
        match &mut self.reading {
            Some(b) => {
                let n = left.min(b.cap);
                &mut b.whole()[..n]
            }
            None => &mut [],
        }
    }

    /// Fin d'une lecture des correctifs : réinjectés dans le flux (avant la fin du dump).
    pub fn read_done(&mut self, res: i32) {
        let Some(mut b) = self.reading.take() else { return };
        if res <= 0 {
            let e = if res < 0 { -res } else { rustix::io::Errno::IO.raw_os_error() };
            self.err = Some(Error::from(radixox_lib::sys::OsError(e)));
            self.bufs.give(b);
            return;
        }
        let n = (res as u64).min(self.cow_len - self.cow_read) as usize;
        b.len = n;
        self.crc.update(b.data());
        self.cow_read += n as u64;
        self.replay = Some(b);
    }

    /// Écriture partielle à reprendre : même tampon, offset avancé.
    pub fn resume_write(&self) -> Option<FileOp> {
        let (_, s) = self.writing.as_ref()?;
        Some(match s {
            Stream::Cow => FileOp::Write { fd: self.cow_file.as_ref()?.as_raw_fd(), off: self.cow_len },
            Stream::Dump => FileOp::Write { fd: self.file.as_ref()?.as_raw_fd(), off: self.pos },
        })
    }

    /// Fin du fsync : reste le `rename` et le fsync du dossier, hors de la
    /// boucle ([`take_fs`](Self::take_fs)).
    pub fn sync_done(&mut self, res: i32) {
        if res < 0 {
            self.phase = Phase::Done;
            self.err = Some(Error::from(radixox_lib::sys::OsError(-res)));
            return;
        }
        self.phase = Phase::Finalize;
        let t = &self.target;
        let mut fin = FsTask::new();
        fin.rename(&fs::join(&t.dir, &t.tmp), &fs::join(&t.dir, &t.name));
        fin.unlink(&cow_path(t), true);
        fin.sync_dir(&t.dir);
        self.fs_req = Some(fin);
        self.finalize_took = self.start.elapsed();
    }

    /// Suite de fichiers à lancer : création du fichier, puis renommage final.
    pub fn take_fs(&mut self) -> Option<FsTask> {
        let t = self.fs_req.take()?;
        self.fs_in_flight = true;
        Some(t)
    }

    /// Retour de la suite lancée par [`take_fs`](Self::take_fs).
    pub fn fs_done(&mut self, mut t: FsTask) {
        self.fs_in_flight = false;
        let err = t.error();
        if self.phase == Phase::Finalize {
            self.finalize_took = self.start.elapsed() - self.finalize_took;
            self.phase = Phase::Done;
            self.err = err;
            return;
        }
        match err {
            Some(e) => self.err = Some(e),
            None => {
                self.file = t.take_file(0);
                self.cow_file = t.take_file(1);
            }
        }
    }

    /// Fichier visé.
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Fini (ou en erreur et plus rien en vol) : rend le résultat.
    pub fn finished(&mut self, art: &mut OxidArt) -> Option<Result<()>> {
        if self.err.is_some() && !self.in_flight() {
            self.abort(art);
            return Some(Err(self.err.take().unwrap()));
        }
        (self.phase == Phase::Done).then(|| {
            rx_eprintln!(
                "[bgsave] {:.1} MB écrits en {:.2?} (parcours {:.2?}) ; {} écritures de {} Kio, correctifs {:.1} MB, CPU {:.2?} ; \
                 démarrage {:.2?}, tranche max {:.2?}, rename+fsync dossier (hors boucle) {:.2?}",
                self.pos as f64 / 1e6,
                self.start.elapsed(),
                self.walk,
                self.writes,
                self.bufs.size >> 10,
                self.cow_len as f64 / 1e6,
                self.work,
                self.start_took,
                self.max_slice,
                self.finalize_took
            );
            Ok(())
        })
    }

    /// Abandon (erreur, arrêt du serveur) : barrière fermée si besoin, fichiers
    /// temporaires supprimés. Rien ne doit être en vol.
    pub fn abort(&mut self, art: &mut OxidArt) {
        if self.cur.take().is_some() || art.is_saving() {
            art.finish_save();
        }
        self.phase = Phase::Done;
        let _ = rustix::fs::unlink(&fs::join(&self.target.dir, &self.target.tmp));
        let _ = rustix::fs::unlink(&cow_path(&self.target));
    }

    /// Le fsync final est en vol.
    pub fn syncing(&self) -> bool {
        self.phase == Phase::Sync
    }

    /// Une écriture, une lecture, un fsync ou une suite de fichiers est en vol.
    pub fn in_flight(&self) -> bool {
        self.writing.is_some() || self.reading.is_some() || self.phase == Phase::Sync || self.fs_in_flight
    }
}

/// Fichier des correctifs vidés pendant la save : `<tmp>.cow`, à côté du temporaire.
fn cow_path(t: &Target) -> String {
    fs::join(&t.dir, &format!("{}.cow", t.tmp))
}
