//! Cœur de la boucle, sans I/O (RUNTIME_ARCH.md §1.2) : il reçoit des
//! [`Completion`] et émet des [`Op`]. La couche io_uring (ou le faux noyau des
//! tests) traduit les `Op` en SQE et les CQE en `Completion`.
//!
//! Un tour de boucle, vu du cœur :
//! 1. [`Core::complete`] pour chaque CQE : accept, morceaux reçus rangés tels
//!    quels dans la file de leur connexion (aucun parse), fins d'envoi ;
//! 2. [`Core::run_batch`] : par fenêtres de K frames tirées entre connexions
//!    (§2.1) : parse (une seule passe), préchargement, exécution, réponses
//!    écrites dans `out` — les données sont lues juste avant d'être utilisées ;
//! 3. [`Core::run_jobs`] : une tranche de travail de fond ;
//! 4. [`Core::flush`] : un send par connexion sale, fermetures terminées ;
//! 5. [`Core::take_ops`] → SQE, puis `enter`.

#[allow(unused_imports)]
use crate::prelude::*;

use core::cmp::Reverse;
use alloc::collections::BinaryHeap;

use core::time::Duration;
use radixox_lib::sys::Instant;

use oxidart::OxidArt;
use oxidart::space::{ByConn, Channels, Patterns};
use radixox_lib::small_vec::SmallVec;
use radixox_lib::cmd::{Cmd, FrameLen, frame_len};
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::{SharedFrame as Frame, extend_encode};

use crate::exec::client::Client;
use crate::exec::jobs::{FREE_BUDGET, FlushJob, KEYS_BUDGET, KeysJob, RangeJob, Step, UnlinkJob};
use crate::exec::autosave::{Persistence, Rule};
use crate::exec::aof::{AofOp, AofWriter, ReplId, new_replid};
use crate::exec::journal::{self, Cursor, Stream};
use crate::exec::bgsave::{BgSave, FileOp, cpu_share, zstd_conf};
use crate::exec::fs_task::{FsTask, StepRef};
use crate::exec::merge::Parallel;
use crate::exec::persist::{Target, save_dir, save_sync_to, sync_level};
use crate::exec::{Executed, execute_into, resp_ok};
use crate::tsc;

use super::bufs::{Bid, BufPool};
use super::conn::{COPY_MAX, ConnIn, ConnOut, IoVec, Mode, MsgHdr, RxBuf, Seg, Slots, Span};

mod block;
mod repl;
mod window;

/// Index de connexion = slot dans la table des fichiers enregistrés.
pub type Slot = u32;

pub const ENOBUFS: i32 = 105;
pub const ECANCELED: i32 = 125;

/// Réglages du cœur (valeurs par défaut : RUNTIME_ARCH.md §13.1).
#[derive(Clone, Debug)]
pub struct Config {
    pub max_conn: u32,
    /// Slots gardés pour répondre « max clients » avant de fermer.
    pub reserved: u32,
    pub bufs: Bid,
    pub buf_size: u32,
    /// Recv simples sur io-wq (`RADIXOX_RECV_ASYNC`) : le noyau réserve un tampon
    /// entier dès qu'un worker le choisit, et le garde tant que le recv attend des
    /// données. `available` ne le voit pas : sur `ENOBUFS`, attendre qu'un
    /// tampon revienne au lieu de réarmer (sinon boucle sans fin, RUNTIME_ARCH.md §6.4).
    pub recv_oneshot: bool,
    /// Frame incomplète d'une connexion, au plus (`client-query-buffer-limit`).
    pub query_limit: usize,
    /// Commandes par tour de boucle, au plus (garde-fou du budget de tour).
    pub batch_cmds: usize,
    /// `out` au-delà duquel on envoie sans attendre la fin du tour (§6.2).
    pub flush_early: usize,
    /// Plafond de `out` (MEMORY_ARCH.md §10.5) : atteint, la connexion s'arrête après la
    /// commande en cours (même au milieu d'une fenêtre), et n'est plus tirée tant qu'un
    /// send est en vol, qu'une réponse attend le fsync ou qu'une grosse réponse attend
    /// (backpressure, §6.2). `out` + `sending` restent sous ~2 × ce plafond, plus une
    /// réponse.
    pub out_backpressure: usize,
    /// Entrée recopiée (`rx`) de toutes les connexions au-delà de laquelle la réception
    /// des plus grosses est suspendue (`RADIXOX_INPUT_BUDGET_MB`, 0 = sans).
    pub input_budget: usize,
    /// Sortie en attente d'un client normal au-delà de laquelle il est fermé
    /// (`RADIXOX_CLIENT_OUTPUT_LIMIT_MB`, 0 = sans ; abonnés : leurs limites).
    pub client_output_limit: usize,
    /// `SO_RCVBUF` / `SO_SNDBUF` des sockets clients, posés sur le socket d'écoute et
    /// hérités à l'accept (`RADIXOX_SOCKET_RCVBUF_KB`, `RADIXOX_SOCKET_SNDBUF_KB` ; 0 =
    /// réglage automatique du noyau, jusqu'à `tcp_rmem` / `tcp_wmem` max, souvent 32 et
    /// 4 Mio par socket). Le noyau double la valeur (place des en-têtes) : une connexion
    /// tient au plus 2 × (rcvbuf + sndbuf) hors du processus (RUNTIME_ARCH.md §6.2 bis).
    pub sock_rcvbuf: u32,
    pub sock_sndbuf: u32,
    /// Plafonds noyau d'un socket client en octets, pour la réserve de `maxmemory` :
    /// 2 × la valeur posée (le noyau la double), ou `tcp_rmem` / `tcp_wmem` max sous réglage
    /// automatique. Posés par le serveur ; par défaut, ceux des valeurs par défaut.
    pub sock_rcv_cap: u64,
    pub sock_snd_cap: u64,
    /// Sous `maxmemory`, connexions toujours acceptées (`RADIXOX_MAXMEMORY_MIN_CLIENTS`) :
    /// la limite des données leur garde la place, pire cas noyau compris (`conn_reserve`).
    /// Au-delà, une connexion sous pression mémoire est refusée (`-OOM`). Non posé
    /// (`min_clients_auto`) : autant que 10 % de `maxmemory` en couvre, entre 1 et 256.
    pub min_clients: u32,
    pub min_clients_auto: bool,
    /// File d'accept du noyau (`listen`) : `MAXMEM_BACKLOG` sous `maxmemory` (chaque place
    /// y est réservée), sinon `LISTEN_BACKLOG`. Fixée au démarrage, comme les tampons
    /// noyau : un `CONFIG SET maxmemory` sur un serveur lancé sans réserve leur pire cas.
    pub backlog: u32,
    /// Sortie en attente de toutes les connexions au-delà de laquelle celles qui en
    /// ont encore ne sont plus tirées (`RADIXOX_OUTPUT_BUDGET_MB`, 0 = sans).
    pub output_budget: usize,
    /// Total du processus (registre des pages, MEMORY_ARCH.md §10.5) ; 0 = sans limite
    /// (`RADIXOX_MAXMEMORY`, `CONFIG SET maxmemory`).
    pub maxmemory: u64,
    pub maxmemory_policy: crate::exec::maxmem::Policy,
    /// Mémoire gardée libre hors save pour les copies d'une save (`RADIXOX_SAVE_RESERVE`,
    /// `CONFIG SET save-reserve`) ; une save ne démarre que si elle est libre.
    pub save_reserve: u64,
    /// Compression pendant le parcours (`RADIXOX_SAVE_PARALLEL`).
    pub save_parallel: Parallel,
    /// Budgets d'entrée et de sortie dérivés de `maxmemory` (10 % chacun) : recalculés à
    /// chaque `CONFIG SET maxmemory`.
    pub io_budgets_auto: bool,
    /// Largeur de la fenêtre d'exécution : commandes dont les clés descendent
    /// ensemble (`RADIXOX_PREFETCH`, défaut 64 = `PREFETCH_BATCH` ; 1 = une à une).
    pub prefetch: usize,
    /// Descentes en vol du moteur AMAC dans chaque fenêtre (`RADIXOX_AMAC`, défaut
    /// 16 : à 8, un tour des voies est plus court que la latence DRAM, mesuré ;
    /// 0 = désactivé : préchargement seul puis descente normale). RUNTIME_ARCH.md §8bis.
    pub amac: usize,
    /// Préchargement en phase 2 du moteur AMAC (`RADIXOX_AMAC_PF`, défaut 2 : nœud
    /// de la commande i+4 et valeur de la commande i+2 ; 1 = nœud seul, mesuré
    /// sans gain ; 0 = rien). RUNTIME_ARCH.md §8bis.
    pub amac_pf: u8,
    /// Connexion sans rien reçu depuis cette durée : fermée (`timeout` de
    /// Redis ; `RADIXOX_TIMEOUT`, désactivé par défaut).
    pub idle_timeout: Option<Duration>,
    /// Clés examinées ou nœuds libérés par tranche de job (KEYS, UNLINK).
    pub job_budget: usize,
    /// Saves automatiques (`save` de Redis ; `RADIXOX_SAVE`, vide par défaut
    /// ici, les règles de Valkey par défaut dans le binaire).
    pub save_rules: Vec<Rule>,
    /// Écritures refusées après un BGSAVE en échec (`stop-writes-on-bgsave-error`).
    pub stop_writes_on_bgsave_error: bool,
    /// Flux de commandes (AOF, réplication ; DURABILITY_DESIGN.md) tenu à jour.
    pub journal: bool,
    /// Retard du flux sur le disque au-delà duquel les écrivains sont parqués
    /// (`RADIXOX_AOF_MAX_PENDING_MB`, DURABILITY_DESIGN.md §7.6).
    pub aof_max_pending: u64,
    /// `continuous` : délai maximal avant le cycle d'un reste plus petit que
    /// `aof_cycle_min` (`RADIXOX_AOF_CYCLE_MS`), et ce volume
    /// (`RADIXOX_AOF_CYCLE_MIN_KB`).
    pub aof_cycle: Duration,
    pub aof_cycle_min: u64,
    /// `everysec` : fsync anticipé au-delà de ce non-fsyncé (`RADIXOX_AOF_SYNC_MB`).
    pub aof_sync_bytes: u64,
    /// Réécriture automatique (`auto-aof-rewrite-percentage`, `-min-size`, §8.4).
    pub aof_rewrite_percentage: u64,
    pub aof_rewrite_min_size: u64,
    /// Blocs gardés pour la reprise partielle des réplicas
    /// (`RADIXOX_REPL_BACKLOG_MB`, DURABILITY_DESIGN.md §10.5).
    pub repl_backlog: u64,
    /// Taille non posée : un serveur sans réplica à servir (réplica, promu) garde au plus
    /// 1/64 de `maxmemory`.
    pub repl_backlog_auto: bool,
    /// Retard d'un réplica (octets à lui envoyer) au-delà duquel il est
    /// déconnecté (`RADIXOX_REPL_MAX_LAG_MB`) : file des blocs pendant une
    /// synchronisation complète.
    pub repl_max_lag: u64,
    /// Même chose pour un réplica en ligne (`RADIXOX_REPL_ONLINE_LAG_MB`, défaut 6 :
    /// trois tampons de 2 Mio, MEMORY_ARCH.md §10.5), plus le plus gros bloc poussé (une
    /// seule grosse écriture ne déconnecte personne).
    pub repl_online_lag: u64,
    /// Suivre une source dont `maxmemory` est plus grand que le nôtre
    /// (`RADIXOX_REPL_ALLOW_SMALLER`).
    pub repl_allow_smaller: bool,
    /// Dossier de `dump.rxd` et du dump reçu par un réplica (`None` :
    /// `RADIXOX_DIR`, lu à chaque save).
    pub dir: Option<String>,
}

impl Config {
    /// Sortie au plus d'une connexion tirée sous `maxmemory` : `out` jusqu'au plafond plus
    /// une réponse recopiée (au plus `big_reply`, au-delà elle part de l'arbre), et autant
    /// en vol (MEMORY_ARCH.md §10.6).
    fn out_unit(&self) -> u64 {
        2 * (self.out_backpressure + crate::exec::big_reply() + 512) as u64
    }

    /// Mémoire d'une save sous la limite `max`, gardée libre entre deux saves.
    pub fn save_mem(&self, max: u64) -> u64 {
        crate::exec::merge::save_mem_total(max, self.save_parallel.on(max))
    }

    /// Pire cas noyau d'une connexion ouverte : socket, réception pleine, file d'envoi
    /// pleine plus un paquet GSO (MEMORY_ARCH.md §10.6).
    pub fn conn_cost(&self) -> u64 {
        KERNEL_CONN_BYTES + self.sock_rcv_cap + self.sock_snd_cap + SND_SLACK_BYTES
    }

    /// Voir `Core::conn_reserve` : `open` connexions ouvertes, place gardée pour `room`
    /// connexions de plus (`accept_room`).
    pub fn conn_reserve(&self, open: u64, room: u64) -> u64 {
        let queued = (self.backlog as u64 + self.accept_pending_max()) * (KERNEL_CONN_BYTES + self.sock_rcv_cap);
        open * self.conn_cost() + room * (self.conn_cost() + SLOT_BYTES) + queued + KERNEL_FIXED_BYTES
    }

    /// Connexions dont la place est gardée hors de la limite des données, `open` ouvertes et
    /// `pending` en attente de place (MEMORY_ARCH.md §10.6). Sans éviction, tout le minimum
    /// garanti : rien ne pourrait libérer la place à l'arrivée. Avec éviction, celles en
    /// attente plus une marge de `ACCEPT_SPARE` : une connexion qui arrive au-delà fait
    /// évincer.
    pub fn accept_room(&self, open: u64, pending: u64) -> u64 {
        let short = (self.min_clients as u64).saturating_sub(open);
        if self.maxmemory_policy == crate::exec::maxmem::Policy::NoEviction {
            short
        } else {
            pending + short.saturating_sub(pending).min(ACCEPT_SPARE)
        }
    }

    /// Connexions acceptées gardées en attente de place au plus (aucune sans éviction).
    fn accept_pending_max(&self) -> u64 {
        if self.maxmemory_policy == crate::exec::maxmem::Policy::NoEviction { 0 } else { ACCEPT_PENDING_MAX as u64 }
    }

    /// `min_clients` non posé : autant de connexions que 10 % de `maxmemory` en couvre
    /// (pire cas noyau + slot), entre 1 et 256.
    pub fn derive_min_clients(&mut self) {
        if self.maxmemory > 0 && self.min_clients_auto {
            let per = self.conn_cost() + (size_of::<ConnOut>() + size_of::<ConnIn>()) as u64;
            self.min_clients = (self.maxmemory / 10 / per).clamp(1, 256) as u32;
        } else if self.min_clients_auto {
            self.min_clients = 256;
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_conn: 10_000,
            reserved: 4,
            // Petits tampons, rendus vite et réutilisés encore chauds : 64 × 32 Ko
            // contre 32 × 256 Ko = +27 % en pipeline 256, 15 % d'instructions et
            // de défauts L1 en moins (mesuré, RUNTIME_ARCH.md §12.4).
            bufs: 64,
            buf_size: 32 << 10,
            recv_oneshot: false,
            query_limit: journal::MAX_FRAME,
            // Taille d'une tranche de tour : entre deux tranches, les réponses des
            // connexions qui ont fini partent (la boucle rappelle `run_batch`).
            batch_cmds: 2048,
            flush_early: 64 << 10,
            out_backpressure: 2 << 20,
            input_budget: 1 << 30,
            client_output_limit: 1 << 30,
            sock_rcvbuf: 256 << 10,
            sock_sndbuf: 256 << 10,
            sock_rcv_cap: 2 * (256 << 10),
            sock_snd_cap: 2 * (256 << 10),
            min_clients: 256,
            min_clients_auto: true,
            backlog: LISTEN_BACKLOG,
            output_budget: 1 << 30,
            maxmemory: 0,
            maxmemory_policy: crate::exec::maxmem::Policy::NoEviction,
            save_reserve: 0,
            save_parallel: Parallel::No,
            io_budgets_auto: false,
            prefetch: oxidart::PREFETCH_BATCH,
            amac: 16,
            amac_pf: 2,
            idle_timeout: None,
            job_budget: KEYS_BUDGET.min(FREE_BUDGET),
            save_rules: Vec::new(),
            stop_writes_on_bgsave_error: true,
            journal: false,
            // Deux tampons de 2 Mio (MEMORY_ARCH.md §10.5) : l'un part sur le disque
            // pendant que l'autre se remplit ; au-delà, les écrivains attendent. Mesuré
            // contre 64 Mio : SET pipeliné + AOF −1 à −3 % (bruit), DURABILITY_DESIGN §7.6.
            aof_max_pending: 4 << 20,
            aof_cycle: Duration::from_millis(10),
            aof_cycle_min: crate::exec::aof::CYCLE_MIN,
            aof_sync_bytes: crate::exec::aof::SYNC_BYTES,
            aof_rewrite_percentage: 100,
            aof_rewrite_min_size: 64 << 20,
            repl_backlog: 64 << 20,
            repl_backlog_auto: true,
            repl_max_lag: 256 << 20,
            repl_allow_smaller: false,
            repl_online_lag: 6 << 20,
            dir: None,
        }
    }
}

/// Résultat d'une opération noyau, traduit d'un CQE.
#[derive(Debug, Clone, Copy)]
pub enum Completion {
    /// Accept multishot : `fd` d'un socket accepté, ou `-errno`.
    Accept { fd: i32, more: bool },
    /// Recv multishot : `res` octets dans le tampon `bid`, `0` = EOF, ou `-errno`.
    Recv { slot: Slot, res: i32, bid: Option<Bid>, buf_more: bool, more: bool },
    /// Send : octets envoyés ou `-errno`.
    Send { slot: Slot, res: i32 },
    /// Écriture ou fsync du fichier de BGSAVE : octets écrits, 0, ou `-errno` ;
    /// `save` : numéro du BGSAVE qui l'a demandée ; `lane` : emplacement de l'écriture en
    /// vol, ou `bgsave::NOT_A_WRITE` (fsync, attente de la fusion).
    File { res: i32, save: u32, lane: u8 },
    /// Écriture du segment de l'AOF : octets écrits ou `-errno` ; `writer` :
    /// génération de l'écrivain qui l'a demandée.
    JournalWrite { res: i32, writer: u32 },
    /// fsync du segment de l'AOF : 0 ou `-errno`.
    JournalSync { res: i32, writer: u32 },
    /// Connexion sortante (réplication) : 0 ou `-errno`.
    Connect { slot: Slot, res: i32 },
    /// Étape d'une suite de fichiers (`Op::Fs`) : valeur du CQE.
    Fs { id: u32, res: i32 },
}

/// Opération à soumettre au noyau.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    AcceptMulti,
    /// Accept d'une seule connexion : sous `maxmemory` avec éviction, où une connexion
    /// peut attendre sa place (au plus une en vol, l'attente reste bornée).
    AcceptOne,
    /// Arrêter l'accept multishot (connexions en attente de place : les suivantes restent
    /// dans la file d'accept du noyau, réservée) ; sa fin arrive en `Accept` sans `more`.
    CancelAccept,
    /// Socket accepté : réglages (`TCP_NODELAY`…), installation dans `slot`
    /// (`FilesUpdate`) chaînée au premier `RecvMulti`, puis fermeture du fd.
    Install { slot: Slot, fd: i32 },
    /// Plus de slot : `-ERR max number of clients reached`, puis fermeture.
    /// `oom` : refusée par `maxmemory` (`-OOM`), sinon plus de slot (`max clients`).
    Reject { fd: i32, oom: bool },
    RecvMulti { slot: Slot },
    /// Envoyer [`Core::pending_send`] (`MSG_WAITALL`).
    Send { slot: Slot },
    /// `sendmsg` de [`Core::pending_msg`] (iovecs [`Core::pending_iov`], `MSG_WAITALL`).
    SendMsg { slot: Slot },
    CancelRecv { slot: Slot },
    CancelSend { slot: Slot },
    Close { slot: Slot },
    /// Rendre le tampon à l'anneau.
    ProvideBuf { bid: Bid },
    /// Écrire [`Core::pending_file_write`]`(save, lane)` dans le fichier de BGSAVE à `off`.
    /// `bgsave::WRITES_IN_FLIGHT` au plus en vol, une par `lane`.
    FileWrite { fd: i32, off: u64, save: u32, lane: u8 },
    /// fsync (données) du fichier de BGSAVE.
    FileSync { fd: i32, save: u32 },
    /// Attendre que le mot `u32` à `addr` quitte `val` (futex) : sortie du thread de
    /// fusion du BGSAVE `save`. Le mot reste à l'adresse jusqu'au CQE.
    FutexWait { addr: usize, val: u32, save: u32 },
    /// Écrire [`Core::pending_journal_write`]`(writer)` dans le segment de l'AOF à `off`.
    /// `link` : l'op suivante (le `JournalSync` du cycle) lui est liée
    /// (`IOSQE_IO_LINK`), soumise dans la même tournée.
    JournalWrite { fd: i32, off: u64, writer: u32, link: bool },
    /// fsync (données) du segment de l'AOF.
    JournalSync { fd: i32, writer: u32 },
    /// Connexion sortante vers un réplica : socket installé dans `slot`
    /// (réglages comme `Install`), puis `connect`.
    Connect { slot: Slot, addr: core::net::SocketAddr },
    /// Étape courante ([`Core::fs_step`]) de la suite de fichiers `id`, à
    /// exécuter hors de la boucle (worker io-wq).
    Fs { id: u32 },
}

/// Files de suites de fichiers : dans une file, une seule étape en vol et les
/// suites dans l'ordre de leur demande ; les files avancent indépendamment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Segments et manifeste de l'AOF (l'ordre compte).
    Aof,
    /// Fichier d'un BGSAVE (création, renommage final).
    Save,
    /// Suppressions de fichiers que plus rien ne cite.
    Trash,
    /// Dump et blocs reçus par un réplica (fsync).
    Sync,
}

/// À qui rendre une suite finie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FsOwner {
    /// Écrivain de l'AOF, par génération.
    Aof(u32),
    /// BGSAVE, par numéro.
    Save(u32),
    Trash,
    /// Synchronisation d'un réplica, par numéro.
    Sync(u32),
}

struct FsJob {
    id: u32,
    lane: Lane,
    owner: FsOwner,
    task: FsTask,
    in_flight: bool,
}

/// Une fenêtre de préchargement, sur la pile (pas d'allocation par fenêtre).
type Window<T> = SmallVec<16, T>;
/// Ce qui est borné par la largeur de la fenêtre (`PREFETCH_BATCH`) : jamais sur le tas
/// (une allocation par fenêtre, dans une mémoire hors du L1, mesuré).
type Batch<T> = SmallVec<{ oxidart::PREFETCH_BATCH }, T>;

/// Tableau de taille fixe (une fenêtre : au plus `PREFETCH_BATCH` éléments) : une
/// longueur et des emplacements, lus par tranche. Contrairement à `SmallVec`, aucun
/// accès ne choisit entre inline et tas.
struct Fixed<T, const N: usize = { oxidart::PREFETCH_BATCH }> {
    len: usize,
    buf: [core::mem::MaybeUninit<T>; N],
}

impl<T, const N: usize> Fixed<T, N> {
    fn new() -> Self {
        Self { len: 0, buf: [const { core::mem::MaybeUninit::uninit() }; N] }
    }

    /// La borne est structurelle (largeur de fenêtre), jamais une donnée client.
    #[inline]
    fn push(&mut self, v: T) {
        assert!(self.len < N, "Fixed : capacité de la fenêtre dépassée");
        self.buf[self.len].write(v);
        self.len += 1;
    }

    #[inline]
    fn clear(&mut self) {
        self.drain();
    }

    /// Consomme les éléments dans l'ordre, sans déplacer le tableau.
    #[inline]
    fn drain(&mut self) -> FixedDrain<'_, T, N> {
        let len = core::mem::replace(&mut self.len, 0);
        FixedDrain { arr: self, pos: 0, len }
    }
}

impl<T, const N: usize> core::ops::Deref for Fixed<T, N> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        // SAFETY: `len` premiers emplacements initialisés.
        unsafe { core::slice::from_raw_parts(self.buf.as_ptr() as *const T, self.len) }
    }
}

impl<T, const N: usize> core::ops::DerefMut for Fixed<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: idem.
        unsafe { core::slice::from_raw_parts_mut(self.buf.as_mut_ptr() as *mut T, self.len) }
    }
}

impl<T, const N: usize> Drop for Fixed<T, N> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Voir [`Fixed::drain`] : `len` mis à 0 d'abord, les éléments non lus sont détruits ici.
struct FixedDrain<'a, T, const N: usize> {
    arr: &'a mut Fixed<T, N>,
    pos: usize,
    len: usize,
}

impl<T, const N: usize> FixedDrain<'_, T, N> {
    /// L'élément suivant, sans le sortir du tableau.
    #[inline]
    fn peek(&self) -> Option<&T> {
        // SAFETY: emplacement initialisé, pas encore lu.
        (self.pos < self.len).then(|| unsafe { self.arr.buf[self.pos].assume_init_ref() })
    }
}

impl<T, const N: usize> Iterator for FixedDrain<'_, T, N> {
    type Item = T;
    #[inline]
    fn next(&mut self) -> Option<T> {
        if self.pos == self.len {
            return None;
        }
        // SAFETY: emplacement initialisé, lu une seule fois (pos avance).
        let v = unsafe { self.arr.buf[self.pos].assume_init_read() };
        self.pos += 1;
        Some(v)
    }
}

impl<T, const N: usize> Drop for FixedDrain<'_, T, N> {
    fn drop(&mut self) {
        for slot in &mut self.arr.buf[self.pos..self.len] {
            // SAFETY: emplacements initialisés non lus.
            unsafe { slot.assume_init_drop() };
        }
    }
}

/// Évicteur TTL (balayage du bitmap tagué, `OxidArt::evict_step`) : pause entre deux tours…
const EVICT_EVERY: Duration = Duration::from_secs(1);
/// …tranche suivante pendant un tour…
const EVICT_AGAIN: Duration = Duration::from_millis(1);
/// …ou plus vite si plus d'un quart des nœuds visités avaient des clés expirées.
const EVICT_HOT: Duration = Duration::from_micros(100);
/// Balayage d'inactivité : une tranche de connexions toutes les 100 ms.
const SWEEP_EVERY: Duration = Duration::from_millis(100);
/// Vérification des règles de save automatique (`serverCron` de Redis, hz 10).
const AUTOSAVE_EVERY: Duration = Duration::from_millis(100);
/// fsync `everysec` de l'AOF, nouvel essai après une erreur d'écriture.
const AOF_EVERY: Duration = Duration::from_secs(1);
/// Réplication : reconnexion des cibles perdues, horloge envoyée aux réplicas.
const REPL_EVERY: Duration = Duration::from_secs(1);
const SWEEP_SLOTS: usize = 1024;
/// Fin libre de la table des connexions (`ins` + `outs`) à partir de laquelle ses pages
/// sont rendues (~170 slots).
const SLOTS_SHRINK_MIN: usize = 64 << 10;
/// Mémoire noyau d'un socket TCP accepté, hors tampons de données (socket, `file`,
/// dentry/inode, slot de fichiers fixes) : 19 Mo pour 5 000 connexions au repos (cgroup,
/// `memory.stat` `kernel`, 2026-12-17).
const KERNEL_CONN_BYTES: u64 = 4096;
/// File d'envoi d'un socket au-delà de son plafond : le noyau vérifie la place libre avant
/// d'allouer un paquet, puis le remplit jusqu'à la taille GSO. Mesuré (boucle locale, client
/// qui ne lit pas, 2026-12-17) : +47 Kio quelle que soit la valeur posée (4 Kio à 256 Kio).
const SND_SLACK_BYTES: u64 = 64 << 10;
/// File d'accept du noyau (`listen`) sans `maxmemory` : connexions établies pas encore
/// prises, chacune avec son socket et sa réception (le client peut déjà envoyer).
pub const LISTEN_BACKLOG: u32 = 128;
/// Sous `maxmemory` : chaque place est réservée (socket + réception pleine) ; l'accept en
/// multishot vide la file aussitôt, 16 suffit.
pub const MAXMEM_BACKLOG: u32 = 16;
/// Mémoire noyau fixe du processus hors registre : anneaux io_uring, tables de pages, pile,
/// pages du binaire. Mesuré : `memory.current` du cgroup − registre = 1 à 2 Mo, à vide comme
/// plein sous `maxmemory 48mb`.
const KERNEL_FIXED_BYTES: u64 = 3 << 20;
/// Sous `maxmemory` avec éviction : connexions sous `min_clients` dont la place est gardée
/// d'avance (les suivantes font évincer à l'arrivée).
const ACCEPT_SPARE: u64 = 8;
/// Connexions acceptées en attente de place (éviction puis GC), au plus ; leur socket est
/// réservé comme une place de la file d'accept. L'accept s'arrête à la moitié : l'autre
/// reçoit celles déjà prises par le noyau avant que l'annulation ne passe.
const ACCEPT_PENDING_MAX: usize = 16;
const ACCEPT_PAUSE_AT: usize = ACCEPT_PENDING_MAX / 2;
/// Attente de place d'une connexion acceptée sous `min_clients`, au plus, puis `-OOM`.
const ACCEPT_WAIT_MAX: Duration = Duration::from_secs(1);
/// Tas et registre au début d'une save, et leurs pics depuis.
struct SaveMem {
    heap0: u64,
    charged0: u64,
    heap_peak: u64,
    charged_peak: u64,
}

/// Slot d'une connexion dans les tables `ins` / `outs`.
const SLOT_BYTES: u64 = (size_of::<ConnOut>() + size_of::<ConnIn>()) as u64;
/// Rendu au système des pages vides du pool (MEMORY_ARCH.md §16.3) : par timer et non
/// depuis `idle_step`, qui ne tourne que s'il y a du travail de fond ; au plus quelques
/// pages par appel, l'appel suivant tout de suite après s'il en reste.
const MEM_RELEASE_EVERY: Duration = Duration::from_secs(1);
const MEM_RELEASE_AGAIN: Duration = Duration::from_millis(10);
/// Déclenchement du GC (MEMORY_ARCH.md §16.6) : par timer, comme le rendu des pages ;
/// `run_jobs` et `idle_step` ne tournent que s'il y a déjà du travail.
const GC_CHECK_EVERY: Duration = Duration::from_millis(100);
/// Crédit de la table de réemploi visé : ce multiple de ce qu'elle tient, plus le plancher
/// (`Core::adjust_credit`). Au-dessus de la table, la marge où l'éviction avance encore.
pub(super) const CREDIT_HEADROOM: u64 = 2;
/// Baisse du crédit par relevé (`GC_CHECK_EVERY`) : 1/4096, divisé par deux en ~5 min. Le
/// crédit reste au plus haut du régime établi : à 1/16 (moitié en ~1 s), la table le
/// rattrapait toutes les ~2 s, la hausse baissait la limite de 10 à 20 Mio d'un coup, à
/// évincer aussitôt, et les écritures attendaient une passe du GC (une taille, 1 Gio :
/// p99.99 31 ms contre 2,2 ; MEMORY_ARCH.md §10.8).
const CREDIT_DECAY_DIV: u64 = 4096;
/// Éviction de fond `maxmemory` : tranche suivante tant que la cible n'est pas atteinte.
const MAXMEM_AGAIN: Duration = Duration::from_millis(1);
/// Nœuds visités et clés évincées au plus par tranche (de l'ordre de 50 µs).
const MAXMEM_SCAN: u32 = 1024;
const MAXMEM_KEYS: usize = 256;
/// Éviction par blocs : rendement de départ (blocs rendus nets par bloc désigné,
/// MEMORY_ARCH.md §10.7, « 10 blocs désignés → ~3 rendus »)…
const EVICT_YIELD_INIT: f64 = 0.3;
/// … plancher (une passe qui ne rend rien ne fait pas désigner tout le pool)…
const EVICT_YIELD_MIN: f64 = 0.05;
/// … poids de la dernière passe dans la moyenne glissante.
const EVICT_YIELD_WEIGHT: f64 = 0.25;
/// Réserve prête : blocs libres visés en plus de la cible (décision du 2026-12-18 : 4 blocs).
const EVICT_READY: u64 = 4 * radixox_lib::pool::BLOCK as u64;
/// Recalcul de `out_over` tant que le budget de sortie est dépassé.
const OUT_OVER_REFRESH: Duration = Duration::from_millis(1);
/// Blocs désignés au plus par passe.
const EVICT_MAX_BLOCKS: u32 = 1024;
/// Avance de l'éviction par blocs : ce que les écritures consomment pendant
/// `EVICT_LEAD` passes (débit × durée d'une passe). La passe démarre d'autant sous la cible
/// et désigne d'autant plus de blocs : sinon les écrivains attendent la fin de chaque passe.
const EVICT_LEAD: f64 = 2.0;
/// L'avance ne retire pas plus que `limite / EVICT_LEAD_MAX_DIV` aux données.
const EVICT_LEAD_MAX_DIV: u64 = 32;

/// Au repos : rien reçu depuis 10 ms.
const GC_IDLE_AFTER: Duration = Duration::from_millis(10);
/// Une tranche s'arrête au premier plafond atteint : slots visités ou octets recopiés.
/// Même tranche sous charge (une par tour) et au repos (enchaînées tant que personne
/// n'attend). Ordres de grandeur : ~10–20 ns par slot, ~10–20 µs pour 128 Kio ; à
/// régler sur `gc_max_slice_us`.
const GC_SLICE_SLOTS: u32 = 10_000;
const GC_SLICE_BYTES: usize = 2 * radixox_lib::pool::BLOCK;
/// Plafond de temps d'une tranche, celui qui compte à froid (slots ≠ coût) : 50 µs, comme
/// le compactage, ~10 % d'un p99 de ~500 µs.
const GC_SLICE_TIME: Duration = Duration::from_micros(50);

/// Compactage de la slab des nœuds (MEMORY_ARCH.md §17.2) : unités par tranche (4 par
/// copie, 2 par parent, 1 par enfant ≈ lignes de cache touchées). Pipeline de 8 sur une
/// slab froide (5M clés) : 1 024 unités = 120–150 µs ; 512 vise ~50–70 µs sous charge.
const COMPACT_SLICE_UNITS: u32 = 512;

/// GC niveau A du pool, compactage de la slab des nœuds : passes en cours et réglages
/// (`RADIXOX_GC`, `RADIXOX_GC_LOG`).
/// Passe de compactage d'une slab autre que celle des nœuds.
enum MorePass {
    List(oxidart::list::compact::ListCompaction),
    /// Réparation des indices des racines valart (nœud oxidart où reprendre), puis la passe.
    ValRepair(u32, oxidart::ValCompaction),
    Val(oxidart::ValCompaction),
    ZTree(oxidart::zset::btree::compact::ZCompaction),
    ZIndex(oxidart::zset::index::compact::ICompaction),
}

struct Gc {
    pass: Option<oxidart::gc::GcPass>,
    compact: Option<oxidart::compact::Compaction>,
    /// Compactage d'une autre slab (blocs de List, nœuds valart), comme `compact`, jamais
    /// en même temps.
    compact_more: Option<MorePass>,
    compact_list_moved: u64,
    compact_list_released: u64,
    compact_val_moved: u64,
    compact_val_released: u64,
    compact_ztree_moved: u64,
    compact_ztree_released: u64,
    compact_zindex_moved: u64,
    compact_zindex_released: u64,
    /// Trous (List, valart, B+tree des ZSet) au moment de la dernière passe qui n'a rien rendu (des blocs
    /// de bout ou des racines immobiles en haut de la slab) : pas de nouvelle passe avant
    /// 3 Mio de trous de plus.
    more_fruitless: [u64; 4],
    compact_passes: u64,
    compact_moved: u64,
    compact_released: u64,
    compact_max_slice_us: u64,
    /// Fins de HiSlab rendues par le rognage (`OxidArt::trim_slabs`).
    trimmed_bytes: u64,
    /// Temps passé dans les tranches de compactage (µs, cumul).
    compact_total_us: u64,
    enabled: bool,
    log: bool,
    /// Plus longue tranche depuis le démarrage (µs).
    max_slice_us: u64,
    /// Début de la passe en cours et compteurs à ce moment (journal).
    started: Option<(Instant, radixox_lib::pool::GcStats)>,
    /// Éviction par blocs sous `maxmemory` (`RADIXOX_BLOCK_EVICT`, MEMORY_ARCH.md §10.7).
    block_evict: bool,
    /// Blocs rendus nets / blocs désignés, moyenne glissante des passes d'éviction.
    evict_yield: f64,
    /// Blocs désignés par la passe d'éviction en cours.
    evict_marked: usize,
    /// Clés évincées par la passe d'éviction en cours.
    evict_pass_keys: u64,
    /// Temps passé dans les tranches du GC (µs, cumul).
    cpu_us: u64,
    evict_passes: u64,
    evict_marked_total: u64,
    evict_freed_total: u64,
    /// Dernière passe d'éviction sans bloc de valeurs à marquer, ou sans clé à évincer :
    /// l'éviction par clés reprend jusqu'à la suivante.
    evict_fruitless: bool,
    /// Débit d'allocation des écritures (o/s, moyenne glissante, `pool::written_bytes`
    /// relevé à chaque `Timer::Gc`).
    evict_rate: f64,
    /// Durée d'une passe d'éviction (s, moyenne glissante).
    evict_dur: f64,
    /// Dernier relevé de `pool::written_bytes` et son instant.
    written_at: Option<(u64, Instant)>,
}

impl Gc {
    fn from_env() -> Self {
        let on = |name: &str, default: bool| radixox_lib::sys::env(name).map_or(default, |v| v != "0");
        Self { pass: None, enabled: on("RADIXOX_GC", true), log: on("RADIXOX_GC_LOG", false), max_slice_us: 0, started: None, compact: None, compact_more: None, compact_list_moved: 0, compact_list_released: 0, compact_val_moved: 0, compact_val_released: 0, compact_ztree_moved: 0, compact_ztree_released: 0, compact_zindex_moved: 0, compact_zindex_released: 0, more_fruitless: [0; 4], compact_passes: 0, compact_moved: 0, compact_released: 0, compact_max_slice_us: 0, compact_total_us: 0, trimmed_bytes: 0, block_evict: on("RADIXOX_BLOCK_EVICT", false), evict_yield: EVICT_YIELD_INIT, evict_marked: 0, evict_pass_keys: 0, cpu_us: 0, evict_passes: 0, evict_marked_total: 0, evict_freed_total: 0, evict_fruitless: false, evict_rate: 0.0, evict_dur: 0.0, written_at: None }
    }
}

/// Échéances du tas de timers (RUNTIME_ARCH.md §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Timer {
    Evict,
    Sweep,
    AutoSave,
    Aof,
    Repl,
    /// Un dump envoyé pendant sa création a peut-être grandi.
    ReplFeed,
    /// Échéance d'un `WAIT`.
    Wait,
    MemRelease,
    Gc,
    /// Échéance de l'inscription bloquante `id`.
    Block(u64),
    /// Tranche de l'éviction de fond `maxmemory` (MEMORY_ARCH.md §10.3).
    MaxMem,
    /// Écrivains en attente du GC sous `maxmemory` : nouvel essai (MEMORY_ARCH.md §10.6).
    MemWait,
}

/// Suite à donner après l'exécution d'une frame.
enum After {
    Continue,
    /// Barrière : plus rien pour cette connexion ce tour-ci.
    Barrier,
    /// QUIT, erreur de protocole : fin propre, file abandonnée.
    Close,
    Background(FlushJob),
    /// Commande longue : la connexion est parquée, le job répondra (§7).
    Park(ConnJob),
    /// BGSAVE / SAVE / LASTSAVE / INFO : dépendent de l'état du serveur (save
    /// en cours, dernière save).
    BgSave,
    /// BGSAVE RESERVE <octets>.
    BgSaveReserve(u64),
    /// CONFIG GET / SET.
    Config(Vec<Vec<u8>>),
    BgRewriteAof,
    Save,
    LastSave,
    Info,
    /// Pub/Sub : touchent le registre et l'`out` d'autres connexions (§10).
    Subscribe(SmallVec<4, SharedByte>),
    Unsubscribe(SmallVec<4, SharedByte>),
    PSubscribe(SmallVec<4, SharedByte>),
    PUnsubscribe(SmallVec<4, SharedByte>),
    Publish { channel: SharedByte, message: SharedByte },
    Pubsub(radixox_lib::cmd::PubsubCmd),
    /// Réplication (DURABILITY_DESIGN.md §10) : état du serveur ; les
    /// octets reçus sont recopiés (la frame est rendue à l'anneau avant).
    Replicate { host: String, port: u16, auth: Option<Vec<u8>> },
    ReplicateStop { host: String, port: u16 },
    ReplicaOfNoOne,
    RxHello { replid: Vec<u8>, epoch: u64, now: u64, maxmemory: Option<u64>, prev: Option<(Vec<u8>, u64)> },
    RxLoadBegin { seq: u64, offset: u64 },
    RxLoadData(Vec<u8>),
    RxLoadEnd(u64),
    RxBlock(Vec<u8>),
    RxTick(u64),
    Wait { replicas: u64, timeout_ms: u64 },
    /// Commande bloquante pas servie : inscrite pendant la fenêtre, la connexion se
    /// parque à la fin de la frame si personne ne l'a servie entre-temps.
    Block(block::Block),
    /// Déjà inscrite (fenêtre) : parquer si toujours en attente.
    Blocked,
    /// SHUTDOWN : la boucle sauve (selon `save`) puis sort ; en cas d'échec sans
    /// `force`, la connexion reçoit l'erreur et le serveur continue.
    Shutdown { save: Option<bool>, force: bool },
}

/// Limites de sortie des abonnés Pub/Sub (`client-output-buffer-limit pubsub`
/// de Redis) : au-delà de la limite dure, ou de la souple pendant 60 s, la
/// connexion est fermée (§10).
/// Sous `maxmemory`, en deçà de la limite de tant, le registre fait rendre la mémoire
/// libre encore résidente à chaque tour.
const STRICT_MARGIN: usize = 2 << 20;
const PUBSUB_HARD: usize = 32 << 20;
const PUBSUB_SOFT: usize = 8 << 20;
const PUBSUB_SOFT_FOR: Duration = Duration::from_secs(60);
/// Abonné en retard au-delà de tant d'octets en attente : il reçoit une référence aux
/// trames suivantes au lieu d'une copie.
const LAG_SHARE: usize = 64 << 10;

fn bulk(out: &mut Vec<u8>, b: &[u8]) {
    radixox_lib::shared_frame::encode_bulk(out, b);
}

/// `[kind, channel, count]` (réponses de SUBSCRIBE / UNSUBSCRIBE).
/// Ajoute `msg` à l'`out` de chaque abonné vivant de `list` ; rend le nombre atteint. Les
/// abonnés au-delà de leurs limites de sortie sont notés dans `over` (fermés après le
/// parcours : aucun retrait pendant qu'on lit la liste).
fn deliver(
    outs: &mut Slots<ConnOut>,
    dirty: &mut Vec<Slot>,
    now: Instant,
    list: &[u64],
    msg: &[u8],
    hard: usize,
    over: &mut Window<Slot>,
) -> usize {
    // Trame construite une fois, chaque abonné en tient un clone dans sa file de segments
    // (RUNTIME_ARCH.md §6.2 quinquies) : un abonné en retard ne tient que des références.
    // À l'envoi, les petites sont recopiées d'un bloc (`flatten_head`), les grosses
    // partent par iovec.
    let mut frame: Option<SharedByte> = None;
    let mut sent = 0;
    for &e in list {
        let (slot, epoch) = ((e >> 32) as Slot, e as u32);
        let o = &mut outs[slot as usize];
        if o.epoch != epoch || !matches!(o.mode, Mode::Normal | Mode::Closing) {
            continue;
        }
        if msg.len() < COPY_MAX && o.pending_out() < LAG_SHARE {
            // petite trame, abonné qui suit : copie dans `out`, part d'un bloc
            o.out.extend_from_slice(msg);
        } else {
            // grosse trame (iovec) ou abonné en retard : une référence à la trame,
            // construite au premier qui en a besoin
            o.push_seg(Seg::Shared(frame.get_or_insert_with(|| SharedByte::from_slice(msg)).clone()));
        }
        sent += 1;
        // limites de l'abonné : tout ce qu'il tient, partagé ou pas
        let pending = o.pending_out();
        if pending > hard {
            over.push(slot);
        } else if pending > PUBSUB_SOFT {
            let since = *o.over_soft.get_or_insert(now);
            if now.saturating_duration_since(since) > PUBSUB_SOFT_FOR {
                over.push(slot);
            }
        } else {
            o.over_soft = None;
        }
        if !o.dirty {
            o.dirty = true;
            dirty.push(slot);
        }
    }
    sent
}

/// Genre d'un abonnement, octet de la clé `ByConn` (`slot · genre · nom`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum SubKind {
    Channel = b'c',
    Pattern = b'p',
}

impl SubKind {
    fn reply(self, sub: bool) -> &'static [u8] {
        match (self, sub) {
            (SubKind::Channel, true) => b"subscribe",
            (SubKind::Channel, false) => b"unsubscribe",
            (SubKind::Pattern, true) => b"psubscribe",
            (SubKind::Pattern, false) => b"punsubscribe",
        }
    }
}

/// Entrée d'une liste d'abonnés : (slot, époque de l'abonnement).
#[inline]
fn sub_entry(slot: Slot, epoch: u32) -> u64 {
    (slot as u64) << 32 | epoch as u64
}

/// Clé `ByConn` : slot (BE, pour que le préfixe d'une connexion soit contigu), genre, nom.
fn by_conn_key(slot: Slot, kind: SubKind, name: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(5 + name.len());
    k.extend_from_slice(&slot.to_be_bytes());
    k.push(kind as u8);
    k.extend_from_slice(name);
    k
}

fn encode_sub_reply(out: &mut Vec<u8>, kind: &[u8], channel: Option<&[u8]>, count: usize) {
    radixox_lib::shared_frame::encode_array_len(out, 3);
    bulk(out, kind);
    match channel {
        Some(ch) => bulk(out, ch),
        None => out.extend_from_slice(b"$-1\r\n"),
    }
    out.push(b':');
    out.extend_from_slice(count.to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// Job qui répond à une connexion parquée (RUNTIME_ARCH.md §7, §8).
enum ConnJob {
    Keys(KeysJob),
    Unlink(UnlinkJob),
    /// LRANGE / ZRANGE géants, par tranches.
    Range(Box<RangeJob>),
}

impl ConnJob {
    /// Réponse écrite tranche par tranche dans la sortie (sous `maxmemory`).
    fn is_stream(&self) -> bool {
        match self {
            ConnJob::Keys(k) => k.is_stream(),
            ConnJob::Range(r) => r.is_stream(),
            ConnJob::Unlink(_) => false,
        }
    }

    fn started(&self) -> bool {
        match self {
            ConnJob::Keys(k) => k.started(),
            ConnJob::Range(r) => r.started(),
            ConnJob::Unlink(_) => false,
        }
    }

    fn step_stream(&mut self, art: &mut OxidArt, out: &mut Vec<u8>, max: usize, budget: usize) -> Step {
        match self {
            ConnJob::Keys(k) => k.step_stream(art, out, max, budget),
            ConnJob::Range(r) => r.step_stream(art, out, max),
            ConnJob::Unlink(_) => unreachable!(),
        }
    }

    fn step(&mut self, art: &mut OxidArt, budget: usize) -> Step {
        match self {
            ConnJob::Keys(job) => job.step(art, budget),
            ConnJob::Unlink(job) => job.step(art, budget),
            ConnJob::Range(job) => job.step(art, crate::exec::jobs::RANGE_BUDGET.max(budget)),
        }
    }

    fn respond(&mut self, out: &mut Vec<u8>) {
        match self {
            ConnJob::Keys(job) => out.extend_from_slice(job.response()),
            ConnJob::Unlink(job) => extend_encode(out, &Frame::Integer(job.count() as i64)),
            ConnJob::Range(job) => out.extend_from_slice(job.response()),
        }
    }
}

/// Après cette commande, plus rien de sa connexion dans la fenêtre : barrière
/// (§2.1) ou commande qui peut parquer la connexion.
fn stops_window(cmd: &Cmd<'_>) -> bool {
    cmd.is_barrier()
        || matches!(
            cmd,
            Cmd::Keys(_)
                | Cmd::Unlink(_)
                | Cmd::BgSave
                | Cmd::BgSaveReserve(_)
                | Cmd::BgRewriteAof
                | Cmd::Save
                | Cmd::Publish { .. }
                | Cmd::Pubsub(_)
                | Cmd::Replicate(_)
                | Cmd::ReplicaOf(_)
                | Cmd::RxHello(_)
                | Cmd::RxLoad(_)
                | Cmd::RxBlock(_)
                | Cmd::RxTick(_)
                | Cmd::Wait { .. }
                | Cmd::BPop { .. }
                | Cmd::BLMove { .. }
                | Cmd::BZPop { .. }
                | Cmd::Shutdown { .. }
                // réponse écrite par le cœur après la fenêtre (`finish_frame`) : les frames
                // suivantes de la connexion attendent la fenêtre d'après, sinon elles
                // répondraient avant
                | Cmd::Info
                | Cmd::LastSave
                | Cmd::Config(_)
        )
}

/// Clé qu'une commande peut créer ou remplir, et qu'un client bloqué peut attendre
/// (§14.3) : seulement regardée quand le registre n'est pas vide.
fn produced_key<'a>(cmd: &Cmd<'a>) -> Option<&'a [u8]> {
    match *cmd {
        Cmd::LPush { key, exists: false, .. } | Cmd::ZAdd { key, .. } | Cmd::ZIncrBy { key, .. } => Some(key),
        Cmd::LMove { dst, .. } | Cmd::BLMove { dst, .. } | Cmd::Rename { dst, .. } => Some(dst),
        Cmd::ZSetOp { dest: Some(dest), .. } => Some(dest),
        _ => None,
    }
}

/// Tampons des connexions, au dernier relevé (`INFO`, RUNTIME_ARCH.md §6.2 bis).
#[derive(Default, Clone, Copy)]
struct OutStats {
    /// Sortie en attente, toutes connexions ; la plus grosse.
    total: usize,
    max: usize,
    /// Entrée recopiée (`rx`), toutes connexions.
    input: usize,
    /// Connexions qui avaient encore de la sortie pendant un dépassement du budget.
    paused: usize,
    /// Clients fermés pour sortie au-delà de `client_output_limit`, depuis le démarrage.
    limit_closed: u64,
    /// Relevés en dépassement du budget, depuis le démarrage.
    over_checks: u64,
    /// Réceptions suspendues par le budget d'entrée, depuis le démarrage.
    throttle_events: u64,
    /// Frames coupées relancées seules pour finir (`input_progress`).
    input_let_through: u64,
    /// Connexions fermées (`-OOM`) pour frames coupées au-delà du budget d'entrée.
    input_evicted: u64,
    /// Connexions fermées : réserve de sortie tenue sans progrès pendant que d'autres
    /// attendaient.
    out_stalled_closed: u64,
    /// Connexions dont les tampons ont été rendus au repos, depuis le démarrage.
    idle_releases: u64,
}

pub struct Core {
    pub art: OxidArt,
    cfg: Config,
    ins: Slots<ConnIn>,
    outs: Slots<ConnOut>,
    /// Slots déjà servis puis fermés, sous `fresh` (LIFO : le plus récent d'abord).
    free: Vec<Slot>,
    /// Premier slot jamais servi depuis le dernier rétrécissement : sous lui, chaque slot est
    /// ouvert ou dans `free` ; à partir de lui, tous sont libres (initialisés ou non).
    fresh: Slot,
    /// Dernière époque attribuée, toutes connexions : une case réinitialisée après un
    /// rétrécissement ne peut pas reprendre une époque encore inscrite quelque part.
    epoch_seq: u32,
    bufs: BufPool,
    ops: Vec<Op>,
    /// Connexions avec des frames en attente.
    ready: Vec<Slot>,
    dirty: Vec<Slot>,
    closing: Vec<Slot>,
    /// Sortie en attente de toutes les connexions au-delà de `output_budget`, au dernier
    /// relevé (`out_check`) : celles qui en ont encore ne sont plus tirées.
    out_over: bool,
    /// Dernier recalcul de `out_over` hors du relevé ([`Self::out_over_refresh`]).
    out_over_at: Instant,
    /// Écritures refusées en `-OOM` (`maxmemory`), depuis le démarrage.
    oom_rejected: u64,
    /// Clés évincées (`evicted_keys`), depuis le démarrage.
    evicted_keys: u64,
    /// Crédit de la table de réemploi en vigueur (`Core::recycle_credit`).
    credit: u64,
    /// Écritures qui ont attendu la place sous `maxmemory` : nombre, somme et pire (µs).
    mem_waits: (u64, u64, u64),
    /// Une tranche d'éviction de fond est programmée.
    maxmem_armed: bool,
    mem_wait_armed: bool,
    out_stats: OutStats,
    /// Total de `rx` compté par écart (`account_rx`), resynchronisé par `out_check`.
    rx_total: usize,
    /// Part de `rx_total` tenue par des connexions qui attendent le serveur (parquées,
    /// frames complètes en tête) : `ConnIn::rx_held`.
    rx_held: usize,
    /// Connexions dont la réception est suspendue par le budget d'entrée (slot, époque).
    throttled: Vec<(Slot, u32)>,
    /// Connexions refusées par `maxmemory` au-delà de `min_clients`, depuis le démarrage.
    accept_oom_rejected: u64,
    /// Connexions acceptées sous `min_clients` qui attendent leur place (file circulaire,
    /// fd et arrivée), `accept_wait`.
    pending: [(i32, Instant); ACCEPT_PENDING_MAX],
    pending_head: usize,
    pending_len: usize,
    /// Connexions installées après avoir attendu leur place, depuis le démarrage.
    accept_waited: u64,
    /// Save en cours : tas et registre à son début, et leurs pics depuis (mesure du COW).
    save_mem: Option<SaveMem>,
    /// Pics (au-dessus du début) de la dernière save terminée : tas, registre.
    last_save_mem: (u64, u64),
    /// Un accept est en vol (sa fin pas encore reçue) ; `accept_multi` : en multishot.
    accept_live: bool,
    accept_multi: bool,
    /// Accept arrêté tant que des connexions attendent leur place (`ACCEPT_PAUSE_AT`).
    accept_paused: bool,
    /// Somme des réserves de sortie (`ConnOut::out_res`) : jamais au-delà du budget de
    /// sortie sous `maxmemory`.
    out_reserved: u64,
    /// Tirages refusés faute de réserve de sortie libre, depuis le démarrage.
    out_res_waits: core::cell::Cell<u64>,
    /// Une grosse réponse attend cette place : les nouvelles réserves la laissent libre, sinon
    /// un flot de petites réponses la ferait attendre sans fin.
    out_big_wait: core::cell::Cell<u64>,
    /// `out_res_waits` au dernier relevé.
    out_waits_seen: u64,
    /// Tampons alignés des écritures `O_DIRECT` en vol, comptés dans `used_memory`.
    file_cache: u64,
    /// Lectures en flux arrêtées par le plafond de sortie ou faute de réserve.
    stream_wait: Vec<(Slot, u32, ConnJob)>,
    /// Recv arrêtés faute de tampon, réarmés quand un tampon revient.
    starved: Vec<Slot>,
    jobs: alloc::collections::VecDeque<FlushJob>,
    /// Jobs des connexions parquées, avec l'époque de leur parquage.
    conn_jobs: alloc::collections::VecDeque<(Slot, u32, ConnJob)>,
    turn: u64,
    /// Commandes exécutées depuis le démarrage (`total_commands_processed`).
    cmds_total: u64,
    /// Horloge monotone du tour (`set_now`) ; le TTL suit l'horloge murale
    /// d'oxidart (`art.tick`).
    now: Instant,
    timers: BinaryHeap<Reverse<(Instant, Timer)>>,
    /// Échéances de clients en attente (`Block`, `Wait`) dans `timers`, dont celles
    /// d'attentes déjà finies ([`Self::push_wait_timer`]).
    wait_timers: usize,
    sweep_pos: usize,
    bgsave: Option<BgSave>,
    /// BGSAVE abandonnés (réplica qui recharge un dump) dont une opération de
    /// fichier est en vol : gardés jusqu'à son CQE ; numéro du dernier lancé.
    bgsave_dead: Vec<BgSave>,
    bgsave_seq: u32,
    /// Motifs de PSUBSCRIBE distincts (`PUBSUB NUMPAT`).
    numpat: usize,
    /// Part du thread accordée au BGSAVE sous charge.
    save_share: f64,
    /// Dernière réception, toutes connexions : sans réception depuis 1 ms, le
    /// BGSAVE n'est plus plafonné (le thread est libre).
    last_rx: Instant,
    gc: Gc,
    /// Saves automatiques, dernière save, écritures depuis.
    persist: Persistence,
    /// Flux de commandes, si `cfg.journal` ou l'AOF.
    journal: Option<Stream>,
    /// Écriture du flux dans l'AOF.
    aof: Option<AofWriter>,
    /// Écrivains remplacés (réplica qui recharge un dump) dont une opération
    /// est encore en vol : gardés jusqu'à son CQE.
    aof_old: Vec<AofWriter>,
    /// Dernière génération d'écrivain attribuée.
    aof_gen: u32,
    /// Écrivains parqués faute de place dans le flux (§7.6).
    aof_waiting: Vec<Slot>,
    /// Connexions qui ont des réponses retenues jusqu'au fsync (§7.5).
    held: Vec<Slot>,
    /// Identifiant de l'histoire servie aux réplicas : nouveau à chaque
    /// démarrage et à chaque promotion (DURABILITY_DESIGN.md §10.3).
    replid: ReplId,
    /// Position où reprend le flux s'il est créé plus tard (première cible,
    /// après une promotion : la suite de l'histoire suivie).
    resume: Cursor,
    /// Source de réplication : cibles et backlog (créée au premier REPLICATE).
    src: Option<repl::Source>,
    /// Mode suivi : ce serveur est un réplica (§10.1).
    follow: Option<repl::Follow>,
    /// Connexion de la source qui nous pousse (slot, époque).
    upstream: Option<repl::Upstream>,
    /// Synchronisation complète en cours de réception ou de chargement.
    loading: Option<repl::LoadIn>,
    /// Numéro de la dernière synchronisation reçue.
    sync_seq: u32,
    /// `Timer::ReplFeed` posé.
    repl_feed_armed: bool,
    /// Époque de la réplication, augmentée à chaque promotion : une source plus ancienne
    /// est refusée (§17.3).
    epoch: repl::Epoch,
    /// Promu : l'histoire que la nôtre prolonge, commune jusqu'à ce `seq`.
    prev: Option<repl::Prev>,
    /// Connexions en `WAIT`.
    waiters: Vec<repl::Waiter>,
    /// Commandes bloquantes en attente, par clé (§14.3).
    blocked: block::Blocked,
    /// SHUTDOWN reçu : (connexion, époque, save demandée, force), traité par la boucle.
    shutdown: Option<(Slot, u32, Option<bool>, bool)>,
    /// Suites de fichiers en cours, dans l'ordre de leur demande (§8.6).
    fs_jobs: Vec<FsJob>,
    fs_seq: u32,
}

/// Un envoi au plus, sous `maxmemory` : avec `MSG_WAITALL`, le CQE n'arrive qu'à la fin. En un
/// seul envoi, un client qui lit une grosse réponse paraîtrait bloqué (`out_stalled_check`), et
/// les valeurs déjà parties resteraient tenues.
const SEND_MAX_MAXMEM: u64 = 256 << 10;

impl Core {
    pub fn new(cfg: Config, art: OxidArt) -> Self {
        crate::exec::jobs::set_keys_limit(cfg.client_output_limit);
        crate::exec::set_strict(cfg.maxmemory > 0);
        crate::exec::slices::set_limits(cfg.maxmemory, cfg.output_budget, cfg.client_output_limit);
        radixox_lib::pages::set_cap(cfg.maxmemory);
        radixox_lib::pool::set_recycle_budget(cfg.maxmemory);
        let n = cfg.max_conn as usize;
        let now = Instant::now();
        let mut timers = BinaryHeap::new();
        timers.push(Reverse((now + EVICT_EVERY, Timer::Evict)));
        timers.push(Reverse((now + MEM_RELEASE_EVERY, Timer::MemRelease)));
        timers.push(Reverse((now + GC_CHECK_EVERY, Timer::Gc)));
        if cfg.idle_timeout.is_some() {
            timers.push(Reverse((now + SWEEP_EVERY, Timer::Sweep)));
        }
        if !cfg.save_rules.is_empty() {
            timers.push(Reverse((now + AUTOSAVE_EVERY, Timer::AutoSave)));
        }
        Self {
            art,
            ins: Slots::new(n, ConnIn::default),
            outs: Slots::new(n, ConnOut::free),
            free: Vec::new(),
            fresh: 0,
            epoch_seq: 0,
            bufs: BufPool::new(cfg.bufs, cfg.buf_size),
            ops: vec![if Self::accept_waits(&cfg) { Op::AcceptOne } else { Op::AcceptMulti }],
            ready: Vec::new(),
            dirty: Vec::new(),
            closing: Vec::new(),
            out_over: false,
            out_over_at: now,
            oom_rejected: 0,
            evicted_keys: 0,
            credit: radixox_lib::pool::recycle_credit_bounds().0,
            mem_waits: (0, 0, 0),
            maxmem_armed: false,
            mem_wait_armed: false,
            out_stats: OutStats::default(),
            rx_total: 0,
            rx_held: 0,
            throttled: Vec::new(),
            accept_oom_rejected: 0,
            pending: [(-1, now); ACCEPT_PENDING_MAX],
            pending_head: 0,
            pending_len: 0,
            accept_waited: 0,
            save_mem: None,
            last_save_mem: (0, 0),
            accept_live: true,
            accept_multi: !Self::accept_waits(&cfg),
            accept_paused: false,
            out_reserved: 0,
            out_res_waits: core::cell::Cell::new(0),
            out_big_wait: core::cell::Cell::new(0),
            out_waits_seen: 0,
            stream_wait: Vec::new(),
            file_cache: 0,
            starved: Vec::new(),
            jobs: Default::default(),
            conn_jobs: Default::default(),
            turn: 0,
            cmds_total: 0,
            now,
            timers,
            wait_timers: 0,
            sweep_pos: 0,
            bgsave: None,
            bgsave_dead: Vec::new(),
            bgsave_seq: 0,
            numpat: 0,
            save_share: cpu_share(),
            last_rx: now,
            gc: Gc::from_env(),
            persist: Persistence::new(cfg.save_rules.clone(), cfg.stop_writes_on_bgsave_error, now),
            journal: cfg.journal.then(Stream::default),
            aof: None,
            aof_old: Vec::new(),
            aof_gen: 0,
            aof_waiting: Vec::new(),
            held: Vec::new(),
            replid: new_replid(),
            resume: Cursor::default(),
            src: None,
            follow: None,
            upstream: None,
            loading: None,
            sync_seq: 0,
            repl_feed_armed: false,
            epoch: repl::Epoch::default(),
            prev: None,
            waiters: Vec::new(),
            blocked: block::Blocked::default(),
            shutdown: None,
            fs_jobs: Vec::new(),
            fs_seq: 0,
            cfg,
        }
    }

    // ── Temps ────────────────────────────────────────────────────────────

    /// Horloge monotone du tour.
    pub fn set_now(&mut self, now: Instant) {
        self.now = now;
    }

    /// Horloge murale du TTL, une fois par tour ; avec le flux, jamais en
    /// arrière du dernier `now` écrit (DURABILITY_DESIGN.md §4).
    pub fn tick(&mut self) {
        // Réplica : l'horloge est celle des blocs reçus (§10.1).
        if self.follow.is_some() {
            return;
        }
        self.set_wall(crate::tsc::wall_ms());
    }

    /// Pose l'horloge murale du TTL (millisecondes), rendue monotone avec le flux.
    pub fn set_wall(&mut self, ms: u64) {
        if self.follow.is_some() {
            return;
        }
        let ms = self.journal.as_mut().map_or(ms, |j| j.observe_now(ms));
        self.art.set_now(ms);
    }

    /// Fin de tour : le bloc en cours du flux est fermé (après le travail au
    /// repos, avant le `tick` suivant, §4).
    pub fn end_turn(&mut self) {
        if let Some(j) = &mut self.journal {
            j.end_turn();
        }
        self.aof_pump();
        self.repl_absorb();
        self.repl_pump();
        // `maxmemory` strict : le registre approche la limite, la mémoire libre encore
        // résidente (pages vides du pool, suites sales du tas) est rendue sans attendre
        // son délai (MEMORY_ARCH.md §10.6)
        // plafond : la limite moins la mémoire noyau des connexions (hors registre)
        if self.cfg.maxmemory > 0 {
            radixox_lib::pages::set_cap(self.cfg.maxmemory.saturating_sub(self.conn_reserve_held()).max(1));
        }
        self.track_save_mem();
        if self.cfg.maxmemory > 0 && radixox_lib::pages::over_cap(STRICT_MARGIN) {
            radixox_lib::large::release_now();
            radixox_lib::pool::release_for(radixox_lib::pages::over_cap_by(STRICT_MARGIN));
        }
    }

    /// Flux de commandes (blocs fermés), si `cfg.journal`.
    pub fn journal_mut(&mut self) -> Option<&mut Stream> {
        self.journal.as_mut()
    }

    /// Active l'AOF : le flux reprend à `stream` (après la reprise des
    /// fichiers), ses blocs sont écrits par `w`.
    pub fn set_aof(&mut self, stream: Stream, w: AofWriter) {
        self.journal = Some(stream);
        let first = self.aof.is_none() && self.aof_old.is_empty();
        let follow = w.manifest.follow;
        self.replace_aof(w);
        if first {
            self.timers.push(Reverse((self.now + self.aof_every(), Timer::Aof)));
        }
        if let Some(replid) = follow {
            self.resume_follow(replid);
        }
    }

    /// Nouvel écrivain (nouvelle génération) ; l'ancien est gardé tant qu'une
    /// de ses opérations est en vol.
    fn replace_aof(&mut self, mut w: AofWriter) {
        self.aof_gen += 1;
        w.generation = self.aof_gen;
        w.cycle_min = self.cfg.aof_cycle_min;
        w.sync_bytes = self.cfg.aof_sync_bytes;
        if let Some(old) = self.aof.replace(w)
            && old.busy()
        {
            self.aof_old.push(old);
        }
    }

    /// Période du timer de l'AOF : la seconde d'`everysec` (et des essais
    /// après erreur, de la réécriture automatique), ou le délai maximal d'un
    /// cycle `continuous`.
    fn aof_every(&self) -> Duration {
        match self.aof.as_ref().map(|w| w.fsync) {
            Some(crate::exec::aof::Fsync::Continuous) => self.cfg.aof_cycle,
            _ => AOF_EVERY,
        }
    }

    pub fn aof(&self) -> Option<&AofWriter> {
        self.aof.as_ref()
    }

    /// Octets du flux pas encore écrits dans l'AOF.
    pub fn aof_pending(&self) -> u64 {
        match (&self.aof, &self.journal) {
            (Some(w), Some(j)) => w.pending(j),
            _ => 0,
        }
    }

    /// Octets de l'écriture de l'AOF en vol (`Op::JournalWrite`) de l'écrivain `writer`.
    pub fn pending_journal_write(&self, writer: u32) -> &[u8] {
        self.aof.iter().chain(&self.aof_old).find(|w| w.generation == writer).map_or(&[], |w| w.writing())
    }

    /// Arrêt : tout le flux sur disque, fsync compris, d'une traite.
    pub fn flush_journal_sync(&mut self) -> crate::Result<()> {
        match (&mut self.aof, &mut self.journal) {
            (Some(w), Some(j)) => w.flush_sync(j),
            _ => Ok(()),
        }
    }

    /// Soumet les opérations dues de l'AOF : écriture des blocs fermés,
    /// fsync (`everysec`, rotation).
    fn aof_pump(&mut self) {
        let (Some(w), Some(j)) = (&mut self.aof, &mut self.journal) else { return };
        let writer = w.generation;
        while let Some(op) = w.next_op(j, self.now) {
            self.ops.push(match op {
                AofOp::Write { fd, off, link } => Op::JournalWrite { fd, off, writer, link },
                AofOp::Sync { fd } => Op::JournalSync { fd, writer },
            });
        }
        let task = w.next_fs(self.now);
        let trash = w.take_trash();
        if let Some(task) = task {
            self.fs_push(Lane::Aof, FsOwner::Aof(writer), task);
        }
        self.fs_trash(trash);
    }

    // ── Suites de fichiers hors de la boucle (DURABILITY_DESIGN.md §8.6) ─

    fn fs_push(&mut self, lane: Lane, owner: FsOwner, task: FsTask) {
        self.fs_seq = self.fs_seq.wrapping_add(1);
        self.fs_jobs.push(FsJob { id: self.fs_seq, lane, owner, task, in_flight: false });
        self.fs_kick();
    }

    /// Suppressions (une suite, file `Trash`).
    fn fs_trash(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let mut t = FsTask::new();
        for p in &paths {
            t.unlink(p, true);
        }
        self.fs_push(Lane::Trash, FsOwner::Trash, t);
    }

    /// Soumet l'étape courante de la première suite de chaque file qui n'a
    /// rien en vol.
    fn fs_kick(&mut self) {
        for lane in [Lane::Aof, Lane::Save, Lane::Trash, Lane::Sync] {
            let Some(job) = self.fs_jobs.iter_mut().find(|j| j.lane == lane) else { continue };
            if !job.in_flight && job.task.step().is_some() {
                job.in_flight = true;
                self.ops.push(Op::Fs { id: job.id });
            }
        }
    }

    /// Étape à exécuter pour `Op::Fs { id }` (pointeurs valides jusqu'au CQE).
    pub fn fs_step(&self, id: u32) -> Option<StepRef<'_>> {
        self.fs_jobs.iter().find(|j| j.id == id).and_then(|j| j.task.step())
    }

    /// Des suites de fichiers sont en cours : l'arrêt les attend.
    pub fn fs_pending(&self) -> bool {
        !self.fs_jobs.is_empty()
    }

    /// Une écriture ou un fsync du segment de l'AOF est en vol : l'arrêt les attend aussi.
    pub fn aof_op_in_flight(&self) -> bool {
        self.aof.as_ref().is_some_and(|w| w.op_in_flight())
    }

    /// Des suites de la file `Aof` sont en cours (segments, manifeste).
    fn aof_files_busy(&self) -> bool {
        self.fs_jobs.iter().any(|j| j.lane == Lane::Aof)
    }

    fn on_fs(&mut self, id: u32, res: i32) {
        let Some(i) = self.fs_jobs.iter().position(|j| j.id == id) else {
            debug_assert!(false, "CQE d'une suite de fichiers inconnue");
            return;
        };
        let job = &mut self.fs_jobs[i];
        job.in_flight = false;
        job.task.done(res);
        if !job.task.finished() {
            self.fs_kick();
            return;
        }
        let job = self.fs_jobs.remove(i);
        match job.owner {
            FsOwner::Aof(writer) => {
                if let Some(w) = self.aof.as_mut().filter(|w| w.generation == writer) {
                    w.fs_done(job.task, self.now);
                } else if let Some(k) = self.aof_old.iter().position(|w| w.generation == writer) {
                    // Écrivain remplacé : sa suite est finie, il peut partir.
                    self.aof_old[k].fs_done(job.task, self.now);
                    if !self.aof_old[k].busy() {
                        self.aof_old.swap_remove(k);
                    }
                }
                self.aof_pump();
                self.aof_unpark();
            }
            FsOwner::Save(save) => self.on_save_fs(save, job.task),
            FsOwner::Sync(id) => self.sync_fs_done(id, job.task),
            FsOwner::Trash => {
                if let Some(e) = job.task.error() {
                    radixox_lib::rx_eprintln!("[aof] suppression d'un ancien fichier : {e}");
                }
            }
        }
        self.fs_kick();
    }

    /// Le durable a avancé : les connexions dont une réponse retenue est
    /// maintenant couverte redeviennent sales (§7.5).
    fn release_held(&mut self) {
        let Some(upto) = self.aof.as_ref().and_then(|w| w.release_upto()) else { return };
        let (outs, dirty) = (&mut self.outs, &mut self.dirty);
        self.held.retain(|&slot| {
            let o = &mut outs[slot as usize];
            // Marques croissantes : les couvertes sont en tête.
            let before = o.holds.len();
            while o.holds.front().is_some_and(|&(_, m)| m <= upto) {
                o.holds.pop_front();
            }
            if o.holds.len() < before && !o.dirty {
                o.dirty = true;
                dirty.push(slot);
            }
            !o.holds.is_empty()
        });
    }

    /// Le retard du flux est repassé sous la moitié du plafond, et les correctifs de la
    /// save sous la moitié d'un tampon : les écrivains parqués reprennent (§7.6).
    fn aof_unpark(&mut self) {
        if self.aof_waiting.is_empty() {
            return;
        }
        if let (Some(w), Some(j)) = (&self.aof, &self.journal)
            && (w.pending(j) > self.cfg.aof_max_pending / 2 || w.late(self.now))
        {
            return;
        }
        if self.bgsave.as_ref().is_some_and(|b| !b.cow_low(&self.art)) {
            return;
        }
        if let Some(bg) = self.bgsave.as_mut() {
            bg.unparked();
        }
        for slot in core::mem::take(&mut self.aof_waiting) {
            let s = slot as usize;
            let o = &mut self.outs[s];
            if !o.aof_wait {
                continue;
            }
            o.aof_wait = false;
            if self.ins[s].has_work() && !o.ready && matches!(o.mode, Mode::Normal | Mode::Closing) {
                o.ready = true;
                self.ready.push(slot);
            }
        }
    }

    /// Les écrivains en attente du GC repassent l'admission (MEMORY_ARCH.md §10.6) : une
    /// nouvelle attente réarme le réveil, `MEM_WAIT_MAX` passé c'est `-OOM`.
    fn mem_unpark(&mut self) {
        let outs = &mut self.outs;
        let (ins, ready) = (&self.ins, &mut self.ready);
        let mut big = false;
        self.aof_waiting.retain(|&slot| {
            let s = slot as usize;
            let o = &mut outs[s];
            if !o.aof_wait || o.mem_wait_since.is_none() && !o.out_wait {
                return o.aof_wait;
            }
            o.aof_wait = false;
            big |= core::mem::take(&mut o.out_wait);
            if ins[s].has_work() && !o.ready && matches!(o.mode, Mode::Normal | Mode::Closing) {
                o.ready = true;
                ready.push(slot);
            }
            false
        });
        if !big {
            self.out_big_wait.set(0);
        }
    }

    /// Prochaine échéance : borne l'attente dans `enter` (sinon l'horloge et
    /// l'évicteur gèleraient au repos).
    pub fn next_deadline(&self) -> Option<Instant> {
        self.timers.peek().map(|Reverse((t, _))| *t)
    }

    /// Déclenche les échéances passées.
    pub fn fire_timers(&mut self) {
        while let Some(&Reverse((t, timer))) = self.timers.peek()
            && t <= self.now
        {
            self.timers.pop();
            match timer {
                Timer::Evict => {
                    // Aussi pendant une save : les nœuds touchés sont d'abord vidés dans ses
                    // correctifs (SAVE_DESIGN.md, « Save sans COW »).
                    let st = self.art.evict_step(OxidArt::EVICT_SLICE);
                    let next = if st.lap_done {
                        EVICT_EVERY
                    } else if st.hit * 4 >= st.visited {
                        EVICT_HOT
                    } else {
                        EVICT_AGAIN
                    };
                    self.timers.push(Reverse((self.now + next, Timer::Evict)));
                }
                Timer::Sweep => {
                    self.sweep_idle();
                    self.timers.push(Reverse((self.now + SWEEP_EVERY, Timer::Sweep)));
                }
                Timer::MemRelease => {
                    // pas de court-circuit : les deux rendent leur part
                    // horloge de la crate (no_std) : relue ici, une fois par minuterie
                    let t = Instant::now();
                    let more = radixox_lib::pool::release_step(t) | radixox_lib::large::release_step(t);
                    let next = if more { MEM_RELEASE_AGAIN } else { MEM_RELEASE_EVERY };
                    self.timers.push(Reverse((self.now + next, Timer::MemRelease)));
                }
                Timer::MaxMem => {
                    self.maxmem_armed = false;
                    self.maxmem_step();
                }
                Timer::MemWait => {
                    self.mem_wait_armed = false;
                    self.mem_unpark();
                    self.accept_wait();
                }
                Timer::Gc => {
                    // nouvel essai de l'éviction par blocs après une passe sans blocs
                    self.gc.evict_fruitless = false;
                    self.sample_write_rate();
                    radixox_lib::pool::recycle_sweep();
                    self.out_check();
                    self.maxmem_step();
                    self.adjust_credit();
                    self.gc_trigger();
                    self.timers.push(Reverse((self.now + GC_CHECK_EVERY, Timer::Gc)));
                }
                Timer::Aof => {
                    if let Some(w) = &mut self.aof {
                        w.tick();
                    }
                    self.aof_pump();
                    let due = self.aof.as_ref().is_some_and(|w| {
                        w.rewrite_due(self.cfg.aof_rewrite_percentage, self.cfg.aof_rewrite_min_size)
                    });
                    if due && self.bgsave.is_none() && !self.art.is_saving() && !self.sync_loading() {
                        radixox_lib::rx_eprintln!("[aof] journal au-delà du seuil de réécriture automatique : BGREWRITEAOF");
                        if let Err(e) = self.start_bgsave() {
                            radixox_lib::rx_eprintln!("[aof] échec du démarrage de la réécriture : {e}");
                        }
                    }
                    self.timers.push(Reverse((self.now + self.aof_every(), Timer::Aof)));
                }
                Timer::AutoSave => {
                    if self.bgsave.is_none()
                        && !self.art.is_saving()
                        && !self.sync_loading()
                        && let Some(rule) = self.persist.due(self.now)
                    {
                        radixox_lib::rx_eprintln!("[autosave] règle « save {} {} » atteinte : BGSAVE", rule.secs, rule.changes);
                        if let Err(e) = self.start_bgsave() {
                            radixox_lib::rx_eprintln!("[autosave] échec du démarrage : {e}");
                        }
                    }
                    self.timers.push(Reverse((self.now + AUTOSAVE_EVERY, Timer::AutoSave)));
                }
                // La fin du tour envoie la suite (`repl_pump`).
                Timer::ReplFeed => self.repl_feed_armed = false,
                Timer::Repl => {
                    self.repl_timer();
                    self.timers.push(Reverse((self.now + REPL_EVERY, Timer::Repl)));
                }
                Timer::Wait => {
                    self.wait_timers -= 1;
                    self.wait_wake();
                }
                Timer::Block(id) => {
                    self.wait_timers -= 1;
                    self.block_timeout(id);
                }
            }
        }
    }

    /// Pose l'échéance d'un client en attente. Une attente finie avant la sienne laisse son
    /// entrée dans le tas : dès que les mortes dépassent les vivantes, elles sont retirées
    /// (O(1) amorti). Sinon un worker en `BLPOP q 3600` servi 10 000 fois par seconde
    /// gardait 36 millions d'entrées.
    fn push_wait_timer(&mut self, at: Instant, timer: Timer) {
        const MIN: usize = 64;
        if self.wait_timers >= MIN + 2 * (self.blocked.len() + self.waiters.len()) {
            let (blocked, waiters) = (&self.blocked, &self.waiters);
            let mut kept = 0;
            self.timers.retain(|Reverse((_, t))| match t {
                Timer::Block(id) => {
                    let keep = blocked.contains(*id);
                    kept += keep as usize;
                    keep
                }
                Timer::Wait => false,
                _ => true,
            });
            for d in waiters.iter().filter_map(|w| w.deadline) {
                self.timers.push(Reverse((d, Timer::Wait)));
                kept += 1;
            }
            self.wait_timers = kept;
        }
        self.timers.push(Reverse((at, timer)));
        self.wait_timers += 1;
    }

    /// Ferme, par tranches, les connexions qui n'ont rien envoyé depuis
    /// `idle_timeout` (y compris une frame partielle qui n'avance plus), ni rien lu.
    /// Pas un timer par connexion : un balayage, comme le `clientsCron` de Redis.
    fn sweep_idle(&mut self) {
        let Some(limit) = self.cfg.idle_timeout else { return };
        let n = self.outs.len();
        if self.sweep_pos >= n {
            self.sweep_pos = 0;
        }
        for _ in 0..SWEEP_SLOTS.min(n) {
            let slot = self.sweep_pos as Slot;
            self.sweep_pos = (self.sweep_pos + 1) % n;
            let o = &self.outs[slot as usize];
            // Comme Redis, jamais un client qui attend le serveur : abonné, bloqué, en
            // `WAIT`, parqué, suspendu, ni un lien de réplication. La fin d'un envoi compte aussi.
            let waits = o.parked() || o.subs != 0 || o.link || self.ins[slot as usize].throttled;
            let last = o.last_active.max(o.out_progress);
            if o.mode == Mode::Normal && !waits && self.now.saturating_duration_since(last) > limit {
                self.drain(slot);
            }
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn bufs_mut(&mut self) -> &mut BufPool {
        &mut self.bufs
    }

    /// Opérations à soumettre (dans l'ordre d'émission).
    /// SHUTDOWN demandé : (save demandée, `None` = réglage du serveur ; force).
    pub fn take_shutdown(&mut self) -> Option<(Option<bool>, bool)> {
        self.shutdown.as_ref().map(|&(_, _, save, force)| (save, force))
    }

    /// SHUTDOWN qui n'a pas pu sauver : l'erreur à la connexion qui l'a demandé, le
    /// serveur continue.
    pub fn shutdown_failed(&mut self, msg: &str) {
        let Some((slot, epoch, ..)) = self.shutdown.take() else { return };
        let s = slot as usize;
        let o = &mut self.outs[s];
        if o.epoch != epoch || !matches!(o.mode, Mode::Normal | Mode::Closing) {
            return;
        }
        extend_encode(&mut o.out, &Frame::Error(format!("ERR Errors trying to SHUTDOWN. Check logs. ({msg})")));
        if !o.dirty {
            o.dirty = true;
            self.dirty.push(slot);
        }
    }

    pub fn take_ops(&mut self, into: &mut Vec<Op>) {
        into.append(&mut self.ops);
    }

    /// Octets à envoyer pour `Op::Send { slot }` (le reste, après un envoi partiel).
    pub fn pending_send(&self, slot: Slot) -> &[u8] {
        let o = &self.outs[slot as usize];
        if let Some(q) = o.q.as_deref().filter(|q| q.flight > 0) {
            // un seul iovec : la tête de la file
            debug_assert_eq!(q.iov.len(), 1);
            let v = &q.iov[0];
            // SAFETY: posé par `fill_iov` sur un segment que la file garde jusqu'au CQE.
            return unsafe { core::slice::from_raw_parts(v.base as *const u8, v.len) };
        }
        &o.sending[o.sent..]
    }

    /// `struct msghdr` de `Op::SendMsg { slot }` : intact jusqu'au CQE.
    pub fn pending_msg(&self, slot: Slot) -> *const u8 {
        let q = self.outs[slot as usize].q.as_deref().expect("sendmsg sans file");
        debug_assert!(q.flight > 0 && q.msg.iov == q.iov.as_ptr() as usize);
        &q.msg as *const MsgHdr as *const u8
    }

    /// Le send en vol de `slot` est un `SENDMSG` (tests).
    #[cfg(test)]
    pub fn send_is_msg(&self, slot: Slot) -> bool {
        self.outs[slot as usize].q.as_deref().is_some_and(|q| q.flight > 0 && q.iov.len() > 1)
    }

    /// iovecs de `Op::SendMsg { slot }` (faux noyau, bench).
    pub fn pending_iov(&self, slot: Slot) -> &[IoVec] {
        self.outs[slot as usize].q.as_deref().map_or(&[], |q| &q.iov)
    }

    /// Plus rien à faire sans nouvel événement : la boucle peut attendre.
    pub fn idle(&self) -> bool {
        self.quiet() && !self.has_background()
    }

    /// Connexions ouvertes (clients et liens de réplication) : slots pris.
    pub fn open_conns(&self) -> usize {
        self.fresh as usize - self.free.len()
    }

    /// Rien à exécuter, à envoyer ni à soumettre pour les clients ; il peut
    /// rester du travail de fond.
    pub fn quiet(&self) -> bool {
        // Une connexion sale qui attend la fin de son send n'est pas du travail :
        // le CQE réveillera la boucle.
        // De même pour une connexion prête arrêtée par son plafond de sortie, ou qui attend
        // une réserve de sortie (rendue au CQE d'un envoi, ou par le relevé).
        self.ops.is_empty()
            && self.ready.iter().all(|&s| self.waits_on_output(s) || !self.out_res_free(s))
            && self.dirty.iter().all(|&s| self.outs[s as usize].send_in_flight())
    }

    /// Du travail de fond peut avancer : job de connexion parquée, libération,
    /// tranche de BGSAVE (hors attente du disque), plafond de CPU ou non.
    pub fn has_background(&self) -> bool {
        !self.conn_jobs.is_empty()
            || self.sync_ready()
            || self.free_jobs_ready()
            || self.bgsave.as_ref().is_some_and(|b| b.wants_slice())
            || self.gc.pass.is_some()
            || self.gc.compact.is_some()
            || self.gc.compact_more.is_some()
            || self.art.zset_free_pending()
    }

    pub fn mode(&self, slot: Slot) -> Mode {
        self.outs[slot as usize].mode
    }

    pub fn epoch(&self, slot: Slot) -> u32 {
        self.outs[slot as usize].epoch
    }

    /// Cases initialisées de la table des connexions.
    #[cfg(test)]
    pub fn slot_table_len(&self) -> usize {
        self.outs.len().max(self.ins.len())
    }

    /// Connexions ouvertes.
    pub fn connections(&self) -> usize {
        self.open_conns()
    }

    // ── Complétions ──────────────────────────────────────────────────────

    pub fn complete(&mut self, c: Completion) {
        match c {
            Completion::Accept { fd, more } => {
                if !more {
                    self.accept_live = false;
                    self.accept_resume();
                }
                if fd >= 0 {
                    self.accept(fd);
                }
            }
            Completion::Recv { slot, res, bid, buf_more, more } => {
                self.on_recv(slot, res, bid, buf_more, more)
            }
            Completion::Send { slot, res } => self.on_send(slot, res),
            Completion::File { res, save, lane } => self.on_file(res, save, lane),
            Completion::JournalWrite { res, writer } | Completion::JournalSync { res, writer }
                if self.aof.as_ref().is_none_or(|w| w.generation != writer) =>
            {
                // Écrivain remplacé : son opération est finie, il peut partir.
                if let Some(i) = self.aof_old.iter().position(|w| w.generation == writer) {
                    let w = &mut self.aof_old[i];
                    match c {
                        Completion::JournalWrite { .. } => w.write_done(res, self.now),
                        _ => w.sync_done(res),
                    }
                    if !w.busy() {
                        self.aof_old.swap_remove(i);
                    }
                }
            }
            Completion::JournalWrite { res, .. } => {
                if let Some(w) = &mut self.aof {
                    w.write_done(res, self.now);
                }
                self.aof_pump();
                self.aof_unpark();
            }
            Completion::JournalSync { res, .. } => {
                if let Some(w) = &mut self.aof {
                    w.sync_done(res);
                }
                self.release_held();
                self.aof_pump();
                self.aof_unpark();
            }
            Completion::Connect { slot, res } => self.on_connect(slot, res),
            Completion::Fs { id, res } => self.on_fs(id, res),
        }
    }

    /// Octets de l'écriture en vol (`Op::FileWrite`) du BGSAVE `save`.
    pub fn pending_file_write(&self, save: u32, lane: u8) -> &[u8] {
        self.bgsave.iter().chain(&self.bgsave_dead).find(|b| b.id == save).map_or(&[], |b| b.writing(lane))
    }

    /// Un BGSAVE est en cours (DFS, vidage ou écriture du fichier).
    pub fn bgsave_running(&self) -> bool {
        self.bgsave.is_some()
    }

    /// Abandonne le BGSAVE en cours (barrière fermée, fichier temporaire
    /// supprimé) : arrêt du serveur, réplica qui recharge un dump. Son
    /// opération en vol garde son tampon et son fichier jusqu'au CQE.
    pub fn abort_bgsave(&mut self) {
        if let Some(mut bg) = self.bgsave.take() {
            // Avant `abort`, qui marque la save finie.
            let in_flight = bg.in_flight();
            bg.abort(&mut self.art);
            if in_flight {
                self.bgsave_dead.push(bg);
            }
            self.aof_unpark();
        }
    }

    fn on_file(&mut self, res: i32, save: u32, lane: u8) {
        if self.bgsave.as_ref().is_none_or(|b| b.id != save) {
            // BGSAVE abandonné : parti avec sa dernière opération en vol.
            let found = self.bgsave_dead.iter().position(|b| b.id == save);
            debug_assert!(found.is_some(), "CQE de fichier d'un BGSAVE inconnu");
            if let Some(i) = found {
                self.bgsave_dead[i].dead_done(lane);
                if !self.bgsave_dead[i].in_flight() {
                    self.bgsave_dead.swap_remove(i);
                }
            }
            return;
        }
        let bg = self.bgsave.as_mut().unwrap();
        if lane == crate::exec::bgsave::NOT_A_WRITE {
            if bg.syncing() {
                bg.sync_done(res);
            } else if bg.waiting() {
                bg.wait_done(res);
            }
        } else {
            bg.write_done(res, lane);
            if let Some(op) = bg.resume_write(lane) {
                self.push_file_op(op);
                return;
            }
        }
        self.bgsave_next();
    }

    fn push_file_op(&mut self, op: FileOp) {
        let save = self.bgsave.as_ref().expect("opération de fichier sans BGSAVE").id;
        self.ops.push(match op {
            FileOp::Write { fd, off, lane } => Op::FileWrite { fd, off, save, lane },
            FileOp::Sync { fd } => Op::FileSync { fd, save },
            FileOp::Wait { addr, val } => Op::FutexWait { addr, val, save },
        });
    }

    /// Retour d'une suite de fichiers d'un BGSAVE (création, renommage final).
    fn on_save_fs(&mut self, save: u32, task: FsTask) {
        if let Some(bg) = self.bgsave.as_mut().filter(|b| b.id == save) {
            bg.fs_done(task);
            self.bgsave_next();
        } else if let Some(i) = self.bgsave_dead.iter().position(|b| b.id == save) {
            // BGSAVE abandonné : sa suite est finie, il peut partir.
            self.bgsave_dead[i].fs_done(task);
            if !self.bgsave_dead[i].in_flight() {
                self.bgsave_dead.swap_remove(i);
            }
        }
    }

    /// Soumet l'écriture suivante du BGSAVE s'il y en a une ; termine-le.
    fn bgsave_next(&mut self) {
        if self.bgsave.is_none() {
            return;
        }
        // Tampon rendu : les correctifs en attente y passent tout de suite (pas à la tranche
        // suivante, bridée par la part de CPU), les écrivains garés repartent plus tôt.
        if self.art.save_cow_pending() {
            self.bgsave.as_mut().unwrap().take_cow(&mut self.art);
        }
        // Plusieurs écritures (`bgsave::WRITES_IN_FLIGHT`), ou un fsync, ou l'attente de la
        // fusion.
        while let Some(op) = self.bgsave.as_mut().unwrap().next_file_op() {
            self.push_file_op(op);
        }
        // Correctifs partis : les écrivains arrêtés par `cow_full` reprennent.
        self.aof_unpark();
        // Après `next_file_op` : la fusion déjà finie y demande le renommage final.
        let bg = self.bgsave.as_mut().unwrap();
        if let Some(task) = bg.take_fs() {
            let save = bg.id;
            self.fs_push(Lane::Save, FsOwner::Save(save), task);
        }
        let bg = self.bgsave.as_mut().unwrap();
        if bg.in_flight() {
            return;
        }
        if let Some(res) = bg.finished(&mut self.art) {
            if let Err(e) = &res {
                radixox_lib::rx_eprintln!("[bgsave] échec : {e}");
            }
            self.persist.last_cow_spilled = bg.cow_spilled();
            self.persist.bgsave_finished(Instant::now(), res.is_ok());
            let target = bg.target().clone();
            if let Some(w) = &mut self.aof {
                w.rewrite_done(&target, res.is_ok());
            }
            self.bgsave = None;
            self.aof_unpark();
            self.aof_pump();
            self.repl_bgsave_done(&target, res.is_ok());
        }
    }

    /// Lance un BGSAVE (commande ou règle de save automatique). Avec l'AOF,
    /// c'est une réécriture : coupure du flux à cet instant, nouvelle base
    /// (DURABILITY_DESIGN.md §8).
    fn start_bgsave(&mut self) -> Result<(), String> {
        if self.sync_loading() {
            return Err("a synchronization dump is being loaded".into());
        }
        let now = Instant::now();
        let target = match (&mut self.aof, &mut self.journal) {
            (Some(w), _) if w.rewriting() => return Err("Background append only file rewriting already in progress".into()),
            (Some(w), Some(j)) => w.begin_rewrite(j),
            // Flux sans AOF (réplication) : le dump est coupé au même point,
            // il sert aux synchronisations complètes (§10.3).
            (None, Some(j)) => {
                let cut = j.cut();
                let pos = oxidart::JournalPos { seq: cut.seq, offset: cut.offset, replid: self.replid };
                Target { pos, ..self.dump_target() }
            }
            _ => self.dump_target(),
        };
        self.persist.bgsave_started(now);
        match BgSave::start(&mut self.art, zstd_conf(), target.clone(), self.cfg.maxmemory, self.cfg.save_parallel) {
            Ok(mut bg) => {
                self.bgsave_seq += 1;
                bg.id = self.bgsave_seq;
                self.bgsave = Some(bg);
                // Création du fichier temporaire, hors de la boucle.
                self.bgsave_next();
                Ok(())
            }
            Err(e) => {
                self.persist.bgsave_finished(now, false);
                if let Some(w) = &mut self.aof {
                    w.rewrite_done(&target, false);
                }
                Err(e.to_string())
            }
        }
    }

    /// Dossier des dumps (`Config::dir`, sinon `RADIXOX_DIR`).
    fn dir(&self) -> String {
        self.cfg.dir.clone().unwrap_or_else(save_dir)
    }

    /// `dump.rxd` de ce serveur, sans flux.
    fn dump_target(&self) -> Target {
        Target { dir: self.dir(), ..Target::dump() }
    }

    /// Les règles de save automatique sont actives (save à l'arrêt, comme Redis).
    pub fn autosave_on(&self) -> bool {
        self.persist.has_rules()
    }

    /// Une tranche de BGSAVE, sous le plafond de CPU quand des clients sont
    /// actifs (SAVE_DESIGN.md, « Plafond de CPU du BGSAVE »).
    fn bgsave_slice(&mut self) {
        // Plusieurs tranches par tour jusqu'à sa part de CPU (une seule par tour
        // ne lui en donnait que ~6 % avec des tours longs : save deux fois plus
        // longue, plus de copies T0 à libérer à la fin), 250 µs au plus.
        let end = tsc::Deadline::after(Duration::from_micros(250));
        while self.bgsave_slice_due() && !end.passed() {
            self.bgsave.as_mut().unwrap().slice(&mut self.art);
            // Tampons pleins soumis tout de suite : plusieurs écritures en vol.
            while let Some(op) = self.bgsave.as_mut().unwrap().next_file_op() {
                self.push_file_op(op);
            }
            if !self.bgsave.as_ref().unwrap().wants_slice() {
                break;
            }
            // Le temps passé compte dans `work` : la part se recalcule à `now`.
            self.now = Instant::now();
        }
        self.bgsave_next();
    }

    fn accept(&mut self, fd: i32) {
        // les connexions en attente de place (`accept_wait`) ont déjà leur slot compté
        let available = self.free.len() as u32 + (self.cfg.max_conn - self.fresh);
        if available <= self.cfg.reserved + self.pending_len as u32 {
            self.ops.push(Op::Reject { fd, oom: false });
            return;
        }
        if self.cfg.maxmemory > 0 {
            let below_min = self.open_conns() + self.pending_len < self.cfg.min_clients as usize;
            let reserved = below_min && self.cfg.maxmemory_policy == crate::exec::maxmem::Policy::NoEviction;
            // Sous le minimum garanti : place gardée (sans éviction), ou faite en évinçant,
            // au besoin après le GC (la connexion attend, `accept_wait`). Au-delà, refus sous
            // pression mémoire (MEMORY_ARCH.md §10.5).
            if !reserved && (self.pending_len > 0 || !self.accept_fits(below_min)) {
                if below_min && self.pending_len < ACCEPT_PENDING_MAX {
                    let i = (self.pending_head + self.pending_len) % ACCEPT_PENDING_MAX;
                    self.pending[i] = (fd, self.now);
                    self.pending_len += 1;
                    if self.pending_len >= ACCEPT_PAUSE_AT && !self.accept_paused {
                        self.accept_paused = true;
                        if self.accept_live && self.accept_multi {
                            self.ops.push(Op::CancelAccept);
                        }
                    }
                    self.maxmem_step();
                    self.arm_mem_wait();
                } else {
                    self.accept_oom_rejected += 1;
                    self.ops.push(Op::Reject { fd, oom: true });
                }
                return;
            }
        }
        self.install(fd);
    }

    /// La place d'une connexion de plus tient sous la limite stricte (registre brut, comme
    /// l'admission des écritures, sans la marge `accept_room` qui lui est destinée) ; `evict` :
    /// une tranche d'éviction d'abord si elle manque.
    fn accept_fits(&mut self, evict: bool) -> bool {
        let Some(limit) = self.strict_limit() else { return true };
        let need = |core: &Self| {
            (radixox_lib::pages::charged() + core.file_cache + core.conn_cost() + SLOT_BYTES)
                .saturating_sub(limit + window::admission_reusable(core.recycle_credit()))
        };
        if need(self) > 0 {
            radixox_lib::pool::release_for(need(self));
        }
        if need(self) > 0 && evict && self.cfg.maxmemory_policy != crate::exec::maxmem::Policy::NoEviction {
            let journal = self.journal.as_mut().filter(|_| self.follow.is_none());
            self.evicted_keys += evict_round(&mut self.art, journal, self.cfg.maxmemory_policy, MAXMEM_SCAN, MAXMEM_KEYS).evicted as u64;
            radixox_lib::pool::release_for(need(self));
        }
        need(self) == 0
    }

    /// Connexions en attente de place : installées dans l'ordre d'arrivée dès qu'elle tient,
    /// `-OOM` après `ACCEPT_WAIT_MAX`.
    fn accept_wait(&mut self) {
        while self.pending_len > 0 {
            let (fd, since) = self.pending[self.pending_head];
            let fits = self.accept_fits(true);
            if !fits && self.now.saturating_duration_since(since) < ACCEPT_WAIT_MAX {
                self.maxmem_step();
                self.arm_mem_wait();
                return;
            }
            self.pending_head = (self.pending_head + 1) % ACCEPT_PENDING_MAX;
            self.pending_len -= 1;
            if fits {
                self.accept_waited += 1;
                self.install(fd);
            } else {
                self.accept_oom_rejected += 1;
                self.ops.push(Op::Reject { fd, oom: true });
            }
        }
        self.accept_paused = false;
        self.accept_resume();
    }

    /// Pics du tas et du registre pendant une save, relevés à chaque tour (mesure du COW,
    /// `INFO` `save_cow_*`).
    fn track_save_mem(&mut self) {
        let heap = if cfg!(not(radixox_sysalloc)) { radixox_lib::raw_alloc::heap::bytes() } else { 0 };
        let charged = radixox_lib::pages::charged();
        match (&mut self.save_mem, self.art.save_busy()) {
            (Some(m), true) => {
                m.heap_peak = m.heap_peak.max(heap);
                m.charged_peak = m.charged_peak.max(charged);
            }
            (None, true) => self.save_mem = Some(SaveMem { heap0: heap, charged0: charged, heap_peak: heap, charged_peak: charged }),
            (Some(m), false) => {
                self.last_save_mem = (m.heap_peak - m.heap0, m.charged_peak.saturating_sub(m.charged0));
                self.save_mem = None;
            }
            (None, false) => {}
        }
    }

    /// Réarme l'accept s'il est fini et pas arrêté.
    fn accept_resume(&mut self) {
        if !self.accept_live && !self.accept_paused {
            self.accept_live = true;
            self.accept_multi = !Self::accept_waits(&self.cfg);
            self.ops.push(if self.accept_multi { Op::AcceptMulti } else { Op::AcceptOne });
        }
    }

    /// Une connexion peut attendre sa place (`maxmemory` avec éviction) : accept à un coup.
    /// Le multishot vide toute la file du noyau avant qu'une annulation ne passe, au-delà
    /// de la place réservée aux connexions en attente.
    fn accept_waits(cfg: &Config) -> bool {
        cfg.maxmemory > 0 && cfg.maxmemory_policy != crate::exec::maxmem::Policy::NoEviction
    }

    pub(super) fn arm_mem_wait(&mut self) {
        if !self.mem_wait_armed {
            self.mem_wait_armed = true;
            self.timers.push(Reverse((self.now + window::MEM_WAIT_POLL, Timer::MemWait)));
        }
    }

    fn install(&mut self, fd: i32) {
        // Aucun : des liens de réplication ont pris la réserve pendant l'attente de place.
        let Some(slot) = self.take_slot() else {
            self.ops.push(Op::Reject { fd, oom: false });
            return;
        };
        self.open_slot(slot);
        let o = &mut self.outs[slot as usize];
        // Le premier recv est chaîné à l'installation (Op::Install).
        o.refs = 1;
        o.recv_armed = true;
        self.ops.push(Op::Install { slot, fd });
    }

    /// Slot libre : le dernier fermé (LIFO), sinon le premier jamais servi.
    fn take_slot(&mut self) -> Option<Slot> {
        if let Some(slot) = self.free.pop() {
            return Some(slot);
        }
        (self.fresh < self.cfg.max_conn).then(|| {
            self.fresh += 1;
            self.fresh - 1
        })
    }

    /// Nouvelle époque, jamais 0 (celle des cases libres jamais ouvertes).
    fn next_epoch(&mut self) -> u32 {
        self.epoch_seq = self.epoch_seq.wrapping_add(1).max(1);
        self.epoch_seq
    }

    /// Rend les pages de la table des connexions au-delà du plus haut slot ouvert, quand
    /// la fin libre fait au moins `SLOTS_SHRINK_MIN` octets (relevé de `out_check`). Les
    /// registres qui désignent encore un slot rendu le lisent libre (`Slots`).
    fn shrink_slots(&mut self) {
        let per = size_of::<ConnOut>() + size_of::<ConnIn>();
        let len = self.outs.len().max(self.ins.len());
        if len * per < SLOTS_SHRINK_MIN {
            return;
        }
        // Parcours de la fin libre seulement : rétrécie aussitôt si elle est longue.
        let mut hi = self.fresh as usize;
        while hi > 0 && self.outs[hi - 1].mode == Mode::Free {
            hi -= 1;
        }
        if (len - hi) * per < SLOTS_SHRINK_MIN {
            return;
        }
        self.free.retain(|&s| (s as usize) < hi);
        self.fresh = hi as Slot;
        self.outs.shrink(hi);
        self.ins.shrink(hi);
    }

    /// Slot pris par `take_slot` : état d'une connexion neuve (nouvelle
    /// époque), sans opération en vol.
    fn open_slot(&mut self, slot: Slot) {
        let epoch = self.next_epoch();
        let o = &mut self.outs[slot as usize];
        debug_assert_eq!(o.mode, Mode::Free);
        o.mode = Mode::Normal;
        o.epoch = epoch;
        o.refs = 0;
        o.recv_armed = false;
        o.recv_cancelled = false;
        o.send_cancelled = false;
        o.out.clear();
        o.out_at = 0;
        o.holds.clear();
        o.sending.clear();
        o.clear_segs();
        o.sent = 0;
        o.client = Client::new();
        o.last_active = self.now;
        o.job_pending = false;
        o.aof_wait = false;
        o.mem_wait_since = None;
        o.repl_wait = false;
        o.block_wait = None;
        o.write_mark = 0;
        o.subs = 0;
        o.over_soft = None;
        o.dirty = false;
        o.ready = false;
        o.stop_turn = u64::MAX;
        o.link = false;
        o.connecting = false;
        self.forget_rx(slot as usize);
        self.ins[slot as usize] = ConnIn::default();
    }

    fn on_recv(&mut self, slot: Slot, res: i32, bid: Option<Bid>, buf_more: bool, more: bool) {
        let s = slot as usize;
        debug_assert_ne!(self.outs[s].mode, Mode::Free, "recv sur un slot libre");
        if self.outs[s].link {
            return self.link_recv(slot, res, bid, buf_more, more);
        }
        if !more {
            let o = &mut self.outs[s];
            o.refs -= 1;
            o.recv_armed = false;
        }
        match res {
            n if n > 0 => {
                let bid = bid.expect("recv avec données sans tampon");
                let off = self.bufs.chunk(bid, n as u32, buf_more);
                self.outs[s].last_active = self.now;
                self.last_rx = self.now;
                if matches!(self.outs[s].mode, Mode::Normal | Mode::Closing) && !self.ins[s].broken {
                    self.push_span(slot, Span { bid, off, len: n as u32 });
                }
                self.try_recycle(bid);
                if !more && self.outs[s].mode == Mode::Normal && !self.ins[s].broken {
                    self.arm_recv(slot);
                }
            }
            0 => self.begin_closing(slot, false),
            e if e == -ENOBUFS => {
                // Un tampon a pu revenir entre l'échec du noyau et ce CQE (morceau
                // sans frame complète, rendu aussitôt) : sinon, on attend le prochain.
                if self.outs[s].mode == Mode::Normal && !self.ins[s].broken {
                    if !self.cfg.recv_oneshot && self.bufs.any_available() {
                        self.arm_recv(slot);
                    } else {
                        self.starved.push(slot);
                    }
                }
            }
            // Annulation demandée par une suspension (`throttle`) levée entre-temps : personne
            // d'autre ne réarmerait. Encore suspendue : `arm_recv` ne fait rien.
            e if e == -ECANCELED => {
                if self.outs[s].mode == Mode::Normal && !self.ins[s].broken {
                    self.arm_recv(slot);
                }
            }
            _ => self.drain(slot),
        }
        self.maybe_close(slot);
    }

    /// Range un morceau reçu dans la file de sa connexion, sans le lire. Un
    /// morceau contigu au précédent (même tampon, à la suite) le prolonge :
    /// une frame à cheval entre les deux n'a alors pas besoin d'être recopiée.
    fn push_span(&mut self, slot: Slot, span: Span) {
        let s = slot as usize;
        // Arrêtée par son plafond de sortie (client qui ne lit pas) : comme parquée, sinon
        // elle retiendrait les tampons partagés de l'anneau jusqu'à affamer les autres
        // connexions ; le budget d'entrée suspend ensuite sa réception (§5.3).
        let stalled = !self.outs[s].parked() && self.waits_on_output(slot);
        if stalled {
            self.spans_to_rx(slot);
        }
        let i = &mut self.ins[s];
        if self.outs[s].parked() || stalled {
            // Parquée : copié tout de suite, l'anneau n'est jamais retenu (§7).
            i.rx.extend_from_slice(self.bufs.slice(span.bid, span.off, span.len));
            i.rx_check = true;
            if i.rx.len() > self.cfg.query_limit {
                self.drain(slot);
            }
            self.account_rx(slot);
            // une connexion arrêtée reprend quand sa sortie se vide : elle doit être prête
            let o = &mut self.outs[s];
            if stalled && !o.ready && o.mode == Mode::Normal {
                o.ready = true;
                self.ready.push(slot);
            }
            return;
        }
        match i.spans.back_mut() {
            Some(last) if last.bid == span.bid && last.off + last.len == span.off => last.len += span.len,
            _ => {
                i.spans.push_back(span);
                self.bufs.retain(span.bid, 1);
            }
        }
        let o = &mut self.outs[s];
        if !o.ready {
            o.ready = true;
            self.ready.push(slot);
        }
    }

    fn arm_recv(&mut self, slot: Slot) {
        if self.ins[slot as usize].throttled {
            return; // réarmée par `out_check` quand le total d'entrée redescend
        }
        let o = &mut self.outs[slot as usize];
        o.refs += 1;
        o.recv_armed = true;
        o.recv_cancelled = false;
        self.ops.push(Op::RecvMulti { slot });
    }

    /// Reporte dans `rx_total` l'écart de taille de `rx` depuis le dernier compte. Au-delà
    /// du budget d'entrée, la connexion qui tient une frame coupée voit sa réception
    /// suspendue (recv annulé, pas réarmé : backpressure TCP), quelle que soit sa taille ;
    /// une connexion qui n'envoie que des frames complètes ne tient rien et n'est jamais
    /// touchée. Au-delà de 1,5 × le budget, celle qui tient une frame coupée est fermée
    /// (`-OOM`) sur-le-champ : chaque connexion peut apporter un morceau de l'anneau avant
    /// d'être suspendue, sans cette borne le total suivrait le nombre de connexions.
    /// Avant le 2026-12-17, seules les connexions à ≥ 64 Kio étaient suspendues : 2 000
    /// connexions à 60 Ko de frame coupée tenaient 120 Mo sous un budget de 4,8 Mo.
    /// Reprise et fermetures au relevé (`input_progress`) (RUNTIME_ARCH.md §5.3).
    ///
    /// Les frames coupées et ce que tiennent les connexions qui attendent le serveur
    /// (parquées, frames complètes en tête : `rx_held`) ont chacun leur seuil. Comptés
    /// ensemble, quatre clients bloqués dans `BLPOP` qui continuaient d'envoyer, ou des
    /// écrivains arrêtés par une save, dépassaient le budget à eux seuls, et c'étaient les
    /// autres clients qui étaient fermés (`-OOM`), à la première frame à cheval sur deux
    /// tampons de réception, fût-ce un `PING`.
    fn account_rx(&mut self, slot: Slot) {
        let s = slot as usize;
        let n = self.count_rx(s);
        let group = if self.ins[s].rx_held { self.rx_total } else { self.rx_total - self.rx_held };
        if group <= self.input_soft() || n == 0 {
            return;
        }
        // relancée pour finir sa frame : pas suspendue, mais ses en-têtes peuvent annoncer
        // une grosse frame, et la borne dure vaut pour elle aussi
        let pausable = self.pausable(s);
        // Frame incomplète en tête qui dépasse à elle seule le seuil de reprise :
        // admise si elle tient, sinon refusée (§5.3).
        if pausable && self.big_frame(s) == Some(true) {
            return;
        }
        if self.rx_total - self.rx_held > self.cfg.input_budget
            && self.outs[s].mode == Mode::Normal
            && !self.outs[s].link
            && !self.ins[s].oversize
            && self.ins[s].rx_ready == 0
            && matches!(radixox_lib::cmd::frame_len(&self.ins[s].rx), radixox_lib::cmd::FrameLen::Incomplete)
        {
            self.out_stats.input_evicted += 1;
            self.close_oom(slot);
            return;
        }
        if pausable && !self.ins[s].let_through {
            self.throttle(slot);
        }
    }

    /// Met à jour `rx_total` et `rx_held` pour la connexion `s`, rend la taille de son `rx`.
    fn count_rx(&mut self, s: usize) -> usize {
        let n = self.ins[s].rx.len();
        let waits = n > 0 && (self.outs[s].parked() || self.ins[s].rx_ready > 0 || self.waits_on_output(s as Slot));
        let i = &mut self.ins[s];
        self.rx_total = self.rx_total - i.rx_counted + n;
        self.rx_held -= if i.rx_held { i.rx_counted } else { 0 };
        // La frame de tête n'est regardée qu'au-delà du seuil (chemin froid).
        let held = waits
            || n > 0
                && self.rx_total > self.cfg.input_budget / 3 * 2
                && !matches!(radixox_lib::cmd::frame_len(&i.rx), radixox_lib::cmd::FrameLen::Incomplete);
        self.rx_held += if held { n } else { 0 };
        (i.rx_counted, i.rx_held) = (n, held);
        n
    }

    /// Seuil de suspension : 2/3 du budget d'entrée. Le reste couvre ce que chaque
    /// connexion peut apporter avant d'être suspendue ; au budget, fermeture : l'entrée ne
    /// le dépasse jamais, `maxmemory` reste strict (MEMORY_ARCH.md §10.6).
    fn input_soft(&self) -> usize {
        self.cfg.input_budget / 3 * 2
    }

    /// Connexion que le budget d'entrée peut suspendre : normale, pas un lien de
    /// réplication, pas déjà suspendue, pas une grosse frame admise.
    fn pausable(&self, s: usize) -> bool {
        let (o, i) = (&self.outs[s], &self.ins[s]);
        o.mode == Mode::Normal && !o.link && !i.throttled && !i.oversize
    }

    fn throttle(&mut self, slot: Slot) {
        let s = slot as usize;
        self.ins[s].throttled = true;
        self.throttled.push((slot, self.outs[s].epoch));
        self.out_stats.throttle_events += 1;
        self.cancel_recv(slot);
    }

    /// Frame incomplète en tête dont la taille (borne basse d'après les en-têtes reçus)
    /// dépasse 90 % du budget d'entrée : la suspendre ne la ferait jamais repartir.
    /// Best effort : `Some(true)` admise si elle tient dans la mémoire libre en laissant
    /// le budget d'entrée aux autres (`oversize`), `Some(false)` refusée (`refused` :
    /// `-OOM` puis fermeture au relevé), `None` : frame ordinaire.
    fn big_frame(&mut self, s: usize) -> Option<bool> {
        let i = &self.ins[s];
        let need = radixox_lib::cmd::frame_need(&i.rx).filter(|&need| need > self.input_soft() / 10 * 9)?;
        // Coût : 2 × la frame, comme l'admission (`write_cost`) : `rx`, puis la copie des
        // arguments au découpage de la commande, avant son admission. `rx` est réservé à
        // la taille exacte en une fois (sinon il double, ancien et nouveau tenus pendant
        // la copie). Seul le réutilisable de `large` compte : une grosse allocation ne
        // prend pas les pages libres du pool.
        let held = radixox_lib::pages::charged().saturating_sub(radixox_lib::large::reusable_bytes());
        let n = i.rx.len();
        let fixed = self.cfg.input_budget as u64 + self.conn_reserve();
        let i = &mut self.ins[s];
        if self.cfg.maxmemory == 0 || held + 2 * need as u64 + fixed <= self.cfg.maxmemory {
            i.oversize = true;
            i.rx.reserve_exact(need - n);
            Some(true)
        } else {
            // compté à la décision : la connexion peut être fermée par un autre chemin que
            // le relevé (budget d'entrée), le refus doit rester visible dans `INFO`
            if !i.refused {
                i.refused = true;
                self.oom_rejected += 1;
            }
            Some(false)
        }
    }

    /// Avant de remplacer `ins[s]` (accept, fermeture) : son `rx` sort du total.
    fn forget_rx(&mut self, s: usize) {
        self.rx_total -= self.ins[s].rx_counted;
        self.rx_held -= if self.ins[s].rx_held { self.ins[s].rx_counted } else { 0 };
    }

    fn try_recycle(&mut self, bid: Bid) {
        if !self.bufs.recyclable(bid) {
            return;
        }
        self.bufs.recycle(bid);
        self.ops.push(Op::ProvideBuf { bid });
        for slot in core::mem::take(&mut self.starved) {
            let o = &self.outs[slot as usize];
            if o.mode == Mode::Normal && !o.recv_armed && !self.ins[slot as usize].broken {
                self.arm_recv(slot);
            }
        }
    }

    fn on_send(&mut self, slot: Slot, res: i32) {
        let s = slot as usize;
        let o = &mut self.outs[s];
        debug_assert!(o.send_in_flight(), "CQE de send sans send en vol");
        o.refs -= 1;
        if res < 0 {
            o.sending.clear();
            o.clear_segs();
            o.sent = 0;
            if o.mode != Mode::Draining {
                self.drain(slot);
            }
            self.maybe_close(slot);
            return;
        }
        if o.seg_flight() > 0 {
            // Segments : les finis sont rendus (clones relâchés, tampons de job démappés).
            let left = o.segs_sent(res as usize);
            if left > 0 && o.mode != Mode::Draining {
                // Envoi partiel (ne devrait pas arriver avec MSG_WAITALL) : la suite,
                // reprise à l'iovec.
                let limit = o.send_limit(None);
                self.send_segs(slot, limit);
                return;
            }
            if !o.nothing_to_send() && !o.dirty {
                o.dirty = true;
                self.dirty.push(slot);
            }
            self.release_out(slot);
            self.maybe_close(slot);
            return;
        }
        o.sent += res as usize;
        if o.sent < o.sending.len() && o.mode != Mode::Draining {
            // Envoi partiel (ne devrait pas arriver avec MSG_WAITALL) : le reste.
            o.refs += 1;
            self.ops.push(Op::Send { slot });
            return;
        }
        o.sent = 0;
        // Après un envoi, on ne garde qu'un tampon chaud d'au plus `flush_early` (64 Kio) :
        // une connexion ne garde pas la capacité de sa plus grosse réponse (MEMORY_ARCH.md
        // §10.5). Le reste est rendu au repos par `out_check` (RUNTIME_ARCH.md §6.2
        // quinquies). Tout rendre ici coûtait 10 % en pipeline 1 (memtier_core, 2026-12-12) :
        // un client sans pipeline n'a jamais de travail en attente au CQE.
        let keep = self.cfg.flush_early;
        if o.sending.capacity() > keep {
            o.sending = Vec::new();
        } else {
            o.sending.clear();
        }
        if o.out.is_empty() && o.out.capacity() > keep {
            o.out = Vec::new();
        }
        // Rien n'attend : on écrira dans le tampon qui vient d'être envoyé,
        // encore chaud en cache, plutôt que dans l'autre (+1,4 défaut L1 par
        // commande mesuré avec l'alternance).
        if o.out.is_empty() {
            core::mem::swap(&mut o.out, &mut o.sending);
        }
        if !o.nothing_to_send() && !o.dirty {
            o.dirty = true;
            self.dirty.push(slot);
        }
        self.release_out(slot);
        self.maybe_close(slot);
    }

    // ── Lot ──────────────────────────────────────────────────────────────

    /// Une tranche de tour (au plus `batch_cmds` commandes), par fenêtres de
    /// `prefetch` frames : parse (une seule passe, directement dans les morceaux
    /// reçus), préchargement des clés (§8bis), exécution, puis on avance dans les
    /// morceaux.
    ///
    /// On reste sur une connexion tant qu'elle a des frames : son lot finit tôt
    /// et sa réponse peut partir entre deux tranches, comme l'ancien serveur monoio qui traitait
    /// un pipeline d'un bloc (entrelacer 8 par 8 faisait finir tous les lots en
    /// même temps, à la fin du tour : p99 +40 % en p256, mesuré). Chaque fenêtre
    /// garde une place par autre connexion prête (une frame chacune) : un client
    /// sans pipeline n'attend pas la fin d'un gros pipeline.
    ///
    /// Rend `true` si le budget est épuisé alors qu'il reste du travail : la
    /// boucle envoie les réponses prêtes puis rappelle (§2.3).
    pub fn run_batch(&mut self) -> bool {
        self.turn += 1;
        self.out_over_refresh();
        let n = self.ready.len();
        if n == 0 {
            return false;
        }
        // Ordre d'arrivée (liste prête), sans rotation : chaque connexion garde sa
        // place d'un tour à l'autre, comme la file FIFO de l'ancien serveur monoio. Une rotation
        // pouvait faire passer une connexion première puis dernière (presque
        // deux tours d'attente) ; l'équité vient des tranches, qui servent toutes
        // les connexions prêtes à chaque tour.
        let mut pos = 0;
        let width = self.cfg.prefetch.clamp(1, oxidart::PREFETCH_BATCH);
        let mut budget = self.cfg.batch_cmds;
        let mut picked: Fixed<Slot> = Fixed::new();
        let mut idle_run = 0;
        while budget > 0 && idle_run < n {
            let first = self.ready[pos % n];
            if !(self.drawable(first) && self.prepare(first)) {
                pos += 1;
                idle_run += 1;
                continue;
            }
            self.reserve_out(first);
            picked.clear();
            picked.push(first);
            let mut k = 1;
            while picked.len() < width && k < n {
                let slot = self.ready[(pos + k) % n];
                k += 1;
                if self.drawable(slot) && self.prepare(slot) {
                    self.reserve_out(slot);
                    picked.push(slot);
                }
            }
            let done = self.exec_window(&picked, width.min(budget));
            // rien produit (parquée, bloquée) : réserve rendue tout de suite
            for &slot in picked.iter() {
                self.release_out(slot);
            }
            self.cmds_total += done as u64;
            if done == 0 {
                pos += 1;
                idle_run += 1;
                continue;
            }
            idle_run = 0;
            budget = budget.saturating_sub(done);
            if !(self.ins[first as usize].has_work() && self.drawable(first)) {
                pos += 1;
            }
        }
        let more = budget == 0;
        let (ins, outs) = (&self.ins, &mut self.outs);
        self.ready.retain(|&slot| {
            let s = slot as usize;
            let keep = ins[s].has_work()
                && !outs[s].parked()
                && matches!(outs[s].mode, Mode::Normal | Mode::Closing);
            outs[s].ready = keep;
            keep
        });
        more && !self.ready.is_empty()
    }

    /// Sortie en attente de la connexion (`out`, en vol, segments), pour les tests.
    #[cfg(test)]
    pub fn pending_out_of(&self, slot: Slot) -> usize {
        self.outs[slot as usize].pending_out()
    }

    /// Part de la connexion dans le budget global de sortie (partagés divisés), pour les
    /// tests.
    #[cfg(test)]
    pub fn real_out_of(&self, slot: Slot) -> usize {
        self.outs[slot as usize].pending_out_real()
    }

    /// Octets recopiés en attente (`out` et send d'un seul tampon), hors segments, pour
    /// les tests.
    #[cfg(test)]
    pub fn copied_out_of(&self, slot: Slot) -> usize {
        let o = &self.outs[slot as usize];
        let owned = o.q.as_deref().map_or(0, |q| q.segs.iter().map(|g| if let Seg::Owned(v) = g { v.len() } else { 0 }).sum());
        o.out.len() + o.sending.len() + owned
    }

    #[cfg(test)]
    pub fn out_reserved_for_test(&self) -> u64 {
        self.out_reserved
    }

    // ── maxmemory (MEMORY_ARCH.md §10.5) ─────────────────────────────────

    /// Limite des données : `maxmemory` moins la part des budgets d'entrée et de sortie que
    /// les tampons n'utilisent pas encore, moins la réserve de save hors save. Comparée au
    /// registre des pages (qui compte aussi les tampons en usage). `None` : sans limite.
    pub fn oom_limit(&self) -> Option<u64> {
        self.data_limit(self.conn_reserve())
    }

    /// La limite des données sans la place gardée pour les connexions à venir : ce qu'une
    /// connexion de plus ne doit pas dépasser (`accept_fits`).
    fn strict_limit(&self) -> Option<u64> {
        self.data_limit(self.conn_reserve_held())
    }

    fn data_limit(&self, conns: u64) -> Option<u64> {
        if self.cfg.maxmemory == 0 {
            return None;
        }
        let io_budget = (self.cfg.input_budget as u64).saturating_add(self.cfg.output_budget as u64);
        let io_used = (self.out_stats.total + self.rx_total) as u64;
        let reserve = if self.art.save_busy() { 0 } else { self.cfg.save_reserve };
        // mémoire du BGSAVE (tampons, puis fusion) : gardée libre hors save, au registre
        // pendant (l'arène y est comptée tant qu'elle vit)
        let save_mem = self.save_mem_held();
        // comme l'E/S : ce que le système tient déjà est au registre, seul le reste du
        // budget est retiré (sinon compté deux fois : avec AOF et réplica, plus rien ne
        // tenait sous 48 Mo et l'éviction vidait la base)
        let system = self.system_budget();
        let system_used = self.system_used().min(system);
        Some(
            (self.cfg.maxmemory + io_used.min(io_budget) + system_used)
                .saturating_sub(io_budget.min(self.cfg.maxmemory) + reserve + save_mem + system + conns + STRICT_GRAIN + radixox_lib::pool::reserve_bytes() + self.recycle_credit() + self.replica_margin()),
        )
    }

    /// Marge d'un serveur qui a des réplicas : eux n'évincent ni ne refusent rien, et la même
    /// base n'y prend pas exactement la même place (DURABILITY_DESIGN.md §17.6). Le backlog et
    /// le retard toléré, réservés ici et pas chez eux, en font partie.
    fn replica_margin(&self) -> u64 {
        match &self.src {
            Some(src) if self.has_replicas() => (self.cfg.maxmemory / REPLICA_MARGIN_DIV).saturating_sub(self.repl_budget(src)),
            _ => 0,
        }
    }

    /// Backlog, et retard toléré de chaque réplica branché.
    fn repl_budget(&self, src: &repl::Source) -> u64 {
        self.backlog_max(src) + src.links.len() as u64 * self.cfg.repl_online_lag
    }

    /// Crédit de la table de réemploi à l'admission (MEMORY_ARCH.md §10.8), retiré de la
    /// limite des données : à tout instant, le registre reste sous la limite sans crédit,
    /// quelle qu'en soit la valeur. Il laisse l'éviction avancer sans attendre le GC ; sans
    /// éviction (`noeviction`), il ne ferait que retirer de la place : 0.
    pub(super) fn recycle_credit(&self) -> u64 {
        if self.cfg.maxmemory_policy == crate::exec::maxmem::Policy::NoEviction {
            0
        } else {
            self.credit
        }
    }

    /// Ajuste le crédit à ce que tient la table (`Timer::Gc`) : [`CREDIT_HEADROOM`] × la table
    /// plus le plancher, entre le plancher et le plafond (`pool::recycle_credit_bounds`) ; monte
    /// d'un coup, descend de `1 / CREDIT_DECAY_DIV` par relevé. Payé en densité tant que la
    /// table reste sous lui : borné à ce qu'elle tient vraiment, une seule taille de valeur
    /// (table petite) garde presque toute la place, des tailles mélangées (table pleine
    /// d'emplacements d'autres classes) obtiennent la marge qui évite d'attendre le GC.
    fn adjust_credit(&mut self) {
        let (floor, max) = radixox_lib::pool::recycle_credit_bounds();
        let target = (radixox_lib::pool::recyclable_bytes() * CREDIT_HEADROOM + floor).clamp(floor, max);
        self.credit = if target >= self.credit { target } else { target.max(self.credit - self.credit / CREDIT_DECAY_DIV) };
    }

    /// Pire cas noyau d'une connexion ouverte : socket, réception pleine, file d'envoi
    /// pleine plus un paquet GSO (MEMORY_ARCH.md §10.6).
    fn conn_cost(&self) -> u64 {
        self.cfg.conn_cost()
    }

    /// Mémoire hors registre que `maxmemory` doit couvrir (strict au niveau du cgroup,
    /// MEMORY_ARCH.md §10.6) : pour `max(ouvertes, min_clients)` connexions, leur pire cas
    /// noyau (`conn_cost`) ; le slot de celles pas encore ouvertes (les ouvertes sont au
    /// registre, `VirtualVec`) ; la file d'accept pleine ; le fixe noyau. Les `min_clients`
    /// premières connexions ont ainsi toujours leur place.
    fn conn_reserve(&self) -> u64 {
        let open = self.open_conns() as u64;
        self.cfg.conn_reserve(open, self.cfg.accept_room(open, self.pending_len as u64))
    }

    /// La même, sans la place gardée pour les connexions à venir : ce que tiennent vraiment
    /// les connexions ouvertes et les files d'accept (plafond du registre).
    fn conn_reserve_held(&self) -> u64 {
        self.cfg.conn_reserve(self.open_conns() as u64, 0)
    }

    /// Ce que tient la mémoire système, par défaut : le plus grand de l'AOF en attente et du
    /// backlog (ils peuvent partager des blocs du journal ; les additionner surestimerait).
    fn system_used(&self) -> u64 {
        let aof = match (&self.aof, &self.journal) {
            (Some(w), Some(j)) => w.pending(j),
            _ => 0,
        };
        let backlog = self.src.as_ref().map_or(0, |src| src.backlog_bytes());
        aof.max(backlog)
    }

    /// Mémoire « système » bornée par configuration, prise sur le total (MEMORY_ARCH.md
    /// §10.5) : blocs de l'AOF pas encore écrits et en cours d'écriture, backlog de
    /// réplication et retard toléré de chaque réplica branché. Mesuré sans : AOF actif,
    /// pic de RSS 52,6 Mo pour `maxmemory 48mb`.
    fn system_budget(&self) -> u64 {
        let aof = if self.aof.is_some() { 2 * self.cfg.aof_max_pending } else { 0 };
        let repl = self.src.as_ref().map_or(0, |src| self.repl_budget(src));
        aof + repl
    }

    /// Octets comptés par le registre mais réutilisables sans nouvelle page (pages vides du
    /// pool, suites libres de `large`, trous des HiSlab), en O(1). Après des suppressions,
    /// le registre ne descend qu'au rendu des pages : sans ce terme, plus rien ne s'écrirait.
    fn mem_reusable(&self) -> u64 {
        window::reusable_bytes(&self.art)
    }

    /// Mémoire utilisée au sens de `maxmemory` : le registre moins le réutilisable, plus les
    /// tampons alignés des écritures de fichiers en `O_DIRECT` en vol.
    pub fn used_memory(&self) -> u64 {
        radixox_lib::pages::charged().saturating_sub(self.mem_reusable()) + self.file_cache
    }

    /// Tampon aligné d'une écriture `O_DIRECT` (sous `maxmemory`), compté jusqu'au CQE
    /// (MEMORY_ARCH.md §10.6).
    pub fn file_cache_add(&mut self, n: u64) {
        self.file_cache += n;
    }

    pub fn file_cache_sub(&mut self, n: u64) {
        self.file_cache -= n;
    }

    /// Données vivantes estimées : l'usage moins la place libérée dans des blocs entamés du
    /// pool (que le GC rendra). Ce que regarde l'éviction : sinon, évincer des valeurs dans
    /// des blocs entamés ne ferait rien baisser et elle viderait la base.
    ///
    /// Sous `maxmemory`, seule la place qu'une passe du GC rendra est déduite : en dessous
    /// de son seuil, les trous restent tenus et l'admission stricte les compte ; l'éviction
    /// doit les compter aussi, sinon une écriture seule reçoit `-OOM` une fois la cible
    /// atteinte (MEMORY_ARCH.md §10.6).
    fn live_estimate(&self) -> u64 {
        let frag = if crate::exec::strict() {
            radixox_lib::pool::gc_recoverable_bytes()
        } else {
            radixox_lib::pool::fragment_free_bytes()
        };
        self.used_memory().saturating_sub(frag)
    }

    /// Éviction de fond (MEMORY_ARCH.md §10.3) : au-delà de `limite − 5 %` de données
    /// vivantes estimées, une tranche, puis la suivante dans `MAXMEM_AGAIN` jusqu'à la
    /// cible. Rien en `noeviction`. Pendant une save, seules les valeurs que ses correctifs
    /// recopient sont évincées (`OxidArt::evict_for_memory`).
    fn maxmem_step(&mut self) {
        use crate::exec::maxmem::Policy;
        let Some(limit) = self.oom_limit() else { return };
        // Un réplica n'évince pas : les `DEL` de sa source lui disent quoi retirer.
        if self.cfg.maxmemory_policy == Policy::NoEviction || self.follow.is_some() || self.art.is_loading() {
            return;
        }
        let mut target = limit - limit / MAXMEM_TARGET_DIV;
        if self.block_evict_on() {
            target = target.saturating_sub(self.evict_lead(limit));
        }
        if self.live_estimate() <= target {
            return;
        }
        if self.block_evict_on() {
            // une passe en cours (éviction ou GC) : sa fin relance l'éviction
            if self.gc.pass.is_some() || self.evict_trigger() {
                return;
            }
        }
        let st = evict_round(&mut self.art, self.journal.as_mut(), self.cfg.maxmemory_policy, MAXMEM_SCAN, MAXMEM_KEYS);
        self.evicted_keys += st.evicted as u64;
        let progress = st.evicted > 0 || !st.lap_done;
        if progress && self.live_estimate() > target && !self.maxmem_armed {
            self.maxmem_armed = true;
            self.timers.push(Reverse((self.now + MAXMEM_AGAIN, Timer::MaxMem)));
        }
    }

    /// Éviction par blocs en service : `maxmemory` avec une politique d'éviction (sauf
    /// `volatile-ttl`), admission stricte, GC actif, et la dernière passe a trouvé de quoi
    /// évincer.
    pub(super) fn block_evict_on(&self) -> bool {
        self.gc.block_evict
            && self.gc.enabled
            && self.follow.is_none()
            && !self.gc.evict_fruitless
            && self.cfg.maxmemory > 0
            && self.cfg.maxmemory_policy != crate::exec::maxmem::Policy::NoEviction
            // l'échéance la plus proche d'abord : par clés (les blocs ne sont pas triés par
            // échéance, tranches d'échéance en v2)
            && self.cfg.maxmemory_policy != crate::exec::maxmem::Policy::VolatileTtl
            && crate::exec::strict()
    }

    /// Lance une passe d'éviction par blocs (MEMORY_ARCH.md §10.7) si rien ne tourne : de
    /// quoi ramener les données sous la cible plus la réserve prête, divisé par le
    /// rendement des passes précédentes. Vrai si une passe d'éviction tourne.
    pub(super) fn evict_trigger(&mut self) -> bool {
        use radixox_lib::pool;
        if let Some(p) = &self.gc.pass {
            return p.is_evict();
        }
        if self.art.is_loading() || !self.block_evict_on() || self.gc.compact.is_some() || self.gc.compact_more.is_some() {
            return false;
        }
        let Some(limit) = self.oom_limit() else { return false };
        let lead = self.evict_lead(limit);
        let target = (limit - limit / MAXMEM_TARGET_DIV).saturating_sub(lead);
        let deficit = self.live_estimate().saturating_sub(target) + EVICT_READY + lead;
        let blocks = (deficit as f64 / (pool::BLOCK as f64 * self.gc.evict_yield)) as u32 + 1;
        let n = pool::gc_begin(pool::Mark::Evict(blocks.clamp(1, EVICT_MAX_BLOCKS)), Instant::now());
        if n == 0 {
            self.gc.evict_fruitless = true;
            return false;
        }
        use crate::exec::maxmem::Policy;
        let heat = match self.cfg.maxmemory_policy {
            Policy::AllKeysLru | Policy::VolatileLru => oxidart::Heat::Lru,
            Policy::AllKeysLfu | Policy::VolatileLfu => oxidart::Heat::Lfu,
            _ => oxidart::Heat::None,
        };
        let mode = oxidart::gc::EvictMode {
            volatile: self.cfg.maxmemory_policy.volatile(),
            heat,
            keep_budget: pool::gc_budget() as usize,
            evict_budget: deficit as usize,
        };
        self.gc.pass = Some(oxidart::gc::GcPass::new_evict(mode));
        self.gc.started = Some((Instant::now(), pool::gc_stats().unwrap_or_default()));
        self.gc.evict_marked = n;
        if self.gc.log {
            radixox_lib::rx_eprintln!("[evict] passe : {n} blocs désignés (rendement {:.2})", self.gc.evict_yield);
        }
        true
    }

    /// Relève le débit d'allocation des écritures (avance de l'éviction par blocs).
    fn sample_write_rate(&mut self) {
        let (w, t) = (radixox_lib::pool::written_bytes(), Instant::now());
        if let Some((w0, t0)) = self.gc.written_at {
            let dt = t.saturating_duration_since(t0).as_secs_f64();
            if dt > 0.0 {
                let rate = w.saturating_sub(w0) as f64 / dt;
                self.gc.evict_rate += (rate - self.gc.evict_rate) * EVICT_YIELD_WEIGHT;
            }
        }
        self.gc.written_at = Some((w, t));
    }

    /// Avance de l'éviction par blocs ([`EVICT_LEAD`]) : ce que les écritures consomment
    /// pendant la durée de `EVICT_LEAD` passes.
    fn evict_lead(&self, limit: u64) -> u64 {
        ((self.gc.evict_rate * self.gc.evict_dur * EVICT_LEAD) as u64).min(limit / EVICT_LEAD_MAX_DIV)
    }

    /// Mémoire du BGSAVE gardée hors de la limite des données (tampons, puis fusion) : 0
    /// pendant une save (elle est alors au registre) et tant qu'une save morte n'est pas
    /// libérée.
    fn save_mem_held(&self) -> u64 {
        if self.bgsave.is_some() || !self.bgsave_dead.is_empty() { 0 } else { self.cfg.save_mem(self.cfg.maxmemory) }
    }

    /// La mémoire d'une save est libre, avec `reserve` octets pour ses copies (`BGSAVE
    /// RESERVE`) : les données restent dans ce que l'admission leur laisse (la limite des
    /// données plus [`STRICT_GRAIN`], mesurées comme elle, `window::admit_memory`), donc la
    /// part que cette limite garde pour la save (`save_reserve`, `save_mem_held`) est
    /// intacte ; la part de `reserve` au-delà de `save_reserve` doit être libre sous la
    /// limite (au grain près). Toujours vrai sans limite. Faux surtout après un `CONFIG SET
    /// maxmemory` à la baisse, tant que l'éviction n'a pas rattrapé. Avant le 2026-12-21, le
    /// registre devait être sous la limite des données (réserve comptée deux fois) : sous
    /// éviction il oscille autour, et BGSAVE était refusé au hasard sur une base pleine.
    /// Le crédit de réemploi compte **entier**, pas pour ce que la table tient à cet instant :
    /// il est déjà hors de la limite, et le GC qui prend un bloc fait fondre la table sans que
    /// le registre bouge (refus au hasard, rares, jusqu'au 2026-12-28).
    fn save_room_free(&self, reserve: u64) -> bool {
        self.oom_limit().is_none_or(|limit| {
            let limit = limit + self.recycle_credit();
            let used = (radixox_lib::pages::charged() + self.file_cache).saturating_sub(window::admission_reusable(0));
            let extra = reserve.saturating_sub(self.cfg.save_reserve);
            used <= limit + STRICT_GRAIN + self.cfg.save_reserve + self.save_mem_held() && (extra == 0 || used + extra <= limit + STRICT_GRAIN)
        })
    }

    /// Au démarrage, après le chargement : les données tiennent dans `maxmemory`.
    pub fn check_maxmemory(&self) -> Result<(), String> {
        let Some(limit) = self.oom_limit() else { return Ok(()) };
        let used = self.used_memory();
        if used > limit {
            return Err(format!(
                "les données chargées occupent {used} octets, au-delà de la limite des données ({limit} octets : maxmemory {} moins budgets et réserve de save)",
                self.cfg.maxmemory
            ));
        }
        Ok(())
    }

    fn maxmemory_info(&self, out: &mut String) {
        use core::fmt::Write as _;
        let policies: Vec<&str> = crate::exec::maxmem::Policy::available().map(|p| p.name()).collect();
        let cow = self.art.last_save_cow();
        let _ = write!(
            out,
            "# Maxmemory\r\nmaxmemory:{}\r\nmaxmemory_policy:{}\r\nmaxmemory_policies_available:{}\r\nused_memory:{}\r\nmem_reusable_bytes:{}\r\nmem_live_estimate:{}\r\nmaxmemory_data_limit:{}\r\nmaxmemory_recycle_credit:{}\r\nmaxmemory_recycle_held:{}\r\nsave_reserve:{}\r\nsave_buffers:{}\r\noom_rejected_commands:{}\r\nevicted_keys:{}\r\nmaxmemory_min_clients:{}\r\nconn_reserve:{}\r\nrejected_connections_oom:{}\r\naccepted_after_wait:{}\r\noutput_reserved:{}\r\noutput_reserve_unit:{}\r\noutput_reserve_waits:{}\r\nfile_write_buffers:{}\r\nmaxmemory_cap_violations:{}\r\nmaxmemory_cap_over_max:{}\r\nsave_cow_captures:{}\r\nsave_cow_leaves:{}\r\nsave_cow_bytes:{}\r\nsave_cow_heavy:{}\r\nsave_cow_heavy_bytes:{}\r\nsave_cow_big_inline:{}\r\nsave_cow_big_stolen:{}\r\nsave_cow_detached:{}\r\nsave_cow_capture_heap_bytes:{}\r\nsave_cow_capture_pool_bytes:{}\r\nsave_cow_heap_peak_bytes:{}\r\nsave_cow_charged_peak_bytes:{}\r\n\r\n",
            self.cfg.maxmemory,
            self.cfg.maxmemory_policy.name(),
            policies.join(","),
            self.used_memory(),
            self.mem_reusable(),
            self.live_estimate(),
            self.oom_limit().unwrap_or(0),
            self.recycle_credit(),
            radixox_lib::pool::recyclable_bytes(),
            self.cfg.save_reserve,
            self.cfg.save_mem(self.cfg.maxmemory),
            self.oom_rejected,
            self.evicted_keys,
            self.cfg.min_clients,
            self.conn_reserve(),
            self.accept_oom_rejected,
            self.accept_waited,
            self.out_reserved,
            self.out_unit(),
            self.out_res_waits.get(),
            self.file_cache,
            radixox_lib::pages::cap_violations().0,
            radixox_lib::pages::cap_violations().1,
            cow.captures,
            cow.leaves,
            cow.cow_bytes,
            cow.heavy,
            cow.heavy_bytes,
            cow.big_inline,
            cow.big_stolen,
            cow.detached,
            cow.heap_bytes,
            cow.pool_bytes,
            self.last_save_mem.0,
            self.last_save_mem.1,
        );
        // avant la ligne vide de fin de section
        out.truncate(out.len() - 2);
        let _ = write!(
            out,
            "mem_waits:{}\r\nmem_wait_us_total:{}\r\nmem_wait_us_max:{}\r\ngc_cpu_us:{}\r\nblock_evict:{}\r\nevict_passes:{}\r\nevict_blocks_marked:{}\r\nevict_blocks_freed:{}\r\nevict_yield:{:.2}\r\nevict_rate_bytes:{}\r\nevict_pass_us:{}\r\nevict_lead_bytes:{}\r\n\r\n",
            self.mem_waits.0,
            self.mem_waits.1,
            self.mem_waits.2,
            self.gc.cpu_us,
            self.block_evict_on() as u8,
            self.gc.evict_passes,
            self.gc.evict_marked_total,
            self.gc.evict_freed_total,
            self.gc.evict_yield,
            self.gc.evict_rate as u64,
            (self.gc.evict_dur * 1e6) as u64,
            self.oom_limit().map_or(0, |l| self.evict_lead(l)),
        );
    }

    /// `maxmemory` réglé (démarrage ou `CONFIG SET`) : budgets d'E/S dérivés
    /// ([`io_budget_for`]).
    pub fn set_maxmemory(&mut self, bytes: u64) {
        self.cfg.maxmemory = bytes;
        if self.cfg.io_budgets_auto {
            let b = if bytes == 0 { 1 << 30 } else { io_budget_for(bytes) };
            (self.cfg.input_budget, self.cfg.output_budget) = (b, b);
        }
        self.cfg.derive_min_clients();
        crate::exec::set_strict(bytes > 0);
        crate::exec::slices::set_limits(bytes, self.cfg.output_budget, self.cfg.client_output_limit);
        radixox_lib::pages::set_cap(bytes);
        radixox_lib::pool::set_recycle_budget(bytes);
        let (floor, max) = radixox_lib::pool::recycle_credit_bounds();
        self.credit = self.credit.clamp(floor, max);
    }

    /// `maxmemory` à `max` laisse de la place aux données une fois les budgets d'entrée et
    /// de sortie et la réserve de save retirés (même règle qu'au démarrage).
    fn data_room(&self, max: u64) -> Result<(), String> {
        if max == 0 {
            return Ok(());
        }
        let io = if self.cfg.io_budgets_auto {
            2 * io_budget_for(max) as u64
        } else {
            self.cfg.input_budget as u64 + self.cfg.output_budget as u64
        };
        // la réserve des connexions avec le minimum que dériverait cette limite
        let mut cfg = self.cfg.clone();
        cfg.maxmemory = max;
        cfg.derive_min_clients();
        let open = self.open_conns() as u64;
        let parts = io
            .saturating_add(self.cfg.save_reserve)
            .saturating_add(self.cfg.save_mem(max))
            .saturating_add(cfg.conn_reserve(open, cfg.accept_room(open, 0)));
        if parts >= max {
            return Err(format!(
                "maxmemory {max} : input and output budgets, save reserves and client reserve ({parts} bytes) leave nothing for data"
            ));
        }
        Ok(())
    }

    /// CONFIG GET motif / CONFIG SET nom valeur [nom valeur…].
    fn config_cmd(&mut self, args: &[Vec<u8>], out: &mut Vec<u8>) {
        use crate::exec::maxmem::{Policy, glob, parse_size};
        let params = |c: &Config| -> Vec<(&'static str, String)> {
            vec![
                ("maxmemory", c.maxmemory.to_string()),
                ("maxmemory-policy", c.maxmemory_policy.name().to_string()),
                ("maxmemory-samples", "5".to_string()),
                ("save-reserve", c.save_reserve.to_string()),
            ]
        };
        let sub = args.first().map(|a| a.to_ascii_lowercase()).unwrap_or_default();
        match (sub.as_slice(), args.len()) {
            (b"get", n) if n >= 2 => {
                let all = params(&self.cfg);
                let hits: Vec<_> = all.iter().filter(|(k, _)| args[1..].iter().any(|p| glob(p, k.as_bytes()))).collect();
                radixox_lib::shared_frame::encode_array_len(out, hits.len() * 2);
                for (k, v) in hits {
                    bulk(out, k.as_bytes());
                    bulk(out, v.as_bytes());
                }
            }
            (b"set", n) if n >= 3 && n % 2 == 1 => {
                // tout est vérifié avant d'appliquer quoi que ce soit
                let mut changes: Vec<(Vec<u8>, String)> = Vec::new();
                for kv in args[1..].chunks(2) {
                    let k = kv[0].to_ascii_lowercase();
                    let v = String::from_utf8_lossy(&kv[1]).into_owned();
                    let name = String::from_utf8_lossy(&k).into_owned();
                    let checked = match k.as_slice() {
                        b"maxmemory" => parse_size(&v)
                            .ok_or_else(|| format!("Invalid argument '{v}' for CONFIG SET '{name}'"))
                            .and_then(|max| self.data_room(max).map(|()| max.to_string())),
                        b"save-reserve" => parse_size(&v)
                            .map(|n| n.to_string())
                            .ok_or_else(|| format!("Invalid argument '{v}' for CONFIG SET '{name}'")),
                        b"maxmemory-policy" => Policy::parse(&v).map(|p| p.name().to_string()),
                        b"maxmemory-samples" => Ok(v),
                        _ => Err(format!("Unknown option or number of arguments for CONFIG SET - '{name}'")),
                    };
                    match checked {
                        Ok(v) => changes.push((k, v)),
                        Err(e) => {
                            extend_encode(out, &Frame::Error(format!("ERR {e}")));
                            return;
                        }
                    }
                }
                for (k, v) in changes {
                    match k.as_slice() {
                        b"maxmemory" => self.set_maxmemory(v.parse().unwrap()),
                        b"save-reserve" => self.cfg.save_reserve = v.parse().unwrap(),
                        b"maxmemory-policy" => self.cfg.maxmemory_policy = Policy::parse(&v).unwrap(),
                        _ => {}
                    }
                }
                extend_encode(out, &resp_ok());
            }
            (b"get" | b"set", _) => extend_encode(out, &Frame::Error("ERR wrong number of arguments for 'config' command".into())),
            _ => extend_encode(out, &Frame::Error("ERR CONFIG subcommand not supported (GET, SET)".into())),
        }
    }

    /// Arrêtée par le plafond de sortie (MEMORY_ARCH.md §10.5) : `out` plein, et ce qui
    /// le videra est en route — un send en vol, le fsync qui libère les réponses
    /// retenues, ou la grosse réponse qui passe avant. Le CQE correspondant réveille la
    /// boucle : ce n'est pas du travail en attente.
    fn waits_on_output(&self, slot: Slot) -> bool {
        let o = &self.outs[slot as usize];
        o.out.len() + o.segs_len() >= self.cfg.out_backpressure && (o.send_in_flight() || !o.holds.is_empty())
    }

    #[cfg(test)]
    pub fn timers_len(&self) -> usize {
        self.timers.len()
    }

    /// `maxmemory` changé à chaud, sans les vérifications de `CONFIG SET`.
    #[cfg(test)]
    pub fn set_maxmemory_for_test(&mut self, max: u64) {
        self.cfg.maxmemory = max;
    }

    #[cfg(test)]
    pub fn debug_dump(&self) {
        for (s, o) in self.outs.iter().enumerate() {
            if o.mode != Mode::Free {
                let i = &self.ins[s];
                radixox_lib::rx_eprintln!(
                    "DBG slot {s} mode {:?} out {} sending {} sent {} refs {} holds {} segs {}/{} work {} rx {}/{} spans {} parked {} dirty {} ready {} drawable {}",
                    o.mode, o.out.len(), o.sending.len(), o.sent, o.refs, o.holds.len(), o.q.as_ref().map_or(0, |q| q.segs.len()), o.segs_len(), i.has_work(), i.rx_ready, i.rx.len(), i.spans.len(), o.parked(), o.dirty, o.ready, self.drawable(s as Slot)
                );
            }
        }
    }

    /// La connexion peut donner des frames à ce tour-ci.
    fn drawable(&self, slot: Slot) -> bool {
        let o = &self.outs[slot as usize];
        o.stop_turn != self.turn
            && !o.parked()
            && matches!(o.mode, Mode::Normal | Mode::Closing)
            && !self.waits_on_output(slot)
            // budget global dépassé : une réponse à la fois, celle d'avant envoyée d'abord
            && !(self.out_over && o.pending_out() > 0)
            && self.may_produce(slot)
    }

    fn out_unit(&self) -> u64 {
        self.cfg.out_unit()
    }

    /// Sous `maxmemory`, la connexion tient sa réserve de sortie ou il en reste une libre.
    fn may_produce(&self, slot: Slot) -> bool {
        let ok = self.out_res_free(slot);
        if !ok {
            self.out_res_waits.set(self.out_res_waits.get() + 1);
        }
        ok
    }

    fn out_res_free(&self, slot: Slot) -> bool {
        self.cfg.maxmemory == 0
            || self.outs[slot as usize].out_res > 0
            || self.out_reserved + self.out_unit() + self.out_big_wait.get() <= self.cfg.output_budget as u64
    }

    /// Prend la réserve de sortie d'une connexion tirée (sous `maxmemory`).
    fn reserve_out(&mut self, slot: Slot) {
        if self.cfg.maxmemory == 0 || self.outs[slot as usize].out_res > 0 {
            return;
        }
        let unit = self.out_unit();
        let o = &mut self.outs[slot as usize];
        o.out_res = unit;
        o.out_progress = self.now;
        self.out_reserved += unit;
    }

    /// Rend la réserve de sortie quand plus rien n'attend ni n'est en vol.
    fn release_out(&mut self, slot: Slot) {
        let now = self.now;
        if !self.stream_wait.is_empty() {
            self.stream_kick();
        }
        let o = &mut self.outs[slot as usize];
        o.out_progress = now;
        if o.out_res > 0 && o.pending_out() == 0 && !o.send_in_flight() {
            self.out_reserved -= o.out_res;
            (o.out_res, o.out_extra) = (0, 0);
        }
    }

    /// Budget de sortie dépassé : recalculé au plus toutes les [`OUT_OVER_REFRESH`] tant
    /// qu'il l'est, pas seulement au relevé (100 ms). Sinon les connexions qui ont une
    /// réponse en attente restaient arrêtées jusqu'au relevé suivant, envois finis ou non.
    fn out_over_refresh(&mut self) {
        if !self.out_over || self.now.saturating_duration_since(self.out_over_at) < OUT_OVER_REFRESH {
            return;
        }
        self.out_over_at = self.now;
        let total: usize = self.outs.iter().filter(|o| o.mode != Mode::Free).map(|o| o.pending_out_real()).sum();
        self.out_over = total > self.cfg.output_budget;
    }

    /// Relevé des tampons de toutes les connexions (minuteur du GC, 100 ms ; ~10 µs pour
    /// 10 000 slots) : budget global de sortie, chiffres d'`INFO`. Pas de compteur tenu à
    /// chaque écriture dans `out` : ses écritures sont partout, et le budget n'a pas
    /// besoin d'être exact à l'octet.
    fn out_check(&mut self) {
        let (mut total, mut max, mut with_out) = (0, 0, 0);
        let mut released = 0;
        // resynchronise le compte par écart (une écriture dans `rx` ou un parquage pas suivis
        // de `account_rx` ne font qu'un écart d'au plus un relevé)
        for s in 0..self.ins.len() {
            if self.ins[s].rx_counted > 0 || !self.ins[s].rx.is_empty() {
                self.count_rx(s);
            }
        }
        let input = self.rx_total;
        for (o, i) in self.outs.iter_mut().zip(self.ins.iter_mut()) {
            if o.mode == Mode::Free {
                continue;
            }
            // Au repos depuis un relevé entier : aucun tampon gardé (RUNTIME_ARCH.md
            // §6.2 quinquies). `rx` non vide (trame coupée en attente) reste.
            if o.quiet && !o.send_in_flight() && o.nothing_to_send() && !i.has_work() {
                let held = o.out.capacity() + o.sending.capacity() + i.spans.capacity() + o.q.is_some() as usize;
                let rx_held = if i.rx.is_empty() { i.rx.capacity() } else { 0 };
                if held + rx_held > 0 {
                    o.out = Vec::new();
                    o.sending = Vec::new();
                    o.clear_segs();
                    i.spans = alloc::collections::VecDeque::new();
                    if i.rx.is_empty() {
                        i.rx = RxBuf::default();
                    }
                    released += 1;
                }
            }
            o.quiet = true;
            let n = o.pending_out();
            // budget global : la mémoire réellement tenue (un partagé une fois en tout)
            total += o.pending_out_real();
            max = max.max(n);
            with_out += (n > 0) as usize;
        }
        // Frames trop grosses pour la mémoire libre : `-OOM`, puis fin propre (la frame
        // incomplète n'est jamais exécutée).
        let refused: Vec<Slot> = self
            .throttled
            .iter()
            .filter(|&&(slot, epoch)| {
                let s = slot as usize;
                self.outs[s].epoch == epoch && self.ins[s].refused && self.outs[s].mode == Mode::Normal
            })
            .map(|&(slot, _)| slot)
            .collect();
        for slot in refused {
            self.ins[slot as usize].refused = false;
            self.close_oom(slot);
        }
        // Reprise des réceptions suspendues sous 90 % du budget (hystérésis).
        if input <= self.input_soft() / 10 * 9 {
            for (slot, epoch) in core::mem::take(&mut self.throttled) {
                self.resume(slot, epoch);
            }
        } else if input - self.rx_held <= self.input_soft() / 10 * 9 {
            // la place est tenue par des connexions qui attendent : elles seules restent
            // suspendues
            for (slot, epoch) in core::mem::take(&mut self.throttled) {
                if self.outs[slot as usize].epoch == epoch && (self.ins[slot as usize].rx_held || self.ins[slot as usize].refused) {
                    self.throttled.push((slot, epoch));
                } else {
                    self.resume(slot, epoch);
                }
            }
        } else if !self.throttled.is_empty() || input > self.input_soft() {
            self.input_progress();
        }
        self.out_over = total > self.cfg.output_budget;
        self.out_stalled_check();
        self.stream_kick();
        let st = &mut self.out_stats;
        (st.total, st.max, st.input) = (total, max, input);
        st.paused = if self.out_over { with_out } else { 0 };
        st.over_checks += self.out_over as u64;
        st.idle_releases += released;
        self.shrink_slots();
    }

    /// `-OOM`, puis fin propre (la frame incomplète n'est jamais exécutée).
    fn close_oom(&mut self, slot: Slot) {
        let o = &mut self.outs[slot as usize];
        extend_encode(&mut o.out, &Frame::Error(crate::exec::maxmem::OOM.into()));
        if !o.dirty {
            o.dirty = true;
            self.dirty.push(slot);
        }
        self.begin_closing(slot, true);
    }

    /// Octets tenus en frames coupées (frame incomplète en tête de `rx`) par les
    /// connexions normales : ce qui ne se libère qu'en recevant la suite. Les frames
    /// complètes d'une connexion parquée n'en sont pas (elles partent à sa reprise).
    fn cut_frames(&self) -> Vec<(usize, Slot)> {
        let mut v = Vec::new();
        for s in 0..self.outs.len() {
            let (o, i) = (&self.outs[s], &self.ins[s]);
            if o.mode == Mode::Normal
                && !o.link
                && !i.oversize
                && i.rx_ready == 0
                && !i.rx.is_empty()
                && matches!(radixox_lib::cmd::frame_len(&i.rx), radixox_lib::cmd::FrameLen::Incomplete)
            {
                v.push((i.rx.len(), s as Slot));
            }
        }
        v
    }

    /// Réarme la réception d'une connexion suspendue (si c'est toujours elle).
    fn resume(&mut self, slot: Slot, epoch: u32) {
        let s = slot as usize;
        if self.outs[s].epoch != epoch || !self.ins[s].throttled {
            return;
        }
        self.ins[s].throttled = false;
        let o = &self.outs[s];
        if o.mode == Mode::Normal && !o.recv_armed && !self.ins[s].broken {
            self.arm_recv(slot);
        }
    }

    /// Entrée au-dessus de 90 % du budget au relevé : la place est tenue par des frames
    /// coupées, qui ne se libèrent qu'en finissant. Relance seules les plus proches de finir (reste
    /// connu d'après les en-têtes ; inconnu = 0), au moins une, tant que leurs restes
    /// cumulés tiennent dans 10 % du budget : le total ne dépasse le budget que de ces
    /// restes, et chaque relevé en finit au moins une. Une frame trop grosse pour attendre
    /// passe par `big_frame` (admise ou refusée).
    fn input_progress(&mut self) {
        // Frames coupées au-delà du budget : rien ne les fera finir si leurs clients
        // n'envoient pas la suite. Les plus grosses sont fermées (`-OOM`) jusqu'à 90 % du
        // budget, comme `maxmemory-clients` de Valkey : sans ça, des clients qui ouvrent et
        // laissent des frames coupées gardent la place, et les autres attendent toujours.
        let mut cut = self.cut_frames();
        let mut cut_total: usize = cut.iter().map(|c| c.0).sum();
        if cut_total > self.input_soft() {
            cut.sort_unstable_by(|a, b| b.cmp(a));
            for (n, slot) in cut {
                if cut_total <= self.input_soft() / 10 * 9 {
                    break;
                }
                cut_total -= n;
                self.out_stats.input_evicted += 1;
                self.close_oom(slot);
            }
        }
        // Suspendues mais vidées depuis (parquées au moment du dépassement) : elles ne
        // tiennent plus rien. Les laisser attendre bloquerait tout le monde quand ce sont
        // elles qui débloqueraient la connexion qui tient le budget (`LPUSH` d'un BLPOP).
        let drained: Vec<(Slot, u32)> = self
            .throttled
            .iter()
            .filter(|&&(slot, epoch)| {
                let (o, i) = (&self.outs[slot as usize], &self.ins[slot as usize]);
                o.epoch == epoch && o.mode == Mode::Normal && !i.refused && i.rx.is_empty()
            })
            .copied()
            .collect();
        for (slot, epoch) in drained {
            self.resume(slot, epoch);
        }
        let mut cands: Vec<(usize, Slot, u32)> = Vec::new();
        for &(slot, epoch) in &self.throttled {
            let s = slot as usize;
            let (o, i) = (&self.outs[s], &self.ins[s]);
            // seulement une frame coupée en tête : une connexion parquée garde dans `rx` des
            // frames complètes, la relancer la laisserait recevoir sans fin (`walk` saute
            // les bulk par leur longueur : coût en arguments, pas en octets)
            if o.epoch != epoch
                || !i.throttled
                || i.refused
                || o.mode != Mode::Normal
                || i.rx_ready > 0
                || i.rx.is_empty()
                || !matches!(radixox_lib::cmd::frame_len(&i.rx), radixox_lib::cmd::FrameLen::Incomplete)
            {
                continue;
            }
            let rest = radixox_lib::cmd::frame_need(&i.rx).map_or(0, |need| need.saturating_sub(i.rx.len()));
            cands.push((rest, slot, epoch));
        }
        cands.sort_unstable();
        // restes cumulés dans la moitié de ce qui reste sous le budget (au budget, fermeture)
        let mut room = self.cfg.input_budget.saturating_sub(self.rx_total - self.rx_held) / 2;
        let mut first = true;
        for (rest, slot, epoch) in cands {
            let s = slot as usize;
            if self.big_frame(s) == Some(false) {
                continue; // refusée : `-OOM` et fermeture au relevé suivant
            }
            if !first && rest > room && !self.ins[s].oversize {
                break;
            }
            room = room.saturating_sub(rest);
            first = false;
            self.ins[s].let_through = true;
            self.out_stats.input_let_through += 1;
            self.resume(slot, epoch);
        }
        // les relancées sortent de la liste ; les refusées y restent pour le relevé
        let (outs, ins) = (&self.outs, &self.ins);
        self.throttled.retain(|&(slot, epoch)| outs[slot as usize].epoch == epoch && ins[slot as usize].throttled);
    }

    /// Réserves de sortie épuisées et des connexions attendent : celles qui tiennent une
    /// réserve sans que leur envoi ait avancé depuis `OUT_STALL` (client qui ne lit pas)
    /// sont fermées, comme `maxmemory-clients` de Valkey. Sans ça, quelques clients qui ne
    /// lisent jamais gardent toutes les réserves et plus personne n'est servi.
    fn out_stalled_check(&mut self) {
        const OUT_STALL: Duration = Duration::from_millis(500);
        let waits = self.out_res_waits.get();
        if self.cfg.maxmemory == 0 || waits == self.out_waits_seen {
            return;
        }
        self.out_waits_seen = waits;
        for s in 0..self.outs.len() {
            let o = &self.outs[s];
            if o.out_res > 0
                && matches!(o.mode, Mode::Normal | Mode::Closing)
                && !o.link
                && self.now.saturating_duration_since(o.out_progress) >= OUT_STALL
            {
                self.out_stats.out_stalled_closed += 1;
                self.drain(s as Slot);
            }
        }
    }

    /// Rend la tête de la connexion exécutable. `rx` passe avant les morceaux :
    /// une frame coupée entre deux morceaux y est complétée avec le début des
    /// morceaux suivants, et les octets recopiés pendant un parquage y
    /// attendent. `false` : rien d'exécutable (frame incomplète, en attente).
    fn prepare(&mut self, slot: Slot) -> bool {
        let s = slot as usize;
        let Core { ins, bufs, cfg, .. } = self;
        let i = &mut ins[s];
        if i.proto_err.is_some() || i.rx_ready > 0 {
            return true;
        }
        if i.rx.is_empty() {
            i.rx_check = false;
            return !i.spans.is_empty();
        }
        // Morceau par morceau de 4 Ko au plus : une petite frame coupée ne
        // recopie que ce qu'il lui faut ; l'excédent du dernier morceau copié
        // lui est rendu. Une grosse frame double à chaque morceau : `frame_len`
        // la reparcourt depuis le début, tous les 4 Ko ce serait quadratique.
        const PIECE: u32 = 4096;
        let mut freed: Window<Bid> = SmallVec::new();
        let mut last_piece = 0u32;
        loop {
            match frame_len(&i.rx) {
                FrameLen::Done(n) => {
                    i.oversize = false;
                    i.let_through = false;
                    let give_back = ((i.rx.len() - n) as u32).min(last_piece);
                    if give_back > 0 {
                        let front = i.spans.front_mut().expect("excédent pris dans un morceau");
                        front.off -= give_back;
                        front.len += give_back;
                        i.rx.truncate(i.rx.len() - give_back as usize);
                    }
                    i.rx_ready = n;
                    break;
                }
                FrameLen::Invalid(msg) => {
                    i.proto_err = Some(msg);
                    i.broken = true;
                    break;
                }
                FrameLen::Incomplete => {
                    // Morceau de tête épuisé : il retourne à l'anneau.
                    while let Some(front) = i.spans.front()
                        && front.len == 0
                    {
                        freed.push(front.bid);
                        i.spans.pop_front();
                    }
                    let Some(front) = i.spans.front_mut() else {
                        break;
                    };
                    let take = front.len.min(PIECE.max(i.rx.len().min(u32::MAX as usize) as u32));
                    i.rx.extend_from_slice(bufs.slice(front.bid, front.off, take));
                    front.off += take;
                    front.len -= take;
                    last_piece = take;
                }
            }
        }
        i.rx_check = false;
        let too_big = i.rx.len() > cfg.query_limit;
        let ready = i.rx_ready > 0 || i.proto_err.is_some();
        // Morceaux vidés par la reconstitution : rendus à l'anneau.
        while let Some(front) = i.spans.front()
            && front.len == 0
        {
            freed.push(front.bid);
            i.spans.pop_front();
        }
        for bid in freed {
            self.bufs.release(bid);
            self.try_recycle(bid);
        }
        self.account_rx(slot);
        if too_big {
            self.drain(slot);
            return false;
        }
        ready
    }

    fn finish_frame(&mut self, slot: Slot, after: After) {
        let s = slot as usize;
        // Coupée par la suite d'une frame précédente de la même fenêtre (limite de sortie,
        // abonné trop lent d'un `PUBLISH`) : son état est déjà défait, parfois son slot déjà
        // rendu. L'inscrire ou la parquer laisserait une entrée que plus rien ne retire. Seul
        // reste ce qui ne dépend pas d'elle : la mémoire détachée à libérer.
        if !self.live(slot) {
            match after {
                After::Background(job) if !job.is_done() => self.jobs.push_back(job),
                After::Park(ConnJob::Unlink(job)) => self.jobs.push_back(job.into()),
                _ => {}
            }
            // rien ne part plus d'une connexion coupée
            self.outs[s].out.clear();
            return;
        }
        match after {
            After::Continue => {}
            After::Barrier => self.outs[s].stop_turn = self.turn,
            After::Close => self.begin_closing(slot, true),
            After::Background(job) => {
                if !job.is_done() {
                    self.jobs.push_back(job);
                }
            }
            After::Park(job) => self.park(slot, job),
            After::BgSaveReserve(n) => {
                let frame = if self.bgsave.is_some() || self.art.save_busy() {
                    Frame::Error("ERR Background save already in progress".into())
                } else if !self.save_room_free(n) {
                    Frame::Error(format!("ERR not enough free memory for a save reserve of {n} bytes (maxmemory)"))
                } else {
                    match self.start_bgsave() {
                        Ok(()) => Frame::SimpleString("Background saving started"),
                        Err(e) => Frame::Error(format!("ERR {e}")),
                    }
                };
                extend_encode(&mut self.outs[s].out, &frame);
            }
            After::Config(args) => {
                let mut out = core::mem::take(&mut self.outs[s].out);
                self.config_cmd(&args, &mut out);
                self.outs[s].out = out;
            }
            After::BgSave | After::BgRewriteAof => {
                let rewrite = matches!(after, After::BgRewriteAof);
                let frame = if rewrite && self.aof.is_none() {
                    Frame::Error("ERR AOF is disabled (RADIXOX_APPENDONLY=yes)".into())
                } else if self.bgsave.is_some() || self.art.save_busy() {
                    Frame::Error("ERR Background save already in progress".into())
                } else if !self.save_room_free(0) {
                    Frame::Error("ERR not enough free memory for the save reserve (maxmemory)".into())
                } else {
                    match self.start_bgsave() {
                        Ok(()) if rewrite => {
                            Frame::SimpleString("Background append only file rewriting started")
                        }
                        Ok(()) => Frame::SimpleString("Background saving started"),
                        Err(e) => Frame::Error(format!("ERR {e}")),
                    }
                };
                extend_encode(&mut self.outs[s].out, &frame);
            }
            After::Save => {
                let frame = if self.bgsave.is_some() {
                    Frame::Error("ERR Background save already in progress".into())
                } else {
                    let target = self.dump_target();
                    match save_sync_to(&mut self.art, sync_level(), &target) {
                        Ok(st) => {
                            radixox_lib::rx_eprintln!(
                                "[save] {:.1} MB ({:.1} MB bruts) en {:.2?} (DFS {:.2?})",
                                st.written as f64 / 1e6,
                                st.raw as f64 / 1e6,
                                st.total,
                                st.walk
                            );
                            self.persist.save_done(Instant::now());
                            resp_ok()
                        }
                        Err(e) => Frame::Error(format!("ERR {e}")),
                    }
                };
                extend_encode(&mut self.outs[s].out, &frame);
            }
            After::LastSave => {
                extend_encode(&mut self.outs[s].out, &Frame::Integer(self.persist.last_save_unix() as i64));
            }
            After::Info => {
                let mut info = String::new();
                crate::exec::info_server(&mut info);
                self.persist.info(self.now, self.sync_loading(), &mut info);
                match (&self.aof, &self.journal) {
                    (Some(w), Some(j)) => w.info(j, &mut info),
                    _ => info.push_str("aof_enabled:0\r\n"),
                }
                info.push_str("\r\n");
                self.repl_info(&mut info);
                info.push_str("\r\n");
                crate::exec::info_stats(&mut info);
                self.maxmemory_info(&mut info);
                let st = self.out_stats;
                let _ = core::fmt::Write::write_fmt(
                    &mut info,
                    format_args!(
                        "clients_output_bytes:{}\r\nclients_output_max_bytes:{}\r\nclients_input_bytes:{}\r\n\
                         output_budget_exceeded:{}\r\noutput_budget_paused_clients:{}\r\noutput_budget_exceeded_checks:{}\r\n\
                         client_output_limit_closed:{}\r\ninput_budget_throttled_clients:{}\r\ninput_budget_throttle_events:{}\r\n\
                         input_let_through:{}\r\ninput_evicted_clients:{}\r\noutput_stalled_closed:{}\r\nclients_idle_buffer_releases:{}\r\n",
                        st.total, st.max, st.input, self.out_over as u8, st.paused, st.over_checks, st.limit_closed,
                        self.throttled.len(), st.throttle_events, st.input_let_through, st.input_evicted, st.out_stalled_closed, st.idle_releases
                    ),
                );
                let st = self.art.amac_stats;
                let _ = core::fmt::Write::write_fmt(
                    &mut info,
                    format_args!(
                        "total_commands_processed:{}\r\namac_cmds:{}\r\namac_redescents:{}\r\n",
                        self.cmds_total, st.cmds, st.redescents
                    ),
                );
                info.push_str("\r\n");
                crate::exec::info_memory(&mut info, self.gc.enabled, self.gc.pass.is_some(), self.gc.max_slice_us);
                crate::exec::info_memory_total(&mut info, &self.art.slab_mem());
                let _ = core::fmt::Write::write_fmt(&mut info, format_args!("mem_hislab_trimmed_bytes:{}\r\n", self.gc.trimmed_bytes));
                let _ = core::fmt::Write::write_fmt(
                    &mut info,
                    format_args!(
                        "compact_running:{}\r\ncompact_passes:{}\r\ncompact_moved_nodes:{}\r\ncompact_released_bytes:{}\r\ncompact_max_slice_us:{}\r\ncompact_total_us:{}\r\ncompact_slab_holes_bytes:{}\r\n",
                        (self.gc.compact.is_some() || self.gc.compact_more.is_some()) as u8,
                        self.gc.compact_passes,
                        self.gc.compact_moved,
                        self.gc.compact_released,
                        self.gc.compact_max_slice_us,
                        self.gc.compact_total_us,
                        self.art.slab_holes_bytes(),
                    ),
                );
                let _ = core::fmt::Write::write_fmt(
                    &mut info,
                    format_args!("compact_list_moved_blocks:{}\r\ncompact_list_released_bytes:{}\r\nlist_slab_holes_bytes:{}\r\ncompact_valart_moved_nodes:{}\r\ncompact_valart_released_bytes:{}\r\nvalart_slab_holes_bytes:{}\r\ncompact_zset_tree_moved_nodes:{}\r\ncompact_zset_tree_released_bytes:{}\r\nzset_tree_slab_holes_bytes:{}\r\ncompact_zset_index_moved_nodes:{}\r\ncompact_zset_index_released_bytes:{}\r\nzset_index_slab_holes_bytes:{}\r\n",
                    self.gc.compact_list_moved,
                    self.gc.compact_list_released,
                    oxidart::list::compact::holes_bytes(),
                    self.gc.compact_val_moved,
                    self.gc.compact_val_released,
                    self.art.valart_holes_bytes(),
                    self.gc.compact_ztree_moved,
                    self.gc.compact_ztree_released,
                    oxidart::zset::btree::compact::holes_bytes(),
                    self.gc.compact_zindex_moved,
                    self.gc.compact_zindex_released,
                    oxidart::zset::index::compact::holes_bytes()),
                );
                extend_encode(&mut self.outs[s].out, &Frame::BulkString(SharedByte::from_slice(info.as_bytes())));
            }
            After::Block(_) => unreachable!("inscrite dans la fenêtre"),
            After::Blocked => self.block_park(slot),
            After::Shutdown { save, force } => self.shutdown = Some((slot, self.outs[s].epoch, save, force)),
            After::Subscribe(channels) => self.subscribe(slot, &channels, SubKind::Channel),
            After::Unsubscribe(channels) => self.unsubscribe(slot, &channels, SubKind::Channel),
            After::PSubscribe(patterns) => self.subscribe(slot, &patterns, SubKind::Pattern),
            After::PUnsubscribe(patterns) => self.unsubscribe(slot, &patterns, SubKind::Pattern),
            After::Pubsub(c) => {
                let frame = self.pubsub(c);
                extend_encode(&mut self.outs[s].out, &frame);
            }
            After::Publish { channel, message } => {
                let n = self.publish(&channel, &message);
                extend_encode(&mut self.outs[s].out, &Frame::Integer(n as i64));
            }
            After::Replicate { .. }
            | After::ReplicateStop { .. }
            | After::ReplicaOfNoOne
            | After::RxHello { .. }
            | After::RxLoadBegin { .. }
            | After::RxLoadData(_)
            | After::RxLoadEnd(_)
            | After::RxBlock(_)
            | After::RxTick(_)
            | After::Wait { .. } => {
                if let Err(e) = self.repl_command(slot, after) {
                    extend_encode(&mut self.outs[s].out, &Frame::Error(e.text));
                    if e.close {
                        self.begin_closing(slot, true);
                    }
                }
            }
        }
        let live = self.live(slot);
        let o = &mut self.outs[s];
        if !live {
            // rien ne part plus d'une connexion coupée, son slot peut déjà être rendu
            o.out.clear();
        } else if !o.nothing_to_send() {
            if o.out.len() + o.segs_len() >= self.cfg.flush_early && !o.send_in_flight() && o.holds.is_empty() {
                self.send(slot);
            } else if !o.dirty {
                o.dirty = true;
                self.dirty.push(slot);
            }
        }
    }

    /// La connexion peut encore exécuter et répondre.
    fn live(&self, slot: Slot) -> bool {
        matches!(self.outs[slot as usize].mode, Mode::Normal | Mode::Closing)
    }

    // ── Pub/Sub (§10) ────────────────────────────────────────────────────

    fn subscribe(&mut self, slot: Slot, names: &[SharedByte], kind: SubKind) {
        let s = slot as usize;
        let entry = sub_entry(slot, self.outs[s].epoch);
        for name in names {
            let key = by_conn_key(slot, kind, name);
            // Déjà abonné : pas compté deux fois (comme Redis).
            if self.art.pos_get::<ByConn>(&key).is_none() {
                let pos = match kind {
                    SubKind::Channel => self.art.subs_push::<Channels>(name, entry),
                    SubKind::Pattern => {
                        let pos = self.art.subs_push::<Patterns>(name, entry);
                        self.numpat += (pos == 0) as usize;
                        pos
                    }
                };
                self.art.pos_set::<ByConn>(&key, pos);
                self.outs[s].subs += 1;
            }
            let o = &mut self.outs[s];
            encode_sub_reply(&mut o.out, kind.reply(true), Some(name), o.subs as usize);
        }
    }

    /// Sans argument : tous les canaux (ou motifs) de la connexion, dans l'ordre des
    /// octets. Plus aucun abonnement : mode normal.
    fn unsubscribe(&mut self, slot: Slot, names: &[SharedByte], kind: SubKind) {
        let s = slot as usize;
        let targets: Vec<SharedByte> = if names.is_empty() {
            let mut all = Vec::new();
            self.art.space_walk::<ByConn>(&by_conn_key(slot, kind, b""), |k, _| all.push(SharedByte::from_slice(&k[5..])));
            all
        } else {
            names.to_vec()
        };
        if targets.is_empty() {
            let o = &mut self.outs[s];
            encode_sub_reply(&mut o.out, kind.reply(false), None, o.subs as usize);
            return;
        }
        for name in &targets {
            if self.remove_sub(slot, kind, name) {
                self.outs[s].subs -= 1;
            }
            let o = &mut self.outs[s];
            encode_sub_reply(&mut o.out, kind.reply(false), Some(name), o.subs as usize);
        }
    }

    /// Retire l'abonnement (slot, genre, nom) en O(longueur du nom) : la dernière entrée
    /// de la liste prend sa place, sa position est réécrite chez son propriétaire
    /// (ROOTS_DESIGN.md §5.2). `false` : pas abonné.
    fn remove_sub(&mut self, slot: Slot, kind: SubKind, name: &[u8]) -> bool {
        let key = by_conn_key(slot, kind, name);
        let Some(pos) = self.art.pos_get::<ByConn>(&key) else { return false };
        let (moved, empty) = match kind {
            SubKind::Channel => (self.art.subs_swap_remove::<Channels>(name, pos), false),
            SubKind::Pattern => {
                let moved = self.art.subs_swap_remove::<Patterns>(name, pos);
                (moved, self.art.subs_get::<Patterns>(name).is_empty())
            }
        };
        if let Some(e) = moved {
            self.art.pos_set::<ByConn>(&by_conn_key((e >> 32) as Slot, kind, name), pos);
        }
        self.numpat -= empty as usize;
        self.art.space_del::<ByConn>(&key);
        true
    }

    /// PUBSUB CHANNELS / NUMSUB / NUMPAT (ROOTS_DESIGN.md §5.6).
    fn pubsub(&self, c: radixox_lib::cmd::PubsubCmd) -> Frame {
        use oxidart::space::SpaceVal;
        use radixox_lib::cmd::PubsubCmd;
        match c {
            PubsubCmd::Channels(pattern) => {
                let mut out = Vec::new();
                let mut push = |k: &[u8], _: SpaceVal<'_>| out.push(Frame::BulkString(SharedByte::from_slice(k)));
                match pattern {
                    None => self.art.space_walk::<Channels>(b"", &mut push),
                    Some(p) => {
                        if let Err(e) = self.art.space_glob::<Channels>(&p, &mut push) {
                            let _ = e;
                            return Frame::Error("ERR pattern too complex".into());
                        }
                    }
                }
                Frame::Array(out)
            }
            PubsubCmd::NumSub(channels) => Frame::Array(
                channels
                    .into_iter()
                    .flat_map(|ch| {
                        let n = self.art.subs_get::<Channels>(&ch).len() as i64;
                        [Frame::BulkString(ch), Frame::Integer(n)]
                    })
                    .collect(),
            ),
            PubsubCmd::NumPat => Frame::Integer(self.numpat as i64),
            PubsubCmd::Unknown(name) => Frame::Error(format!(
                "ERR unknown subcommand '{}'. Try PUBSUB HELP.",
                String::from_utf8_lossy(&name)
            )),
        }
    }

    /// Retire la connexion de tous ses canaux et motifs (fermeture).
    fn unsubscribe_all(&mut self, slot: Slot) {
        if core::mem::take(&mut self.outs[slot as usize].subs) == 0 {
            return;
        }
        let mut all: Vec<(SubKind, Vec<u8>)> = Vec::new();
        self.art.space_walk::<ByConn>(&slot.to_be_bytes(), |k, _| {
            let kind = if k[4] == SubKind::Pattern as u8 { SubKind::Pattern } else { SubKind::Channel };
            all.push((kind, k[5..].to_vec()));
        });
        for (kind, name) in all {
            self.remove_sub(slot, kind, &name);
        }
    }

    /// Encode le message une fois, l'ajoute à l'`out` de chaque abonné ; rend
    /// le nombre d'abonnés atteints. Abonné au-delà de ses limites de sortie :
    /// fermé.
    fn publish(&mut self, channel: &SharedByte, message: &SharedByte) -> usize {
        if self.art.space_is_empty::<Channels>() && self.art.space_is_empty::<Patterns>() {
            return 0;
        }
        let mut over: Window<Slot> = SmallVec::new();
        // sous `maxmemory`, un abonné ne tient pas plus d'un seizième du budget de sortie
        // (les trames sont partagées entre abonnés, MEMORY_ARCH.md §10.6)
        let hard = if self.cfg.maxmemory > 0 {
            (self.cfg.output_budget / 16).max(self.cfg.out_backpressure)
        } else {
            PUBSUB_HARD
        };
        let Self { art, outs, dirty, now, .. } = self;
        let list = art.subs_get::<Channels>(channel);
        let mut sent = 0;
        if !list.is_empty() {
            let mut msg = Vec::with_capacity(32 + channel.len() + message.len());
            radixox_lib::shared_frame::encode_array_len(&mut msg, 3);
            bulk(&mut msg, b"message");
            bulk(&mut msg, channel);
            bulk(&mut msg, message);
            sent += deliver(outs, dirty, *now, list, &msg, hard, &mut over);
        }
        if !art.space_is_empty::<Patterns>() {
            let mut msg = Vec::new();
            art.patterns_matching(channel, |pattern, list| {
                msg.clear();
                radixox_lib::shared_frame::encode_array_len(&mut msg, 4);
                bulk(&mut msg, b"pmessage");
                bulk(&mut msg, pattern);
                bulk(&mut msg, channel);
                bulk(&mut msg, message);
                sent += deliver(outs, dirty, *now, list, &msg, hard, &mut over);
            });
        }
        for slot in over {
            radixox_lib::rx_eprintln!("[pubsub] abonné {slot} trop lent : limite de sortie dépassée, connexion fermée");
            self.drain(slot);
        }
        sent
    }

    /// Du travail de fond attend une tranche (job de connexion parquée,
    /// libération, BGSAVE) : la boucle doit envoyer les réponses du tour avant
    /// de la faire (RUNTIME_ARCH.md §2).
    pub fn has_jobs(&self) -> bool {
        !self.conn_jobs.is_empty() || self.sync_ready() || self.free_jobs_ready() || self.bgsave_slice_due() || self.gc.pass.is_some() || self.gc.compact.is_some() || self.gc.compact_more.is_some()
    }

    /// Une tranche de BGSAVE est à faire à ce tour-ci (pas de tranche à
    /// faire, ou plafond de CPU atteint pendant que des clients sont actifs).
    fn bgsave_slice_due(&self) -> bool {
        let Some(bg) = self.bgsave.as_ref() else { return false };
        if !bg.wants_slice() {
            return false;
        }
        let elapsed = self.now.saturating_duration_since(bg.started()).as_secs_f64();
        // Plancher : le travail fait au repos compte, le tour ne prend sur les
        // clients que ce qui manque pour atteindre la part (RUNTIME_ARCH.md §8.2).
        !(self.save_share < 1.0 && self.clients_active() && bg.work().as_secs_f64() > self.save_share * elapsed)
    }

    /// Une lecture réseau dans la dernière milliseconde (SAVE_DESIGN.md,
    /// « Plafond de CPU du BGSAVE »).
    fn clients_active(&self) -> bool {
        self.now.saturating_duration_since(self.last_rx) < Duration::from_millis(1)
    }

    /// Parque la connexion : son job répondra. Ses morceaux en attente sont
    /// recopiés dans `rx` (rien ne retient l'anneau pendant le parquage).
    fn park(&mut self, slot: Slot, job: ConnJob) {
        let s = slot as usize;
        // L'époque reste celle de l'accept : une connexion a au plus un job, et les
        // registres qui la gardent (`throttled`, SHUTDOWN) doivent la reconnaître après.
        let o = &mut self.outs[s];
        o.job_pending = true;
        let epoch = o.epoch;
        self.spans_to_rx(slot);
        self.conn_jobs.push_back((slot, epoch, job));
    }

    /// Parque un écrivain jusqu'à ce que le flux rattrape le disque (§7.6) :
    /// ses morceaux sont recopiés dans `rx`, l'anneau n'est pas retenu.
    fn aof_park(&mut self, slot: Slot) {
        let s = slot as usize;
        if self.outs[s].aof_wait {
            return;
        }
        self.outs[s].aof_wait = true;
        self.aof_waiting.push(slot);
        if let Some(bg) = self.bgsave.as_mut() {
            bg.parked();
        }
        self.spans_to_rx(slot);
    }

    /// Connexion qui se parque : ses morceaux en attente sont recopiés dans
    /// `rx`, l'anneau n'est pas retenu pendant l'attente.
    fn spans_to_rx(&mut self, slot: Slot) {
        let s = slot as usize;
        let spans = core::mem::take(&mut self.ins[s].spans);
        for span in spans {
            self.ins[s].rx.extend_from_slice(self.bufs.slice(span.bid, span.off, span.len));
            self.bufs.release(span.bid);
            self.try_recycle(span.bid);
        }
        self.ins[s].rx_check = !self.ins[s].rx.is_empty();
        self.account_rx(slot);
    }

    /// Une tranche de travail de fond : un job de connexion parquée (tour à
    /// tour), puis la libération de FLUSHDB.
    pub fn run_jobs(&mut self) {
        self.sync_slice();
        self.conn_job_step();
        self.free_step();
        self.bgsave_slice();
        self.gc_slice();
        self.compact_slice();
    }

    /// Une étape de travail de fond quand personne n'attend : ni client ici,
    /// ni complétion côté noyau (la boucle a lu `IORING_SQ_TASKRUN` à 0). Sans
    /// plafond de CPU : ce temps n'est pris à personne (RUNTIME_ARCH.md §8.2).
    /// Un client parqué d'abord, puis la libération, puis la save. Rend `true`
    /// s'il reste du travail de fond.
    pub fn idle_step(&mut self) -> bool {
        let _ = self.sync_slice() || self.conn_job_step() || self.free_step() || self.bgsave_idle_slice() || self.gc_slice() || self.compact_slice();
        self.has_background()
    }

    // ── GC niveau A du pool (MEMORY_ARCH.md §16.6) ───────────────────────

    /// Le compactage de la slab des nœuds peut avancer : personne ne tient d'`idx` de nœud
    /// entre deux tranches (save, jobs de connexion, libérations).
    fn compact_allowed(&self) -> bool {
        !self.art.is_saving() && self.conn_jobs.is_empty() && self.jobs.is_empty()
    }

    /// Une tranche de compactage. Faux sans passe. Une save ou un job apparu entre-temps
    /// arrête la passe (l'arbre est cohérent après chaque déplacement ; rien n'est rendu).
    fn compact_slice(&mut self) -> bool {
        if self.art.is_loading() {
            return false;
        }
        if self.gc.compact.is_none() {
            return self.compact_list_slice();
        }
        let Some(c) = self.gc.compact.as_mut() else { return false };
        if !(!self.art.is_saving() && self.conn_jobs.is_empty() && self.jobs.is_empty()) {
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] arrêt : save ou job en cours ({} nœuds déplacés)", c.moved);
            }
            self.gc.compact_moved += c.moved;
            self.gc.compact = None;
            return false;
        }
        let t0 = Instant::now();
        let done = self.art.compact_step(c, COMPACT_SLICE_UNITS);
        let us = t0.elapsed().as_micros() as u64;
        self.gc.compact_max_slice_us = self.gc.compact_max_slice_us.max(us);
        self.gc.compact_total_us += us;
        if let Some(r) = done {
            self.gc.compact = None;
            self.gc.compact_passes += 1;
            self.gc.compact_moved += r.moved;
            self.gc.compact_released += r.released_bytes as u64;
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] fin : {} nœuds déplacés, {} Kio rendus", r.moved, r.released_bytes >> 10);
            }
        }
        true
    }

    /// Une tranche de compactage d'une autre slab (blocs de List, nœuds valart). Faux sans
    /// passe ; une save ou un job arrête la passe (chaque déplacement laisse tout cohérent).
    fn compact_list_slice(&mut self) -> bool {
        if self.gc.compact_more.is_none() {
            return false;
        }
        if !self.compact_allowed() {
            match self.gc.compact_more.take() {
                Some(MorePass::List(c)) => self.gc.compact_list_moved += c.moved,
                Some(MorePass::Val(c) | MorePass::ValRepair(_, c)) => self.gc.compact_val_moved += c.moved,
                Some(MorePass::ZTree(c)) => self.gc.compact_ztree_moved += c.moved,
                Some(MorePass::ZIndex(c)) => self.gc.compact_zindex_moved += c.moved,
                None => {}
            }
            return false;
        }
        let t0 = Instant::now();
        // 0 : List, 1 : valart, 2 : B+tree des ZSet
        if let Some(MorePass::ValRepair(at, _)) = self.gc.compact_more.as_mut() {
            match self.art.valart_hint_repair(*at, COMPACT_SLICE_UNITS) {
                Some(next) => *at = next,
                None => {
                    let Some(MorePass::ValRepair(_, c)) = self.gc.compact_more.take() else { unreachable!() };
                    self.gc.compact_more = Some(MorePass::Val(c));
                }
            }
            return true;
        }
        let (done, which) = match self.gc.compact_more.as_mut() {
            Some(MorePass::List(c)) => (oxidart::list::compact::step(c, COMPACT_SLICE_UNITS), 0),
            Some(MorePass::Val(c)) => (self.art.valart_compact_step(c, COMPACT_SLICE_UNITS), 1),
            Some(MorePass::ZTree(c)) => (oxidart::zset::btree::compact::step(c, COMPACT_SLICE_UNITS), 2),
            Some(MorePass::ZIndex(c)) => (oxidart::zset::index::compact::step(c, COMPACT_SLICE_UNITS), 3),
            Some(MorePass::ValRepair(..)) | None => return false,
        };
        let us = t0.elapsed().as_micros() as u64;
        self.gc.compact_max_slice_us = self.gc.compact_max_slice_us.max(us);
        self.gc.compact_total_us += us;
        if let Some((moved, released)) = done {
            self.gc.compact_more = None;
            self.gc.compact_passes += 1;
            let (m, r, holes, what) = match which {
                0 => (&mut self.gc.compact_list_moved, &mut self.gc.compact_list_released, oxidart::list::compact::holes_bytes(), "blocs de List"),
                1 => (&mut self.gc.compact_val_moved, &mut self.gc.compact_val_released, self.art.valart_holes_bytes(), "nœuds valart"),
                2 => (&mut self.gc.compact_ztree_moved, &mut self.gc.compact_ztree_released, oxidart::zset::btree::compact::holes_bytes(), "nœuds du B+tree des ZSet"),
                _ => (&mut self.gc.compact_zindex_moved, &mut self.gc.compact_zindex_released, oxidart::zset::index::compact::holes_bytes(), "nœuds de l'index des ZSet"),
            };
            *m += moved;
            *r += released as u64;
            self.gc.more_fruitless[which] = if released == 0 { holes } else { 0 };
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] fin : {moved} {what} déplacés, {} Kio rendus", released >> 10);
            }
        }
        true
    }

    /// Timer : démarre une passe si le pool la demande (fragmentation, réserve), sinon un
    /// compactage de la slab des nœuds si ses trous dépassent le seuil.
    pub(super) fn gc_trigger(&mut self) {
        use radixox_lib::pool;
        if self.art.is_loading() {
            return;
        }
        // Rognage de la fin des HiSlab : rien ne bouge, indépendant du GC ; pas pendant
        // un compactage (sa fin rend elle-même la fin de sa slab).
        if self.gc.compact.is_none() && self.gc.compact_more.is_none() {
            let n = self.art.trim_slabs();
            if n > 0 {
                self.gc.trimmed_bytes += n as u64;
                if self.gc.log {
                    radixox_lib::rx_eprintln!("[compact] fins de slabs rendues : {} Kio", n >> 10);
                }
            }
        }
        if !self.gc.enabled || self.gc.pass.is_some() || self.gc.compact.is_some() || self.gc.compact_more.is_some() {
            return;
        }
        if self.compact_allowed()
            && let Some(c) = self.art.compact_want(false)
        {
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] passe : {} Kio de trous dans la slab des nœuds", self.art.slab_holes_bytes() >> 10);
            }
            self.gc.compact = Some(c);
            return;
        }
        if self.compact_allowed()
            && oxidart::list::compact::holes_bytes() > self.gc.more_fruitless[0] + (3 << 20)
            && let Some(c) = oxidart::list::compact::want(false)
        {
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] passe : {} Kio de trous dans la slab des blocs de List", oxidart::list::compact::holes_bytes() >> 10);
            }
            self.gc.compact_more = Some(MorePass::List(c));
            return;
        }
        if self.compact_allowed()
            && self.art.valart_holes_bytes() > self.gc.more_fruitless[1] + (3 << 20)
            && let Some(c) = self.art.valart_compact_want(false)
        {
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] passe : {} Kio de trous dans la slab valart", self.art.valart_holes_bytes() >> 10);
            }
            self.gc.compact_more = Some(MorePass::ValRepair(0, c));
            return;
        }
        if self.compact_allowed()
            && oxidart::zset::btree::compact::holes_bytes() > self.gc.more_fruitless[2] + (3 << 20)
            && let Some(c) = oxidart::zset::btree::compact::want(false)
        {
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] passe : {} Kio de trous dans la slab du B+tree des ZSet", oxidart::zset::btree::compact::holes_bytes() >> 10);
            }
            self.gc.compact_more = Some(MorePass::ZTree(c));
            return;
        }
        if self.compact_allowed()
            && oxidart::zset::index::compact::holes_bytes() > self.gc.more_fruitless[3] + (3 << 20)
            && let Some(c) = oxidart::zset::index::compact::want(false)
        {
            if self.gc.log {
                radixox_lib::rx_eprintln!("[compact] passe : {} Kio de trous dans la slab de l'index des ZSet", oxidart::zset::index::compact::holes_bytes() >> 10);
            }
            self.gc.compact_more = Some(MorePass::ZIndex(c));
            return;
        }
        let idle = self.now.saturating_duration_since(self.last_rx) >= GC_IDLE_AFTER;
        let Some(mark) = pool::gc_want(idle, Instant::now()) else { return };
        let now = Instant::now();
        let n = pool::gc_begin(mark, Instant::now());
        if n == 0 {
            return; // rien de marquable : passe faible, déclenchement suspendu
        }
        self.gc.pass = Some(oxidart::gc::GcPass::new());
        self.gc.started = Some((now, pool::gc_stats().unwrap_or_default()));
        if self.gc.log {
            let how = if idle { "au repos" } else { "sous charge" };
            radixox_lib::rx_eprintln!("[gc] passe : {n} blocs marqués ({mark:?}, {how})");
        }
    }

    /// Une tranche de la passe en cours. Faux sans passe.
    fn gc_slice(&mut self) -> bool {
        use radixox_lib::pool;
        if self.art.is_loading() {
            return false;
        }
        // Devenu réplica pendant une passe d'éviction : elle s'arrête là.
        if self.follow.is_some() && self.gc.pass.as_ref().is_some_and(|p| p.is_evict()) {
            self.gc.pass = None;
            self.gc.evict_marked = 0;
            self.gc.evict_pass_keys = 0;
            self.gc.started = None;
            pool::gc_end_pass(Instant::now());
            return true;
        }
        let Some(pass) = self.gc.pass.as_mut() else { return false };
        let t0 = Instant::now();
        let done = if pass.is_evict() {
            let now = self.art.now;
            let mut journal = self.journal.as_mut();
            let mut del = Vec::new();
            let mut on_key = |k: &[u8]| {
                if let Some(j) = journal.as_deref_mut() {
                    del.clear();
                    del.extend_from_slice(b"*2\r\n$3\r\nDEL\r\n");
                    radixox_lib::shared_frame::encode_bulk(&mut del, k);
                    j.push(now, &del);
                }
            };
            let done = pass.step_evict(&mut self.art, GC_SLICE_SLOTS, GC_SLICE_BYTES, GC_SLICE_TIME, &mut on_key);
            let n = pass.take_evicted() as u64;
            self.evicted_keys += n;
            self.gc.evict_pass_keys += n;
            done
        } else {
            pass.step(&mut self.art, GC_SLICE_SLOTS, GC_SLICE_BYTES, GC_SLICE_TIME)
        };
        let us = t0.elapsed().as_micros() as u64;
        self.gc.max_slice_us = self.gc.max_slice_us.max(us);
        self.gc.cpu_us += us;
        if !done {
            return true;
        }
        let evict = self.gc.pass.take().is_some_and(|p| p.is_evict());
        let r = pool::gc_end_pass(Instant::now());
        if evict {
            let marked = core::mem::take(&mut self.gc.evict_marked);
            // rien d'évinçable dans les blocs de valeurs (conteneurs, grandes chaînes, pas de
            // TTL sous `volatile-*`) : l'éviction par clés reprend jusqu'au prochain `Timer::Gc`
            if core::mem::take(&mut self.gc.evict_pass_keys) == 0 {
                self.gc.evict_fruitless = true;
            }
            let freed = r.map_or(0, |r| r.freed_bytes / pool::BLOCK as u64);
            let y = (freed as f64 / marked.max(1) as f64).max(EVICT_YIELD_MIN);
            self.gc.evict_yield += (y - self.gc.evict_yield) * EVICT_YIELD_WEIGHT;
            let dur = self.gc.started.map_or(0.0, |(t, _)| Instant::now().saturating_duration_since(t).as_secs_f64());
            self.gc.evict_dur += (dur - self.gc.evict_dur) * EVICT_YIELD_WEIGHT;
            self.gc.evict_passes += 1;
            self.gc.evict_marked_total += marked as u64;
            self.gc.evict_freed_total += freed;
            if self.gc.log {
                radixox_lib::rx_eprintln!("[evict] fin : {freed}/{marked} blocs rendus, {} ms", r.map_or(0, |r| r.ms));
            }
            self.gc.started = None;
            // la suivante tout de suite si la cible n'est pas atteinte
            self.maxmem_step();
            return true;
        }
        if self.gc.log
            && let (Some(r), Some((_, s0)), Some(s1)) = (r, self.gc.started.take(), pool::gc_stats())
        {
            radixox_lib::rx_eprintln!(
                "[gc] fin : {} évacués ({} o), {} partagés recopiés, {} épinglés, {} Kio de blocs rendus, {} restent marqués, {} démarqués, {} ms",
                s1.evacuated_objects - s0.evacuated_objects,
                s1.evacuated_bytes - s0.evacuated_bytes,
                s1.copied_shared - s0.copied_shared,
                s1.pinned - s0.pinned,
                r.freed_bytes >> 10,
                r.still_marked,
                r.unmarked,
                r.ms
            );
        }
        // réemploi : des écritures attendent le GC, la passe suivante tout de suite
        if self.mem_wait_armed && !self.block_evict_on() && radixox_lib::pool::recycle_on() {
            radixox_lib::pool::gc_press();
            self.gc_trigger();
        }
        true
    }


    fn conn_job_step(&mut self) -> bool {
        if self.art.is_loading() {
            return false;
        }
        let Some((slot, epoch, mut job)) = self.conn_jobs.pop_front() else { return false };
        if job.is_stream() {
            self.stream_step(slot, epoch, job);
            return true;
        }
        if job.step(&mut self.art, self.cfg.job_budget) == Step::More {
            self.conn_jobs.push_back((slot, epoch, job));
        } else {
            self.unpark(slot, epoch, job);
        }
        true
    }

    /// Tranche d'une lecture en flux (MEMORY_ARCH.md §10.6) : seulement si la sortie de la
    /// connexion est sous son plafond et qu'elle tient (ou obtient) sa réserve ; sinon le
    /// job attend dans `stream_wait`, relancé par la fin d'un envoi ou le relevé.
    fn stream_step(&mut self, slot: Slot, epoch: u32, mut job: ConnJob) {
        let s = slot as usize;
        let o = &self.outs[s];
        if o.epoch != epoch || !o.job_pending || !matches!(o.mode, Mode::Normal | Mode::Closing) {
            return;
        }
        let cap = self.cfg.out_backpressure;
        if o.pending_out() >= cap || !self.out_res_free(slot) {
            self.stream_wait.push((slot, epoch, job));
            return;
        }
        self.reserve_out(slot);
        let first = !job.started();
        let start = self.outs[s].out_pos();
        let step = job.step_stream(&mut self.art, &mut self.outs[s].out, cap, self.cfg.job_budget);
        if !job.started() {
            // passe de comptage de KEYS : rien d'écrit
            self.conn_jobs.push_back((slot, epoch, job));
            return;
        }
        if first {
            // `appendfsync always` : rien de la réponse ne part avant le fsync qui couvre ce
            // qu'elle a pu lire (comme `unpark`)
            if let (Some(durable), Some(j)) = (self.aof.as_ref().and_then(|w| w.release_upto()), &self.journal)
                && j.end_mark() > durable
            {
                let o = &mut self.outs[s];
                o.holds.push_back((start, j.end_mark()));
                if o.holds.len() == 1 {
                    self.held.push(slot);
                }
            }
        }
        let o = &mut self.outs[s];
        if !o.dirty {
            o.dirty = true;
            self.dirty.push(slot);
        }
        if step == Step::Done {
            self.unpark(slot, epoch, job);
        } else {
            self.conn_jobs.push_back((slot, epoch, job));
        }
    }

    /// Relance les lectures en flux en attente (un envoi a fini, relevé).
    fn stream_kick(&mut self) {
        if !self.stream_wait.is_empty() {
            for w in self.stream_wait.drain(..) {
                self.conn_jobs.push_back(w);
            }
        }
    }

    /// Des libérations par tranches peuvent avancer : gelées pendant une save (ses
    /// sous-arbres détachés sont encore à écrire), elles ne comptent pas comme du
    /// travail, sinon la boucle au repos tournerait sur elles sans laisser la save
    /// avancer.
    fn free_jobs_ready(&self) -> bool {
        !self.jobs.is_empty() && !self.art.is_saving()
    }

    fn free_step(&mut self) -> bool {
        if !self.jobs.is_empty() && self.art.is_saving() {
            return false;
        }
        let Some(mut job) = self.jobs.pop_front() else {
            // grands ZSet supprimés (libération par tranches, gelée pendant une save)
            if !self.art.zset_free_pending() {
                return false;
            }
            // 1 par nœud ou membre : ~4K membres rendus par tranche
            self.art.zset_free_step(16 * FREE_BUDGET as u32);
            return true;
        };
        if job.step(&mut self.art, FREE_BUDGET) == Step::More {
            self.jobs.push_back(job);
        }
        true
    }

    fn bgsave_idle_slice(&mut self) -> bool {
        let Some(bg) = self.bgsave.as_mut().filter(|b| b.wants_slice()) else { return false };
        bg.slice(&mut self.art);
        self.bgsave_next();
        true
    }

    /// Le job a fini : sa réponse part, la connexion reprend (ce qu'elle a reçu
    /// entre-temps est exécuté aux tours suivants). Époque différente : la
    /// connexion n'est plus celle qui attendait, la réponse est jetée.
    fn unpark(&mut self, slot: Slot, epoch: u32, job: ConnJob) {
        let s = slot as usize;
        let o = &mut self.outs[s];
        if o.epoch != epoch || !o.job_pending || !matches!(o.mode, Mode::Normal | Mode::Closing) {
            return;
        }
        o.job_pending = false;
        let start = o.out_pos();
        let hold = match (self.aof.as_ref().and_then(|w| w.release_upto()), &self.journal) {
            (Some(durable), Some(j)) => Some(j.end_mark()).filter(|&mark| mark > durable),
            _ => None,
        };
        let hold = hold.filter(|_| !job.is_stream());
        match job {
            // en flux : déjà écrite tranche par tranche, hold compris
            job if job.is_stream() => {}
            // Grosse réponse partie de son tampon, sans copie dans `out` : segment
            // de la file, à sa place dans le flux.
            ConnJob::Keys(keys) => {
                let (b, at) = keys.into_response();
                o.push_seg(Seg::Big(b, at));
            }
            ConnJob::Range(r) => {
                let (b, at) = r.into_response();
                o.push_seg(Seg::Big(b, at));
            }
            mut job => job.respond(&mut o.out),
        }
        if let Some(mark) = hold {
            o.holds.push_back((start, mark));
            if o.holds.len() == 1 {
                self.held.push(slot);
            }
        }
        if !o.dirty {
            o.dirty = true;
            self.dirty.push(slot);
        }
        if self.ins[s].has_work() && !o.ready {
            o.ready = true;
            self.ready.push(slot);
        }
    }

    // ── Envoi et fermeture ───────────────────────────────────────────────

    /// Fin de tour : un send par connexion sale, fermetures terminées.
    ///
    /// Une connexion qui a encore des frames en file (pipeline plus long que sa
    /// part du tour) garde ses réponses pour le tour suivant, jusqu'au seuil de
    /// flush anticipé : sinon un pipeline de 256 commandes partait en ~20
    /// petits sends au lieu d'un (débit pipeliné divisé par deux, mesuré).
    pub fn flush(&mut self) {
        for slot in core::mem::take(&mut self.dirty) {
            let s = slot as usize;
            // Parquée, ou arrêtée par le plafond de sortie : la suite attend, ce qui est
            // prêt part (sinon personne ne l'enverrait).
            let more_coming = self.outs[s].mode == Mode::Normal && self.ins[s].has_work() && self.drawable(slot);
            let o = &mut self.outs[s];
            if !matches!(o.mode, Mode::Normal | Mode::Closing) || o.nothing_to_send() {
                o.dirty = false;
                continue;
            }
            if o.send_in_flight() || more_coming {
                // Repart au CQE du send, ou au tour suivant.
                self.dirty.push(slot);
                continue;
            }
            o.dirty = false;
            self.send(slot);
        }
        for slot in core::mem::take(&mut self.closing) {
            let (i, o) = (&self.ins[slot as usize], &self.outs[slot as usize]);
            if o.mode != Mode::Closing {
                continue;
            }
            if !i.has_work() && !o.job_pending && !o.repl_wait && o.nothing_to_send() && !o.send_in_flight() {
                self.drain(slot);
            } else {
                self.closing.push(slot);
            }
        }
    }

    /// Envoie ce qui peut partir de `out` (tout, sauf à partir d'une réponse
    /// retenue). Rien à envoyer : la connexion attend le fsync (`release_held`).
    fn send(&mut self, slot: Slot) {
        // Client normal au-delà de sa limite de sortie (abonnés : `publish` ; lien de
        // réplication : ses propres plafonds) : fermé, comme `client-output-buffer-limit`.
        // Ici : tout envoi passe par `send` (fin de tour, envoi anticipé, suite d'un CQE).
        let o = &self.outs[slot as usize];
        if !o.link && o.subs == 0 && o.pending_out() > self.cfg.client_output_limit {
            radixox_lib::rx_eprintln!(
                "[client] connexion {slot} : {} o de sortie en attente, au-delà de la limite ({} o) : fermée",
                o.pending_out(),
                self.cfg.client_output_limit
            );
            self.out_stats.limit_closed += 1;
            self.drain(slot);
            return;
        }
        let upto = self.aof.as_ref().and_then(|w| w.release_upto());
        let o = &mut self.outs[slot as usize];
        debug_assert!(!o.send_in_flight());
        let limit = o.send_limit(upto);
        if o.has_segs() {
            // Segments en file : `out` les suit, scellé à son tour (RUNTIME_ARCH.md §6.2
            // quinquies). Petits segments de tête : aplatis en un tampon contigu ; gros :
            // iovecs.
            o.seal();
            if o.flatten_head(limit, super::conn::FLAT_MAX) == 0 {
                self.send_segs(slot, limit);
                return;
            }
            o.sent = 0;
            o.send_cancelled = false;
            o.quiet = false;
            o.refs += 1;
            self.ops.push(Op::Send { slot });
            return;
        }
        // Chemin d'un seul tampon : `out` part tel quel (jusqu'à la première réponse
        // retenue).
        let n = limit.saturating_sub(o.out_at).min(o.out.len() as u64) as usize;
        if n == 0 {
            return;
        }
        if n == o.out.len() {
            core::mem::swap(&mut o.out, &mut o.sending);
        } else {
            o.sending.extend_from_slice(&o.out[..n]);
            o.out.drain(..n);
        }
        o.out_at += n as u64;
        o.sent = 0;
        o.send_cancelled = false;
        o.quiet = false;
        o.refs += 1;
        self.ops.push(Op::Send { slot });
    }

    /// Envoie la tête de `segs` (au plus [`SEND_MAX_MAXMEM`] sous `maxmemory`) jusqu'à `limit` (position du flux) : `SEND` pour un seul
    /// morceau, `SENDMSG` au-delà (au plus `IOV_MAX` iovecs, la suite au CQE). Rien ne
    /// peut partir (réponse retenue en tête) : rien n'est soumis.
    fn send_segs(&mut self, slot: Slot, limit: u64) {
        let strict = self.cfg.maxmemory > 0;
        let o = &mut self.outs[slot as usize];
        let limit = if strict { limit.min(o.segs_at() + SEND_MAX_MAXMEM) } else { limit };
        let n = o.fill_iov(limit);
        if n == 0 {
            return;
        }
        o.send_cancelled = false;
        o.quiet = false;
        o.refs += 1;
        if o.q.as_deref().is_some_and(|q| q.iov.len() == 1) {
            self.ops.push(Op::Send { slot });
        } else {
            self.ops.push(Op::SendMsg { slot });
        }
    }

    /// Fin propre : plus de lecture, ce qui est reçu est exécuté (sauf
    /// `drop_queue` : QUIT, erreur de protocole), les réponses partent.
    fn begin_closing(&mut self, slot: Slot, drop_queue: bool) {
        let s = slot as usize;
        // Bloquée (BLPOP…) : l'attente est abandonnée, la suite reçue n'est pas exécutée,
        // comme Redis qui libère le client à l'EOF (`block_park` pour le cas symétrique).
        if self.outs[s].block_wait.is_some() {
            self.drain(slot);
            return;
        }
        if self.outs[s].mode == Mode::Normal {
            self.outs[s].mode = Mode::Closing;
            self.unsubscribe_all(slot);
            self.ins[s].broken = true;
            self.cancel_recv(slot);
            self.closing.push(slot);
        }
        if drop_queue && self.outs[s].mode == Mode::Closing {
            self.release_queue(slot);
        }
    }

    /// Fin brutale (erreur, reset, limite) : rien n'est plus exécuté ni envoyé.
    fn drain(&mut self, slot: Slot) {
        let s = slot as usize;
        if matches!(self.outs[s].mode, Mode::Draining | Mode::Free) {
            return;
        }
        if self.outs[s].link {
            self.link_lost(slot);
        }
        self.outs[s].mode = Mode::Draining;
        self.unsubscribe_all(slot);
        self.release_queue(slot);
        self.forget_rx(s);
        self.ins[s] = ConnIn { broken: true, ..ConnIn::default() };
        self.outs[s].out.clear();
        self.outs[s].holds.clear();
        if self.outs[s].repl_wait {
            self.outs[s].repl_wait = false;
            self.waiters.retain(|w| w.slot != slot);
        }
        self.block_forget(slot);
        self.cancel_recv(slot);
        let o = &mut self.outs[s];
        if o.send_in_flight() && !o.send_cancelled {
            o.send_cancelled = true;
            self.ops.push(Op::CancelSend { slot });
        }
        self.maybe_close(slot);
    }

    fn cancel_recv(&mut self, slot: Slot) {
        let o = &mut self.outs[slot as usize];
        if o.recv_armed && !o.recv_cancelled {
            o.recv_cancelled = true;
            self.ops.push(Op::CancelRecv { slot });
        }
    }

    fn release_queue(&mut self, slot: Slot) {
        let i = &mut self.ins[slot as usize];
        let spans = core::mem::take(&mut i.spans);
        i.rx.clear();
        i.rx_ready = 0;
        for span in spans {
            self.bufs.release(span.bid);
            self.try_recycle(span.bid);
        }
        self.account_rx(slot);
    }

    /// `Draining` et plus rien en vol : on ferme et le slot redevient libre.
    fn maybe_close(&mut self, slot: Slot) {
        let s = slot as usize;
        let o = &mut self.outs[s];
        if o.mode != Mode::Draining || o.refs != 0 {
            return;
        }
        o.mode = Mode::Free;
        self.out_reserved -= o.out_res;
        (o.out_res, o.out_extra, o.out_wait) = (0, 0, false);
        o.out = Vec::new();
        o.holds.clear();
        o.sending = Vec::new();
        o.clear_segs();
        o.link = false;
        o.connecting = false;
        self.forget_rx(s);
        self.ins[s] = ConnIn::default();
        self.free.push(slot);
        self.ops.push(Op::Close { slot });
    }

    // ── Invariants (RUNTIME_ARCH.md §1.1) ────────────────────────────────

    /// Vérifie la cohérence de tout l'état ; panique au premier écart.
    /// Capacité tenue par les tampons de la connexion (`out`, `sending`, `rx`, `spans`).
    #[cfg(test)]
    pub fn held_buffers(&self, slot: Slot) -> usize {
        let (i, o) = (&self.ins[slot as usize], &self.outs[slot as usize]);
        o.out.capacity() + o.sending.capacity() + i.rx.capacity() + i.spans.capacity()
    }

    pub fn check_invariants(&self) {
        // Pub/Sub : autant d'entrées dans les listes que de positions dans `ByConn`, et
        // autant de positions que d'abonnements comptés par les connexions (chaque
        // position est vérifiée slot par slot plus bas).
        let mut in_lists = 0;
        let mut patterns = 0;
        let mut count = |_: &[u8], v: oxidart::space::SpaceVal<'_>| {
            let oxidart::space::SpaceVal::Subs(l) = v else { panic!("liste attendue") };
            assert!(!l.is_empty(), "liste d'abonnés vide gardée");
            in_lists += l.len();
        };
        self.art.space_walk::<Channels>(b"", &mut count);
        self.art.space_walk::<Patterns>(b"", |k, v| {
            patterns += 1;
            count(k, v)
        });
        let mut positions = 0;
        self.art.space_walk::<ByConn>(b"", |_, _| positions += 1);
        let counted: u64 = self.outs.iter().map(|o| o.subs as u64).sum();
        assert_eq!(in_lists, positions, "Pub/Sub : listes et ByConn");
        assert_eq!(positions as u64, counted, "Pub/Sub : ByConn et compteurs des connexions");
        assert_eq!(patterns, self.numpat, "PUBSUB NUMPAT");
        let mut ring_items = vec![0u32; self.bufs.count() as usize];
        let n = self.outs.len().max(self.ins.len());
        assert!(self.fresh as usize <= n && self.fresh <= self.cfg.max_conn);
        let mut in_free = vec![false; n];
        for &slot in &self.free {
            assert!(slot < self.fresh, "slot {slot} libre au-delà de fresh {}", self.fresh);
            assert!(!in_free[slot as usize], "slot {slot} deux fois libre");
            in_free[slot as usize] = true;
        }
        for s in 0..n {
            let (i, o) = (&self.ins[s], &self.outs[s]);
            let expect_free = in_free[s] || s >= self.fresh as usize;
            assert_eq!(o.mode == Mode::Free, expect_free, "slot {s} : mode {:?}", o.mode);
            assert!(o.mode == Mode::Free || o.epoch != 0, "slot {s} ouvert sans époque");
            if o.mode == Mode::Free {
                assert!(i.spans.is_empty() && o.refs == 0, "slot libre {s} encore utilisé");
                continue;
            }
            let expected = o.recv_armed as u8 + o.send_in_flight() as u8 + o.connecting as u8;
            assert_eq!(o.refs, expected, "slot {s} : refs {} pour recv {} send {}", o.refs, o.recv_armed, o.send_in_flight());
            for span in &i.spans {
                ring_items[span.bid as usize] += 1;
            }
            assert!(i.rx_ready <= i.rx.len());
            let mut n = 0;
            self.art.space_walk::<ByConn>(&(s as Slot).to_be_bytes(), |k, v| {
                let oxidart::space::SpaceVal::Pos(pos) = v else { panic!("ByConn : pas une position") };
                let (kind, name) = (k[4], &k[5..]);
                let list = if kind == SubKind::Pattern as u8 { self.art.subs_get::<Patterns>(name) } else { self.art.subs_get::<Channels>(name) };
                assert_eq!(list.get(pos as usize), Some(&sub_entry(s as Slot, o.epoch)), "slot {s} : abonnement {} mal placé", name.escape_ascii());
                n += 1;
            });
            assert_eq!(n, o.subs, "slot {s} : compteur d'abonnements");
            if o.aof_wait {
                assert!(i.spans.is_empty(), "slot {s} parqué (AOF) : l'anneau ne doit pas être retenu");
                assert!(self.aof_waiting.contains(&(s as Slot)), "slot {s} parqué (AOF) hors liste");
            }
            // coupée : sa lecture en flux est abandonnée avant la fermeture
            if o.job_pending && self.live(s as Slot) {
                assert!(i.spans.is_empty(), "slot {s} parqué : l'anneau ne doit pas être retenu");
                assert!(
                    self.conn_jobs.iter().chain(&self.stream_wait).any(|&(js, je, _)| js as usize == s && je == o.epoch),
                    "slot {s} parqué sans job"
                );
            }
            if let Some(id) = o.block_wait {
                assert!(i.spans.is_empty(), "slot {s} bloqué : l'anneau ne doit pas être retenu");
                assert!(self.blocked.contains(id), "slot {s} bloqué hors registre");
            }
            if o.repl_wait {
                assert!(i.spans.is_empty(), "slot {s} en WAIT : l'anneau ne doit pas être retenu");
                assert!(self.waiters.iter().any(|w| w.slot == s as Slot && w.epoch == o.epoch), "slot {s} en WAIT hors liste");
            }
            if i.has_work() && !o.parked() && matches!(o.mode, Mode::Normal | Mode::Closing) {
                assert!(o.ready && self.ready.contains(&(s as Slot)), "slot {s} a des frames hors de la liste prête");
            }
            assert!(o.sent <= o.sending.len());
            assert!(o.sending.is_empty() || o.seg_flight() == 0, "slot {s} : deux sends en vol");
            if let Some(q) = o.q.as_deref() {
                assert!(q.flight <= q.len, "slot {s} : send de segments au-delà de la file");
                assert_eq!(q.segs.iter().map(|g| g.len()).sum::<usize>() - q.head_off, q.len, "slot {s} : longueur de la file");
            }
            if o.link {
                assert!(!i.has_work() && !o.ready, "lien {s} : rien n'est exécuté");
                assert!(
                    self.src.as_ref().is_some_and(|src| src.links.iter().any(|l| l.slot == Some((s as Slot, o.epoch))))
                        || o.mode == Mode::Draining,
                    "lien {s} hors des cibles"
                );
            }
            assert!(
                o.holds.iter().zip(o.holds.iter().skip(1)).all(|(a, b)| a.0 <= b.0 && a.1 <= b.1)
                    && o.holds.back().is_none_or(|h| h.0 <= o.out_pos()),
                "slot {s} : réponses retenues désordonnées"
            );
            if !o.holds.is_empty() {
                assert!(self.held.contains(&(s as Slot)), "slot {s} : réponses retenues hors liste");
            }
        }
        for bid in 0..self.bufs.count() {
            assert_eq!(self.bufs.refs(bid), ring_items[bid as usize], "tampon {bid} : refs");
        }
    }
}

/// Écriture refusée après un BGSAVE en échec (texte de Redis / Valkey).
fn misconf() -> Frame {
    Frame::Error(
        "MISCONF RadixOx is configured to save snapshots, but it's currently unable to persist to disk. \
         Commands that may modify the data set are disabled, because this instance is configured to report \
         errors during writes if snapshotting fails (stop-writes-on-bgsave-error option). Please check the \
         RadixOx logs for details about the error."
            .into(),
    )
}

/// Écriture refusée après une erreur de l'AOF (texte de Valkey).
fn aof_misconf(err: &str) -> Frame {
    Frame::Error(format!("MISCONF Errors writing to the AOF file: {err}"))
}

/// `RADIXOX_GC_AUDIT=0` coupe l'audit (O(arbre) par commande) : les tests à garantie
/// temporelle (AOF `continuous`, marge de 200 ms) ne tiennent pas ce ralentissement.
#[cfg(radixox_gc_debug)]
fn gc_debug_audit_on() -> bool {
    radixox_lib::sys::env("RADIXOX_GC_AUDIT").map_or(true, |v| v != "0")
}

/// Frame en cours d'exécution, pour le message de l'audit d'unicité.
#[cfg(radixox_gc_debug)]
static GC_DEBUG_RAW: crate::mono::Mono<core::cell::RefCell<Vec<u8>>> =
    crate::mono::Mono::new(core::cell::RefCell::new(Vec::new()));

/// Avec le flux, après l'exécution d'une frame : la frame reçue, décidée avant
/// (`journal::plan`, la commande est consommée), confirmée par la réponse, qui
/// commence à `start` dans `o.out` (DURABILITY_DESIGN.md §3).
#[allow(clippy::too_many_arguments)]
fn journal_finish(
    stream: &mut Stream,
    plan: journal::Journal<'_>,
    start: usize,
    release_upto: Option<u64>,
    held: &mut Vec<Slot>,
    slot: Slot,
    o: &mut ConnOut,
    tail: Option<&SharedByte>,
    raw: &[u8],
    now: u64,
) {
    let mark = stream.end_mark();
    journal::finish(plan, &o.out[start..], tail.map(|t| t.as_slice()), raw, now, stream);
    if stream.end_mark() != mark {
        o.write_mark = stream.end_mark();
    }
    // Écriture ou lecture : elle a pu voir du non-durable (§7.5).
    if let Some(durable) = release_upto {
        let mark = stream.end_mark();
        if mark > durable {
            o.holds.push_back((o.out_at + start as u64, mark));
            if o.holds.len() == 1 {
                held.push(slot);
            }
        }
    }
}

/// Exécute une commande d'une connexion. Rend aussi la grande valeur de la réponse
/// (`exec::BIG_REPLY`), à mettre en file par l'appelant (`ConnOut::push_tail`) après le
/// journal, qui lit la réponse dans `out`.
fn run_cmd(cmd: Cmd<'_>, art: &mut OxidArt, o: &mut ConnOut, job_budget: usize) -> (After, Option<crate::exec::Tail>) {
    // Mode abonné : seules les commandes Pub/Sub, PING et QUIT passent.
    if o.subs != 0 && o.client.authed {
        match cmd {
            Cmd::Ping(msg) => {
                // RESP2 en mode abonné : [pong, message], comme Redis.
                radixox_lib::shared_frame::encode_array_len(&mut o.out, 2);
                bulk(&mut o.out, b"pong");
                bulk(&mut o.out, msg.unwrap_or(b""));
                return (After::Continue, None);
            }
            ref c if !c.allowed_in_pubsub() => {
                extend_encode(
                    &mut o.out,
                    &Frame::Error("ERR only (P)SUBSCRIBE / (P)UNSUBSCRIBE / PING / QUIT allowed in this context".into()),
                );
                return (After::Continue, None);
            }
            _ => {}
        }
    }
    let barrier = cmd.is_barrier();
    let (executed, tail) = crate::exec::with_big_tail(|| execute_into(cmd, art, &mut o.client, &mut o.out));

    let after = match executed {
        Executed::Done if barrier => After::Barrier,
        Executed::Done => After::Continue,
        Executed::Runtime(cmd) => runtime(cmd, art, o, job_budget),
    };
    (after, tail)
}

/// Audit d'unicité du GC (MEMORY_ARCH.md §16.9), après une commande : les arguments sont
/// empruntés au buffer de réception, l'arbre est seul à tenir ce qu'il garde, à part les
/// clones en cours d'envoi (segments `Shared` des files de sortie).
#[cfg(radixox_gc_debug)]
pub(super) fn gc_debug_audit(art: &mut OxidArt, outs: &Slots<ConnOut>) {
    if !gc_debug_audit_on() {
        return;
    }
    let mut held: std::collections::HashMap<usize, u32> = std::collections::HashMap::new();
    for o in outs.iter() {
        for seg in o.q.iter().flat_map(|q| q.segs.iter()) {
            let mut hold = |v: &SharedByte| *held.entry(v.as_slice().as_ptr() as usize).or_default() += 1;
            match seg {
                Seg::Shared(v) | Seg::Part(v, ..) => hold(v),
                Seg::Slices(s) => s.held().for_each(hold),
                _ => {}
            }
        }
    }
    let shared = art.gc_audit_unique_except(&|p| held.get(&(p as usize)).copied().unwrap_or(0));
    if !shared.is_empty() {
        let raw = GC_DEBUG_RAW.borrow().escape_ascii().to_string();
        radixox_lib::rx_eprintln!("radixox_gc_debug : après {raw:.300} : SharedByte partagés : {:?}", &shared[..shared.len().min(5)]);
        panic!("audit d'unicité");
    }
}

/// Commandes qui dépendent du runtime. KEYS et UNLINK s'exécutent encore d'une
/// traite (parquage + jobs : étape 4) ; Pub/Sub et saves : étapes 4–5.
/// Une tranche d'éviction `maxmemory` selon `policy` ; chaque clé évincée part dans le
/// journal comme un `DEL` (l'éviction n'est pas déterministe : l'AOF et les réplicas
/// doivent la voir) ; jamais sur un réplica.
fn evict_round(
    art: &mut OxidArt,
    mut journal: Option<&mut journal::Stream>,
    policy: crate::exec::maxmem::Policy,
    scan: u32,
    max_keys: usize,
) -> oxidart::EvictStep {
    use crate::exec::maxmem::Policy;
    let now = art.now;
    let mut del = Vec::new();
    let mut on_key = |k: &[u8]| {
        if let Some(j) = journal.as_deref_mut() {
            del.clear();
            del.extend_from_slice(b"*2\r\n$3\r\nDEL\r\n");
            radixox_lib::shared_frame::encode_bulk(&mut del, k);
            j.push(now, &del);
        }
    };
    use oxidart::Heat;
    let heat = match policy {
        Policy::AllKeysLru | Policy::VolatileLru => Heat::Lru,
        Policy::AllKeysLfu | Policy::VolatileLfu => Heat::Lfu,
        _ => Heat::None,
    };
    match policy {
        Policy::NoEviction => oxidart::EvictStep::default(),
        Policy::VolatileTtl => art.evict_for_memory(true, true, heat, scan, max_keys, &mut on_key),
        p => art.evict_for_memory(p.volatile(), false, heat, scan, max_keys, &mut on_key),
    }
}

/// Borne haute de ce qu'une écriture peut ajouter (MEMORY_ARCH.md §10.5) : deux fois sa
/// frame (valeurs, clés, en-têtes, chemins) plus 512 o par élément écrit (un à deux nœuds
/// de 128 o, ou un nœud valart). Ce que la commande calcule depuis les données s'ajoute à
/// part ([`growth_cost`]).
/// Budget d'entrée (et de sortie) dérivé de `maxmemory` : 1/32, entre 2 et 64 Mio. Il
/// est retiré de la place des données même vide ; à 1/10, 64 Mio en perdaient 13
/// (MEMORY_ARCH.md §10.6).
pub fn io_budget_for(max: u64) -> usize {
    (max / IO_BUDGET_DIV).clamp(IO_BUDGET_MIN, IO_BUDGET_MAX).min(max / IO_BUDGET_MAX_DIV) as usize
}

/// Budget d'entrée (et de sortie) : `maxmemory / IO_BUDGET_DIV`…
const IO_BUDGET_DIV: u64 = 32;
/// … borné à `[IO_BUDGET_MIN, IO_BUDGET_MAX]`…
const IO_BUDGET_MIN: u64 = 2 << 20;
const IO_BUDGET_MAX: u64 = 64 << 20;
/// … sans dépasser `maxmemory / IO_BUDGET_MAX_DIV` (limites minuscules).
const IO_BUDGET_MAX_DIV: u64 = 8;

/// Cible de l'éviction de fond : limite des données moins `1 / MAXMEM_TARGET_DIV` (2 %).
pub(super) const MAXMEM_TARGET_DIV: u64 = 50;

/// Marge d'un serveur qui a des réplicas : `maxmemory / REPLICA_MARGIN_DIV` (5 %), backlog
/// et retard toléré compris.
const REPLICA_MARGIN_DIV: u64 = 20;

/// Plus gros grain qu'une écriture admise peut charger d'un coup au registre : une tranche
/// du slab des nœuds (2 Mio) ; le pool compte par blocs de 64 Kio sous `maxmemory`.
/// Retiré de la limite des données (MEMORY_ARCH.md §10.6).
const STRICT_GRAIN: u64 = radixox_lib::pages::TRANCHE as u64 + radixox_lib::pool::BLOCK as u64;

fn write_cost(cmd: &Cmd<'_>, raw: usize) -> u64 {
    2 * raw as u64 + 512 * cmd.write_weight().max(1)
}

/// Ce qu'une écriture peut allouer au-delà de sa frame, d'après les données qu'elle lit :
/// valeur entière recopiée (APPEND, SETRANGE, l'offset compris), forme d'un bitset, résultat
/// d'un `BITOP` ou d'un `Z*STORE`. Sans lui, une frame de 40 octets passait l'admission et
/// allouait 200 Mio sous `maxmemory 64mb`.
fn growth_cost(art: &mut OxidArt, cmd: &Cmd<'_>) -> u64 {
    let mut len = |k: &[u8]| art.get_str_exp(k).ok().flatten().map_or(0, |(s, _)| s.len() as u64);
    match cmd {
        Cmd::Append { key, .. } => len(key),
        Cmd::SetRange { key, off, val } if !val.is_empty() => {
            // hors bornes : refusée sans rien allouer
            let end = u64::try_from(*off).map_or(0, |o| o.saturating_add(val.len() as u64));
            if end > radixox_lib::cmd::MAX_BULK_LEN as u64 { 0 } else { len(key).max(end) }
        }
        Cmd::SetBit { key, off, on: true } => art.setbit_cost(key, *off),
        Cmd::BitOp { op, keys, .. } => art.bitop_cost(crate::exec::bitset::op_of(*op), keys),
        Cmd::ZSetOp { op, dest: Some(_), keys, .. } => art.zsetop_store_cost(*op, keys),
        _ => 0,
    }
}

/// Commande de [`Cmd::may_grow`] qui, d'après les données, ne prendra pas de place : TTL
/// déjà posé, échéance passée (elle supprime), condition fausse, clé absente. Jamais refusée
/// à base pleine.
fn takes_no_room(art: &mut OxidArt, cmd: &Cmd<'_>) -> bool {
    use radixox_lib::cmd::{ExpireCond, GetExOp};
    let mut has_no_ttl = |k: &[u8]| art.expire_time(k) == Ok(None);
    match cmd {
        Cmd::Expire { key, .. } => !has_no_ttl(key),
        // sans TTL : `XX` et `GT` ne font rien
        Cmd::ExpireOpt { cond: ExpireCond::Xx | ExpireCond::Gt, .. } => true,
        Cmd::ExpireOpt { key, at, .. } | Cmd::GetEx { key, op: Some(GetExOp::At(at)) } => {
            !has_no_ttl(key) || at.resolve(art.now).is_none_or(|(_, passed)| passed)
        }
        Cmd::Rename { src, dst, nx } => {
            src == dst || art.expire_time(src).is_err() || *nx && art.expire_time(dst).is_ok()
        }
        _ => false,
    }
}

fn runtime(cmd: Cmd<'_>, art: &mut OxidArt, o: &mut ConnOut, job_budget: usize) -> After {
    match cmd {
        Cmd::Quit => {
            extend_encode(&mut o.out, &resp_ok());
            After::Close
        }
        // Une première tranche tout de suite : un petit KEYS ou un UNLINK de clés
        // exactes répond sans parquer la connexion.
        Cmd::Keys(pattern) => {
            let mut job = KeysJob::new(pattern);
            if job.step(art, job_budget) == Step::Done {
                ConnJob::Keys(job).respond(&mut o.out);
                return After::Continue;
            }
            // sous `maxmemory` : en flux, la réponse n'est jamais tenue entière
            After::Park(ConnJob::Keys(if crate::exec::strict() { job.into_stream() } else { job }))
        }
        Cmd::Unlink(keys) => {
            let mut job = ConnJob::Unlink(UnlinkJob::start(art, &keys));
            if job.step(art, job_budget) == Step::Done {
                job.respond(&mut o.out);
                return After::Continue;
            }
            After::Park(job)
        }
        Cmd::FlushDb => {
            let job = FlushJob::start(art);
            extend_encode(&mut o.out, &resp_ok());
            After::Background(job)
        }
        // Dépendent d'une save en cours : traitées par le cœur (`finish_frame`).
        Cmd::BgSave => After::BgSave,
        Cmd::BgSaveReserve(n) => After::BgSaveReserve(n),
        Cmd::Config(args) => After::Config(args.iter().map(|a| a.to_vec()).collect()),
        Cmd::BgRewriteAof => After::BgRewriteAof,
        Cmd::Save => After::Save,
        Cmd::LastSave => After::LastSave,
        Cmd::Info => After::Info,
        Cmd::Subscribe(ch) => After::Subscribe(ch.into_iter().collect()),
        Cmd::PSubscribe(p) => After::PSubscribe(p.into_iter().collect()),
        Cmd::PUnsubscribe(p) => After::PUnsubscribe(p.into_iter().collect()),
        Cmd::Pubsub(c) => After::Pubsub(c),
        Cmd::Unsubscribe(ch) => After::Unsubscribe(ch.into_iter().collect()),
        Cmd::Publish { channel, message } => After::Publish { channel, message },
        Cmd::DebugDigest(at) => {
            let d = art.content_digest(at.unwrap_or(art.now)).value();
            bulk(&mut o.out, format!("{d:08x}").as_bytes());
            After::Continue
        }
        Cmd::Replicate(radixox_lib::cmd::Replicate::Start { host, port, auth }) => {
            After::Replicate { host: String::from_utf8_lossy(host).into_owned(), port, auth: auth.map(<[u8]>::to_vec) }
        }
        Cmd::Replicate(radixox_lib::cmd::Replicate::Stop { host, port }) => {
            After::ReplicateStop { host: String::from_utf8_lossy(host).into_owned(), port }
        }
        Cmd::ReplicaOf(None) => After::ReplicaOfNoOne,
        Cmd::ReplicaOf(Some(_)) => {
            extend_encode(
                &mut o.out,
                &Frame::Error(
                    "ERR RadixOx replication is pushed by the primary: run REPLICATE <host> <port> on the primary"
                        .into(),
                ),
            );
            After::Continue
        }
        Cmd::RxHello(h) => After::RxHello {
            replid: h.replid.to_vec(),
            epoch: h.epoch,
            now: h.now,
            maxmemory: h.maxmemory,
            prev: h.prev.map(|(id, seq)| (id.to_vec(), seq)),
        },
        Cmd::RxLoad(radixox_lib::cmd::RxLoad::Begin { seq, offset }) => After::RxLoadBegin { seq, offset },
        Cmd::RxLoad(radixox_lib::cmd::RxLoad::Data(d)) => After::RxLoadData(d.to_vec()),
        Cmd::RxLoad(radixox_lib::cmd::RxLoad::End(len)) => After::RxLoadEnd(len),
        Cmd::RxBlock(b) => After::RxBlock(b.to_vec()),
        Cmd::RxTick(now) => After::RxTick(now),
        Cmd::Wait { replicas, timeout_ms } => After::Wait { replicas, timeout_ms },
        Cmd::Shutdown { abort: true, .. } => {
            extend_encode(&mut o.out, &Frame::Error("ERR No shutdown in progress.".into()));
            After::Continue
        }
        Cmd::Shutdown { save, force, .. } => After::Shutdown { save, force },
        // Bloquantes : servies tout de suite si une clé a de quoi, sinon inscrites (§14.3).
        Cmd::BPop { keys, right, timeout } => match crate::exec::list::try_bpop(art, &keys, right) {
            Some(f) => {
                extend_encode(&mut o.out, &f);
                After::Continue
            }
            None => After::Block(block::Block {
                keys: keys.iter().map(SharedByte::from_slice).collect(),
                kind: block::Kind::Pop { right },
                timeout,
            }),
        },
        Cmd::BLMove { src, dst, from_right, to_right, timeout } => {
            match crate::exec::list::try_blmove(art, src, dst, from_right, to_right) {
                Some(f) => {
                    extend_encode(&mut o.out, &f);
                    After::Continue
                }
                None => After::Block(block::Block {
                    keys: core::iter::once(SharedByte::from_slice(src)).collect(),
                    kind: block::Kind::Move { dst: SharedByte::from_slice(dst), from_right, to_right },
                    timeout,
                }),
            }
        }
        Cmd::BZPop { keys, max, timeout } => match crate::exec::try_bzpop(art, &keys, max) {
            Some(f) => {
                extend_encode(&mut o.out, &f);
                After::Continue
            }
            None => After::Block(block::Block {
                keys: keys.iter().map(SharedByte::from_slice).collect(),
                kind: block::Kind::ZPop { max },
                timeout,
            }),
        },
        _ => unreachable!("commande sans dépendance au runtime"),
    }
}
