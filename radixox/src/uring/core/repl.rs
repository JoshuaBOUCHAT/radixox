//! Réplication dans le cœur (DURABILITY_DESIGN.md §10).
//!
//! **Source** : chaque cible (`REPLICATE host port`) est un lien sortant, une
//! connexion du cœur dont les réponses sont lues ici, jamais exécutées. Les
//! blocs fermés du flux (`Stream::tap`) vont au backlog et aux liens en ligne
//! (`RXBLOCK`, les octets du disque). Une cible qui ne peut pas reprendre dans
//! le backlog reçoit un dump (`RXLOAD`, pris par un BGSAVE coupé dans le flux) ;
//! les blocs d'après la coupure partent en même temps, entre les morceaux du dump :
//! la source ne garde rien pour lui (§17.4).
//!
//! **Cible** : `RXHELLO`, `RXLOAD`, `RXBLOCK`, `RXTICK`, d'une connexion
//! authentifiée. Le mode suivi ([`Follow`]) prend l'horloge des blocs
//! (`Core::tick`) et refuse les écritures des clients (`exec_window`). Le dump et les
//! blocs reçus avec lui vont dans deux fichiers ; une fois le dump complet, il est chargé
//! puis les blocs rejoués, par tranches ([`Core::sync_slice`]) : entre deux, la boucle lit
//! le réseau, et la source ne prend pas de retard.

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::collections::VecDeque;
use core::time::Duration;
use radixox_lib::rx_eprintln;
use radixox_lib::sys::{Instant, OsError};
use oxidart::{LoadStats, Loader, OxidArt};
use rustix::fd::OwnedFd;
use rustix::fs::{Mode as FileMode, OFlags};

use radixox_lib::shared_frame::{SharedFrame as Frame, encode_array_len, encode_bulk, extend_encode};

use crate::exec::aof::{self, AofWriter, Manifest, ReplId, Resume, hex, new_replid, unhex};
use crate::exec::jobs::{FlushJob, Step};
use crate::exec::fs_task::FsTask;
use crate::exec::journal::{self, BadBlock, Blk, Cursor, Stream};
use crate::exec::persist::Target;
use crate::exec::resp_ok;
use crate::fs::{self, FdSource};

use super::super::conn::{ConnOut, Mode};
use super::{After, Core, FsOwner, Lane, Op, REPL_EVERY, Slot, Timer};
use core::cmp::Reverse;

/// Morceau de dump par `RXLOAD DATA`.
const LOAD_CHUNK: u64 = 1 << 20;
/// Dump en attente d'envoi au plus, par lien : la lecture du fichier suit
/// l'envoi.
const LOAD_WINDOW: usize = 4 << 20;
/// Dump envoyé jusqu'au bout de ce que la save a écrit : attente avant de regarder la suite.
const FEED_EVERY: Duration = Duration::from_millis(5);
/// Nouvel essai après une coupure ou un refus.
const RETRY: Duration = Duration::from_secs(1);
/// Dump reçu par une cible, avant son chargement, et blocs reçus d'ici la fin de celui-ci
/// (dans `RADIXOX_DIR`).
const LOAD_TMP: &str = "replica-sync.rxdb.tmp";
const LOAD_BLOCKS_TMP: &str = "replica-sync.rxj.tmp";
/// Dump chargé, ou blocs rejoués, entre deux lectures du réseau.
const LOAD_SLICE: u64 = if cfg!(test) { 4 << 10 } else { 1 << 20 };
/// Réponse aux clients pendant le chargement (texte de Redis).
pub(super) const LOADING: &str = "LOADING RadixOx is loading the dataset of its primary";
/// Époque de la réplication (dans `RADIXOX_DIR`), absente tant qu'elle vaut 0.
const EPOCH_FILE: &str = "repl-epoch";
/// Backlog non réglé, au plus cette part de `maxmemory` : avec des réplicas (64 Mio entiers
/// dès 1 Gio)…
const BACKLOG_SHARE: u64 = 16;
/// … et sans personne à servir.
const IDLE_BACKLOG_SHARE: u64 = 64;

// ── Histoires et époques (§17.3) ────────────────────────────────────────────

/// Histoire que la nôtre prolonge : les mêmes blocs jusqu'à `seq` compris.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct Prev {
    pub replid: ReplId,
    pub seq: u64,
}

/// Nombre de promotions connues, et si la dernière est la nôtre. Gardé sur disque : un
/// ancien primaire qui revient, ou un réplica relancé, ne doit pas l'oublier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in super::super) struct Epoch {
    pub n: u64,
    /// Ce serveur est le primaire de l'époque `n` : il ne suit personne de cette époque.
    pub primary: bool,
}

impl Epoch {
    fn parse(text: &str) -> Option<Self> {
        let (n, role) = text.trim().split_once(' ')?;
        let primary = match role {
            "primary" => true,
            "replica" => false,
            _ => return None,
        };
        Some(Self { n: n.parse().ok()?, primary })
    }

    fn render(self) -> String {
        format!("{} {}\n", self.n, if self.primary { "primary" } else { "replica" })
    }

    fn write(self, dir: &str) -> crate::Result<()> {
        let path = fs::join(dir, EPOCH_FILE);
        let tmp = format!("{path}.tmp");
        let f = fs::create(&tmp)?;
        fs::write_all(&f, self.render().as_bytes())?;
        rustix::fs::fdatasync(&f)?;
        drop(f);
        rustix::fs::rename(&tmp, &path)?;
        fs::sync_dir(dir)
    }
}

/// Histoire suivie quand le contenu n'est celui d'aucune : tout est à recharger.
const NO_HISTORY: ReplId = [0; 20];

// ── Source ──────────────────────────────────────────────────────────────────

pub(in super::super) enum State {
    /// Pas de connexion : nouvel essai à `retry_at`.
    Down { retry_at: Instant },
    Connecting,
    /// `RXHELLO` envoyé, réponse attendue.
    Hello,
    /// Synchronisation complète : attend un BGSAVE. Une fois lancé (`Link::base`), les blocs
    /// d'après sa coupure partent déjà.
    WaitSave,
    /// Envoi du dump, de `off` à `len` (`None` : la save l'écrit encore, il est lisible
    /// jusqu'à [`BgSave::growing`](crate::exec::bgsave::BgSave::growing)).
    Loading { file: OwnedFd, off: u64, len: Option<u64> },
    Online,
}

impl State {
    fn name(&self) -> &'static str {
        match self {
            State::Down { .. } => "down",
            State::Connecting => "connecting",
            State::Hello => "handshake",
            State::WaitSave | State::Loading { .. } => "sync",
            State::Online => "online",
        }
    }
}

/// Réponse attendue de la cible, dans l'ordre des commandes envoyées.
#[derive(Debug)]
enum Expect {
    Auth,
    Hello,
    Load,
    /// Fin du dump : la cible est à la coupure `seq`, offset `end`.
    LoadEnd { seq: u64, end: u64 },
    /// `:seq` ; `end` : offset du flux après ce bloc.
    Block { seq: u64, end: u64 },
    Tick,
}

#[derive(Debug)]
enum Reply<'a> {
    Ok,
    Err(&'a [u8]),
    Int(i64),
}

pub(in super::super) struct Link {
    pub host: String,
    pub port: u16,
    auth: Option<Vec<u8>>,
    pub state: State,
    /// Connexion en cours : (slot, époque).
    pub slot: Option<(Slot, u32)>,
    expect: VecDeque<Expect>,
    /// Synchronisation complète : coupure du dump (`seq`, offset du flux après elle),
    /// jusqu'à ce que la cible l'ait chargé.
    base: Option<(u64, u64)>,
    /// Prochain bloc à envoyer.
    next_seq: u64,
    /// Dernier bloc acquitté, offset du flux après lui.
    acked_seq: u64,
    acked_offset: u64,
    /// En ligne, mais avec encore le retard d'une synchronisation (blocs écrits pendant le
    /// dump, ou repris du backlog) : sa limite reste `repl_max_lag` jusqu'à ce qu'il soit
    /// passé une fois sous `repl_online_lag`.
    catching_up: bool,
    /// Raison de la prochaine coupure (posée avant `drain`).
    why: Option<String>,
    /// Dernière erreur journalisée : un essai qui échoue pareil toutes les
    /// secondes ne remplit pas les logs.
    last_err: Option<String>,
}

impl Link {
    fn new(host: String, port: u16, auth: Option<Vec<u8>>, now: Instant) -> Self {
        Self {
            host,
            port,
            auth,
            state: State::Down { retry_at: now },
            slot: None,
            expect: VecDeque::new(),
            base: None,
            next_seq: 0,
            acked_seq: 0,
            acked_offset: 0,
            catching_up: false,
            why: None,
            last_err: None,
        }
    }

    /// Ajoute `RXBLOCK <b>` à `out` (le bloc doit être le suivant).
    fn push_block(&mut self, o: &mut ConnOut, b: &[u8]) {
        debug_assert_eq!(blk_seq(b), self.next_seq);
        o.out.extend_from_slice(b"*2\r\n$7\r\nRXBLOCK\r\n");
        encode_bulk(&mut o.out, b);
        self.expect.push_back(Expect::Block { seq: self.next_seq, end: blk_end(b) });
        self.next_seq += 1;
    }

    /// Octets qui attendent de partir vers la cible.
    fn lag_bytes(o: &ConnOut) -> u64 {
        (o.out.len() + o.sending.len()) as u64
    }
}

/// Source de réplication : cibles et backlog des derniers blocs.
pub(in super::super) struct Source {
    pub links: Vec<Link>,
    backlog: VecDeque<Blk>,
    backlog_bytes: u64,
    /// Synchronisations complètes / reprises partielles (`sync_full`,
    /// `sync_partial_ok` de Valkey).
    full_syncs: u64,
    partial_syncs: u64,
}

impl Source {
    /// Octets tenus par le backlog (`maxmemory` : déjà au registre).
    pub fn backlog_bytes(&self) -> u64 {
        self.backlog_bytes
    }
}

// ── Cible ───────────────────────────────────────────────────────────────────

/// Mode suivi : l'histoire suivie et la position du dernier bloc appliqué.
pub(in super::super) struct Follow {
    pub replid: ReplId,
    pub cur: Cursor,
    /// Ce que la source a dit de l'histoire précédente : redit à nos cibles.
    pub prev: Option<Prev>,
}

/// La connexion de la source qui nous pousse.
#[derive(Clone, Copy)]
pub(in super::super) struct Upstream {
    pub slot: Slot,
    pub epoch: u32,
    /// L'histoire et l'époque annoncées par son `RXHELLO` (adoptées au `RXLOAD END`).
    replid: ReplId,
    src_epoch: u64,
    prev: Option<Prev>,
}

/// Connexion en `WAIT` : réveillée quand `replicas` cibles ont acquitté
/// `mark`, ou à `deadline`.
pub(in super::super) struct Waiter {
    pub slot: Slot,
    pub epoch: u32,
    mark: u64,
    replicas: u64,
    pub deadline: Option<Instant>,
}

/// Synchronisation complète, de `RXLOAD BEGIN` à la fin du rejeu.
pub(in super::super) struct LoadIn {
    id: u32,
    up: Upstream,
    dump: Received,
    /// Blocs d'après la coupure du dump, tels quels : avec l'AOF, ce fichier devient son
    /// premier segment.
    blocks: Received,
    /// Coupure annoncée du dump, puis dernier bloc reçu.
    base: (u64, u64),
    last: Cursor,
    stage: Stage,
    /// Réponses dues depuis `RXLOAD END`, dans l'ordre : la sienne n'est connue qu'à la fin.
    owed: Vec<u8>,
    start: Instant,
    /// fsync en vol (avec l'AOF), et le premier raté.
    syncs: u32,
    disk_err: Option<String>,
}

impl LoadIn {
    /// Les fichiers qui n'ont pas été repris par l'AOF.
    fn unlink(&self) {
        let _ = rustix::fs::unlink(&self.dump.path);
        let _ = rustix::fs::unlink(&self.blocks.path);
    }
}

/// Fichier d'une synchronisation, écrit au fil de la réception.
struct Received {
    file: OwnedFd,
    path: String,
    len: u64,
}

impl Received {
    fn create(path: String) -> crate::Result<Self> {
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::TRUNC;
        Ok(Self { file: fs::open(&path, flags, FileMode::from_raw_mode(0o644))?, path, len: 0 })
    }

    fn append(&mut self, d: &[u8]) -> Result<(), String> {
        fs::pwrite_all(&self.file, d, self.len).map_err(|e| format!("{}: {}", self.path, OsError::from(e)))?;
        self.len += d.len() as u64;
        Ok(())
    }
}

enum Stage {
    Receiving,
    Loading(Box<Loader<FdSource>>),
    /// Dump chargé ; les blocs reçus sont rejoués, de `at` à la fin de leur fichier.
    Replaying { stats: LoadStats, cur: Cursor, at: u64, buf: Vec<u8> },
}

/// Erreur d'une commande de réplication : texte de la réponse, et fermeture
/// de la connexion (la source repassera par `RXHELLO`).
pub(in super::super) struct ReplError {
    pub text: String,
    pub close: bool,
}

/// La limite `ours` est plus petite que `theirs` (0 : sans limite).
fn smaller(ours: u64, theirs: u64) -> bool {
    ours != 0 && (theirs == 0 || ours < theirs)
}

fn refuse(text: impl Into<String>) -> ReplError {
    ReplError { text: text.into(), close: false }
}

fn fatal(text: impl Into<String>) -> ReplError {
    ReplError { text: text.into(), close: true }
}

fn blk_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn blk_seq(b: &[u8]) -> u64 {
    blk_u64(b, 16)
}

fn blk_offset(b: &[u8]) -> u64 {
    blk_u64(b, 24)
}

fn blk_end(b: &[u8]) -> u64 {
    blk_offset(b) + b.len() as u64
}

/// Commande RESP (tableau de bulk strings) à la suite de `out`.
fn command(out: &mut Vec<u8>, args: &[&[u8]]) {
    encode_array_len(out, args.len());
    for a in args {
        encode_bulk(out, a);
    }
}

fn mark_dirty(o: &mut ConnOut, dirty: &mut Vec<Slot>, slot: Slot) {
    if !o.dirty && !o.out.is_empty() {
        o.dirty = true;
        dirty.push(slot);
    }
}

impl Core {
    // ── Source : cibles ──────────────────────────────────────────────────

    /// Première cible : le flux (créé s'il n'existe pas, sans AOF : rien n'est
    /// gardé hors du backlog) passe ses blocs à la réplication.
    fn ensure_source(&mut self) {
        if self.src.is_some() {
            return;
        }
        // Réplica qui chaîne : le flux suit la source (blocs reçus, retransmis).
        let (resume, follow) = match &self.follow {
            Some(f) => (f.cur, true),
            None => (self.resume, false),
        };
        let j = self.journal.get_or_insert_with(|| {
            let mut s = Stream::new(resume);
            s.keep = false;
            s.follow = follow;
            s
        });
        j.observe_now(self.art.now);
        j.tap = Some(Vec::new());
        self.src = Some(Source { links: Vec::new(), backlog: VecDeque::new(), backlog_bytes: 0, full_syncs: 0, partial_syncs: 0 });
        self.timers.push(Reverse((self.now + REPL_EVERY, Timer::Repl)));
    }

    /// `REPLICATE host port [AUTH pass]` (et `RADIXOX_REPLICATE`) : ajoute une
    /// cible, connectée tout de suite puis à chaque coupure.
    pub fn replicate(&mut self, host: String, port: u16, auth: Option<Vec<u8>>) -> Result<(), String> {
        self.ensure_source();
        let now = self.now;
        let src = self.src.as_mut().unwrap();
        if let Some(l) = src.links.iter_mut().find(|l| l.host == host && l.port == port) {
            l.auth = auth;
            return Ok(());
        }
        rx_eprintln!("[repl] nouvelle cible {host}:{port}");
        src.links.push(Link::new(host, port, auth, now));
        let i = src.links.len() - 1;
        self.link_connect(i);
        Ok(())
    }

    fn replicate_stop(&mut self, host: &str, port: u16) -> Result<(), ReplError> {
        let src = self.src.as_mut().ok_or_else(|| refuse("ERR no such replica"))?;
        let i = src.links.iter().position(|l| l.host == host && l.port == port).ok_or_else(|| refuse("ERR no such replica"))?;
        let l = src.links.remove(i);
        rx_eprintln!("[repl] cible {host}:{port} retirée");
        if let Some((slot, _)) = l.slot {
            self.drain(slot);
        }
        Ok(())
    }

    fn link_of(&self, slot: Slot) -> Option<usize> {
        let epoch = self.outs[slot as usize].epoch;
        self.src.as_ref()?.links.iter().position(|l| l.slot == Some((slot, epoch)))
    }

    /// Ouvre la connexion de la cible `i` (résolution synchrone : une adresse
    /// IP en pratique, résolue à chaque essai).
    fn link_connect(&mut self, i: usize) {
        // Contenu incomplet (chargement en cours ou raté) : pas d'histoire à transmettre.
        if self.follow.as_ref().is_some_and(|f| f.replid == NO_HISTORY) {
            return self.link_failed(i, "ce serveur attend lui-même un dump complet".into());
        }
        let l = &self.src.as_ref().unwrap().links[i];
        let addr = match resolve(&l.host, l.port) {
            Ok(Some(a)) => a,
            Ok(None) => return self.link_failed(i, "adresse introuvable".into()),
            Err(e) => return self.link_failed(i, format!("résolution : {e}")),
        };
        // La réserve de slots sert aussi : un lien n'attend pas les clients.
        let Some(slot) = self.take_slot() else { return self.link_failed(i, "plus de slot libre".into()) };
        self.open_slot(slot);
        let io = self.pick_link_io();
        let o = &mut self.outs[slot as usize];
        o.io = io;
        o.link = true;
        o.connecting = true;
        o.refs = 1;
        let epoch = o.epoch;
        let l = &mut self.src.as_mut().unwrap().links[i];
        l.slot = Some((slot, epoch));
        l.state = State::Connecting;
        self.ops.push(Op::Connect { slot, addr });
    }

    /// Essai impossible (pas de connexion ouverte) : nouvel essai plus tard.
    fn link_failed(&mut self, i: usize, why: String) {
        let now = self.now;
        let l = &mut self.src.as_mut().unwrap().links[i];
        if l.last_err.as_deref() != Some(why.as_str()) {
            rx_eprintln!("[repl] {}:{} : {why} ; nouvel essai toutes les secondes", l.host, l.port);
        }
        l.last_err = Some(why);
        l.state = State::Down { retry_at: now + RETRY };
    }

    /// La connexion d'un lien se ferme (`drain`) : la cible repart de zéro
    /// (`RXHELLO`) au prochain essai.
    pub(super) fn link_lost(&mut self, slot: Slot) {
        let Some(i) = self.link_of(slot) else { return };
        let now = self.now;
        let l = &mut self.src.as_mut().unwrap().links[i];
        let why = l.why.take().unwrap_or_else(|| "connexion perdue".into());
        if l.last_err.as_deref() != Some(why.as_str()) {
            rx_eprintln!("[repl] {}:{} : {why} ; nouvel essai dans 1 s", l.host, l.port);
        }
        l.last_err = Some(why);
        l.slot = None;
        l.state = State::Down { retry_at: now + RETRY };
        l.expect.clear();
        l.base = None;
    }

    /// Coupe le lien `i` avec une raison.
    fn link_drop(&mut self, i: usize, why: String) {
        let l = &mut self.src.as_mut().unwrap().links[i];
        l.why = Some(why);
        if let Some((slot, _)) = l.slot {
            self.drain(slot);
        }
    }

    /// CQE du `connect` : `AUTH` si besoin, puis `RXHELLO <replid>`.
    pub(super) fn on_connect(&mut self, slot: Slot, res: i32) {
        let s = slot as usize;
        let o = &mut self.outs[s];
        debug_assert!(o.connecting, "connect sans connexion en vol");
        o.connecting = false;
        o.refs -= 1;
        let i = self.link_of(slot);
        if res < 0 || i.is_none() || self.outs[s].mode != Mode::Normal {
            if let Some(i) = i {
                self.src.as_mut().unwrap().links[i].why = Some(format!("connexion : {}", OsError(-res)));
            }
            self.drain(slot);
            self.maybe_close(slot);
            return;
        }
        let i = i.unwrap();
        self.arm_recv(slot);
        // Réplica qui chaîne : l'histoire suivie, retransmise telle quelle (§10.7).
        let (replid, prev) = self.follow.as_ref().map_or((self.replid, self.prev), |f| (f.replid, f.prev));
        let clock = self.journal.as_ref().map_or(0, |j| j.cursor().now).max(self.art.now);
        let epoch = self.epoch.n;
        let maxmemory = self.cfg.maxmemory;
        let Core { src, outs, dirty, .. } = self;
        let l = &mut src.as_mut().unwrap().links[i];
        let o = &mut outs[s];
        if let Some(pass) = &l.auth {
            command(&mut o.out, &[b"AUTH", pass]);
            l.expect.push_back(Expect::Auth);
        }
        let (id, epoch, clock) = (hex(&replid), epoch.to_string(), clock.to_string());
        let max = maxmemory.to_string();
        let prev = prev.map(|p| (hex(&p.replid), p.seq.to_string()));
        let mut args: Vec<&[u8]> = vec![b"RXHELLO", id.as_bytes(), epoch.as_bytes(), clock.as_bytes(), max.as_bytes()];
        if let Some((id, seq)) = &prev {
            args.extend([id.as_bytes(), seq.as_bytes()]);
        }
        command(&mut o.out, &args);
        l.expect.push_back(Expect::Hello);
        l.state = State::Hello;
        mark_dirty(o, dirty, slot);
    }

    /// Réception sur un lien : des réponses de la cible, recopiées dans `rx`
    /// (petites), le tampon rendu tout de suite.
    pub(super) fn link_recv(&mut self, slot: Slot, res: i32, bid: Option<super::Bid>, buf_more: bool, more: bool) {
        let s = slot as usize;
        if !more {
            let o = &mut self.outs[s];
            o.refs -= 1;
            o.recv_armed = false;
        }
        match res {
            n if n > 0 => {
                let bid = bid.expect("recv avec données sans tampon");
                let off = self.bufs.chunk(bid, n as u32, buf_more);
                let live = self.outs[s].mode == Mode::Normal;
                if live {
                    self.ins[s].rx.extend_from_slice(self.bufs.slice(bid, off, n as u32));
                    self.outs[s].last_active = self.now;
                }
                self.try_recycle(bid);
                if live {
                    if !more {
                        self.arm_recv(slot);
                    }
                    self.link_replies(slot);
                }
            }
            0 => {
                if let Some(i) = self.link_of(slot) {
                    self.src.as_mut().unwrap().links[i].why = Some("connexion fermée par la cible".into());
                }
                self.drain(slot);
            }
            e if e == -super::ENOBUFS => {
                if self.outs[s].mode == Mode::Normal {
                    debug_assert_eq!(self.outs[s].io, 0);
                    if self.bufs.any_available(0) {
                        self.arm_recv(slot);
                    } else {
                        self.starved.push(slot);
                    }
                }
            }
            e if e == -super::ECANCELED => {}
            e => {
                if let Some(i) = self.link_of(slot) {
                    self.src.as_mut().unwrap().links[i].why =
                        Some(format!("réception : {}", OsError(-e)));
                }
                self.drain(slot);
            }
        }
        self.maybe_close(slot);
    }

    /// Traite les réponses complètes reçues sur le lien.
    fn link_replies(&mut self, slot: Slot) {
        let s = slot as usize;
        let data = core::mem::take(&mut self.ins[s].rx);
        let mut pos = 0;
        let mut res = Ok(());
        while let Some(n) = data[pos..].windows(2).position(|w| w == b"\r\n") {
            let line = &data[pos..pos + n];
            pos += n + 2;
            res = self.link_reply(slot, line);
            if res.is_err() || self.outs[s].mode != Mode::Normal {
                break;
            }
        }
        // Une ligne sans fin démesurée : la cible ne parle pas ce protocole.
        if res.is_ok() && data.len() - pos > 64 << 10 {
            res = Err("réponse illisible".into());
        }
        if self.outs[s].mode == Mode::Normal {
            self.ins[s].rx.extend_from_slice(&data[pos..]);
        }
        if let Err(why) = res
            && let Some(i) = self.link_of(slot)
        {
            self.link_drop(i, why);
        }
        self.wait_wake();
    }

    fn link_reply(&mut self, slot: Slot, line: &[u8]) -> Result<(), String> {
        let i = self.link_of(slot).ok_or("lien inconnu")?;
        let reply = match line.split_first() {
            Some((b'+', _)) => Reply::Ok,
            Some((b'-', e)) => Reply::Err(e),
            Some((b':', n)) => Reply::Int(
                core::str::from_utf8(n).ok().and_then(|n| n.parse().ok()).ok_or_else(|| format!("entier illisible {:?}", n.escape_ascii().to_string()))?,
            ),
            _ => return Err(format!("réponse inattendue {:?}", line.escape_ascii().to_string())),
        };
        let l = &mut self.src.as_mut().unwrap().links[i];
        let exp = l.expect.pop_front().ok_or("réponse sans commande")?;
        match (exp, reply) {
            (_, Reply::Err(e)) => Err(format!("refusé : {}", String::from_utf8_lossy(e))),
            (Expect::Auth | Expect::Load | Expect::Tick, Reply::Ok) => Ok(()),
            (Expect::LoadEnd { seq, end }, Reply::Ok) => {
                rx_eprintln!("[repl] {}:{} : dump chargé par la cible", l.host, l.port);
                // Les blocs envoyés avec le dump sont déjà acquittés : reçus, puis rejoués.
                l.acked_seq = l.acked_seq.max(seq);
                l.acked_offset = l.acked_offset.max(end);
                l.base = None;
                Ok(())
            }
            (Expect::Block { seq, end }, Reply::Int(n)) if n >= 0 && n as u64 == seq => {
                l.acked_seq = seq;
                l.acked_offset = end;
                Ok(())
            }
            (Expect::Hello, Reply::Int(s)) => {
                self.link_hello(i, s);
                Ok(())
            }
            (e, r) => Err(format!("réponse {r:?} à {e:?}")),
        }
    }

    /// Réponse à `RXHELLO` : `s` = dernier bloc de notre histoire que la cible
    /// a appliqué (`-1` : autre histoire). Dans le backlog : reprise partielle ;
    /// sinon, synchronisation complète.
    fn link_hello(&mut self, i: usize, s: i64) {
        self.repl_absorb();
        let (last, offset) = self.journal.as_ref().map_or((0, 0), |j| (j.cursor().seq, j.cursor().offset));
        let Core { src, outs, dirty, .. } = self;
        let src = src.as_mut().unwrap();
        let first = src.backlog.front().map(|b| blk_seq(b));
        let l = &mut src.links[i];
        let Some((slot, _)) = l.slot else { return };
        let partial = u64::try_from(s).is_ok_and(|s| s == last || (first.is_some_and(|f| f <= s + 1) && s < last));
        if !partial {
            rx_eprintln!(
                "[repl] {}:{} : synchronisation complète ({})",
                l.host,
                l.port,
                if s < 0 { "autre histoire".to_string() } else { format!("bloc {s} hors du backlog, dernier {last}") }
            );
            l.state = State::WaitSave;
            l.base = None;
            src.full_syncs += 1;
            self.repl_start_sync();
            return;
        }
        let s = s as u64;
        src.partial_syncs += 1;
        let l = &mut src.links[i];
        let o = &mut outs[slot as usize];
        l.next_seq = s + 1;
        l.acked_seq = s;
        l.acked_offset = offset;
        let mut n = 0;
        for b in src.backlog.iter().filter(|b| blk_seq(b) > s) {
            if n == 0 {
                l.acked_offset = blk_offset(b);
            }
            l.push_block(o, b);
            n += 1;
        }
        l.state = State::Online;
        l.catching_up = true;
        if l.last_err.take().is_some() || n > 0 || s > 0 {
            rx_eprintln!("[repl] {}:{} : en ligne, reprise après le bloc {s} ({n} blocs du backlog)", l.host, l.port);
        } else {
            rx_eprintln!("[repl] {}:{} : en ligne", l.host, l.port);
        }
        mark_dirty(o, dirty, slot);
    }

    /// Lance le BGSAVE des cibles qui attendent un dump, si aucun n'est en
    /// cours (sinon : à sa fin). Les cibles prennent sa coupure comme base.
    fn repl_start_sync(&mut self) {
        let Some(src) = &self.src else { return };
        if !src.links.iter().any(|l| matches!(l.state, State::WaitSave) && l.base.is_none()) {
            return;
        }
        if self.bgsave.is_some() || self.art.is_saving() {
            return;
        }
        match self.start_bgsave() {
            Ok(()) => {
                let pos = self.bgsave.as_ref().unwrap().target().pos;
                let Core { src, outs, dirty, .. } = self;
                for l in &mut src.as_mut().unwrap().links {
                    if let (State::WaitSave, None, Some((slot, _))) = (&l.state, l.base, l.slot) {
                        l.base = Some((pos.seq, pos.offset));
                        l.next_seq = pos.seq + 1;
                        (l.acked_seq, l.acked_offset) = (0, 0);
                        let o = &mut outs[slot as usize];
                        command(&mut o.out, &[b"RXLOAD", b"BEGIN", pos.seq.to_string().as_bytes(), pos.offset.to_string().as_bytes()]);
                        l.expect.push_back(Expect::Load);
                        mark_dirty(o, dirty, slot);
                    }
                }
            }
            // Réécriture de l'AOF pas finie (rotation) : nouvel essai au timer.
            Err(e) => rx_eprintln!("[repl] BGSAVE de synchronisation : {e} ; nouvel essai dans 1 s"),
        }
    }

    /// Fin d'un BGSAVE : les cibles qui l'attendaient reçoivent son fichier, ou sa suite pour
    /// celles à qui il part déjà.
    pub(super) fn repl_bgsave_done(&mut self, target: &Target, ok: bool) {
        let Some(src) = &mut self.src else { return };
        let path = fs::join(&target.dir, &target.name);
        let mut failed = Vec::new();
        for (i, l) in src.links.iter_mut().enumerate() {
            let waiting = matches!(l.state, State::WaitSave | State::Loading { len: None, .. });
            if !(waiting && l.base.is_some_and(|(seq, _)| seq == target.pos.seq)) {
                continue;
            }
            if !ok {
                // Le prochain `RXLOAD BEGIN` fera jeter à la cible ce qu'elle a déjà.
                l.base = None;
                l.state = State::WaitSave;
                continue;
            }
            if let State::Loading { file, len, .. } = &mut l.state {
                match fs::len(&*file) {
                    Ok(n) => *len = Some(n),
                    Err(e) => failed.push((i, format!("taille du dump : {}", OsError::from(e)))),
                }
                continue;
            }
            let file = fs::open_read(&path)
                .and_then(|f| fs::len(&f).map(|len| (f, len)).map_err(|e| crate::Error::from(e).ctx(&path)));
            match file {
                Ok((file, len)) => {
                    rx_eprintln!("[repl] {}:{} : envoi du dump ({:.1} MB, bloc {})", l.host, l.port, len as f64 / 1e6, target.pos.seq);
                    l.state = State::Loading { file, off: 0, len: Some(len) };
                }
                Err(e) => failed.push((i, format!("{e}"))),
            }
        }
        for (i, why) in failed {
            self.link_drop(i, why);
        }
        self.repl_start_sync();
    }

    /// Taille du backlog : `repl_backlog`, ou une part de `maxmemory` s'il n'est pas
    /// réglé, plus petite sans personne à servir (il ne sert qu'après une promotion).
    pub(super) fn backlog_max(&self, src: &Source) -> u64 {
        if !self.cfg.repl_backlog_auto || self.cfg.maxmemory == 0 {
            return self.cfg.repl_backlog;
        }
        let share = if src.links.is_empty() { IDLE_BACKLOG_SHARE } else { BACKLOG_SHARE };
        self.cfg.repl_backlog.min(self.cfg.maxmemory / share)
    }

    /// Fin de tour : les blocs fermés vont au backlog et aux cibles (en synchronisation :
    /// ceux d'après leur base, entre deux morceaux du dump).
    pub(super) fn repl_absorb(&mut self) {
        let Some(tap) = self.journal.as_mut().and_then(|j| j.tap.as_mut()) else { return };
        if tap.is_empty() {
            return;
        }
        let blocks = core::mem::take(tap);
        let max_lag = self.cfg.repl_max_lag;
        let backlog_max = self.src.as_ref().map_or(0, |src| self.backlog_max(src));
        let biggest = blocks.iter().map(|b| b.len() as u64).max().unwrap_or(0);
        let online_lag = self.cfg.repl_online_lag + biggest;
        let Core { src, outs, dirty, .. } = self;
        let src = src.as_mut().expect("flux branché sans source");
        let mut slow = Vec::new();
        for b in &blocks {
            src.backlog_bytes += b.len() as u64;
            src.backlog.push_back(b.clone());
            while src.backlog_bytes > backlog_max && src.backlog.len() > 1 {
                let old = src.backlog.pop_front().unwrap();
                src.backlog_bytes -= old.len() as u64;
            }
            let seq = blk_seq(b);
            for l in &mut src.links {
                let Some((slot, _)) = l.slot else { continue };
                let wanted = match l.state {
                    State::Online => true,
                    State::WaitSave | State::Loading { .. } => l.base.is_some_and(|(base, _)| seq > base),
                    _ => false,
                };
                if wanted {
                    let o = &mut outs[slot as usize];
                    l.push_block(o, b);
                    mark_dirty(o, dirty, slot);
                }
            }
        }
        for (i, l) in src.links.iter_mut().enumerate() {
            if let Some((slot, _)) = l.slot {
                let lag = Link::lag_bytes(&outs[slot as usize]);
                // `base` : la cible n'a pas fini de charger son dump.
                if l.base.is_none() && lag <= online_lag {
                    l.catching_up = false;
                }
                let limit = if matches!(l.state, State::Online) && !l.catching_up { online_lag } else { max_lag };
                if lag > limit {
                    slow.push((i, limit));
                }
            }
        }
        for (i, limit) in slow.into_iter().rev() {
            self.link_drop(i, format!("réplica trop lent (plus de {} Ko en attente)", limit >> 10));
        }
    }

    /// Envoi du dump aux cibles qui chargent, au rythme de l'envoi ; à la fin,
    /// `RXLOAD END` : la cible est en ligne.
    pub(super) fn repl_pump(&mut self) {
        let Some(src) = &mut self.src else { return };
        if !src.links.iter().any(|l| matches!(l.state, State::WaitSave | State::Loading { .. })) {
            return;
        }
        // Le dump en cours d'écriture, et sa coupure.
        let growing = self.bgsave.as_ref().and_then(|b| b.growing().map(|(path, n)| (b.target().pos.seq, path, n)));
        let mut failed = Vec::new();
        let mut feed = false;
        for (i, l) in src.links.iter_mut().enumerate() {
            if let (State::WaitSave, Some((base, _)), Some((seq, path, 1..))) = (&l.state, l.base, &growing)
                && base == *seq
            {
                match fs::open_read(path) {
                    Ok(file) => {
                        rx_eprintln!("[repl] {}:{} : envoi du dump pendant sa création (bloc {base})", l.host, l.port);
                        l.state = State::Loading { file, off: 0, len: None };
                    }
                    Err(e) => {
                        failed.push((i, format!("{e}")));
                        continue;
                    }
                }
            }
            let State::Loading { file, off, len } = &mut l.state else { continue };
            let Some((slot, _)) = l.slot else { continue };
            let o = &mut self.outs[slot as usize];
            // Entre la fin de l'écriture et celle de la save, rien de plus.
            let readable = len.unwrap_or_else(|| growing.as_ref().map_or(*off, |(_, _, n)| *n));
            while o.out.len() + o.sending.len() < LOAD_WINDOW && *off < readable {
                let n = LOAD_CHUNK.min(readable - *off) as usize;
                o.out.extend_from_slice(b"*3\r\n$6\r\nRXLOAD\r\n$4\r\nDATA\r\n$");
                o.out.extend_from_slice(n.to_string().as_bytes());
                o.out.extend_from_slice(b"\r\n");
                let start = o.out.len();
                o.out.resize(start + n, 0);
                let got = fs::pread_full(&*file, &mut o.out[start..], *off);
                if let Ok(n) = got {
                    fs::forget_cache(&*file, *off, n as u64);
                }
                if let Err(e) = got.map_err(|e| OsError::from(e).to_string()).and_then(|got| {
                    if got == n { Ok(()) } else { Err("fin de fichier inattendue".into()) }
                }) {
                    o.out.truncate(start);
                    failed.push((i, format!("lecture du dump : {e}")));
                    break;
                }
                o.out.extend_from_slice(b"\r\n");
                l.expect.push_back(Expect::Load);
                *off += n as u64;
            }
            feed |= len.is_none() && *off == readable;
            if let Some(len) = *len
                && *off == len
            {
                command(&mut o.out, &[b"RXLOAD", b"END", len.to_string().as_bytes()]);
                let (base, base_offset) = l.base.expect("chargement sans base");
                l.expect.push_back(Expect::LoadEnd { seq: base, end: base_offset });
                l.state = State::Online;
                l.catching_up = true;
                l.last_err = None;
                rx_eprintln!("[repl] {}:{} : dump envoyé, avec les blocs {} à {}", l.host, l.port, base + 1, l.next_seq - 1);
            }
            mark_dirty(o, &mut self.dirty, slot);
        }
        for (i, why) in failed {
            self.link_drop(i, why);
        }
        if feed && !self.repl_feed_armed {
            self.repl_feed_armed = true;
            self.timers.push(Reverse((self.now + FEED_EVERY, Timer::ReplFeed)));
        }
    }

    /// Chaque seconde : reconnexion des cibles perdues, horloge du flux aux
    /// cibles en ligne (`RXTICK` : sans écriture, le réplica fait quand même
    /// expirer ses clés), BGSAVE de synchronisation à relancer.
    pub(super) fn repl_timer(&mut self) {
        let Some(src) = &self.src else { return };
        let now = self.now;
        let tick = self.journal.as_ref().map(|j| j.cursor().now);
        for i in 0..src.links.len() {
            let Core { src, outs, dirty, .. } = self;
            let l = &mut src.as_mut().unwrap().links[i];
            match l.state {
                State::Down { retry_at } if retry_at <= now => self.link_connect(i),
                State::Online => {
                    let (Some(t), Some((slot, _))) = (tick, l.slot) else { continue };
                    let o = &mut outs[slot as usize];
                    command(&mut o.out, &[b"RXTICK", t.to_string().as_bytes()]);
                    l.expect.push_back(Expect::Tick);
                    mark_dirty(o, dirty, slot);
                }
                _ => {}
            }
        }
        self.repl_start_sync();
    }

    // ── WAIT (§10.6) ─────────────────────────────────────────────────────

    /// Cibles en ligne qui ont acquitté le flux jusqu'à `mark`. En ligne dès le dump parti,
    /// une cible garde sa `base` jusqu'à ce qu'elle l'ait chargé : d'ici là, elle n'a rien
    /// (une écriture d'avant le flux porte la marque 0).
    fn acked_count(&self, mark: u64) -> u64 {
        self.src.as_ref().map_or(0, |src| {
            src.links.iter().filter(|l| matches!(l.state, State::Online) && l.base.is_none() && l.acked_offset >= mark).count() as u64
        })
    }

    /// `WAIT n timeout` : tout de suite si `n` cibles ont acquitté la dernière
    /// écriture de la connexion, sinon la connexion attend (acquittements ou
    /// délai, `0` = sans fin). Réponse : le nombre de cibles qui l'ont.
    fn wait(&mut self, slot: Slot, replicas: u64, timeout_ms: u64) -> Result<(), ReplError> {
        if self.follow.is_some() {
            return Err(refuse("ERR WAIT cannot be used with replica instances"));
        }
        let s = slot as usize;
        let mark = self.outs[s].write_mark;
        let n = self.acked_count(mark);
        if n >= replicas {
            extend_encode(&mut self.outs[s].out, &Frame::Integer(n as i64));
            return Ok(());
        }
        let deadline = (timeout_ms > 0).then(|| self.now + Duration::from_millis(timeout_ms));
        if let Some(d) = deadline {
            self.push_wait_timer(d, Timer::Wait);
        }
        let epoch = self.outs[s].epoch;
        self.outs[s].repl_wait = true;
        self.spans_to_rx(slot);
        self.waiters.push(Waiter { slot, epoch, mark, replicas, deadline });
        Ok(())
    }

    /// Réveille les `WAIT` satisfaits ou échus (acquittement reçu, timer).
    pub(super) fn wait_wake(&mut self) {
        if self.waiters.is_empty() {
            return;
        }
        let now = self.now;
        for w in core::mem::take(&mut self.waiters) {
            let n = self.acked_count(w.mark);
            let o = &self.outs[w.slot as usize];
            if o.epoch != w.epoch || !o.repl_wait {
                continue;
            }
            if n < w.replicas && w.deadline.is_none_or(|d| now < d) {
                self.waiters.push(w);
                continue;
            }
            let o = &mut self.outs[w.slot as usize];
            o.repl_wait = false;
            extend_encode(&mut o.out, &Frame::Integer(n as i64));
            if !o.dirty {
                o.dirty = true;
                self.dirty.push(w.slot);
            }
            if self.ins[w.slot as usize].has_work() && !o.ready {
                o.ready = true;
                self.ready.push(w.slot);
            }
        }
    }

    // ── Cible ────────────────────────────────────────────────────────────

    fn upstream_live(&self) -> Option<Upstream> {
        let up = self.upstream?;
        let o = &self.outs[up.slot as usize];
        (o.epoch == up.epoch && o.mode == Mode::Normal).then_some(up)
    }

    fn check_upstream(&self, slot: Slot) -> Result<Upstream, ReplError> {
        match self.upstream_live() {
            Some(up) if up.slot == slot => Ok(up),
            _ => Err(refuse("ERR not the replication source of this server (RXHELLO first)")),
        }
    }

    /// Commandes de réplication (après la fenêtre : `finish_frame`).
    pub(super) fn repl_command(&mut self, slot: Slot, after: After) -> Result<(), ReplError> {
        let s = slot as usize;
        let reply = |core: &mut Core, f: Frame| extend_encode(&mut core.outs[s].out, &f);
        match after {
            After::Replicate { host, port, auth } => {
                self.replicate(host, port, auth).map_err(refuse)?;
                reply(self, resp_ok());
            }
            After::ReplicateStop { host, port } => {
                self.replicate_stop(&host, port)?;
                reply(self, resp_ok());
            }
            After::ReplicaOfNoOne => {
                // Rien de complet à promouvoir avant la fin.
                if self.sync_loading() {
                    return Err(refuse(LOADING));
                }
                self.promote();
                reply(self, resp_ok());
            }
            After::RxHello { replid, epoch, now, maxmemory, prev } => {
                // Le dump est reçu en entier : le chargement va au bout, même si la source est
                // partie, puis la suivante reprend de là.
                if self.sync_loading() {
                    return Err(refuse(LOADING));
                }
                let parse = |id: &[u8]| {
                    core::str::from_utf8(id).ok().and_then(unhex).ok_or_else(|| refuse("ERR invalid replication id"))
                };
                let id = parse(&replid)?;
                let prev = prev.map(|(id, seq)| parse(&id).map(|replid| Prev { replid, seq })).transpose()?;
                // Ancien primaire qui revient : un autre a été promu depuis.
                if epoch < self.epoch.n {
                    return Err(refuse(format!(
                        "ERR stale replication source: its epoch is {epoch}, this server is at {}",
                        self.epoch.n
                    )));
                }
                if epoch == self.epoch.n && self.epoch.primary {
                    return Err(refuse(format!(
                        "ERR this server was promoted: it is the primary of epoch {epoch}, only a later one can take it over"
                    )));
                }
                // Plus petit que la source, il ne pourrait pas tout tenir (§17.6).
                if let Some(theirs) = maxmemory
                    && smaller(self.cfg.maxmemory, theirs)
                    && !self.cfg.repl_allow_smaller
                {
                    return Err(refuse(format!(
                        "ERR maxmemory of this server ({}) is below the source's ({theirs}, 0 = no limit); \
                         raise it, or set RADIXOX_REPL_ALLOW_SMALLER=yes",
                        self.cfg.maxmemory
                    )));
                }
                if let Some(up) = self.upstream_live()
                    && up.slot != slot
                {
                    if epoch == self.epoch.n {
                        return Err(refuse(format!("ERR already following {}", hex(&up.replid))));
                    }
                    self.drain(up.slot);
                }
                self.upstream = Some(Upstream { slot, epoch: self.outs[s].epoch, replid: id, src_epoch: epoch, prev });
                // Dump d'une connexion précédente, coupé en route : la source recommence, ou
                // reprend dans son backlog (un dump resté ouvert refuserait ses blocs).
                self.drop_loading();
                let seq = self.adopt_source(id, epoch, now, prev).map_or(-1, |seq| seq as i64);
                reply(self, Frame::Integer(seq));
            }
            After::RxLoadBegin { seq, offset } => {
                let up = self.check_upstream(slot)?;
                if self.sync_loading() {
                    return Err(fatal(LOADING));
                }
                self.drop_loading();
                let file = |name: &str| Received::create(fs::join(&self.dir(), name)).map_err(|e| fatal(format!("ERR {e}")));
                let (dump, blocks) = (file(LOAD_TMP)?, file(LOAD_BLOCKS_TMP)?);
                self.sync_seq = self.sync_seq.wrapping_add(1);
                self.loading = Some(LoadIn {
                    id: self.sync_seq,
                    up,
                    dump,
                    blocks,
                    base: (seq, offset),
                    last: Cursor { seq, offset, now: 0 },
                    stage: Stage::Receiving,
                    owed: Vec::new(),
                    start: self.now,
                    syncs: 0,
                    disk_err: None,
                });
                reply(self, resp_ok());
            }
            After::RxLoadData(d) => {
                self.check_upstream(slot)?;
                let l = self.loading.as_mut().filter(|l| matches!(l.stage, Stage::Receiving));
                let l = l.ok_or_else(|| fatal("ERR RXLOAD BEGIN first"))?;
                l.dump.append(&d).map_err(|e| fatal(format!("ERR {e}")))?;
                reply(self, resp_ok());
            }
            After::RxLoadEnd(len) => {
                self.check_upstream(slot)?;
                let l = self.loading.as_ref().filter(|l| matches!(l.stage, Stage::Receiving));
                let got = l.ok_or_else(|| fatal("ERR RXLOAD BEGIN first"))?.dump.len;
                if got != len {
                    self.drop_loading();
                    return Err(fatal(format!("ERR RXLOAD: {got} bytes received, {len} announced")));
                }
                // Réponse à la fin du chargement.
                self.sync_load();
            }
            After::RxBlock(b) => {
                self.check_upstream(slot)?;
                if self.loading.is_some() {
                    return self.sync_block(slot, &b);
                }
                let f = self.follow.as_mut().ok_or_else(|| fatal("ERR not following: RXLOAD first"))?;
                let mut cur = f.cur;
                let (blk, payload) =
                    journal::read_block(&b, &mut cur).map_err(|e| fatal(format!("ERR bad block after {}: {e:?}", f.cur.seq)))?;
                if blk.size() != b.len() as u64 {
                    return Err(fatal("ERR RXBLOCK: trailing bytes after the block"));
                }
                // Jamais en arrière d'un RXTICK (≤ au `now` des blocs suivants).
                self.art.set_now(blk.now.max(self.art.now));
                let mut pending = Vec::new();
                let mut refused = None;
                let res = journal::apply_into(&mut self.art, payload, &mut pending, &mut refused);
                let res = res.and(refused.map_or(Ok(()), |why| Err(journal::BadPayload(why))));
                self.jobs.extend(pending);
                if let Err(e) = res {
                    // L'état n'est plus celui de la source : la prochaine
                    // connexion repartira d'un dump.
                    f.replid = NO_HISTORY;
                    f.prev = None;
                    rx_eprintln!("[repl] bloc {} inapplicable : {} ; synchronisation complète à la reconnexion", blk.seq, e.0);
                    return Err(fatal(format!("ERR block {}: {}", blk.seq, e.0)));
                }
                f.cur = cur;
                let start = self.outs[s].out_pos();
                reply(self, Frame::Integer(blk.seq as i64));
                // Réplica avec AOF ou qui chaîne : le bloc reçu, tel quel.
                if let Some(j) = &mut self.journal {
                    j.push_raw(alloc::rc::Rc::new(b), &blk);
                    // `always` : l'acquittement attend le fsync du bloc.
                    if let Some(durable) = self.aof.as_ref().and_then(|w| w.release_upto()) {
                        let mark = j.end_mark();
                        let o = &mut self.outs[s];
                        if mark > durable {
                            o.holds.push_back((start, mark));
                            if o.holds.len() == 1 {
                                self.held.push(slot);
                            }
                        }
                    }
                }
            }
            After::Wait { replicas, timeout_ms } => self.wait(slot, replicas, timeout_ms)?,
            After::RxTick(now) => {
                self.check_upstream(slot)?;
                // Pendant le chargement, l'horloge est celle du dump ; la réponse suit celles
                // déjà dues.
                if self.sync_loading() {
                    extend_encode(&mut self.loading.as_mut().unwrap().owed, &resp_ok());
                    return Ok(());
                }
                if self.follow.is_some() {
                    if now > self.art.now {
                        self.art.set_now(now);
                    }
                    // Retransmise aux réplicas chaînés.
                    if let Some(j) = &mut self.journal {
                        j.observe_now(now);
                    }
                }
                reply(self, resp_ok());
            }
            _ => unreachable!("commande hors réplication"),
        }
        Ok(())
    }

    /// Bloc reçu pendant une synchronisation : vérifié, puis gardé dans son fichier.
    fn sync_block(&mut self, slot: Slot, b: &[u8]) -> Result<(), ReplError> {
        let l = self.loading.as_mut().unwrap();
        let mut cur = l.last;
        let (blk, _) = journal::read_block(b, &mut cur).map_err(|e| fatal(format!("ERR bad block after {}: {e:?}", l.last.seq)))?;
        if blk.size() != b.len() as u64 {
            return Err(fatal("ERR RXBLOCK: trailing bytes after the block"));
        }
        l.blocks.append(b).map_err(|e| fatal(format!("ERR {e}")))?;
        l.last = cur;
        let out = if matches!(l.stage, Stage::Receiving) { &mut self.outs[slot as usize].out } else { &mut l.owed };
        extend_encode(out, &Frame::Integer(blk.seq as i64));
        Ok(())
    }

    /// Le dump est complet et se charge, ou les blocs reçus avec lui sont rejoués : les clés
    /// ne sont ni lisibles, ni à sauver.
    pub fn sync_loading(&self) -> bool {
        self.loading.as_ref().is_some_and(|l| !matches!(l.stage, Stage::Receiving))
    }

    /// Ce serveur pousse vers des réplicas et n'en est pas un.
    pub(super) fn has_replicas(&self) -> bool {
        self.follow.is_none() && self.src.as_ref().is_some_and(|s| !s.links.is_empty())
    }

    /// `RXLOAD END` : la base est vidée, le chargement commence. D'ici sa fin, ce serveur ne
    /// suit aucune histoire.
    fn sync_load(&mut self) {
        let epoch = self.loading.as_ref().unwrap().up.src_epoch;
        self.set_epoch(Epoch { n: epoch, primary: false });
        self.abort_bgsave();
        self.flush_tree();
        // Toutes les clés du dump : celles qui expirent sont absentes pour les
        // commandes des blocs suivants (DET2), l'évicteur les retirera.
        self.art.set_now(0);
        self.follow = Some(Follow { replid: NO_HISTORY, cur: Cursor::default(), prev: None });
        // Nouvelle histoire : les réplicas chaînés repartent d'un dump.
        if let Some(src) = &mut self.src {
            src.backlog.clear();
            src.backlog_bytes = 0;
        }
        self.links_drop("la source de ce serveur a changé d'histoire");
        self.sync_flush(|l| &l.dump);
        let l = self.loading.as_mut().unwrap();
        l.start = self.now;
        let loader = fs::open_read(&l.dump.path)
            .map_err(|e| e.to_string())
            .and_then(|f| Loader::open(&mut self.art, FdSource(f)).map_err(|e| e.to_string()));
        match loader {
            Ok(loader) => l.stage = Stage::Loading(Box::new(loader)),
            Err(why) => self.sync_failed(why),
        }
    }

    /// Avec l'AOF, le fichier `which` en sera un : son fsync part maintenant, hors de la
    /// boucle ; il en restera peu à la fin.
    fn sync_flush(&mut self, which: impl Fn(&LoadIn) -> &Received) {
        if self.aof.is_none() {
            return;
        }
        let l = self.loading.as_mut().unwrap();
        l.syncs += 1;
        let mut t = FsTask::new();
        let f = t.open(&which(l).path, OFlags::WRONLY, FileMode::empty());
        t.fsync(f, true);
        t.close(f);
        let id = l.id;
        self.fs_push(Lane::Sync, FsOwner::Sync(id), t);
    }

    pub(super) fn sync_fs_done(&mut self, id: u32, t: FsTask) {
        let Some(l) = self.loading.as_mut().filter(|l| l.id == id) else { return };
        l.syncs -= 1;
        // Un nouvel fsync réussirait sans que les pages perdues soient sur le disque.
        if let Some(e) = t.error() {
            l.disk_err = Some(format!("fsync : {e}"));
        }
    }

    /// Une tranche de synchronisation peut avancer (sinon : un fsync, ou une suite de l'AOF
    /// qu'il remplace, est attendu).
    pub(super) fn sync_ready(&self) -> bool {
        self.loading.as_ref().is_some_and(|l| match &l.stage {
            Stage::Receiving => false,
            Stage::Loading(_) => true,
            Stage::Replaying { at, .. } => *at < l.blocks.len || (l.syncs == 0 && !self.aof_files_busy()),
        })
    }

    /// Une tranche : [`LOAD_SLICE`] du dump, ou des blocs reçus ; à la fin, le serveur suit
    /// l'histoire de la source au dernier bloc reçu.
    pub(super) fn sync_slice(&mut self) -> bool {
        if !self.sync_ready() {
            return false;
        }
        let l = self.loading.as_mut().unwrap();
        let res = match &mut l.stage {
            Stage::Receiving => unreachable!(),
            Stage::Loading(loader) => match loader.step(&mut self.art, LOAD_SLICE) {
                Ok(None) => Ok(()),
                Ok(Some(stats)) if !stats.digest_checked => Err("dump sans condensé".into()),
                Ok(Some(stats)) if (stats.pos.seq, stats.pos.offset) != l.base => {
                    Err(format!("dump coupé au bloc {}, {} annoncé", stats.pos.seq, l.base.0))
                }
                Ok(Some(stats)) => {
                    let cur = Cursor { seq: stats.pos.seq, offset: stats.pos.offset, now: stats.t0 };
                    self.art.set_now(stats.t0);
                    l.stage = Stage::Replaying { stats, cur, at: 0, buf: Vec::new() };
                    self.sync_flush(|l| &l.blocks);
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            },
            Stage::Replaying { cur, at, buf, .. } if *at < l.blocks.len => {
                replay_slice(&mut self.art, &l.blocks, cur, at, buf, &mut self.jobs)
            }
            Stage::Replaying { .. } => Ok(()),
        };
        // Conclure dans la tranche qui a tout rattrapé : à la suivante, une source qui écrit
        // sans arrêt aurait déjà envoyé un autre bloc.
        let caught_up = |l: &LoadIn| matches!(l.stage, Stage::Replaying { at, .. } if at == l.blocks.len);
        let res = match res {
            Ok(()) if self.sync_ready() && self.loading.as_ref().is_some_and(caught_up) => self.sync_finish(),
            res => res,
        };
        if let Err(why) = res {
            self.sync_failed(why);
        }
        true
    }

    /// Tout est chargé et rejoué : mode suivi, flux, et réponses dues à la source.
    fn sync_finish(&mut self) -> Result<(), String> {
        let l = self.loading.take().unwrap();
        let Stage::Replaying { stats, cur, .. } = &l.stage else { unreachable!() };
        let (stats, cur) = (*stats, *cur);
        // Avec l'AOF, le dump reçu devient la base, et le fichier des blocs son segment.
        if self.aof.is_some() {
            let res = match &l.disk_err {
                Some(e) => Err(e.clone()),
                None => self.rebase_aof(&l, stats.pos, cur).map_err(|e| e.to_string()),
            };
            if let Err(e) = res {
                self.loading = Some(l);
                return Err(format!("AOF du réplica : {e}"));
            }
        }
        self.follow = Some(Follow { replid: l.up.replid, cur, prev: l.up.prev });
        // Flux : pour l'AOF (blocs reçus écrits tels quels), les réplicas chaînés et
        // le backlog, qui sert aux autres réplicas après une promotion.
        let mut j = Stream::new(cur);
        j.follow = true;
        j.keep = self.aof.is_some();
        j.tap = Some(Vec::new());
        self.journal = Some(j);
        self.ensure_source();
        rx_eprintln!(
            "[repl] synchronisé avec {} : {} clés en {:.2?}, bloc {} ({} blocs reçus pendant la synchronisation, {:.1} MB)",
            hex(&l.up.replid),
            stats.keys,
            self.now.saturating_duration_since(l.start),
            cur.seq,
            cur.seq - stats.pos.seq,
            l.blocks.len as f64 / 1e6,
        );
        self.sync_reply(&l, resp_ok());
        l.unlink();
        Ok(())
    }

    /// Contenu indéterminé : vidé ; en lecture seule jusqu'au prochain dump.
    fn sync_failed(&mut self, why: String) {
        rx_eprintln!("[repl] chargement du dump de synchronisation : {why}");
        let l = self.loading.take().unwrap();
        self.flush_tree();
        self.follow = Some(Follow { replid: NO_HISTORY, cur: Cursor::default(), prev: None });
        self.sync_reply(&l, Frame::Error(format!("ERR RXLOAD: {why}")));
        if let Some(slot) = self.sync_slot(&l) {
            self.begin_closing(slot, true);
        }
        l.unlink();
    }

    /// La source qui a envoyé le dump est toujours connectée.
    fn sync_slot(&self, l: &LoadIn) -> Option<Slot> {
        self.upstream_live().filter(|up| (up.slot, up.epoch) == (l.up.slot, l.up.epoch)).map(|up| up.slot)
    }

    /// Réponse à `RXLOAD END`, puis celles dues depuis (pas après une erreur : elle coupe).
    fn sync_reply(&mut self, l: &LoadIn, end: Frame) {
        let Some(slot) = self.sync_slot(l) else { return };
        let Core { outs, dirty, .. } = self;
        let o = &mut outs[slot as usize];
        let ok = !matches!(end, Frame::Error(_));
        extend_encode(&mut o.out, &end);
        if ok {
            o.out.extend_from_slice(&l.owed);
        }
        mark_dirty(o, dirty, slot);
    }

    /// Abandonne le dump en cours de réception.
    fn drop_loading(&mut self) {
        debug_assert!(!self.sync_loading(), "chargement abandonné en route");
        if let Some(l) = self.loading.take() {
            l.unlink();
        }
    }

    /// Vide l'arbre d'une traite.
    fn flush_tree(&mut self) {
        let mut job = FlushJob::start(&mut self.art);
        while job.step(&mut self.art, usize::MAX) == Step::More {}
    }

    /// Réponse à `RXHELLO` : le dernier bloc appliqué de l'histoire `id`, ou `None` si nous
    /// n'en suivons pas une partie. Une source qui prolonge l'histoire que nous suivons
    /// (promotion) : la sienne est adoptée ici, avant tout bloc, si nous n'avons rien
    /// au-delà du point commun (§17.3).
    fn adopt_source(&mut self, id: ReplId, epoch: u64, now: u64, prev: Option<Prev>) -> Option<u64> {
        let f = self.follow.as_mut()?;
        if f.replid != id {
            // Un `RXTICK` de l'ancienne source a pu nous faire expirer des clés à une heure
            // que la nouvelle n'a pas atteinte : elle peut encore les prolonger.
            let same_past = prev.is_some_and(|p| p.replid == f.replid && f.cur.seq <= p.seq) && self.art.now <= now;
            if !same_past {
                return None;
            }
        }
        let (seq, offset) = (f.cur.seq, f.cur.offset);
        let changed = f.replid != id;
        f.replid = id;
        f.prev = prev;
        self.set_epoch(Epoch { n: epoch, primary: false });
        if changed {
            if let Some(w) = &mut self.aof {
                w.set_follow(Some(id), offset);
            }
            self.aof_pump();
            rx_eprintln!("[repl] suit la nouvelle histoire {} (époque {epoch}), après le bloc {seq}", hex(&id));
            // Nos cibles refont la poignée de main : elles l'adoptent à leur tour.
            self.links_drop("la source de ce serveur a changé d'histoire");
        }
        Some(seq)
    }

    /// Coupe toutes les cibles : elles reviennent par la poignée de main.
    fn links_drop(&mut self, why: &str) {
        for i in 0..self.src.as_ref().map_or(0, |src| src.links.len()) {
            self.link_drop(i, why.into());
        }
    }

    /// Époque lue au démarrage.
    pub fn load_epoch(&mut self) -> crate::Result<()> {
        let path = fs::join(&self.dir(), EPOCH_FILE);
        match fs::read(&path) {
            Ok(b) => {
                let e = core::str::from_utf8(&b).ok().and_then(Epoch::parse);
                self.epoch = e.ok_or_else(|| crate::Error::msg(format!("{path} : illisible")))?;
                Ok(())
            }
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Change d'époque, sur disque d'abord (rare : une promotion). Un disque en panne
    /// n'empêche pas une promotion : l'époque ne tient alors que jusqu'au redémarrage.
    fn set_epoch(&mut self, e: Epoch) {
        if self.epoch == e {
            return;
        }
        if let Err(err) = e.write(&self.dir()) {
            rx_eprintln!("[repl] époque {} NON ENREGISTRÉE ({EPOCH_FILE}) : {err} ; oubliée au redémarrage", e.n);
        }
        self.epoch = e;
    }

    /// `REPLICAOF NO ONE` : sortie du mode suivi, nouvelle histoire qui
    /// continue la numérotation, horloge locale (§10.1, §10.8).
    fn promote(&mut self) {
        let Some(f) = self.follow.take() else { return };
        self.set_epoch(Epoch { n: self.epoch.n + 1, primary: true });
        // Contenu incomplet (dump illisible, bloc inapplicable) : suite de rien.
        self.prev = (f.replid != NO_HISTORY).then_some(Prev { replid: f.replid, seq: f.cur.seq });
        self.resume = Cursor { now: f.cur.now.max(self.art.now), ..f.cur };
        self.replid = new_replid();
        // Le flux continue la numérotation, avec les écritures locales.
        if let Some(j) = &mut self.journal {
            j.follow = false;
            j.observe_now(self.art.now);
        }
        // Manifeste démarqué hors de la boucle ; d'ici là, rien de local n'est écrit.
        if let Some(w) = &mut self.aof {
            w.set_follow(None, f.cur.offset);
        }
        self.aof_pump();
        self.drop_loading();
        if let Some(up) = self.upstream_live() {
            self.drain(up.slot);
        }
        self.upstream = None;
        self.links_drop("ce serveur a été promu");
        rx_eprintln!("[repl] promu (REPLICAOF NO ONE) : nouvelle histoire {}, après le bloc {}", hex(&self.replid), f.cur.seq);
    }

    /// Réplica avec AOF qui a reçu un dump : il devient la base (renommé dans
    /// `appendonlydir`), et le fichier des blocs rejoués après lui le segment courant ;
    /// manifeste marqué `follow` ; nouvel écrivain (l'ancien finit ses opérations en vol).
    fn rebase_aof(&mut self, l: &LoadIn, pos: oxidart::JournalPos, cur: Cursor) -> crate::Result<()> {
        let w = self.aof.as_ref().expect("AOF");
        let (dir, fsync) = (w.dir.clone(), w.fsync);
        let index = w.manifest.last_index() + 1;
        let (base, seg) = (aof::base_name(index), aof::segment_name(index));
        // Sur disque avant que le manifeste ne les cite : le dump l'est déjà, des blocs il ne
        // reste que les derniers.
        rustix::fs::fdatasync(&l.blocks.file)?;
        rustix::fs::rename(&l.dump.path, fs::join(&dir, &base))?;
        rustix::fs::rename(&l.blocks.path, fs::join(&dir, &seg))?;
        fs::sync_dir(&dir)?;
        let manifest = Manifest {
            replid: pos.replid,
            base,
            base_seq: pos.seq,
            base_offset: pos.offset,
            incrs: vec![seg],
            follow: Some(l.up.replid),
            local_from: 0,
        };
        manifest.write(&dir)?;
        let trash = aof::unlisted(&dir, &manifest)?;
        let res = Resume { manifest, cursor: cur, tail_end: l.blocks.len, tail_start_offset: pos.offset };
        let w = AofWriter::open(&dir, &res, fsync)?;
        self.replace_aof(w);
        self.fs_trash(trash);
        // Les marques des réponses retenues sont celles de l'ancienne histoire.
        for slot in core::mem::take(&mut self.held) {
            let o = &mut self.outs[slot as usize];
            o.holds.clear();
            if !o.dirty && !o.out.is_empty() {
                o.dirty = true;
                self.dirty.push(slot);
            }
        }
        Ok(())
    }

    /// Démarrage d'un réplica avec AOF (manifeste marqué `follow`) : il
    /// reprend en mode suivi, à la fin de ses fichiers.
    pub(super) fn resume_follow(&mut self, replid: ReplId) {
        let Some(j) = &mut self.journal else { return };
        j.follow = true;
        let cur = j.cursor();
        self.art.set_now(cur.now);
        self.follow = Some(Follow { replid, cur, prev: None });
        self.ensure_source();
        rx_eprintln!("[repl] réplica de {} (manifeste de l'AOF), après le bloc {}", hex(&replid), cur.seq);
    }

    // ── INFO ─────────────────────────────────────────────────────────────

    /// Section `# Replication`.
    pub(super) fn repl_info(&self, out: &mut String) {
        use core::fmt::Write as _;
        out.push_str("# Replication\r\n");
        let cur = match &self.follow {
            Some(f) => {
                let _ = write!(
                    out,
                    "role:replica\r\nmaster_replid:{}\r\nmaster_link_status:{}\r\nrepl_seq:{}\r\nmaster_repl_offset:{}\r\nmaster_sync_in_progress:{}\r\nmaster_sync_received_bytes:{}\r\n",
                    hex(&f.replid),
                    if self.upstream_live().is_some() { "up" } else { "down" },
                    f.cur.seq,
                    f.cur.offset,
                    u8::from(self.loading.is_some()),
                    self.loading.as_ref().map_or(0, |l| l.dump.len + l.blocks.len),
                );
                f.cur
            }
            None => {
                let cur = self.journal.as_ref().map_or(self.resume, |j| j.cursor());
                let _ = write!(
                    out,
                    "role:master\r\nreplid:{}\r\nmaster_repl_offset:{}\r\nrepl_seq:{}\r\n",
                    hex(&self.replid),
                    cur.offset,
                    cur.seq,
                );
                cur
            }
        };
        let _ = write!(out, "repl_epoch:{}\r\n", self.epoch.n);
        let links = self.src.as_ref().map_or(&[][..], |s| &s.links[..]);
        let online = links.iter().filter(|l| matches!(l.state, State::Online)).count();
        let _ = write!(out, "connected_replicas:{online}\r\n");
        for (i, l) in links.iter().enumerate() {
            let _ = write!(
                out,
                "replica{i}:ip={},port={},state={},seq={},lag_bytes={}\r\n",
                l.host,
                l.port,
                l.state.name(),
                l.acked_seq,
                cur.offset.saturating_sub(l.acked_offset),
            );
        }
        if let Some(src) = &self.src {
            let _ = write!(
                out,
                "repl_backlog_active:1\r\nrepl_backlog_size:{}\r\nrepl_backlog_first_seq:{}\r\nsync_full:{}\r\nsync_partial_ok:{}\r\n",
                src.backlog_bytes,
                src.backlog.front().map_or(0, |b| blk_seq(b)),
                src.full_syncs,
                src.partial_syncs,
            );
        }
    }
}

/// Rejoue des blocs entiers de `src` à partir de `at`, [`LOAD_SLICE`] environ. `buf` : tampon
/// de lecture, gardé d'une tranche à l'autre.
fn replay_slice(
    art: &mut OxidArt,
    src: &Received,
    cur: &mut Cursor,
    at: &mut u64,
    buf: &mut Vec<u8>,
    jobs: &mut VecDeque<FlushJob>,
) -> Result<(), String> {
    let mut want = LOAD_SLICE;
    loop {
        buf.resize(want.min(src.len - *at) as usize, 0);
        let got = fs::pread_full(&src.file, buf, *at).map_err(|e| format!("{}: {}", src.path, OsError::from(e)))?;
        fs::forget_cache(&src.file, *at, got as u64);
        let mut pos = 0;
        let end = loop {
            match journal::read_block(&buf[pos..got], cur) {
                Ok((b, payload)) => {
                    art.set_now(b.now.max(art.now));
                    let mut pending = Vec::new();
                    let mut refused = None;
                    let res = journal::apply_into(art, payload, &mut pending, &mut refused);
                    jobs.extend(pending);
                    res.map_err(|e| format!("bloc {} : {}", b.seq, e.0))?;
                    if let Some(why) = refused {
                        return Err(format!("bloc {} : {why}", b.seq));
                    }
                    pos += b.size() as usize;
                }
                Err(e) => break e,
            }
        };
        *at += pos as u64;
        if *at == src.len || (pos > 0 && end == BadBlock::Truncated) {
            return Ok(());
        }
        // Un bloc plus grand que la tranche : relu en entier (vérifié à la réception, il est
        // complet dans le fichier).
        if end != BadBlock::Truncated || got as u64 == src.len - *at {
            return Err(format!("{} : bloc {} illisible à l'octet {at} ({end:?})", src.path, cur.seq + 1));
        }
        want *= 2;
    }
}

/// Adresse de la cible `host:port`. Sous `std`, résolue par la libc (`getaddrinfo`,
/// bloquant : une IP en pratique) ; sans, une IP littérale ou `localhost`.
#[cfg(radixox_std)]
fn resolve(host: &str, port: u16) -> Result<Option<core::net::SocketAddr>, String> {
    use std::net::ToSocketAddrs;
    (host, port).to_socket_addrs().map(|mut a| a.next()).map_err(|e| e.to_string())
}

#[cfg(not(radixox_std))]
fn resolve(host: &str, port: u16) -> Result<Option<core::net::SocketAddr>, String> {
    let ip = if host == "localhost" { Ok(core::net::IpAddr::from([127, 0, 0, 1])) } else { host.parse() };
    ip.map(|ip| Some(core::net::SocketAddr::new(ip, port)))
        .map_err(|_| format!("{host} : ni une IP ni localhost (binaire sans libc, pas de DNS)"))
}
