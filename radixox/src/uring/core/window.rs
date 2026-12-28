//! Une fenêtre d'exécution (`Core::exec_window`, RUNTIME_ARCH.md §8bis) : au plus
//! `width` frames des connexions tirées par `run_batch`, en cinq temps :
//!
//! 1. [`collect_frames`] découpe les frames dans `rx` et dans le morceau de tête de chaque
//!    connexion, et note dans un [`Plan`] ce qui a été pris ;
//! 2. [`Gate`] : ce que la fenêtre décide une fois pour toutes (réplica, MISCONF, plafond
//!    du flux, `maxmemory`) ;
//! 3. [`Amac`] : les séries de frames qui descendent ensemble en AMAC ;
//! 4. [`Exec::run`] exécute dans l'ordre : chemin AMAC ([`Exec::exec_hinted`]) ou chemin
//!    normal ([`Exec::exec_normal`], qui appelle `run_cmd`) ;
//! 5. `Core::commit_window` avance dans les morceaux d'après les plans et les arrêts, puis
//!    applique les suites (`finish_frame`).
//!
//! Les frames empruntent `ins` et `bufs` : de 1 à 4, rien ne passe par `&mut Core`, les
//! champs sont empruntés séparément dans [`Exec`].

#[allow(unused_imports)]
use crate::prelude::*;
use core::mem::MaybeUninit;

use oxidart::OxidArt;
use radixox_lib::cmd::{Cmd, Parse};
use radixox_lib::shared_frame::{SharedFrame as Frame, extend_encode};
use radixox_lib::small_vec::SmallVec;
use core::time::Duration;
use radixox_lib::sys::Instant;

use crate::exec::autosave::Persistence;
use crate::exec::journal::{self, Stream};

use super::super::bufs::BufPool;
use super::super::conn::{ConnIn, ConnOut, RxBuf, Slots};
use super::{
    After, Batch, Config, Core, Fixed, MAXMEM_SCAN, Slot, Window, aof_misconf, block, evict_round, repl,
    journal_finish, misconf, produced_key, run_cmd, stops_window, takes_no_room, write_cost, growth_cost,
};
#[cfg(radixox_gc_debug)]
use super::GC_DEBUG_RAW;

/// Largeur maximale d'une fenêtre.
const B: usize = oxidart::PREFETCH_BATCH;

/// Ce que la fenêtre a pris à une connexion.
struct Plan {
    slot: Slot,
    /// La frame de `rx` en fait partie.
    from_rx: bool,
    /// Octets consommés dans le morceau de tête.
    consumed: u32,
    /// Le morceau de tête finit par une frame incomplète.
    tail: bool,
    err: Option<&'static str>,
}

/// Une frame de la fenêtre.
struct Item<'f> {
    slot: Slot,
    cmd: Cmd<'f>,
    /// Octets de la frame.
    raw: &'f [u8],
    /// Fin de la frame dans le morceau de tête ; `None` : la frame de `rx`.
    end: Option<u32>,
}

/// Une frame sans sa commande, passée à côté de la `Cmd` à l'exécution : la `Cmd` va
/// directement de `frames` à celle qui la consomme, sans recopie d'un `Item` entier (une
/// copie de 136 o par frame, mesurée : +60 instructions par commande en p32).
#[derive(Clone, Copy)]
struct At<'f> {
    slot: Slot,
    raw: &'f [u8],
    end: Option<u32>,
}

impl At<'_> {
    /// Début de la frame dans le morceau de tête (`None` : la frame de `rx`) : ce qui reste
    /// à lire quand elle est arrêtée avant d'être exécutée.
    fn start(&self) -> Option<u32> {
        self.end.map(|e| e - self.raw.len() as u32)
    }
}

/// Ce que la fenêtre décide une fois, avant la première frame.
struct Gate {
    /// Réplica : les écritures des clients sont refusées (§10.1).
    read_only: bool,
    /// `always` : les réponses attendent le fsync qui couvre leur marque.
    release_upto: Option<u64>,
    /// Écritures refusées : BGSAVE en échec, AOF en erreur (§7.7).
    refuse_writes: Option<Frame>,
    /// Flux trop en retard sur le disque : les écrivains attendent (§7.6).
    over_cap: bool,
    /// Un dump de synchronisation se charge : les clés ne sont ni lues ni écrites.
    loading: bool,
    job_budget: usize,
    now: Instant,
}

/// `maxmemory` dans une fenêtre.
struct MemBudget {
    /// Limite des données (`Core::oom_limit`).
    limit: u64,
    /// Ce que le registre compte mais qui est rendu au système avant toute nouvelle charge
    /// au-delà du plafond : les suites sales du grand allocateur. Le reste du réutilisable
    /// (trous du pool, emplacements libres des slabs) est résident : une écriture peut ne
    /// pas tomber dedans, la garantie stricte le compte comme utilisé.
    reusable: u64,
    /// Part de la table de réemploi comptée dans `reusable` au plus (`Core::recycle_credit`).
    credit: u64,
    /// Coût déjà admis dans la fenêtre : il a pu consommer du réutilisable sans faire
    /// monter le registre (compté deux fois sinon : prudent).
    admitted: u64,
    /// Correctifs de la save en cours que le disque rendra (`BgSave::draining`).
    save_draining: u64,
    now: Instant,
    /// Éviction par blocs en service (`Core::block_evict_on`) : une écriture qui ne tient
    /// pas attend une passe au lieu d'évincer des clés (MEMORY_ARCH.md §10.7).
    block_evict: bool,
    /// Une écriture attend : passe d'éviction à lancer après la fenêtre.
    want_evict: bool,
    /// Attentes finies dans la fenêtre (admises ou refusées) : nombre, somme et pire (µs).
    waits: (u64, u64, u64),
}

impl MemBudget {
    /// L'écriture de `since` n'attend plus.
    fn wait_done(&mut self, since: Option<Instant>) {
        if let Some(t) = since {
            let us = self.now.saturating_duration_since(t).as_micros() as u64;
            self.waits.0 += 1;
            self.waits.1 += us;
            self.waits.2 = self.waits.2.max(us);
        }
    }
}

impl MemBudget {
    /// Les écritures de la fenêtre peuvent dépasser la limite : chacune passe par la
    /// vérification du chemin normal (pas d'AMAC).
    fn near_limit(&self, frames: &[Item<'_>]) -> bool {
        let worst: u64 = frames.iter().filter(|it| it.cmd.may_grow()).map(|it| write_cost(&it.cmd, it.raw.len())).sum();
        radixox_lib::pages::charged() + worst > self.limit + self.reusable
    }
}

/// Réutilisable sans nouvelle page (`Core::mem_reusable`). Sous `maxmemory`, ce qui peut
/// être rendu au système à la demande seulement : suites sales du grand allocateur, blocs
/// et pages libres du pool. Les emplacements libres des slabs (nœuds, petits objets) sont
/// résidents et ne servent qu'à leur taille : comptés comme utilisés, comme le fait
/// l'admission stricte (MEMORY_ARCH.md §10.6).
pub(super) fn reusable_bytes(art: &OxidArt) -> u64 {
    if crate::exec::strict() {
        return radixox_lib::pool::reusable_bytes() + radixox_lib::large::dirty_bytes();
    }
    radixox_lib::pool::reusable_bytes() + radixox_lib::large::reusable_bytes() + art.slab_reusable_bytes()
}

/// Ce que l'exécution laisse à `commit_window`.
struct Outcome {
    /// Suite de chaque frame prise.
    afters: Fixed<(Slot, After)>,
    /// Écrivains arrêtés par le plafond du flux : (connexion, début dans le morceau de
    /// tête de la frame arrêtée ; `None` : la frame de `rx`).
    aof_stops: Window<(Slot, Option<u32>)>,
    /// Connexions arrêtées en pleine fenêtre (lecture de plage parquée, plafond de sortie,
    /// grande valeur) : (connexion, octets consommés du morceau de tête, frame comprise) ;
    /// leurs frames suivantes restent à lire.
    park_stops: Window<(Slot, u32)>,
    /// Un écrivain attend le GC (dans `aof_stops`) : réveil à armer.
    mem_wait: bool,
    /// Une grosse réponse attend de la place dans le budget de sortie.
    out_wait: u64,
    /// Une grosse réponse a eu sa place.
    out_got: bool,
}

impl Outcome {
    fn new() -> Self {
        Self { afters: Fixed::new(), aof_stops: SmallVec::new(), park_stops: SmallVec::new(), mem_wait: false, out_wait: 0, out_got: false }
    }

    fn parked(&self, slot: Slot) -> bool {
        self.park_stops.iter().any(|&(s, _)| s == slot)
    }

    fn aof_stopped(&self, slot: Slot) -> bool {
        self.aof_stops.iter().any(|&(s, _)| s == slot)
    }
}

impl Core {
    /// Une fenêtre : parse au plus `width` frames des connexions `picked` (dans cet
    /// ordre, frames consécutives d'abord), précharge, exécute ; puis avance dans les
    /// morceaux. Rend le nombre de frames prises.
    // Forme du code d'avant le découpage (une fonction, boucle comprise, hors de
    // `Server::run`) : laissé au compilateur, `exec_window` était fondue dans `Server::run`
    // et la boucle restait seule dans `Exec::run` (mesuré : +20 instructions par commande).
    #[inline(never)]
    pub(super) fn exec_window(&mut self, picked: &[Slot], width: usize) -> usize {
        let mut plans: Fixed<Plan> = Fixed::new();
        let mut outcome = Outcome::new();
        let want_evict;
        let evicted_before = self.evicted_keys;
        {
            let gate = self.window_gate();
            let save_draining = self.bgsave.as_ref().map_or(0, |b| b.draining(&self.art));
            let block_evict = self.block_evict_on();
            let credit = self.recycle_credit();
            let mut mem = self.oom_limit().map(|limit| MemBudget { limit, reusable: 0, credit, admitted: 0, save_draining, now: self.now, block_evict, want_evict: false, waits: (0, 0, 0) });
            let Core { art, ins, outs, bufs, persist, journal, cfg, held, blocked, ready, dirty, oom_rejected, evicted_keys, out_reserved, .. } =
                self;
            // Les frames ne bougent plus une fois découpées : l'AMAC garde des pointeurs
            // sur leurs champs (`Amac::field`).
            let mut frames: Fixed<Item<'_>> = Fixed::new();
            collect_frames(ins, bufs, picked, width, &mut frames, &mut plans);
            // Après le découpage : il alloue les valeurs des SET, en partie dans la table de
            // réemploi. Relevé avant, l'admission comptait encore réutilisables les
            // emplacements qu'elles venaient de prendre (registre au-dessus de `maxmemory`
            // en tailles mélangées).
            if let Some(m) = &mut mem {
                m.reusable = admission_reusable(m.credit);
            }
            let mut exec = Exec {
                art,
                ins,
                outs,
                persist,
                journal,
                cfg,
                held,
                blocked,
                ready,
                dirty,
                oom_rejected,
                evicted_keys,
                out_reserved,
                mem,
            };
            exec.run(&mut frames, &gate, &mut outcome);
            want_evict = exec.mem.as_ref().is_some_and(|m| m.want_evict);
            if let Some(m) = &exec.mem {
                self.credit = self.credit.max(m.credit);
                self.mem_waits.0 += m.waits.0;
                self.mem_waits.1 += m.waits.1;
                self.mem_waits.2 = self.mem_waits.2.max(m.waits.2);
            }
        }
        if want_evict {
            self.evict_trigger();
        }
        // réemploi : une écriture attend le GC (trous hors de la table), ou l'admission a
        // évincé (ce qui déborde de la table reste en trous, chacun une clé de moins sous la
        // limite) : la passe tout de suite plutôt qu'au seuil de fragmentation
        if (outcome.mem_wait || self.evicted_keys != evicted_before) && !self.block_evict_on() && radixox_lib::pool::recycle_on() && self.gc.pass.is_none() {
            radixox_lib::pool::gc_press();
            self.gc_trigger();
        }
        if outcome.out_got {
            self.out_big_wait.set(0);
        }
        if outcome.out_wait > 0 {
            self.out_big_wait.set(self.out_big_wait.get().max(outcome.out_wait));
            // compté : un client qui ne lit pas et tient la place est fermé
            self.out_res_waits.set(self.out_res_waits.get() + 1);
        }
        if outcome.mem_wait || outcome.out_wait > 0 {
            self.arm_mem_wait();
        }
        self.commit_window(&mut plans, &mut outcome)
    }

    fn window_gate(&self) -> Gate {
        let refuse_writes = if self.persist.refuse_writes() {
            Some(misconf())
        } else {
            self.aof.as_ref().and_then(|w| w.error()).map(aof_misconf)
        };
        // Flux de l'AOF trop en retard (octets pas écrits, ou âge du pas durable), ou correctifs de la save au-delà d'un tampon : les
        // écritures attendent le disque.
        let over_cap = match (self.aof.as_ref(), self.journal.as_ref()) {
            (Some(w), Some(j)) => w.pending(j) > self.cfg.aof_max_pending || w.late(self.now),
            _ => false,
        } || self.bgsave.as_ref().is_some_and(|b| b.cow_full(&self.art));
        Gate {
            read_only: self.follow.is_some(),
            release_upto: self.aof.as_ref().and_then(|w| w.release_upto()),
            refuse_writes,
            over_cap,
            loading: self.sync_loading(),
            job_budget: self.cfg.job_budget,
            now: self.now,
        }
    }

    /// Avance dans les morceaux d'après ce que la fenêtre a pris, rend les tampons
    /// vidés, puis applique les suites. Rend le nombre de frames prises.
    fn commit_window(&mut self, plans: &mut Fixed<Plan>, outcome: &mut Outcome) -> usize {
        let done = outcome.afters.len();
        // Écrivains arrêtés : rien de consommé à partir de la frame arrêtée.
        for &(slot, start) in &outcome.aof_stops {
            let plan = plans.iter_mut().find(|p| p.slot == slot).expect("plan de la connexion");
            match start {
                None => {
                    plan.from_rx = false;
                    plan.consumed = 0;
                }
                Some(start) => plan.consumed = start,
            }
            plan.tail = false;
            plan.err = None;
        }
        // Arrêtées en pleine fenêtre : consommé jusqu'à la fin de la frame d'arrêt.
        for &(slot, upto) in &outcome.park_stops {
            let plan = plans.iter_mut().find(|p| p.slot == slot).expect("plan de la connexion");
            plan.consumed = upto;
            plan.tail = false;
            plan.err = None;
        }
        // Avancer dans les morceaux, rendre les tampons vidés.
        for plan in plans.iter() {
            let s = plan.slot as usize;
            let i = &mut self.ins[s];
            if plan.from_rx {
                if i.rx.len() == i.rx_ready {
                    // Trame coupée exécutée : `rx` n'existe que pendant une trame coupée
                    // (RUNTIME_ARCH.md §6.2 quinquies), sa capacité n'est pas gardée.
                    i.rx = RxBuf::default();
                } else {
                    i.rx.advance(i.rx_ready);
                }
                i.rx_ready = 0;
                i.rx_check = !i.rx.is_empty();
            }
            let mut freed = None;
            if let Some(front) = i.spans.front_mut() {
                front.off += plan.consumed;
                front.len -= plan.consumed;
                if plan.tail {
                    // Frame coupée en fin de morceau : recopiée, le tampon est rendu.
                    i.rx.extend_from_slice(self.bufs.slice(front.bid, front.off, front.len));
                    front.len = 0;
                }
                if front.len == 0 {
                    freed = Some(front.bid);
                    i.spans.pop_front();
                }
            }
            if let Some(msg) = plan.err {
                i.proto_err = Some(msg);
                i.broken = true;
            }
            if let Some(bid) = freed {
                self.bufs.release(bid);
                self.try_recycle(bid);
            }
        }
        for plan in plans.iter() {
            self.account_rx(plan.slot);
        }
        for (slot, after) in outcome.afters.drain() {
            self.finish_frame(slot, after);
        }
        for &(slot, _) in &outcome.aof_stops {
            self.aof_park(slot);
        }
        // Erreur de protocole : après les réponses des frames d'avant.
        for plan in plans.iter() {
            let s = plan.slot as usize;
            if let Some(msg) = self.ins[s].proto_err.take() {
                let o = &mut self.outs[s];
                extend_encode(&mut o.out, &Frame::Error(format!("ERR Protocol error: {msg}")));
                self.finish_frame(plan.slot, After::Close);
            }
        }
        // Correctifs de la fenêtre passés tout de suite à la pioche de la save, tampons
        // pleins soumis : ils n'attendent en mémoire que si la pioche est vide.
        if self.bgsave.is_some() && self.art.save_cow_pending() {
            self.bgsave.as_mut().unwrap().take_cow(&mut self.art);
            while let Some(op) = self.bgsave.as_mut().unwrap().next_file_op() {
                self.push_file_op(op);
            }
        }
        done.max(plans.len())
    }
}

/// Découpe au plus `width` frames des connexions `picked`. La première connexion prend
/// la fenêtre moins une place par autre connexion prête ; les autres, une frame chacune.
fn collect_frames<'f>(
    ins: &'f Slots<ConnIn>,
    bufs: &'f BufPool,
    picked: &[Slot],
    width: usize,
    frames: &mut Fixed<Item<'f>>,
    plans: &mut Fixed<Plan>,
) {
    for (rank, &slot) in picked.iter().enumerate() {
        if frames.len() >= width {
            break;
        }
        let quota = if rank == 0 { width.saturating_sub(picked.len() - 1).max(1) } else { 1 };
        let stop_at = (frames.len() + quota).min(width);
        let i = &ins[slot as usize];
        let mut plan = Plan { slot, from_rx: false, consumed: 0, tail: false, err: None };
        let mut barrier = false;
        if i.rx_ready > 0 {
            let raw = &i.rx[..i.rx_ready];
            let Parse::Done(cmd, _) = Cmd::parse(raw) else {
                unreachable!("rx_ready : frame complète");
            };
            barrier = stops_window(&cmd);
            frames.push(Item { slot, cmd, raw, end: None });
            plan.from_rx = true;
        }
        // Des octets attendent encore dans `rx` après cette frame : les morceaux
        // viennent après eux, pas dans cette fenêtre.
        if !barrier
            && i.proto_err.is_none()
            && i.rx.len() == i.rx_ready
            && let Some(front) = i.spans.front()
        {
            let data = bufs.slice(front.bid, front.off, front.len);
            let mut pos = 0;
            while frames.len() < stop_at && pos < data.len() {
                match Cmd::parse(&data[pos..]) {
                    Parse::Done(cmd, n) => {
                        let raw = &data[pos..pos + n];
                        pos += n;
                        let b = stops_window(&cmd);
                        frames.push(Item { slot, cmd, raw, end: Some(pos as u32) });
                        if b {
                            break;
                        }
                    }
                    Parse::Incomplete => {
                        plan.tail = true;
                        break;
                    }
                    Parse::Invalid(msg) => {
                        plan.err = Some(msg);
                        break;
                    }
                }
            }
            plan.consumed = pos as u32;
        }
        if plan.from_rx || plan.consumed > 0 || plan.tail || plan.err.is_some() || i.proto_err.is_some() {
            plans.push(plan);
        }
    }
}

/// Moteur AMAC (`RADIXOX_AMAC`, RUNTIME_ARCH.md §8bis) : chaque série d'au moins deux
/// frames consécutives que `execute_hinted` sait faire descend d'abord en AMAC (lecture
/// pure), puis s'exécute dans l'ordre avec les indices, fenêtre d'oxidart ouverte. Les
/// autres frames coupent les séries et passent par le chemin normal, fenêtre fermée.
struct Amac<'f> {
    /// Clés des frames avec indice, à la suite, au plus B par fenêtre (au-delà, la frame
    /// passe par le chemin normal) : frame i = `flat[start[i]..start[i + 1]]`.
    flat: [&'f [u8]; B],
    start: [u8; B + 1],
    /// Champ de la première clé de chaque frame (`exec::hint_field`), en pointeur : il
    /// appartient à la `Cmd`, consommée par la boucle d'exécution, mais seulement après
    /// la descente de sa série.
    field: [Option<(*const u8, usize, oxidart::ZProbe)>; B],
    /// Bit i : la frame i porte un champ.
    fields_in: u64,
    /// Bit i : frame i dans une série (au moins deux frames avec indice de suite).
    in_run: u64,
    hints: [oxidart::Hint; B],
    /// Fin de la série en cours (en frames) : fenêtre d'oxidart ouverte avant.
    run_end: usize,
    /// Par frame : feuilles du B+tree trouvées par la chaîne d'un ZSet (rechargées avant
    /// l'exécution, doigts du B+tree) ; écrites seulement pour les frames de `touched`.
    touch: [MaybeUninit<oxidart::ZTouch>; B],
    /// bit i : `touch[i]` écrit.
    touched: u64,
}

impl<'f> Amac<'f> {
    /// Sans `enabled`, aucune série : tout passe par le chemin normal.
    fn plan(frames: &[Item<'f>], outs: &Slots<ConnOut>, blocked: &block::Blocked, enabled: bool) -> Self {
        debug_assert!(frames.len() <= B);
        let mut a = Amac {
            flat: [&[]; B],
            start: [0; B + 1],
            field: [None; B],
            fields_in: 0,
            in_run: 0,
            hints: [oxidart::Hint::NONE; B],
            touch: [MaybeUninit::uninit(); B],
            touched: 0,
            run_end: 0,
        };
        if !enabled {
            return a;
        }
        // bit i : la frame i a ses indices
        let mut has = 0u64;
        let mut n = 0;
        for (i, it) in frames.iter().enumerate() {
            let o = &outs[it.slot as usize];
            let from = n;
            let mut fits = true;
            let hinted = o.client.authed
                && o.subs == 0
                // grosse réponse : place réservée d'abord (`exec_normal`)
                && !(crate::exec::strict() && crate::exec::reply_need(&it.cmd) > 0)
                && (blocked.is_empty() || produced_key(&it.cmd).is_none_or(|k| !blocked.watched(k)))
                && crate::exec::hint_keys(&it.cmd, |k| {
                    if n < B {
                        a.flat[n] = k;
                        n += 1;
                    } else {
                        fits = false;
                    }
                });
            if hinted && fits {
                has |= 1 << i;
                a.field[from] = crate::exec::hint_field(&it.cmd).map(|(f, z)| (f.as_ptr(), f.len(), z));
                a.fields_in |= (a.field[from].is_some() as u64) << i;
            } else {
                n = from;
            }
            a.start[i + 1] = n as u8;
        }
        a.in_run = has & (has << 1 | has >> 1);
        a
    }

    #[inline]
    fn in_run(&self, i: usize) -> bool {
        self.in_run >> i & 1 != 0
    }

    #[inline]
    fn span(&self, i: usize) -> core::ops::Range<usize> {
        self.start[i] as usize..self.start[i + 1] as usize
    }

    /// Avant la frame `k` : ferme la fenêtre d'oxidart en fin de série, descend la
    /// série qui commence en `k`. Rend `true` si `k` est dans une série (chemin AMAC).
    #[inline]
    fn enter(&mut self, art: &mut OxidArt, k: usize, lanes: usize) -> bool {
        if k == self.run_end && art.in_window() {
            art.end_window();
        }
        if k >= self.run_end && self.in_run(k) {
            self.run_end = k + (!(self.in_run >> k)).trailing_zeros() as usize;
            let keys = self.start[k] as usize..self.start[self.run_end] as usize;
            art.amac_descend(&self.flat[keys.clone()], lanes, &mut self.hints[keys]);
            // bits k..run_end
            let mask = (u64::MAX >> (64 - (self.run_end - k))) << k;
            if self.fields_in & mask != 0 {
                self.descend_fields(art, k, lanes);
            }
            art.begin_window();
        }
        k < self.run_end
    }

    /// Fin anticipée de la série en cours après la frame `k` (fenêtre déjà fermée) : la
    /// frame suivante, si elle est dans la série, en ouvre une nouvelle et redescend.
    #[inline]
    fn cut(&mut self, k: usize) {
        self.run_end = k + 1;
    }

    /// Phase 1 bis : les champs de Hash / membres de Set de la série `k..run_end`, dans
    /// un trie valart.
    fn descend_fields(&mut self, art: &mut OxidArt, k: usize, lanes: usize) {
        let mut items: [(oxidart::Hint, &[u8], oxidart::ZProbe); B] =
            [(oxidart::Hint::NONE, &[], oxidart::ZProbe::Index); B];
        let mut m = 0;
        let mut at = [0u8; B];
        for j in k..self.run_end {
            let first = self.start[j] as usize;
            if let Some((p, n, z)) = self.field[first]
                && self.hints[first].has_tree()
            {
                // SAFETY: les frames de la série (k..run_end) ne sont pas encore
                // consommées ; leurs champs vivent dans leur `Cmd`.
                items[m] = (self.hints[first], unsafe { core::slice::from_raw_parts(p, n) }, z);
                at[m] = j as u8;
                m += 1;
            }
        }
        let mut touch = [oxidart::ZTouch::NONE; B];
        art.amac_fields_touch(&items[..m], lanes, &mut touch);
        for i in 0..m {
            if touch[i].has_leaf() {
                let j = at[i] as usize;
                self.touch[j] = MaybeUninit::new(touch[i]);
                self.touched |= 1 << j;
            }
        }
    }

    /// Feuilles du B+tree trouvées par la chaîne de la frame `k`, s'il y en a.
    #[inline]
    fn touch(&self, k: usize) -> Option<oxidart::ZTouch> {
        // SAFETY: bit posé ⇒ écrit par `descend_fields`.
        (self.touched >> k & 1 != 0).then(|| unsafe { self.touch[k].assume_init() })
    }

    /// Préchargement en avance sur l'exécution (PF1 : nœud, PF2 : valeur), sur la
    /// première clé des frames suivantes de la série.
    #[inline]
    fn prefetch_ahead(&self, art: &OxidArt, k: usize, pf: u8) {
        if pf >= 1 && k + 4 < self.run_end {
            art.prefetch_hint_node(self.hints[self.start[k + 4] as usize]);
        }
        if pf >= 2 && k + 2 < self.run_end {
            art.prefetch_hint_value(self.hints[self.start[k + 2] as usize]);
            if let Some(t) = self.touch(k + 2) {
                t.prefetch();
            }
        }
    }
}

/// Les champs de `Core` dont l'exécution a besoin, empruntés séparément : les frames
/// tiennent `ins` et `bufs`.
struct Exec<'a> {
    art: &'a mut OxidArt,
    ins: &'a Slots<ConnIn>,
    outs: &'a mut Slots<ConnOut>,
    persist: &'a mut Persistence,
    journal: &'a mut Option<Stream>,
    cfg: &'a Config,
    held: &'a mut Vec<Slot>,
    blocked: &'a mut block::Blocked,
    ready: &'a mut Vec<Slot>,
    dirty: &'a mut Vec<Slot>,
    oom_rejected: &'a mut u64,
    evicted_keys: &'a mut u64,
    /// Réserves de sortie des connexions (`Core::out_reserved`).
    out_reserved: &'a mut u64,
    /// `None` : sans `maxmemory`.
    mem: Option<MemBudget>,
}

impl Exec<'_> {
    #[inline(always)]
    fn run<'f>(&mut self, frames: &mut Fixed<Item<'f>>, gate: &Gate, out: &mut Outcome) {
        let enabled = self.cfg.amac > 0
            && !cfg!(radixox_gc_debug)
            && !gate.read_only
            && gate.refuse_writes.is_none()
            && !gate.over_cap
            && !self.mem.as_ref().is_some_and(|m| m.near_limit(frames));
        let mut amac = Amac::plan(frames, self.outs, self.blocked, enabled);
        self.prefetch_outside_runs(frames, &amac);
        // La frame ne sort du tableau qu'au moment de l'exécuter : sortie avant la
        // descente AMAC (`enter`), la `Cmd` (136 o) était recopiée deux fois, la seconde
        // lecture attendant la première écriture (mesuré : +30 cycles par commande en p32).
        let mut drain = frames.drain();
        let mut k = 0;
        while let Some(slot) = drain.peek().map(|it| it.slot) {
            let hinted = amac.enter(self.art, k, self.cfg.amac);
            let Some(Item { cmd, raw, end, .. }) = drain.next() else { unreachable!() };
            // Arrêtée par une frame d'avant (parquée, ou une écriture qui attend le disque ou
            // la mémoire) : la suite de la connexion sera relue au réveil, séries comprises.
            if !out.parked(slot) && !out.aof_stopped(slot) {
                let at = At { slot, raw, end };
                if hinted && self.watched_producer(&cmd) {
                    // Un bloqué s'est inscrit sur sa clé plus tôt dans la fenêtre, après le
                    // plan des séries : chemin normal (qui le sert), fenêtre fermée ; la
                    // suite de la série redescend (ses indices ne valent plus après
                    // `end_window`).
                    self.art.end_window();
                    amac.cut(k);
                    self.exec_normal(at, cmd, gate, out);
                } else if hinted {
                    if let Some(cmd) = self.exec_hinted(At { ..at }, cmd, &amac, k, gate, out) {
                        self.art.end_window();
                        amac.cut(k);
                        self.exec_with_room(at, cmd, gate, out);
                    }
                } else {
                    self.exec_normal(at, cmd, gate, out);
                }
            }
            k += 1;
        }
        if self.art.in_window() {
            self.art.end_window();
        }
    }

    /// La commande produit sur une clé attendue par un client bloqué.
    #[inline]
    fn watched_producer(&self, cmd: &Cmd<'_>) -> bool {
        !self.blocked.is_empty() && produced_key(cmd).is_some_and(|k| self.blocked.watched(k))
    }

    /// Les frames hors série : un préchargement groupé de leur clé principale.
    fn prefetch_outside_runs(&mut self, frames: &[Item<'_>], amac: &Amac<'_>) {
        if frames.len() > 1 {
            let rest: Batch<&[u8]> =
                frames.iter().enumerate().filter(|(i, _)| !amac.in_run(*i)).filter_map(|(_, it)| it.cmd.main_key()).collect();
            if rest.len() > 1 {
                self.art.prefetch_keys(&rest);
            }
        }
    }

    /// Chemin AMAC : frame d'une série, indices calculés par la descente. Rend la commande si
    /// rien n'est répondu : il lui faut de la place ([`Self::exec_with_room`]).
    #[inline]
    fn exec_hinted<'f>(&mut self, at: At<'_>, cmd: Cmd<'f>, amac: &Amac<'_>, k: usize, gate: &Gate, out: &mut Outcome) -> Option<Cmd<'f>> {
        let At { slot, raw, end } = at;
        amac.prefetch_ahead(self.art, k, self.cfg.amac_pf);
        debug_assert!(!out.aof_stopped(slot));
        let o = &mut self.outs[slot as usize];
        let weight = cmd.write_weight();
        if weight > 0 {
            self.persist.note_writes(weight);
        }
        let plan = self.journal.is_some().then(|| (journal::plan(&cmd), o.out.len()));
        let again = if crate::exec::strict() { crate::exec::reread(&cmd) } else { None };
        let ((), tail) = crate::exec::with_big_tail(|| {
            let touch = amac.touch(k);
            if let Some(t) = touch {
                t.set_finger();
            }
            crate::exec::execute_hinted(cmd, self.art, &amac.flat[amac.span(k)], &amac.hints[amac.span(k)], &mut o.out);
            if touch.is_some() {
                oxidart::ZTouch::NONE.set_finger();
            }
        });
        if again.is_some() && crate::exec::slices::take_need() {
            return again;
        }
        if let (Some(stream), Some((plan, start))) = (self.journal.as_mut(), plan) {
            journal_finish(stream, plan, start, gate.release_upto, self.held, slot, o, tail.as_ref().and_then(|t| t.value()), raw, self.art.now);
        }
        if let Some(v) = tail {
            o.push_tail(v);
        }
        if output_full(o, self.cfg) {
            out.park_stops.push((slot, end.unwrap_or(0)));
        }
        out.afters.push((slot, After::Continue));
        None
    }

    /// Chemin normal : vérifications d'écriture, `run_cmd`, puis service des clients
    /// bloqués sur la clé produite.
    fn exec_normal(&mut self, at: At<'_>, cmd: Cmd<'_>, gate: &Gate, out: &mut Outcome) {
        let again = if crate::exec::strict() { crate::exec::reread(&cmd) } else { None };
        self.exec_reserved(At { ..at }, cmd, 0, gate, out);
        if let Some(cmd) = again
            && crate::exec::slices::take_need()
        {
            self.exec_with_room(at, cmd, gate, out);
        }
    }

    /// Lecture d'une collection qui n'a pas tenu dans le tampon ordinaire : relue en entier,
    /// d'une seule exécution, place d'un tampon entier réservée. Trop grosse encore : refusée.
    #[cold]
    fn exec_with_room(&mut self, at: At<'_>, cmd: Cmd<'_>, gate: &Gate, out: &mut Outcome) {
        crate::exec::slices::with_room(|| self.exec_reserved(at, cmd, crate::exec::room(), gate, out));
    }

    /// `room` : place à réserver en plus de celle de la commande ([`crate::exec::reply_need`]).
    fn exec_reserved(&mut self, at: At<'_>, cmd: Cmd<'_>, room: usize, gate: &Gate, out: &mut Outcome) {
        let slot = at.slot;
        // Réplica avec AOF : les blocs reçus attendent aussi le disque.
        if gate.over_cap && !gate.loading && matches!(cmd, Cmd::RxBlock(_)) {
            out.aof_stops.push((slot, at.start()));
            return;
        }
        if gate.loading && !cmd.allowed_while_loading() && self.outs[slot as usize].client.authed {
            self.reply(slot, &Frame::Error(repl::LOADING.into()), out);
            return;
        }
        let weight = cmd.write_weight();
        if weight > 0 && self.outs[slot as usize].client.authed && !self.admit_write(&at, &cmd, weight, gate, out) {
            return;
        }
        if self.keeps_too_much(&at, &cmd) {
            match self.admit_memory(&cmd, at.raw.len(), slot, gate) {
                Admit::Yes => {}
                Admit::Wait => {
                    radixox_lib::pool::gc_press();
                    out.aof_stops.push((slot, at.start()));
                    out.mem_wait = true;
                    return;
                }
                Admit::No => {
                    self.reply(slot, &Frame::Error(crate::exec::maxmem::OOM.into()), out);
                    *self.oom_rejected += 1;
                    return;
                }
            }
        }
        let extra = if crate::exec::strict() { crate::exec::reply_need(&cmd).max(room) as u64 } else { 0 };
        // jamais plus que ce que le budget peut donner : elle attendrait sans fin
        let extra = extra.min((self.cfg.output_budget as u64).saturating_sub(self.cfg.out_unit()));
        if extra > 0 && !self.reserve_reply(slot, extra) {
            out.aof_stops.push((slot, at.start()));
            out.out_wait = out.out_wait.max(extra);
            return;
        }
        let At { raw, end, .. } = at;
        #[cfg(radixox_gc_debug)]
        {
            *GC_DEBUG_RAW.borrow_mut() = raw.to_vec();
        }
        let o = &mut self.outs[slot as usize];
        let plan = self.journal.is_some().then(|| (journal::plan(&cmd), o.out.len()));
        // Producteur sur une clé attendue (§14.3). LPUSH / RPUSH sur clé absente :
        // service direct, seul le reste est posé ; les autres : exécutés, puis servis.
        let produced = if self.blocked.is_empty() || !o.client.authed || o.subs != 0 {
            None
        } else {
            produced_key(&cmd).filter(|k| self.blocked.watched(k))
        };
        let hand_off = match &cmd {
            Cmd::LPush { key, vals, right, exists: false }
                if produced.is_some() && self.art.key_type(key) == oxidart::value::RedisType::None =>
            {
                Some((*key, *right, vals.clone()))
            }
            _ => None,
        };
        let before = o.out.len();
        let (mut after, tail) = if let Some((_, _, vals)) = &hand_off {
            // longueur après le push, avant le service (comme Redis)
            extend_encode(&mut o.out, &Frame::Integer(vals.len() as i64));
            (After::Continue, None)
        } else {
            run_cmd(cmd, self.art, o, gate.job_budget)
        };
        // ce qui n'a pas servi revient tout de suite
        if extra > 0 {
            out.out_got = true;
            let used = match &tail {
                Some(crate::exec::Tail::Slices(s)) => s.capacity(),
                _ if o.out.len() - before > crate::exec::BIG_REPLY_MAXMEM => o.out.capacity(),
                _ => 0,
            };
            let back = extra.saturating_sub(used as u64);
            *self.out_reserved -= back;
            o.out_res -= back;
            o.out_extra -= back;
        }
        if crate::exec::slices::needs() {
            // rien d'écrit : relue avec sa place (`exec_with_room`)
            return;
        }
        if let After::Block(b) = after {
            o.block_wait = Some(self.blocked.register(slot, o.epoch, b, gate.now));
            after = After::Blocked;
        }
        let cont = matches!(after, After::Continue);
        out.afters.push((slot, after));
        if let (Some(stream), Some((plan, start))) = (self.journal.as_mut(), plan) {
            journal_finish(stream, plan, start, gate.release_upto, self.held, slot, o, tail.as_ref().and_then(|t| t.value()), raw, self.art.now);
        }
        if let Some(v) = tail {
            o.push_tail(v);
        }
        if cont && output_full(o, self.cfg) {
            out.park_stops.push((slot, end.unwrap_or(0)));
        }
        // Pas si un job est parqué : il peut tenir des clones entre deux tranches.
        #[cfg(radixox_gc_debug)]
        if !matches!(out.afters.last(), Some((_, After::Park(_)))) {
            super::gc_debug_audit(self.art, self.outs);
        }
        if let Some(key) = produced {
            let mut sv = block::Serve {
                art: self.art,
                outs: self.outs,
                ins: self.ins,
                journal: self.journal.as_mut(),
                release_upto: gate.release_upto,
                held: self.held,
                dirty: self.dirty,
                ready: self.ready,
            };
            match hand_off {
                Some((key, right, vals)) => sv.push_hand_off(self.blocked, key, right, &vals),
                None => sv.serve_key(self.blocked, key),
            }
        }
    }

    /// Écriture d'un client authentifié : refusée (réplica, MISCONF, `-OOM`), arrêtée
    /// (flux trop en retard sur le disque) ou admise et comptée. `false` : la frame est
    /// traitée, rien à exécuter.
    fn admit_write(&mut self, at: &At<'_>, cmd: &Cmd<'_>, weight: u64, gate: &Gate, out: &mut Outcome) -> bool {
        let slot = at.slot;
        if gate.read_only {
            self.reply(slot, &Frame::Error("READONLY You can't write against a read only replica.".into()), out);
            return false;
        }
        if let Some(err) = &gate.refuse_writes {
            self.reply(slot, err, out);
            return false;
        }
        if gate.over_cap {
            // Cette frame et les suivantes de la connexion restent à lire ; elle
            // reprendra quand le disque aura rattrapé.
            out.aof_stops.push((slot, at.start()));
            return false;
        }
        if cmd.may_grow() {
            match self.admit_memory(cmd, at.raw.len(), slot, gate) {
                Admit::Yes => {}
                Admit::Wait => {
                    // la frame reste à lire ; elle repasse l'admission au réveil
                    radixox_lib::pool::gc_press();
                    out.aof_stops.push((slot, at.start()));
                    out.mem_wait = true;
                    return false;
                }
                Admit::No => {
                    // la place à récupérer doit l'être maintenant, pas après la pause
                    radixox_lib::pool::gc_press();
                    self.reply(slot, &Frame::Error(crate::exec::maxmem::OOM.into()), out);
                    *self.oom_rejected += 1;
                    return false;
                }
            }
        }
        // FLUSHDB : toutes les clés changent (le `dirty` de Redis).
        self.persist.note_writes(if matches!(cmd, Cmd::FlushDb) { self.art.len() as u64 } else { weight });
        true
    }

    /// Place d'une grosse réponse dans le budget de sortie, prise avant d'exécuter : rien
    /// n'est construit tant qu'elle manque. Une à la fois par connexion. `false` : la commande
    /// attend, sans garder sa réserve ordinaire si elle ne sert à rien (sinon des connexions
    /// qui attendent toutes se bloqueraient les unes les autres).
    fn reserve_reply(&mut self, slot: Slot, extra: u64) -> bool {
        let o = &mut self.outs[slot as usize];
        if o.out_extra == 0 && *self.out_reserved + extra <= self.cfg.output_budget as u64 {
            *self.out_reserved += extra;
            o.out_res += extra;
            o.out_extra = extra;
            return true;
        }
        o.out_wait = true;
        if o.pending_out() == 0 && !o.send_in_flight() {
            *self.out_reserved -= o.out_res;
            (o.out_res, o.out_extra) = (0, 0);
        }
        false
    }

    /// Sous `maxmemory`, noms gardés par la connexion (abonnements, clés attendues, nom du
    /// client) à passer par l'admission : au-delà de [`FREE_KEPT_BYTES`] d'un coup ou de
    /// [`FREE_SUBS`] abonnements. En dessous, toujours servis : un consommateur en `BLPOP`
    /// est ce qui vide une base pleine.
    fn keeps_too_much(&self, at: &At<'_>, cmd: &Cmd<'_>) -> bool {
        self.mem.is_some()
            && cmd.kept_names() > 0
            && self.outs[at.slot as usize].client.authed
            && (at.raw.len() > FREE_KEPT_BYTES
                || matches!(cmd, Cmd::Subscribe(_) | Cmd::PSubscribe(_)) && self.outs[at.slot as usize].subs as usize >= FREE_SUBS)
    }

    /// `maxmemory` : coût borné avant d'exécuter, refus sans exécution partielle. Évince
    /// une petite tranche si la politique le permet. `true` : l'écriture tient (son coût
    /// est admis).
    fn admit_memory(&mut self, cmd: &Cmd<'_>, raw_len: usize, slot: Slot, gate: &Gate) -> Admit {
        let Some(mem) = &mut self.mem else {
            return Admit::Yes;
        };
        // la valeur d'un SET est déjà allouée (au découpage) : déjà au registre, ou servie par
        // la table de réemploi sans page ; le coût ne la compte pas une seconde fois
        let vslot = match cmd {
            Cmd::Set { val, .. } => val.pool_slot().map_or(0, |(_, s)| s),
            _ => 0,
        };
        // Une écriture en attente repasse ici chaque milliseconde : son coût n'est pas recalculé
        // (celui d'un `Z*STORE` parcourt ses sources).
        let o = &mut self.outs[slot as usize];
        let growth = match o.mem_wait_since {
            Some(_) => o.mem_wait_growth,
            None => growth_cost(self.art, cmd) + 512 * cmd.kept_names() as u64,
        };
        o.mem_wait_growth = growth;
        let cost = (write_cost(cmd, raw_len) + growth).saturating_sub(vslot as u64).max(WRITE_COST_MIN);
        // Ne tiendrait pas dans une base vide : refusée tout de suite, sans rien évincer.
        if cost > mem.limit {
            mem.wait_done(o.mem_wait_since.take());
            return Admit::No;
        }
        // Le nœud d'une nouvelle clé prend un slot libre du HiSlab s'il y en a (sans page de
        // plus) : cette part du coût est couverte par les slots libres, relus après chaque
        // tranche d'éviction (elle en libère). Sans ça, le nœud de chaque nouvelle clé
        // restait dû alors que l'éviction rendait le sien : le déficit grossissait jusqu'à
        // ce que des écritures évincent leurs tranches pour rien (MEMORY_ARCH.md §10.8).
        let node_cover = |art: &OxidArt| art.node_free_bytes().min(NODE_COVER);
        let need = |mem: &MemBudget, cover: u64| {
            (radixox_lib::pages::charged() + mem.admitted + cost - cover).saturating_sub(mem.limit + mem.reusable)
        };
        let mut cover = node_cover(self.art);
        if need(mem, cover) > 0 && takes_no_room(self.art, cmd) {
            mem.wait_done(self.outs[slot as usize].mem_wait_since.take());
            return Admit::Yes;
        }
        if need(mem, cover) > 0 {
            // admission sur le registre brut (garantie stricte, MEMORY_ARCH.md §10.6) : les
            // blocs libres du pool, résidents, sont d'abord rendus au système
            radixox_lib::pool::release_for(need(mem, cover));
        }
        let mut fits = need(mem, cover) == 0;
        // Réemploi (MEMORY_ARCH.md §10.8) : évincer par clés (au hasard de la politique)
        // remplit la table de réemploi, dont l'admission compte les octets ; l'écriture est
        // admise tout de suite au lieu d'attendre le GC. [`EVICT_FIRST_ROUNDS`] tranches au
        // plus ; rien d'évinçable : l'écriture attend le GC (lancé après la fenêtre).
        // Une écriture qui attend déjà a évincé à son premier passage : réexaminée à chaque
        // réveil, elle évinçait encore (des rafales de centaines de milliers de clés quand
        // beaucoup attendent) ; elle attend le GC tant qu'il peut rendre la place, et
        // n'évince de nouveau que s'il ne le peut pas.
        // Table au crédit : l'éviction ne ferait plus baisser le manque. Le crédit monte tout
        // de suite (sans attendre `Core::adjust_credit`) : la limite baisse d'autant, le
        // manque ne bouge pas, mais les tranches suivantes avancent de nouveau ; une écriture
        // déjà en attente évince alors elle aussi.
        let raised = !fits && self.cfg.maxmemory_policy != crate::exec::maxmem::Policy::NoEviction && raise_credit(mem);
        let waiting = !raised
            && self.outs[slot as usize].mem_wait_since.is_some()
            && radixox_lib::pool::gc_can_recover(need(mem, cover));
        if !fits
            && !waiting
            && !mem.block_evict
            && radixox_lib::pool::recycle_on()
            && self.cfg.maxmemory_policy != crate::exec::maxmem::Policy::NoEviction
            && !self.art.save_walking()
        {
            let mut stalled = 0;
            for _ in 0..EVICT_FIRST_ROUNDS {
                let before = need(mem, cover);
                let j = self.journal.as_mut().filter(|_| !gate.read_only);
                let st = evict_round(self.art, j, self.cfg.maxmemory_policy, EVICT_FIRST_SCAN, EVICT_FIRST_KEYS);
                *self.evicted_keys += st.evicted as u64;
                mem.reusable = admission_reusable(mem.credit);
                cover = node_cover(self.art);
                radixox_lib::pool::release_for(need(mem, cover));
                if need(mem, cover) == 0 {
                    fits = true;
                    break;
                }
                // Des tranches qui ne rapprochent pas l'écriture de la limite n'aident pas les
                // suivantes : ce qu'elles ont rendu n'est pas réutilisable sans le GC (trous
                // hors de la table). Après [`EVICT_STALL_ROUNDS`] de suite, l'écriture
                // l'attend plutôt que de vider la base.
                if need(mem, cover) >= before && !raise_credit(mem) {
                    stalled += 1;
                } else {
                    stalled = 0;
                }
                if (st.evicted == 0 && st.lap_done) || stalled >= EVICT_STALL_ROUNDS {
                    break;
                }
            }
        }
        // Pendant une save aussi : sans images, une clé écrasée ou évincée rend sa mémoire
        // tout de suite (ses octets T0 partent dans les correctifs, vidés sur disque). Du
        // temps des images COW, ni attente ni éviction ne rendaient rien (écritures à 200 ms
        // puis -OOM, débit ÷ 4 à 1 Gio).
        let o = &mut self.outs[slot as usize];
        if fits {
            mem.wait_done(o.mem_wait_since.take());
        } else if (radixox_lib::pool::gc_can_recover(need(mem, cover)) || need(mem, cover) <= mem.save_draining)
            && o.mem_wait_since.is_none_or(|t| mem.now.saturating_duration_since(t) < MEM_WAIT_MAX)
        {
            // le manque tient dans des blocs entamés : le GC le rend, l'écriture attend
            // plutôt qu'évincer (les trous ne rendraient rien tout de suite) ou refuser ;
            // de même pour les correctifs de la save que le disque va rendre (évincer
            // viderait des nœuds : plus de correctifs encore)
            o.mem_wait_since.get_or_insert(mem.now);
            // éviction par blocs : la passe d'éviction occupe la place du GC ordinaire et
            // reprend aussi les trous (blocs les moins vivants d'abord)
            mem.want_evict |= mem.block_evict;
            return Admit::Wait;
        }
        // Plancher : données vivantes estimées (comme `live_estimate`) au-dessus de ¾ de la
        // limite. Évincer rend souvent de la place réutilisable tout de suite (nœuds valart,
        // grands objets), mais celle des blocs entamés du pool n'attend que le GC : sans
        // plancher, pendant une pause du GC, chaque écriture refusée évinçait encore et la
        // base se vidait (MEMORY_ARCH.md §10.5).
        let over_floor = |art: &OxidArt| {
            let used = radixox_lib::pages::charged().saturating_sub(reusable_bytes(art));
            used.saturating_sub(radixox_lib::pool::fragment_free_bytes()) > mem.limit / EVICT_FLOOR_DIV
        };
        // pendant le parcours d'une save, une écriture qui attend déjà n'évince plus à chaque
        // réveil (une tranche de 64 clés par milliseconde : la base se vidait)
        let walk_wait = self.art.save_walking() && self.outs[slot as usize].mem_wait_since.is_some();
        if !fits && mem.block_evict && over_floor(self.art) {
            // éviction par blocs : une passe rend des blocs entiers, l'écriture l'attend
            // (au plus `MEM_WAIT_MAX`) au lieu d'évincer des clés qui ne laissent que des trous
            mem.want_evict = true;
            let o = &mut self.outs[slot as usize];
            if o.mem_wait_since.is_none_or(|t| mem.now.saturating_duration_since(t) < MEM_WAIT_MAX) {
                o.mem_wait_since.get_or_insert(mem.now);
                return Admit::Wait;
            }
        } else if !fits && !walk_wait && self.cfg.maxmemory_policy != crate::exec::maxmem::Policy::NoEviction && over_floor(self.art) {
            // Une petite tranche tout de suite, puis la même vérification stricte : ce
            // qu'elle libère dans des blocs entamés ne compte qu'après le GC.
            let journal = self.journal.as_mut().filter(|_| !gate.read_only);
            let evicted = evict_round(self.art, journal, self.cfg.maxmemory_policy, MAXMEM_SCAN, 64).evicted as u64;
            *self.evicted_keys += evicted;
            mem.reusable = admission_reusable(mem.credit);
            radixox_lib::pool::release_for(need(mem, cover));
            fits = need(mem, cover) == 0;
            // La tranche a rendu des trous (table de réemploi pleine) que seul le GC reprend :
            // l'écriture l'attend au lieu d'un -OOM sous une politique d'éviction.
            let o = &mut self.outs[slot as usize];
            if !fits && evicted > 0 && o.mem_wait_since.is_none_or(|t| mem.now.saturating_duration_since(t) < MEM_WAIT_MAX) {
                o.mem_wait_since.get_or_insert(mem.now);
                return Admit::Wait;
            }
        }
        let o = &mut self.outs[slot as usize];
        if !fits
            && self.art.save_walking()
            && o.mem_wait_since.is_none_or(|t| mem.now.saturating_duration_since(t) < MEM_WAIT_MAX)
        {
            // pendant une save, l'éviction ne touche que les nœuds déjà réglés (sinon elle
            // les viderait dans les correctifs) : le parcours en règle d'autres à chaque
            // tranche, l'écriture attend plutôt que refuser
            o.mem_wait_since.get_or_insert(mem.now);
            return Admit::Wait;
        }
        mem.wait_done(o.mem_wait_since.take());
        if fits {
            mem.admitted += cost - cover;
            Admit::Yes
        } else {
            Admit::No
        }
    }

    /// Réponse sans exécution (écriture refusée).
    fn reply(&mut self, slot: Slot, frame: &Frame, out: &mut Outcome) {
        extend_encode(&mut self.outs[slot as usize].out, frame);
        out.afters.push((slot, After::Continue));
    }
}

/// Monte le crédit de la table de réemploi (et baisse la limite d'autant) quand la table
/// l'atteint : [`CREDIT_HEADROOM`](super::CREDIT_HEADROOM) × la table plus le plancher, au
/// plus le plafond (`pool::recycle_credit_bounds`). `true` : il a monté.
fn raise_credit(mem: &mut MemBudget) -> bool {
    let (floor, max) = radixox_lib::pool::recycle_credit_bounds();
    let held = radixox_lib::pool::recyclable_bytes();
    if held < mem.credit || mem.credit >= max {
        return false;
    }
    let to = (held * super::CREDIT_HEADROOM + floor).min(max);
    mem.limit = mem.limit.saturating_sub(to - mem.credit);
    mem.credit = to;
    mem.reusable = admission_reusable(to);
    true
}

/// Ce que l'admission stricte déduit du registre : suites sales du grand allocateur
/// (rendues avant toute charge au-delà du plafond), pages vides de la réserve du GC
/// (déjà retirées de la limite, `Core::oom_limit`) et la table de réemploi jusqu'à
/// `credit` (`Core::recycle_credit`, retiré de la limite lui aussi).
pub(super) fn admission_reusable(credit: u64) -> u64 {
    radixox_lib::large::dirty_bytes() + radixox_lib::pool::reserve_held_bytes() + radixox_lib::pool::recyclable_bytes().min(credit)
}

/// Issue de l'admission `maxmemory` d'une écriture.
enum Admit {
    Yes,
    /// Le GC peut rendre la place : la connexion attend, la frame reste à lire.
    Wait,
    No,
}

/// Plancher de l'éviction à l'admission : rien n'est évincé sous `limite / EVICT_FLOOR_DIV`
/// de données vivantes (garde-fou ; l'attente du GC évite déjà de vider la base).
const EVICT_FLOOR_DIV: u64 = 4;

/// Éviction à l'admission avec réemploi : tranches de [`EVICT_FIRST_KEYS`] clés, au plus
/// [`EVICT_FIRST_ROUNDS`] par écriture. 8 laissait des écritures attendre le GC (une passe
/// entière, durée ∝ taille de la base) : 512 Mio, 7 046 attentes en 8 s contre 338 à 32 ;
/// 64 Mio en tailles mélangées, p99.99 60–81 ms contre 6–8 (MEMORY_ARCH.md §10.8).
const EVICT_FIRST_ROUNDS: usize = 32;
/// Tranches de suite sans progrès (le manque ne baisse pas) avant que l'écriture attende
/// le GC : 1 allongeait la queue avec des tailles mélangées (p99.9 ×1,5), 2 et 3 la
/// ramènent au niveau d'avant et gardent la densité avec une seule taille.
const EVICT_STALL_ROUNDS: u32 = 2;
const EVICT_FIRST_KEYS: usize = 32;
/// Nœuds visités par tranche.
const EVICT_FIRST_SCAN: u32 = 64;
/// Noms gardés par une connexion sans passer par l'admission (`Exec::keeps_too_much`) :
/// octets d'une commande, abonnements en tout. Couverts par la réserve des connexions.
const FREE_KEPT_BYTES: usize = 1024;
const FREE_SUBS: usize = 16;
/// Coût d'admission minimal d'une écriture (nœud, chemin de clé).
const WRITE_COST_MIN: u64 = 128;
/// Part du coût d'une écriture que couvre un slot de nœud libre : un nœud.
const NODE_COVER: u64 = OxidArt::NODE_BYTES;

/// Attente du GC au plus, puis `-OOM` (MEMORY_ARCH.md §10.6).
pub(super) const MEM_WAIT_MAX: Duration = Duration::from_millis(200);
/// Réveil des écrivains en attente du GC.
pub(super) const MEM_WAIT_POLL: Duration = Duration::from_millis(1);

/// Plafond de sortie (`out` et segments en file) : les frames suivantes de la connexion
/// attendent.
#[inline]
fn output_full(o: &ConnOut, cfg: &Config) -> bool {
    o.out.len() + o.segs_len() >= cfg.out_backpressure
}
