# Durabilité — AOF et réplication par un seul flux de commandes

> **État : étapes 1–6 faites (2026-10-20)** : `exec/journal.rs` (plan / finish, format de
> bloc, `Stream` en mémoire, rejeu `apply`), plomberie dans `Core::exec_window`, tests 1 et 2 ;
> dump v2 (position du journal, condensé `oxidart/src/digest.rs` vérifié au reload), test 3 ;
> `exec/aof.rs` (manifeste, segments préalloués, reprise `recover`, création `create`,
> nettoyage), test 4 ; écriture pendant le service (`AofWriter`, `RADIXOX_APPENDONLY`,
> `appendfsync no|everysec`, plafond, erreurs, `INFO aof_*`, arrêt propre), test 5
> (`radixox/tests/aof.rs`) ; réécriture (coupure `CUT`, rotation, publication de la base,
> `BGREWRITEAOF`, automatique), test 6 ; `appendfsync always` en commit groupé (réponses
> retenues, §7.5), test 8 ; **réplication de base (étape 7, 2026-10-21)** : liens sortants du
> cœur (`Op::Connect`), `REPLICATE`, `RXHELLO` / `RXLOAD` / `RXBLOCK` / `RXTICK`, backlog,
> synchronisation complète par un BGSAVE coupé, mode suivi, `REPLICAOF NO ONE`, `INFO
> # Replication`, test 7 (§10.9, avec les écarts) ; `WAIT`, réplica avec AOF et chaînage
> (§10.9) ; **`appendfsync continuous`** (cycles écriture + fsync liés, §7.4,
> 2026-10-21) ; **opérations de fichier hors de la boucle** (rotation, manifeste,
> suppressions, création et renommage du dump, §8.6, 2026-10-21). Pas fait : zéro copie (la mesure ne le justifie pas, §12bis) et
> `min-replicas-to-write` (sémantique à trancher, §16). Ce document doit suffire à
> un agent qui ne connaît pas le projet : §1 donne le contexte du code, §2–§11 la conception,
> §12 les tests, §13 l'ordre de travail avec ses critères d'acceptation. Il remplace le
> « collecteur d'effets » de RUNTIME_ARCH.md §18 et complète ARCHITECTURE.md §3.
> Les saves automatiques (faites) sont décrites dans SAVE_DESIGN.md, « Saves automatiques ».
>
> Langue des documents et des commentaires du dépôt : **français**. README : anglais.

---

## 0. Décisions, en une page

| # | Décision | Pourquoi |
|---|---|---|
| D1 | **Un seul flux** sert l'AOF (disque) et la réplication (réseau) : mêmes blocs, mêmes octets | un seul mécanisme à écrire, tester et prouver ; un réplica s'alimente depuis le tampon de l'AOF sans transformation |
| D2 | On journalise **les commandes reçues** (octets RESP de la frame), pas leurs effets | les fonctions de commande (`exec/*.rs`) ne changent pas ; à état et horloge égaux, nos commandes sont déterministes |
| D3 | **Un bloc par tour** de boucle (découpé si trop gros), qui porte le `now` d'oxidart du tour | le rejeu remet la même horloge : TTL relatifs et expirations paresseuses rejouent à l'identique ; **les expirations ne sont pas journalisées** |
| D4 | Une **courte liste de commandes non déterministes** est réécrite en effets (`SPOP` → `SREM`) | le hasard ne se rejoue pas |
| D5 | Toute commande qui dure plusieurs tours a un **point de linéarisation** et n'est journalisée qu'une fois, à ce point | pas besoin de journaliser ses tranches |
| D6 | Le snapshot est **exact** : prouvé par un oracle, vérifié en production par un **condensé du contenu** | rejouer des commandes suppose un état de départ identique sur tout ce qui compte |
| D7 | **Réplica « suivi »** : un serveur normal, poussé par le primaire (qui s'y connecte comme un client), avec un seul mode qui change trois choses (horloge pilotée par le flux, écritures des autres clients refusées, un acquittement par bloc) | presque aucun code propre au réplica ; promotion = sortir du mode |
| D8 | **Un tampon, N+1 opérations** : le bloc est écrit une fois en mémoire puis soumis au disque et à chaque réplica (io_uring) | coût par réplica = des SQE, pas de copie ni d'encodage sur le thread principal |
| D9 | `appendfsync always` en **commit groupé** : réponses retenues jusqu'au fsync qui les couvre, un seul fsync en vol, la boucle ne bloque jamais | durabilité stricte au débit d'`everysec` sur un disque à fsync rapide ; le même marquage sert à `WAIT` |
| D10 | **Un seul CRC partout** : CRC32 IEEE (`crc32fast`, déjà utilisé par le dump) | pas de girouette |
| D11 | Avec l'AOF actif, **tout BGSAVE est une réécriture** (nouvelle base) | une seule notion de snapshot |

Le prix assumé de D2 : rejouer des commandes, c'est rejouer **le code de la version qui
relit**. Le flux porte une version de sémantique (§6.1) ; une version incompatible refuse de
démarrer (§9).

---

## 1. Contexte du code (à lire avant tout)

### 1.1 Modèle d'exécution

- **Un processus = un thread = une base.** Pas de verrou, pas d'atomique. Linux ≥ 6.12,
  io_uring sans runtime async. Voir ARCHITECTURE.md et RUNTIME_ARCH.md.
- **Cœur sans I/O** : `radixox/src/uring/core.rs` (`Core`). Il reçoit des `Completion` et émet
  des `Op` ; le binaire `radixox/src/bin/uringloop.rs` (`Server`) les traduit en CQE / SQE. Les
  tests pilotent le cœur avec un faux noyau : `radixox/src/uring/tests.rs` (`Fake`).
- **Un tour de boucle** (`Server::run`, `uringloop.rs`) :
  1. `core.art.tick()` : **horloge murale d'oxidart, `art.now`, en millisecondes (`u64`)**, lue
     une seule fois par tour ; `core.set_now(Instant::now())` : horloge monotone des timers ;
  2. `harvest()` : CQE → `core.complete(..)` ;
  3. `core.fire_timers()` : évicteur TTL (`Timer::Evict`, 1 s), balayage d'inactivité,
     saves automatiques (`Timer::AutoSave`, 100 ms) ;
  4. `core.run_batch()` par tranches : exécution des commandes (`Core::exec_window`) ;
  5. `core.run_jobs()` si du travail de fond est dû (jobs, tranches de BGSAVE sous plancher) ;
  6. `core.flush()`, `submit_ops()` ;
  7. `idle_work()` : travail de fond tant que `IORING_SQ_TASKRUN` est à 0 (RUNTIME_ARCH §8.2) ;
  8. `wait()` (au repos) ou `submit()`.
- **Exécution d'une commande** : le parseur (`radixox-lib/src/cmd.rs`, `Cmd::parse` →
  `Parse::Done(cmd, n)`, `n` = longueur de la frame) emprunte les octets reçus ;
  `Core::exec_window` → `run_cmd` → `exec::execute_into` (`radixox/src/exec/mod.rs`). Les
  écritures passent par `execute_sync`, qui **rend une `Frame` avant son encodage**. Les
  commandes qui dépendent du serveur (`BGSAVE`, `SAVE`, `KEYS`, `UNLINK`, `FLUSHDB`, `INFO`,
  `LASTSAVE`, Pub/Sub) rendent `Executed::Runtime` → `After::*`, traité dans
  `Core::finish_frame` **après** l'exécution de toute la fenêtre.
- **Fenêtres** : `stops_window` arrête une fenêtre après une barrière, `KEYS`, `UNLINK`,
  `BGSAVE`, `SAVE`, `PUBLISH`. Une commande de ce type est donc **la dernière exécutée de sa
  fenêtre**, et son `finish_frame` passe avant la fenêtre suivante.
- **Point d'accroche des écritures** : dans `exec_window`, juste avant `run_cmd`, le cœur
  compte déjà les écritures pour les saves automatiques (`Cmd::write_weight`,
  `persist.note_writes`) et refuse les écritures après un BGSAVE en échec (`MISCONF`). Le
  journal s'accroche **au même endroit**.

### 1.2 Temps et TTL

- oxidart stocke des **échéances absolues en millisecondes** (secondes jusqu'au 2026-12-26 : `PX 100`
  durait de 0 à 1 s) ; `expired(exp, now)`, `oxidart/src/lib.rs`.
- `art.set_now(n)` existe (utilisé par les tests) : c'est ce que le rejeu utilise.
- Expiration **paresseuse** (une lecture ou une écriture voit une clé expirée comme absente et
  peut la supprimer) et **active** (`evict_expired`, échantillonnage, en pause pendant une save).

### 1.3 Saves

- `BGSAVE` : `exec/bgsave.rs` (`BgSave`), tranches dans la boucle, **pas de `fork`** : barrière
  copy-on-write applicative (`radixox-lib/src/save_barrier.rs`, `OxidArt::begin_save` fige
  `save.t0 = art.now`). Le T0 est posé **dans `finish_frame` du `BGSAVE`**, c'est-à-dire juste
  après la commande `BGSAVE` dans l'ordre d'exécution (§1.1, fenêtres). Une save automatique
  démarre dans `fire_timers`, au début d'un tour.
- Fichiers : `RADIXOX_DIR/dump.rxd.tmp` → écritures (une en vol, `Op::FileWrite`, CQE
  `Completion::File`, `Core::on_file`) → `fdatasync` (`Op::FileSync`) → `rename` → fsync du
  dossier. `RADIXOX_FILE_CPUS` met ces écritures sur un worker io-wq épinglé hors du cœur.
- Format du dump (`oxidart/src/save.rs`, `mod format`, version 1) :
  `"RXDB" | u8 version | u8 unité TTL | u64 LE t0 | u64 LE graine valart`, section ZSet/List,
  enregistrements triés (DFS), `T_END`, pied `u32 LE crc32 IEEE | "RXDE"`. **Les clés expirées
  au T0 ne sont pas écrites** ; les TTL sont des écarts au T0.
- Rechargement : `exec/persist.rs::load_at_startup` ; dump illisible = refus de démarrer.
- Saves automatiques, `LASTSAVE`, `INFO persistence` : `exec/autosave.rs` (`Persistence`).

### 1.4 Jobs (travail étalé)

- `conn_jobs` : `KEYS` et `UNLINK` longs (la connexion est parquée, le job répond) ;
  `jobs` : libération de `FLUSHDB` ; `bgsave`. Étapes : `run_jobs` (pendant le tour) et
  `idle_step` (au repos). `UNLINK prefix*` et `FLUSHDB` **détachent** leur sous-arbre d'un coup :
  les clés disparaissent immédiatement, la libération qui suit est physique.

### 1.5 Tests et conventions

- `RUST_TEST_THREADS=1` (`.cargo/config.toml`) : les slabs sont des statics globaux.
- `panic = "abort"` en release : **aucune donnée client ne doit pouvoir provoquer un panic**
  (un flux de réplication ou un AOF corrompu non plus : erreurs, jamais `unwrap`).
- Oracles existants : `oxidart/src/test_save.rs::reload_roundtrip_random` (dump → rechargement
  → 300 mutations identiques sur les deux arbres → comparaison), `uring/tests.rs`
  (`random_cmd`, `oracle`, `random_streams_match_oracle`), tests différentiels oxidart contre
  `oxidart-legacy`. Intégration : `radixox/tests/` (`common::start_server_env`, qui lance le
  binaire avec `RADIXOX_SAVE=""`), `tests/bgsave.rs`.
- Configuration par variables `RADIXOX_*` (tableau du README, section *Configuration*) ; noms
  calqués sur Valkey.
- Benchs : courts, sous `systemd-run --scope -p MemoryMax=…`, profil CPU `performance`
  (CLAUDE.md, RUNTIME_ARCH §12.1). **Ne jamais écrire de dump ou d'AOF de bench sur `/tmp`**
  (tmpfs : fsync gratuit, mesures fausses).

---

## 2. Vocabulaire

| Terme | Sens |
|---|---|
| **flux** | suite ordonnée de blocs, identique sur disque et sur le réseau |
| **bloc** | commandes d'un tour (ou d'une partie de tour), avec en-tête : `seq`, `offset`, `now`, CRC |
| `seq` | numéro de bloc, `u64`, croissant de 1 en 1, jamais réutilisé dans une histoire |
| `offset` | octets du flux avant ce bloc (somme des tailles de blocs) ; sert à `WAIT` et au commit groupé |
| `replid` | identifiant d'**histoire** (20 octets aléatoires, affiché en hexadécimal) ; change à chaque promotion |
| `now` | `art.now` (secondes) du tour du bloc, monotone dans une histoire |
| **base** | dump qui contient exactement les blocs `≤ base_seq` |
| **segment** | fichier de blocs consécutifs (`incr`) |
| **manifeste** | fichier texte qui dit quelle base et quels segments forment l'état |
| **point de coupure** | position exacte dans l'ordre d'exécution où un BGSAVE fige son T0 |

---

## 3. Ce que contient le flux

### 3.1 Table

| Commande | Dans le flux |
|---|---|
| écritures déterministes : `SET` (sans `NX`/`XX`), `MSET`, `DEL`, `UNLINK`, `EXPIRE`, `PERSIST`, `INCR`, `DECR`, `INCRBY`, `DECRBY`, `HSET`, `HMSET`, `HDEL`, `HINCRBY`, `SADD`, `SREM`, `ZADD`, `ZREM`, `ZINCRBY`, `FLUSHDB` | **la frame reçue, octet pour octet** |
| écriture sans effet, vue dans sa réponse : `SETNX` → `:0`, `SET NX/XX` → nul, `DEL`/`UNLINK`/`EXPIRE`/`PERSIST`/`HDEL`/`SADD`/`SREM`/`ZREM` → `:0` ; toute réponse d'erreur (`WRONGTYPE`, `MISCONF`, `NOAUTH`, `READONLY`…) | **rien** (optimisation : la rejouer resterait correct, sauf l'erreur qui n'a rien changé non plus) |
| écriture **conditionnelle réussie** (2026-12-12) : `SET … NX/XX`, `SETNX`, `MSETNX`, `HSETNX`, `RENAMENX`, `LPUSHX`/`RPUSHX`, `EXPIRE`/`PEXPIRE`/`EXPIREAT`/`PEXPIREAT` `NX/XX/GT/LT`, `SMOVE` ; expiration déjà passée (`EXPIRE k -1`, `EXPIREAT` passé, `GETEX … EXAT` passé) | **l'effet, sans la condition** : `SET` sans `NX`/`XX`, `SET`, `MSET`, `HSET`, `RENAME`, `LPUSH`/`RPUSH`, l'expiration sans option ; **`DEL k`** si l'échéance était déjà passée (même horloge qu'à l'exécution, comme Redis) ; `SREM src m` + `SADD dst m` (un seul bloc). Une condition n'est jamais journalisée : un réplica ou un AOF qui aurait divergé reprend la valeur du maître au lieu d'échouer en silence (`journal::Uncond`). Restent conditionnels par nature : `ZADD NX/XX/GT/LT` (la réponse ne dit pas quels membres ont changé), `LINSERT`, `LREM`, `LMOVE` (positions), journalisés tels quels. La relecture accepte aussi les formes conditionnelles écrites avant ce changement |
| `SPOP` | `SREM <clé> <membres tirés>` (lus dans la réponse) ; réponse vide → rien |
| lectures, `PING`, `AUTH`, `HELLO`, `CLIENT`, `COMMAND`, `SELECT`, `INFO`, `LASTSAVE`, `DBSIZE`, `KEYS`, `SCAN`, `KRANGE`, Pub/Sub, `SAVE`, `BGSAVE` | rien |
| expirations (évicteur, expiration paresseuse) | **rien** (§4) |

Attention aux réponses qui ressemblent à « sans effet » mais n'en sont pas : un `INCR` qui
répond `:0` a écrit. La table d'exceptions se décide **commande par commande**, jamais par
la seule forme de la réponse.

### 3.2 À réécrire en effets quand elles arriveront

- identifiants générés par le serveur (`XADD *`) → l'identifiant obtenu ;
- commandes bloquantes (`BLPOP`, …) → leur effet **au moment où elles sont servies**
  (`LPOP k`) : l'instant de service ne se déduit pas du flux ;
- **éviction `maxmemory`** (LRU/LFU) : dépend des accès → chaque clé évincée → `DEL k`, dans le
  bloc du tour où elle est évincée ;
- scripts : seulement déterministes ; sinon effets (choix de Redis 7).

### 3.3 Invariants de déterminisme (à respecter par toute commande)

- **DET1** — À état métier et `art.now` égaux, une écriture produit le même état et la même
  réponse.
- **DET2 — clé expirée = clé absente**, qu'elle soit encore physiquement dans l'arbre ou non.
  Sur le primaire l'évicteur l'a peut-être supprimée, au rejeu peut-être pas encore : si une
  écriture « voyait » la clé expirée, le rejeu divergerait. C'est ce qui autorise à ne pas
  journaliser les expirations.
- **DET3** — Rien de ce qui modifie l'état ne dépend d'une graine aléatoire, d'un ordre de
  `HashMap`, d'une horloge autre que `art.now`, ni de la taille d'une tranche bornée en temps.
  Exception connue : la graine valart, qui **voyage dans le dump** (en-tête) et rend l'ordre
  interne identique après rechargement ; elle ne doit influencer que l'ordre des réponses, et
  `SPOP` (seule commande qui en dépend pour l'état) est réécrite.
- **DET4** — `now` monotone dans une histoire (§4).

### 3.4 Code

Un seul module, `radixox/src/exec/journal.rs`, appelé à un seul endroit (`exec_window`, à côté
de `persist.note_writes`) :

```rust
/// Ce qu'une commande laissera dans le flux, décidé avant son exécution (des
/// emprunts sur les octets reçus, pas sur la commande, qui est consommée).
pub enum Journal<'a> {
    Skip,                   // lecture
    Verbatim,               // la frame reçue
    SRem { key: &'a [u8] }, // SPOP : les membres viennent de la réponse
}

pub fn plan<'a>(cmd: &Cmd<'a>) -> Journal<'a>;

/// Après exécution : la réponse dit si l'écriture a changé quelque chose.
pub fn finish(j: Journal<'_>, reply: &[u8], raw: &[u8], now: u64, out: &mut Stream);
```

Fait ainsi (étape 1) : `raw` (les `n` octets de la frame, `Parse::Done(cmd, n)`) suit chaque
`(slot, cmd, raw)` de la fenêtre ; `reply` = **les octets que la commande a ajoutés à `out`**
(`out[start..]` autour de `run_cmd`), pas la `Frame` : `execute_into` ne change pas, et SPOP
relit ses membres dans ces octets (que nous avons encodés nous-mêmes). `UNLINK` et `FLUSHDB`
font leur effet dans `runtime()`, à l'intérieur de `run_cmd` : même point d'accroche ; un
`UNLINK` parqué n'a pas encore de réponse (`reply` vide) et est journalisé (effet décidé au
départ, §5). Les fonctions `cmd_*` ne changent pas. Une commande inline est journalisée telle
quelle (le parseur du rejeu l'accepte).

---

## 4. Le `now` : pourquoi, quand

**Pourquoi.** Des écritures dépendent de l'heure :

```
t     : SET k v EX 10    → k expire à t+10
t+5   : SETNX k w        → échoue (k vivant)
```

Rejoué une heure plus tard avec l'horloge réelle, `k` est expiré : `SETNX` réussit, l'état
diverge. Concernés : TTL relatifs (`SET … EX`, `EXPIRE`), et toute écriture qui tombe sur une
clé expirée (`SETNX`, `SET NX/XX`, `INCR`, `HSET`/`SADD`/`ZADD` qui recréent un conteneur au lieu
de fusionner).

**Quand.** Dans **l'en-tête de chaque bloc**. Toutes les commandes d'un tour voient le même
`art.now` (un `tick` par tour). Écrire le `now` seulement quand il change serait plus compact,
mais un bloc ne serait plus autonome (un réplica qui reprend au milieu, un rejeu qui démarre
à un segment devraient chercher le dernier changement) ; 8 octets par tour qui écrit, c'est
~8 Ko/s à 1 000 tours/s.

**Règles.**

- `now` du bloc = **la valeur exacte utilisée par l'arbre** (`art.now`, millisecondes).
- **Monotone** : le primaire tient `last_now` = **le plus grand `now` posé sur l'arbre**, écrit
  dans un bloc ou non (`Stream::observe_now`, appelé par `Core::tick` / `set_wall`) ; si
  l'horloge murale recule, `art.now` est ramené à `last_now` pour le tour. Pas seulement le
  dernier `now` écrit : une lecture à `t`, dans un tour sans écriture, peut avoir supprimé
  paresseusement une clé expirée à `t` ; si l'horloge revenait à `t-1`, cette clé serait
  vivante au rejeu et absente ici (divergence trouvée par le test 1, graine 412).
- Un bloc se ferme **à la fin du tour**, après `idle_work` et avant le `tick` suivant : une étape
  de job faite au repos (un futur `STEP`, §5) tombe dans le bloc de son tour.
- Le rejeu (§9) et un réplica (§10) font `art.set_now(bloc.now)` avant d'appliquer un bloc, et
  ne laissent **jamais** leur horloge locale décider d'une expiration qui change l'état.

---

## 5. Commandes étalées dans le temps : point de linéarisation

| Classe | Exemples | Pourquoi c'est sûr | Journalisée |
|---|---|---|---|
| **effet décidé au départ** | `UNLINK prefix*`, `UNLINK` long, `FLUSHDB` | sous-arbre détaché d'un coup ; la libération est physique, invisible | la frame, **au départ** (quand la commande s'exécute, avant le parquage) |
| **effet à la fin, clés verrouillées** | futur gros `HDEL`, copie de sous-arbre, transactions (TX_DESIGN.md) | le verrou de lecture par clé (RUNTIME_ARCH §8.1) parque les écrivains sur ces clés : rien ne s'intercale | la frame, **à la fin** (dans le bloc du tour où le job répond) |
| **ni l'un ni l'autre** (appliqué par tranches, visible entre-temps, sans verrou) | un hypothétique `EXPIRE prefix* 10` progressif | le rejeu doit reproduire l'entrelacement | `RXJOB BEGIN <id> <frame>` puis `RXJOB STEP <id> <n>` à chaque tranche |

- `STEP` porte la **quantité** traitée (`n` éléments), jamais une durée : nos tranches sont
  bornées en temps (TSC, passe au repos) et leur taille ne se rejoue pas. Le rejeu exécute la
  même tranche de `n` éléments au même endroit du flux.
- **Règle de conception : éviter la troisième classe.** Toute commande longue se ramène à
  détacher ou à verrouiller. La revue d'une commande longue commence par « où est son point de
  linéarisation ? ». `RXJOB` n'est pas implémenté tant qu'aucune commande n'en a besoin.

---

## 6. Format

Tous les entiers en **little-endian**. CRC = CRC32 IEEE (`crc32fast`).

### 6.1 Bloc

```
off  taille  champ
 0     4     magic      "RXJ1"
 4     2     version    sémantique des commandes + format (2 ; toute autre est refusée)
 6     2     flags      bit 0 CONT : suite du bloc précédent (même tour, même now)
                        bit 1 CUT  : un BGSAVE a figé son T0 juste après ce bloc (§8)
                        bits 2 à 7 inconnus = bloc refusé ; bits 8 à 15 : ignorables
 8     4     len        octets après le 40e : suite de l'en-tête et charge
12     4     crc        CRC32 des octets 0..12, puis 16..40, puis des len octets suivants
                        (tout le bloc sauf ce champ)
16     8     seq
24     8     offset     octets du flux avant ce bloc
32     8     now        millisecondes
40     8     durable    le flux était durable jusqu'à cet offset, sur le disque de
                        celui qui a écrit le bloc ; 0 : rien d'affirmé
48           charge     commandes RESP (tableaux de bulk strings), à la suite
```

- En-tête : 40 octets communs à toutes les versions, 48 en version 2. La suite est comptée dans
  `len` : un binaire qui ne connaît pas la version trouve un CRC exact et refuse le bloc. Avec un
  en-tête simplement plus long, il verrait un CRC faux, donc une écriture coupée, et tronquerait.
- **Remplissage : 1 MiB** (taille d'un tampon du pool, §7.2) :
  le bloc est fermé dès qu'il l'atteint ; un tour plus gros produit plusieurs blocs, les
  suivants avec `CONT`, même `now`. Une commande seule plus grosse (une frame va jusqu'à
  `query_limit`, 1 Gio) fait un bloc à elle seule : le pool devra servir ce cas hors tampons
  de 1 MiB (étape 8).
- Un bloc vide n'est pas écrit (tour sans écriture), sauf s'il porte `CUT`.
- Validité d'un bloc lu : magic, `len ≤ 1 Gio`, CRC exact, **puis** `version` acceptée, flags
  connus, `seq = seq précédent + 1`, `offset = offset précédent + 40 + len précédent`,
  `now ≥ now précédent`. Le CRC passe avant la version : un en-tête coupé suivi des zéros de la
  préallocation se lit « version 0 » et n'est pas une autre version (trouvé par le test 4).
- **Coupure ou incohérence** (`BadBlock::is_torn`) : seuls un bloc incomplet, un CRC faux ou des
  octets quelconques peuvent venir d'une écriture coupée. Un bloc **intact** dont la séquence,
  la version ou les drapeaux ne vont pas (segment manquant, autre histoire) n'est jamais
  tronqué, même avec `RADIXOX_AOF_LOAD_TRUNCATED=yes` : refus de démarrer.

### 6.2 Segments

- Dossier : `RADIXOX_DIR/appendonlydir/` (nom de Valkey).
- Segment : `journal.<n>.rxj`, `n` croissant. Le fichier commence directement par des blocs.
- **Préallocation** par paliers de **64 MiB** : `fallocate(fd, 0, debut, 64 MiB)` (mode 0 :
  la taille du fichier augmente tout de suite, l'espace est réservé et se lit comme des zéros).
  La **fin logique** est le premier bloc invalide (§6.1) ; un en-tête tout à zéro est la fin
  normale. La taille ne change qu'au palier suivant : entre deux paliers, `fdatasync` n'a pas
  de métadonnées ext4 (taille) à commiter.
- Un segment n'est jamais réécrit au milieu : on ajoute, on préalloue, on tronque à la fin
  logique quand il est fermé (rotation).

### 6.3 Base (dump format version 2)

La base est un dump `RXDB` dont l'en-tête gagne trois champs et le pied un condensé :

```
en-tête v2 : "RXDB" | u8 version=2 | u8 unité TTL | u64 t0 | u64 graine valart
             | u64 base_seq | [u8; 20] replid | u64 base_offset
pied v2    : u32 crc32 (tout ce qui précède) | u32 condensé | "RXDE"
```

- `base_seq` / `base_offset` : la base contient exactement les blocs `≤ base_seq`.
- **Fait** : tout dump est écrit en v2 (`dump.rxd` sans AOF : `base_seq = 0`, `replid` nul) ;
  le lecteur accepte v1 et v2 (pied de 8 octets en v1, 12 en v2). Côté oxidart :
  `JournalPos` (opaque), `save_start_at(out, &pos)`, `LoadStats { t0, pos, digest_checked }`.
  L'oracle `oxidart-legacy` lit l'en-tête v2 (il ignore la position).
- **Condensé** (§6.4) : vérifie que l'état rechargé est l'état sauvé.
- **Rejeu** : la base doit être chargée **sans sauter les clés expirées depuis la save**
  (`art.set_now(0)` avant `load_file`, puis l'horloge des blocs) : une clé vivante au T0 et
  expirée au moment du redémarrage l'était peut-être encore quand une commande du journal
  l'a vue (`SETNX` rejoué à `t0+2` réussirait sinon). Étape 3.

### 6.4 Condensé du contenu

Indépendant de l'ordre et de l'encodage du fichier, calculé deux fois par des codes
**différents** (le DFS de save, puis un parcours de l'arbre rechargé) :

```
préfixe(clé, type, échéance) = part(clé) ‖ u8 type ‖ u64 échéance absolue (0 = sans)
part(x) = u32 len ‖ x       (longueurs : « ab‖c » ≠ « a‖bc »)
chaîne / entier : crc32(préfixe ‖ part(valeur canonique))
hash            : un terme par champ : crc32(préfixe ‖ part(champ) ‖ part(valeur))
                  + un terme de tête : crc32(préfixe(type | 0x40) ‖ part(cardinal u64))
set             : idem par membre, + terme de tête
zset / list     : un terme par clé : crc32(préfixe ‖ part(cardinal) ‖ part(Σ éléments)),
                  élément zset = crc32(part(membre) ‖ part(score f64)),
                  élément list = crc32(part(rang u64) ‖ part(élément))
condensé = somme (wrapping, u64) des termes, tronquée à u32 dans le pied
```

Fait (`oxidart/src/digest.rs`) : côté save, le DFS calcule les termes à la visite de la clé
(`SaveCursor::record` : chemin, type, échéance ; valeurs inline et petits conteneurs) et, pour
un conteneur valart, relit les entrées que chaque étape du sérialiseur vient d'écrire (des
entrées entières) ; ZSet / List : sommes calculées dans la section du T0. Côté reload :
`OxidArt::content_digest`, parcours de l'arbre construit, valeurs lues en place ; les clés
sautées (expirées depuis la save) ajoutent leurs termes depuis le décodage.

**Coût mesuré** (`examples/save_bench`, 2026-10-20) : reload de 885 k chaînes 111 ms dont
51 ms de condensé (57 ns/clé) ; 442 k hash d'un champ 91 ms dont 52 ms. Le parcours après
coup coûte des défauts de cache : ≈ +80 % sur le temps de reload. Arbitrage possible si c'est
trop : vérification optionnelle, ou condensé calculé pendant la construction (moins
indépendant du décodage).

- Valeur canonique : octets pour une chaîne, `i64 LE` pour un entier (**le type compte** :
  `Int` et `String "10"` ne donnent pas le même terme, DET1 en dépend pour `INCR`).
- Une somme est indépendante de l'ordre (les deux parcours n'ont pas à visiter les éléments
  dans le même ordre). Les clés expirées au T0 ne sont pas comptées (elles ne sont pas écrites).
- Au rechargement : calcul après le chargement, sur l'arbre ; **écart = refus de rejouer le
  journal et refus de démarrer**, avec un message qui dit quel fichier est en cause.

### 6.5 Manifeste

`appendonlydir/manifest`, texte, une directive par ligne, `#` commente :

```
# radixox aof manifest
version 1
replid 3f9a1c0e5b7d2f4a6c8e0b1d3f5a7c9e1b3d5f7a
base base.17.rxdb seq 120345 offset 9876543
incr journal.18.rxj
incr journal.19.rxj
```

- Écrit en entier dans `manifest.tmp`, `fdatasync`, `rename`, fsync du dossier.
- Les fichiers non cités sont des restes (crash pendant une rotation) : ignorés, supprimés au
  démarrage après un chargement réussi.
- `follow <replid>` (réplica avec AOF, §10.9) : l'histoire de la source suivie ; au
  démarrage, le serveur reprend en mode suivi à la fin de ses fichiers. `replid` reste
  l'identifiant des fichiers (celui de la position écrite dans la base).

---

## 7. Écriture du flux

### 7.1 Construction des blocs

- `Stream` (dans le cœur) : bloc en cours (tampon du pool), `seq`, `offset`, `last_now`,
  `replid`.
- `journal::finish` ajoute des commandes au bloc en cours. Bloc plein (1 MiB) → fermé (`CONT`
  sur le suivant). Fin de tour → fermé s'il n'est pas vide.
- Fermer un bloc : écrire l'en-tête (CRC calculé une fois), le mettre dans la **file des blocs
  fermés**, avancer `seq`/`offset`.

### 7.2 Un tampon, N+1 opérations (disque + réplicas)

- **Pool de tampons de 1 MiB**, alloués et **enregistrés** une fois (`register_buffers`) : un
  bloc fermé est soumis par `WRITE_FIXED` au segment et par `SEND_ZC` (ou `SENDMSG_ZC`, §10.4)
  à chaque réplica, **sans copie ni réencodage**.
- **Compteur de références** par bloc : `1` (disque, si l'AOF est actif) `+ nb réplicas qui ne
  l'ont pas encore entièrement envoyé` `+ 1` tant qu'il est dans le backlog de réplication
  (§10.5). Rendu au pool à 0. Un bloc n'est **jamais modifié** tant que son compteur n'est pas
  nul (même invariant que `sending` et le tampon d'écriture du BGSAVE).
- `SEND_ZC` libère le tampon à la **notification** (seconde CQE), pas à la première.
- Pas d'ordre imposé entre disque et réseau.

### 7.3 Écriture sur disque

- **Une écriture en vol** au plus (comme le BGSAVE) ; les blocs fermés s'enchaînent : une
  écriture peut couvrir plusieurs blocs consécutifs (plusieurs SQE liées, ou un `WRITEV`).
- Sur le worker fichiers si `RADIXOX_FILE_CPUS` est défini (`IOSQE_ASYNC`, RUNTIME_ARCH §8.2) :
  la copie dans le cache de pages et le fsync ne prennent pas le cœur.
- Partage avec le BGSAVE : un seul canal de fichiers en vol aujourd'hui (`K_FILE`,
  `Core::on_file`). Il faut **deux canaux** (dump, journal) avec chacun son `user_data`.

### 7.3bis Fait (étape 4)

- `exec/aof.rs::AofWriter` : machine à états sans I/O (comme `BgSave`) ; le cœur la pompe en fin
  de tour (`Core::end_turn` → `Op::JournalWrite`) et à chaque CQE d'écriture. Les blocs fermés
  sont **recopiés** dans un tampon d'écriture (4 Mio au plus par opération) : le pool de
  tampons partagés sans copie est l'étape 8.
- Second canal : `Op::JournalWrite` / `Op::JournalSync`, `Completion::JournalWrite` /
  `JournalSync`, `user_data` `K_JWRITE` / `K_JSYNC` ; `IOSQE_ASYNC` avec `RADIXOX_FILE_CPUS`.
- Préallocation du palier suivant par `fallocate` **synchrone**, une fois par 64 Mio (rapide sur
  ext4 : métadonnées seulement) ; à passer en `IORING_OP_FALLOCATE` si une mesure le demande.
- Arrêt (SIGINT / SIGTERM) : la `signalfd` est installée dès que l'AOF est actif ; le bloc en
  cours est fermé, tout ce qui reste est écrit et fsyncé d'une traite (`flush_sync`), puis la
  save d'arrêt si elle est demandée.
- **Écart avec Valkey, tranché (2026-10-21) : on le garde.** Ici une réponse peut partir
  avant que son bloc soit écrit dans le cache de pages (bloc fermé en fin de tour, écriture
  asynchrone) ; Valkey fait son `write` avant d'envoyer les réponses, si bien qu'un crash du
  processus n'y perd rien d'acquitté. Ici, un crash du processus peut perdre les écritures
  acquittées du dernier tour (millisecondes). Décision : `everysec` ne promet qu'une perte
  bornée (≈ 1 s, ou `RADIXOX_AOF_SYNC_MB` d'écritures), rien de plus ; qui veut « rien
  d'acquitté perdu » prend `always`. Le fsync part chaque seconde **ou dès que l'écrit non
  fsyncé atteint `RADIXOX_AOF_SYNC_MB`** (§7.4).
- **Essayé et abandonné (2026-10-21) : retenir les réponses d'`everysec` / `no` jusqu'au
  `write`** (la garantie de Valkey contre un crash du processus). Mesuré : en pipeline 16 avec
  les réécritures automatiques, −25 % et p99.9 2 ms → 28 ms. Cause, vue par le `wchan` des
  workers io-wq : un `write` bufferisé attend le journal ext4 (`do_get_write_access`,
  `wait_transaction_locked` : commit en cours, déclenché par un fsync), la page en cours
  d'écriture (`folio_wait_bit`) ou la file du disque (`blk_mq_get_tag`) ; 10–130 ms
  couramment, jusqu'à 1,6 s quand une réécriture supprime ses anciens fichiers. Valkey a le
  même problème : pendant un fsync en cours, il reporte son `write` jusqu'à 2 s et répond
  quand même. Écrire dans le segment suivant sans attendre le fsync de l'ancien (rotation) n'y
  changeait rien. Le travail est dans un `git stash` (« option 1 … abandonnées »).

### 7.4 Modes de fsync (`RADIXOX_APPENDFSYNC`)

| Mode | Écriture | fsync | Réponses |
|---|---|---|---|
| `no` | dès qu'un bloc est fermé | jamais (le noyau) | immédiates |
| `everysec` (défaut) | idem | `fdatasync` toutes les secondes (timer) ou dès que l'écrit non fsyncé atteint `RADIXOX_AOF_SYNC_MB` (32 Mio par défaut), sur io-wq ; jamais deux en vol | immédiates, avant même l'écriture (§7.3) |
| `always` | idem, **write + fsync liés** (`IOSQE_IO_LINK`) | un seul en vol ; les blocs fermés pendant ce temps partent dans le suivant | retenues jusqu'au fsync qui les couvre (§7.5) |
| `continuous` | par cycles : tout ce qui attend, puis le fsync lié à la dernière écriture (`IOSQE_IO_LINK`) ; **rien pendant un fsync** | un cycle en vol ; le suivant part dès `RADIXOX_AOF_CYCLE_MIN_KB` en attente (4 Kio), ou après `RADIXOX_AOF_CYCLE_MS` (10 ms) pour un reste plus petit | immédiates |

`continuous` (2026-10-21) : perte bornée comme `everysec`, mais la borne est d'environ deux
cycles au lieu d'une seconde ; les cycles se calibrent sur le disque (disque rapide : petits
lots, fsync rapprochés ; disque lent : gros lots). Aucun `write` ne chevauche un fsync du
fichier : un `write` pendant un fsync attend le commit du journal ext4 et le rallonge (§7.3,
mesuré). Prix : un `kill -9` perd ce qui s'est accumulé pendant le fsync en cours (en
mémoire, pas encore dans le cache de pages). Le seuil de 4 Kio évite de réécrire la même page
partielle à chaque fsync sous faible trafic (usure). Un cycle enchaîne plusieurs écritures
(`WRITE_MAX` = 4 Mio chacune) et ne lie le fsync qu'à la dernière, au plus 64 Mio par cycle :
sinon le journal plafonnerait à 4 Mio par fsync. Écriture partielle : le fsync lié revient
`-ECANCELED`, le cycle reprend le reste. `INFO aof_fsyncs` compte les fsync réussis.

`everysec` : si le fsync précédent dure plus de 2 s, Valkey retarde les écritures ; ici les deux
plafonds du §7.6 (octets et temps) jouent ce rôle sans bloquer la boucle.

### 7.5 Commit groupé (`always`) et marquage des réponses

- Deux compteurs : `written` (offset de fin du dernier bloc fermé, côté mémoire) et `durable`
  (offset couvert par le dernier fsync terminé).
- Pendant l'exécution, chaque réponse reçoit la marque `m = offset de fin du flux après sa
  commande` **si une écriture non durable existe** (`written > durable` ou bloc en cours non
  vide) ; sinon pas de marque.
  - une écriture est marquée par son propre bloc ;
  - **une lecture est marquée aussi** : elle a pu voir une valeur pas encore durable ; si on
    répondait et que le serveur plantait, le client aurait lu une donnée perdue.
- Structure par connexion (`ConnOut`) : `holds: VecDeque<(usize /*fin de la réponse dans out*/,
  u64 /*marque*/)>`. `flush()` n'envoie que jusqu'au premier `hold` dont la marque est
  `> durable`. Ordre des réponses d'une connexion conservé.
- CQE du fsync → `durable` avance → les connexions concernées redeviennent `dirty`.
- Le même mécanisme sert à `WAIT` et à la réplication synchrone (§10.6) : la condition de sortie
  devient `marque ≤ min(durable, offset acquitté par N réplicas)`.
- **Fait (étape 6)** : `ConnOut::holds` = `(début de la réponse dans out, marque)`, la marque
  étant `Stream::end_mark()` (fin des blocs fermés, ou position dans le bloc en cours : un fsync
  couvre des blocs entiers, donc `durable ≥ marque` ⇔ la commande est durable). Posée dans
  `exec_window` après chaque commande, et au `unpark` d'un job, si `marque > durable`.
  `send` n'envoie que le préfixe libéré (`ConnOut::sendable`) ; `Core::release_held` remet les
  connexions concernées en sale à chaque CQE de fsync. En `always`, l'écrivain soumet un fsync
  dès qu'il y a du non-durable et qu'aucun n'est en vol (pas de lien `IOSQE_IO_LINK` en v1 :
  écriture puis fsync, deux allers-retours io-wq) ; erreur d'écriture ou de fsync → `exit(1)`.
  Le même `release_upto` pourra rendre `written` au lieu de `durable` en `everysec` (§7.3bis).
- Coût fixé par le disque : ~20–100 µs par fsync sur NVMe avec protection contre les coupures
  (PLP), ~1–5 ms sur un SSD grand public (vidage de son cache). Le regroupement se fait entre
  connexions : pipeline ou non, tout ce qui arrive pendant un fsync part dans le suivant.

### 7.6 Disque trop lent : plafond

- Au-delà de `RADIXOX_AOF_MAX_PENDING_MB` (défaut 4 depuis le 2026-10-28 : deux tampons de
  2 Mio, MEMORY_ARCH §10.5 ; SET pipeliné + AOF −1 à −3 % contre 64, dans le bruit) de blocs fermés non écrits, **les
  écritures des clients sont parquées** (la connexion attend, comme un job) ; les lectures
  continuent ; reprise quand le retard repasse sous la moitié.
- **Plafond en temps (2026-12-26, bug 26 de l'audit)**, `everysec` et `continuous` : quand une
  écriture acceptée n'est toujours pas durable après `LOSS_MAX` = 3 s (1 s de timer + 2 s
  d'attente du disque), les suivantes sont parquées de la même façon jusqu'à ce que le durable
  rattrape. C'est l'âge du retard qui compte (`AofWriter::late`), pas la durée du fsync : une
  écriture ou une rotation qui traîne compte aussi. Le plafond en octets ne suffisait pas : il
  ne voit que ce qui n'est pas **écrit**. Tests : `slow_fsync_parks_writers_until_it_ends`,
  `healthy_or_unpromised_fsync_never_parks_writers`.

### 7.7 Erreurs d'écriture

- `everysec` / `no` : `aof_last_write_status:err`, écritures refusées
  (`-MISCONF Errors writing to the AOF file: <erreur>`), nouvel essai chaque seconde depuis le
  dernier octet écrit avec succès ; retour à `ok` au premier succès.
- fsync en échec en `everysec` (fait) : jamais réessayé (cache de pages dans un état inconnu),
  `aof_last_fsync_status:err`, écritures refusées jusqu'au redémarrage (la réécriture de
  l'étape 5 pourra en sortir avec une nouvelle base).
- `always` : write ou fsync en échec → **arrêt du processus** (log puis `exit(1)`), comme
  Valkey : des réponses retenues ne peuvent plus être garanties, et un fsync raté laisse le
  cache de pages dans un état inconnu (on ne réessaie jamais un fsync en échec).
- `ENOSPC` à la préallocation d'un palier : même traitement qu'une erreur d'écriture.

---

## 8. Coupure, réécriture, rotation

Avec l'AOF actif, **tout BGSAVE est une réécriture** : il produit une nouvelle base et coupe le
journal (D11). Les règles de save automatique (`RADIXOX_SAVE`) et
`auto-aof-rewrite-percentage` déclenchent la même chose ; `BGREWRITEAOF` est un alias de
`BGSAVE` dans ce mode. `SAVE` (bloquante) fait une réécriture synchrone.

### 8.1 Coupure exacte

1. Au T0 (dans `finish_frame` du `BGSAVE`, ou au début du tour pour une save automatique) :
   **fermer le bloc en cours avec le drapeau `CUT`** (même vide). Toutes les commandes
   exécutées avant le T0 sont dans les blocs `≤ base_seq = seq de ce bloc` ; celles d'après,
   même dans le même tour, dans les suivants (même `now`, `CONT` si c'est le même tour).
2. Fermer le segment courant `journal.N.rxj` à ce bloc et ouvrir `journal.N+1.rxj`.
3. Le dump est écrit avec `base_seq`, `base_offset`, `replid` (§6.3), sous le nom
   `base.<N+1>.rxdb.tmp`.

### 8.2 Ordre sacré de publication

1. Base : écritures, `fdatasync`, `rename` en `base.<N+1>.rxdb`, fsync du dossier.
2. Manifeste : `base` = la nouvelle, `incr` = `journal.N+1…` ; `manifest.tmp`, `fdatasync`,
   `rename`, fsync du dossier.
3. **Seulement ensuite** : supprimer l'ancienne base et les segments `≤ N`.

Crash entre 1 et 2 : l'ancien manifeste reste valide. Il cite l'ancienne base et tous les
segments, `journal.N+1` compris, puisque §8.3 l'y a ajouté dès son ouverture : le rejeu passe
par `journal.N` puis `journal.N+1`, rien n'est perdu, et la nouvelle base est un reste ignoré.
Crash entre 2 et 3 : ancienne base et anciens segments en trop, non cités, supprimés au
démarrage.

### 8.3 Ouverture d'un segment

Ouvrir `journal.N+1.rxj` = le créer, le préallouer, l'ajouter au manifeste (réécriture complète,
`rename`, fsync du dossier) **avant** d'y écrire le premier bloc. Ainsi le manifeste cite
toujours tous les segments qui contiennent des blocs, quelle que soit l'étape du crash.

### 8.4 Déclenchement automatique

`RADIXOX_AUTO_AOF_REWRITE_PERCENTAGE` (100) et `RADIXOX_AUTO_AOF_REWRITE_MIN_SIZE` (64 MiB) :
réécriture quand la taille des segments depuis la dernière base dépasse `min_size` et
`pourcentage × taille de la base`. Vérifié avec le timer des saves automatiques.

### 8.4bis Fait (étape 5)

- `Core::start_bgsave` (commande `BGSAVE` / `BGREWRITEAOF` dans `finish_frame`, règle de save
  automatique, seuil du §8.4 vérifié par le timer d'une seconde) appelle
  `AofWriter::begin_rewrite` : `Stream::cut` ferme le bloc en cours avec `CUT` (même vide, au
  `now` du tour) ; la cible du BGSAVE devient `base.<N+1>.rxdb` avec la position du `CUT`
  (`persist::Target`, `BgSave::start(.., target)`).
- Rotation (`AofWriter`, sans I/O) : l'écrivain ne prend plus de bloc au-delà de la frontière ;
  une fois le segment écrit jusqu'à elle, **fsync dans tous les modes**, `no` compris (sinon une
  coupure de courant pourrait laisser N déchiré et N+1 valide : refus de démarrer) ; puis
  `set_len` à la fin logique, création et préallocation de `journal.<N+1>.rxj`, manifeste qui
  le cite, et l'écriture reprend. Ces appels système étaient synchrones, « une fois par
  réécriture » : la mesure a montré qu'ils faisaient exploser le p99.99. Ils passent
  désormais hors de la boucle (§8.6).
- Fin du BGSAVE réussie : la base est publiée (manifeste `base.<N+1>` + segments ≥ N+1, puis
  suppression des fichiers non cités) dès que la rotation est finie ; en échec, rien (l'ancien
  manifeste cite déjà le nouveau segment). Une base publiée lève une erreur de fsync
  antérieure.
- Écarts assumés : `SAVE` (bloquante) écrit toujours `dump.rxd`, ce n'est pas une réécriture
  (snapshot autonome, comme le `SAVE` de Valkey avec l'AOF actif) ; à l'arrêt avec l'AOF, pas de
  save par défaut (le flux est complet ; `RADIXOX_SAVE_ON_EXIT=1` la force) ; les blocs qui
  suivent un `CUT` dans le même tour ne portent pas `CONT` (drapeau informatif) ;
  `BGREWRITEAOF` sans AOF répond une erreur.

### 8.5 Interaction avec les jobs

- `UNLINK prefix*` ou `FLUSHDB` journalisés au départ, T0 posé pendant leur libération : le
  dump voit le sous-arbre déjà détaché (invisible), cohérent avec le flux (la commande
  précède la coupure).
- Écrivains parqués (plafond §7.6, futurs verrous) : journalisés quand ils **s'exécutent**.
  L'ordre du flux est l'ordre d'exécution.

### 8.6 Opérations de fichier hors de la boucle (2026-10-21)

**Constat.** `bench_compare.sh` avec `AOF=everysec SAVE="3600 1 300 100 60 10000"` (YCSB,
5 M clés) : p99.99 de lecture 3,7 ms contre 1,4 ms chez Valkey, et dans les logs, un
BGSAVE dont le démarrage a pris 457 ms (la création synchrone du fichier temporaire pendant
que le disque écrivait un journal de 1,6 Go). Mesure ciblée (RadixOx seul, 1 M clés de
100 o, memtier 1:1, 100 clients, 25 s, `strace --seccomp-bpf` sur les appels fichier) :

| | débit | p99 | p99.9 | p99.99 | max |
|---|---|---|---|---|---|
| sans persistance | 260 k ops/s | 0,51 ms | 0,62 ms | 0,79 ms | 2,6 ms |
| AOF `everysec` + règles de save, avant | 227 k ops/s | 0,77 ms | 1,14 ms | 5,44 ms | 20,1 ms |

Tous les appels lents venaient du thread de la boucle (le binaire n'en a pas d'autre) :
`unlink` de l'ancien journal à chaque réécriture (9 à 14 ms), `fdatasync` du manifeste et
`fsync` du nouveau segment et du dossier (2 à 23 ms). Chacun gèle tous les clients.
`open` avec création, `fsync`, `fallocate`, `rename`, `unlink` n'ont pas de forme non
bloquante : on ne peut pas les rendre rapides sur la boucle, seulement les faire ailleurs.
Valkey fait de même avec ses threads bio (fsync, fermeture et suppression des anciens
fichiers) et ses enfants forkés.

**Mécanisme** (`exec/fs_task.rs`). Un `FsTask` est une suite d'étapes (`open`, `fallocate`,
`fsync`/`fdatasync`, `pwrite`, `ftruncate`, `rename`, `unlink`, `close`), arrêtée à la
première erreur. Le cœur en soumet une étape à la fois (`Op::Fs { id }`, l'étape se lit
par `Core::fs_step`) ; la couche io_uring la traduit en SQE avec `IOSQE_ASYNC` (worker
io-wq, sur `RADIXOX_FILE_CPUS` s'il est réglé) ; le CQE (`Completion::Fs`) fait passer à la
suivante. Le faux noyau des tests et l'arrêt du serveur exécutent les mêmes étapes par
appels bloquants (`FsTask::run_blocking`). Trois files, une étape en vol par file, les
suites d'une file dans l'ordre de leur demande :

- `Aof` : création du segment suivant d'une rotation (`ftruncate` de l'ancien à sa fin
  logique, `unlink` d'un reste, `open(O_EXCL)`, `fallocate`, `fsync`), puis manifeste
  (temporaire au nom unique `manifest.<génération>.<n>.tmp`, `fdatasync`, `rename`, fsync du
  dossier) ; publication d'une base ; marque `follow`. L'écrivain (`AofWriter::next_fs`)
  construit chaque suite au moment de partir, depuis son manifeste courant, une à la fois ;
- `Save` : création du fichier temporaire d'un BGSAVE, puis `rename` et fsync du dossier ;
- `Trash` : suppression des fichiers que le manifeste ne cite plus (la liste est faite par
  `aof::unlisted` au retour de la publication).

**Conséquences.**
- Pendant la création du segment suivant, la suite du flux attend en mémoire (bornée par
  `RADIXOX_AOF_MAX_PENDING_MB`, §7.6) ; les réponses ne l'attendent pas (sauf `always`).
- Le DFS d'un BGSAVE commence sans attendre son fichier ; un morceau plein attend la
  création. Une erreur de création (dossier en lecture seule…) arrive **après** la réponse
  « Background saving started », comme chez Valkey (l'enfant forké échoue après) : le
  statut passe à `err`, `MISCONF` ensuite.
- Réplica avec AOF : la fin d'une synchronisation (qui refait les fichiers par `rebase_aof`)
  attend qu'aucune suite de la file `Aof` ne soit en cours. Le dump et les blocs reçus sont
  fsyncés hors de la boucle (file `Sync`) pendant le chargement et le rejeu.
- Arrêt : la boucle attend la fin des suites en cours (`finish_fs`), puis `flush_sync` mène
  une rotation restante et la publication d'une base déjà écrite à leur terme, d'une traite.

**Reste synchrone sur la boucle**, mesuré négligeable ou assumé : `fallocate` d'un palier de
64 Mio (< 1 ms mesuré), lecture du dossier et `stat` de la base à la publication, démarrage
et arrêt, `rebase_aof` (renommages, fsync des derniers blocs reçus) et l'écriture des données
d'une synchronisation sur un réplica (cache de pages), suppression du
temporaire d'un BGSAVE abandonné.

**Après** : à mesurer machine au repos (le run de vérification a tourné avec un jeu actif,
débit faussé) ; sous `strace`, plus aucun appel fichier lent sur la boucle pendant le service.

---

## 9. Reprise au démarrage

1. `appendonlydir/manifest` absent et AOF actif : démarrer depuis `dump.rxd` s'il existe (ou
   vide), puis **faire immédiatement une réécriture** (création de la base et du premier
   segment), comme Valkey qui crée son AOF au premier démarrage.
2. Lire le manifeste ; `version` connue, sinon refus.
3. Charger la base (chemin `load_at_startup`) ; vérifier le CRC puis le **condensé** (§6.4).
4. Rejouer chaque segment cité, dans l'ordre, bloc par bloc :
   - valider le bloc (§6.1) ; `seq` du premier bloc après la base = `base_seq + 1` ;
   - `version` du bloc différente de celle du binaire et non déclarée compatible : **refus de
     démarrer**, message : faire `BGREWRITEAOF` avec l'ancienne version avant la montée ;
   - `art.set_now(bloc.now)`, puis chaque commande de la charge par l'exécuteur normal, avec un
     client interne authentifié, sans réponse, sans journalisation (on ne réécrit pas ce qu'on
     relit) ;
5. **Bloc invalide** (2026-12-26, bug 21) : on garde tous les blocs d'avant, jamais un bloc d'après.
   Le reste du segment est examiné (`scan_rest`, trous de la préallocation sautés) :
   - un bloc intact plus loin dit durable un offset au-delà de la zone abîmée, ou un autre segment
     suit : **corruption**, refus de démarrer ;
   - sinon, **coupure normale** : en `everysec`, le disque peut avoir gardé un bloc et pas celui
     d'avant. Reprise, avec un avertissement. Même chose quand le bloc perdu n'est que des zéros
     (pris avant pour une fin normale, sans rien dire).
   `RADIXOX_AOF_LOAD_TRUNCATED` : `yes` (défaut) ; `no` refuse aussi la coupure ; `force` accepte la
   corruption. Avant toute troncature, la fin est copiée dans `<segment>.damaged-<octet>`
   (segments suivants : `.damaged-0`), que le serveur ne supprime jamais.
   Bloc intact mais incohérent (segment manquant, autre histoire) : toujours refusé.
   - **Réplica** : ses blocs sont ceux de la source, leur champ `durable` parle du disque de la
     source. Il ne prouve rien tant que le manifeste dit `follow` ; après une promotion, la ligne
     `local <offset>` du manifeste dit à partir d'où les blocs sont les siens.
   - Limite : sans bloc intact après, une corruption passe pour une coupure ; et le dernier bloc
     n'affirme que ce qui était durable à sa fermeture (en `everysec`, environ 1 s de retard).
   Le dernier segment est toujours ramené à sa fin
   logique (`set_len`) ; le prochain palier est préalloué à l'écriture.
6. Reprendre `replid`, `seq`, `offset`, `last_now` ; l'horloge réelle reprend avec
   `max(last_now, horloge)`.
7. Supprimer les fichiers non cités.

---

## 10. Réplication

### 10.1 Modèle : le primaire pousse, le réplica « suit »

- Le **primaire** se connecte au réplica **comme un client normal** (TCP, `AUTH` si le réplica a
  un mot de passe) et lui envoie des commandes RESP. Pas de protocole à part.
- Le **réplica** est un serveur RadixOx ordinaire. Il ne sait qu'il est réplica que par un
  **mode « suivi »**, dans lequel il entre à la première commande de réplication reçue d'une
  connexion authentifiée. Ce mode change trois choses, et seulement trois :
  1. **horloge pilotée** : `art.now` = `now` du dernier bloc appliqué ; le `tick` local est
     ignoré ; l'évicteur ne supprime que ce qui est expiré à ce `now` (DET2, §4) ; les lectures
     d'autres clients **masquent** une clé expirée selon l'horloge locale sans la supprimer ;
  2. **écritures des autres clients refusées** : `-READONLY You can't write against a read only
     replica.` (texte de Valkey) ; lectures servies ;
  3. **une réponse par bloc**, qui sert d'acquittement (pas de réponse par commande).
- **Promotion** : `REPLICAOF NO ONE` sort du mode : horloge locale (monotone depuis le dernier
  `now`), écritures acceptées, **nouveau `replid`**, `seq` continue.
- Configuration (règles de save, fichiers, mots de passe…) : **propre à chaque nœud**, jamais
  répliquée.

### 10.2 Commandes

Côté **source** (le primaire, ou un réplica qui chaîne) :

| Commande | Effet |
|---|---|
| `REPLICATE <host> <port> [AUTH <pass>]` | ajoute une cible : connexion, synchronisation (§10.3), puis flux ; reconnexion automatique toutes les secondes en cas de coupure |
| `REPLICATE STOP <host> <port>` | retire la cible |
| `RADIXOX_REPLICATE="h1:p1,h2:p2"` | cibles au démarrage |

Côté **cible** (réservées à la réplication ; refusées hors connexion authentifiée) :

| Commande | Réponse | Effet |
|---|---|---|
| `RXHELLO <replid> <époque> <horloge> <maxmemory> [<ancien replid> <seq>]` | `:<seq>` si la cible suit cette histoire ou son début (dernier `seq` appliqué), sinon `:-1` | la connexion devient la source ; adopte la nouvelle histoire (§17.3) |
| `RXLOAD BEGIN <seq> <offset>` | `+OK` | une synchronisation commence, coupée après ce bloc ; jette la précédente si elle n'était pas finie |
| `RXLOAD DATA <morceau>` | `+OK` | morceau du dump, gardé dans un fichier ; des `RXBLOCK` peuvent venir entre deux |
| `RXLOAD END <taille>` | `+OK` ou erreur, **à la fin du chargement** | vide la base, charge le dump (CRC et condensé vérifiés), rejoue les blocs reçus, adopte `replid`/`seq`/`offset`, entre en mode suivi |
| `RXBLOCK <bloc>` | `:<seq>` (acquittement, voir 10.6) | valide le bloc (§6.1, continuité `seq`), `art.set_now(now)`, applique la charge, entre en mode suivi si besoin |
| `REPLICAOF NO ONE` | `+OK` | promotion |

`<bloc>` est un **bulk string dont le contenu est exactement le bloc du disque**. Envoi sans
copie : `SENDMSG(_ZC)` avec deux iovecs, le préfixe RESP (`*2\r\n$7\r\nRXBLOCK\r\n$<n>\r\n`, petit
tampon propre à l'envoi) puis le tampon partagé du bloc, puis `\r\n`.

### 10.3 Synchronisation

1. La source envoie `RXHELLO <son replid>`.
2. Réponse `:<s>` avec `s` dans le backlog (§10.5) : **reprise partielle**, envoi des blocs
   `s+1…`.
3. Sinon **synchronisation complète** : BGSAVE (une réécriture si l'AOF est actif, sinon un dump
   dans un fichier), `RXLOAD` du dump, et **en même temps** les blocs `base_seq+1…`, dès la
   coupure de la save (§17.4).

### 10.4 Envoi : zéro copie, chiffrement

- `SEND_ZC` / `SENDMSG_ZC` sur le tampon enregistré du bloc : intéressant ici (gros blocs, vraie
  carte réseau ; en loopback le noyau recopie de toute façon).
- **kTLS** (cible de production) : le noyau chiffre pendant l'envoi ; on soumet toujours le
  même tampon en clair, le modèle tient (une copie de chiffrement par réplica, faite par le
  noyau, sauf déchargement matériel).
- **TLS en espace utilisateur** (rustls) : un chiffré par réplica ; le disque garde le tampon
  partagé. À éviter pour la réplication.
- Rattrapage d'un réplica dont les blocs ne sont plus en mémoire mais encore dans les segments :
  `splice` depuis le segment.

### 10.5 Backlog et réplica lent

- Backlog = les derniers blocs fermés gardés en mémoire (compteur de références, §7.2), jusqu'à
  `RADIXOX_REPL_BACKLOG_MB` (défaut 64).
- Un réplica qui retient des blocs au-delà de `RADIXOX_REPL_MAX_LAG_MB` (défaut 256, le
  `client-output-buffer-limit replica` de Valkey) est déconnecté ; il repassera par §10.3.
  Depuis le 2026-10-28, ce plafond ne vaut plus que pendant une synchronisation complète
  et jusqu'à ce que le réplica ait rattrapé ; **en ligne**, c'est
  `RADIXOX_REPL_ONLINE_LAG_MB` (défaut 6 : trois tampons de 2 Mio, MEMORY_ARCH §10.5) plus
  le plus gros bloc poussé (une seule grosse écriture ne déconnecte personne). Test :
  `online_replica_too_slow_is_dropped`.

### 10.6 Acquittements, `WAIT`, réplication synchrone

- La réponse `:<seq>` à `RXBLOCK` est l'acquittement : la source tient pour chaque réplica
  l'offset acquitté (`offset` de fin du bloc `seq`).
- `WAIT <n> <timeout>` : la connexion est parquée jusqu'à ce que `n` réplicas aient acquitté
  l'offset de sa dernière écriture (ou le délai).
- `RADIXOX_MIN_REPLICAS_TO_WRITE=n` : marquage du §7.5 avec la condition
  `marque ≤ min(durable, n-ième plus grand offset acquitté)`. Le fsync groupé et la réplication
  synchrone sont **le même mécanisme**.

### 10.7 Chaînage et AOF du réplica

- Un réplica en mode suivi peut lui-même `REPLICATE` : il retransmet les blocs **tels que
  reçus** (mêmes octets, même `replid`).
- Un réplica avec l'AOF actif écrit les blocs reçus **tels quels** dans son journal : journaux
  identiques octet pour octet.

### 10.8 Basculement

Opérateur ou orchestrateur, sur le réplica choisi : `REPLICAOF NO ONE`, puis `REPLICATE` vers
les autres. Ils prennent la nouvelle histoire par une reprise partielle s'ils ne sont pas en
avance sur le promu, sinon par une synchronisation complète (§17.3).

### 10.9 Fait (étape 7)

Code : `radixox/src/uring/core/repl.rs` (source et cible, `impl Core`), `Op::Connect` /
`Completion::Connect` (la couche io_uring crée le socket, l'installe dans le slot comme un
accept, puis `IORING_OP_CONNECT`), `Stream::tap` (chaque bloc fermé, partagé par `Rc` entre
l'écrivain de l'AOF et la réplication), `journal::apply_into`.

- **Source.** Chaque cible est un lien : une connexion du cœur (`ConnOut::link`) dont les
  réponses sont lues par `link_replies`, jamais exécutées. États : `Down` (nouvel essai chaque
  seconde, erreur journalisée une fois), `Connecting`, `Hello`, `WaitSave`, `Loading`,
  `Online`. Le flux est créé au premier `REPLICATE` s'il n'existe pas (sans AOF il ne garde
  rien hors du backlog : `Stream::keep = false`). À chaque fin de tour, les blocs fermés vont
  au backlog (`RADIXOX_REPL_BACKLOG_MB`) et à chaque lien en ligne (`RXBLOCK`, octets du
  disque), y compris celui qui synchronise, dès la coupure de son dump. Lien qui retient plus de
  `RADIXOX_REPL_MAX_LAG_MB` de sortie : coupé.
- **Synchronisation complète.** Un BGSAVE lancé pour les cibles en attente (ou à la fin de
  celui en cours) : avec l'AOF c'est une réécriture (base `base.N.rxdb`), sans AOF le dump
  `dump.rxd`, coupé dans le flux comme une réécriture (sa position est dans l'en-tête v2).
  Le fichier est ouvert à la fin du BGSAVE (une réécriture suivante peut le supprimer, le fd
  reste lisible) et envoyé par morceaux de 1 Mio, au rythme de l'envoi (4 Mio en attente au
  plus), entre les blocs ; puis `RXLOAD END`.
- **Cible.** `RXHELLO` lie la connexion (une seule source à la fois) ; `RXLOAD` écrit le dump
  dans `RADIXOX_DIR/replica-sync.rxdb.tmp` et les blocs reçus avec lui dans
  `replica-sync.rxj.tmp`, puis à `END` : BGSAVE local abandonné, arbre vidé, dump chargé (CRC et
  condensé exigés) puis blocs rejoués, par tranches (§17.4), mode suivi au dernier. `RXBLOCK` : bloc
  validé (`read_block` : CRC, continuité), `now` posé, charge appliquée ; une charge
  inapplicable fait oublier l'histoire (prochaine connexion : dump). Les libérations de
  FLUSHDB / `UNLINK prefix*` qui ne peuvent pas se faire tout de suite (BGSAVE du réplica)
  partent en fond (`apply_into`), les clés disparaissent tout de suite.
- **Mode suivi** : horloge des blocs (`Core::tick` et `set_wall` ignorés), écritures des
  clients refusées (`-READONLY`), lectures servies.

Écarts avec §10.1–10.8 (décidés pendant l'étape, à reprendre si besoin) :

- **`RXLOAD BEGIN` / `DATA` / `END`** au lieu d'une seule
  bulk string : une bulk string est bornée à 512 Mio (`MAX_BULK_LEN`) et la cible devrait
  tout garder en mémoire.
- **`RXTICK <now>`** (nouveau) : chaque seconde, la source envoie aux cibles en ligne son
  `now` (le plus grand posé, ≤ celui des blocs suivants) ; sans écriture, le réplica fait
  quand même expirer ses clés. Les lectures du réplica voient donc l'horloge de la source à
  1 s près ; le masquage par l'horloge locale (§10.1, point 1) n'est pas fait.
- **`replid` propre au processus** (`Core::replid`), nouveau à chaque démarrage et à chaque
  promotion, distinct de celui du manifeste de l'AOF ; la cible adopte celui du `RXHELLO`
  (pas celui de l'en-tête du dump). Raison : un primaire `everysec` tué peut perdre la fin de
  son flux qu'un réplica a déjà reçue ; avec le même `replid`, de nouveaux blocs aux mêmes
  `seq` passeraient pour la suite. Prix : synchronisation complète après tout redémarrage du
  primaire (comme Valkey sans `repl-diskless`).
- **Un promu refuse de redevenir réplica**, sauf d'une époque plus récente (§17.3) : sinon
  l'ancien primaire, encore configuré, l'écraserait à sa prochaine reconnexion.
- Réplica avec AOF et chaînage : refusés dans un premier temps, faits ensuite (paragraphe
  suivant).
- **Copies** : les blocs sont recopiés dans la sortie de chaque lien, le dump est lu par
  `pread` synchrone (1 Mio par morceau, depuis le cache de pages) ; zéro copie et `splice` :
  étape 8. La résolution du nom de la cible est synchrone, à chaque essai (une IP en pratique).
- Pendant le chargement, la cible répond `-LOADING` à tout ce qui touche les clés, comme Valkey ;
  `PING`, `INFO`, `CONFIG`, Pub/Sub et l'arrêt passent.
- Un bloc de plus de 512 Mio (une seule commande énorme) ne passe pas en `RXBLOCK`.
- `DEBUG DIGEST [at]` (nouveau) : condensé du contenu (§6.4) des clés vivantes à `at` ; sert
  aux tests à comparer deux serveurs.

**`WAIT` (étape 8)** : chaque connexion retient la marque (§7.5) de sa dernière écriture
journalisée (`ConnOut::write_mark`). `WAIT n timeout` répond tout de suite si `n` cibles en
ligne ont acquitté jusqu'à cette marque (offset de fin du bloc acquitté, ou de la coupure
d'un dump une fois `RXLOAD END` acquitté) ; sinon la connexion est parquée (`repl_wait`, comme
`aof_wait` : ses octets attendent dans `rx`) et réveillée à chaque acquittement ou à son
échéance (`Timer::Wait`), avec le nombre de cibles qui ont la marque. `WAIT 1 0` sans réplica
attend sans fin, comme Valkey ; sur un réplica : refusé. Une connexion parquée (job, AOF,
`WAIT`) envoie maintenant ses réponses déjà prêtes au lieu d'attendre la fin du parquage.
Test : `wait_counts_acknowledged_replicas` (fil bloqué : réponse au délai), `WAIT` mêlé au flux
aléatoire de `replica_follows_random_traffic_across_cuts`, et dans
`replica_survives_kill9_and_converges`.

**Réplica avec AOF et chaînage (§10.7).** En mode suivi, le flux du réplica
(`Stream::follow`) prend les blocs reçus tels quels (`push_raw`, mêmes octets, même
numérotation) : l'écrivain de l'AOF les écrit, les cibles d'un réplica qui chaîne les
reçoivent par le même `tap`. Une coupure (réécriture locale, synchronisation d'un réplica
chaîné) n'ajoute pas de bloc : elle se fait après le dernier bloc reçu.

- Fin d'une synchronisation sur un réplica avec AOF : le dump reçu, fsyncé, devient
  `base.N.rxdb`, le fichier des blocs reçus avec lui son segment (rien n'est écrit deux fois),
  manifeste marqué `follow` ; les anciens fichiers sont supprimés et un
  nouvel écrivain prend la suite. L'ancien peut avoir une écriture ou un fsync en vol : il est
  gardé jusqu'à son CQE, reconnu par une **génération** (`AofWriter::generation`, portée par
  `Op::JournalWrite` / `JournalSync` dans le champ slot du `user_data`). Les réponses retenues
  (`always`) de l'ancienne histoire sont libérées.
- Le BGSAVE local abandonné par `RXLOAD END` a pareil son opération de fichier en vol : chaque
  BGSAVE a un numéro (`BgSave::id`, dans `Op::FileWrite` / `FileSync`), un BGSAVE abandonné
  est gardé jusqu'à son CQE (avant, `abort_bgsave` ne servait qu'à l'arrêt du processus).
- `RXBLOCK` sur un réplica avec AOF en retard sur son disque (`RADIXOX_AOF_MAX_PENDING_MB`) :
  la connexion de la source attend comme un écrivain (§7.6) ; en `always`, l'acquittement
  `:seq` attend le fsync du bloc (`WAIT` compte alors des blocs durables sur le réplica).
- Redémarrage : un manifeste marqué `follow` remet le serveur en mode suivi (lecture seule
  tout de suite, horloge du dernier bloc) ; la source le retrouve à sa position et reprend dans
  son backlog (reprise partielle, pas de dump).
- Chaînage : un réplica fait `REPLICATE` ; il annonce l'histoire qu'il suit (`RXHELLO <replid
  suivi>`) et retransmet blocs et `RXTICK`. Quand il recharge un dump, ses cibles sont coupées
  (elles repartent d'un dump de sa nouvelle position). Promotion d'un réplica du milieu : ses
  cibles continuent (même numérotation, ses écritures à la suite). Un cycle de `REPLICATE`
  (A → B → A) n'est pas détecté.
- Le cœur a un dossier de dumps (`Config::dir`, défaut `RADIXOX_DIR`) : les tests font tourner
  plusieurs serveurs dans un processus, chacun le sien.

Tests : `replica_with_aof_restarts_as_replica` (fichiers du réplica ≡ état servi, redémarrage
en réplica, reprise partielle), `chained_replicas_follow_the_primary` (primaire → réplica
avec ou sans AOF → réplica, coupures des deux fils, 600 graines vertes) ; `tests/replication.rs`
: `replica_with_aof_resumes_after_kill9`, `chain_of_three_converges`.

Bugs d'oxidart trouvés par le test 7 (corrigés à part : e46b808, 143f5a2) : l'évicteur pouvait
tirer un nœud d'un sous-arbre détaché pas encore libéré, et FLUSHDB pendant la libération d'un
`UNLINK prefix*` faisait décompter deux fois ses clés.

Tests : `uring/tests.rs` (deux faux noyaux reliés par un fil simulé, `Pair`) :
`replica_follows_random_traffic_across_cuts` (flux aléatoire de tous types, TTL, horloge du
réplica décalée de ±1 h, coupures du réseau, BGSAVE des clients ; 3000 graines vertes,
`URING_SEEDS`), `replica_resumes_from_backlog_or_resyncs`, `promotion_and_second_source`,
`replica_bgsave_during_flush_blocks` ; `tests/replication.rs` (deux processus) :
`replica_survives_kill9_and_converges` (dump de ~13 Mo, réplica tué trois fois sous charge),
`link_cut_resumes_from_backlog`, `primary_restart_then_promotion` (primaire avec AOF tué).

---

## 11. Configuration, commandes, INFO

| Variable | Défaut | Valkey |
|---|---|---|
| `RADIXOX_APPENDONLY` | `no` | `appendonly` |
| `RADIXOX_APPENDFSYNC` | `everysec` | `appendfsync` |
| `RADIXOX_AUTO_AOF_REWRITE_PERCENTAGE` | `100` | `auto-aof-rewrite-percentage` |
| `RADIXOX_AUTO_AOF_REWRITE_MIN_SIZE` | `64mb` | `auto-aof-rewrite-min-size` |
| `RADIXOX_AOF_LOAD_TRUNCATED` | `yes` | `aof-load-truncated` (`no`, `yes`, `force` : §9) |
| `RADIXOX_AOF_MAX_PENDING_MB` | `64` | (pas d'équivalent ; retard d'`everysec`) |
| `RADIXOX_AOF_SYNC_MB` | `32` | (pas d'équivalent ; fsync anticipé d'`everysec`) |
| `RADIXOX_AOF_CYCLE_MS` / `RADIXOX_AOF_CYCLE_MIN_KB` | `10` / `4` | (pas d'équivalent ; `continuous`) |
| `RADIXOX_REPLICATE` | vide | (`replicaof`, mais en poussée) |
| `RADIXOX_REPLICATE_AUTH` | vide | (`masterauth`, côté source : mot de passe des cibles) |
| `RADIXOX_REPL_BACKLOG_MB` | `64` | `repl-backlog-size` |
| `RADIXOX_REPL_MAX_LAG_MB` | `256` | `client-output-buffer-limit replica` |
| `RADIXOX_MIN_REPLICAS_TO_WRITE` | `0` | `min-replicas-to-write` |

Commandes : `BGREWRITEAOF`, `WAIT`, `REPLICATE`, `REPLICAOF NO ONE`, `DEBUG DIGEST [at]`, et les
commandes internes `RXHELLO`, `RXLOAD`, `RXBLOCK`, `RXTICK` (§10.2, §10.9).

`INFO` :

- `# Persistence` : `aof_enabled`, `aof_rewrite_in_progress`, `aof_last_write_status`,
  `aof_last_fsync_status`, `aof_current_size`, `aof_base_size`, `aof_pending_bytes`,
  `aof_delayed_fsync`, `aof_fsyncs` ;
- `# Replication` : `role:master|replica`, `replid`, `master_repl_offset` (`offset` courant),
  `repl_seq`, `connected_replicas`, puis par réplica
  `replicaN:ip=…,port=…,state=down|connecting|handshake|sync|online,seq=…,lag_bytes=…`, puis
  `repl_backlog_size`, `repl_backlog_first_seq`, `sync_full`, `sync_partial_ok` ; sur un
  réplica : `master_replid`, `master_link_status:up|down`, `repl_seq`, `master_repl_offset`,
  `master_sync_in_progress`.

---

## 12. Tests (à écrire avant ou avec le code, jamais après)

1. **Oracle du flux** (unitaire, faux noyau) : flux de commandes aléatoires (`random_cmd`
   étendu à tous les types, TTL compris, horloge déplacée entre les tours) ; journaliser ;
   rejouer sur un arbre vide → **état identique** (comparaison métier : clés, types, valeurs,
   échéances). Puis depuis un dump pris au milieu : `état == rejeu(dump au T0, blocs > base_seq)`.
2. **DET2** : pour chaque écriture, l'exécuter avec et sans `evict_expired()` juste avant →
   même état et même réponse.
3. **Condensé** : save → reload → condensés égaux ; altérer un octet de valeur dans un dump au
   CRC recalculé → condensé différent → refus.
4. **Format** : blocs tronqués à chaque offset, octet corrompu, `seq` sauté, `now` qui recule,
   flag inconnu → bloc refusé ; troncature acceptée seulement en fin de dernier segment.
5. **Crash (`kill -9`)** (intégration, sous `systemd-run`) : un client écrit des clés numérotées
   et note chaque acquittement ; `kill -9` à un instant aléatoire (pendant écritures, fsync,
   rotation, écriture du manifeste) ; redémarrage ; vérifier :
   - l'état est un **préfixe exact** de l'histoire (jamais une écriture inventée, jamais un trou) ;
   - `always` : **toutes** les écritures acquittées sont présentes ;
   - `everysec` : perte bornée (~1–2 s) ; `no` : préfixe exact, perte quelconque.
   Répéter (centaines d'itérations courtes) ; chaque itération ≤ 30 s, ~1 M clés max
   (CLAUDE.md).
6. **Coupure** : `BGSAVE` au milieu d'un pipeline (`SET a 1`, `BGSAVE`, `SET a 2`) : base = `a=1`,
   segment suivant = `SET a 2` ; reprise = `a=2`.
7. **Réplication** : réplica ≡ primaire (comparaison métier) après flux aléatoire ; coupure
   réseau puis reprise partielle ; backlog dépassé → synchronisation complète ; promotion →
   nouveau `replid`, `RXHELLO` de l'ancien → `:-1` ; réplica écrit par un autre client →
   `READONLY` ; horloge du réplica décalée de ±1 h → toujours identique.
8. **Commit groupé** : en `always`, une réponse (écriture ou lecture qui a vu une écriture) ne
   part pas avant le fsync qui la couvre (faux noyau : retenir le CQE du fsync).

---

## 12bis. Mesures

`scripts/bench_aof.sh` (2026-10-20, ext4 sur `/dev/sda5`, un cœur serveur, io-wq / bio de
Valkey sur le CPU 1, memtier SET seul 100 o, 4 × 10 clients, 8 s, profil `performance`) :

| Configuration | p1 ops/s | p1 p99 | p16 ops/s | p16 p99.9 |
|---|---|---|---|---|
| RadixOx sans AOF | 173 483 | 0,88 ms | 1 059 707 | 2,0 ms |
| RadixOx `everysec` | 172 547 | 0,90 ms | 813 521 | 2,6 ms |
| Valkey `everysec` | 117 606 | 1,10 ms | 603 395 | 24,1 ms |
| RadixOx `always` | 21 926 | 4,4 ms | 163 020 | 54,8 ms |
| Valkey `always` | 22 150 | 4,8 ms | 149 688 | 56,8 ms |

- `everysec` : gratuit sans pipeline ; −23 % en pipeline 16. **Attribution corrigée par un
  profil** (2026-10-21, `perf record -g`, binaire `profiling`, même bench, 1,18 M ops/s sans
  AOF contre 882 k) : la recopie des blocs pèse ≈ 0,4 % des échantillons ; l'écart vient
  surtout des **réécritures automatiques** pendant le bench (≈ 300 Mo de journal en 8 s, trois
  réécritures : `save_step`, barrière, `SaveCursor::record` ≈ 7 %) et des CRC (≈ 2 %, blocs et
  condensé de la save). Le pool de tampons enregistrés de l'étape 8 ne viserait donc pas ce
  coût : pas fait (§16).
- `always` : à égalité avec Valkey, plafonné par le fsync de ce disque (~2 ms) ; le commit
  groupé ne peut pas faire mieux que « un fsync en vol ». Sur NVMe à PLP, à refaire.
- `continuous` (2026-10-21, machine chargée par un jeu qui écrit sur le même disque) : sur
  disque calme, au niveau d'`everysec` (p16 0,6–0,9 M ops/s, p99.9 3,9–5,8 ms ; p1 sans écart
  net), **170–540 fsync/s**, retard du journal ≤ 5 Mio. Deux passes sur six à 2 fsync/s
  pendant que le jeu écrivait : p16 −10 à −30 %, p99.9 87–411 ms ; hypothèse non vérifiée :
  un fsync de ~500 ms laisse les blocs s'accumuler en mémoire jusqu'au plafond du §7.6, qui
  parque les écrivains (en `everysec`, le cache de pages les absorbe). À refaire machine au
  repos.
- `always` à 200 / 500 / 1000 connexions sans pipeline (2026-10-21, machine chargée par un
  autre programme : écarts de ×2 entre deux passes, à refaire) : ~43–82 k ops/s pour RadixOx,
  ~60–71 k pour Valkey, CPU serveur 20–50 % ; le débit suit le nombre d'écritures en attente
  divisé par la durée du fsync (le fsync s'allonge avec la taille écrite).

## 13. Ordre d'implémentation (une étape = un commit vert, poussé)

| # | Étape | Fini quand |
|---|---|---|
| 1 ✅ | `exec/journal.rs` (`plan`, `finish`, `Stream` en mémoire), plomberie `raw` + réponse | test 1 (oracle depuis vide) et test 2 verts — `uring/tests.rs` : `journal_replay_matches_state`, `expired_keys_are_absent_for_writes` (1000 graines vertes) |
| 2 ✅ | Dump v2 : `base_seq`, `replid`, `base_offset`, condensé ; vérification au rechargement | test 3 ; tous les tests de save existants verts ; v1 toujours lisible — `oxidart/src/test_save.rs` : `save_digest_is_the_t0_state_under_mutations`, `reload_checks_digest_even_with_expired_keys`, `reload_refuses_altered_content_with_valid_crc`, `reload_reads_version_1`, `journal_position_roundtrip` |
| 3 ✅ | Format de bloc, segments préalloués, manifeste, rejeu au démarrage, troncature | test 4 — `uring/tests.rs` : `aof_recovery_matches_state_across_segments`, `aof_truncated_tail_is_cut_only_at_the_end`, `aof_unlisted_files_are_removed` ; le test 6 (coupure) passe à l'étape 5, qui introduit `CUT` |
| 4 ✅ | `appendfsync no` / `everysec`, deux canaux de fichiers, plafond §7.6, erreurs §7.7, `INFO aof_*` | test 5 en `everysec` et `no` — `radixox/tests/aof.rs` (`kill -9` × N, préfixe exact, `INCR` une fois, SIGTERM sans perte ; `AOF_CRASH_ITERS`), `uring/tests.rs` : `aof_files_replay_to_the_served_state`, `aof_backlog_parks_writers_not_readers` |
| 5 ✅ | Réécriture : coupure `CUT`, rotation, ordre §8.2–8.3, automatique, `BGREWRITEAOF` | tests 5 (avec rotations) et 6 ; test 1 depuis un dump — `uring/tests.rs` : `rewrite_cut_is_exact_inside_a_pipeline`, `rewrites_under_random_traffic_replay_to_the_served_state` ; `tests/aof.rs` : `kill9_during_rewrites_keeps_an_exact_prefix` |
| 6 ✅ | `always` : marquage §7.5, un fsync en vol | tests 5 (`always`) et 8 — `uring/tests.rs` : `always_holds_replies_until_their_fsync`, `always_random_traffic_replays_and_answers` ; `tests/aof.rs` : `kill9_always_loses_nothing_acknowledged` ; bench contre Valkey : voir §12bis |
| 7 ✅ | Réplication : mode suivi, `RXHELLO`/`RXLOAD`/`RXBLOCK`, `REPLICATE`, backlog, `REPLICAOF NO ONE` | test 7 — voir §10.9 (tests et écarts) |
| 8 (partiel) | Pool de tampons enregistrés, `SEND(MSG)_ZC`, `splice`, `WAIT`, `min-replicas-to-write` | `WAIT` ✅ ; réplica avec AOF et chaînage ✅ (§10.7, §10.9) ; zéro copie et `min-replicas-to-write` : pas faits (§12bis, §16) ; mesure deux machines : pas faite (une seule machine ici) |

Chaque étape met à jour ce document (section « État ») et le README (Status, Persistence,
Configuration, commandes supportées).

---

## 14. Cas limites

- **Écriture refusée** (`MISCONF`, `NOAUTH`, `WRONGTYPE`, `READONLY`) : réponse d'erreur → rien.
- **Connexion parquée** (`KEYS`) : lecture, rien.
- **`QUIT` au milieu d'un pipeline** : les commandes exécutées avant sont journalisées, pas les
  suivantes (elles ne s'exécutent pas).
- **`FLUSHDB` puis BGSAVE dans le même tour** : `FLUSHDB` journalisé avant la coupure ; la base
  est vide.
- **Horloge qui recule** sur le primaire : `now` monotone (§4).
- **Réplica qui reçoit un `seq` non contigu** : refuse le bloc, ferme la connexion ; la source
  repasse par `RXHELLO`.
- **Deux sources poussent vers le même réplica** : la seconde reçoit une erreur
  (`-ERR already following <replid>`) tant que la première est connectée.
- **Promotion pendant l'application d'un bloc** : impossible (un thread ; `REPLICAOF NO ONE`
  passe entre deux commandes).
- **Montée de version** : bloc d'une `version` inconnue → refus de démarrer (§9), jamais de
  perte silencieuse.
- **Réplica en mode suivi qui reçoit `BGSAVE` d'un client** : autorisé (dump local) ; avec son
  propre AOF actif, c'est une réécriture locale à `base_seq` = son dernier bloc appliqué.

---

## 15. Écarté (ne pas reproposer sans fait nouveau)

| Option | Raison |
|---|---|
| Collecteur d'effets passé à chaque commande (`&mut Effects`) | alourdit toutes les signatures, mélange journal et métier |
| Journaliser des effets calculés (`INCR` → `SET k <résultat>`) partout | même alourdissement ; gardé seulement pour les commandes non déterministes |
| Crochets dans oxidart (l'arbre signale ses mutations) | opérations physiques au lieu de métier ; l'AOF entrerait dans la bibliothèque embarquée |
| `fork` pour la réécriture | voir ARCHITECTURE.md §3 (copie de pages, bibliothèque embarquée) |
| Synchronisation complète en régénérant des commandes (`SET`/`HSET`…) depuis le snapshot | plus lent que le dump binaire et risque d'imprécision (encodage, TTL) ; le dump a déjà son chemin prouvé et son condensé |
| Protocole de réplication à part (PSYNC de Redis, réplica qui tire) | le modèle « le primaire pousse des commandes » réutilise l'exécuteur et le format du disque |
| Répliquer la configuration | propre à chaque nœud, comme Redis |
| `now` seulement quand il change (`TICK`) | blocs non autonomes pour la reprise ; 8 octets par tour ne valent pas la complication |
| Un second algorithme de somme de contrôle (CRC32C, xxh3) | un seul CRC partout (D10) |
| Réponses d'`everysec` / `no` retenues jusqu'au `write` | un `write` bufferisé peut attendre le journal ext4 10–130 ms (jusqu'à 1,6 s) : p99.9 ×14 mesuré (§7.3) ; `continuous` réduit la perte sans faire attendre les réponses |

---

## 16. Questions ouvertes

- Reprise partielle après basculement (second identifiant, §10.8), et après un redémarrage
  propre du primaire (§10.9 : `replid` neuf à chaque démarrage).
- `min-replicas-to-write` (`WAITAOF` couvre la garantie par commande, §17.5) : la conception (§10.6) en fait une réplication synchrone (réponses
  retenues jusqu'à `n` acquittements, le marquage du §7.5) ; dans Valkey, c'est un refus des
  écritures (`-NOREPLICAS`) quand moins de `n` réplicas sont à jour. Même nom, sémantiques
  différentes : à trancher avant de l'écrire. Les deux se combinent (refus si moins de `n`
  cibles en ligne, sinon réponses retenues).
- Zéro copie (pool enregistré, `WRITE_FIXED`, `SEND_ZC`, `splice` du dump) : la recopie des
  blocs mesure ≈ 0,4 % (§12bis) ; à revoir seulement sur une mesure à deux machines (vraie
  carte réseau, gros blocs).
- Coût des réécritures automatiques sous forte écriture (≈ 7 % en pipeline 16) : seuil par
  défaut (`64mb`, 100 %) atteint toutes les ~3 s à 880 k SET/s.
- Comptage mémoire du pool, du backlog et des tampons d'envoi dans le futur `maxmemory`.
- **Mémoire d'une save comparée à Valkey** (2026-10-21) : le « Peak RSS » de
  `bench_compare.sh` (`VmHWM` du serveur seul) ne compte pas la copie à l'écriture des fils de
  Valkey (`Fork CoW for RDB: 1021 MB` dans son log, 2057 MB affichés pour ~3,1 GB réels).
  RadixOx n'a pas de fils : sa save se voit dans son RSS (+535 MB mesurés, run perturbé par un
  jeu). À faire : ligne « serveur + CoW des fils » dans le script (max de `current_cow_peak`,
  `rdb_last_cow_size`, `aof_last_cow_size`) et, côté RadixOx, octets et pic des copies de la
  barrière dans INFO, pour séparer copies de save et section ZSet (SAVE_DESIGN.md §D).
- **Un worker de persistance, optionnel** (idée du 2026-10-21) : un drapeau pour garder le
  mono-thread pur ; sinon, un thread autorisé pendant les saves et pour l'AOF, qui prend la
  sérialisation finale, la compression et l'écriture par buffers courts écrits au fil de l'eau,
  pour que le thread métier ne fasse que des commandes. Questions : ce que le thread métier
  lui passe (morceaux de DFS déjà encodés, pour ne pas partager l'arbre) ; la cohabitation des
  écritures du dump et de l'AOF sur le même disque (le writeback d'un gros dump retarde les
  fsync de l'AOF : voir `no-appendfsync-on-rewrite` et `rdb-save-incremental-fsync` chez
  Redis ; priorité ou débit plafonné pour la file `Save`, `sync_file_range` par tranches).
- **AOF compressé, activé par défaut avec l'AOF** (option pour le couper) : moins d'octets sur
  le disque et vers les réplicas. Le coût CPU irait au worker ci-dessus. Contraintes : trames
  compressées indépendantes, chacune avec son crc, pour qu'une fin déchirée ne perde que la
  dernière trame (§9) ; offsets de réplication et `WAIT` comptés sur quoi (octets compressés
  ou non) ; `continuous` et `always` font de petits lots, donc ratio faible sans dictionnaire.
  **Dictionnaire (optionnel, plus tard)** : la charge est du RESP brut (`*3\r\n$3\r\nSET…`),
  idéal pour un dictionnaire zstd. v1 : dictionnaire de base entraîné à l'avance
  (`zstd --train`) sur des flux RESP variés, embarqué dans le binaire, préchargé en
  `CDict`/`DDict` ; chaque bloc reste une trame indépendante (fin déchirée, réplica qui
  reprend à n'importe quel bloc), sans checksum zstd ni taille de contenu (déjà dans notre
  en-tête) ; `dictID` dans la trame, un dictionnaire publié ne change plus jamais (toutes les
  versions gardées dans le binaire). v2 : dictionnaire propre à l'instance (clés, valeurs),
  entraîné à chaque réécriture sur les derniers Mo du journal, fichier cité par le manifeste,
  transmis aux réplicas avec la synchronisation complète. Mesure avant de trancher : un vrai
  segment, entraîner sur une moitié, tester sur l'autre, ratios et CPU/Mo par taille de bloc
  (bloc `continuous` typique, 4 Ko, 64 Ko) sans dictionnaire / générique / par instance.

---

## 17. Décisions du 2026-12-26 (utilisateur), suite de l'audit

Codé : §17.1 à §17.4, et §17.6 sauf le réplica plein quand même. Ordre revu le 2026-12-27, l'usage le
plus courant d'abord : 17.7 (mémoire), les commandes Rust (CUSTOM_CMDS_DESIGN §9 et §12, l'argument
propre à RadixOx), `MULTI`/`EXEC`, Sentinel (17.9), 17.8. `WAITAOF` (17.5) : sur demande. Valeurs marquées « à mesurer » :
points de départ.

### 17.1 Disque lent (bug 26) : fait, §7.6

### 17.2 Format des blocs, version 2 (bug 21) : un seul changement pour tout

**Fait le 2026-12-26** : format (§6.1), reprise (§9). arbre et dump
en millisecondes (dump v10). Reste : le drapeau de `WAITAOF`, qui prendra un bit ignorable. Les anciens
AOF et dumps ne sont **pas** relus (choix de l'utilisateur, bêta) : refusés avec un message, jamais modifiés.
Montée de version : les réplicas d'abord (un ancien réplica refuse les blocs d'un master récent) ;
pas de retour en arrière sur le même AOF.

- **Règle de reprise** : tous les blocs valides avant le premier invalide ; jamais de bloc sauté.
- **« Durable jusqu'à »** dans chaque bloc : l'offset couvert par le dernier fsync réussi. Si un
  bloc valide plus loin prouve que la zone abîmée était durable, c'est une **corruption** : refus de
  démarrer par défaut, option pour accepter l'état plus ancien. Sinon, coupure normale (en
  `everysec`, une coupure de courant peut garder le bloc 5 sans le 4). Un « bloc valide après la
  zone abîmée » ne suffit donc pas à refuser. Sans bloc valide après, la corruption ne se voit pas.
- **La fin coupée est copiée à part** avant d'être tronquée, dans les deux cas.
- **Heure en millisecondes** : `now` des blocs, échéances de l'arbre et du dump. Aucune RAM : une
  feuille a 64 bits, la valeur propre d'un nœud 56 (2,3 millions d'années). Dans le dump,
  1 à 2 octets de plus par TTL. `PX` / `PEXPIRE` ne sont plus arrondis.
- **Demande de fsync** (drapeau, pour `WAITAOF`) : le réplica fsync ce bloc tout de suite.
- **Drapeaux ignorables** distincts des obligatoires : aujourd'hui tout bit inconnu refuse le bloc,
  donc tout ajout casse la compatibilité.

### 17.3 Promotion (bug 22) : fait le 2026-12-27

- Pas de commandes inverses. Le promu garde l'ancien `replid` et le `seq` de sa promotion
  (`Core::prev`) : réplica de cette histoire à un `seq` inférieur ou égal, et blocs manquants encore
  dans le backlog → **patch** ; en avance, autre histoire, ou trop en retard → **rechargement
  complet**. Ses liens sont coupés à la promotion et reviennent par la poignée de main.
- **Poignée de main** : `RXHELLO <replid> <époque> <horloge ms> <maxmemory> [<ancien replid> <seq>]`. Le réplica
  adopte la nouvelle histoire dans sa réponse, avant tout bloc ; avec l'AOF, les blocs suivants
  attendent le manifeste (`AofWriter::set_follow`). Ses propres cibles sont coupées et l'adoptent à
  leur tour : il leur redit l'histoire précédente (`Follow::prev`).
- **Horloge** (absent de la décision, trouvé en codant) : un `RXTICK` de l'ancien primaire a pu faire
  expirer une clé sur le réplica alors que le promu, dont l'horloge retarde, peut encore la prolonger.
  Horloge du réplica en avance sur celle annoncée → rechargement complet.
- Tout réplica garde un **backlog** : 64 Mio au plus, 1/64 de `maxmemory` si c'est moins, tant qu'il
  n'a pas de cible (`RADIXOX_REPL_BACKLOG_MB` posé : cette valeur). Un réplica sans AOF tient donc
  aussi le flux, et un promu continue de journaliser ses écritures.
- **Époque**, augmentée à chaque promotion, dans `RADIXOX_DIR/repl-epoch` (`<n> primary|replica`,
  écrit avant le manifeste ; absent = 0), et `repl_epoch` dans `INFO`. Une source plus ancienne est
  refusée ; une plus récente prend la place d'une source encore branchée ; un promu ne suit qu'une
  époque plus récente, même après redémarrage (avant : il suffisait de le relancer).
- Un primaire repris par un autre recharge toujours tout, même à jour (pas de patch d'un primaire).
- Fichier d'époque perdu sur le bon primaire : ses réplicas le refusent. Supprimer le leur et les
  relancer.
- Promotion **manuelle**, du réplica au plus grand `seq`. L'automatique : Sentinel, §17.9.
- Tests : `uring/tests/failover.rs` (dont `random_failovers_converge` : 465 graines vertes),
  `tests/replication.rs` `failover_patches_the_other_replica_and_fences_the_old_primary`.

### 17.4 Synchronisation complète

- BGSAVE **au retour** du réplica, seulement si le patch est impossible, un pour tous ceux qui
  attendent.
- **Dump envoyé pendant sa création : fait le 2026-12-27** : le thread de compression démarre pendant le parcours, lit
  ce qui est déjà écrit et produit un fichier compressé unique, que chaque lien envoie à mesure qu'il
  grandit. Le disque découple : un réplica lent ne freine ni la save ni les autres. Taille
  inconnue au départ → marqueur de fin. Save en échec : le réplica jette tout.
  - CPU (limites du conteneur comprises) : 1 → l'un après l'autre, comme avant ; 2 → en
    parallèle, zstd plus léger ; 3 et plus → niveau normal. Forçable. Pas de `nice` (mesuré : la
    compression n'avance plus). Un seul thread.
  - Mémoire : un budget pour chaque (8 Mio au plus au lieu de 4), réservé dès 512 Mio de
    `maxmemory` ; en dessous, l'un après l'autre sauf réglage.
  - Code : `merge::Parallel` (`RADIXOX_SAVE_PARALLEL` = `auto`, `yes`, `no` ; CPU : affinité,
    `cpu.max` du cgroup, moins SQPOLL ; `RADIXOX_CPU_PIN` sans `RADIXOX_FILE_CPUS` = un seul CPU,
    donc l'un après l'autre). « Plus léger » = niveau 1, sauf `RADIXOX_SAVE_ZSTD` posé.
    `Merge::spawn_parallel` lit ce que `publish` annonce (le principal écrit sans trou), les
    correctifs une fois finis (`close`).
  - Envoi : `BgSave::growing` (fichier, octets définitifs), lu par `repl_pump` à chaque tour et par
    `Timer::ReplFeed` (5 ms) quand rien d'autre ne réveille la boucle. Compression après le
    parcours, ou dump brut (`RADIXOX_SAVE_ZSTD=0`) : le même envoi, dès qu'il y a des octets.
  - Mesuré (415 Mo bruts, client à 290 k ops/s) : save 1,53 → 1,27 s, réplica en ligne en
    2,0 → 1,7 s ; débit, p99 et p99.9 des clients inchangés. Bases plus grosses : pas mesuré.
  - Reste : au tout premier dump, `INFO` de la cible (encore `role:primary`) n'affiche pas
    `master_sync_received_bytes`.
- **Les blocs partent en même temps : fait le 2026-12-27**, sur la même connexion ; le réplica les
  met dans un fichier, lit le réseau entre deux morceaux du dump (1 Mio), puis rejoue. Le master ne
  garde presque rien. Avec l'AOF, le dump devient la base et ce fichier son segment : rien n'est
  écrit deux fois.
  - Chargement par tranches : `oxidart::Loader` (dump, correctifs, condensé), puis
    `replay_slice`, avancés par `Core::sync_slice`. Une seule valeur énorme n'est pas coupée.
    Entre deux tranches : ni GC, ni compactage, ni éviction, ni save ; clients : `-LOADING`.
  - La réponse à `RXLOAD END` vient à la fin, suivie de celles des blocs arrivés entre-temps
    (`LoadIn::owed`) : pour la source, un bloc acquitté reste un bloc appliqué (`WAIT`).
  - Conclure dans la tranche qui a tout rattrapé : sinon une source qui écrit sans arrêt a toujours
    un bloc d'avance et la synchronisation ne finit jamais (trouvé par test).
  - La source part pendant le chargement : il va au bout, puis un patch suffit. D'ici là, `RXHELLO`
    et `REPLICAOF NO ONE` répondent `-LOADING`.
  - Save en échec : rien à dire au réplica, le `BEGIN` suivant lui fait tout jeter.
  - Tests : `uring/tests/failover.rs`, « Synchronisation complète ».
- **Coupure en boucle : reproduite et corrigée le 2026-12-27.** Dès le dump parti, le lien était
  « en ligne » et son plafond tombait de 256 à 6 Mio alors que le réplica chargeait encore. Pareil
  après une reprise partielle de plus de 6 Mio. Maintenant `RADIXOX_REPL_ONLINE_LAG_MB` ne vaut
  qu'une fois le réplica rattrapé (`Link::catching_up`). Corrigé avec : un dump coupé en route
  faisait refuser les blocs de la reprise partielle suivante. Tests : `uring/tests/failover.rs`.

### 17.5 `WAITAOF` : garantie par commande (remplace `FLSYNC`, 2026-12-27, pas codé)

Pas de commande à nous : celle de Redis, même syntaxe et même réponse, avec des garanties en plus
que le client n'a pas besoin de connaître. `WAITAOF <local 0|1> <réplicas> <délai ms>` →
`[<local>, <réplicas>]`, nombres de serveurs qui ont fsyncé. Envoyée dans le même pipeline que
l'écriture : pas d'aller-retour de plus.

- **Comme Redis** : délai dépassé → les nombres atteints, pas une erreur, et rien n'est annulé (au
  client de comparer) ; délai 0 = sans limite ; local à 1 sans AOF → erreur ; refusée sur un réplica.
- **En plus** :
  - fsync demandé tout de suite sur le master et les réplicas (drapeau de bloc, §17.2), même en
    `everysec` ; les deux partent en même temps, partagés par les `WAITAOF` en attente ;
  - elle couvre tout le flux au moment où elle est reçue, pas les seules écritures de ce client :
    `GET k` puis `WAITAOF` prouve que la valeur lue est durable.
- Il faut un acquittement « fsyncé » distinct de « appliqué » : celui de `WAIT` ne vaut fsync que si
  le réplica est en `always` (§10.9).
- Ce que `FLSYNC` faisait de plus et qu'on perd : refuser **avant** d'exécuter quand il manque des
  réplicas. Équivalent standard : `min-replicas-to-write` (§16), si le besoin vient.
- Limite, comme Redis : une bascule vers un réplica en retard peut perdre une écriture confirmée.
  Attendre tous les réplicas l'évite, mais un seul en panne fait alors expirer le délai.

### 17.6 `maxmemory` et réplicas

Constat (lu dans le code) : un réplica plein évince de son côté sans le dire, ou dépasse sa limite
en `noeviction` ; et `journal::apply_into` ignore l'erreur d'une commande. Il diverge en silence.

- **Seul le master évince : fait le 2026-12-27.** Un réplica n'évince jamais, ne refuse jamais ; une
  passe d'éviction en cours quand il le devient s'arrête.
- **Marge selon le rôle, conteneurs identiques : fait** : un master qui a des réplicas garde une marge
  de 5 % **au total** (`Core::replica_margin`), backlog et retard toléré compris (réservés chez lui
  seul) ; un réplica utilise toute sa limite, un serveur seul n'en perd rien.
  - Mesuré avec 5 % en plus de ces réserves (`allkeys-random`, chaînes, écritures en flot) : même
    condensé, 0 `-OOM`, et le réplica prend moins que le master : pic anonyme 29 / 35 Mio à
    64 Mio, 182 / 198 à 256, 822 / 887 à 1 Gio. D'où « au total » ; remesuré ainsi : 43 / 57,
    197 / 212, 888 / 932.
  - Backlog non réglé : au plus 1/16 de `maxmemory` avec des réplicas (64 Mio dès 1 Gio). Avant, ses
    64 Mio mangeaient toute une limite de 64 Mio : `-OOM` à la première écriture.
- Réplica plein quand même : il cesse d'appliquer, compacte, et garde les blocs sur disque.
  Toujours plein : hors service (ni `WAITAOF`, ni promotion), avec une alerte.
- **Fait** : une commande en échec à l'application → resynchronisation (aussi dans les blocs reçus avec
  un dump). À la relecture d'un AOF au démarrage : signalée dans le journal du serveur, pas bloquante.
- **Fait** : réplica à `maxmemory` plus petit que celui du master : refusé à la poignée de main, sauf
  `RADIXOX_REPL_ALLOW_SMALLER=yes`. Un `CONFIG SET maxmemory` ne vaut qu'à la connexion suivante.
- Tests : `uring/tests/failover.rs`, « `maxmemory` et réplicas » ; `tests/replication.rs`,
  `only_the_primary_evicts`.

### 17.7 Commandes sous `maxmemory` (bugs 31 à 34) : **fait le 2026-12-27**

- Les lectures restent **atomiques** : tout est pris dans la même exécution. Sans `maxmemory`, rien
  ne change. Avec, une réponse va dans `out` jusqu'à 16 Kio (le cas courant), puis dans un **tampon de
  taille fixe rempli par les deux bouts** (`exec/slices.rs`, `Slices` ; l'écriture passe par `Reply`) :
  octets recopiés depuis le début, descripteurs de 16 o depuis la fin (« le tampon jusqu'à telle
  position, puis cette valeur »). **Les deux bouts se touchent : réponse annulée**,
  `-ERR reply too large under maxmemory, split the command into smaller ones`. Rien n'est encore parti.
- **Réservation avant d'exécuter** (`exec::reply_need`, `reserve_reply`) : majorant d'après la
  commande seule, dans le budget de sortie ; ce qui n'a pas servi est rendu aussitôt. Pas de place : la
  commande attend, sans rien construire. Une grosse réponse à la fois par connexion. Tant qu'une
  attend, les nouvelles réserves lui laissent sa place (`out_big_wait`), sinon un flot de petites
  réponses la ferait attendre sans fin. Une réserve ne demande jamais plus que le budget.
- **Deux plafonds séparés** : le tampon (moitié du budget de sortie, 16 Mio au plus : 1 Mio pour
  `maxmemory` 64 Mio, 16 Mio dès 1 Gio) et les valeurs référencées (`maxmemory / 4` ; une clé répétée
  compte à chaque fois). Les secondes sont déjà au registre : leur plafond ne vise que le client lent.
- **Seuil de référence : 512 o** (`REF_MIN`), distinct de `COPY_MAX` (Pub/Sub). Les octets sans
  compteur de références (petits Hash, membres de ZSet, clés) sont recopiés.
- **Envoi tout en `sendmsg`**, 256 Kio au plus à la fois sous `maxmemory` : avec `MSG_WAITALL`, le CQE
  n'arrive qu'à la fin, et un client qui lisait 15 Mio passait pour bloqué (fermé après 500 ms si
  d'autres attendaient). L'en-tête `$len` d'une grosse valeur part dans le même envoi qu'elle.
- Mesuré (CPU serveur par `MGET` de 200 valeurs, un cœur) contre la recopie entière : 512 o +20 %
  (29 µs contre 24), 1 Kio +3 %, 4 Kio −13 %. 512 o gardé : deux fois plus de valeurs dans le même
  tampon qu'à 1 Kio. Chemin ordinaire (`GET`, `MGET`, `HMGET` petits) : écarts dans le bruit.

| Commandes | Sous `maxmemory` |
|---|---|
| `MGET`, `HMGET` | tranches ; refus au-delà des plafonds |
| `GETRANGE` | dès 16 Kio, la partie demandée part de l'arbre, sans copie |
| `SRANDMEMBER`, `HRANDFIELD`, `ZRANDMEMBER` | chaque tirage écrit aussitôt dans la réponse, sans liste (`kcommand::sample`, partout) ; refus |
| `SMISMEMBER`, `ZMSCORE`, `LPOS … COUNT` | écrites au fil de l'eau ; refus |
| `KRANGE`, `ZUNION`, `ZINTER`, `ZDIFF` | liste de travail bornée (moitié du tampon) ; refus |
| `LPOP`, `RPOP`, `ZPOPMIN`, `ZPOPMAX` avec un nombre | taille vérifiée d'abord : refus sans rien retirer |
| `SPOP` avec un nombre | trop gros : les membres déjà pris sont remis, refus |
| `SCAN`, `HSCAN`, `SSCAN`, `ZSCAN` | page bornée aussi en octets (1/16 du tampon) : jamais refusées, plus d'appels |
| `HGETALL`, `HKEYS`, `HVALS`, `SMEMBERS`, `LRANGE`, `ZRANGE`, `KEYS` | d'un coup, comme `HMGET` ; refus au-delà des plafonds (plus de flux depuis le 2026-12-28) |
| `ZUNIONSTORE`, `ZINTERSTORE`, `ZDIFFSTORE` | liste de travail couverte par le coût d'admission (`zsetop_store_cost`) : `-OOM` d'abord |

- Un rejeu (AOF, réplica) n'est jamais borné : il doit tout exécuter.
- Tests : `uring/tests/replies.rs` (comparées aux réponses sans limite), `tests/maxmemory.rs`
  (`*replies*` : reproductions de l'audit, base pleine).
- **Règle (utilisateur, 2026-12-28) : toute commande est atomique, ou refusée.** Le flux des lectures de
  collections et de `KEYS` (non atomique, choix du 2026-10-27/28) est supprimé, avec et sans `maxmemory`.
  La taille d'une collection n'est pas connue avant de la lire : premier essai dans le tampon
  ordinaire (32 Kio, sans rien réserver), et s'il ne suffit pas, place d'un tampon entier réservée puis
  relecture complète (`Reply::whole`, `slices::with_room`, `Exec::exec_with_room`) ; rien ne part de
  l'essai manqué. Lire d'un coup coûte peu : 200 000 éléments en 2 à 8 ms, `KEYS` 25 ns par clé, refusé
  au-delà de 1 M de clés examinées (`KEYS_MAX`). Seule la famille `SCAN`, en plusieurs appels, ne l'est pas.
- CPU contre l'ancien flux : `HGETALL` de 200 champs 40 → 6,8 µs ; `LRANGE` et `SMEMBERS` de 10
  éléments −28 % (plus de liste intermédiaire).
- Test d'atomicité : `a_slow_reader_gets_the_collection_of_one_instant`.
- Sondé sur une base pleine à 64 Mio, 12 clients, éléments de 3 Mio, 36 cas : 0 infraction, sauf
  `SCAN` sur un **nom de clé** de plusieurs Mio (refusé, mais +30 Mio le temps de l'appel).
- Constaté au passage, déjà là avant : écraser une valeur de 8 Mio à 64 Mio répond `-OOM`. Le débit de
  2 Mio/s des grosses réponses en boucle locale (`SO_SNDBUF` 16 Kio) est corrigé le 2026-12-28
  (`TCP_MAXSEG`, MEMORY_ARCH §10.6).
- `EXPIRE` et `RENAME` : `-OOM` si l'éviction ne suffit pas. **Fait le 2026-12-27**, avec `PEXPIRE` et
  ses options, `EXPIREAT` et `GETEX`. Jamais refusés s'ils ne prennent pas de place
  (`core::takes_no_room`) : TTL déjà posé, échéance passée, condition fausse, clé absente. Redis ne
  refuse ni l'un ni l'autre. Tests : `tests/maxmemory.rs`, `*_stays_under_the_limit`,
  `*_evicts_under_the_limit`, `expire_that_takes_no_room_is_never_refused`.

### 17.8 Master plus rapide que ses réplicas : **validé le 2026-12-26**

Un écart permanent, même de 1 %, remplit n'importe quel tampon : seul le frein le règle, et il ne
coûte alors que ce 1 %. Frein **actif par défaut**, option pour le couper (lâcher les réplicas,
comme Redis). Redis ne freine pas ; `min-replicas-to-write` y refuse les écritures, coupé par défaut.

Reproduit le 2026-12-27 : 800 k `SET`/s (50–800 o, pipeline 16) sous `maxmemory 1gb`. Le réplica
prend plus de 6 Mio de retard, est coupé, sort du backlog, repart d'un dump ; pendant cette
synchronisation, la sortie du lien (jusqu'à `RADIXOX_REPL_MAX_LAG_MB`, 256 Mio) n'est dans aucun
budget : une infraction de 56 Mio relevée une fois (`maxmemory_cap_violations`).

1. Une pointe va sur le disque du réplica (fichier de 17.4), pas dans la RAM du master.
2. Si **tous** les réplicas vivants prennent trop de retard, les écritures du master attendent
   (même frein que §7.6). Il se règle sur le **plus rapide** : un seul réplica lent est lâché.
3. Un réplica muet ne freine personne : il est déclaré perdu.
4. Une seule synchronisation complète à la fois, avec un délai croissant entre deux essais.
5. Piste : `apply_into` rejoue les commandes une à une, sans les descentes entrelacées (AMAC) du
   master ; à mesurer, le réplica peut être plus lent que lui à matériel égal.

### 17.9 Mort du master : Sentinel ; élection intégrée reportée (2026-12-27)

**Décidé** : la bascule automatique est laissée à Sentinel. À faire : `ROLE`, `REPLICAOF <host>
<port>` (le réplica demande au master de se connecter à lui), les champs d'`INFO` que Sentinel lit
(`run_id`, liste des réplicas, adresse du master, avancement), puis un test avec le vrai
`valkey-sentinel` : master tué, bascule, retour de l'ancien. À vérifier : `CLIENT KILL`,
`CONFIG REWRITE` et `MULTI`, absents aujourd'hui.

**Reporté**, sauf demande de vrais utilisateurs : l'élection entre RadixOx décrite ci-dessous (trop
risquée sans retours de terrain). `FLSYNC` s'y lit `WAITAOF`.


But : `FLSYNC` prouve qu'une copie existe, pas que le serveur choisi ensuite l'a. Pas de consensus
sur les données : aucune écriture ordinaire n'attend un vote. Il ne sert qu'à choisir un master.

- **Liste des serveurs** : le master l'envoie à ses réplicas sur les liens existants (adresses,
  numéro de version) ; chacun la garde sur disque. Aujourd'hui ils ne se connaissent pas.
- **Déclencheur : la plainte d'un client**, jamais le silence seul. Des réplicas qui ne voient plus le
  master alors qu'aucun client ne se plaint sont peut-être eux-mêmes coupés : rien ne bouge.
  Plainte = une écriture reçue par un réplica, ou une demande explicite.
- **Vérification** : la plainte n'est pas crue sur parole. Le réplica essaie de joindre le master,
  puis demande aux autres s'ils le joignent.
  - Un seul le joint encore → pas d'élection.
  - Un réplica qui ne répond pas dans le délai est ignoré : il ne bloque pas l'élection, mais ne
    compte pas comme une voix.
- **Vote** : majorité de tous les serveurs de la liste, master mort compris (2 sur 3, 3 sur 5). Une voix
  par époque, écrite sur disque avant de répondre ; refusée à un candidat moins avancé (époque, puis
  `seq` appliqué). Qui a voté n'acquitte plus rien à l'ancien master.
- **Ensuite** : l'élu fsync ce qu'il a, devient master (§17.3) et reprend les autres comme réplicas.
- **Moins de 3 serveurs** : promotion manuelle, une coupure réseau ressemble à un master mort.
- **Master isolé** : il continue par défaut, ses `FLSYNC` échouent. Clients des deux côtés d'une
  coupure : deux masters un moment, les écritures ordinaires de l'ancien sont perdues, jamais un
  `FLSYNC` confirmé. Option pour l'arrêter. `FLSYNC GET` interroge les réplicas, même sans rien en
  attente : sinon il rendrait une valeur périmée.
- **Clients** : pas de redirection. Un proxy qui n'envoie qu'au serveur `master` selon `ROLE` doit,
  quand il n'en voit plus, envoyer vers les réplicas : sans cela, aucune plainte n'arrive. Exemple
  HAProxy à mettre dans le README. Commandes Sentinel : plus tard, peut-être.
- **Ouvert** : 3 serveurs, master **et** un réplica morts. Une voix sur 3, donc pas d'élection : le
  survivant ne sait pas s'il est seul coupé, et l'absent a peut-être un `FLSYNC` qu'il n'a pas.
- Ordre : liste, plainte et vérification, vote, puis `FLSYNC` (§17.5).
