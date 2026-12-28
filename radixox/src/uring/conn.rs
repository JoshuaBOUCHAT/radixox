//! État d'une connexion, coupé en deux pour l'emprunteur (RUNTIME_ARCH.md §4.3) :
//! [`ConnIn`] (frames reçues, empruntées en lecture pendant l'exécution) et
//! [`ConnOut`] (réponses, envoi, mode, mutables pendant l'exécution).

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::collections::VecDeque;
use radixox_lib::sys::Instant;

use radixox_lib::shared_byte::SharedByte;
use radixox_lib::virtual_vec::VirtualVec;

use crate::exec::Tail;
use crate::exec::client::Client;
use crate::exec::slices::Slices;

use super::bufs::Bid;

/// Table des connexions, indexée par slot (MEMORY_ARCH.md §20.3) : `max_conn` cases
/// réservées en virtuel, initialisées seulement jusqu'au plus haut slot servi (rien de
/// résident au démarrage), pages rendues au-delà du plus haut slot ouvert
/// ([`Slots::shrink`]).
///
/// Une case au-delà de la partie initialisée **se lit comme une case libre** (`fill`) : les
/// registres qui gardent des (slot, époque) périmés (abonnés, bloqués, jobs…) les testent
/// sans savoir si la table a rétréci ; aucune époque vivante n'est celle de `fill` (0,
/// jamais attribuée). Écrire une telle case l'initialise (et toutes celles d'avant), libre.
pub struct Slots<T> {
    v: VirtualVec<T>,
    fill: T,
    init: fn() -> T,
}

impl<T> Slots<T> {
    pub fn new(cap: usize, init: fn() -> T) -> Self {
        let v = VirtualVec::new(cap).expect("réservation de la table des connexions");
        Self { v, fill: init(), init }
    }

    /// Cases initialisées.
    #[inline]
    pub fn len(&self) -> usize {
        self.v.len()
    }

    /// Cases initialisées, dans l'ordre des slots.
    pub fn iter(&self) -> core::slice::Iter<'_, T> {
        self.v.iter()
    }

    pub fn iter_mut(&mut self) -> core::slice::IterMut<'_, T> {
        self.v.iter_mut()
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, n: usize) {
        while self.v.len() < n {
            self.v.push((self.init)());
        }
    }

    /// Ramène la partie initialisée à `len` cases et rend les pages entières au-delà.
    pub fn shrink(&mut self, len: usize) {
        self.v.truncate(len);
        self.v.release();
    }

    /// Octets comptés au registre des pages.
    pub fn charged(&self) -> usize {
        self.v.charged()
    }
}

impl<T> core::ops::Index<usize> for Slots<T> {
    type Output = T;
    #[inline]
    fn index(&self, i: usize) -> &T {
        if i < self.v.len() {
            &self.v[i]
        } else {
            debug_assert!(i < self.v.capacity(), "slot {i} hors de la table");
            &self.fill
        }
    }
}

impl<T> core::ops::IndexMut<usize> for Slots<T> {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut T {
        if i >= self.v.len() {
            self.grow(i + 1);
        }
        &mut self.v[i]
    }
}

/// Morceau reçu, pas encore exécuté (RUNTIME_ARCH.md §5.4) : des octets bruts
/// dans un tampon de l'anneau, découpés en frames seulement à l'exécution,
/// fenêtre par fenêtre (une seule passe, juste avant d'exécuter).
#[derive(Debug, Clone, Copy)]
pub struct Span {
    pub bid: Bid,
    pub off: u32,
    pub len: u32,
}

/// Octets de `rx` : un `Vec` dont le début consommé n'est recopié par-dessus que lorsqu'il
/// en fait au moins la moitié. Un pipeline reçu derrière une commande parquée attend ici et
/// s'exécute frame par frame : décaler tout le reste à chaque frame serait quadratique.
#[derive(Default)]
pub struct RxBuf {
    v: Vec<u8>,
    /// `v[..off]` : déjà consommé.
    off: usize,
}

impl core::ops::Deref for RxBuf {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        &self.v[self.off..]
    }
}

impl RxBuf {
    pub fn extend_from_slice(&mut self, d: &[u8]) {
        self.v.extend_from_slice(d);
    }

    /// Consomme les `n` premiers octets.
    pub fn advance(&mut self, n: usize) {
        self.off += n;
        assert!(self.off <= self.v.len());
        if self.off >= self.v.len() - self.off {
            self.compact();
        }
    }

    pub fn truncate(&mut self, len: usize) {
        self.v.truncate(self.off + len);
    }

    pub fn clear(&mut self) {
        self.v.clear();
        self.off = 0;
    }

    pub fn reserve_exact(&mut self, more: usize) {
        self.compact();
        self.v.reserve_exact(more);
    }

    pub fn capacity(&self) -> usize {
        self.v.capacity()
    }

    fn compact(&mut self) {
        self.v.drain(..self.off);
        self.off = 0;
    }
}

#[derive(Default)]
pub struct ConnIn {
    /// Morceaux en attente, dans l'ordre (un refcount de tampon par span).
    pub spans: VecDeque<Span>,
    /// Frame coupée entre deux morceaux, reconstituée ici (cas des frontières).
    pub rx: RxBuf,
    /// `rx[..rx_ready]` est une frame complète prête à exécuter (0 : aucune).
    pub rx_ready: usize,
    /// `rx` a changé et peut contenir une frame complète : à réexaminer.
    pub rx_check: bool,
    /// Flux invalide : l'erreur est à répondre, puis la connexion se ferme.
    pub proto_err: Option<&'static str>,
    /// La suite du flux est ignorée (fermeture en cours, erreur de protocole).
    pub broken: bool,
    /// Taille de `rx` déjà comptée dans le total d'entrée du cœur (`account_rx`).
    pub rx_counted: usize,
    /// `rx_counted` est compté dans `Core::rx_held` : la connexion attend le serveur (parquée,
    /// ou frame complète en tête), pas la suite d'une frame.
    pub rx_held: bool,
    /// Réception suspendue par le budget global d'entrée (RUNTIME_ARCH.md §5.3) : pas
    /// réarmée tant que le total n'est pas redescendu.
    pub throttled: bool,
    /// Frame en cours plus grosse que ce que le budget d'entrée laisse attendre, admise
    /// parce qu'elle tient dans la mémoire libre : pas suspendue jusqu'à sa fin.
    pub oversize: bool,
    /// Même cas, mais elle ne tient pas : `-OOM` puis fermeture au prochain relevé.
    pub refused: bool,
    /// Relancée seule pendant une pause d'entrée pour finir sa frame coupée (la place
    /// tenue par les frames coupées ne se libère qu'en les finissant) : pas suspendue
    /// jusqu'à la fin de cette frame.
    pub let_through: bool,
}

impl ConnIn {
    /// Il y a de quoi exécuter sans attendre de nouvelles données.
    pub fn has_work(&self) -> bool {
        self.rx_ready > 0 || self.rx_check || !self.spans.is_empty() || self.proto_err.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Slot libre.
    Free,
    Normal,
    /// Fin propre (QUIT, EOF du client, erreur de protocole) : plus de
    /// lecture ; ce qui est déjà reçu est exécuté, les réponses partent, puis
    /// `Draining`.
    Closing,
    /// Fin : rien n'est plus exécuté ni soumis ; `CLOSE` quand `refs == 0`.
    Draining,
}

pub struct ConnOut {
    pub mode: Mode,
    /// Neuve à chaque accept (compteur global du cœur, jamais 0 ;
    /// 0 = case jamais ouverte) : marque les inscriptions des registres (§4.3).
    pub epoch: u32,
    /// Opérations noyau en vol qui désignent ce slot (§4.2).
    pub refs: u8,
    pub recv_armed: bool,
    pub recv_cancelled: bool,
    /// Réponses en cours d'accumulation : la fin du flux de sortie, après `segs`.
    pub out: Vec<u8>,
    /// Position de `out[0]` dans le flux de sortie de la connexion (octets mis en file
    /// depuis l'ouverture) : les réponses retenues (`holds`) y sont repérées.
    pub out_at: u64,
    /// Tampon en vol, chemin d'un seul tampon (vide : pas de send en vol de ce genre).
    /// Le noyau le lit par pointeur jusqu'au CQE : jamais modifié pendant ce temps. Il
    /// précède `segs` et `out` dans le flux.
    pub sending: Vec<u8>,
    /// Octets de `sending` déjà envoyés (filet de sécurité si un envoi rend
    /// moins que demandé malgré `MSG_WAITALL`).
    pub sent: usize,
    /// File de segments scellés (RUNTIME_ARCH.md §6.2 quinquies), entre `sending` et
    /// `out` dans le flux. Allouée à la demande, rendue dès qu'elle est vide : une
    /// connexion de petites réponses ne paie qu'un pointeur (`ConnOut` reste sur 4 lignes
    /// de cache ; en ligne, la file coûtait 3 % de débit, mesuré).
    pub q: Option<Box<SegQ>>,
    pub send_cancelled: bool,
    /// Aucun envoi depuis le dernier relevé (`out_check`, 100 ms) : au relevé suivant,
    /// si elle n'a toujours rien à faire, ses tampons sont rendus (RUNTIME_ARCH.md
    /// §6.2 quinquies). Remis à faux par chaque `send`.
    pub quiet: bool,
    pub client: Client,
    /// Dans la liste des connexions sales du tour.
    pub dirty: bool,
    /// Dans la liste des connexions qui ont des frames en attente.
    pub ready: bool,
    /// Tour de lot où la connexion a exécuté une barrière (§2.1).
    pub stop_turn: u64,
    /// Dernière réception (balayage d'inactivité).
    pub last_active: Instant,
    /// Connexion parquée (§7) : un job travaille pour elle ; elle n'est plus
    /// tirée, ce qu'elle reçoit attend dans `rx`, elle reprend à la réponse.
    pub job_pending: bool,
    /// Écrivain parqué : le flux de l'AOF a trop de retard sur le disque
    /// (DURABILITY_DESIGN.md §7.6). Comme `job_pending` : plus tirée, ce
    /// qu'elle reçoit attend dans `rx`.
    pub aof_wait: bool,
    /// Écriture en attente du GC sous `maxmemory` depuis cet instant (parquée comme un
    /// écrivain AOF) : `-OOM` passé `MEM_WAIT_MAX` (MEMORY_ARCH.md §10.6).
    pub mem_wait_since: Option<Instant>,
    /// Part du coût de l'écriture en attente lue dans les données (`growth_cost`).
    pub mem_wait_growth: u64,
    /// `WAIT` : parquée jusqu'à ce que assez de réplicas aient acquitté sa
    /// dernière écriture (DURABILITY_DESIGN.md §10.6), comme `aof_wait`.
    pub repl_wait: bool,
    /// Commande bloquante (BLPOP, BLMOVE, BZPOPMIN…) en attente : son inscription
    /// dans le registre (`core::block`), comme `repl_wait`. Le producteur qui la
    /// sert la remet à `None` et écrit la réponse.
    pub block_wait: Option<u64>,
    /// Offset du flux atteint par la dernière écriture journalisée de la
    /// connexion (marque du §7.5) : ce que `WAIT` attend des réplicas.
    pub write_mark: u64,
    /// Réponses retenues jusqu'au fsync qui les couvre (`appendfsync always`,
    /// DURABILITY_DESIGN.md §7.5) : (début de la réponse dans le flux, cf. `out_at`,
    /// marque). Rien à partir du premier début retenu ne part (ordre des réponses).
    pub holds: alloc::collections::VecDeque<(u64, u64)>,
    /// Abonnements (canaux + motifs) ; non nul = mode abonné. Les abonnements eux-mêmes
    /// sont dans l'arbre (`ByConn`, ROOTS_DESIGN.md §5.2).
    pub subs: u32,
    /// Depuis quand `out` dépasse la limite souple des abonnés.
    pub over_soft: Option<Instant>,
    /// Lien sortant de réplication (DURABILITY_DESIGN.md §10) : ce qu'il reçoit
    /// sont des réponses de la cible, lues par le cœur, jamais exécutées.
    pub link: bool,
    /// `connect` en vol (lien sortant).
    pub connecting: bool,
    /// Part du budget de sortie réservée sous `maxmemory` (`Core::out_unit`) : prise avant
    /// de tirer des commandes, rendue quand tout est envoyé (MEMORY_ARCH.md §10.6).
    pub out_res: u64,
    /// Part de `out_res` prise pour une grosse réponse (`exec::reply_buf`) : une à la fois
    /// par connexion.
    pub out_extra: u64,
    /// Parquée (`aof_wait`) en attendant de la place dans le budget de sortie.
    pub out_wait: bool,
    /// Dernier progrès de la sortie tant que `out_res` est tenue (prise, envoi fini).
    pub out_progress: Instant,
}

impl ConnOut {
    pub fn free() -> Self {
        Self {
            mode: Mode::Free,
            epoch: 0,
            refs: 0,
            recv_armed: false,
            recv_cancelled: false,
            out: Vec::new(),
            out_at: 0,
            sending: Vec::new(),
            sent: 0,
            q: None,
            send_cancelled: false,
            quiet: false,
            // Remplacé à l'accept (`Client::new` consomme un CLIENT ID).
            client: Client { authed: false, id: 0, name: None },
            dirty: false,
            ready: false,
            stop_turn: u64::MAX,
            last_active: Instant::now(),
            job_pending: false,
            aof_wait: false,
            mem_wait_since: None,
            mem_wait_growth: 0,
            repl_wait: false,
            block_wait: None,
            write_mark: 0,
            holds: Default::default(),
            subs: 0,
            over_soft: None,
            link: false,
            connecting: false,
            out_res: 0,
            out_extra: 0,
            out_wait: false,
            out_progress: Instant::now(),
        }
    }

    /// Parquée : plus tirée, ce qu'elle reçoit attend dans `rx` (job, AOF
    /// en retard, `WAIT`, commande bloquante).
    pub fn parked(&self) -> bool {
        self.job_pending || self.aof_wait || self.repl_wait || self.block_wait.is_some()
    }

    /// Octets de sortie en attente : `out`, le send en vol, les segments, chacun en
    /// entier (limite par client : un abonné qui ne lit pas tient ses trames vivantes,
    /// partagées ou pas).
    pub fn pending_out(&self) -> usize {
        self.out.len() + self.sending.len() + self.segs_len()
    }

    /// Mémoire réellement tenue par la sortie (budget global) : un segment partagé compte
    /// pour sa part (`len / rc`), une trame Pub/Sub tenue par N abonnés une seule fois en
    /// tout (RUNTIME_ARCH.md §6.2 quinquies).
    pub fn pending_out_real(&self) -> usize {
        let segs = self.q.as_ref().map_or(0, |q| {
            let all: usize = q
                .segs
                .iter()
                .map(|s| match s {
                    Seg::Shared(v) => v.len() / v.rc().max(1) as usize,
                    // les valeurs référencées sont dans la base, déjà au registre
                    Seg::Slices(s) => s.own_bytes(),
                    s => s.len(),
                })
                .sum();
            all.saturating_sub(q.head_off)
        });
        self.out.len() + self.sending.len() + segs
    }

    /// Octets des segments pas encore envoyés.
    #[inline]
    pub fn segs_len(&self) -> usize {
        self.q.as_ref().map_or(0, |q| q.len)
    }

    /// Octets de segments du send en vol (0 : aucun).
    #[inline]
    pub fn seg_flight(&self) -> usize {
        self.q.as_ref().map_or(0, |q| q.flight)
    }

    #[inline]
    pub fn send_in_flight(&self) -> bool {
        !self.sending.is_empty() || self.seg_flight() > 0
    }

    /// Des segments attendent.
    #[inline]
    pub fn has_segs(&self) -> bool {
        self.q.as_ref().is_some_and(|q| !q.segs.is_empty())
    }

    /// Rien à envoyer : ni `out`, ni segments en attente.
    #[inline]
    pub fn nothing_to_send(&self) -> bool {
        self.out.is_empty() && !self.has_segs()
    }

    /// Position dans le flux de la fin de `out` : où commence la prochaine réponse.
    #[inline]
    pub fn out_pos(&self) -> u64 {
        self.out_at + self.out.len() as u64
    }

    /// Scelle `out` (s'il n'est pas vide) en segment, puis met `seg` en file après lui.
    pub fn push_seg(&mut self, seg: Seg) {
        let n = seg.len();
        if n == 0 {
            return;
        }
        self.seal();
        let q = self.q.get_or_insert_with(Box::default);
        self.out_at += n as u64;
        q.len += n;
        q.segs.push_back(seg);
    }

    /// `out` devient un segment (le suivant écrit dans un `out` neuf).
    pub fn seal(&mut self) {
        if self.out.is_empty() {
            return;
        }
        let v = core::mem::take(&mut self.out);
        let q = self.q.get_or_insert_with(Box::default);
        self.out_at += v.len() as u64;
        q.len += v.len();
        q.segs.push_back(Seg::Owned(v));
    }

    /// Grande valeur d'une réponse (`exec::BIG_REPLY`) : `out` finit par son en-tête
    /// `$len` ; la valeur part de l'arbre sans copie, son `\r\n` suit dans `out`.
    /// Réponse en tranches : entière dans son segment.
    pub fn push_tail(&mut self, t: Tail) {
        self.push_seg(match t {
            Tail::Value(v) => Seg::Shared(v),
            Tail::Part { val, from, len } => Seg::Part(val, from, len),
            Tail::Slices(s) => return self.push_seg(Seg::Slices(s)),
        });
        self.out.extend_from_slice(b"\r\n");
    }

    /// Les réponses retenues dont la marque est couverte par `upto` (offset durable)
    /// sont libérées ; rend la position du flux où l'envoi doit s'arrêter (`u64::MAX` :
    /// rien n'est retenu).
    #[inline]
    pub fn send_limit(&mut self, upto: Option<u64>) -> u64 {
        if let Some(upto) = upto {
            while self.holds.front().is_some_and(|&(_, m)| m <= upto) {
                self.holds.pop_front();
            }
        }
        self.holds.front().map_or(u64::MAX, |&(start, _)| start)
    }

    /// Aplatit la tête de la file dans `sending` (vide : pas de send en vol), jusqu'à la
    /// position `limit` du flux et `max` octets : un `out` scellé en tête y passe sans
    /// copie, les petits segments suivants (< [`COPY_MAX`]) y sont recopiés et relâchés
    /// aussitôt. Rend les octets mis dans `sending` (0 : la tête est un gros segment).
    ///
    /// Le noyau copie un iovec de 128 o cinq fois plus cher qu'un tampon contigu
    /// (`_copy_from_iter`, profil fanout-100 du 2026-12-12) : les petites trames partagées
    /// partent copiées, seules les grosses restent des iovecs.
    pub fn flatten_head(&mut self, limit: u64, max: usize) -> usize {
        debug_assert!(self.sending.is_empty());
        let at = self.out_at;
        let Some(q) = self.q.as_deref_mut() else { return 0 };
        // Un gros segment juste derrière la tête (en-tête `$len` d'une grosse valeur) : tout en
        // un `sendmsg` plutôt qu'un envoi de quelques octets, puis la valeur au suivant.
        if q.segs.get(1).is_some_and(Seg::by_iovec) {
            return 0;
        }
        let mut pos = at - q.len as u64;
        let mut n = 0;
        while let Some(seg) = q.segs.front() {
            if pos >= limit || matches!(seg, Seg::Slices(_)) {
                break;
            }
            let len = seg.bytes().len() - q.head_off;
            let take = len.min((limit - pos).min(usize::MAX as u64) as usize);
            let movable = n == 0 && q.head_off == 0 && take == len && matches!(seg, Seg::Owned(_));
            if movable {
                let Some(Seg::Owned(v)) = q.segs.pop_front() else { unreachable!() };
                // le tampon chaud vide de `sending` repasse à `out` s'il n'en a plus
                let old = core::mem::replace(&mut self.sending, v);
                if self.out.capacity() == 0 {
                    self.out = old;
                }
            } else {
                if len >= COPY_MAX || n + take > max {
                    break;
                }
                self.sending.extend_from_slice(&seg.bytes()[q.head_off..q.head_off + take]);
                if take == len {
                    q.segs.pop_front();
                    q.head_off = 0;
                } else {
                    q.head_off += take;
                }
            }
            q.len -= take;
            n += take;
            pos += take as u64;
            if take < len {
                break;
            }
        }
        n
    }

    /// Position dans le flux du premier octet de la file de segments.
    pub fn segs_at(&self) -> u64 {
        self.out_at - self.q.as_deref().map_or(0, |q| q.len as u64)
    }

    /// Prépare le send de la tête de la file jusqu'à la position `limit` du flux (au plus
    /// [`IOV_MAX`] iovecs, en-tête `msghdr` compris) ; rend les octets couverts (0 : rien
    /// ne peut partir).
    pub fn fill_iov(&mut self, limit: u64) -> usize {
        let at = self.out_at;
        let Some(q) = self.q.as_deref_mut() else { return 0 };
        let mut pos = at - q.len as u64;
        let mut total = 0;
        let mut off = q.head_off;
        q.iov.clear();
        for seg in &q.segs {
            if q.iov.len() == IOV_MAX || pos >= limit {
                break;
            }
            let iov = &mut q.iov;
            // `false` : plus de place, ou limite atteinte
            let mut add = |b: &[u8]| {
                if iov.len() == IOV_MAX || pos >= limit {
                    return false;
                }
                let take = b.len().min((limit - pos).min(usize::MAX as u64) as usize);
                iov.push(IoVec { base: b.as_ptr() as usize, len: take });
                total += take;
                pos += take as u64;
                take == b.len()
            };
            let whole = match seg {
                // tient sa propre position de lecture : `head_off` reste à 0
                Seg::Slices(s) => s.pieces().all(&mut add),
                seg => add(&seg.bytes()[off..]),
            };
            off = 0;
            if !whole {
                break;
            }
        }
        q.msg = MsgHdr { iov: q.iov.as_ptr() as usize, iovlen: q.iov.len(), ..MsgHdr::default() };
        q.flight = total;
        total
    }

    /// CQE d'un send de segments qui a envoyé `n` octets : les segments finis sont rendus
    /// (clones relâchés, tampons de job démappés), la file aussi si elle est vide. Rend
    /// les octets qui restaient du send (envoi partiel).
    pub fn segs_sent(&mut self, n: usize) -> usize {
        let q = self.q.as_deref_mut().expect("CQE de segments sans file");
        let left = q.flight.saturating_sub(n);
        let mut n = n.min(q.flight);
        q.flight = 0;
        q.len -= n;
        while n > 0 {
            let head = q.segs.front_mut().expect("segments envoyés au-delà de la file");
            let seg = head.len() - q.head_off;
            if n < seg {
                match head {
                    Seg::Slices(s) => s.advance(n),
                    _ => q.head_off += n,
                }
                break;
            }
            n -= seg;
            q.head_off = 0;
            q.segs.pop_front();
        }
        // Vide : rendue (gardée, la file de 5 000 abonnés pesait 310 Mo au lieu de 58).
        if q.segs.is_empty() {
            self.q = None;
        }
        left
    }

    /// Tout ce qui est en file est oublié (fermeture : plus rien en vol).
    pub fn clear_segs(&mut self) {
        self.q = None;
    }
}

/// File de segments d'une connexion, et l'état de son send en vol.
#[derive(Default)]
pub struct SegQ {
    pub segs: VecDeque<Seg>,
    /// Octets du segment de tête déjà envoyés.
    pub head_off: usize,
    /// Octets pas encore envoyés.
    pub len: usize,
    /// Octets du send en vol (0 : pas de send de segments en vol).
    pub flight: usize,
    /// iovecs du send en vol (le noyau les lit jusqu'au CQE).
    pub iov: Vec<IoVec>,
    /// En-tête du `SENDMSG` en vol (pointe sur `iov`) ; la boîte ne bouge pas.
    pub msg: MsgHdr,
}

/// Segment recopié à l'envoi en dessous de cette taille, iovec au-delà (provisoire : à
/// mesurer, RUNTIME_ARCH.md §6.2 quinquies).
pub const COPY_MAX: usize = 4 << 10;

/// Au plus tant d'octets aplatis par envoi : assez pour qu'un abonné rapide vide son
/// retard d'un coup (à 64 Kio, plafonné par l'aller-retour, il décrochait), assez peu pour
/// qu'un abonné bloqué n'épingle pas une copie de toute sa file.
pub const FLAT_MAX: usize = 1 << 20;

/// Au plus `UIO_MAXIOV` iovecs par `sendmsg` (au-delà `EINVAL`) : la suite part au CQE.
pub const IOV_MAX: usize = 1024;

/// `struct iovec`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoVec {
    pub base: usize,
    pub len: usize,
}

/// `struct msghdr` (Linux, 64 bits), sans adresse ni données de contrôle.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MsgHdr {
    pub name: usize,
    pub namelen: u32,
    pub iov: usize,
    pub iovlen: usize,
    pub control: usize,
    pub controllen: usize,
    pub flags: i32,
}

/// Segment scellé de la file de sortie (RUNTIME_ARCH.md §6.2 quinquies).
pub enum Seg {
    /// Un `out` scellé (avant un segment partagé).
    Owned(Vec<u8>),
    /// Valeur de l'arbre ou trame Pub/Sub, tenue par clone jusqu'à son envoi : le GC
    /// recopie ce qu'il trouve partagé (MEMORY_ARCH.md §8.4), ces octets ne bougent pas.
    Shared(SharedByte),
    /// Partie d'une valeur (GETRANGE) : début, longueur.
    Part(SharedByte, usize, usize),
    /// Réponse en tranches (DURABILITY_DESIGN.md §17.7).
    Slices(Box<Slices>),
    /// Grosse réponse d'un job (KEYS, LRANGE…) : tampon, début de la réponse dedans
    /// (MEMORY_ARCH.md §18.11).
    Big(radixox_lib::big_buf::BigBuf, usize),
}

impl Seg {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Seg::Owned(v) => v,
            Seg::Shared(v) => v.as_slice(),
            Seg::Part(v, from, len) => &v.as_slice()[*from..from + len],
            Seg::Big(b, at) => &b.as_slice()[*at..],
            Seg::Slices(_) => unreachable!("tranches : lues par `pieces`"),
        }
    }

    /// Octets du segment ; en tranches, ceux qui restent à envoyer.
    pub fn len(&self) -> usize {
        match self {
            Seg::Slices(s) => s.len(),
            s => s.bytes().len(),
        }
    }

    /// Part par iovec, jamais recopié.
    fn by_iovec(&self) -> bool {
        matches!(self, Seg::Slices(_)) || self.len() >= COPY_MAX
    }
}

impl crate::exec::jobs::StreamOut for ConnOut {
    fn buf(&mut self) -> &mut Vec<u8> {
        &mut self.out
    }

    fn value(&mut self, v: &SharedByte) {
        if v.len() < COPY_MAX {
            return radixox_lib::shared_frame::encode_bulk(&mut self.out, v);
        }
        self.out.extend_from_slice(format!("${}\r\n", v.len()).as_bytes());
        self.push_tail(Tail::Value(v.clone()));
    }

    fn pending(&self) -> usize {
        self.pending_out()
    }
}
