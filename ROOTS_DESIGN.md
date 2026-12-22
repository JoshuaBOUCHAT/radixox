# Racines internes et mémoire déplaçable

> Conception du 2026-11-15. **Implémenté le 2026-12-06** : étapes 3 à 7 de §9 (racines
> réservées 781a148, espaces internes 5a6b8cb, Pub/Sub dans l'arbre a58dd44, PSUBSCRIBE /
> PUNSUBSCRIBE / PUBSUB dd035b1) ; écarts avec la conception en §11. Restent ROLE (étape 2),
> PUBLISH par tranches (7 bis), bloqués et WATCH sur l'arbre (8). Ce document fixe :
> 1. une règle mémoire : tout octet à durée de vie indéterminée est déplaçable (§1) ;
> 2. le moyen principal d'y arriver pour les registres du serveur : des **racines
>    réservées** dans la slab d'oxidart, une par espace de noms interne (§3–4) ;
> 3. Pub/Sub refait sur ces racines, avec `PSUBSCRIBE` / `PUNSUBSCRIBE` / `PUBSUB` (§5),
>    puis le registre des clients bloqués (§6) et WATCH (§7) ;
> 4. le reste du lot 1 : `ROLE` et le réveil des bloqués par `RENAME` (§8).
>
> Ordre de travail et validation : §9. Points encore à trancher : §10, avec une
> recommandation pour chacun. Ce qui est marqué **Décidé** a été validé par
> l'utilisateur ; le reste est une proposition.

---

## 0. Décisions en une page

| # | Décision | État |
|---|---|---|
| D1 | Tout octet à durée de vie **indéterminée** est déplaçable par le GC ou le compactage. Une structure classique (`HashMap`, `VecDeque`, `Vec`) est permise si elle est **temporaire** | **Décidé** |
| D2 | Les registres à vie indéterminée vivent dans **oxidart**, sous des racines réservées aux slots `0..K` de la slab des nœuds | **Décidé** (principe) |
| D3 | Le code est générique sur un trait `Space` (racine, COW, comptage), monomorphisé : pas de branche dynamique | **Décidé** (principe) |
| D4 | Les espaces internes ne sont ni sauvegardés ni répliqués, ne comptent pas dans `DBSIZE`, ne sont jamais évincés | proposé |
| D5 | Pub/Sub : un motif est rangé **tel quel** comme clé ; PUBLISH fait une descente du canal qui suit les octets littéraux et traite tout sous-arbre qui commence par un caractère spécial comme candidat (§5.4) | proposé |
| D6 | Sémantique de Redis : pas de fusion de motifs qui se recouvrent, une livraison par (abonnement, message) | proposé |
| D7 | Bloquants : registre clé → attentes dans l'arbre, l'état de l'attente dans la connexion (une seule attente par connexion) | proposé |
| D8 | K = 8 racines (§3.1), **constante de compilation** (Q12) | **Décidé** (2026-12-06) |
| D9 | Listes d'abonnés / d'attentes : un bloc contigu, classes 2, 4, 8, 12, 16 puis ×1,5 avec memcpy (pool jusqu'à 16 Kio, allocateur global au-delà) ; pas de forme en morceaux (memcpy ≤ ~7 µs à froid à `max_conn`) ; position de chaque entrée gardée dans `BY_CONN` → retrait O(1) sans second index (§5.2) | **Décidé** |
| D10 | SUBSCRIBE accepté au-delà de `maxmemory`, l'éviction libère la place (§5.7) | **Décidé** |
| D11 | PUBLISH en tranches au-delà d'un seuil en octets, file FIFO globale des PUBLISH pour garder l'ordre (§5.8) | **Décidé** (principe) |
| D12 | Croissance des listes : memcpy actuel (`rep movsb`) ; écritures non temporelles et `prefetchw` mesurées, rejetées (§5.2) | mesuré |
| D13 | Octet de tag des valeurs : wrapper `TagByte(u8)`, bits 0–3 = type (`Tag` inchangé, 12 valeurs + `Phantom`), bits 4–7 = drapeaux ; **bit 7 = intérêt** (« quelqu'un veut savoir quand cette clé est écrite » : WATCH, et plus tard TRACKING et bloqués) ; aucun octet de plus (§7.1) | **Décidé** (2026-12-22) |
| D14 | Clé absente surveillée : feuille **`Tag::Phantom`** + bit intérêt dans l'arbre des clés, invisible pour les données ; pas de compteur global (une connexion zombie ferait payer toutes les créations) (§7.2) | **Décidé** (2026-12-22) |
| D15 | Notification **synchrone** à l'exécution de l'écriture ; au déclenchement, entrée `WATCHED[clé]` supprimée et bit remis à 0 (§7.3) | **Décidé** (2026-12-22) |

---

## 1. Règle : tout octet à vie indéterminée est déplaçable

**But.** Un RSS maîtrisé. Une structure classique à vie longue épingle des petits objets
dispersés (ils empêchent de rendre leurs pages) et ne rétrécit pas : hashbrown garde sa
capacité après les suppressions, un `Vec` aussi. Le GC par évacuation et le compactage
(MEMORY_ARCH.md §8, §9, §17) ne servent qu'à ce qui se déplace.

**Règle.** Tout octet dont la durée de vie n'est pas bornée par une opération est dans
l'un de ces trois cas :

1. **Déplaçable** : nœud oxidart (slab HiSlab compactée), objet du pool (`SharedByte`,
   objets de structure, MEMORY_ARCH §17), objet à poignée (§19). Cas normal pour tout ce
   qui est petit et dispersé.
2. **Tableau dense indexé par id** dans une plage `mmap` réservée, dont la fin inutilisée
   est rendue au système (connexions par slot, table des poignées). Il ne se fragmente pas,
   il n'y a rien à compacter.
3. **Grand bloc ≥ 16 Kio, borné par la configuration**, pris dans le tas de granules
   (MEMORY_ARCH §18.4) et rendu à la libération (backlog de réplication, journal AOF).

Les cas 2 et 3 sont une proposition (§10, Q1).

**Temporaire = permis.** Une structure classique dont la vie est bornée par une opération
est autorisée : chargement (`oxidart/src/load.rs:200`), save en cours
(`oxidart/src/save.rs:404`, `radixox-lib/src/save_barrier.rs:103`), calcul d'une commande
(`MemberTable`, `oxidart/src/zcommand.rs:666`), tests, connexions sortantes en cours
(`connects`, `radixox/src/server.rs:153`).

**Cas limite : les files `static` de libération différée** (`oxidart/src/list/lazy.rs:14`,
`oxidart/src/zset/lazy.rs:28` et `:33`). Le contenu est temporaire, le conteneur vit autant
que le processus. Pour rester dans la règle : `shrink_to_fit` quand la file se vide, et une
borne qui ralentit le producteur sous charge continue. À vérifier.

---

## 2. Inventaire des structures à corriger

| Structure | Où | Vie | Correction | Section |
|---|---|---|---|---|
| `subs: HashMap<SharedByte, Vec<(Slot, u32)>>` | `radixox/src/uring/core.rs:704` | abonnement | racines `CHANNELS` / `PATTERNS` | §5 |
| `ConnOut::channels: Vec<SharedByte>` | `radixox/src/uring/conn.rs:134` | connexion | index inverse, racine `BY_CONN` + compteur `u32` | §5.3 |
| clés Pub/Sub `into_external` (petits épinglés, MEMORY_ARCH §18.6) | `core.rs:2468` | abonnement | deviennent des octets de chemin de l'arbre | §5 |
| `Blocked { by_key, waiters }` | `radixox/src/uring/core/block.rs:72` | attente, sans fin si timeout 0 | racine `BLOCKED` + état dans `ConnOut` | §6 |
| `owners: HashMap<u64, u32>` (curseurs SCAN) | `radixox/src/exec/scan.rs:81` | tant que des curseurs vivent | tableau borné dans la table des curseurs, ou cas 2 | §10, Q6 |
| `scores: HashMap<SharedByte, OrdF64>` | `oxidart/src/zset_inner.rs:53` | à vérifier | supprimer si c'est un reste de l'ancien ZSet | : |
| nom de client | `radixox/src/uring/conn.rs` (`Client::name`) | connexion | pool (MEMORY_ARCH §18.6 le cite) | : |
| `ins` / `outs` en `Vec` par slot | `radixox/src/uring/core.rs` | processus | cas 2 : plage `mmap` dense | : |
| tampons `out` / `rx` / `spans` / `holds` | `radixox/src/uring/conn.rs:30`, `:132` | connexion inactive | MEMORY_ARCH §7 v2 (morceaux comptés d'un pool partagé) | hors de ce document |
| `backlog`, `queue`, `expect` (réplication), `closed` (AOF) | `radixox/src/uring/core/repl.rs:100`, `:105`, `:157`, `radixox/src/exec/journal.rs:340` | bornée par la config | cas 3 : vérifier que les `Blk` viennent du tas de granules | : |

---

## 3. Racines réservées

### 3.1 Disposition

Les K premiers slots de la slab des nœuds (`OxidArt::map`) sont des racines, créées par
`OxidArt::new` dans l'ordre, jamais libérées. Proposition (D8) :

| Slot | Constante | Espace | Pourquoi l'arbre |
|---|---|---|---|
| 0 | `KEYS` | les clés | : |
| 1 | `CHANNELS` | canaux de SUBSCRIBE | mobilité ; `PUBSUB CHANNELS motif` élagué par la DFA |
| 2 | `PATTERNS` | motifs de PSUBSCRIBE | mobilité ; descente de motifs (§5.4) |
| 3 | `BY_CONN` | index inverse par connexion (abonnements, clés attendues, clés surveillées) | désinscription d'une connexion = un parcours de préfixe |
| 4 | `BLOCKED` | clés attendues par BLPOP & co. | mobilité (attente sans fin possible) |
| 5 | `WATCHED` | clés de WATCH (MULTI/EXEC, à venir) | mobilité |
| 6 | `TRACKING` | CLIENT TRACKING BCAST (plus tard) | préfixes |
| 7 | : | réserve | : |

Chaque racine est un espace de noms à part : la clé `user:1` et le canal `user:1` ne
partagent aucun nœud. K entre dans le format du dump (§3.6) : le changer après coup
demande une version de format.

### 3.2 Création, `root_idx`, remontées

- Aujourd'hui : `OxidArt::new` (`oxidart/src/lib.rs:370`) insère une racine et garde son
  slot dans `root_idx` (`lib.rs:182`) ; la racine a `parent_idx = u32::MAX`, un sous-arbre
  détaché `DETACHED = u32::MAX - 1` (`lib.rs:150`).
- **À faire** : `new` insère K racines et vérifie (`assert`) qu'elles tombent en `0..K`
  (slab neuve). `root_idx` disparaît au profit de constantes ; ses ~40 usages
  (`lib.rs`, `load.rs`, `prefetch_batch.rs`, `regex.rs`, `krange.rs`, `kcommand.rs`,
  `digest.rs`, `save.rs`, `compact.rs`) prennent `S::ROOT` ou `KEYS`.
- **Remontées vers la racine** : `while x != self.root_idx` (`lib.rs:1208`, `:1563`,
  `:1613`, `prefetch_batch.rs:555`) devient `while x >= K`. `attached`
  (`lib.rs:1562`) reste correct : il s'arrête sur `DETACHED`.
- Les racines gardent `parent_idx = u32::MAX`.

### 3.3 Compactage

- `relink` (`oxidart/src/compact.rs:272`) traite `src == self.root_idx` à part (`:281`).
  Avec des racines aux slots les plus bas, jamais libérées, le compactage (qui descend les
  nœuds du haut vers les trous du bas) ne les choisit jamais comme source. **À faire** :
  retirer la branche, `debug_assert!(src >= K)` ; tout nœud déplacé a un vrai parent.
- Les nœuds des espaces internes se compactent comme les autres : rien d'autre à faire.

### 3.4 GC

`gc_visit` (`oxidart/src/gc.rs:177`) parcourt tous les slots occupés, donc les espaces
internes aussi : chemins (`for_each_path_mut`) et pages des nœuds sont déplacés. **À
faire** : `visit_val` (`gc.rs:154`) doit connaître les tags internes (§3.7) dont la valeur
pointe dans le pool (bloc d'abonnés, §5.2).

### 3.5 Parcours slot par slot

Tout ce qui parcourt `next_occupied` / `next_tagged` voit tous les espaces. Il faut que
chacun ignore les espaces internes :

| Parcours | Où | Risque sans filtre | Correction |
|---|---|---|---|
| éviction `maxmemory` | `lib.rs:1646` (`evict_step`), `evict_entries` (`lib.rs:1699`) | évince des abonnements **et envoie un DEL à l'AOF et aux réplicas** (`on_key`) | `pick` refuse les tags internes |
| évicteur TTL | `lib.rs:1526` | aucun : les espaces internes n'ont pas d'échéance | `debug_assert` : jamais de bit TTL sous une racine interne |
| audit et comptes du GC | `gc.rs` | comptes faux | ignorer les tags internes, ou les compter à part (§10, Q4) |
| compteurs mémoire par type (`INFO`) | : | type inconnu | idem |

`RANDOMKEY` (`kcommand.rs:123`), `SCAN`, `KEYS`, la save et `digest` descendent depuis la
racine 0 : rien à faire au-delà du remplacement de `root_idx`.

Un nœud interne sans valeur n'est jamais candidat à l'éviction ; le filtre par tag suffit,
il n'y a pas besoin de connaître l'espace d'un nœud.

### 3.6 Save, chargement, FLUSHDB

- **Save** : le parcours part de la racine 0 (`save.rs:574`) ; les espaces internes ne sont
  pas sauvegardés (D4, comme Redis). L'en-tête du dump ne change pas, mais le chargement
  suppose que la racine 0 est au slot 0 : bumper `format::VERSION` n'est pas nécessaire si
  rien d'autre ne change (à vérifier dans `load.rs:693–781`).
- **Barrière COW** : l'ensemble `intact` est la copie de l'occupation à T0
  (`save_barrier.rs:137`), donc il contient aussi les nœuds internes. Un espace sans COW
  ne capture rien (§4). **Piège** : un nœud interne libéré pendant une save, puis son slot
  réutilisé par une clé, serait vu comme « intact à T0 » et capturé pour rien (image jamais
  lue, mais mémoire perdue). **À faire** : `SaveBarrier::forget(idx)` (baisser le bit) à
  chaque libération d'un nœud d'un espace sans COW.
- **Chargement** : reconstruit sous la racine 0 (`load.rs:753`), inchangé.
- **FLUSHDB / FLUSHALL** : `detach_all` coupe sous la racine 0 sans la libérer
  (`lib.rs:1392`, `cut_prefix(b"")`). Les abonnements survivent, comme dans Redis.

### 3.7 Tags internes

`Tag` est un `u8` (`oxidart/src/value.rs:18`), 10 valeurs utilisées. Ajouter :

| Tag | Valeur | Espace |
|---|---|---|
| `Subs` | pointeur vers un bloc d'abonnés dans le pool (§5.2) | `CHANNELS`, `PATTERNS` |
| `Pos` | `u32` : position de l'entrée dans sa liste (§5.2) | `BY_CONN` |
| `Waiters` | pointeur vers la liste d'attentes (même forme que `Subs`, §6) | `BLOCKED`, `WATCHED` |

`Tag::redis_type`, `value_from_raw_ref`, `heat_raw` : `unreachable!` pour ces tags (aucune
commande de données n'y accède). Prévoir `Tag::is_internal()`.

### 3.8 Fenêtre AMAC

Pendant une fenêtre (`begin_window` … `end_window`), aucun nœud n'est libéré ni fusionné
(ARCHITECTURE.md §6). Les opérations des espaces internes se font hors fenêtre :
SUBSCRIBE et PUBLISH passent déjà par `After` (`core.rs:2423`) ; l'inscription d'un bloqué
se fait **dans** la fenêtre (`After::Block`, `core.rs:2420`) : voir §6.3.

---

## 4. Trait `Space`

```rust
pub trait Space {
    const ROOT: u32;
    /// Barrière de save (seulement `Keys`).
    const COW: bool;
    /// `key_count`, `DBSIZE`.
    const COUNTED: bool;
}
pub struct Keys;     // ROOT 0, COW, COUNTED
pub struct Channels; // ROOT 1
pub struct Patterns; // ROOT 2
// …

fn node_mut_in<S: Space>(&mut self, idx: u32) -> &mut Node {
    if S::COW { self.before_write(idx) }
    unsafe { self.map.get_unchecked_mut(idx) }
}
fn remove_node_in<S: Space>(&mut self, idx: u32) -> Node {
    if S::COW { self.before_write(idx) } else { self.save.barrier.forget(idx) }
    self.map.remove(idx).unwrap()
}
```

- Les points de passage `node_mut` / `remove_node` (`lib.rs:615`, `:623`) deviennent
  génériques ; `key_count` n'est touché que si `S::COUNTED` (`lib.rs:958`, `:997`,
  `:1004`, `:1008`, `:1187`…).
- L'API publique actuelle reste (`get`, `set`… = `*_in::<Keys>`). Les espaces internes
  n'ont besoin que de : `get_in`, `set_in` (insertion sans TTL), `del_in`, parcours de
  préfixe (`walk` depuis un nœud), descente de motifs (§5.4).
- **Coût** : chaque espace instancie son chemin d'écriture (insertion, compression,
  recompression). Instancier seulement ce qui sert. Hors save, le gain sur le COW est
  nul (branche prédite) ; pendant une save, aucun abonnement n'est copié.
- Valart, ZSet et List restent réservés à `Keys`.

---

## 5. Pub/Sub sur l'arbre

### 5.1 État actuel

- `subscribe` / `unsubscribe` / `publish` : `core.rs:2460–2545` ; registre `subs`
  (`core.rs:704`), canaux de la connexion dans `ConnOut::channels`.
- Une entrée d'abonné `(slot, epoch)` est ignorée si l'epoch a changé (slot réutilisé).
- Limites d'un abonné lent : 32 Mio dur, 8 Mio pendant 60 s (`core.rs:556`) → fermé.
- Mode abonné : `Cmd::allowed_in_pubsub` (`radixox-lib/src/cmd.rs:1965`) n'autorise que
  `SUBSCRIBE` `UNSUBSCRIBE` `PING` `QUIT`. **À ajouter** : `PSUBSCRIBE` `PUNSUBSCRIBE`
  (et `RESET` quand elle existera).

### 5.2 Clés et valeurs

| Racine | Clé | Valeur |
|---|---|---|
| `CHANNELS` | le canal, brut | `Subs` |
| `PATTERNS` | le motif, brut (non échappé, non normalisé) | `Subs` |
| `BY_CONN` | `slot` (u32 BE) · genre (`c` canal, `p` motif, `b` clé attendue, `w` clé surveillée) · nom | `Pos` : position de l'entrée dans la liste du canal / motif / clé |

**Liste d'abonnés (`Subs`)**, décidé le 2026-11-15 : **un seul bloc contigu** d'entrées
(slot `u32`, Q8), avec en-tête (longueur, capacité).

- Croissance par classes de 2, 4, 8, 12, 16 abonnés, puis ×1,5, **avec memcpy à chaque
  changement de classe**. Jusqu'à 16 Kio (4 096 abonnés) le bloc est dans le pool
  (déplaçable par le GC : `visit_val` → `v.page`) ; au-delà, c'est un grand objet de
  l'allocateur global (tas de granules, MEMORY_ARCH §18.4), borné (cas 3 de §1).
- Rétrécissement à capacité / 2 quand la longueur tombe sous capacité / 4 (hystérésis :
  pas d'aller-retour sur une frontière de classe).
- PUBLISH lit un tableau contigu. Position = index dans le bloc.
- L'ordre des abonnés d'un canal n'est pas garanti par Redis : le retrait par
  `swap_remove` est permis.

**Pourquoi pas de forme en morceaux** (mesuré le 2026-11-15, 7600X, cœur isolé, memcpy de
la glibc 2.44 = `rep movsb` à ces tailles, comme `radixox-mem` au-delà de 2 Kio ; pages de
destination déjà touchées). « Chaud » : source et destination en cache, meilleur de 30.
« Froid » : 128 Mio balayés en écriture avant chaque copie (lignes sales à réécrire en
mémoire : cas pessimiste), médiane de 15.

| Bloc | Abonnés (`u32`) | chaud | froid |
|---|---|---|---|
| 40 Kio | 10 240 (= `max_conn` par défaut) | 0,4 µs | 7 µs |
| 256 Kio | 65 536 | 3,3 µs | 42 µs |
| 1 Mio | 262 144 | 16 µs | 150 µs |
| 4 Mio | 1 M | 64 µs | 570 µs |

À froid, un cœur copie ~6–7 Go/s : la limite est la DRAM (nombre de défauts de cache en
vol par cœur), pas les instructions. Ni le préchargement logiciel (le préchargeur matériel
suit déjà un flux séquentiel) ni les écritures non temporelles (gain ≤ ~1,3× en évitant la
lecture de la destination, et elles sortent du cache la liste que PUBLISH va relire)
n'y changent beaucoup.

Un canal a au plus `max_conn` abonnés (10 000 par défaut, `uring/core.rs:154`) : pire
copie ~7 µs à froid. La tranche de 50 µs du GC est dépassée vers ~300 Kio, soit **~75 000
connexions abonnées au même canal** dans un processus. À cette échelle, le vrai arrêt est
**PUBLISH** lui-même : N copies du message dans N tampons de sortie (ordre de grandeur : ms),
bien au-delà de la copie de croissance ; c'est PUBLISH qu'il faudrait découper en tranches,
pas la liste. Si la copie gênait un jour : au-delà de 16 Kio le bloc est dans le tas de
granules, qui pourrait grandir sur place (suite libre voisine) ou par `mremap` (déplacement
des pages, sans copie). La forme en morceaux de 16 Kio (+ répertoire) ne
reviendrait que si la règle stricte (Q1) interdisait les grands objets non déplaçables.

**Quel memcpy** (mesuré le 2026-11-15, même machine) : `rep movsb` (glibc et
`radixox-mem` au-delà de 2 Kio) contre des écritures non temporelles AVX2
(`vmovntdq` + préchargement NTA de la source) et contre AVX2 + `prefetchw` de la
destination. Copie, puis relecture juste après (ce que fait le PUBLISH suivant) :

| Bloc | `rep movsb` froid : copie + relecture | NT froid | `prefetchw` froid | `rep movsb` chaud | NT chaud |
|---|---|---|---|---|---|
| 40 Kio | 5,6 + 0,3 µs | 4,6 + 3,0 µs | 6,2 + 0,3 µs | 0,5 + 0,3 µs | 1,5 + 3,3 µs |
| 256 Kio | 34 + 1,6 µs | 27 + 20 µs | 39 + 1,7 µs | 3,2 + 1,5 µs | 8,9 + 9,1 µs |
| 1 Mio | 103 + 15 µs | 103 + 61 µs | 86 + 15 µs | 17 + 7,5 µs | 45 + 34 µs |
| 4 Mio | 417 + 119 µs | 375 + 171 µs | 449 + 143 µs | 63 + 29 µs | 170 + 159 µs |

Les écritures non temporelles gagnent 10 à 20 % sur la copie à froid, mais la liste sort
du cache : la relecture coûte 10× plus et le total est pire partout, sauf à 4 Mio où il
est égal. `prefetchw` ne gagne rien (le préchargeur matériel suit déjà le flux). **On garde
le memcpy actuel (`rep movsb`)** ; pas de memcpy spécial pour cette liste.

**v1 : memcpy d'un coup** (décision du 2026-11-15) : à l'échelle raisonnable (`max_conn` ≤
~50 000), la pire copie reste sous la tranche de 50 µs. À revoir si `max_conn` monte
au-delà, ou si une mesure montre la croissance dans le p99.9.

**Plan B, si un jour il faut zéro arrêt : croissance progressive** (même idée que le rehash
progressif de Redis). Pendant une copie, les deux blocs existent de toute façon : on garde
l'ancien en service au lieu de le recopier d'un coup.

- État : `old` (capacité n, plein), `new` (capacité 1,5·n), curseur `copied`. Les positions
  ne changent pas : les valeurs de `BY_CONN` restent valides.
- Lecture de la position p : `p < copied` → `new[p]` ; `p < n` → `old[p]` ; sinon `new[p]`.
  Écriture : pareil (une case pas encore copiée s'écrit dans `old`, elle sera copiée).
- **Chaque ajout ou retrait copie 2 entrées** de `old` vers `new`. Il faut 0,5·n ajouts pour
  remplir `new` et 2 × 0,5·n = n copies pour vider `old` : la migration est toujours finie
  avant la croissance suivante, sans timer ni job. Chaque opération est O(1) **au pire**,
  pas seulement en moyenne.
- PUBLISH parcourt trois segments : `new[0..copied]`, `old[copied..n]`, `new[n..len]`.
- `swap_remove` prend la dernière entrée (dans `new` si `len > n`, sinon selon `copied`).
  Rétrécissement : même mécanisme dans l'autre sens.
- GC : les deux blocs sont des objets du pool, visités tous deux pendant la migration.
- Coût : une branche par accès pendant la migration, et l'ancien bloc gardé plus longtemps
  (même pic mémoire que le memcpy, 2,5·n, mais pendant 0,5·n ajouts).

**Désinscription en O(1), sans second index** : `BY_CONN` existe de toute façon (fermeture,
UNSUBSCRIBE sans argument) ; sa valeur porte la **position** de l'entrée dans la liste.
`UNSUBSCRIBE c` :
1. `pos = BY_CONN[slot·c·c]` ;
2. la dernière entrée de la liste vient en `pos` (`swap_remove`), puis rétrécissement
   éventuel du bloc ;
3. l'entrée déplacée appartient à `slot'` : mettre à jour
   `BY_CONN[slot'·c·c] = pos` (une recherche dans l'arbre) ;
4. supprimer `BY_CONN[slot·c·c]`.

Coût : deux recherches et une écriture, quelle que soit la taille de la liste.

**Complexité de chaque opération** (L = longueur du nom, N = abonnés du canal, k =
abonnements de la connexion) : aucune ne dépend de N, sauf PUBLISH qui doit écrire N
messages. O(L) est le plancher : il faut de toute façon lire le nom.

| Opération | Coût |
|---|---|
| SUBSCRIBE c | O(L) : `CHANNELS[c]`, test `BY_CONN` (déjà abonné ?), ajout en fin (O(1) amorti : une copie du bloc au changement de classe, ≤ ~7 µs à froid à `max_conn` = 10 000) |
| UNSUBSCRIBE c | O(L) : lecture de la position, `swap_remove`, réécriture de la position de l'entrée déplacée, suppression |
| UNSUBSCRIBE sans argument, fermeture | O(k·L) : un parcours du préfixe `slot` dans `BY_CONN` |
| PUBLISH c | O(L + N) ; motifs : §5.4 |
| NUMSUB c | O(L) |

Variante écartée : index croisés (la connexion garde `(canal, position)`, le canal garde
`(slot, position chez la connexion)`), où la réécriture après `swap_remove` est une
écriture directe au lieu d'une recherche. Il faudrait une poignée stable par canal (un idx
de nœud ou un pointeur du pool bouge au compactage / GC : règle d'or), une liste de plus
par connexion, et `BY_CONN` resterait nécessaire pour trouver `c` par son nom et refuser
un double abonnement. Le gain (une recherche de ~L octets) ne paie pas cette complexité. Pendant
PUBLISH, aucun retrait : les abonnés à fermer (limites de sortie) sont collectés puis
fermés après le parcours (c'est déjà le cas, `over` dans `publish`).

**Compteur de la connexion** : `ConnOut` garde `subs: u32` (canaux + motifs), renvoyé
dans les réponses `subscribe` / `psubscribe` / `unsubscribe` / `punsubscribe`. La
connexion est en mode abonné tant que `subs > 0`. `ConnOut::channels` disparaît.

### 5.3 Inscription, désinscription, fermeture

- `SUBSCRIBE c` : `BY_CONN[slot·c·c]` existe → déjà abonné, réponse seule (pas de double
  compte). Sinon : ajouter `(slot, epoch)` en fin de `CHANNELS[c]` (créer la clé au
  besoin), créer `BY_CONN[slot·c·c] = position`, `subs += 1`.
- `PSUBSCRIBE p` : idem avec `PATTERNS` et le genre `p`.
- `UNSUBSCRIBE c` : retrait en O(1) (§5.2) ; liste vide → supprimer la clé de `CHANNELS`.
- `UNSUBSCRIBE` / `PUNSUBSCRIBE` **sans argument** : parcours du préfixe `slot·c` (ou
  `slot·p`) dans `BY_CONN`, une réponse par canal. Redis répond dans un ordre
  quelconque ; ici l'ordre est lexicographique.
- **Fermeture** (`unsubscribe_all`, `core.rs:2506`) : parcours du préfixe `slot` dans
  `BY_CONN` (tous genres : canaux, motifs, attentes, WATCH), retrait de chaque entrée de
  son registre, puis `deln` du préfixe. L'epoch reste une sécurité.

### 5.4 PUBLISH : descente de motifs

1. **Abonnés exacts** : `get_in::<Channels>(canal)` → livrer `["message", canal, msg]`.
2. **Motifs** : descendre `canal` depuis la racine `PATTERNS` en comparant **chaque octet
   de l'arbre** (chemin compressé, radix, suffixe de feuille) à l'octet du canal :
   - octet littéral égal → continuer ; différent → couper la branche ;
   - **octet de l'arbre ∈ {`*`, `?`, `[`, `\`}** → tout ce qui est sous ce point est
     candidat. Chemin rapide : si le reste de la clé est exactement `*` (le motif est
     « préfixe + `*` »), c'est un match sans glob. Sinon, pour chaque motif du sous-arbre :
     `glob_match(motif, canal)` (`oxidart/src/regex.rs:217`, conforme à `stringmatchlen`,
     test `glob_matches_redis_reference`).
   - Fin du canal : la valeur propre du nœud atteint (motif = canal sans caractère
     spécial, ex. `PSUBSCRIBE news`) est un match.
   - Livrer `["pmessage", motif, canal, msg]` à chaque abonné de chaque motif trouvé.
3. Ne **jamais** suivre un caractère spécial comme un littéral, même si le canal contient
   le même octet : le motif `a[b]` ne matche pas le canal `a[b]`.
4. Attention aux chemins compressés : un caractère spécial peut être **au milieu** du
   chemin d'un nœud (`user:*:a` et `user:*:b` partagent le chemin `user:*:`), pas
   seulement en radix d'un enfant.

**Coût** : O(longueur du canal) pour la descente, plus un `glob_match` par candidat. Les
motifs « préfixe + `*` » (le cas courant, et celui des notifications d'espace de clés) ne
coûtent aucun glob. Redis parcourt tous les motifs à chaque PUBLISH.

**Registre vide** : PUBLISH (et plus tard chaque notification) commence par tester si les
racines `CHANNELS` et `PATTERNS` sont vides : un test, rien d'autre.

### 5.5 Sémantique (D6)

- Motifs indépendants : `user:*` et `use*` sont deux clés. Un client abonné aux deux
  reçoit **deux** `pmessage` pour `user:12`, plus un `message` s'il est aussi abonné au
  canal exact. PUBLISH renvoie le nombre de livraisons.
- `PUNSUBSCRIBE user:*` ne retire que ce motif.
- Même motif deux fois par le même client : une seule inscription (`BY_CONN`).
- Écart possible plus tard (option, pas par défaut) : une livraison par client, par un
  compteur de génération (`pub_gen` global, `last_gen` par connexion).

### 5.6 PUBSUB

- `PUBSUB CHANNELS [motif]` : clés de `CHANNELS` ; avec motif, `getn_glob` sur la racine
  `CHANNELS` (la DFA élague). Sans motif, toutes.
- `PUBSUB NUMSUB [canal …]` : longueur du bloc `Subs` de chaque canal (0 si absent).
- `PUBSUB NUMPAT` : nombre de clés de `PATTERNS` (compteur tenu à jour, pas de parcours).
- Réponses à vérifier contre Valkey 9.1 (méthode du lot 1, COMMANDS_PLAN §3).

### 5.7 Limites et mémoire

- Limites de sortie des abonnés : inchangées.
- Les nœuds et blocs des abonnements comptent dans la mémoire utilisée.
- **Décidé (2026-11-15)** : SUBSCRIBE et PSUBSCRIBE sont acceptés au-delà de `maxmemory`
  (comme Redis, ce ne sont pas des écritures de données) ; s'il manque de la place,
  l'éviction tourne comme pour une écriture et libère des clés. Reste à préciser : avec
  `noeviction` et la mémoire stricte (registre des pages, plafond dur), une allocation
  impossible doit rendre `-OOM` au SUBSCRIBE, jamais paniquer.

### 5.8 PUBLISH par tranches

**Pourquoi.** Un PUBLISH vers N abonnés écrit N messages : c'est le plus gros arrêt de
Pub/Sub (ordre de la ms à 10 000 abonnés, bien plus avec de gros messages), et il remplit
d'un coup N tampons de sortie. Décidé le 2026-11-15 : PUBLISH passe en tranches au-delà
d'un seuil.

**Seuil.** En octets à écrire (`N × taille du message encodé`), pas en nombre d'abonnés :
au-delà de ~256 Kio (à régler par mesure), PUBLISH devient un job à curseur (ARCHITECTURE
§1.2) avancé d'une tranche par tour, avec un budget d'octets par tranche. En dessous,
livraison immédiate comme aujourd'hui.

**Le publieur** est parqué jusqu'à la fin (comme toute commande longue) ; la réponse est le
nombre de livraisons faites.

**Ordre des messages.** Redis livre tout PUBLISH d'un bloc : chaque abonné voit les
messages dans l'ordre global des PUBLISH, y compris entre canaux (abonné à `a` et `b`,
`PUBLISH a m1` puis `PUBLISH b m2` → `m1` avant `m2`). Pour le garder : **une file FIFO
globale des PUBLISH en cours**. Tant qu'un PUBLISH en tranches n'est pas fini, tout
PUBLISH suivant, même petit et sur un autre canal, se met derrière lui. Plus tard, les
notifications d'espace de clés passeront par la même file.

**Abonnés qui changent entre deux tranches.** Le curseur est une position dans la liste,
et la liste est retrouvée **par sa clé** à chaque tranche (règle d'or : le GC a pu la
déplacer). Pour que le curseur reste juste :
- pendant un PUBLISH en tranches, la liste est coupée en **trois zones contiguës**, bornes
  dans son en-tête : `A = [0, c)` déjà servis, `B = [c, S)` à servir, `C = [S, len)`
  abonnés après le début du PUBLISH (ne reçoivent pas ce message). Un seul PUBLISH est en
  cours à la fois (file FIFO), donc une seule paire `(c, S)` ;
- **retrait = `swap_remove` en cascade**, sans pierre tombale : le trou est bouché par la
  dernière entrée de sa zone, ce qui le pousse au bout de la zone, qui rétrécit de un ; on
  recommence dans la zone suivante :
  - trou dans `A` : `A[c-1]` → trou, `c -= 1` ; le trou est maintenant en tête de `B` :
    `B[S-1]` → trou, `S -= 1` ; le trou est en tête de `C` : `C[len-1]` → trou ;
  - trou dans `B` : `B[S-1]` → trou, `S -= 1`, puis comme ci-dessus dans `C` ;
  - trou dans `C` : `C[len-1]` → trou ;
  - `len -= 1`. Au plus trois déplacements, chacun réécrit la position de l'entrée
    déplacée dans `BY_CONN` : O(L), comme hors PUBLISH ;
- un simple `swap_remove` serait faux dans deux cas : une entrée de `B` passée dans `A`
  raterait le message ; une entrée de `C` passée dans `B` le recevrait à tort. Variante
  « proactive » (livrer tout de suite à l'entrée de `B` qui passe dans `A`) : correcte pour
  le premier cas, l'ordre global tient puisque ce PUBLISH est en tête de file, mais elle ne
  règle pas le second ; la cascade règle les deux ;
- un ajout se fait en fin de liste, donc dans `C`.
- Motifs : la liste des motifs qui matchent est calculée au début (descente §5.4) et
  gardée **par clés** dans le job ; chacun est traité comme un canal.

**Sortie et anneau.** Une SQ pleine est déjà gérée (on soumet et on continue,
`radixox/src/server.rs:421`). La vraie limite est la mémoire des tampons de sortie : les
limites par abonné (§5.7) et le budget global d'`out` (RUNTIME_ARCH §5.3) s'appliquent ;
entre deux tranches, les envois partent et les tampons se vident.

**Message partagé (étape suivante).** Encoder le message une fois dans un bloc compté et
faire pointer chaque sortie dessus (`sendmsg` multi-iovec) au lieu de N memcpy
(RUNTIME_ARCH §10 « plus tard », MEMORY_ARCH §7 v2) : N × (taille du message) devient
N × (une référence). Dépend des tampons de sortie en morceaux ; le découpage en tranches
n'en dépend pas et vient d'abord.

---

## 6. Clients bloqués sur l'arbre

### 6.1 Pourquoi un registre à part et pourquoi dans l'arbre

La clé attendue n'existe en général pas (un BLPOP bloque parce que la liste est vide, et
une liste vide est supprimée) : on ne peut pas accrocher l'attente au nœud de la clé sans
un nœud fantôme qu'EXISTS, TYPE, DBSIZE et SCAN devraient ignorer partout. Le registre
est donc à part. Il est petit et éphémère, mais une attente avec timeout 0 dure sans fin :
§1 impose qu'il soit déplaçable, d'où la racine `BLOCKED`.

> **2026-12-22 : à revoir avec WATCH (§7).** Le nœud fantôme écarté ici est retenu pour
> WATCH (`Tag::Phantom`, D14) avec un bit « intérêt » dans le tag (D13). Une fois en place,
> les bloqués pourront s'en servir aussi : l'écriture d'une clé sans le bit ne consulte
> plus `BLOCKED`, alors qu'aujourd'hui toute écriture le fait dès qu'un client est bloqué
> quelque part (§7.6). Le registre `BLOCKED` reste à part ; seul le filtre change.

### 6.2 Structure

- `BLOCKED[clé]` → `Waiters` : liste de `u64` `(slot << 32) | epoch`, même forme que
  `Subs` (§5.2 : un bloc contigu à classes), plus une tête. Ordre
  d'arrivée = ordre de service (comme Redis) : **pas de `swap_remove`**. Un retrait au
  milieu (échéance, fermeture) pose une pierre tombale en O(1) grâce à la position dans
  `BY_CONN[slot·b·clé]` ; le service saute les pierres tombales ; quand elles dépassent la
  moitié, la liste est tassée et les positions des entrées déplacées réécrites dans
  `BY_CONN` (amorti).
- **L'état de l'attente vit dans `ConnOut`** (tableau dense par slot, cas 2) : `kind`,
  `deadline`, clés attendues. Une connexion n'a qu'une commande bloquée à la fois : la
  table `waiters: HashMap<u64, Waiter>` et l'id `u64` disparaissent ; l'id devient
  `(slot, epoch)`.
- `BY_CONN[slot·b·clé]` : pour retirer l'attente de toutes ses clés (servie, échue,
  connexion fermée).
- `watched(key)` (`block.rs:85`) devient `get_in::<Blocked>(key).is_some()`, précédé du
  test « racine vide ».
- **Échéances** : aujourd'hui `take_expired` (`block.rs:154`) parcourt toutes les
  attentes. Proposition : un bitmap des slots bloqués (dense, cas 2) parcouru par
  `Timer::Block`, et l'échéance la plus proche pour réarmer le timer.
- Les entrées périmées (attente servie ailleurs) sont sautées par l'epoch, comme
  aujourd'hui (`next_live`, `block.rs:123`) ; on peut aussi les retirer tout de suite
  grâce à `BY_CONN`.

### 6.3 Fenêtre AMAC

L'inscription se fait aujourd'hui dans la fenêtre (`After::Block`). Insérer dans
`BLOCKED` ne libère rien, mais servir ou retirer une attente libère des nœuds. Deux
options : (a) inscription et retraits différés après la fenêtre (le client est déjà
parqué) ; (b) `remove_in_window` pour les espaces internes. Recommandation : (a), plus
simple, aucune règle de fenêtre à étendre. §10, Q5.

---

## 7. WATCH (avec MULTI/EXEC)

> Conception du 2026-12-22 (session avec l'utilisateur), rien d'implémenté. Sémantique et
> reste de MULTI/EXEC : COMMANDS_PLAN.md §6 ; parse de la file : PARSE_PLAN.md §4 bis.

**Sémantique (Redis)** : `WATCH k1 k2 …` surveille des **clés exactes** (pas de motif), en
s'ajoutant aux précédentes, sans limite par connexion. Toute écriture qui touche la clé
compte, même à valeur identique, ainsi que DEL, expiration, éviction, RENAME (source et
destination), FLUSHDB. Une clé absente peut être surveillée : sa création compte. Si une
clé surveillée a été touchée entre le WATCH et l'EXEC, l'EXEC rend nil et n'exécute rien.
EXEC, DISCARD, UNWATCH et la fermeture retirent toutes les surveillances de la connexion.

### 7.1 Le bit « intérêt » dans le tag (D13)

`Tag` (`oxidart/src/value.rs`) est un `u8` à 12 valeurs (0..=11) : 4 bits servent. Chaque
valeur de l'arbre a son octet de tag quelle que soit la forme (`Node.tag` pour la valeur
propre, `tags[]` des cellules petites et larges, tag dans la page en `VeryLarge`,
`Leaf.tag`). `ValUnion` n'a pas de bit libre commun (`integer` et `cont` prennent les
64 bits) : le tag est le seul endroit uniforme.

- Stockage : `TagByte(u8)` au lieu de `Tag` aux emplacements ci-dessus. `.tag()` masque
  (`& 0x0F`) et convertit (sûr : toutes les valeurs de base existent) ; `.interest()`,
  `.set_interest()`, `.clear_interest()`. Un `enum` ne peut pas porter le drapeau (Rust ne
  range pas un champ dans les bits libres du discriminant ; doubler les variantes alourdit
  tous les `match`). L'enum `Tag` et les comparaisons restent tels quels.
- Disposition : bits 0–3 = type (16 valeurs, 13 prises avec `Phantom`), bit 7 = intérêt,
  bits 4–6 libres (§7.6).
- Coût : à l'écriture, l'octet est déjà chargé (l'ancien type est lu) : un test `& 0x80`
  presque jamais pris, bien prédit. À la lecture : un `and` avant le `match`. Redis, lui,
  fait une recherche dans une table de hachage à chaque écriture dès qu'un WATCH existe
  quelque part.
- **Risque principal** : le bit doit suivre la valeur dans tous les remaniements (découpe,
  fusion, recompression, passage d'une forme à l'autre, `into_parts`, `update_leaf`, GC et
  compactage des nœuds). Copier l'octet le garde ; reconstruire le tag depuis l'enum le
  perd. Audit de ces endroits + test différentiel contre l'oracle (oxidart-legacy,
  `test_diff`) avec des clés surveillées.
- Save et chargement : le bit n'est pas écrit (masqué), un fantôme n'est pas sauvegardé.

### 7.2 Clé absente : feuille `Phantom` (D14)

`Tag::None + intérêt` ne marche pas : dans une cellule, `None` veut dire « entrée = enfant »
(invariant vérifié, `node.rs` : `tag incohérent`). D'où un type dédié, `Tag::Phantom = 12` :

- pour la **structure**, c'est une feuille (tag ≠ `None`, l'invariant des cellules tient) ;
- pour les **données**, elle est absente : un seul prédicat `TagByte::is_data()` imposé à
  tous les lecteurs de l'arbre des clés (GET, EXISTS, TYPE, TTL, RANDOMKEY, SCAN, KEYS,
  KRANGE, recensement, save, éviction, expiration) plutôt que des tests dispersés ;
- `key_count` / DBSIZE ne la comptent pas ; écrire une vraie valeur sur un fantôme
  incrémente le compteur ;
- la recompression la garde tant qu'elle porte le bit, la retire et refusionne sinon.

Cycle : `WATCH k` (absente) → feuille `Phantom | intérêt` + `WATCHED[k]`. Une écriture qui
crée `k` tombe sur la feuille, voit le bit, notifie (§7.3) et écrit la valeur. Si le
dernier surveillant part (UNWATCH, EXEC, DISCARD, fermeture) sans création, la feuille est
retirée. Une connexion zombie garde ses fantômes jusqu'à sa fermeture (comme Redis) ; ils
comptent dans maxmemory (quelques octets par clé).

**Écarté** : un compteur global `absent_watched` consulté à chaque création. Une seule
connexion qui fait WATCH sur une clé absente sans jamais EXEC ferait payer une descente
dans `WATCHED` à toutes les créations du serveur.

### 7.3 Registre et notification (D15)

- `WATCHED[clé]` → bloc de `u64` `(slot << 32) | epoch`, même forme que `Subs` (§5.2) ;
  l'epoch évite de notifier la connexion qui a repris un slot.
- `BY_CONN[slot·w·clé]` → position, pour EXEC / DISCARD / UNWATCH / fermeture.
- Drapeau « sale » : un bit dans `ConnOut`, testé à l'EXEC. Une connexion sale le reste
  jusqu'à son EXEC / DISCARD / UNWATCH.
- **Notification synchrone**, à l'exécution de l'écriture : si le bit vaut 1, descente
  dans `WATCHED[clé]`, toutes les connexions marquées sales, **entrée supprimée, bit remis
  à 0**. Les surveillants déclenchés ne servent plus (leur EXEC échouera quoi qu'il
  arrive), et les écritures suivantes de la clé ne coûtent plus rien. Un nouveau WATCH
  recrée l'entrée et remet le bit.
- `BY_CONN` peut garder des entrées périmées après un déclenchement : le nettoyage d'une
  connexion tolère une entrée `WATCHED` absente ou qui ne la contient plus.
- Pourquoi pas différé à la fin de la fenêtre : il faudrait garantir qu'aucun EXEC ne
  passe entre l'écriture et la notification. Synchrone, c'est correct par construction ;
  le coût (quelques défauts de cache, descente non préchargée) ne touche que l'écriture
  d'une clé réellement surveillée.
- Point d'accroche : dans les primitives de mutation d'oxidart (là où l'ancien tag est
  lu), pas dans `produced_key` qui ne voit qu'une clé par commande. oxidart (no_std) lève
  un drapeau « clé d'intérêt touchée » avec la clé ; le cœur fait la notification. Ainsi
  MSET, DEL multiple, RENAME, les `…STORE`, l'éviction et l'expiration sont couverts
  d'office.

### 7.4 Suppressions en masse

FLUSHDB et `UNLINK prefix*` détachent des sous-arbres sans visiter les feuilles :
- FLUSHDB marque sales **toutes** les connexions qui surveillent quelque chose (Redis fait
  de même) et vide `WATCHED` ;
- `UNLINK prefix*` cherche dans `WATCHED` (petit) les clés sous le préfixe et les déclenche.

### 7.5 Fenêtre AMAC

AMAC n'entrelace que les descentes (lecture) ; l'exécution reste dans l'ordre, et le bit
est lu à l'exécution dans un nœud déjà en cache. WATCH lève un bit (forme inchangée) sauf
pour une clé absente (insertion d'un fantôme + `WATCHED`) : **WATCH est une barrière de
fenêtre** (`stops_window`) en v1, comme les autres commandes rares.

### 7.6 Autres usages du bit et drapeaux à venir

- Le bit s'appelle **intérêt** et pas « watched » : trois mécanismes ont la même forme
  (« prévenir quand cette clé est écrite ») : WATCH (`Watched = 5`), CLIENT TRACKING
  (`Tracking = 6`, invalidation côté client), clients bloqués (`Blocked = 4`). Un seul bit
  filtre les trois ; on pourra prendre 2–3 bits pour dire lesquels consulter. Le fantôme
  sert aussi aux bloqués (un BLPOP attend une clé absente) : §6.1.
- Bits 4–6 libres. Candidats : un bit de référence CLOCK pour l'éviction (vaut pour tous
  les types, alors que le `lfu` n'existe que dans l'en-tête des `SharedByte` ; ne l'écrire
  que s'il vaut 0 pour ne pas salir la ligne à chaque GET, à mesurer) ; un marqueur pour
  le chantier de la famine des grosses valeurs chaudes (à voir alors).
- Pas besoin du tag : TTL (`ttl_map` par nœud), save sans COW (mécanisme propre).

---

## 8. Reste du lot 1

### 8.1 RENAME réveille les bloqués

**Fait le 2026-12-06** (`Cmd::Rename` dans `produced_key` ; tests
`rename_into_watched_key_wakes_waiter`, `rename_zset_into_watched_key_wakes_bzpopmin`).

`produced_key` (`radixox/src/uring/core.rs:632`) ne connaît pas RENAME. Ajouter
`Cmd::Rename { dst, .. } => Some(dst)` (`radixox-lib/src/cmd.rs:352` ; RENAMENX est la
même variante avec `nx: true` : un RENAMENX refusé ne produit rien, le réveil vérifiera
simplement que la clé n'a pas changé). Le chemin existant sert le client (`window.rs:403`, `:613`) ;
si le type de `dst` ne convient pas, le client reste bloqué (comportement de Redis).
Test : BLPOP sur `dst`, `RPUSH src x`, `RENAME src dst` → le client reçoit `x`. Même
chose pour BZPOPMIN avec un ZSet. Indépendant du reste : à faire en premier.

### 8.2 ROLE

Lecture de l'état de `radixox/src/uring/core/repl.rs` :
- maître : `["master", offset, [[ip, port, offset_ack], …]]` depuis les `Link` des
  réplicas (`repl.rs:93`) ;
- réplica : `["slave", host, port, état, offset]`, état `connect` / `connecting` / `sync` /
  `connected` depuis `Upstream` / `LoadIn` (`repl.rs:182`, `:200`).
Comparer à Valkey 9.1 (maître seul, maître + réplica, réplica en synchronisation).

---

## 9. Ordre de travail

Chaque étape : tests verts, commit et push (règle du chantier io_uring), doc mise à jour.

| Étape | Contenu | Validation |
|---|---|---|
| 1 | RENAME / RENAMENX dans `produced_key` (§8.1) — **fait le 2026-12-06** | test bloquant (faux noyau) |
| 2 | ROLE (§8.2) | réponses comparées à Valkey |
| 3 ✅ | Racines réservées sans nouvel espace : K racines, `root_idx` → constantes, remontées, `relink`, `SaveBarrier::forget` (§3.2–3.6) | `cargo test -p oxidart --features regex`, `cargo test -p radixox`, build `no_std` (CLAUDE.md) ; test de compactage avec racines internes non vides |
| 4 ✅ | Trait `Space`, tags internes, filtres des parcours slot par slot (§3.5, §3.7, §4) | test : abonnements + `maxmemory allkeys-*` → aucun abonnement évincé, aucun DEL dans l'AOF ; GC et compactage avec espaces internes peuplés ; `DBSIZE` inchangé |
| 5 ✅ | Pub/Sub sur `CHANNELS` + `BY_CONN`, bloc `Subs` dans le pool (§5.2–5.3) ; retrait de `subs` et `ConnOut::channels` | `radixox/tests/pubsub.rs` inchangé et vert ; test aléatoire SUBSCRIBE / UNSUBSCRIBE / fermeture sur des milliers d'abonnés (passage petite ↔ grande forme) : chaque position de `BY_CONN` désigne bien son entrée, après GC et compactage compris |
| 6 ✅ | PSUBSCRIBE / PUNSUBSCRIBE, descente de motifs (§5.4–5.5) | test différentiel : motifs aléatoires (avec `*` `?` `[…]` `\` et chemins compressés), canaux aléatoires, descente == `glob_match` sur tous les motifs |
| 7 ✅ | PUBSUB CHANNELS / NUMSUB / NUMPAT (§5.6) ; `allowed_in_pubsub` | comparaison à Valkey |
| 7 bis | PUBLISH par tranches : seuil en octets, file FIFO globale, liste en trois zones et `swap_remove` en cascade, publieur parqué (§5.8) | test : gros canal + UNSUBSCRIBE / fermetures / SUBSCRIBE entre les tranches → chaque abonné présent au début et toujours là reçoit le message une fois, dans l'ordre global des PUBLISH ; aucun abonné ajouté après ne le reçoit |
| 8 | Bloqués sur `BLOCKED` (§6) | tests bloquants existants verts ; fermeture d'un client bloqué ; timeout ; bench court sans régression (BLPOP/LPUSH) |
| 9 | Inventaire restant (§2) : curseurs SCAN, `zset_inner`, files différées, nom de client | : |

Mise à jour de COMMANDS_PLAN.md (lot 1 bouclé) et du README (commandes supportées) aux
étapes 2, 6 et 7.

---

## 10. Questions ouvertes (à trancher avec l'utilisateur)

| # | Question | Recommandation |
|---|---|---|
| Q1 | Règle stricte (tout déplaçable, y compris tableaux denses et grands blocs bornés) ou les trois cas de §1 ? | les trois cas : déplacer un tableau dense ou un grand bloc ne rend presque rien |
| Q2 | K = 8 ou K = 4 (sans `BLOCKED` / `WATCHED` dans l'arbre) ? | **tranché (2026-12-06)** : 8 (7 nœuds de 128 o de plus : négligeable) |
| Q3 | SUBSCRIBE sous `-OOM` : accepté (Redis) ou refusé ? | **tranché** : accepté, l'éviction libère la place (§5.7) |
| Q4 | Mémoire des espaces internes dans `INFO` : à part (`mem_internal_*`) ou fondue ? | à part, une ligne par espace |
| Q5 | Bloqués et fenêtre AMAC : inscription différée (a) ou `remove_in_window` interne (b) ? | **tranché (2026-12-06)** : v1 hors de la fenêtre AMAC (simplicité), puis intégration à l'AMAC dans un second temps (sortir de la fenêtre coûte du débit) |
| Q6 | `owners` des curseurs SCAN : tableau borné par `per_client` × connexions, ou arbre ? | tableau dense par slot (cas 2) : un compteur par connexion |
| Q8 | Entrées des listes : `u64` `(slot, epoch)` ou `u32` slot seul ? Sans epoch, la fermeture doit retirer la connexion de tous ses registres **avant** que le slot soit réutilisé (déjà la règle pour Pub/Sub, RUNTIME_ARCH §4.2 point 3) | **tranché (2026-12-06)** : `u64` `(slot, epoch)` gardé (une entrée oubliée reste inoffensive) |
| Q7 | Liste `Subs` au-delà de 16 Kio | **tranché** : un bloc contigu, croissance ×1,5 par memcpy, grand objet de l'allocateur global au-delà de 16 Kio ; pas de forme en morceaux (mesures §5.2) ; retrait O(1) par la position dans `BY_CONN` |
| Q9 | PUBLISH vers les réplicas : Redis le propage (pas à l'AOF) pour que les abonnés des réplicas reçoivent ; chez nous PUBLISH n'est pas journalisé (`write_weight` nul), les abonnés d'un réplica ne reçoivent rien | **reporté (2026-12-06)** : hors de ce chantier ; écart avec Redis noté. Piste : flux de réplication seul (marque « réplication, pas AOF ») |
| Q10 | Coût du filtrage par motifs : `glob_match` est O(\|motif\| × \|canal\|) au pire (retour au dernier `*`, jamais exponentiel), par motif candidat ; des milliers de motifs candidats ou des motifs longs font un PUBLISH lent avant même la livraison | compter le travail de filtrage dans le budget des tranches (§5.8) ; pas de limite de longueur des motifs (Redis n'en a pas) |
| Q11 | Notifications d'espace de clés (`notify-keyspace-events`) : un PUBLISH par écriture, sans publieur à parquer ; la file FIFO de §5.8 n'est alors plus bornée par le nombre de connexions | hors de ce chantier ; noter la contrainte : il faudra une borne (abandon ou blocage des écritures) avant de les ajouter |
| Q12 | oxidart est aussi une bibliothèque publiée : les K racines réservées coûtent K nœuds à tout utilisateur de la crate | **tranché (2026-12-06)** : K = 8 constante de compilation, pas de paramètre (plus rapide). oxidart embarqué seul n'est pas une cible ; l'embarqué visé à terme est radixox entier dans un thread (contraintes de l'allocateur global) |
| Q13 | `SSUBSCRIBE` / `SPUBLISH` / `SUNSUBSCRIBE` (canaux de shard, existent aussi hors cluster depuis Redis 7) | refusés pour l'instant (`ERR unknown command`), comme le reste du cluster |
| Q14 | Compatibilité autour : `RESET` (sort du mode abonné), champs `sub=` / `psub=` de `CLIENT LIST`, `pubsub_channels` / `pubsub_patterns` dans `INFO stats` | `INFO` et `CLIENT LIST` avec l'étape 7 ; `RESET` avec les commandes de connexion du lot 2 |
| Q15 | Seuil et budget du PUBLISH en tranches (§5.8 : ~256 Kio proposé) | mesurer à l'étape 7 bis : p99 des autres clients pendant un PUBLISH vers 10 000 abonnés, messages de 100 o et 10 Kio |

---

## 11. Implémentation (2026-12-06) : ce qui diffère de la conception

- **`Space` sans généricité de bout en bout** : le trait existe (`oxidart/src/space.rs`,
  `ROOT` / `COW` / `COUNTED`, monomorphisé), mais les chemins d'écriture internes
  (`set_raw_from`, `remove_loc`, `normalize`…) ne sont pas génériques. `in_space::<S>`
  entoure l'opération : `cow_off` met la barrière en mode « oubli »
  (`SaveBarrier::before_write_or_forget`, le `forget` de §3.6, testé seulement quand la save
  est active et le slot intact) et `key_count` est remis en place après (pendant
  l'opération, loin de 0 pour qu'aucune soustraction ne déborde en debug). Le chemin des
  clés (`Keys`) ne change pas.
- **Racines** : `KEYS = 0`, `ROOTS = 8` (constantes d'oxidart) ; `root_idx` supprimé ;
  `check()` parcourt les 8 racines.
- **Entrées des listes** : `u64` = `slot << 32 | époque` (Q8). L'époque vient maintenant
  d'un compteur global du cœur (table des connexions creuse, RUNTIME_ARCH §4.3).
- **`ByConn`** : `slot` (u32 BE) · `c` ou `p` · nom → `Pos`. `ConnOut::channels` remplacé
  par `ConnOut::subs: u32`. `PUBSUB NUMPAT` : compteur du cœur (`numpat`).
- **Ordre** : UNSUBSCRIBE / PUNSUBSCRIBE sans argument et les `pmessage` d'un PUBLISH
  suivent l'ordre des octets (Valkey : ordre d'abonnement ; non garanti par Redis).
- **Descente de motifs** : `OxidArt::patterns_matching` ; un spécial dans un chemin
  compressé, un radix ou un suffixe rend candidat ce qui est dessous ; « préfixe + `*` »
  sans `glob_match`. Test différentiel (`test_space.rs`).
- **PUBSUB** s'exécute après la fenêtre : il arrête la fenêtre de sa connexion
  (`stops_window`), comme PUBLISH (le fuzz des commandes a trouvé l'inversion de réponses).
- Erreur d'un motif trop complexe pour la DFA (`PUBSUB CHANNELS`) : `ERR pattern too
  complex`.
- Pas fait : mémoire des espaces internes à part dans `INFO` (Q4), `RESET` et
  `CLIENT LIST sub=/psub=` (Q14), message d'erreur du mode abonné de Valkey 9
  (`Can't execute '<cmd>': only (P|S)SUBSCRIBE …`).

