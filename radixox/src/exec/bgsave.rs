//! BGSAVE indépendant du runtime (SAVE_DESIGN.md §4, §5) : une machine à états
//! synchrone, avancée d'une tranche à la fois par la boucle, qui demande ses
//! écritures de fichier au lieu de les faire.
//!
//! **Save brute + thread de fusion** (SAVE_DESIGN.md, décision du 2026-12-18) : le thread
//! métier ne compresse plus. Il écrit deux fichiers bruts :
//! - `<tmp>.main` : en-tête, section principale (parcours), `T_END`, puis les sous-arbres
//!   détachés et les valeurs gardées (sortie du curseur jusqu'aux correctifs restants) ;
//! - `<tmp>.cow` : correctifs vidés pendant le parcours, au fil de l'eau, puis ceux restés
//!   en mémoire, `T_END` et le pied (crc des deux fichiers bout à bout, condensé).
//!
//! Bout à bout, ils forment le format v5. Déroulé : parcours par tranches → fermeture de la
//! barrière et vidage par tranches de la liste différée valart → dernières écritures →
//! fsync des deux fichiers → **thread de fusion** ([`super::merge`]) : les deux fichiers
//! dans `<tmp>`, compressés (zstd, contexte statique), fdatasync ; sa sortie est attendue
//! par un futex dans l'anneau (`FileOp::Wait`) → `rename` sur `dump.rxd`, suppression de la
//! paire, fsync du dossier. La création des fichiers et le renommage final sont des suites
//! [`FsTask`] exécutées hors de la boucle (DURABILITY_DESIGN.md §8.6).
//!
//! **En parallèle** ([`Parallel`]) : le thread de fusion démarre dès que les fichiers
//! sont créés et compresse ce qui est déjà écrit ([`BgSave::tell_merge`]) ; mêmes phases, celle
//! de la fusion n'est plus que l'attente de sa fin.
//!
//! **Mémoire** : une arène ([`Arena`]) dont la taille suit `maxmemory` ([`Plan`], 1 à
//! 4 Mio en tout) : pendant le parcours, une pioche de tampons alignés de [`IO_BUF`]
//! (écrits en `O_DIRECT` sans recopie), dont un quart toujours laissé aux correctifs ; à
//! la fusion, la même mémoire sert de pile, de tampons et de contexte zstd au thread.
//! Un tampon est prêté dès le début à la pile des grosses valeurs d'oxidart (grandes
//! chaînes écrasées pendant la save, gardées par un clone), d'autres au besoin tant que la
//! pioche en a de libres ([`BIG_LEND_DIV`]) ; vidées, ils reviennent à la pioche. Le parcours produit au plus [`STAGE_LIMIT`] octets
//! bruts à la fois, recopiés tout de suite dans le tampon de leur flux ; tous les tampons en
//! attente du disque, la production s'arrête.

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::collections::VecDeque;
use core::time::Duration;
use radixox_lib::rx_eprintln;
use radixox_lib::sys::{self, Instant};

use oxidart::save::format;
use oxidart::{OxidArt, SaveCursor};
use rustix::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};

use crate::direct::BLOCK;
use crate::error::{Error, Result};
use crate::fs;

use super::fs_task::{FdRef, FsTask};
use super::merge::{Arena, IO_BUF, LIGHT_LEVEL, Merge, Parallel, Plan};
use super::persist::Target;

pub use super::merge::WRITES_IN_FLIGHT;

// un tampon de la pioche = un bloc de la pile des grosses valeurs
const _: () = assert!(IO_BUF == OxidArt::save_big_block_len());

/// Part de la pioche que la pile des grosses valeurs peut emprunter au plus (1/2).
pub const BIG_LEND_DIV: usize = 2;

/// Budget d'une tranche de parcours ou de vidage (nœuds).
const TRANCHE_BUDGET: u32 = 512;
/// Octets bruts produits par le parcours avant d'être passés au tampon de leur flux.
const STAGE_LIMIT: usize = 64 << 10;
/// Niveau zstd par défaut (`RADIXOX_SAVE_ZSTD`, 0 = brut).
const DEFAULT_ZSTD_LEVEL: i32 = 3;
/// Part du thread que le BGSAVE s'accorde sous charge (`RADIXOX_SAVE_CPU_SHARE`).
pub const DEFAULT_CPU_SHARE: f64 = 0.1;

/// Paramètres de compression (`RADIXOX_SAVE_ZSTD`).
#[derive(Clone, Copy)]
pub struct ZstdConf {
    level: i32,
    /// Niveau demandé (`RADIXOX_SAVE_ZSTD`), pas celui par défaut.
    forced: bool,
    /// Fenêtre imposée (log2), `RADIXOX_SAVE_ZSTD_WINDOW` ; sinon choisie d'après le budget.
    wlog: Option<u32>,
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
    // taille à la Redis (`16mb`), arrondie à la puissance de deux inférieure
    let wlog = sys::env("RADIXOX_SAVE_ZSTD_WINDOW").and_then(|v| match super::maxmem::parse_size(v) {
        Some(n) if n > 0 => Some(n.ilog2()),
        _ => {
            rx_eprintln!("[bgsave] RADIXOX_SAVE_ZSTD_WINDOW={v} invalide, fenêtre automatique");
            None
        }
    });
    let forced = sys::env("RADIXOX_SAVE_ZSTD").is_some();
    Some(ZstdConf { forced, level: level.clamp(zstd_safe::min_c_level(), zstd_safe::max_c_level()), wlog })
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

/// Tampon d'écriture de taille fixe dans l'arène : `[start, len)` reste à écrire.
struct Buf {
    ptr: core::ptr::NonNull<u8>,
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

    /// Zéros après la fin jusqu'au bloc : une écriture `O_DIRECT` part arrondie au bloc
    /// sans recopie (`Direct::prepare_padded`).
    fn pad(&mut self) {
        let end = self.len.next_multiple_of(BLOCK).min(self.cap);
        // SAFETY: `[len, end)` est dans le tampon.
        unsafe { core::ptr::write_bytes(self.ptr.as_ptr().add(self.len), 0, end - self.len) };
    }
}

/// Écriture en vol : son tampon, son flux, l'offset de `buf.start`.
struct InFlight {
    buf: Buf,
    s: Stream,
    off: u64,
    /// Soumission (diagnostic : durée d'une écriture).
    at: Instant,
}

/// Flux brut : principal (`<tmp>.main`) ou correctifs (`<tmp>.cow`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stream {
    Main = 0,
    Cow = 1,
}

/// `lane` d'un CQE de fichier qui n'est pas une écriture (fsync, attente de la fusion).
pub const NOT_A_WRITE: u8 = u8::MAX;

/// Opération de fichier demandée par le BGSAVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOp {
    /// Écrire [`BgSave::writing`]`(lane)` à l'offset donné. `lane` : emplacement de
    /// l'écriture en vol (`< WRITES_IN_FLIGHT`).
    Write { fd: RawFd, off: u64, lane: u8 },
    /// fsync (données) du fichier.
    Sync { fd: RawFd },
    /// Attendre que le mot `addr` quitte la valeur `val` (futex : sortie du thread de
    /// fusion). Le mot reste à l'adresse jusqu'au CQE.
    Wait { addr: usize, val: u32 },
}

/// Où en est le BGSAVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Parcours (barrière ouverte).
    Walk,
    /// Barrière fermée, liste différée valart vidée par tranches.
    Drain,
    /// Dernières écritures.
    Flush,
    /// fsync des fichiers bruts, l'un après l'autre (le principal, puis les correctifs).
    Sync(Stream),
    /// Thread de fusion en cours.
    Merge,
    /// `rename` et fsync du dossier en vol.
    Finalize,
    Done,
}

pub struct BgSave {
    /// Thread de fusion. Premier champ : rendu (attendu) avant les fichiers et l'arène
    /// qu'il utilise.
    merge: Option<Merge>,
    /// Fusion lancée dès la création des fichiers.
    parallel: bool,
    /// `<tmp>` (sortie de la fusion), `<tmp>.main`, `<tmp>.cow`, une fois créés.
    files: Option<[OwnedFd; 3]>,
    arena: Arena,
    /// Numéro donné par le cœur : reconnaît les CQE d'un BGSAVE abandonné.
    pub id: u32,
    /// Fichier visé (`dump.rxd`, ou une base de l'AOF) et position du flux.
    target: Target,
    free: Vec<Buf>,
    /// Tampons prêtés à la pile des grosses valeurs d'oxidart (rendus vides, ou tous à la
    /// fin de la save).
    lent: Vec<Buf>,
    /// Tampon qui se remplit, par flux.
    cur: [Option<Buf>; 2],
    /// Tampons pleins à écrire, dans l'ordre.
    ready: VecDeque<(Buf, Stream)>,
    /// Écritures en vol, [`WRITES_IN_FLIGHT`] au plus, plusieurs par flux (offset fixé à
    /// la soumission) : le noyau lit le tampon jusqu'au CQE, jamais modifié avant. Les
    /// correctifs passent d'abord, et le principal laisse toujours une place pour eux.
    writing: [Option<InFlight>; WRITES_IN_FLIGHT],
    /// Octets soumis, par flux (offset de la prochaine écriture ; écrits une fois plus
    /// rien en vol).
    len: [u64; 2],
    /// Sortie brute du parcours pas encore passée à son flux : `stage[stage_pos..]`.
    stage: Vec<u8>,
    stage_pos: usize,
    /// Flux de la sortie du parcours : le principal, puis les correctifs à partir de la
    /// queue (`SaveCursor::at_tail`).
    route: Stream,
    /// Des correctifs attendent en mémoire faute de tampon libre : le parcours est
    /// suspendu jusqu'à leur départ (priorité aux correctifs, mémoire bornée).
    cow_blocked: bool,
    /// Suite de fichiers à lancer (création, puis renommage final).
    fs_req: Option<FsTask>,
    /// Une suite de fichiers est en vol.
    fs_in_flight: bool,
    /// Un fsync est en vol.
    sync_in_flight: bool,
    /// L'attente de la fin de la fusion est en vol.
    wait_in_flight: bool,
    cursor: Option<SaveCursor>,
    /// crc de chaque flux brut ; celui du pied = les deux bout à bout.
    crc: [crc32fast::Hasher; 2],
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
    raw_took: Duration,
    merge_took: Duration,
    finalize_took: Duration,
    /// Taille du fichier fusionné.
    merged: u64,
    /// Écriture la plus longue (soumission → CQE).
    write_max: Duration,
    /// Écrivains garés depuis (correctifs au-delà de la pioche), plus longue attente,
    /// attentes de plus de 10 ms.
    park_since: Option<Instant>,
    park_max: Duration,
    parks_long: u32,
}

impl BgSave {
    /// Ouvre la barrière de save ; les fichiers temporaires de `target` sont créés
    /// hors de la boucle ([`take_fs`](Self::take_fs)).
    /// `maxmemory` (0 : sans limite) fixe la mémoire de la save ([`Plan`]).
    /// `parallel` : compresser pendant le parcours, avec un second budget.
    pub fn start(art: &mut OxidArt, zstd: Option<ZstdConf>, target: Target, maxmemory: u64, parallel: Parallel) -> Result<Self> {
        if art.save_busy() {
            return Err(Error::msg("Background save already in progress"));
        }
        let t0 = Instant::now();
        let parallel_on = zstd.is_some() && parallel.on(maxmemory);
        let level = zstd.map(|c| if parallel_on && parallel.light() && !c.forced { LIGHT_LEVEL } else { c.level });
        let plan = Plan::new(maxmemory, level, zstd.and_then(|c| c.wlog));
        let arena = Arena::new(plan).map_err(|e| Error::from(radixox_lib::sys::OsError(e.raw_os_error())))?;
        // pris par la fin : les premiers tampons de l'arène d'abord (seuls résidents si peu servent)
        let free = (0..plan.bufs).rev().map(|i| Buf { ptr: arena.buf(i), cap: IO_BUF, len: 0, start: 0 }).collect();
        let mut create = FsTask::new();
        let wr = rustix::fs::OFlags::CREATE | rustix::fs::OFlags::TRUNC;
        create.open(&fs::join(&target.dir, &target.tmp), rustix::fs::OFlags::WRONLY | wr, rustix::fs::Mode::from_raw_mode(0o644));
        for path in raw_paths(&target) {
            create.open(&path, rustix::fs::OFlags::RDWR | wr, rustix::fs::Mode::from_raw_mode(0o600));
        }
        let mut stage = Vec::with_capacity(STAGE_LIMIT);
        let mut cursor = art.save_start_at(&mut stage, &target.pos);
        cursor.hold_tail();
        let mut free: Vec<Buf> = free;
        let mut lent = Vec::new();
        if let Some(b) = free.pop() {
            // SAFETY: tampon de l'arène (gardée par le BGSAVE jusqu'après la fin de la save),
            // retiré de la pioche jusqu'à son retour.
            unsafe { art.save_big_lend(b.ptr) };
            lent.push(b);
        }
        let mut crc = [crc32fast::Hasher::new(), crc32fast::Hasher::new()];
        crc[Stream::Main as usize].update(&stage);
        let start_took = t0.elapsed();
        Ok(Self {
            id: 0,
            target,
            files: None,
            merge: None,
            parallel: parallel_on,
            arena,
            free,
            lent,
            cur: [None, None],
            ready: VecDeque::with_capacity(plan.bufs),
            writing: [const { None }; WRITES_IN_FLIGHT],
            len: [0; 2],
            stage,
            stage_pos: 0,
            route: Stream::Main,
            cow_blocked: false,
            fs_req: Some(create),
            fs_in_flight: false,
            sync_in_flight: false,
            wait_in_flight: false,
            cursor: Some(cursor),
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
            raw_took: Duration::ZERO,
            merge_took: Duration::ZERO,
            finalize_took: Duration::ZERO,
            merged: 0,
            write_max: Duration::ZERO,
            park_since: None,
            park_max: Duration::ZERO,
            parks_long: 0,
        })
    }

    /// Temps de CPU pris par les tranches depuis le début.
    pub fn work(&self) -> Duration {
        self.work
    }

    pub fn started(&self) -> Instant {
        self.start
    }

    /// Le tampon de `s` a de la place, ou un tampon libre peut le remplacer.
    fn room(&self, s: Stream) -> bool {
        self.cur[s as usize].as_ref().is_some_and(|b| b.room() > 0) || self.can_take(s)
    }

    /// `s` peut prendre un tampon libre : les correctifs toujours, le principal seulement
    /// au-delà de la part gardée pour eux ([`Plan::cow_reserve`]).
    fn can_take(&self, s: Stream) -> bool {
        self.free.len() > if s == Stream::Main { self.arena.plan.cow_reserve() } else { 0 }
    }

    /// Une tranche ferait avancer la save (sinon on attend seulement le disque).
    pub fn wants_slice(&self) -> bool {
        if self.err.is_some() {
            return false;
        }
        match self.phase {
            Phase::Walk if self.cow_blocked => self.room(Stream::Cow),
            Phase::Walk => self.room(self.route),
            Phase::Drain => true,
            Phase::Flush => self.stage_pos < self.stage.len() && self.room(self.route),
            Phase::Sync(_) | Phase::Merge | Phase::Finalize | Phase::Done => false,
        }
    }

    /// Tampon de `s` avec de la place (un libre pris s'il le faut).
    fn buf(&mut self, s: Stream) -> Option<&mut Buf> {
        let i = s as usize;
        if self.cur[i].as_ref().is_none_or(|b| b.room() == 0) {
            self.full(s);
            if !self.can_take(s) {
                return None;
            }
            self.cur[i] = Some(self.free.pop()?);
        }
        self.cur[i].as_mut()
    }

    /// Tampon de `s` plein : à écrire.
    fn full(&mut self, s: Stream) {
        let i = s as usize;
        if self.cur[i].as_ref().is_some_and(|b| b.room() == 0) {
            self.ready.push_back((self.cur[i].take().unwrap(), s));
        }
    }

    /// Recopie `src` dans le tampon de `s` : octets consommés. S'arrête quand plus aucun
    /// tampon n'a de place.
    fn pump(&mut self, s: Stream, src: &[u8]) -> usize {
        let mut used = 0;
        while used < src.len() {
            let Some(b) = self.buf(s) else { break };
            let n = (src.len() - used).min(b.room());
            b.spare()[..n].copy_from_slice(&src[used..used + n]);
            b.len += n;
            used += n;
            self.full(s);
        }
        used
    }

    /// Sortie du parcours en attente passée à son flux ; `true` si tout est passé.
    fn pump_stage(&mut self) -> bool {
        if self.stage_pos < self.stage.len() {
            let stage = core::mem::take(&mut self.stage);
            self.stage_pos += self.pump(self.route, &stage[self.stage_pos..]);
            self.stage = stage;
            if self.stage_pos < self.stage.len() {
                return false;
            }
            self.stage.clear();
            self.stage_pos = 0;
        }
        true
    }

    /// Correctifs produits par les commandes passés tout de suite à la pioche (pendant le
    /// parcours) : ils n'attendent en mémoire que faute de tampon libre.
    pub fn take_cow(&mut self, art: &mut OxidArt) {
        if self.phase == Phase::Walk && self.err.is_none() && self.cursor.as_ref().is_some_and(|c| !c.at_tail()) {
            self.move_cow(art);
        }
    }

    /// La pioche peut prêter un tampon de plus à la pile des grosses valeurs : un tampon
    /// libre au moins reste pour vider les correctifs, la moitié de la pioche au plus prêtée.
    fn can_lend(&self) -> bool {
        self.free.len() > 1 && self.lent.len() < self.arena.plan.bufs / BIG_LEND_DIV
    }

    /// Pile des grosses valeurs : blocs vides rendus à la pioche ; les blocs empruntés au
    /// tas remplacés par des tampons de la pioche dès qu'elle peut (le budget d'abord) ;
    /// un bloc de plus prêté si elle en veut un.
    fn feed_big(&mut self, art: &mut OxidArt) {
        while let Some(p) = art.save_big_take_empty() {
            let Some(i) = self.lent.iter().position(|b| b.ptr == p) else { break };
            let b = self.lent.swap_remove(i);
            self.give(b);
        }
        while art.save_big_stolen() > 0 && self.can_lend() {
            let b = self.free.pop().expect("tampon libre");
            // SAFETY: comme au démarrage.
            let taken = unsafe { art.save_big_replace_stolen(b.ptr) };
            debug_assert!(taken);
            self.lent.push(b);
        }
        if art.save_big_wants_block() && self.can_lend() {
            let b = self.free.pop().expect("tampon libre");
            // SAFETY: comme au démarrage.
            unsafe { art.save_big_lend(b.ptr) };
            self.lent.push(b);
        }
    }

    /// Save finie ou abandonnée : oxidart a oublié les blocs prêtés, ils reviennent.
    fn take_back_lent(&mut self) {
        while let Some(b) = self.lent.pop() {
            self.give(b);
        }
    }

    /// Correctifs d'oxidart passés au tampon de leur flux ; plein, il part. Les grosses
    /// valeurs après les correctifs ordinaires (`save_cow_move`).
    fn move_cow(&mut self, art: &mut OxidArt) {
        // morceaux des conteneurs repris tout de suite : comptés pour garer les écrivains,
        // grosses valeurs dans la pile
        art.save_absorb_parts();
        self.feed_big(art);
        while art.save_cow_len() > 0 || art.save_big_pending() > 0 {
            let Some(b) = self.buf(Stream::Cow) else { return };
            let before = b.len;
            b.len += art.save_cow_move(b.spare());
            // SAFETY: `[before, len)` vient d'être écrit.
            let moved = unsafe { core::slice::from_raw_parts(b.ptr.as_ptr().add(before), b.len - before) };
            self.crc[Stream::Cow as usize].update(moved);
            self.full(Stream::Cow);
        }
    }

    /// Une tranche de calcul : parcours ou vidage.
    pub fn slice(&mut self, art: &mut OxidArt) {
        if self.err.is_some() {
            return;
        }
        let t = Instant::now();
        match self.phase {
            Phase::Walk => {
                if self.cursor.as_ref().is_some_and(|c| !c.at_tail()) {
                    self.move_cow(art);
                }
                // Correctifs d'abord : tant qu'il en reste en mémoire, le parcours (qui en
                // produirait d'autres en laissant les écritures toucher du T0) attend le
                // disque au lieu de les laisser s'accumuler.
                self.cow_blocked =
                    self.cursor.as_ref().is_some_and(|c| !c.at_tail()) && (art.save_cow_len() > 0 || art.save_big_pending() > 0);
                if !self.cow_blocked && self.pump_stage() {
                    let cur = self.cursor.as_mut().expect("curseur pendant le parcours");
                    if cur.at_tail() {
                        // Sortie du curseur passée au principal : la suite (correctifs restés
                        // en mémoire, `T_END`) va derrière ceux déjà dans leur flux.
                        self.route = Stream::Cow;
                        cur.release_tail();
                    }
                    if self.room(self.route) {
                        let cur = self.cursor.as_mut().unwrap();
                        let before = self.stage.len();
                        let done = art.save_step_limited(cur, &mut self.stage, TRANCHE_BUDGET, STAGE_LIMIT);
                        self.crc[self.route as usize].update(&self.stage[before..]);
                        if done {
                            // Le curseur ne contient que des idx et des valeurs possédées :
                            // libéré avant de fermer la barrière.
                            self.digest = cur.digest().value();
                            self.cursor = None;
                            art.end_save();
                            self.take_back_lent();
                            self.walk = self.start.elapsed();
                            let mut crc = self.crc[Stream::Main as usize].clone();
                            crc.combine(&self.crc[Stream::Cow as usize]);
                            let foot = format::footer(crc.finalize(), self.digest);
                            self.stage.extend_from_slice(&foot);
                            self.phase = Phase::Drain;
                        }
                        self.pump_stage();
                    }
                }
            }
            Phase::Drain => {
                self.pump_stage();
                if art.drain_deferred(TRANCHE_BUDGET) {
                    self.phase = Phase::Flush;
                }
            }
            Phase::Flush => {
                self.pump_stage();
            }
            Phase::Sync(_) | Phase::Merge | Phase::Finalize | Phase::Done => {}
        }
        let el = t.elapsed();
        self.work += el;
        self.max_slice = self.max_slice.max(el);
    }

    /// Production terminée (parcours et vidage) : il ne reste qu'à écrire.
    fn produced(&self) -> bool {
        self.phase == Phase::Flush && self.stage_pos == self.stage.len()
    }

    fn fd(&self, i: usize) -> Option<RawFd> {
        Some(self.files.as_ref()?[i].as_raw_fd())
    }

    /// Prochaine opération de fichier à soumettre, s'il y en a une (au plus une en vol).
    /// `None` aussi quand le BGSAVE est fini ou en erreur.
    pub fn next_file_op(&mut self) -> Option<FileOp> {
        if self.sync_in_flight || self.wait_in_flight || self.fs_in_flight || self.err.is_some() {
            return None;
        }
        if matches!(self.phase, Phase::Finalize | Phase::Done) {
            return None;
        }
        self.files.as_ref()?;
        // Sortie avant l'heure : la fusion en parallèle a échoué (disque plein…).
        if self.parallel
            && !matches!(self.phase, Phase::Sync(_) | Phase::Merge)
            && let Some(m) = self.merge.as_ref().filter(|m| m.exited())
        {
            let e = m.result().err().map_or(rustix::io::Errno::IO.raw_os_error(), |e| e.raw_os_error());
            self.err = Some(Error::from(radixox_lib::sys::OsError(e)));
            return None;
        }
        let writes = self.writing.iter().any(Option::is_some);
        match self.phase {
            Phase::Sync(_) | Phase::Merge if writes => return None,
            Phase::Sync(s) => {
                self.sync_in_flight = true;
                return Some(FileOp::Sync { fd: self.fd(1 + s as usize)? });
            }
            Phase::Merge => {
                let m = self.merge.as_ref()?;
                let tid = m.tid().load(core::sync::atomic::Ordering::Acquire);
                if tid == 0 {
                    // déjà sorti : rien à attendre
                    self.merge_exited();
                    return None;
                }
                self.wait_in_flight = true;
                return Some(FileOp::Wait { addr: m.tid().as_ptr() as usize, val: tid });
            }
            _ => {}
        }
        if self.produced() {
            // derniers tampons, partiels
            for s in [Stream::Main, Stream::Cow] {
                if let Some(b) = self.cur[s as usize].take() {
                    if b.len > 0 {
                        self.ready.push_back((b, s));
                    } else {
                        self.give(b);
                    }
                }
            }
        }
        // Correctifs d'abord (l'ordre de chaque flux est gardé) : leurs tampons reviennent
        // plus vite, la mémoire des correctifs reste bornée. Le principal laisse toujours
        // une place libre pour eux.
        let busy = self.writing.iter().filter(|w| w.is_some()).count();
        let lane = self.writing.iter().position(Option::is_none)?;
        for s in [Stream::Cow, Stream::Main] {
            if s == Stream::Main && busy + 1 >= WRITES_IN_FLIGHT {
                continue;
            }
            let Some(i) = self.ready.iter().position(|(_, x)| *x == s) else { continue };
            let (mut b, _) = self.ready.remove(i)?;
            b.pad();
            let off = self.len[s as usize];
            self.len[s as usize] += (b.len - b.start) as u64;
            let fd = self.fd(1 + s as usize)?;
            self.writing[lane] = Some(InFlight { buf: b, s, off, at: Instant::now() });
            return Some(FileOp::Write { fd, off, lane: lane as u8 });
        }
        if self.produced() && !writes && self.ready.is_empty() {
            self.raw_took = self.start.elapsed();
            if let Some(m) = self.merge.as_mut().filter(|_| self.parallel) {
                m.close(self.len);
            }
            self.phase = Phase::Sync(Stream::Main);
            self.sync_in_flight = true;
            return Some(FileOp::Sync { fd: self.fd(1)? });
        }
        None
    }

    fn give(&mut self, mut b: Buf) {
        b.len = 0;
        b.start = 0;
        self.free.push(b);
    }

    /// Octets de l'écriture en vol. Le tampon est aligné sur [`BLOCK`] et complété de zéros
    /// jusqu'au bloc suivant (écriture `O_DIRECT` sans recopie).
    pub fn writing(&self, lane: u8) -> &[u8] {
        self.writing.get(lane as usize).and_then(Option::as_ref).map_or(&[], |w| w.buf.data())
    }

    /// Fin d'une écriture (`res` : octets écrits ou `-errno`).
    pub fn write_done(&mut self, res: i32, lane: u8) {
        let Some(mut w) = self.writing.get_mut(lane as usize).and_then(Option::take) else { return };
        if res < 0 {
            self.err = Some(Error::from(radixox_lib::sys::OsError(-res)));
            self.give(w.buf);
            return;
        }
        let n = res as usize;
        w.buf.start += n;
        w.off += n as u64;
        if w.buf.start < w.buf.len {
            // Écriture courte (disque plein…) : le reste repart à sa place.
            self.writing[lane as usize] = Some(w);
            return;
        }
        self.writes += 1;
        self.write_max = self.write_max.max(w.at.elapsed());
        self.give(w.buf);
        self.tell_merge();
    }

    /// Octets du principal écrits sans trou (les écritures en vol finissent dans le désordre).
    fn main_written(&self) -> u64 {
        let pending = self.writing.iter().flatten().filter(|w| w.s == Stream::Main).map(|w| w.off).min();
        pending.unwrap_or(self.len[Stream::Main as usize])
    }

    /// Fusion en parallèle : elle peut lire jusque-là.
    fn tell_merge(&mut self) {
        let n = self.main_written();
        if let Some(m) = self.merge.as_mut().filter(|_| self.parallel) {
            m.publish(n);
        }
    }

    /// Le dump à mesure qu'il s'écrit : son fichier et les octets qui ne changeront plus.
    /// `None` : rien encore, ou fini (sous son nom définitif).
    pub fn growing(&self) -> Option<(String, u64)> {
        if self.files.is_none() || self.err.is_some() || matches!(self.phase, Phase::Finalize | Phase::Done) {
            return None;
        }
        // sans zstd, le principal est le dump, complété à la fusion
        Some(match self.arena.plan.zstd {
            Some(_) => (fs::join(&self.target.dir, &self.target.tmp), self.merge.as_ref()?.written()),
            None => (raw_paths(&self.target)[0].clone(), self.main_written()),
        })
    }

    /// Correctifs en mémoire (tas, comptés dans les données) que le parcours passera à
    /// leur tampon dès qu'un sera libre. Une écriture refusée faute de place peut attendre
    /// qu'ils partent plutôt qu'évincer (évincer viderait des nœuds : plus de correctifs).
    pub fn draining(&self, art: &OxidArt) -> u64 {
        if self.cursor.as_ref().is_some_and(|c| !c.at_tail()) { art.save_cow_len() as u64 } else { 0 }
    }

    /// Blocs de la pile des grosses valeurs empruntés au tas pendant le parcours (hors du
    /// budget de la save).
    fn stolen(&self, art: &OxidArt) -> usize {
        if self.cursor.as_ref().is_some_and(|c| !c.at_tail()) { art.save_big_stolen() } else { 0 }
    }

    /// Correctifs en attente au-delà d'un tampon (la pioche entière est prise), ou un bloc
    /// de grosses valeurs emprunté au tas : la save déborde de son budget, les écritures
    /// des clients (qui en produisent) attendent le disque. Le débordement est d'une
    /// fenêtre de commandes au plus, rendu dès que la save dépile.
    pub fn cow_full(&self, art: &OxidArt) -> bool {
        self.draining(art) > IO_BUF as u64 || self.stolen(art) > 0
    }

    /// Correctifs revenus sous la moitié d'un tampon et plus aucun emprunt au tas : les
    /// écrivains reprennent.
    pub fn cow_low(&self, art: &OxidArt) -> bool {
        self.draining(art) <= IO_BUF as u64 / 2 && self.stolen(art) == 0
    }

    /// Des écrivains sont garés (diagnostic).
    pub fn parked(&mut self) {
        self.park_since.get_or_insert_with(Instant::now);
    }

    /// Les écrivains garés repartent (diagnostic).
    pub fn unparked(&mut self) {
        if let Some(t) = self.park_since.take() {
            let d = t.elapsed();
            self.park_max = self.park_max.max(d);
            self.parks_long += (d > Duration::from_millis(10)) as u32;
        }
    }

    /// Octets du flux des correctifs (`<tmp>.cow`) de cette save.
    pub fn cow_spilled(&self) -> u64 {
        self.len[Stream::Cow as usize]
    }

    /// Mémoire de cette save (diagnostic).
    pub fn plan(&self) -> Plan {
        self.arena.plan
    }

    /// Écriture partielle à reprendre : même tampon, offset avancé.
    pub fn resume_write(&self, lane: u8) -> Option<FileOp> {
        let w = self.writing.get(lane as usize)?.as_ref()?;
        Some(FileOp::Write { fd: self.fd(1 + w.s as usize)?, off: w.off, lane })
    }

    /// CQE d'un BGSAVE abandonné : l'écriture `lane`, ou ([`NOT_A_WRITE`]) le fsync /
    /// l'attente en vol, n'est plus en vol.
    pub fn dead_done(&mut self, lane: u8) {
        if lane == NOT_A_WRITE {
            self.sync_in_flight = false;
            self.wait_in_flight = false;
        } else if let Some(w) = self.writing.get_mut(lane as usize) {
            *w = None;
        }
    }

    /// Fin d'un fsync : le suivant, ou le thread de fusion une fois les deux faits.
    pub fn sync_done(&mut self, res: i32) {
        self.sync_in_flight = false;
        if res < 0 {
            self.err = Some(Error::from(radixox_lib::sys::OsError(-res)));
            return;
        }
        match self.phase {
            Phase::Sync(Stream::Main) => self.phase = Phase::Sync(Stream::Cow),
            Phase::Sync(Stream::Cow) if self.parallel => self.phase = Phase::Merge,
            Phase::Sync(Stream::Cow) => self.start_merge(),
            _ => {}
        }
    }

    /// Lance le thread de fusion : les tampons sont tous rendus (plus rien en vol), il en
    /// prend deux.
    fn start_merge(&mut self) {
        let (Some(out), Some(main), Some(cow)) = (self.fd(0), self.fd(1), self.fd(2)) else { return };
        let src = [(main, self.len[Stream::Main as usize]), (cow, self.len[Stream::Cow as usize])];
        match Merge::spawn(&self.arena, src, out) {
            Ok(m) => {
                self.merge = Some(m);
                self.phase = Phase::Merge;
            }
            Err(e) => self.err = Some(Error::from(radixox_lib::sys::OsError(e.raw_os_error()))),
        }
    }

    /// Fin de l'attente de la fusion (`res` du futex : réveil, ou valeur déjà changée).
    pub fn wait_done(&mut self, _res: i32) {
        self.wait_in_flight = false;
        if self.merge.as_ref().is_some_and(|m| m.exited()) {
            self.merge_exited();
        }
        // sinon réveil sans sortie : l'attente repart (`next_file_op`)
    }

    /// Thread de fusion sorti : résultat lu, renommage final demandé.
    fn merge_exited(&mut self) {
        let Some(m) = self.merge.take() else { return };
        self.merge_took = self.start.elapsed() - self.raw_took;
        match m.result() {
            Ok(n) => self.merged = n,
            Err(e) => {
                self.err = Some(Error::from(radixox_lib::sys::OsError(e.raw_os_error())));
                return;
            }
        }
        self.phase = Phase::Finalize;
        let t = &self.target;
        let mut fin = FsTask::new();
        let [main, cow] = raw_paths(t);
        let tmp = fs::join(&t.dir, &t.tmp);
        // sans zstd, le principal complété est le dump
        let (done, unused) = if self.arena.plan.zstd.is_some() { (tmp, main) } else { (main, tmp) };
        fin.rename(&done, &fs::join(&t.dir, &t.name));
        fin.unlink(&unused, true);
        fin.unlink(&cow, true);
        fin.sync_dir(&t.dir);
        self.fs_req = Some(fin);
        self.finalize_took = self.start.elapsed();
    }

    /// Suite de fichiers à lancer : création des fichiers, puis renommage final.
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
                let mut take = |i| t.take_file(i);
                if let (Some(out), Some(main), Some(cow)) = (take(0), take(1), take(2)) {
                    let fds = [&main, &cow, &out].map(|f| f.as_raw_fd());
                    self.files = Some([out, main, cow]);
                    if self.parallel {
                        match Merge::spawn_parallel(self.arena.plan, [fds[0], fds[1]], fds[2]) {
                            Ok(m) => self.merge = Some(m),
                            Err(e) => self.err = Some(Error::from(radixox_lib::sys::OsError(e.raw_os_error()))),
                        }
                    }
                }
            }
        }
    }

    /// Fichier visé.
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Détruit la save, plus rien en vol ; rend la suite qui ferme ses fichiers, à faire hors
    /// de la boucle : le dernier `close` d'un fichier supprimé rend toutes ses pages (25 ms
    /// pour 400 Mo).
    pub fn retire(mut self) -> Option<FsTask> {
        let files = self.files.take();
        // attend le thread de fusion, qui s'en sert encore après un abandon
        drop(self);
        let mut t = FsTask::new();
        files?.into_iter().for_each(|f| t.close(FdRef::Raw(f.into_raw_fd())));
        Some(t)
    }

    /// Fini (ou en erreur et plus rien en vol) : rend le résultat.
    pub fn finished(&mut self, art: &mut OxidArt) -> Option<Result<()>> {
        if self.err.is_some() && !self.in_flight() {
            self.abort(art);
            return Some(Err(self.err.take().unwrap()));
        }
        (self.phase == Phase::Done).then(|| {
            let p = self.arena.plan;
            let raw = self.len[0] + self.len[1];
            rx_eprintln!(
                "[bgsave] {}{:.1} MB bruts ({:.1} MB de correctifs) en {:.2?} (parcours {:.2?}), {} écritures de {} Kio, CPU {:.2?} ; \
                 écriture max {:.2?}, écrivains garés max {:.2?} ({} fois > 10 ms) ; fusion {:.2?} → {:.1} MB ({}), arène {} Kio ; démarrage {:.2?}, tranche max {:.2?}, rename+fsync dossier {:.2?}",
                if self.parallel { "en parallèle, " } else { "" },
                raw as f64 / 1e6,
                self.len[1] as f64 / 1e6,
                self.raw_took,
                self.walk,
                self.writes,
                IO_BUF >> 10,
                self.work,
                self.write_max,
                self.park_max,
                self.parks_long,
                self.merge_took,
                self.merged as f64 / 1e6,
                match p.zstd {
                    Some(z) => format!("zstd {} fenêtre {} Kio", z.level, (1u64 << z.wlog) >> 10),
                    None => "brut".into(),
                },
                self.arena.len() >> 10,
                self.start_took,
                self.max_slice,
                self.finalize_took
            );
            Ok(())
        })
    }

    /// Abandon (erreur, arrêt du serveur) : barrière fermée si besoin, fusion arrêtée,
    /// fichiers temporaires supprimés. Une opération en vol garde le BGSAVE vivant
    /// jusqu'à son CQE (le cœur le met de côté).
    pub fn abort(&mut self, art: &mut OxidArt) {
        if self.cursor.take().is_some() || art.is_saving() {
            art.finish_save();
        }
        self.take_back_lent();
        if let Some(m) = &self.merge {
            m.cancel();
        }
        self.phase = Phase::Done;
        let _ = rustix::fs::unlink(fs::join(&self.target.dir, &self.target.tmp));
        for path in raw_paths(&self.target) {
            let _ = rustix::fs::unlink(&path);
        }
    }

    /// Un fsync est en vol.
    pub fn syncing(&self) -> bool {
        self.sync_in_flight
    }

    /// L'attente de la fin de la fusion est en vol.
    pub fn waiting(&self) -> bool {
        self.wait_in_flight
    }

    /// Une écriture, un fsync, l'attente de la fusion ou une suite de fichiers est en vol.
    pub fn in_flight(&self) -> bool {
        self.writing.iter().any(Option::is_some) || self.sync_in_flight || self.wait_in_flight || self.fs_in_flight
    }
}

/// Fichiers bruts de la save : `<tmp>.main`, `<tmp>.cow`, à côté du temporaire.
fn raw_paths(t: &Target) -> [String; 2] {
    [fs::join(&t.dir, &format!("{}.main", t.tmp)), fs::join(&t.dir, &format!("{}.cow", t.tmp))]
}
