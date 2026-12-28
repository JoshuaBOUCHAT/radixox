//! Pool des `SharedByte` en forme courte (MEMORY_ARCH.md §16.3, §16.4, §16.6).
//!
//! Plage virtuelle réservée une fois, pages de 2 Mio (huge pages), blocs de 64 Kio.
//! Allocation par bump, un compteur de granules vivants par bloc, sans en-tête de bloc :
//! libérer = décrémenter ; un bloc dont le compteur tombe à 0 se réutilise tel quel ; une
//! page dont les 32 blocs sont libres depuis `RADIXOX_MEMORY_DECAY` secondes est rendue au
//! système au-delà de la réserve.
//!
//! GC niveau A (§16.6) : le pool décide quand une passe démarre et marque les blocs creux ;
//! le parcours des structures (oxidart) déplace chaque objet d'un bloc marqué vers le
//! curseur des survivants (`SharedByte::gc_relocate`) ; un bloc évacué tombe à 0 et se
//! libère par le chemin normal.
//!
//! Mono-thread : état global en `static mut` (ARCHITECTURE.md §1, `RUST_TEST_THREADS=1`).
//! Les tests construisent leurs propres [`Pool`], plus petits.

#[allow(unused_imports)]
use crate::prelude::*;
use alloc::collections::VecDeque;
use core::ptr::{NonNull, null_mut};
use core::time::Duration;

use crate::sys::Instant;

pub const BLOCK_SHIFT: u32 = 16;
/// Bloc : unité du bump et du compteur.
pub const BLOCK: usize = 1 << BLOCK_SHIFT;
/// Page : une huge page, unité de rendu au système.
pub const PAGE: usize = 2 << 20;
const BLOCKS_PER_PAGE: u32 = (PAGE / BLOCK) as u32;
/// M : au-delà, un emplacement passe par la fenêtre Best-Fit.
pub const MEDIUM: usize = 2048;
const WINDOW: usize = 8;
const NONE: u32 = u32::MAX;
/// Pages rendues au plus par appel de [`release_step`] (un `MADV_DONTNEED` de 2 Mio
/// coûte quelques dizaines de µs).
const RELEASE_BUDGET: u32 = 4;
/// Curseurs et fenêtres : les allocations normales, les survivants du GC (§16.4), et les
/// mêmes pour les objets de structure alignés sur 8 (pages des nœuds, §17) : un curseur
/// qui n'alloue que des multiples de 8 reste aligné, ses blocs ne mélangent pas les deux.
const MAIN: usize = 0;
const SURVIVOR: usize = 1;
const STRUCT: usize = 2;
const STRUCT_SURVIVOR: usize = 3;
/// Objets à poignée (§19) : bump seul, leurs blocs ne contiennent qu'eux et se parcourent.
const HANDLED: usize = 4;
const HANDLED_SURVIVOR: usize = 5;
const CURSORS: usize = 6;
/// Une passe qui rend moins que ça suspend le déclenchement (§16.6).
const WEAK_PASS: u64 = 2 << 20;
const WEAK_PAUSE: Duration = Duration::from_secs(10);
/// Réserve du GC = `max(2 pages, vivants / GC_RESERVE_DIV)` (`RADIXOX_GC_RESERVE_DIV`) : pages
/// vides gardées pour les évacuations, et budget d'une passe. 16 → 32 le 2026-12-17 : à
/// 1 Gio sous `maxmemory`, +17 Mio aux données (+2,4 % de clés), remplissage, débit et p99
/// inchangés (MEMORY_ARCH.md §10.6).
const GC_RESERVE_DIV: u64 = 32;
/// Passes qu'un bloc marqué traverse sans se vider avant d'être démarqué.
const MAX_MARKED_PASSES: u8 = 2;

// Déclenchement du GC (`Pool::gc_want`) : fragmentation = part libre des blocs pris ;
// une passe marque les blocs remplis sous un seuil d'occupation (`Mark::Blocks`).
/// Au repos, ou pressé par une écriture refusée : passe dès cette fragmentation…
const IDLE_FRAG: f64 = 0.05;
/// … sur les blocs remplis sous cette occupation.
const IDLE_OCCUPANCY: f64 = 0.90;
/// Plafond strict, trous épars sous `IDLE_FRAG` mais au moins `WEAK_PASS` : seuil
/// d'occupation haut, plus de copie par bloc rendu (seulement sous la limite).
const STRICT_OCCUPANCY: f64 = 0.97;
/// Sous charge : passe à cette fragmentation…
const BUSY_FRAG: f64 = 0.15;
/// … avec au moins ça de récupérable…
const BUSY_RECOVERABLE: u64 = 4 * WEAK_PASS;
/// … sur les blocs remplis sous cette occupation.
const BUSY_OCCUPANCY: f64 = 0.75;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PageKind {
    /// Au moins un bloc occupé ou ouvert.
    Active,
    /// 32 blocs libres, mémoire encore tenue ; dans `empty_pages`.
    Empty,
    /// Rendue par `MADV_DONTNEED` ; réutilisable comme une page neuve.
    Released,
    /// Prêtée entière ([`lend_page`]) : prise sur la réserve du GC, tampon d'E/S d'une save.
    Lent,
}

#[derive(Clone, Copy)]
struct PageState {
    free_mask: u32,
    /// Blocs libres rendus au système un par un (sous-ensemble de `free_mask`, page
    /// active seulement) : recomptés au registre quand `take_block` les reprend
    /// (MEMORY_ARCH.md §10.6).
    gone: u32,
    state: PageKind,
    /// Voisines dans la liste des pages actives trouées de même nombre de blocs libres.
    prev: u32,
    next: u32,
    /// Vidée par une passe en mode pages : hors des listes, aucun bloc n'y est pris.
    evacuating: bool,
}

/// Curseur bump : bloc courant, `top`, `end` (adresses).
#[derive(Clone, Copy)]
struct Cursor {
    block: u32,
    top: usize,
    end: usize,
}

const NO_CURSOR: Cursor = Cursor { block: NONE, top: 0, end: 0 };

/// Fenêtre Best-Fit des emplacements > M : 8 blocs ouverts, reste de chacun en granules
/// (0 = case vide) ; le `top` d'une case se déduit de son reste.
#[derive(Clone, Copy)]
struct Window {
    block: [u32; WINDOW],
    rest: [u16; WINDOW],
}

const NO_WINDOW: Window = Window { block: [NONE; WINDOW], rest: [0; WINDOW] };

// ─── Réemploi des emplacements libérés (anti-churn, MEMORY_ARCH.md §10.8) ─────────

/// Classes de taille du réemploi, à deux niveaux comme TLSF : sous [`RECYCLE_EXACT`]
/// octets, une classe par granule (2 o) ; au-delà, la puissance de 2 puis
/// [`RECYCLE_SUB_BITS`] bits de plus, soit au plus 12,5 % d'écart dans une classe.
const RECYCLE_SUB_BITS: u32 = 3;
const RECYCLE_EXACT: usize = 64;
const RECYCLE_EXACT_CLASSES: usize = RECYCLE_EXACT / 2;
/// Plus grand emplacement d'un bloc : `BLOCK` (bit de poids fort 16).
const RECYCLE_CLASSES: usize =
    RECYCLE_EXACT_CLASSES + ((BLOCK_SHIFT as usize + 1 - RECYCLE_EXACT.trailing_zeros() as usize) << RECYCLE_SUB_BITS);
const _: () = assert!(RECYCLE_CLASSES <= 128, "masque u128");
/// Entrées au plus par classe : chaque classe a sa région virtuelle de
/// `RECYCLE_CAP_MAX × RECYCLE_ENTRY` octets (rangée par classe, `c × RECYCLE_CAP_MAX + i`),
/// comptée au registre page par page, jusqu'à la profondeur atteinte par cette classe
/// seule : une classe chargée ne fait pas payer les 119 autres.
const RECYCLE_CAP_MAX: usize = 1 << 20;
/// Plafond par classe sans `maxmemory`, et plancher avec.
const RECYCLE_CAP: usize = 4096;
/// Sous `maxmemory` : octets d'emplacements gardés par classe au plus, `maxmemory /
/// RECYCLE_SLOTS_DIV`. L'éviction à l'admission rend des emplacements par rafales ; une
/// table trop courte les laisse en trous que seul le GC reprend (écrivains en attente de
/// ses passes, queue de latence proportionnelle à la taille de la base).
const RECYCLE_SLOTS_DIV: u64 = 64;
/// … et octets d'entrées par classe au plus, `maxmemory / RECYCLE_ENTRIES_DIV` (les
/// petites classes : 16 o d'entrée pour quelques octets d'emplacement).
const RECYCLE_ENTRIES_DIV: u64 = 256;
/// Entrées regardées par classe (les plus récentes) avant la suivante.
const RECYCLE_SCAN: usize = 16;
/// Plus petit emplacement réemployable : en-tête court (4 o) + 1 octet, arrondi.
const RECYCLE_MIN: usize = 6;
/// Valeur (`SharedByte`) : classes au-dessus de la sienne où elle peut prendre un
/// emplacement entier, sans découpe (12,5 % d'écart par classe, donc ≤ ~37 % de perte
/// interne au pire, rendue au retour de l'emplacement dans sa classe).
const KEEP_CLASS_SPAN: usize = 2;
/// Entrée : `décalage << 16 | granules` (`u64`), puis la génération du bloc (`u32`).
const RECYCLE_ENTRY: usize = 16;
const RECYCLE_CLASS_BYTES: usize = RECYCLE_CAP_MAX * RECYCLE_ENTRY;
const RECYCLE_BYTES: usize = RECYCLE_CLASSES * RECYCLE_CLASS_BYTES;

/// Plus petit emplacement de la classe `c` (inverse de [`recycle_class`]).
fn recycle_class_min(c: usize) -> usize {
    if c < RECYCLE_EXACT_CLASSES {
        return (c * 2).max(RECYCLE_MIN);
    }
    let k = c - RECYCLE_EXACT_CLASSES;
    let fl = RECYCLE_EXACT.trailing_zeros() as usize + (k >> RECYCLE_SUB_BITS);
    (1 << fl) + ((k & ((1 << RECYCLE_SUB_BITS) - 1)) << (fl - RECYCLE_SUB_BITS as usize))
}

/// Plafond de la classe `c` sous `maxmemory` (voir [`RECYCLE_SLOTS_DIV`]).
fn recycle_cap_for(maxmemory: u64, c: usize) -> usize {
    let slots = maxmemory / RECYCLE_SLOTS_DIV / recycle_class_min(c) as u64;
    let entries = maxmemory / RECYCLE_ENTRIES_DIV / RECYCLE_ENTRY as u64;
    (slots.min(entries) as usize).clamp(RECYCLE_CAP, RECYCLE_CAP_MAX)
}

/// Classe de réemploi d'un emplacement de `size` octets (pair, ≤ [`BLOCK`]).
#[inline]
fn recycle_class(size: usize) -> usize {
    if size < RECYCLE_EXACT {
        return size / 2;
    }
    let fl = usize::BITS - 1 - size.leading_zeros();
    let sl = (size >> (fl - RECYCLE_SUB_BITS)) & ((1 << RECYCLE_SUB_BITS) - 1);
    RECYCLE_EXACT_CLASSES + (((fl - RECYCLE_EXACT.trailing_zeros()) as usize) << RECYCLE_SUB_BITS) + sl
}

/// Compteurs du réemploi (`INFO`).
#[derive(Clone, Copy, Default, Debug)]
pub struct RecycleStats {
    /// Allocations servies par la table.
    pub hits: u64,
    /// Allocations servies par le bump alors que la table était active.
    pub misses: u64,
    /// Emplacements mis dans la table (libérations et restes).
    pub pushed: u64,
    /// Emplacements laissés en trou, classe pleine.
    pub full: u64,
    /// Entrées périmées jetées (bloc rendu ou marqué entre-temps).
    pub stale: u64,
    /// Octets des restes trop petits pour la table, perdus en trous.
    pub lost_bytes: u64,
    /// Entrées et octets en attente (périmées comprises jusqu'au balayage).
    pub entries: u64,
    pub bytes: u64,
}

/// Classes de la nurserie (pages des nœuds sans en-tête, MEMORY_ARCH.md §17.2 ter).
const NURSERY_SIZES: [usize; 5] = [16, 32, 64, 96, 128];

/// Blocs de nurserie gardés ouverts par classe (`RADIXOX_NURSERY_WINDOW`, 1 à
/// [`NURSERY_WINDOW_MAX`]).
const NURSERY_WINDOW: usize = 32;
const NURSERY_WINDOW_MAX: usize = 64;

/// Nurserie anti-churn d'une classe : un bloc ouvert découpé en cases de la taille de la
/// classe, une case libérée est reprise tout de suite (les pages qui changent de classe
/// pendant un chargement ne laissent pas de trou). Chaque classe garde une fenêtre de
/// blocs ouverts ; tous pleins, le plus ancien se ferme et devient un bloc normal du pool
/// (son compteur de vivants est déjà juste), un neuf prend sa place.
#[derive(Clone, Copy)]
struct Nursery {
    block: u32,
    /// Bit à 1 = case libre ; `summary` : bit `w` si `free[w]` n'est pas nul.
    free: [u64; BLOCK / 16 / 64],
    summary: u64,
}

const NO_NURSERY: Nursery = Nursery { block: NONE, free: [0; BLOCK / 16 / 64], summary: 0 };

#[inline]
fn nursery_class(size: usize) -> Option<usize> {
    NURSERY_SIZES.iter().position(|&s| s == size)
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    /// Somme des emplacements vivants.
    pub live_bytes: u64,
    /// Blocs pris (occupés ou ouverts).
    pub held_blocks: u64,
    pub pages_active: u64,
    pub pages_empty: u64,
    pub pages_released: u64,
    /// Pages neuves ou rendues reprises dans la boucle : faute de page synchrone (v1).
    pub sync_faults: u64,
    /// Allocations repliées en externe, plage pleine.
    pub range_full: u64,
    /// Tables par bloc (compteurs, bits), pages résidentes jusqu'à la dernière page servie.
    pub meta_resident: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct GcStats {
    pub running: bool,
    pub passes: u64,
    pub evacuated_objects: u64,
    pub evacuated_bytes: u64,
    /// Objets d'un bloc marqué tenus ailleurs (rc > 1) pendant une save : pas déplacés.
    pub pinned: u64,
    /// Objets d'un bloc marqué tenus ailleurs (rc > 1) hors save : recopiés, l'ancien
    /// rendu au dernier `drop` de ses autres détenteurs (MEMORY_ARCH.md §8.4).
    pub copied_shared: u64,
    /// Blocs démarqués après [`MAX_MARKED_PASSES`] passes sans se vider.
    pub unmarked_blocks: u64,
    /// Pages prises faute de bloc libre pendant une passe.
    pub fresh_pages: u64,
    pub last_pass_ms: u64,
    /// Blocs marqués en ce moment.
    pub marked_blocks: u64,
}

/// Ce qu'une passe marque.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mark {
    /// Niveau A : les blocs fermés sous ce seuil de densité, les plus creux d'abord.
    Blocks(f64),
    /// Niveau B, au repos : tous les blocs des pages les plus creuses, denses compris,
    /// pour vider des pages entières et les rendre au système (M9).
    Pages,
    /// Tous les blocs non vides, curseurs fermés, sans limite de réserve (tests).
    All,
    /// Éviction par blocs (MEMORY_ARCH.md §10.7) : au plus `n` blocs de valeurs, les moins
    /// vivants d'abord ; la passe évince les chaînes froides qu'ils tiennent et déplace le
    /// reste. Les vivants à déplacer sont estimés à [`EVICT_KEEP`] des vivants marqués.
    Evict(u32),
}

/// Part des vivants d'un bloc désigné que l'éviction par blocs compte déplacer (valeurs
/// chaudes, objets jamais évincés) : borne le marquage dans le budget du GC. La passe
/// évince tout ce qui peut l'être une fois ce budget recopié (`GcPass`).
pub const EVICT_KEEP: f64 = 0.5;

/// Tranches de vivants de l'ordre de désignation de l'éviction par blocs : dans une
/// tranche, les blocs les plus anciens d'abord.
const EVICT_LIVE_BUCKETS: u64 = 8;

/// Fin d'une passe, pour le journal.
#[derive(Clone, Copy, Debug)]
pub struct PassReport {
    pub freed_bytes: u64,
    pub still_marked: u64,
    pub unmarked: u64,
    pub ms: u64,
}

pub struct Pool {
    base: usize,
    nb_pages: u32,
    /// Granules vivants, un `u16` par bloc.
    live: *mut u16,
    /// Bloc courant d'un curseur : un compteur à 0 ne le libère pas.
    open: *mut u64,
    /// Bloc à évacuer par la passe en cours (ou la suivante).
    marked: *mut u64,
    /// Bloc d'un curseur à poignée (§19) : ne contient que des objets à poignée.
    handled: *mut u64,
    /// Fin de remplissage d'un bloc à poignée, en granules, tenue à la fermeture du curseur ;
    /// sur un bloc sans poignée : indice + 1 dans `nurseries` tant qu'il y est ouvert, sinon 0.
    fill: *mut u16,
    /// Bloc d'un curseur de valeurs (`MAIN`, `SURVIVOR`) : candidat de l'éviction par blocs
    /// (MEMORY_ARCH.md §10.7).
    values: *mut u64,
    /// Rang d'ouverture d'un bloc de valeurs (`opened` à sa prise) : l'éviction par blocs
    /// prend les plus anciens d'abord, à vivants comparables.
    born: *mut u32,
    /// Blocs de valeurs ouverts depuis le démarrage.
    opened: u32,
    maps: [(*mut u8, usize); 10],
    /// Registre des pages (MEMORY_ARCH.md §10.4) : pages de données comptées (prises neuves
    /// ou rendues, jusqu'à leur rendu), et tables par bloc.
    charged_pages: u64,
    /// Blocs rendus un par un dans des pages comptées (somme des `gone`) : hors registre.
    gone_blocks: u64,
    meta_pages: [crate::pages::Tranches; 9],
    pages: Vec<PageState>,
    next_page: u32,
    /// Pages actives trouées (1 à 31 blocs libres), une liste chaînée par nombre de blocs
    /// libres ; `by_free_mask` : bit `n` si la liste `n` n'est pas vide. Un bloc se prend
    /// dans la page la plus occupée : les survivants et les nouvelles valeurs remplissent
    /// les pages pleines, les pages clairsemées se vident et se rendent (MEMORY_ARCH.md §15).
    by_free: [u32; BLOCKS_PER_PAGE as usize],
    by_free_mask: u32,
    empty_pages: VecDeque<(u32, Instant)>,
    released_pages: Vec<u32>,
    /// Pages prêtées ([`lend_page`]) : au registre, comptées dans la réserve, hors GC.
    lent_pages: Vec<u32>,
    cursors: [Cursor; CURSORS],
    windows: [Window; CURSORS],
    decay: Duration,
    reserve_div: u64,
    live_bytes: u64,
    held_blocks: u64,
    sync_faults: u64,
    range_full: u64,
    /// Blocs marqués et passes déjà traversées.
    marked_list: Vec<(u32, u8)>,
    gc: GcStats,
    pass_started: Option<Instant>,
    /// Blocs marqués libérés depuis le début de la passe.
    freed_in_pass: u64,
    suspended_until: Option<Instant>,
    /// Une écriture a été refusée alors qu'il y a de quoi récupérer ([`gc_press`]) : la
    /// prochaine passe démarre au seuil du repos, même sous charge.
    pressed: bool,
    /// Pages vidées par la passe en cours (mode pages).
    evacuating: Vec<u32>,
    /// La passe en cours est une éviction par blocs : sa fin ne suspend pas le GC, même
    /// si elle rend peu (elle est déclenchée par la limite, pas par la fragmentation).
    evict_pass: bool,
    /// Octets alloués depuis le démarrage, survivants du GC compris (débit des écritures,
    /// [`written_bytes`]).
    allocated: u64,
    /// Fenêtres des classes, `nursery_window` blocs chacune : la classe `n` occupe
    /// `[n * nursery_window, (n + 1) * nursery_window)`.
    nurseries: Vec<Nursery>,
    nursery_window: usize,
    /// Par classe : bit `j` si le bloc `j` de la fenêtre a une case libre ; prochain bloc
    /// à fermer quand tous sont pleins.
    nursery_avail: [u64; NURSERY_SIZES.len()],
    nursery_victim: [u8; NURSERY_SIZES.len()],
    /// `RADIXOX_NURSERY=0` : les classes passent par le curseur des structures (mesures).
    nursery_on: bool,
    /// [`no_huge_pages`] : rendre des blocs un par un libère vraiment.
    no_thp: bool,
    /// Génération d'un bloc, `u32` par bloc : +1 à chaque rendu. Une entrée de la table de
    /// réemploi n'est valable que si la génération de son bloc n'a pas changé.
    block_gen: *mut u32,
    /// Table de réemploi ([`RECYCLE_ENTRY`], par profondeur).
    recycle: *mut u8,
    recycle_len: [u32; RECYCLE_CLASSES],
    /// Anneau par classe : position physique de l'entrée la plus ancienne. Une classe
    /// pleine jette la plus ancienne pour garder la nouvelle (les restes inutiles vieillissent
    /// et sortent au lieu de boucher la classe).
    recycle_start: [u32; RECYCLE_CLASSES],
    /// Bit `c` : la classe `c` a au moins une entrée.
    recycle_mask: u128,
    /// Entrées au plus par classe.
    recycle_cap: [u32; RECYCLE_CLASSES],
    /// Table de réemploi active (`RADIXOX_RECYCLE_CAP` ≠ 0).
    recycle_on: bool,
    /// Plafond imposé (`RADIXOX_RECYCLE_CAP`), sinon d'après `maxmemory`.
    recycle_fixed: bool,
    /// Pages de la table comptées au registre, par classe.
    recycle_pages: [crate::pages::Tranches; RECYCLE_CLASSES],
    recycle_stats: RecycleStats,
}

/// `mmap` anonyme `MAP_NORESERVE` : rien n'est engagé avant d'être touché.
fn map(len: usize) -> Option<*mut u8> {
    crate::sys::map_anon(len, true).ok()
}

#[inline]
fn bit(bits: *mut u64, b: u32) -> bool {
    unsafe { *bits.add(b as usize / 64) & (1 << (b % 64)) != 0 }
}

#[inline]
fn set_bit(bits: *mut u64, b: u32, on: bool) {
    let w = unsafe { &mut *bits.add(b as usize / 64) };
    if on { *w |= 1 << (b % 64) } else { *w &= !(1 << (b % 64)) }
}

impl Pool {
    /// Plage de `virt` octets (arrondie à la page). `None` si un `mmap` échoue.
    pub fn new(virt: usize, decay: Duration, reserve_div: u64) -> Option<Self> {
        let nb_pages = (virt / PAGE).clamp(1, (u32::MAX / BLOCKS_PER_PAGE) as usize) as u32;
        let virt = nb_pages as usize * PAGE;
        let nb_blocks = nb_pages as usize * BLOCKS_PER_PAGE as usize;
        let bits_len = nb_blocks.div_ceil(64) * 8;
        let lens = [virt + PAGE, nb_blocks * 2, bits_len, bits_len, bits_len, nb_blocks * 2, bits_len, nb_blocks * 4, nb_blocks * 4, RECYCLE_BYTES];
        let mut maps = [(null_mut(), 0); 10];
        for (i, &len) in lens.iter().enumerate() {
            let Some(p) = map(len) else {
                for &(p, len) in &maps[..i] {
                    unsafe { crate::sys::unmap(p, len) };
                }
                return None;
            };
            maps[i] = (p, len);
        }
        let base = (maps[0].0 as usize).next_multiple_of(PAGE);
        unsafe { crate::sys::advise(base as *mut u8, virt, crate::sys::Advice::LinuxHugepage) };
        // Tables par bloc : 2 o ou 1 bit par bloc de 64 Kio, quelques Kio pour des Gio de
        // données. Sous THP `always`, la première écriture de chacune prendrait 2 Mio
        // (4 Mio résidents et 10 Mio comptés pour ~2 Kio utiles) : pages de 4 Kio.
        for &(p, len) in &maps[1..] {
            unsafe { crate::sys::advise(p, len, crate::sys::Advice::LinuxNoHugepage) };
        }
        Some(Self {
            base,
            nb_pages,
            live: maps[1].0 as *mut u16,
            open: maps[2].0 as *mut u64,
            marked: maps[3].0 as *mut u64,
            handled: maps[4].0 as *mut u64,
            fill: maps[5].0 as *mut u16,
            values: maps[6].0 as *mut u64,
            born: maps[7].0 as *mut u32,
            opened: 0,
            meta_pages: core::array::from_fn(|i| crate::pages::Tranches::new(maps[i + 1].0 as usize, crate::pages::PAGE)),
            maps,
            charged_pages: 0,
            gone_blocks: 0,
            pages: Vec::new(),
            next_page: 0,
            by_free: [NONE; BLOCKS_PER_PAGE as usize],
            by_free_mask: 0,
            empty_pages: VecDeque::new(),
            lent_pages: Vec::new(),
            released_pages: Vec::new(),
            cursors: [NO_CURSOR; CURSORS],
            windows: [NO_WINDOW; CURSORS],
            decay,
            reserve_div: reserve_div.max(1),
            live_bytes: 0,
            held_blocks: 0,
            sync_faults: 0,
            range_full: 0,
            marked_list: Vec::new(),
            evict_pass: false,
            allocated: 0,
            gc: GcStats::default(),
            pass_started: None,
            freed_in_pass: 0,
            suspended_until: None,
            pressed: false,
            evacuating: Vec::new(),
            nurseries: vec![NO_NURSERY; NURSERY_SIZES.len() * NURSERY_WINDOW],
            nursery_window: NURSERY_WINDOW,
            nursery_avail: [0; NURSERY_SIZES.len()],
            nursery_victim: [0; NURSERY_SIZES.len()],
            nursery_on: true,
            no_thp: false,
            block_gen: maps[8].0 as *mut u32,
            recycle: maps[9].0,
            recycle_len: [0; RECYCLE_CLASSES],
            recycle_start: [0; RECYCLE_CLASSES],
            recycle_mask: 0,
            recycle_cap: [RECYCLE_CAP as u32; RECYCLE_CLASSES],
            recycle_on: true,
            recycle_fixed: false,
            recycle_pages: core::array::from_fn(|c| crate::pages::Tranches::new(maps[9].0 as usize + c * RECYCLE_CLASS_BYTES, crate::pages::PAGE)),
            recycle_stats: RecycleStats::default(),
        })
    }

    /// Voir [`reusable_bytes`] : O(pages en évacuation), bornées par la réserve du GC.
    fn reusable_bytes(&self) -> u64 {
        let evac: u64 = self
            .evacuating
            .iter()
            .map(|&p| &self.pages[p as usize])
            .filter(|ps| ps.evacuating)
            .map(|ps| (ps.free_mask & !ps.gone).count_ones() as u64)
            .sum();
        let lent = self.lent_pages.len() as u64 * BLOCKS_PER_PAGE as u64;
        (self.charged_pages * BLOCKS_PER_PAGE as u64 - self.held_blocks - self.gone_blocks - evac - lent) * BLOCK as u64
    }

    /// Ce que la réserve laisse au GC : la réserve moins les pages prêtées.
    fn gc_budget(&self) -> u64 {
        self.reserve().saturating_sub((self.lent_pages.len() * PAGE) as u64)
    }

    /// Prête une page entière (2 Mio, alignée sur la page) prise sur la réserve : une page
    /// vide si elle en a, sinon une page neuve (déjà retirée de la limite des données avec
    /// la réserve). `None` si la réserve est entièrement prêtée ou la plage pleine.
    pub fn lend_page(&mut self) -> Option<NonNull<u8>> {
        if ((self.lent_pages.len() + 1) * PAGE) as u64 > self.reserve() {
            return None;
        }
        let p = if let Some((p, _)) = self.empty_pages.pop_back() {
            p
        } else {
            let p = if let Some(p) = self.released_pages.pop() {
                p
            } else if self.next_page < self.nb_pages {
                self.pages.push(PageState { free_mask: u32::MAX, gone: 0, state: PageKind::Released, prev: NONE, next: NONE, evacuating: false });
                self.next_page += 1;
                self.charge_meta();
                self.next_page - 1
            } else {
                self.range_full += 1;
                return None;
            };
            // toute la page au registre, même sans THP : elle sera écrite entière
            crate::pages::charge(PAGE);
            self.charged_pages += 1;
            p
        };
        let ps = &mut self.pages[p as usize];
        debug_assert!(ps.free_mask == u32::MAX && ps.gone == 0, "page prêtée non vide");
        ps.state = PageKind::Lent;
        self.lent_pages.push(p);
        NonNull::new(self.block_addr(p * BLOCKS_PER_PAGE) as *mut u8)
    }

    /// Reprend une page de [`Self::lend_page`] : vide, gardée comme les autres pages vides
    /// (rendue au système au-delà de la réserve, après `decay`).
    ///
    /// # Safety
    /// `ptr` vient de `lend_page` et n'a pas encore été repris ; plus rien ne le lit
    /// (pas d'écriture du noyau en vol).
    pub unsafe fn take_back(&mut self, ptr: NonNull<u8>) {
        let p = ((ptr.as_ptr() as usize - self.base) / PAGE) as u32;
        let i = self.lent_pages.iter().position(|&q| q == p).expect("page non prêtée");
        self.lent_pages.swap_remove(i);
        self.pages[p as usize].state = PageKind::Empty;
        self.empty_pages.push_back((p, Instant::now()));
    }

    pub fn stats(&self) -> Stats {
        let (empty, released) = (self.empty_pages.len() as u64, self.released_pages.len() as u64);
        Stats {
            live_bytes: self.live_bytes,
            held_blocks: self.held_blocks,
            pages_active: self.next_page as u64 - empty - released,
            pages_empty: empty,
            pages_released: released,
            sync_faults: self.sync_faults,
            range_full: self.range_full,
            meta_resident: self.meta_resident(),
        }
    }

    /// Pages résidentes des tables par bloc (`live`, `open`, `marked`, `handled`, `fill`) :
    /// chacune écrite par le début, jusqu'au dernier bloc servi.
    fn meta_resident(&self) -> u64 {
        let blocks = self.next_page as usize * BLOCKS_PER_PAGE as usize;
        let (u16s, bits) = (blocks * 2, blocks.div_ceil(64) * 8);
        let used = [u16s, bits, bits, bits, u16s, bits, u16s * 2, u16s * 2, RECYCLE_BYTES];
        self.maps[1..].iter().zip(used).map(|(&(p, len), n)| crate::resident::region(p as usize, n, len)).sum()
    }

    pub fn gc_stats(&self) -> GcStats {
        GcStats { marked_blocks: self.marked_list.len() as u64, ..self.gc }
    }

    /// Réserve : `max(2 pages, vivants / div)` (§16.6), gardée même vide.
    pub fn reserve(&self) -> u64 {
        (2 * PAGE as u64).max(self.live_bytes / self.reserve_div)
    }

    #[inline]
    fn block_addr(&self, b: u32) -> usize {
        self.base + ((b as usize) << BLOCK_SHIFT)
    }

    /// Bloc de l'adresse `a`, `None` hors de la plage.
    #[inline]
    fn block_of_addr(&self, a: usize) -> Option<u32> {
        let off = a.wrapping_sub(self.base);
        (off < self.nb_pages as usize * PAGE).then_some((off >> BLOCK_SHIFT) as u32)
    }

    #[inline]
    fn live(&mut self, b: u32) -> &mut u16 {
        unsafe { &mut *self.live.add(b as usize) }
    }

    /// `b` devient un bloc de valeurs, le plus jeune.
    fn note_value_block(&mut self, b: u32) {
        set_bit(self.values, b, true);
        unsafe { *self.born.add(b as usize) = self.opened };
        self.opened = self.opened.wrapping_add(1);
    }

    #[inline]
    fn is_open(&self, b: u32) -> bool {
        bit(self.open, b)
    }

    /// L'objet d'en-tête `a` est dans un bloc marqué.
    #[inline]
    pub fn is_marked_addr(&self, a: usize) -> bool {
        self.block_of_addr(a).is_some_and(|b| bit(self.marked, b))
    }

    /// Emplacement de `size` octets (pair, ≤ [`BLOCK`]). Nul si la plage est pleine.
    #[inline]
    pub fn alloc(&mut self, size: usize) -> *mut u8 {
        self.alloc_in(MAIN, size)
    }

    /// Destination du GC : curseur et fenêtre à part, les survivants restent denses.
    #[inline]
    pub fn alloc_survivor(&mut self, size: usize) -> *mut u8 {
        self.alloc_in(SURVIVOR, size)
    }

    /// Objet de structure aligné sur 8 (`size` multiple de 8, ≤ [`BLOCK`]).
    #[inline]
    pub fn alloc8(&mut self, size: usize) -> *mut u8 {
        debug_assert!(size.is_multiple_of(8));
        self.alloc_in(STRUCT, size)
    }

    /// Destination du GC pour un objet de structure aligné sur 8.
    #[inline]
    pub fn alloc8_survivor(&mut self, size: usize) -> *mut u8 {
        self.alloc_in(STRUCT_SURVIVOR, size)
    }

    /// Objet de structure à classe fixe (16, 32, 64, 96 ou 128 o) : dans la nurserie de sa
    /// classe ; autre taille : comme [`alloc8`](Self::alloc8). Se libère par [`free`](Self::free).
    #[inline]
    pub fn alloc_class8(&mut self, size: usize) -> *mut u8 {
        match nursery_class(size) {
            Some(n) if self.nursery_on => self.alloc_nursery(n),
            _ => self.alloc8(size),
        }
    }

    /// Fenêtre de `w` blocs par classe, avant toute allocation de classe.
    fn set_nursery_window(&mut self, w: usize) {
        debug_assert!(self.nurseries.iter().all(|nu| nu.block == NONE));
        self.nursery_window = w.clamp(1, NURSERY_WINDOW_MAX);
        self.nurseries = vec![NO_NURSERY; NURSERY_SIZES.len() * self.nursery_window];
        self.nursery_avail = [0; NURSERY_SIZES.len()];
    }

    fn alloc_nursery(&mut self, n: usize) -> *mut u8 {
        let size = NURSERY_SIZES[n];
        if self.nursery_avail[n] == 0 && !self.nursery_refill(n) {
            return null_mut();
        }
        let j = self.nursery_avail[n].trailing_zeros() as usize;
        let nu = &mut self.nurseries[n * self.nursery_window + j];
        let w = nu.summary.trailing_zeros() as usize;
        let i = nu.free[w].trailing_zeros() as usize;
        nu.free[w] &= nu.free[w] - 1;
        if nu.free[w] == 0 {
            nu.summary &= !(1 << w);
            if nu.summary == 0 {
                self.nursery_avail[n] &= !(1 << j);
            }
        }
        let b = nu.block;
        *self.live(b) += (size / 2) as u16;
        self.live_bytes += size as u64;
        (self.block_addr(b) + (w * 64 + i) * size) as *mut u8
    }

    /// Fenêtre de la classe `n` pleine : une place vide, sinon la plus ancienne (pleine,
    /// fermée : bloc normal du pool), reçoit un bloc neuf. Faux si la plage est pleine.
    #[cold]
    fn nursery_refill(&mut self, n: usize) -> bool {
        let w0 = n * self.nursery_window;
        let k = match (w0..w0 + self.nursery_window).find(|&k| self.nurseries[k].block == NONE) {
            Some(k) => k,
            None => {
                let v = self.nursery_victim[n] as usize;
                self.nursery_victim[n] = ((v + 1) % self.nursery_window) as u8;
                let old = self.nurseries[w0 + v].block;
                self.nurseries[w0 + v] = NO_NURSERY;
                unsafe { *self.fill.add(old as usize) = 0 };
                self.close_block(old);
                w0 + v
            }
        };
        let Some(b) = self.take_block() else { return false };
        self.nursery_avail[n] |= 1 << (k - w0);
        let slots = BLOCK / NURSERY_SIZES[n];
        unsafe { *self.fill.add(b as usize) = (k + 1) as u16 };
        let nu = &mut self.nurseries[k];
        nu.block = b;
        for (w, word) in nu.free.iter_mut().enumerate().take(slots.div_ceil(64)) {
            *word = if (w + 1) * 64 <= slots { !0 } else { (1 << (slots % 64)) - 1 };
            nu.summary |= 1 << w;
        }
        true
    }

    /// Objet à poignée (§19, `size` pair, ≤ [`MEDIUM`]) : bump seul.
    #[inline]
    pub fn alloc_handled(&mut self, size: usize) -> *mut u8 {
        debug_assert!(size <= MEDIUM);
        self.alloc_in(HANDLED, size)
    }

    /// Évacuation des blocs à poignée marqués (§19.3), à partir du rang `from` de la liste
    /// des blocs marqués : chaque objet vivant est recopié au curseur des survivants à
    /// poignée et sa case réécrite ; aucune structure n'est visitée. Un bloc à la fois,
    /// jusqu'à `max_bytes` recopiés (ajoutés à `moved`). Rend le rang où reprendre, `None`
    /// à la fin de la liste ; plage pleine : fin aussi (le reste attend la passe suivante).
    pub fn evacuate_handled(&mut self, table: &mut crate::handle::Handles, from: u32, max_bytes: usize, moved: &mut usize) -> Option<u32> {
        use crate::handle::{DEAD, obj_size};
        let mut i = from as usize;
        while i < self.marked_list.len() {
            if *moved >= max_bytes {
                return Some(i as u32);
            }
            let b = self.marked_list[i].0;
            i += 1;
            if !bit(self.marked, b) || !bit(self.handled, b) {
                continue;
            }
            let start = self.block_addr(b);
            let end = start + unsafe { *self.fill.add(b as usize) } as usize * 2;
            let mut a = start;
            while a < end {
                let head = unsafe { (a as *const u16).read() };
                let size = obj_size((head & !DEAD) as usize);
                if head & DEAD == 0 {
                    let h = unsafe { ((a + 2) as *const u32).read_unaligned() };
                    let new = self.alloc_in(HANDLED_SURVIVOR, size);
                    if new.is_null() {
                        return None;
                    }
                    let last = *self.live(b) as usize * 2 == size;
                    unsafe {
                        core::ptr::copy_nonoverlapping(a as *const u8, new, size);
                        (a as *mut u16).write(head | DEAD);
                        self.free(a as *mut u8, size);
                    }
                    table.set(h, new as usize);
                    self.note_evacuated(size);
                    *moved += size;
                    if last {
                        break; // bloc libéré (et rempli de 0xDB en débogage)
                    }
                }
                a += size;
            }
        }
        None
    }

    /// Les objets vivants d'un bloc à poignée, `(adresse, poignée, taille)` (vérificateur).
    pub fn handled_objects(&self, mut f: impl FnMut(usize, u32, usize)) {
        use crate::handle::{DEAD, obj_size};
        for b in 0..self.next_page * BLOCKS_PER_PAGE {
            if !bit(self.handled, b) {
                continue;
            }
            let start = self.block_addr(b);
            let end = match self.cursors.iter().find(|c| c.block == b) {
                Some(c) => c.top,
                None => start + unsafe { *self.fill.add(b as usize) } as usize * 2,
            };
            let mut a = start;
            while a < end {
                let head = unsafe { (a as *const u16).read() };
                let size = obj_size((head & !DEAD) as usize);
                if head & DEAD == 0 {
                    f(a, unsafe { ((a + 2) as *const u32).read_unaligned() }, size);
                }
                a += size;
            }
        }
    }

    /// Granules vivants du bloc de `a` (vérificateur).
    pub fn live_of_addr(&self, a: usize) -> Option<u64> {
        self.block_of_addr(a).map(|b| unsafe { *self.live.add(b as usize) } as u64)
    }

    /// Plage du pool : `(base, octets)`.
    pub fn range(&self) -> (usize, usize) {
        (self.base, self.nb_pages as usize * PAGE)
    }

    /// `a` est dans la plage du pool.
    #[inline]
    pub fn owns(&self, a: usize) -> bool {
        self.block_of_addr(a).is_some()
    }

    #[inline(always)]
    fn alloc_in(&mut self, k: usize, size: usize) -> *mut u8 {
        debug_assert!(size.is_multiple_of(2) && size <= BLOCK);
        if size > MEDIUM {
            return self.alloc_medium(k, size);
        }
        let c = &mut self.cursors[k];
        if c.top + size <= c.end {
            let p = c.top;
            c.top += size;
            let b = c.block;
            *self.live(b) += (size / 2) as u16;
            self.live_bytes += size as u64;
            self.allocated += size as u64;
            return p as *mut u8;
        }
        self.alloc_bump_slow(k, size)
    }

    #[cold]
    fn alloc_bump_slow(&mut self, k: usize, size: usize) -> *mut u8 {
        self.close_cursor(k);
        let Some(b) = self.take_block() else { return null_mut() };
        let a = self.block_addr(b);
        self.cursors[k] = Cursor { block: b, top: a, end: a + BLOCK };
        if k >= HANDLED {
            set_bit(self.handled, b, true);
        }
        if k <= SURVIVOR {
            self.note_value_block(b);
        }
        self.alloc_in(k, size)
    }

    /// Le curseur `k` lâche son bloc ; celui d'un curseur à poignée garde sa fin de
    /// remplissage, borne de son parcours.
    fn close_cursor(&mut self, k: usize) {
        let c = self.cursors[k];
        if c.block == NONE {
            return;
        }
        if k >= HANDLED {
            unsafe { *self.fill.add(c.block as usize) = ((c.top - self.block_addr(c.block)) / 2) as u16 };
        }
        self.cursors[k] = NO_CURSOR;
        self.close_block(c.block);
    }

    #[inline(never)]
    fn alloc_medium(&mut self, k: usize, size: usize) -> *mut u8 {
        let g = (size / 2) as u16;
        let w = &self.windows[k];
        let mut best: Option<usize> = None;
        for i in 0..WINDOW {
            if w.rest[i] >= g && best.is_none_or(|j| w.rest[i] < w.rest[j]) {
                best = Some(i);
            }
        }
        let i = match best {
            Some(i) => i,
            None => {
                let Some(b) = self.take_block() else { return null_mut() };
                let w = &self.windows[k];
                let i = match w.rest.iter().position(|&r| r == 0) {
                    Some(i) => i,
                    None => {
                        let j = (0..WINDOW).min_by_key(|&j| w.rest[j]).unwrap();
                        self.close_case(k, j);
                        j
                    }
                };
                self.windows[k].block[i] = b;
                self.windows[k].rest[i] = (BLOCK / 2) as u16;
                if k <= SURVIVOR {
                    self.note_value_block(b);
                }
                i
            }
        };
        let b = self.windows[k].block[i];
        let p = self.block_addr(b) + BLOCK - self.windows[k].rest[i] as usize * 2;
        self.windows[k].rest[i] -= g;
        *self.live(b) += g;
        self.live_bytes += size as u64;
        self.allocated += size as u64;
        if (self.windows[k].rest[i] as usize) * 2 < MEDIUM {
            self.close_case(k, i);
        }
        p as *mut u8
    }

    fn close_case(&mut self, k: usize, i: usize) {
        let b = self.windows[k].block[i];
        self.windows[k].block[i] = NONE;
        self.windows[k].rest[i] = 0;
        self.close_block(b);
    }

    /// Ferme tous les curseurs, fenêtres et nurseries (passe forcée des tests).
    fn close_cursors(&mut self) {
        self.nursery_avail = [0; NURSERY_SIZES.len()];
        for k in 0..self.nurseries.len() {
            let b = self.nurseries[k].block;
            self.nurseries[k] = NO_NURSERY;
            if b != NONE {
                unsafe { *self.fill.add(b as usize) = 0 };
                self.close_block(b);
            }
        }
        for k in 0..CURSORS {
            self.close_cursor(k);
            for i in 0..WINDOW {
                if self.windows[k].rest[i] != 0 {
                    self.close_case(k, i);
                }
            }
        }
    }

    /// Le bloc quitte son curseur ; vide, il est libéré.
    fn close_block(&mut self, b: u32) {
        set_bit(self.open, b, false);
        if *self.live(b) == 0 {
            self.release_block(b);
        }
    }

    /// Rend l'emplacement `ptr` de `size` octets.
    ///
    /// # Safety
    /// `ptr` vient de [`Pool::alloc`] de ce pool avec la même `size`, pas encore rendu.
    #[inline]
    pub unsafe fn free(&mut self, ptr: *mut u8, size: usize) {
        unsafe { self.free_kept(ptr, size) };
    }

    /// [`free`](Self::free) ; vrai si l'emplacement reste un trou d'un bloc fermé, tenu et
    /// non marqué (réemployable).
    #[inline]
    unsafe fn free_kept(&mut self, ptr: *mut u8, size: usize) -> bool {
        let addr = ptr as usize;
        let b = ((addr - self.base) >> BLOCK_SHIFT) as u32;
        let g = (size / 2) as u16;
        let live = self.live(b);
        debug_assert!(*live >= g);
        *live -= g;
        let now_empty = *live == 0;
        self.live_bytes -= size as u64;
        if self.is_open(b) {
            self.rewind(b, addr, size, now_empty);
            false
        } else if now_empty {
            self.release_block(b);
            false
        } else {
            !bit(self.marked, b)
        }
    }

    /// Forme courte libérée (`short_free`) : rendue, puis gardée entière dans la table de
    /// réemploi si son bloc reste tenu.
    ///
    /// # Safety
    /// Comme [`Pool::free`].
    #[inline]
    pub unsafe fn free_short(&mut self, ptr: *mut u8, size: usize) {
        if unsafe { self.free_kept(ptr, size) } && self.recycle_on {
            self.recycle_push(ptr as usize, size);
        }
    }

    /// Écrasement plus court (`short_shrink`) : la fin rendue va à la table de réemploi.
    ///
    /// # Safety
    /// Comme [`Pool::shrink`].
    #[inline]
    pub unsafe fn shrink_short(&mut self, ptr: *mut u8, old: usize, new: usize) {
        unsafe { self.shrink(ptr, old, new) };
        let b = ((ptr as usize - self.base) >> BLOCK_SHIFT) as u32;
        if self.recycle_on && old - new >= RECYCLE_MIN && !self.is_open(b) && !bit(self.marked, b) {
            self.recycle_push(ptr as usize + new, old - new);
        }
    }

    /// Emplacement d'une forme courte hors valeurs (chemins de clé…) : la table de
    /// réemploi d'abord, par découpe (la taille exacte est rendue), sinon le bump.
    #[inline]
    pub fn alloc_short(&mut self, size: usize) -> *mut u8 {
        if self.recycle_mask != 0 {
            if let Some(p) = self.recycle_take(size) {
                return p;
            }
            self.recycle_stats.misses += 1;
        }
        self.alloc(size)
    }

    #[inline]
    fn recycle_entry(&self, c: usize, i: usize) -> (*mut u64, *mut u32) {
        let k = c * RECYCLE_CAP_MAX + (self.recycle_start[c] as usize + i) % self.recycle_cap[c] as usize;
        unsafe {
            let e = self.recycle.add(k * RECYCLE_ENTRY);
            (e as *mut u64, e.add(8) as *mut u32)
        }
    }

    /// Range un trou de `size` octets à `addr` (bloc fermé, tenu, non marqué).
    fn recycle_push(&mut self, addr: usize, size: usize) {
        if size < RECYCLE_MIN {
            self.recycle_stats.lost_bytes += size as u64;
            return;
        }
        let c = recycle_class(size);
        let cap = self.recycle_cap[c] as usize;
        if self.recycle_len[c] as usize >= cap {
            // la plus ancienne redevient un simple trou
            let old = self.recycle_size_at(c, 0);
            self.recycle_start[c] = ((self.recycle_start[c] as usize + 1) % cap) as u32;
            self.recycle_len[c] -= 1;
            self.recycle_stats.entries -= 1;
            self.recycle_stats.bytes -= old as u64;
            self.recycle_stats.full += 1;
        }
        let n = self.recycle_len[c] as usize;
        let off = addr - self.base;
        let b = (off >> BLOCK_SHIFT) as u32;
        let phys = (self.recycle_start[c] as usize + n) % cap;
        self.recycle_pages[c].ensure((phys + 1) * RECYCLE_ENTRY);
        let (e, g) = self.recycle_entry(c, n);
        unsafe {
            *e = ((off as u64) << 16) | (size / 2) as u64;
            *g = *self.block_gen.add(b as usize);
        }
        self.recycle_len[c] = n as u32 + 1;
        self.recycle_mask |= 1 << c;
        self.recycle_stats.pushed += 1;
        self.recycle_stats.entries += 1;
        self.recycle_stats.bytes += size as u64;
    }

    /// Entrée `i` de la classe `c` : (adresse, taille) si son bloc est toujours le même
    /// et pas marqué.
    #[inline]
    fn recycle_valid(&self, c: usize, i: usize) -> Option<(usize, usize)> {
        let (e, g) = self.recycle_entry(c, i);
        let (e, g) = unsafe { (*e, *g) };
        let off = (e >> 16) as usize;
        let b = (off >> BLOCK_SHIFT) as u32;
        (unsafe { *self.block_gen.add(b as usize) } == g && !bit(self.marked, b)).then_some((self.base + off, (e & 0xFFFF) as usize * 2))
    }

    /// Retire l'entrée `i` de la classe `c` (la dernière prend sa place).
    fn recycle_remove(&mut self, c: usize, i: usize, size: usize) {
        let last = self.recycle_len[c] as usize - 1;
        if i != last {
            let (e, g) = self.recycle_entry(c, i);
            let (le, lg) = self.recycle_entry(c, last);
            unsafe {
                *e = *le;
                *g = *lg;
            }
        }
        self.recycle_len[c] = last as u32;
        if last == 0 {
            self.recycle_mask &= !(1 << c);
        }
        self.recycle_stats.entries -= 1;
        self.recycle_stats.bytes -= size as u64;
    }

    /// Retire une entrée périmée (bloc rendu ou marqué depuis).
    fn recycle_drop_stale(&mut self, c: usize, i: usize) {
        let size = self.recycle_size_at(c, i);
        self.recycle_remove(c, i, size);
        self.recycle_stats.stale += 1;
    }

    fn recycle_size_at(&self, c: usize, i: usize) -> usize {
        let (e, _) = self.recycle_entry(c, i);
        (unsafe { *e } & 0xFFFF) as usize * 2
    }

    /// Meilleur trou pour `size` : dans sa classe (les [`RECYCLE_SCAN`] dernières entrées),
    /// sinon la première classe non vide au-dessus (toute entrée y convient). Le reste
    /// retourne à la table.
    fn recycle_take(&mut self, size: usize) -> Option<*mut u8> {
        let c = recycle_class(size);
        let mut best: Option<(usize, usize, usize)> = None; // (i, addr, taille)
        if self.recycle_mask & (1 << c) != 0 {
            let mut i = self.recycle_len[c] as usize;
            let stop = i.saturating_sub(RECYCLE_SCAN);
            while i > stop {
                i -= 1;
                match self.recycle_valid(c, i) {
                    None => {
                        self.recycle_drop_stale(c, i);
                        best = best.map(|(j, a, s)| if j == self.recycle_len[c] as usize { (i, a, s) } else { (j, a, s) });
                    }
                    Some((a, s)) if s >= size && best.is_none_or(|(_, _, bs)| s < bs) => best = Some((i, a, s)),
                    Some(_) => {}
                }
            }
            if let Some((i, a, s)) = best {
                self.recycle_remove(c, i, s);
                return Some(self.recycle_use(a, s, size));
            }
        }
        let mut mask = self.recycle_mask & !((2u128 << c) - 1);
        while mask != 0 {
            let j = mask.trailing_zeros() as usize;
            while self.recycle_len[j] > 0 {
                let i = self.recycle_len[j] as usize - 1;
                match self.recycle_valid(j, i) {
                    Some((a, s)) => {
                        self.recycle_remove(j, i, s);
                        return Some(self.recycle_use(a, s, size));
                    }
                    None => self.recycle_drop_stale(j, i),
                }
            }
            mask &= !(1 << j);
        }
        None
    }

    /// Emplacement d'une valeur (`SharedByte`), `(ptr, taille de l'emplacement)` : un
    /// emplacement entier de la table, sans découpe, dans sa classe ou au plus
    /// [`KEEP_CLASS_SPAN`] au-dessus (il retournera entier à sa classe : jamais rétrogradé,
    /// MEMORY_ARCH.md §10.8), sinon le bump. `classable` : la valeur sait noter un
    /// emplacement plus grand que sa taille ; sinon taille exacte, par découpe.
    #[inline]
    pub fn alloc_value(&mut self, size: usize, classable: bool) -> (*mut u8, usize) {
        if !classable {
            return (self.alloc_short(size), size);
        }
        if self.recycle_mask != 0 {
            if let Some(r) = self.recycle_take_whole(size) {
                return r;
            }
            self.recycle_stats.misses += 1;
        }
        (self.alloc(size), size)
    }

    /// Un emplacement entier ≥ `size` : sa classe (les plus récentes), puis jusqu'à
    /// [`KEEP_CLASS_SPAN`] classes au-dessus.
    fn recycle_take_whole(&mut self, size: usize) -> Option<(*mut u8, usize)> {
        let c = recycle_class(size);
        let hi = (c + KEEP_CLASS_SPAN).min(RECYCLE_CLASSES - 1);
        for j in c..=hi {
            if self.recycle_mask & (1 << j) == 0 {
                continue;
            }
            let mut i = self.recycle_len[j] as usize;
            let stop = i.saturating_sub(RECYCLE_SCAN);
            while i > stop {
                i -= 1;
                // une entrée périmée retirée a pu ramener la dernière ici : déjà vue
                if i >= self.recycle_len[j] as usize {
                    continue;
                }
                match self.recycle_valid(j, i) {
                    None => self.recycle_drop_stale(j, i),
                    Some((a, s)) if s >= size => {
                        self.recycle_remove(j, i, s);
                        let b = ((a - self.base) >> BLOCK_SHIFT) as u32;
                        *self.live(b) += (s / 2) as u16;
                        self.live_bytes += s as u64;
                        self.allocated += s as u64;
                        self.recycle_stats.hits += 1;
                        return Some((a as *mut u8, s));
                    }
                    Some(_) => {}
                }
            }
        }
        None
    }

    /// Occupe `size` octets du trou (`addr`, `hole`) ; le reste retourne à la table.
    fn recycle_use(&mut self, addr: usize, hole: usize, size: usize) -> *mut u8 {
        let b = ((addr - self.base) >> BLOCK_SHIFT) as u32;
        *self.live(b) += (size / 2) as u16;
        self.live_bytes += size as u64;
        self.allocated += size as u64;
        self.recycle_stats.hits += 1;
        if hole > size {
            self.recycle_push(addr + size, hole - size);
        }
        addr as *mut u8
    }

    /// Retire les entrées périmées (balayage, au relevé et avant une passe du GC).
    pub fn recycle_sweep(&mut self) {
        let mut mask = self.recycle_mask;
        while mask != 0 {
            let c = mask.trailing_zeros() as usize;
            mask &= !(1 << c);
            let mut i = self.recycle_len[c] as usize;
            while i > 0 {
                i -= 1;
                if self.recycle_valid(c, i).is_none() {
                    self.recycle_drop_stale(c, i);
                }
            }
        }
    }

    /// L'emplacement `ptr` passe de `old` à `new` octets (écrasement sur place plus
    /// court) : la fin devient un trou, compté comme tel.
    ///
    /// # Safety
    /// `ptr` vivant, de taille `old` ≥ `new` > 0.
    #[inline]
    pub unsafe fn shrink(&mut self, ptr: *mut u8, old: usize, new: usize) {
        let b = ((ptr as usize - self.base) >> BLOCK_SHIFT) as u32;
        *self.live(b) -= ((old - new) / 2) as u16;
        self.live_bytes -= (old - new) as u64;
    }

    /// Objet d'un bloc encore ouvert : s'il était le dernier, le `top` recule ; si le
    /// bloc est vide, il repart de zéro. Nurserie : la case redevient libre.
    #[cold]
    fn rewind(&mut self, b: u32, addr: usize, size: usize, empty: bool) {
        let start = self.block_addr(b);
        let k = unsafe { *self.fill.add(b as usize) } as usize;
        if k != 0 && !bit(self.handled, b) {
            let k = k - 1;
            let nu = &mut self.nurseries[k];
            let i = (addr - start) / size;
            nu.free[i / 64] |= 1 << (i % 64);
            nu.summary |= 1 << (i / 64);
            self.nursery_avail[k / self.nursery_window] |= 1 << (k % self.nursery_window);
            return;
        }
        for c in &mut self.cursors {
            if c.block == b {
                if empty {
                    c.top = start;
                } else if addr + size == c.top {
                    c.top = addr;
                }
                return;
            }
        }
        let end = start + BLOCK;
        for w in &mut self.windows {
            for i in 0..WINDOW {
                if w.block[i] == b {
                    let top = end - w.rest[i] as usize * 2;
                    if empty {
                        w.rest[i] = (BLOCK / 2) as u16;
                    } else if addr + size == top {
                        w.rest[i] += (size / 2) as u16;
                    }
                    return;
                }
            }
        }
    }

    /// Liste d'une page active trouée : son nombre de blocs libres (1 à 31).
    #[inline]
    fn free_count(&self, p: u32) -> usize {
        self.pages[p as usize].free_mask.count_ones() as usize
    }

    fn list_insert(&mut self, p: u32) {
        let n = self.free_count(p);
        debug_assert!(n > 0 && n < BLOCKS_PER_PAGE as usize);
        let head = self.by_free[n];
        let ps = &mut self.pages[p as usize];
        ps.prev = NONE;
        ps.next = head;
        if head != NONE {
            self.pages[head as usize].prev = p;
        }
        self.by_free[n] = p;
        self.by_free_mask |= 1 << n;
    }

    /// Retire `p` de sa liste ; `n` = le nombre de blocs libres sous lequel elle y est.
    fn list_remove(&mut self, p: u32, n: usize) {
        let PageState { prev, next, .. } = self.pages[p as usize];
        if prev != NONE {
            self.pages[prev as usize].next = next;
        } else {
            self.by_free[n] = next;
            if next == NONE {
                self.by_free_mask &= !(1 << n);
            }
        }
        if next != NONE {
            self.pages[next as usize].prev = prev;
        }
    }

    /// Un bloc libre, marqué ouvert : de la page active trouée la plus occupée, sinon d'une
    /// page vide (la plus récente), rendue, puis neuve. `None` : plage pleine.
    ///
    /// Dans une page trouée, un bloc encore compté passe avant un bloc rendu (`gone`, à
    /// recharger). Au plafond du registre (`maxmemory`), recharger un bloc rendu le
    /// franchirait alors que des blocs libres comptés attendent ailleurs (rendus bloc par
    /// bloc par `release_blocks` près du plafond) : d'abord ceux d'une autre page trouée,
    /// puis une page vide. Sans ça, 2 charges de 64 Kio au-delà du plafond à 1 Gio
    /// (petites valeurs volatiles + grosses chaudes, 2026-12-22).
    fn take_block(&mut self) -> Option<u32> {
        let mut tight = crate::pages::over_cap(BLOCK);
        if tight {
            // comme le tas des grands objets avant de charger du neuf : ses suites sales
            // (au registre, que l'admission compte réutilisables pour une grande valeur)
            // sont rendues ; sans ça, une passe du GC chargeait ses destinations au-delà
            // du plafond quand la réserve était entamée (2026-12-22)
            crate::large::release_now();
            tight = crate::pages::over_cap(BLOCK);
        }
        let tight = tight && self.gone_blocks > 0;
        if tight && let Some((p, bit)) = self.charged_free_block() {
            return Some(self.take_bit(p, bit));
        }
        if self.by_free_mask != 0 && !(tight && !self.empty_pages.is_empty()) {
            let p = self.by_free[self.by_free_mask.trailing_zeros() as usize];
            let ps = &self.pages[p as usize];
            let charged = ps.free_mask & !ps.gone;
            let bit = if charged != 0 { charged } else { ps.free_mask }.trailing_zeros();
            return Some(self.take_bit(p, bit));
        }
        let p = if let Some((p, _)) = self.empty_pages.pop_back() {
            p
        } else if let Some(p) = self.released_pages.pop() {
            self.page_fault();
            p
        } else if self.next_page < self.nb_pages {
            self.page_fault();
            self.pages.push(PageState { free_mask: 0, gone: 0, state: PageKind::Active, prev: NONE, next: NONE, evacuating: false });
            self.next_page += 1;
            self.charge_meta();
            self.next_page - 1
        } else {
            self.range_full += 1;
            return None;
        };
        let ps = &mut self.pages[p as usize];
        if ps.state != PageKind::Empty && self.no_thp {
            // sans THP, une page neuve ou rendue se compte bloc par bloc : 64 Kio au
            // registre (`page_fault`), chaque autre bloc à sa première prise
            ps.gone = !1;
            self.gone_blocks += BLOCKS_PER_PAGE as u64 - 1;
        }
        ps.state = PageKind::Active;
        ps.free_mask = !1;
        self.list_insert(p);
        Some(self.open_block(p * BLOCKS_PER_PAGE))
    }

    /// Bloc libre encore au registre dans une page trouée, la plus occupée d'abord. O(pages) :
    /// seulement au plafond ([`Self::take_block`]).
    fn charged_free_block(&self) -> Option<(u32, u32)> {
        let mut m = self.by_free_mask;
        while m != 0 {
            let mut p = self.by_free[m.trailing_zeros() as usize];
            m &= m - 1;
            while p != NONE {
                let ps = &self.pages[p as usize];
                let charged = ps.free_mask & !ps.gone;
                if charged != 0 {
                    return Some((p, charged.trailing_zeros()));
                }
                p = ps.next;
            }
        }
        None
    }

    /// Prend le bloc libre `bit` de la page trouée `p` (rechargé s'il était rendu).
    fn take_bit(&mut self, p: u32, bit: u32) -> u32 {
        let n = self.free_count(p);
        self.list_remove(p, n);
        let ps = &mut self.pages[p as usize];
        debug_assert!(ps.free_mask & (1 << bit) != 0, "bloc pris non libre");
        ps.free_mask &= !(1 << bit);
        if ps.gone & (1 << bit) != 0 {
            ps.gone &= !(1 << bit);
            self.gone_blocks -= 1;
            crate::pages::charge(BLOCK);
        }
        if n > 1 {
            self.list_insert(p);
        }
        self.open_block(p * BLOCKS_PER_PAGE + bit)
    }

    /// Tables par bloc (`live`, `open`, `marked`, `handled`, `fill`) jusqu'au dernier bloc
    /// servi, au registre des pages.
    fn charge_meta(&mut self) {
        let blocks = self.next_page as usize * BLOCKS_PER_PAGE as usize;
        let (u16s, bits) = (blocks * 2, blocks.div_ceil(64) * 8);
        for (t, n) in self.meta_pages.iter().zip([u16s, bits, bits, bits, u16s, bits, u16s * 2, u16s * 2]) {
            t.ensure(n);
        }
    }

    /// Une page de données va être écrite : neuve, ou rendue au système avant.
    fn page_fault(&mut self) {
        crate::pages::charge(if self.no_thp { BLOCK } else { PAGE });
        self.charged_pages += 1;
        self.sync_faults += 1;
        if self.gc.running {
            self.gc.fresh_pages += 1;
        }
    }

    fn open_block(&mut self, b: u32) -> u32 {
        set_bit(self.open, b, true);
        self.held_blocks += 1;
        b
    }

    /// Compteur à 0, bloc fermé : retour dans le masque de sa page (démarqué s'il l'était).
    /// En débogage, rempli de `0xDB` : un pointeur périmé lit un motif reconnaissable.
    fn release_block(&mut self, b: u32) {
        #[cfg(radixox_gc_debug)]
        unsafe {
            core::ptr::write_bytes(self.block_addr(b) as *mut u8, 0xDB, BLOCK)
        };
        if bit(self.marked, b) {
            set_bit(self.marked, b, false);
            self.freed_in_pass += 1;
        }
        set_bit(self.handled, b, false);
        set_bit(self.values, b, false);
        unsafe {
            *self.fill.add(b as usize) = 0;
            let g = self.block_gen.add(b as usize);
            *g = (*g).wrapping_add(1);
        }
        self.held_blocks -= 1;
        let p = b / BLOCKS_PER_PAGE;
        let n = self.free_count(p);
        let evacuating = self.pages[p as usize].evacuating;
        if n > 0 && !evacuating {
            self.list_remove(p, n);
        }
        let ps = &mut self.pages[p as usize];
        ps.free_mask |= 1 << (b % BLOCKS_PER_PAGE);
        if ps.free_mask == u32::MAX && ps.gone != 0 {
            // déjà en partie rendue : le reste tout de suite, la page repart comme rendue
            let gone = ps.gone.count_ones() as u64;
            ps.gone = 0;
            ps.state = PageKind::Released;
            ps.evacuating = false;
            let a = self.block_addr(p * BLOCKS_PER_PAGE);
            unsafe { crate::sys::advise(a as *mut u8, PAGE, crate::sys::Advice::LinuxDontNeed) };
            crate::pages::credit(PAGE - gone as usize * BLOCK);
            self.gone_blocks -= gone;
            self.charged_pages -= 1;
            self.released_pages.push(p);
        } else if ps.free_mask == u32::MAX {
            ps.state = PageKind::Empty;
            ps.evacuating = false;
            self.empty_pages.push_back((p, Instant::now()));
        } else if !evacuating {
            self.list_insert(p);
        }
    }

    /// Rend au système les pages vides au-delà de la réserve et vides depuis `decay`, au
    /// plus `budget`. Vrai s'il en reste à rendre tout de suite.
    pub fn release_step(&mut self, now: Instant, budget: u32) -> bool {
        self.release(Some(now), budget)
    }

    /// Rend tout de suite les pages vides au-delà de la réserve (plafond du registre).
    pub fn release_now(&mut self) {
        self.release(None, u32::MAX);
    }

    fn set_no_thp(&mut self) {
        unsafe { crate::sys::advise(self.base as *mut u8, self.nb_pages as usize * PAGE, crate::sys::Advice::LinuxNoHugepage) };
        self.no_thp = true;
    }

    /// Plafond strict (MEMORY_ARCH.md §10.6) : rend au système des blocs libres de pages
    /// actives, un par un, des pages les plus trouées d'abord, jusqu'à `want` octets.
    /// Ce qu'il rend reste servi par `take_block` (recompté à la reprise). Rend ce qui a
    /// été rendu.
    pub fn release_blocks(&mut self, want: u64) -> u64 {
        let mut freed = 0u64;
        if !self.no_thp {
            // dans une page huge, rien ne serait libéré avant le shrinker du noyau
            return 0;
        }
        for n in (1..BLOCKS_PER_PAGE as usize).rev() {
            let mut p = self.by_free[n];
            while p != NONE && freed < want {
                let ps = &mut self.pages[p as usize];
                let next = ps.next;
                let mut todo = ps.free_mask & !ps.gone;
                while todo != 0 && freed < want {
                    let bit = todo.trailing_zeros();
                    todo &= todo - 1;
                    self.pages[p as usize].gone |= 1 << bit;
                    let a = self.block_addr(p * BLOCKS_PER_PAGE + bit);
                    unsafe { crate::sys::advise(a as *mut u8, BLOCK, crate::sys::Advice::LinuxDontNeed) };
                    crate::pages::credit(BLOCK);
                    self.gone_blocks += 1;
                    freed += BLOCK as u64;
                }
                p = next;
            }
            if freed >= want {
                break;
            }
        }
        freed
    }

    fn release(&mut self, now: Option<Instant>, budget: u32) -> bool {
        let reserve = self.reserve();
        let mut n = 0;
        while let Some(&(p, since)) = self.empty_pages.front() {
            if (self.empty_pages.len() * PAGE) as u64 <= reserve || now.is_some_and(|now| now.saturating_duration_since(since) < self.decay) {
                return false;
            }
            if n == budget {
                return true;
            }
            self.empty_pages.pop_front();
            let a = self.block_addr(p * BLOCKS_PER_PAGE);
            unsafe { crate::sys::advise(a as *mut u8, PAGE, crate::sys::Advice::LinuxDontNeed) };
            crate::pages::credit(PAGE);
            self.charged_pages -= 1;
            self.pages[p as usize].state = PageKind::Released;
            self.released_pages.push(p);
            n += 1;
        }
        false
    }

    // ─── GC niveau A (§16.6) ──────────────────────────────────────────────────

    /// Déclenchement : ce qu'il faut marquer si une passe doit démarrer. Au repos dès 5 %
    /// de fragmentation des blocs (seuil 90 %), sinon par pages si les pages actives
    /// dépassent `vivants + réserve` (+ 1 page) ; sous charge à 15 %, 8 Mio récupérables et
    /// moins de blocs libres que la réserve (seuil 75 %).
    pub fn gc_want(&self, idle: bool, now: Instant) -> Option<Mark> {
        // réserve prêtée à une save : pas de passe (elle marquerait 0 bloc, comptée faible,
        // et suspendrait le GC au-delà de la save)
        if self.gc.running || self.suspended_until.is_some_and(|t| now < t) || self.held_blocks == 0 || self.gc_budget() < PAGE as u64 {
            return None;
        }
        let held = self.held_blocks * BLOCK as u64;
        let frag = 1.0 - self.live_bytes as f64 / held as f64;
        if self.pressed && frag > IDLE_FRAG {
            return Some(Mark::Blocks(IDLE_OCCUPANCY));
        }
        // plafond strict : une écriture attend ce que les trous tiennent (`gc_can_recover`),
        // même épars sous `IDLE_FRAG`
        if self.pressed && held - self.live_bytes >= WEAK_PASS {
            return Some(Mark::Blocks(STRICT_OCCUPANCY));
        }
        if idle {
            if frag > IDLE_FRAG {
                return Some(Mark::Blocks(IDLE_OCCUPANCY));
            }
            let active = self.next_page as u64 - self.empty_pages.len() as u64 - self.released_pages.len() as u64;
            // Pas de marge proportionnelle : avec × 1,15, ~75 Mo de blocs libres restaient
            // épars dans des pages actives pour 430 Mo vivants, jamais rendus (§16.10, 2026-12-06).
            let goal = self.live_bytes + self.reserve();
            return (active * PAGE as u64 > goal + PAGE as u64).then_some(Mark::Pages);
        }
        let recoverable = held - self.live_bytes;
        let pages_held = (self.next_page as u64 - self.released_pages.len() as u64) * BLOCKS_PER_PAGE as u64;
        let free = (pages_held - self.held_blocks) * BLOCK as u64;
        (frag > BUSY_FRAG && recoverable >= BUSY_RECOVERABLE && free < self.reserve()).then_some(Mark::Blocks(BUSY_OCCUPANCY))
    }

    /// Début de passe : marque selon `mark`, dans la limite de la réserve (les octets
    /// vivants des blocs encore marqués de la passe précédente comptent). Rend le nombre de
    /// blocs marqués ; à 0, la passe compte comme faible et rien ne démarre.
    pub fn gc_begin(&mut self, mark: Mark, now: Instant) -> usize {
        if mark == Mark::All {
            self.close_cursors(); // les blocs ouverts aussi : passe exhaustive
        }
        let budget = if mark == Mark::All { u64::MAX } else { self.gc_budget() };
        let mut sum: u64 = self.marked_list.iter().map(|&(b, _)| unsafe { *self.live.add(b as usize) } as u64 * 2).sum();
        // Blocs marquables : pris, fermés, non vides, pas déjà marqués.
        let markable = |me: &Self, ps: PageState, b: u32| {
            ps.free_mask & (1 << (b % BLOCKS_PER_PAGE)) == 0
                && !me.is_open(b)
                && !bit(me.marked, b)
                && unsafe { *me.live.add(b as usize) } > 0
        };
        let live_of = |me: &Self, b: u32| unsafe { *me.live.add(b as usize) } as u64 * 2;
        // Groupes à marquer ensemble, (octets vivants, blocs), les moins vivants d'abord.
        let mut groups: Vec<(u64, Vec<u32>)> = Vec::new();
        let by_page = mark == Mark::Pages;
        for p in 0..self.next_page {
            let ps = self.pages[p as usize];
            if ps.state != PageKind::Active {
                continue;
            }
            let blocks = (p * BLOCKS_PER_PAGE..(p + 1) * BLOCKS_PER_PAGE).filter(|&b| markable(self, ps, b));
            match mark {
                Mark::Blocks(threshold) => {
                    let limit = (threshold * BLOCK as f64) as u64;
                    groups.extend(blocks.filter(|&b| live_of(self, b) < limit).map(|b| (live_of(self, b), vec![b])));
                }
                Mark::All => groups.extend(blocks.map(|b| (live_of(self, b), vec![b]))),
                Mark::Evict(_) => {
                    let values = self.values;
                    groups.extend(blocks.filter(|&b| bit(values, b)).map(|b| (live_of(self, b), vec![b])));
                }

                Mark::Pages => {
                    // une page avec un bloc ouvert ne peut pas se vider
                    if (p * BLOCKS_PER_PAGE..(p + 1) * BLOCKS_PER_PAGE).any(|b| self.is_open(b)) {
                        continue;
                    }
                    let bs: Vec<u32> = blocks.collect();
                    if !bs.is_empty() {
                        groups.push((bs.iter().map(|&b| live_of(self, b)).sum(), bs));
                    }
                }
            }
        }
        if let Mark::Evict(_) = mark {
            // par tranche de vivants, puis les plus anciens d'abord (Segcache) : une valeur
            // chaude épargnée et déplacée attend un tour de la mémoire avant d'être revue
            let age = |b: u32| self.opened.wrapping_sub(unsafe { *self.born.add(b as usize) });
            groups.sort_unstable_by_key(|g| (g.0 * EVICT_LIVE_BUCKETS / BLOCK as u64, core::cmp::Reverse(age(g.1[0]))));
        } else {
            groups.sort_unstable_by_key(|g| g.0);
        }
        let (max_groups, keep) = match mark {
            Mark::Evict(n) => (n as usize, EVICT_KEEP),
            _ => (usize::MAX, 1.0),
        };
        for (live, bs) in groups.into_iter().take(max_groups) {
            let live = (live as f64 * keep) as u64;
            if sum + live > budget {
                break;
            }
            sum += live;
            if by_page {
                // hors des listes : les survivants ne reviennent pas dans la page qu'on vide
                let p = bs[0] / BLOCKS_PER_PAGE;
                let n = self.free_count(p);
                if n > 0 {
                    self.list_remove(p, n);
                }
                self.pages[p as usize].evacuating = true;
                self.evacuating.push(p);
            }
            for b in bs {
                set_bit(self.marked, b, true);
                self.marked_list.push((b, 0));
            }
        }
        let evict = matches!(mark, Mark::Evict(_));
        self.recycle_sweep();
        if self.marked_list.is_empty() {
            if !evict {
                self.suspended_until = Some(now + WEAK_PAUSE);
            }
            return 0;
        }
        self.evict_pass = evict;
        self.gc.running = true;
        self.pressed = false;
        self.freed_in_pass = 0;
        self.pass_started = Some(now);
        self.marked_list.len()
    }

    /// Fin de passe : un bloc encore marqué après [`MAX_MARKED_PASSES`] passes est
    /// démarqué ; une passe qui a rendu moins de 2 Mio suspend le déclenchement 10 s.
    pub fn gc_end_pass(&mut self, now: Instant) -> PassReport {
        let marked = self.marked;
        let mut unmarked = 0;
        self.marked_list.retain_mut(|(b, passes)| {
            if !bit(marked, *b) {
                return false; // vidé et libéré
            }
            *passes += 1;
            if *passes >= MAX_MARKED_PASSES {
                set_bit(marked, *b, false);
                unmarked += 1;
                return false;
            }
            true
        });
        self.end_evacuation();
        let freed = self.freed_in_pass * BLOCK as u64;
        let evict = core::mem::take(&mut self.evict_pass);
        if freed < WEAK_PASS && !evict {
            self.suspended_until = Some(now + WEAK_PAUSE);
        }
        let ms = self.pass_started.take().map_or(0, |t| now.saturating_duration_since(t).as_millis() as u64);
        self.gc.running = false;
        self.gc.passes += 1;
        self.gc.unmarked_blocks += unmarked;
        self.gc.last_pass_ms = ms;
        PassReport { freed_bytes: freed, still_marked: self.marked_list.len() as u64, unmarked, ms }
    }

    /// Les pages que la passe n'a pas vidées reviennent dans les listes.
    fn end_evacuation(&mut self) {
        for p in core::mem::take(&mut self.evacuating) {
            let ps = &mut self.pages[p as usize];
            if ps.evacuating {
                ps.evacuating = false;
                if ps.free_mask != 0 {
                    self.list_insert(p);
                }
            }
        }
    }

    /// Démarque tout, sans compter de passe (tests : passe forcée).
    pub fn gc_unmark_all(&mut self) {
        for &(b, _) in &self.marked_list {
            set_bit(self.marked, b, false);
        }
        self.marked_list.clear();
        self.end_evacuation();
        self.gc.running = false;
        self.pass_started = None;
    }

    pub fn note_pinned(&mut self) {
        self.gc.pinned += 1;
    }

    pub fn note_copied_shared(&mut self) {
        self.gc.copied_shared += 1;
    }

    pub fn note_evacuated(&mut self, size: usize) {
        self.gc.evacuated_objects += 1;
        self.gc.evacuated_bytes += size as u64;
    }

    #[cfg(test)]
    fn page_kind(&self, p: u32) -> PageKind {
        self.pages[p as usize].state
    }

    #[cfg(test)]
    fn block_of(&self, ptr: *mut u8) -> u32 {
        ((ptr as usize - self.base) >> BLOCK_SHIFT) as u32
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        crate::pages::credit(self.charged_pages as usize * PAGE - self.gone_blocks as usize * BLOCK);
        for (p, len) in self.maps {
            unsafe { crate::sys::unmap(p, len) };
        }
    }
}

// ─── Pool global ──────────────────────────────────────────────────────────────

static mut POOL: Option<Pool> = None;
static mut DISABLED: bool = false;

fn env<T: core::str::FromStr>(name: &str, default: T) -> T {
    crate::sys::env_parse(name, default)
}

#[cold]
pub(crate) fn init() -> Option<&'static mut Pool> {
    unsafe {
        if DISABLED {
            return None;
        }
        let gb: usize = env("RADIXOX_POOL_VIRT_GB", 256);
        let decay = Duration::from_secs(env("RADIXOX_MEMORY_DECAY", 10));
        let Some(mut pool) = Pool::new(gb << 30, decay, env("RADIXOX_GC_RESERVE_DIV", GC_RESERVE_DIV)) else {
            crate::rx_eprintln!("radixox: mmap de la plage du pool ({gb} Gio) refusé, valeurs allouées hors pool");
            DISABLED = true;
            return None;
        };
        pool.nursery_on = env("RADIXOX_NURSERY", 1) != 0;
        if let Some(cap) = crate::sys::env("RADIXOX_RECYCLE_CAP").and_then(|v| v.parse::<usize>().ok()) {
            pool.recycle_on = cap > 0;
            pool.recycle_fixed = true;
            pool.recycle_cap = [cap.clamp(1, RECYCLE_CAP_MAX) as u32; RECYCLE_CLASSES];
        }
        if NO_THP {
            pool.set_no_thp();
        }
        pool.set_nursery_window(env("RADIXOX_NURSERY_WINDOW", NURSERY_WINDOW));
        slot().insert(pool).into()
    }
}

/// Crédit de la table de réemploi sous `maxmemory` (MEMORY_ARCH.md §10.8) : l'admission ne
/// compte la table comme réutilisable que jusqu'à ce crédit, retiré de la limite des
/// données. Une entrée ne sert que sa classe ; une écriture qui n'en trouve pas prend un
/// bloc neuf. Sans borne, la table comptée entière laissait le registre passer `maxmemory`
/// en tailles mélangées (jusqu'à 2 000 charges en infraction par passage à 64 Mio) ; borné
/// et retiré de la limite, le registre ne dépasse jamais la limite sans crédit, quel que
/// soit le taux de réussite de la table. Le crédit suit la table (`Core::adjust_credit`)
/// entre un plancher, `min(RECYCLE_CREDIT_FLOOR, maxmemory / RECYCLE_CREDIT_MAX_DIV)`, et
/// un plafond, `min(RECYCLE_CREDIT_BASE + maxmemory / RECYCLE_CREDIT_DIV, maxmemory /
/// RECYCLE_CREDIT_MAX_DIV)` : le plafond fixe, mesuré, suffisait aux tailles mélangées
/// jusqu'à 1 Gio, mais coûtait 5 à 11 % des clés avec une seule taille. Plancher à 2 Mio :
/// 64 Mio en tailles mélangées perdait un tiers des clés (attentes du GC, p99.99 50 ms).
const RECYCLE_CREDIT_FLOOR: u64 = 8 << 20;
const RECYCLE_CREDIT_BASE: u64 = 16 << 20;
const RECYCLE_CREDIT_DIV: u64 = 64;
const RECYCLE_CREDIT_MAX_DIV: u64 = 8;
static RECYCLE_CREDIT: [core::sync::atomic::AtomicU64; 2] = [const { core::sync::atomic::AtomicU64::new(0) }; 2];

/// (plancher, plafond) du crédit de la table de réemploi (voir [`RECYCLE_CREDIT_FLOOR`]) ;
/// (0, 0) sans `maxmemory`.
pub fn recycle_credit_bounds() -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (RECYCLE_CREDIT[0].load(Relaxed), RECYCLE_CREDIT[1].load(Relaxed))
}

/// Plafonds de la table de réemploi d'après `maxmemory` (0 : sans limite, [`RECYCLE_CAP`]
/// par classe). Un plafond qui change vide la table (l'anneau de chaque classe dépend de
/// son plafond) : ses emplacements restent des trous, que le GC reprend.
pub fn set_recycle_budget(maxmemory: u64) {
    let most = maxmemory / RECYCLE_CREDIT_MAX_DIV;
    RECYCLE_CREDIT[0].store(RECYCLE_CREDIT_FLOOR.min(most), core::sync::atomic::Ordering::Relaxed);
    RECYCLE_CREDIT[1].store((RECYCLE_CREDIT_BASE + maxmemory / RECYCLE_CREDIT_DIV).min(most), core::sync::atomic::Ordering::Relaxed);
    let Some(p) = global().or_else(init) else { return };
    if p.recycle_fixed {
        return;
    }
    let caps: [u32; RECYCLE_CLASSES] =
        core::array::from_fn(|c| if maxmemory == 0 { RECYCLE_CAP } else { recycle_cap_for(maxmemory, c) } as u32);
    if caps == p.recycle_cap {
        return;
    }
    p.recycle_len = [0; RECYCLE_CLASSES];
    p.recycle_start = [0; RECYCLE_CLASSES];
    p.recycle_mask = 0;
    p.recycle_stats.entries = 0;
    p.recycle_stats.bytes = 0;
    p.recycle_cap = caps;
}

/// L'emplacement du pool global. Mono-thread : la référence ne sert que le temps d'un appel.
#[inline]
fn slot() -> &'static mut Option<Pool> {
    let p = &raw mut POOL;
    // SAFETY: mono-thread, comme tout le pool.
    unsafe { &mut *p }
}

/// Le pool global, s'il a déjà servi.
#[inline]
pub(crate) fn global() -> Option<&'static mut Pool> {
    slot().as_mut()
}

/// Emplacement du pool global. Nul : pool indisponible ou plage pleine, l'appelant
/// alloue en externe.
///
/// # Safety
/// Mono-thread ; `size` pair et ≤ [`BLOCK`].
#[inline]
pub unsafe fn alloc(size: usize) -> *mut u8 {
    match global() {
        Some(p) => p.alloc(size),
        None => init().map_or(null_mut(), |p| p.alloc(size)),
    }
}

/// # Safety
/// `ptr` vient de [`alloc`] avec la même `size`, pas encore rendu.
#[inline]
pub unsafe fn free(ptr: *mut u8, size: usize) {
    match global() {
        Some(p) => unsafe { p.free(ptr, size) },
        None => unreachable!("free hors pool"),
    }
}

/// # Safety
/// Voir [`Pool::shrink`] ; `ptr` vient de [`alloc`].
#[inline]
pub unsafe fn shrink(ptr: *mut u8, old: usize, new: usize) {
    match global() {
        Some(p) => unsafe { p.shrink(ptr, old, new) },
        None => unreachable!("shrink hors pool"),
    }
}

// ─── Formes courtes des `SharedByte` et des `CompactPath` d'oxidart ──────────

/// Emplacement d'un objet en forme courte (≤ 16 Kio de données) : le pool, ou la libc sous
/// `radixox_nopool` / `radixox_sysalloc` (ASan ne voit pas les objets du pool). Nul : le
/// pool est plein, l'appelant passe en forme longue (`external`).
///
/// # Safety
/// Mono-thread ; `size` pair et ≤ [`BLOCK`] ; libérer par [`short_free`] avec la même taille.
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
#[inline]
pub unsafe fn short_alloc(size: usize) -> *mut u8 {
    match global() {
        Some(p) => p.alloc_short(size),
        None => init().map_or(null_mut(), |p| p.alloc_short(size)),
    }
}

/// Emplacement d'une valeur (`SharedByte`) : `(ptr, taille de l'emplacement)`, plus grand
/// que `size` en réemploi sans découpe (`classable` : la longueur laisse le bit de marque).
///
/// # Safety
/// Comme [`short_alloc`] ; libérer avec la taille rendue.
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
#[inline]
pub unsafe fn short_alloc_value(size: usize, classable: bool) -> (*mut u8, usize) {
    match global() {
        Some(p) => p.alloc_value(size, classable),
        None => init().map_or((null_mut(), 0), |p| p.alloc_value(size, classable)),
    }
}
/// # Safety
/// `base` vient de [`short_alloc`] avec cette `size`, pas encore rendu.
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
#[inline]
pub unsafe fn short_free(base: *mut u8, size: usize) {
    match global() {
        Some(p) => unsafe { p.free_short(base, size) },
        None => unreachable!("free hors pool"),
    }
}
/// # Safety
/// Voir [`Pool::shrink`] ; `base` vient de [`short_alloc`].
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
#[inline]
pub unsafe fn short_shrink(base: *mut u8, old: usize, new: usize) {
    match global() {
        Some(p) => unsafe { p.shrink_short(base, old, new) },
        None => unreachable!("shrink hors pool"),
    }
}
// malloc de la libc : alignement ≥ 16 garanti.
#[cfg(any(radixox_nopool, radixox_sysalloc))]
#[inline]
pub unsafe fn short_alloc(size: usize) -> *mut u8 {
    unsafe { crate::raw_alloc::malloc(size) }
}
/// # Safety
/// Comme [`short_alloc`].
#[cfg(any(radixox_nopool, radixox_sysalloc))]
#[inline]
pub unsafe fn short_alloc_value(size: usize, _classable: bool) -> (*mut u8, usize) {
    (unsafe { short_alloc(size) }, size)
}
#[cfg(any(radixox_nopool, radixox_sysalloc))]
#[inline]
pub unsafe fn short_free(base: *mut u8, _size: usize) {
    unsafe { crate::raw_alloc::free(base) }
}
/// libc : le bloc garde sa taille, rien à compter.
#[cfg(any(radixox_nopool, radixox_sysalloc))]
#[inline]
pub unsafe fn short_shrink(_base: *mut u8, _old: usize, _new: usize) {}

/// Objet de structure aligné sur 8 (pages des nœuds, §17) : le pool jusqu'à 16 Kio, sinon
/// (ou plage pleine) `external` ; la libc sans pool. `size` multiple de 8.
///
/// # Safety
/// Mono-thread ; libérer par [`struct_free`] avec la même taille.
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
pub unsafe fn struct_alloc(size: usize) -> *mut u8 {
    debug_assert!(size.is_multiple_of(8) && size > 0);
    if size <= crate::shared_byte::SharedByte::POOL_MAX_LEN {
        let p = match global() {
            Some(p) => p.alloc8(size),
            None => init().map_or(null_mut(), |p| p.alloc8(size)),
        };
        if !p.is_null() {
            return p;
        }
    }
    unsafe { crate::raw_alloc::external::malloc(size) }
}
/// Comme [`struct_alloc`], par la nurserie de la classe pour 16, 32, 64, 96 et 128 o
/// (pages des nœuds). Se libère par [`struct_free`].
///
/// # Safety
/// Comme [`struct_alloc`].
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
pub unsafe fn class_alloc(size: usize) -> *mut u8 {
    debug_assert!(size.is_multiple_of(8) && size > 0);
    if size <= crate::shared_byte::SharedByte::POOL_MAX_LEN {
        let p = match global() {
            Some(p) => p.alloc_class8(size),
            None => init().map_or(null_mut(), |p| p.alloc_class8(size)),
        };
        if !p.is_null() {
            return p;
        }
    }
    unsafe { crate::raw_alloc::external::malloc(size) }
}
/// # Safety
/// `ptr` vient de [`struct_alloc`] ou [`class_alloc`] avec cette `size`, pas encore rendu.
#[cfg(not(any(radixox_nopool, radixox_sysalloc)))]
pub unsafe fn struct_free(ptr: *mut u8, size: usize) {
    match global() {
        // une page n'a pas d'en-tête : l'appartenance à la plage dit qui l'a allouée
        Some(p) if p.owns(ptr as usize) => unsafe { p.free(ptr, size) },
        _ => unsafe { crate::raw_alloc::external::free(ptr, size) },
    }
}
#[cfg(any(radixox_nopool, radixox_sysalloc))]
pub unsafe fn struct_alloc(size: usize) -> *mut u8 {
    unsafe { crate::raw_alloc::malloc(size) }
}
#[cfg(any(radixox_nopool, radixox_sysalloc))]
pub unsafe fn class_alloc(size: usize) -> *mut u8 {
    unsafe { crate::raw_alloc::malloc(size) }
}
#[cfg(any(radixox_nopool, radixox_sysalloc))]
pub unsafe fn struct_free(ptr: *mut u8, _size: usize) {
    unsafe { crate::raw_alloc::free(ptr) }
}

/// GC : si l'objet de structure `*ptr` (`size` octets) est dans un bloc marqué, le recopie
/// au curseur des survivants alignés sur 8, rend l'ancien et réécrit `*ptr`. Rend les
/// octets recopiés. Propriétaire unique : jamais épinglé.
///
/// # Safety
/// `*ptr` vient de [`struct_alloc`] avec cette `size` ; personne d'autre n'en tient
/// l'adresse.
pub unsafe fn relocate8(ptr: &mut *mut u8, size: usize) -> usize {
    let Some(p) = global() else { return 0 };
    if !p.is_marked_addr(*ptr as usize) {
        return 0;
    }
    let new = p.alloc8_survivor(size);
    if new.is_null() {
        return 0;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(*ptr, new, size);
        p.free(*ptr, size);
    }
    *ptr = new;
    p.note_evacuated(size);
    size
}

/// Emplacement d'un objet de structure dans le pool, pour [`verify_census`].
pub fn struct_slot(ptr: *const u8, size: usize) -> Option<(usize, usize)> {
    global().filter(|p| p.owns(ptr as usize)).map(|_| (ptr as usize, size))
}

/// Le pool est compilé (ni `radixox_nopool` ni `radixox_sysalloc`).
pub const ENABLED: bool = cfg!(not(any(radixox_nopool, radixox_sysalloc)));

/// Destination d'un objet évacué. Nul : plage pleine, l'objet reste où il est.
pub fn alloc_survivor(size: usize) -> *mut u8 {
    global().map_or(null_mut(), |p| p.alloc_survivor(size))
}

/// L'objet d'en-tête `a` est à évacuer.
#[inline]
pub fn is_marked(a: usize) -> bool {
    global().is_some_and(|p| p.is_marked_addr(a))
}

pub fn note_pinned() {
    if let Some(p) = global() {
        p.note_pinned();
    }
}

pub fn note_copied_shared() {
    if let Some(p) = global() {
        p.note_copied_shared();
    }
}

pub fn note_evacuated(size: usize) {
    if let Some(p) = global() {
        p.note_evacuated(size);
    }
}

/// Depuis la boucle, au repos (timer) : rend les pages vides en trop. Vrai s'il en
/// reste à rendre tout de suite.
pub fn release_step(now: Instant) -> bool {
    global().is_some_and(|p| p.release_step(now, RELEASE_BUDGET))
}

/// Voir [`Pool::release_now`].
pub fn release_now() {
    if let Some(p) = global() {
        p.release_now();
    }
}

/// Plafond strict : pages vides au-delà de la réserve, puis blocs libres un par un, jusqu'à
/// `want` octets rendus au registre. Rend ce qui a été rendu. Hors de l'allocateur
/// seulement (pas depuis `large`).
pub fn release_for(want: u64) -> u64 {
    let Some(p) = global() else { return 0 };
    let c0 = crate::pages::charged();
    p.release_now();
    let mut freed = c0.saturating_sub(crate::pages::charged());
    if freed < want {
        freed += p.release_blocks(want - freed);
    }
    freed
}

/// Plafond strict (MEMORY_ARCH.md §10.6) : plus de THP sur les données du pool. Un
/// `MADV_DONTNEED` de 64 Kio dans une page huge la coupe en différé : le noyau garde les
/// 2 Mio, comptés au cgroup, jusqu'à son shrinker (mesuré : 20 Mo au-delà de 64). Les
/// pages huge déjà en place se découpent à leur premier rendu partiel.
pub fn no_huge_pages() {
    unsafe { NO_THP = true };
    if let Some(p) = global() {
        p.set_no_thp();
    }
}

static mut NO_THP: bool = false;

/// Voir [`Pool::gc_want`] (`None` sans pool).
pub fn gc_want(idle: bool, now: Instant) -> Option<Mark> {
    global().and_then(|p| p.gc_want(idle, now))
}

/// L'admission `maxmemory` refuse une écriture alors que des blocs entamés tiennent au
/// moins [`WEAK_PASS`] octets libres : lève la pause d'après une passe faible et fait
/// démarrer la suivante au seuil du repos. Sans ça, l'éviction à l'admission voit la
/// mémoire comptée rester haute pendant la pause et vide la base (MEMORY_ARCH.md §10.5).
pub fn gc_press() {
    if let Some(p) = global()
        && (p.held_blocks * BLOCK as u64).saturating_sub(p.live_bytes) >= WEAK_PASS
    {
        p.suspended_until = None;
        p.pressed = true;
    }
}

/// Le GC rendra au moins `need` octets sous peu : une passe tourne, ou les blocs entamés
/// tiennent assez de place libre pour que [`gc_press`] en lance une. L'admission stricte
/// fait alors attendre l'écriture plutôt que la refuser.
pub fn gc_can_recover(need: u64) -> bool {
    global().is_some_and(|p| {
        let free = (p.held_blocks * BLOCK as u64).saturating_sub(p.live_bytes);
        // une passe tourne, ou `gc_want` en lancera une une fois pressée (pas pendant la
        // pause d'après une passe qui n'a rien trouvé à évacuer)
        free >= need
            && (p.gc.running
                || (free >= WEAK_PASS && p.gc_budget() >= PAGE as u64 && p.suspended_until.is_none_or(|t| Instant::now() >= t)))
    })
}

/// Place des blocs entamés que le GC rendra (assez pour qu'une passe pressée démarre,
/// [`gc_press`]) ; en dessous, 0 : elle reste tenue. O(1).
pub fn gc_recoverable_bytes() -> u64 {
    let f = fragment_free_bytes();
    if f >= WEAK_PASS { f } else { 0 }
}

/// Octets qu'une passe peut recopier (réserve du GC moins les pages prêtées) : budget des
/// valeurs gardées d'une éviction par blocs. 0 sans pool.
pub fn gc_budget() -> u64 {
    global().map_or(0, |p| p.gc_budget())
}

/// Octets alloués par le programme depuis le démarrage, sans les recopies du GC : le
/// débit des écritures, dont l'éviction par blocs tient son avance. 0 sans pool.
pub fn written_bytes() -> u64 {
    global().map_or(0, |p| p.allocated.saturating_sub(p.gc.evacuated_bytes))
}

/// Une passe du GC est en cours (marquage fait, fin non vue).
pub fn gc_running() -> bool {
    global().is_some_and(|p| p.gc.running)
}

/// Pages vides gardées pour les évacuations du GC ([`Pool::reserve`]) : résidentes, jamais
/// rendues par [`release_for`]. 0 sans pool.
pub fn reserve_bytes() -> u64 {
    global().map_or(0, |p| p.reserve())
}

/// Pages vides tenues au titre de la réserve (au plus [`reserve_bytes`]) : au registre,
/// mais déjà retirées de la limite des données. L'admission stricte les déduit (sinon
/// comptées deux fois).
pub fn reserve_held_bytes() -> u64 {
    global().map_or(0, |p| (((p.empty_pages.len() + p.lent_pages.len()) * PAGE) as u64).min(p.reserve()))
}

/// Prête une page entière (2 Mio, alignée) de la réserve du GC ([`Pool::lend_page`]) :
/// tampon d'E/S d'une save, sans mémoire en plus. `None` sans pool ou réserve prêtée.
pub fn lend_page() -> Option<NonNull<u8>> {
    match global() {
        Some(p) => p.lend_page(),
        None => init().and_then(|p| p.lend_page()),
    }
}

/// Reprend une page de [`lend_page`].
///
/// # Safety
/// Comme [`Pool::take_back`].
pub unsafe fn take_back(ptr: NonNull<u8>) {
    unsafe { global().expect("pool").take_back(ptr) }
}

/// Pages que la réserve peut encore prêter (0 sans pool).
pub fn lendable_pages() -> usize {
    global().or_else(init).map_or(0, |p| (p.reserve() / PAGE as u64) as usize - p.lent_pages.len())
}

/// Voir [`Pool::gc_begin`] (0 sans pool).
pub fn gc_begin(mark: Mark, now: Instant) -> usize {
    global().map_or(0, |p| p.gc_begin(mark, now))
}

/// Voir [`Pool::gc_end_pass`].
pub fn gc_end_pass(now: Instant) -> Option<PassReport> {
    global().map(|p| p.gc_end_pass(now))
}

/// Voir [`Pool::gc_unmark_all`].
pub fn gc_unmark_all() {
    if let Some(p) = global() {
        p.gc_unmark_all();
    }
}

/// `None` tant que le pool n'a servi à rien (ou s'il est désactivé).
pub fn stats() -> Option<(Stats, u64)> {
    global().map(|p| (p.stats(), p.reserve()))
}

/// Octets résidents du pool, données et tables (`mincore`, pour `INFO`) ; 0 sans pool.
pub fn resident() -> u64 {
    global().map_or(0, |p| {
        let used = p.next_page as usize * PAGE;
        crate::resident::region(p.base, used, p.nb_pages as usize * PAGE) + p.meta_resident()
    })
}

/// Place libre dans les blocs pris (libérations dans des blocs entamés) : réutilisable
/// seulement après évacuation par le GC. L'éviction `maxmemory` la compte comme rendue
/// (sinon elle ne verrait jamais son effet), l'admission non. O(1).
pub fn fragment_free_bytes() -> u64 {
    global().map_or(0, |p| (p.held_blocks * BLOCK as u64).saturating_sub(p.live_bytes))
}

/// Octets comptés par le registre mais réutilisables sans nouvelle page : blocs libres des
/// pages tenues, pages vides comprises (`take_block` les sert avant toute page neuve), sauf
/// ceux des pages en évacuation, rendus à la fin de la passe. MEMORY_ARCH.md §10.5.
pub fn reusable_bytes() -> u64 {
    global().map_or(0, |p| p.reusable_bytes())
}

pub fn gc_stats() -> Option<GcStats> {
    global().map(|p| p.gc_stats())
}

/// Vérificateur (MEMORY_ARCH.md §16.8) : `slots` = les emplacements que tient l'arbre
/// (`SharedByte::pool_slot`). Chacun doit être dans la plage ; par bloc, leur somme ne
/// dépasse jamais le compteur `live` (l'égalité n'est pas exigée : des objets vivent hors
/// de l'arbre). Rend le total des octets recensés.
pub fn verify_census(slots: &[(usize, usize)]) -> Result<u64, String> {
    let Some(p) = global() else {
        return if slots.is_empty() { Ok(0) } else { Err("emplacements recensés sans pool".into()) };
    };
    let end = p.base + p.nb_pages as usize * PAGE;
    let mut per_block = alloc::collections::BTreeMap::<u32, u64>::new();
    let mut total = 0;
    for &(a, size) in slots {
        if a < p.base || a + size > end || a % 2 != 0 || size % 2 != 0 {
            return Err(format!("emplacement {a:#x} ({size} o) hors plage ou mal aligné"));
        }
        let b = ((a - p.base) >> BLOCK_SHIFT) as u32;
        if (a + size - 1 - p.base) >> BLOCK_SHIFT != b as usize {
            return Err(format!("emplacement {a:#x} ({size} o) à cheval sur deux blocs"));
        }
        *per_block.entry(b).or_default() += size as u64 / 2;
        total += size as u64;
    }
    for (b, g) in per_block {
        let live = unsafe { *p.live.add(b as usize) } as u64;
        if g > live {
            return Err(format!("bloc {b} : {g} granules recensés, compteur {live}"));
        }
    }
    Ok(total)
}

/// Compteurs du réemploi (`INFO`) ; `None` sans pool.
pub fn recycle_stats() -> Option<RecycleStats> {
    global().map(|p| p.recycle_stats)
}

/// Octets en attente dans la table de réemploi, après balayage des entrées périmées :
/// l'admission `maxmemory` les compte comme réutilisables (une écriture servie par la
/// table ne prend pas de page).
pub fn recyclable_bytes() -> u64 {
    global().map_or(0, |p| p.recycle_stats.bytes)
}

/// Un emplacement de `slot` octets peut garder une valeur de `need` octets écrite sur
/// place (au plus [`KEEP_CLASS_SPAN`] classes d'écart, comme [`Pool::alloc_value`]).
pub fn keep_class_fits(need: usize, slot: usize) -> bool {
    need <= slot && recycle_class(slot) <= recycle_class(need) + KEEP_CLASS_SPAN
}

/// La table de réemploi sert (`RADIXOX_RECYCLE_CAP` > 0).
pub fn recycle_on() -> bool {
    global().is_some_and(|p| p.recycle_on)
}

/// Balaye la table de réemploi (relevé périodique).
pub fn recycle_sweep() {
    if let Some(p) = global() {
        p.recycle_sweep();
    }
}

/// Octets vivants du pool global (0 sans pool).
pub fn live_bytes() -> u64 {
    global().map_or(0, |p| p.live_bytes)
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    use super::*;

    fn pool(pages: usize) -> Pool {
        Pool::new(pages * PAGE, Duration::ZERO, 16).unwrap()
    }

    /// Prêt de pages de la réserve (tampons d'une save) : au plus la réserve, au registre,
    /// pas réutilisables par l'allocation, comptées dans la réserve tenue ; le GC ne démarre
    /// pas de passe tant qu'il ne lui reste pas une page ; reprises comme pages vides.
    #[test]
    fn lent_pages_come_from_the_reserve() {
        let mut p = pool(8);
        let pages = (p.reserve() / PAGE as u64) as usize;
        assert_eq!(pages, 2, "réserve minimale : 2 pages");
        let charged = crate::pages::charged();
        let a = p.lend_page().unwrap();
        let b = p.lend_page().unwrap();
        assert!(p.lend_page().is_none(), "pas au-delà de la réserve");
        assert_eq!(a.as_ptr() as usize % PAGE, 0, "alignée sur la page");
        assert_ne!(a, b);
        // les pages, plus les tables par bloc des pages neuves
        let added = crate::pages::charged() - charged;
        assert!((2 * PAGE as u64..2 * PAGE as u64 + BLOCK as u64).contains(&added), "au registre : {added}");
        assert_eq!(p.reusable_bytes(), 0, "pas servies par l'allocation");
        assert_eq!(p.gc_budget(), 0);
        assert!(p.gc_want(true, Instant::now()).is_none(), "pas de passe sans réserve");
        // écrites entières, l'allocation passe à côté
        unsafe { core::ptr::write_bytes(a.as_ptr(), 0xAB, PAGE) };
        let x = p.alloc(100);
        assert!((x as usize) < a.as_ptr() as usize || x as usize >= a.as_ptr() as usize + PAGE);
        assert!((x as usize) < b.as_ptr() as usize || x as usize >= b.as_ptr() as usize + PAGE);
        unsafe { p.free(x, 100) };
        unsafe {
            p.take_back(a);
            p.take_back(b);
        }
        assert_eq!(p.stats().pages_empty, 2, "reprises comme pages vides");
        assert_eq!(p.gc_budget(), p.reserve());
        // une page reprise se prête de nouveau, sans nouvelle charge
        let charged = crate::pages::charged();
        let c = p.lend_page().unwrap();
        assert_eq!(crate::pages::charged(), charged);
        unsafe { p.take_back(c) };
    }

    /// Au plafond du registre, un bloc libre encore compté (autre page) passe avant le
    /// rechargement d'un bloc rendu, même dans la page la plus occupée.
    #[test]
    fn take_block_prefers_charged_blocks_at_the_cap() {
        let mut p = pool(4);
        p.set_no_thp();
        let blocks: Vec<u32> = (0..BLOCKS_PER_PAGE + 3).map(|_| p.take_block().unwrap()).collect();
        let b = |page: u32, bit: u32| blocks[(page * BLOCKS_PER_PAGE + bit) as usize];
        assert_eq!(b(1, 0), BLOCKS_PER_PAGE, "seconde page entamée");
        // page 0 : seul libre, le bloc 7, rendu ; page 1 : bloc 1 libre et compté
        p.release_block(b(0, 7));
        assert_eq!(p.release_blocks(BLOCK as u64), BLOCK as u64);
        assert!(p.pages[0].gone & (1 << 7) != 0, "le bloc 7 rendu");
        p.release_block(b(1, 1));
        // `cargo test` : les suites sales laissées par d'autres tests, rendues par
        // `take_block`, redonneraient de la place sous le plafond
        crate::large::release_now();
        let charged = crate::pages::charged();
        crate::pages::set_cap(charged);
        let got = p.take_block();
        crate::pages::set_cap(0);
        assert_eq!(got, Some(b(1, 1)), "le bloc compté de la page 1");
        assert_eq!(crate::pages::charged(), charged, "rien de rechargé au plafond");
        // hors plafond : le bloc rendu de la page la plus occupée se recharge
        assert_eq!(p.take_block(), Some(b(0, 7)));
        assert_eq!(crate::pages::charged(), charged + BLOCK as u64);
    }

    #[test]
    fn last_object_rewinds_top() {
        let mut p = pool(2);
        let a = p.alloc(100);
        let b = p.alloc(100);
        assert_eq!(b as usize, a as usize + 100);
        unsafe { p.free(b, 100) };
        assert_eq!(p.alloc(100), b, "le top a reculé");
        unsafe { p.free(a, 100) }; // pas le dernier : le top ne bouge pas
        assert_eq!(p.alloc(100) as usize, b as usize + 100);
        assert_eq!(p.stats().live_bytes, 200);
    }

    #[test]
    fn nursery_reuses_then_hands_over_when_full() {
        let mut p = pool(2);
        p.set_nursery_window(1);
        let a = p.alloc_class8(96);
        let b = p.alloc_class8(96);
        assert_eq!(b as usize, a as usize + 96);
        unsafe { p.free(a, 96) };
        assert_eq!(p.alloc_class8(96), a, "case libérée reprise tout de suite");
        // une autre classe a sa propre nurserie, une taille hors classe va au curseur
        let c = p.alloc_class8(32);
        assert_ne!(p.block_of(c), p.block_of(a));
        let d = p.alloc_class8(40);
        assert_ne!(p.block_of(d), p.block_of(a));
        // remplir : 682 cases de 96 o, la 683ᵉ ouvre une nurserie neuve
        let first = p.block_of(a);
        let mut all = vec![a, b];
        for _ in 2..BLOCK / 96 {
            let x = p.alloc_class8(96);
            assert_eq!(p.block_of(x), first);
            all.push(x);
        }
        assert!(p.is_open(first));
        let next = p.alloc_class8(96);
        assert_ne!(p.block_of(next), first);
        assert!(!p.is_open(first), "pleine : bloc normal du pool");
        assert_eq!(p.live_of_addr(a as usize), Some((BLOCK / 96 * 48) as u64));
        // bloc normal : libéré quand son compteur tombe à 0
        let held = p.stats().held_blocks;
        for x in all {
            unsafe { p.free(x, 96) };
        }
        assert_eq!(p.stats().held_blocks, held - 1);
        // passe exhaustive : les nurseries se ferment comme les curseurs
        p.close_cursors();
        assert!(!p.is_open(p.block_of(next)));
    }

    #[test]
    fn nursery_window_keeps_full_blocks_open() {
        let mut p = pool(2);
        p.set_nursery_window(2);
        let per = BLOCK / 128;
        let first: Vec<_> = (0..per).map(|_| p.alloc_class8(128)).collect();
        let b0 = p.block_of(first[0]);
        let x = p.alloc_class8(128);
        let b1 = p.block_of(x);
        assert_ne!(b1, b0);
        assert!(p.is_open(b0), "plein mais dans la fenêtre : reste ouvert");
        unsafe { p.free(first[7], 128) };
        assert_eq!(p.alloc_class8(128), first[7], "case du bloc plein reprise");
        for _ in 1..per {
            let z = p.alloc_class8(128);
            assert_eq!(p.block_of(z), b1);
        }
        // fenêtre pleine : le plus ancien se ferme, un neuf prend sa place
        let y = p.alloc_class8(128);
        assert!(!p.is_open(b0));
        assert!(p.is_open(b1));
        assert_ne!(p.block_of(y), b1);
        unsafe { p.free(first[3], 128) };
        assert_ne!(p.alloc_class8(128), first[3], "bloc fermé : trou ordinaire");
    }

    #[test]
    fn open_block_at_zero_restarts() {
        let mut p = pool(2);
        let a = p.alloc(100);
        let b = p.alloc(100);
        unsafe {
            p.free(a, 100);
            p.free(b, 100);
        }
        assert_eq!(p.alloc(100), a, "bloc ouvert vidé : le bump repart du début");
    }

    #[test]
    fn closed_block_at_zero_is_reused() {
        let mut p = pool(2);
        let per_block = BLOCK / MEDIUM;
        let first: Vec<_> = (0..per_block).map(|_| p.alloc(MEDIUM)).collect();
        let b0 = p.block_of(first[0]);
        assert!(first.iter().all(|&x| p.block_of(x) == b0));
        let next = p.alloc(MEDIUM); // ferme le bloc 0, ouvre le suivant
        assert_ne!(p.block_of(next), b0);
        assert_eq!(p.stats().held_blocks, 2);
        assert_eq!(p.reusable_bytes(), (BLOCKS_PER_PAGE as u64 - 2) * BLOCK as u64);
        for &x in &first {
            unsafe { p.free(x, MEDIUM) };
        }
        assert_eq!(p.stats().held_blocks, 1, "bloc 0 libéré à 0");
        // page encore active : le bloc rendu est réutilisable sans nouvelle page
        assert_eq!(p.reusable_bytes(), (BLOCKS_PER_PAGE as u64 - 1) * BLOCK as u64);
        // Le curseur finit son bloc, puis reprend le bloc 0 (bit le plus bas).
        for _ in 1..per_block {
            p.alloc(MEDIUM);
        }
        let x = p.alloc(MEDIUM);
        assert_eq!(p.block_of(x), b0);
    }

    #[test]
    fn empty_page_then_released_then_reused() {
        let mut p = pool(5);
        let per_page = PAGE / MEDIUM;
        // 3 pages pleines, puis un objet sur la 4e (le curseur quitte la 3e).
        let objs: Vec<_> = (0..3 * per_page).map(|_| p.alloc(MEDIUM)).collect();
        let last = p.alloc(MEDIUM);
        assert_eq!(p.block_of(last) / BLOCKS_PER_PAGE, 3);
        for &x in &objs {
            unsafe { p.free(x, MEDIUM) };
        }
        let s = p.stats();
        assert_eq!((s.pages_active, s.pages_empty, s.pages_released), (1, 3, 0));
        assert_eq!(s.sync_faults, 4);
        // Réserve = 2 pages : une seule des 3 pages vides est rendue, la plus ancienne.
        assert!(!p.release_step(Instant::now(), 8));
        let s = p.stats();
        assert_eq!((s.pages_empty, s.pages_released), (2, 1));
        assert_eq!(p.page_kind(0), PageKind::Released);
        // Les pages vides passent avant la page rendue, la plus récente d'abord.
        let mut seen = Vec::new();
        for _ in 0..3 * per_page {
            let x = p.alloc(MEDIUM);
            let pg = p.block_of(x) / BLOCKS_PER_PAGE;
            if seen.last() != Some(&pg) {
                seen.push(pg);
            }
        }
        assert_eq!(seen, [3, 2, 1, 0]);
        assert_eq!(p.stats().sync_faults, 5, "seule la page rendue fait une faute");
    }

    #[test]
    fn release_waits_for_decay_and_budget() {
        let mut p = Pool::new(8 * PAGE, Duration::from_secs(3600), 16).unwrap();
        let per_page = PAGE / MEDIUM;
        let objs: Vec<_> = (0..6 * per_page).map(|_| p.alloc(MEDIUM)).collect();
        p.alloc(MEDIUM);
        for &x in &objs {
            unsafe { p.free(x, MEDIUM) };
        }
        assert!(!p.release_step(Instant::now(), 8), "pas encore assez vieilles");
        assert_eq!(p.stats().pages_released, 0);
        let later = Instant::now() + Duration::from_secs(3601);
        assert!(p.release_step(later, 2), "budget de 2 : il en reste");
        assert!(!p.release_step(later, 8));
        assert_eq!(p.stats().pages_released, 4); // 6 vides − réserve de 2
    }

    #[test]
    fn range_full_returns_null() {
        let mut p = pool(1);
        let n = PAGE / MEDIUM;
        for _ in 0..n {
            assert!(!p.alloc(MEDIUM).is_null());
        }
        assert!(p.alloc(MEDIUM).is_null());
        assert!(p.alloc(MEDIUM + 2).is_null());
        assert_eq!(p.stats().range_full, 2);
    }

    #[test]
    fn medium_window_best_fit() {
        let mut p = pool(2);
        let a = p.alloc(10_000);
        let ba = p.block_of(a);
        let a2 = p.alloc(40_000); // reste de A : 55 536 → A
        assert_eq!(p.block_of(a2), ba);
        let b = p.alloc(20_000); // reste de A : 15 536 < 20 000 → nouveau bloc B
        let bb = p.block_of(b);
        assert_ne!(bb, ba);
        // A (15 536) et B (45 536) conviennent : le plus petit reste gagne.
        let c = p.alloc(15_000);
        assert_eq!(p.block_of(c), ba);
        assert_eq!(c as usize, a2 as usize + 40_000);
        // Reste de A : 536 < M → case fermée ; les petits objets vont au curseur main.
        assert!(!p.is_open(ba));
        let x = p.alloc(15_000);
        assert_eq!(p.block_of(x), bb);
        // Fenêtre pleine : la case au plus petit reste est fermée pour un nouveau bloc.
        for _ in 0..8 {
            p.alloc(60_000);
        }
        assert_eq!(p.windows[MAIN].block.iter().filter(|&&b| b != NONE).count(), WINDOW);
        assert!(p.windows[MAIN].rest.iter().all(|&r| r as usize * 2 >= MEDIUM));
    }

    /// Blocs fermés à moitié vides : marqués par densité croissante dans la limite de la
    /// réserve ; les survivants vont dans leur propre bloc ; un bloc évacué est libéré et
    /// démarqué ; un bloc qui ne se vide pas est démarqué après deux passes.
    #[test]
    fn gc_marks_evacuates_and_unmarks() {
        let mut p = pool(8);
        let per_block = BLOCK / 100;
        // 10 blocs pleins d'objets de 100 o, puis on en libère une part croissante.
        let objs: Vec<Vec<*mut u8>> = (0..10).map(|_| (0..per_block).map(|_| p.alloc(100)).collect()).collect();
        p.alloc(100); // ferme le 10e bloc
        for (i, blk) in objs.iter().enumerate() {
            for &x in blk.iter().skip(i % 5 + 1).step_by(2) {
                unsafe { p.free(x, 100) }; // ~moitié libérée, densités voisines
            }
        }
        let now = Instant::now();
        assert!(p.gc_want(true, now).is_some(), "au repos, fragmentation > 5 %");
        let n = p.gc_begin(Mark::Blocks(0.90), now);
        assert!(n > 0 && n <= 10);
        // Évacuation à la main de tout ce qui reste dans les blocs marqués.
        let marked: Vec<u32> = p.marked_list.iter().map(|&(b, _)| b).collect();
        let held_before = p.stats().held_blocks;
        // Les objets vivants d'un bloc marqué : ceux qu'on n'a pas libérés.
        for (i, blk) in objs.iter().enumerate() {
            let freed: std::collections::HashSet<usize> =
                blk.iter().skip(i % 5 + 1).step_by(2).map(|&x| x as usize).collect();
            for &x in blk {
                if !freed.contains(&(x as usize)) && p.is_marked_addr(x as usize) {
                    let y = p.alloc_survivor(100);
                    assert!(!p.is_marked_addr(y as usize), "survivant hors des blocs marqués");
                    unsafe { p.free(x, 100) };
                }
            }
        }
        // n blocs rendus, au plus n/2 + 1 blocs de survivants (moitié pleins avant)
        assert!(p.stats().held_blocks <= held_before - n as u64 + (n as u64 / 2 + 1), "blocs marqués rendus");
        assert!(marked.iter().all(|&b| !bit(p.marked, b)), "libérés donc démarqués");
        let r = p.gc_end_pass(now);
        assert_eq!(r.freed_bytes, n as u64 * BLOCK as u64);
        assert_eq!(r.still_marked, 0);

        // Un bloc marqué qui ne se vide pas (objet épinglé) : démarqué après deux passes.
        let later = now + Duration::from_secs(60);
        let m = p.gc_begin(Mark::All, later);
        assert!(m > 0);
        assert_eq!(p.gc_end_pass(later).still_marked, m as u64);
        let r = p.gc_end_pass(later);
        assert_eq!((r.still_marked, r.unmarked), (0, m as u64));
        assert_eq!(p.gc_stats().marked_blocks, 0);
    }

    /// Niveau B : un bloc plein par page sur 4 pages, aucune fragmentation au niveau des
    /// blocs ; au repos, les pages entières sont marquées et se vident, les survivants
    /// vont dans une seule page.
    #[test]
    fn gc_pages_mode_empties_scattered_pages() {
        let mut p = pool(8);
        let per_block = BLOCK / 128;
        let per_page = per_block * BLOCKS_PER_PAGE as usize;
        let objs: Vec<*mut u8> = (0..4 * per_page).map(|_| p.alloc(128)).collect();
        for _ in 0..per_block {
            p.alloc(128); // le curseur quitte la 4e page et remplit son bloc
        }
        // On garde le premier bloc de chaque page, tout le reste est libéré.
        let keep = |i: usize| i % per_page < per_block;
        for (i, &x) in objs.iter().enumerate() {
            if !keep(i) {
                unsafe { p.free(x, 128) };
            }
        }
        assert_eq!(p.stats().held_blocks, 4 + 1);
        let now = Instant::now();
        assert_eq!(p.gc_want(true, now), Some(Mark::Pages), "blocs denses mais pages éparses");
        assert_eq!(p.gc_begin(Mark::Pages, now), 4, "un bloc par page, la page du curseur exclue");
        for (i, &x) in objs.iter().enumerate() {
            if keep(i) && p.is_marked_addr(x as usize) {
                let y = p.alloc_survivor(128);
                assert!(!p.is_marked_addr(y as usize));
                unsafe { p.free(x, 128) };
            }
        }
        let r = p.gc_end_pass(now);
        assert_eq!(r.freed_bytes, 4 * BLOCK as u64);
        let s = p.stats();
        assert_eq!(s.pages_empty, 4, "les 4 pages vidées");
        assert_eq!(s.pages_active, 1, "survivants et curseur dans la même page");
    }

    #[test]
    fn gc_under_load_needs_pressure_and_weak_pass_suspends() {
        let mut p = pool(16);
        let per_block = BLOCK / 100;
        let objs: Vec<*mut u8> = (0..200 * per_block).map(|_| p.alloc(100)).collect();
        p.alloc(100);
        for &x in objs.iter().step_by(2) {
            unsafe { p.free(x, 100) };
        }
        let now = Instant::now();
        // ~50 % de fragmentation, ~6 Mio récupérables : sous le seuil de 8 Mio.
        assert_eq!(p.gc_want(false, now), None);
        assert_eq!(p.gc_want(true, now), Some(Mark::Blocks(0.90)));
        // Rien sous 10 % de densité : passe faible, déclenchement suspendu 10 s.
        assert_eq!(p.gc_begin(Mark::Blocks(0.10), now), 0);
        assert_eq!(p.gc_want(true, now + Duration::from_secs(5)), None);
        assert!(p.gc_want(true, now + Duration::from_secs(11)).is_some());
    }
}
