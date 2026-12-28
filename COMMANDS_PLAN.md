# Couverture des commandes Redis — plan de travail

Document de passation (2026-10-30) : de quoi implémenter les commandes Redis manquantes
sans autre contexte. Lire d'abord `CLAUDE.md` et `ARCHITECTURE.md`. Lot 1 presque fini (§3), lot 3 en partie (§5).

## 0. Objectif

Passer de **114 commandes Redis** (2026-10-30, comptées dans `dispatch_inner` de
`radixox-lib/src/cmd.rs`, hors `KRANGE` `KREVRANGE` `REPLICATE` et les `RX*` internes)
à **~180**, en trois lots : ~38 petites commandes sur l'existant, ~22 plus lourdes,
puis les bitmaps (7). Pouvoir écrire dans le README « 180 commandes Redis » et que ce soit
vrai à la lettre : mêmes réponses, mêmes erreurs, mêmes cas limites que Redis 7.

Avant de commencer : recouper la liste ci-dessous avec la référence (`COMMAND DOCS` d'un
`valkey-server` local, ou redis.io/commands). La liste a été faite de mémoire ; une
commande déjà présente ou un oubli ne doit pas surprendre.

## 1. Chemin d'une commande dans le code (vérifié sur `PERSIST`, 2026-10-30)

| Étape | Fichier | Quoi |
|---|---|---|
| 1 | `radixox-lib/src/cmd.rs`, `enum Cmd` | une variante (arguments empruntés `&'a [u8]`, valeurs à garder en `SharedByte`) |
| 2 | idem, `dispatch_inner` | le parse : `exact!(n)` / `at_least!(n)`, `int()` / `uint()`, options insensibles à la casse, `CmdError::Syntax` sinon |
| 3 | idem, `is_write`, `write_weight`, `main_key` | écriture ? (AOF, réplication, mode suivi, `maxmemory`, saves auto), poids pour l'admission `maxmemory`, clé unique pour le préchargement |
| 4 | `radixox/src/exec/journal.rs`, `plan` | journalisation : `Verbatim` (rejouable telle quelle), `IfChanged` (seulement si elle a changé quelque chose), ou réécrite (non déterministe : voir `SPop` → `SRem`). **Une commande dont le résultat dépend de l'aléa ou d'un calcul flottant doit être journalisée par son effet** |
| 5 | `radixox/src/exec/mod.rs` (`execute_into`) et le module de la famille (`string.rs`, `hash.rs`, `sset.rs`, `zset.rs`, `list.rs`) | l'exécution ; chemin AMAC (`hint_keys` / `execute_hinted`) seulement pour les commandes chaudes à une clé |
| 6 | `oxidart/src/…`, `valart/` | la primitive sur l'arbre si elle manque ; toute mutation passe par la barrière de save (SAVE_DESIGN.md) |
| 7 | `radixox/tests/<famille>.rs` | tests d'intégration contre le serveur, avec les cas limites et les erreurs exactes de Redis |
| 8 | `README.md`, section *Commands* | la commande dans le tableau, le compte mis à jour |

## 2. Règles (CLAUDE.md, mémoire du projet)

- **Aucun panic provoqué par un client** (`panic = "abort"` en release) : indices, offsets,
  tailles et flottants vérifiés.
- **Jamais bloquant** : une commande sur une valeur géante (opérations d'ensembles,
  `COPY`, `SORT`, `HRANDFIELD` avec un grand `count`…) ne fige pas la boucle. Écritures :
  détacher puis libérer par tranches ; lectures (**d'un coup ou refusées depuis le 2026-12-28**) : par tranches, non atomiques entre
  tranches (mémoire `project_bounded_commands`, jobs de `exec/jobs.rs`).
- **`no_std`** : la lib `radixox` est `#![no_std]` + `alloc` (`crate::prelude`, `rustix`,
  `radixox_lib::sys`). Vérifier `cargo build -p radixox --lib --no-default-features`.
- **Deux builds** : la suite d'intégration doit passer contre le binaire glibc de son build
  (`cargo test -p radixox`) et contre le binaire sans libc (`cargo nostd` puis
  `RADIXOX_TEST_BIN=$PWD/target/release/radixox cargo test -p radixox --test '*'`), et avec
  `--features eviction`.
- Tests en mono-thread ; après une suite, tuer les serveurs restés sur les ports 16xxx.
- **Commit + push sur `main` par groupe vert**, message en français avec ce qui a été
  vérifié. Mesure ABBA (NOSTD_PLAN.md §6) seulement si le chemin chaud est touché (parse
  de `GET` / `SET`, `exec_window`).
- `COMMAND COUNT` répond 0 aujourd'hui (`exec/client.rs`, `cmd_command`) : le faire
  répondre le vrai compte fait partie du lot 1.

## 3. Lot 1 — petites commandes sur l'existant (~38)

> **État au 2026-11-08 : 30 commandes du lot faites, 149 commandes Redis en tout**
> (`COMMAND COUNT` = 156 avec les 7 propres à RadixOx ; table unique `COMMANDS` à côté de
> `dispatch_inner`, un test relit la source pour qu'elle ne dérive pas). Faites :
> `APPEND` `STRLEN` `GETRANGE` `SUBSTR` `SETRANGE` `GETSET` `GETDEL` `GETEX`
> `INCRBYFLOAT` `MSETNX` `PSETEX`, options `NX|XX|GT|LT` d'`EXPIRE` / `PEXPIRE`,
> `EXPIREAT` `PEXPIREAT` `EXPIRETIME` `PEXPIRETIME` `TOUCH` `RANDOMKEY` `RENAME`
> `RENAMENX`, `HSETNX` `HSTRLEN` `HINCRBYFLOAT` `HRANDFIELD`, `SMISMEMBER`
> `SRANDMEMBER` `SMOVE`, `TIME` `FLUSHALL`, `COMMAND COUNT` / `LIST`, `SSCAN` `HSCAN`
> (ordre par hash du membre, reprise après la dernière entrée : SCAN_DESIGN.md).
> **Perf de SSCAN/HSCAN jugée discutable : à reprendre en début de prochaine session,
> pistes et méthode dans SCAN_DESIGN.md « Performances : chantier ouvert ».**
> **Faits le 2026-12-06** : `PSUBSCRIBE` `PUNSUBSCRIBE` `PUBSUB` (CHANNELS, NUMSUB, NUMPAT),
> comparés à Valkey 9.2 (dd035b1). **Reste** : `ROLE` (RENAME réveille les
> bloqués de sa destination depuis le 2026-12-06 : `produced_key`). **Conception et ordre de travail :
> [`ROOTS_DESIGN.md`](ROOTS_DESIGN.md)** (Pub/Sub refait sur des racines réservées
> d'oxidart, §5 ; ROLE et RENAME, §8 ; ordre, §9).
>
> Vérification : chaque scénario envoyé à Valkey 9.1 et à RadixOx, réponses brutes
> comparées (un script hors dépôt), puis `radixox/tests/commands_lot1.rs` (dont le
> rejeu de l'AOF : même `DEBUG DIGEST` après redémarrage). Primitives d'arbre :
> `oxidart/src/kcommand.rs` (string + échéance, `expire_at` conditionnel, `rename` qui
> déplace la valeur sans copie, `random_key`, tirage commun de SRANDMEMBER /
> HRANDFIELD) ; `valart::set_random`.
>
> **Écarts voulus** (README, section *Commands*) :
> - `INCRBYFLOAT` / `HINCRBYFLOAT` additionnent en **décimal exact** (mantisse `i128`,
>   ≤ 17 décimales, `exec/float.rs`), en `f64` au-delà. Redis calcule en `long double`
>   80 bits : `0.1 + 0.2` donne `0.3` des deux côtés, mais `10.6 + -5000` donne
>   `-4989.4` ici et `-4989.39999999999999991` chez Redis. Reproduire ce bruit
>   demanderait d'émuler les flottants x87 ; pas fait. Les deux sont **journalisées
>   telles quelles** (le calcul est déterministe, le même binaire rejoue le même
>   résultat), pas en `SET … KEEPTTL` comme le prévoyait le tableau ci-dessous.
> - TTL à la milliseconde depuis le 2026-12-26 ; `TTL` et `EXPIRETIME` arrondissent à la seconde
>   la plus proche, comme Redis.
> - `count` négatif sous −2²⁴ (SRANDMEMBER, HRANDFIELD, et ZRANDMEMBER corrigé au
>   passage) : `ERR value is out of range` ; Redis construit la réponse, ici
>   l'allocation ferait abandonner le serveur.
> - `EXPIRE k 0` ou négatif supprime maintenant la clé, comme Redis (avant : TTL de 0 s,
>   puis refus des négatifs) ; `SETEX` / `PSETEX` refusent un délai ≤ 0.
> - Au passage : le parseur d'entiers refusait `-9223372036854775808` (`i64::MIN`).

### Strings
| Commande | Points à respecter |
|---|---|
| `APPEND key value` | crée la clé si absente ; rend la nouvelle longueur ; garde le TTL |
| `STRLEN key` | 0 si absente ; `WRONGTYPE` sur un autre type |
| `GETRANGE key start end` (+ `SUBSTR`, alias) | bornes incluses, indices négatifs depuis la fin, bornes ramenées dans la valeur, `""` si vide ou inversé |
| `SETRANGE key offset value` | complète avec des octets nuls ; `ERR offset is out of range` au-delà de 512 Mo ; valeur vide sur clé absente : 0 sans créer la clé ; rend la longueur |
| `GETSET key value` | ancienne valeur ; **retire le TTL** |
| `GETDEL key` | |
| `GETEX key [EX s \| PX ms \| EXAT t \| PXAT t \| PERSIST]` | journaliser l'effet sur le TTL en absolu (`PEXPIREAT`) ou `PERSIST` |
| `INCRBYFLOAT key incr` | garde le TTL ; erreurs `ERR value is not a valid float`, `ERR increment would produce NaN or Infinity` ; format de sortie de Redis (pas d'exposant, zéros de fin retirés, 17 chiffres significatifs) ; **journalisé comme `SET key <résultat> KEEPTTL`** (comme Redis) |
| `MSETNX k v [k v …]` | 1 si toutes posées, 0 si une seule existait (aucune posée) ; atomique |
| `PSETEX key ms value` | |

### Clés et TTL
| Commande | Points à respecter |
|---|---|
| `EXPIRE` / `PEXPIRE` : options `NX` `XX` `GT` `LT` | absentes aujourd'hui (`exact!(2)`) ; `GT` / `LT` : une clé sans TTL vaut l'infini |
| `EXPIREAT` / `PEXPIREAT key t [NX\|XX\|GT\|LT]` | date passée : la clé est supprimée (réponse 1) |
| `EXPIRETIME` / `PEXPIRETIME key` | -1 sans TTL, -2 absente |
| `TOUCH key [key …]` | nombre de clés existantes ; met à jour l'accès (LRU / LFU sous `eviction`) |
| `RANDOMKEY` | nil si vide ; descente aléatoire dans l'arbre, sauter les expirées ; journal : lecture |
| `RENAME src dst` | `ERR no such key` ; garde le TTL de `src` ; écrase `dst` quel que soit son type ; `src == dst` : OK ; gros types (sous-arbres valart, ZSet, List) : déplacer la poignée, ne pas copier |
| `RENAMENX src dst` | 0 si `dst` existe ; `src == dst` : 0 |

### Hash
| Commande | Points à respecter |
|---|---|
| `HSETNX key field value` | |
| `HSTRLEN key field` | |
| `HINCRBYFLOAT key field incr` | mêmes règles que `INCRBYFLOAT` ; journalisé comme `HSET key field <résultat>` |
| `HRANDFIELD key [count [WITHVALUES]]` | `count` négatif : avec répétitions ; positif : distincts, au plus la taille ; borné (voir §2) |
| `HSCAN key cursor [MATCH p] [COUNT n] [NOVALUES]` | reprendre l'infrastructure de curseurs de `ZSCAN` (`exec/scan.rs`, SCAN_DESIGN.md) |

### Set
| Commande | Points à respecter |
|---|---|
| `SMISMEMBER key m [m …]` | tableau de 0 / 1 |
| `SRANDMEMBER key [count]` | comme `HRANDFIELD` pour le signe de `count` |
| `SMOVE src dst member` | `WRONGTYPE` si `src` ou `dst` n'est pas un Set ; 0 si absent de `src` |
| `SSCAN key cursor [MATCH p] [COUNT n]` | comme `HSCAN` |

### Serveur et Pub/Sub
| Commande | Points à respecter |
|---|---|
| `TIME` | `[secondes, microsecondes]` en bulk strings |
| `FLUSHALL [ASYNC\|SYNC]` | = `FLUSHDB` (une seule base) |
| `ROLE` | maître : `["master", offset, [[ip, port, offset], …]]` ; réplica : `["slave", host, port, état, offset]` (état de `uring/core/repl.rs`) |
| `PSUBSCRIBE` / `PUNSUBSCRIBE` | motifs glob de Redis (`stringmatchlen` : `*` `?` `[…]` `\`) ; message `["pmessage", motif, canal, msg]` ; mêmes compteurs d'abonnements que `SUBSCRIBE` |
| `PUBSUB CHANNELS [motif]` / `NUMSUB [canal …]` / `NUMPAT` | depuis le registre Pub/Sub du cœur |
| `COMMAND COUNT` / `COMMAND LIST` | le vrai compte et la vraie liste (une table unique à côté de `dispatch_inner`, pour qu'elle ne dérive pas) |

## 4. Lot 2 — plus lourdes (~22)

| Commande | Points à respecter |
|---|---|
| `SINTER` `SUNION` `SDIFF` + `SINTERSTORE` `SUNIONSTORE` `SDIFFSTORE` + `SINTERCARD numkeys k … [LIMIT n]` | la logique existe côté ZSet (`ZUNION` `ZINTER` `ZDIFF`) ; bornées (§2) ; `…STORE` sur une destination d'un autre type l'écrase |
| `ZRANGESTORE dst src min max [BYSCORE\|BYLEX] [REV] [LIMIT o c]` | réutiliser le parse de `ZRANGE` |
| `ZMPOP numkeys k … MIN\|MAX [COUNT n]`, `LMPOP numkeys k … LEFT\|RIGHT [COUNT n]` | première clé non vide ; réponse `[clé, [éléments]]` |
| `BZMPOP` / `BLMPOP timeout numkeys …` | sur l'infrastructure des commandes bloquantes (connexions parquées, RUNTIME_ARCH.md §7, `uring/core/block.rs`) ; journal `Blocking` comme `BLMOVE` |
| `COPY src dst [DB n] [REPLACE]` | copie profonde pour Hash / Set / ZSet / List (pas de partage de poignée) ; `DB` ≠ 0 : erreur ; bornée (§2) |
| `OBJECT ENCODING\|FREQ\|IDLETIME\|REFCOUNT\|HELP` | encodages : nommer nos formes (inline, valart, colonnes, B+tree…) ; `FREQ` / `IDLETIME` selon la politique (`eviction`) |
| `MEMORY USAGE key [SAMPLES n]` | depuis la comptabilité de l'allocateur (MEMORY_ARCH.md) |
| `SORT` / `SORT_RO key [BY p] [LIMIT o c] [GET p …] [ASC\|DESC] [ALPHA] [STORE dst]` | `BY` / `GET` vont lire d'autres clés : borné, et `SORT` avec `STORE` est une écriture |
| `MULTI` `EXEC` `DISCARD` `WATCH` `UNWATCH` | voir §6 : sémantique Redis exacte |

## 5. Lot 3 — bitmaps (7)

> **Révisé le 2026-11-03 : le bitset devient un type à part, pas une string (compatibilité
> Redis cassée volontairement). Voir [`BITSET_DESIGN.md`](BITSET_DESIGN.md) ; le tableau
> ci-dessous reste la référence des cas limites Redis, à adapter.**
> **2026-11-07 : `SETBIT` `GETBIT` `BITCOUNT` `BITPOS` `BITOP` faits (BITSET_DESIGN §10) ;
> reste `BITFIELD` (à repenser sur ce type).**

(Ancien plan) Des strings, pas un nouveau type (comme Redis) : bits numérotés depuis le bit de poids fort
du premier octet.

| Commande | Points à respecter |
|---|---|
| `SETBIT key offset 0\|1` | agrandit avec des zéros ; offset < 2³² (`ERR bit offset is not an integer or out of range`) ; rend l'ancien bit |
| `GETBIT key offset` | 0 hors de la valeur |
| `BITCOUNT key [start end [BYTE\|BIT]]` | popcount (SIMD : voir `radixox-mem` et le SWAR d'oxidart) |
| `BITPOS key bit [start [end [BYTE\|BIT]]]` | cas limites de Redis : chercher un 0 sans `end` dans une valeur pleine rend la longueur en bits |
| `BITOP AND\|OR\|XOR\|NOT dst k …` | valeurs de longueurs différentes complétées par des zéros ; borné (§2) |
| `BITFIELD key [GET t o] [SET t o v] [INCRBY t o i] [OVERFLOW WRAP\|SAT\|FAIL] …` / `BITFIELD_RO` | types `i1`…`i64`, `u1`…`u63`, offsets `#n` ; le plus long des sept |

## 6. Décisions déjà prises pour la suite (session du 2026-10-30)

- **`MULTI` / `EXEC` / `DISCARD` / `WATCH` / `UNWATCH`** : la sémantique de Redis à la
  lettre (`+QUEUED`, `-EXECABORT` sur erreur de syntaxe à la mise en file, **pas
  d'annulation** sur erreur à l'exécution, `WATCH` = clés marquées modifiées à chaque
  écriture, test d'un drapeau « un WATCH actif » d'abord pour ne rien coûter au chemin
  chaud). Un `EXEC` part dans le flux AOF / réplication en un seul bloc.

  **Précisé le 2026-12-22** (session avec l'utilisateur, rien d'implémenté) :
  - **Ce qu'est l'atomicité ici** : aucun autre client ne s'intercale entre les commandes
    du bloc ; pas d'annulation (une commande en erreur à l'exécution n'empêche pas les
    autres). Le mono-thread la donne : exécuter la file sans rendre la main.
  - **La file** : les octets RESP bruts des commandes, validées à la mise en file (nom +
    arité, table du PARSE_PLAN §5.3), dans une mémoire déplaçable bornée et comptée dans
    `maxmemory` ; reparse à l'`EXEC` (`parse_into`, PARSE_PLAN §5.4). Pas d'enum
    « possédée » doublant les commandes. **Chemin rapide** : presque tous les clients
    envoient `MULTI … EXEC` d'un coup ; si l'`EXEC` est dans le même tampon que le `MULTI`,
    exécuter depuis le tampon, sans copie. Prérequis réel : PARSE_PLAN 5.3 et 5.4.
  - **Admission mémoire** : on ne peut pas attendre le GC (`Admit::Wait`) au milieu d'un
    `EXEC` : admettre le coût du bloc entier (somme des `write_cost`) avant d'exécuter,
    sinon `-OOM` pour tout le bloc.
  - **Commandes particulières dans un `EXEC`** : bloquantes → non bloquantes (Redis) ;
    commandes en tranches (`KEYS`, `UNLINK prefix*`, libération de `FLUSHDB`) : d'un bloc
    ou refusées, **à trancher** (proposition v1 : refusées) ; réponses écrites par le cœur
    après la fenêtre (`INFO`, `CONFIG`, `LASTSAVE`) : à leur place dans le tableau
    (cf. d0aaf58).
  - **`WATCH`** : conception complète en ROOTS_DESIGN.md §7 (D13–D15) : bit « intérêt »
    dans l'octet de tag de chaque valeur (wrapper `TagByte`, aucun octet de plus), feuille
    `Tag::Phantom` pour une clé absente, registre `WATCHED` dans l'arbre, notification
    synchrone qui supprime l'entrée et remet le bit à 0, `WATCH` barrière de fenêtre AMAC.
  - **Ordre proposé** : PARSE_PLAN 5.3/5.4 → `MULTI`/`EXEC`/`DISCARD` sans `WATCH` →
    `TagByte` + `Phantom` + `WATCH`/`UNWATCH` (puis le même bit pour les bloqués et
    CLIENT TRACKING).
- **La syntaxe `MULTI ATOMIC` de TX_DESIGN.md est abandonnée** au profit de **commandes
  custom en Rust, liées statiquement** (le serveur est une lib : `radixox::server`), en
  trois niveaux : une fonction (tout-ou-rien, voir ci-dessous), un parcours filtré fourni (l'utilisateur ne donne que le filtre),
  une machine à états (`trait Job`, une tranche par tour, connexion parquée, reprise sur
  une clé, atomique par tranche seulement). Journaliser les **effets**, pas la commande
  (un réplica n'a pas besoin du même binaire). TX_DESIGN.md est à réorienter dans ce sens
  avant d'implémenter ; ce sera après les lots 1 à 3.
- **Tout-ou-rien d'une commande Rust : journal d'annulation, pas d'écritures mises de
  côté.** La commande écrit directement dans l'arbre (lire ses propres écritures est
  automatique) ; avant de toucher une clé, `Ctx` note de quoi la remettre : ancienne valeur
  `SharedByte` + TTL pour une string, ancienne valeur **du seul champ** pour un `HSET` dans
  un gros Hash, valeur **détachée** (pas copiée) pour la suppression d'un gros type,
  regreffée à l'annulation (TX_DESIGN.md §6–§7). `Ok` : journal jeté ; `Err` : rejoué à
  l'envers. Mettre les écritures de côté obligerait chaque lecture, pour chaque type, à
  regarder d'abord les écritures en attente : écarté. Pas de copie de l'arbre (COW) : le
  mono-thread suffit, personne ne lit pendant la commande. À ne pas rater : effets envoyés
  à l'AOF / réplication seulement au commit ; annulation par les mêmes points de mutation
  (barrière de save) ; admission `maxmemory` avant, ou annulation propre en `OOM`.
- **Idée (utilisateur) : AMAC dans `EXEC`.** Le moteur AMAC (RUNTIME_ARCH.md §8bis)
  entrelace les descentes d'une fenêtre de commandes (lecture pure), puis exécute dans
  l'ordre. Appliqué aux commandes d'un `EXEC` (ou d'une commande Rust qui touche plusieurs
  clés), les accès mémoire se superposent **sans rompre l'atomicité** : l'exécution reste
  séquentielle et d'un bloc. Redis n'a rien d'équivalent. À vérifier avant d'en faire un
  argument : qu'une écriture d'une commande du bloc qui change la forme de l'arbre invalide
  bien les emplacements trouvés pour les suivantes (le moteur gère déjà ce cas pour une
  fenêtre pipelinée : regarder comment, et réutiliser).
