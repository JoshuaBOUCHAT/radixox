# Compte rendu de l'audit du 2026-12-24, et reprise

Lire d'abord [`../AUDIT.md`](../AUDIT.md) : les 60 défauts, leur origine, les décisions. Ce fichier dit ce qui a été fait et par où reprendre.

## Fait
- Huit agents en parallèle, un par domaine : save, gc, maxmem, aof, input, struct, loop, crash. Base a664d33. Cible : le binaire sans libc.
- 60 défauts, au 2026-12-24 (suite : « À faire », étape 1) : 2 intégrés dans `audit` et revérifiés (1 : crash ZSet, 5b5040f ; 8 : memset en debug, 1cc9629), 48 corrigés sur les branches
  des agents mais ni revérifiés par l'agent principal ni fusionnés, 10 sans correctif.
- `audit` au code de 5b5040f : suite complète glibc debug 784/784 ; intégration no_std release 210/211 (l'échec est
  `writes_keep_evicting_during_a_save`, test trop faible en release, réécrit dans 2228966, pas fusionné).
- Au 2026-12-24, `main` n'avait reçu que ces documents ; les correctifs y sont depuis le 2026-12-26. Les branches `audit` et `audit-*` sont sur `origin`.

## Où est quoi
| Quoi | Où |
|---|---|
| Synthèse, rapports, scripts de reproduction | `main` et branche `audit` : `AUDIT.md` et `audit/` |
| Correctifs | branches `origin/audit-{save,gc,maxmem,aof,input,struct,loop,crash}` ; les 2 intégrés sont dans `origin/audit` |
| Règles des agents, limiteur `cap`, garde-fou | `audit/scripts/commun/` |

Pour un agent externe : `git fetch origin`, partir de `origin/audit`, puis suivre la liste ci-dessous. Ne pas supprimer ces branches avant la
fusion. Sur la machine d'origine, les worktrees sont dans `~/rust/radixox-audit/`. Les dossiers `.target` (~24 Gio)
sont des builds, supprimables, sauf `crash/.target/crashvm` (images des VM). Les scripts ont été copiés tels quels depuis des dossiers temporaires : chemins et ports à adapter, copie non
testée. Les images disque et noyaux des VM n'ont pas été copiés.

## À faire, dans l'ordre
1. - [x] **Critiques intégrés le 2026-12-26** dans `audit` : 2, 9 à 15, plus 48 (même code que 2). Chaque test échoue sans son correctif et passe avec.
   Suite glibc debug 795/795 ; intégration no_std release 214/215, l'échec étant l'ancien `writes_keep_evicting_during_a_save`, remplacé ensuite par
   2228966 (3/3 sur ce binaire). Builds no_std bons. Bug 12 sur serveur (`audit/repro/bitset_t0.py`) : 16 dumps faux sur 16 avant, 0 sur 16 après.
   Débit pipeline 64, 1 Gio de maxmemory, 4 passages alternés : SET 3,74 → 3,70 M/s, GET 3,63 → 3,67 M/s (dans le bruit).
2. - [x] **Les 38 autres correctifs intégrés le 2026-12-26** (tous sauf 54, f193d41, qui attend la décision 8). Bug 32 sans sa partie RENAME (décision 4).
   Preuves : correctifs désactivés, 38 des 47 tests lancés échouent ; avec, tous passent. Un essai à la main pour 5, 6, 3 (lenteurs), 7 (EAGAIN
   injecté), 37 (binaire illisible), 29 et 35. **20** : seul le vidage du cache avant relecture est vérifié (strace), la VM n'a pas été rejouée.
3. - [x] **Doublons** : gardés 0a0151d, 05d4ac1 (complété : l'erreur de fsync compte l'écriture en vol), 6db4e10, et 117ab85 réuni avec a372408.
   a372408 seul perdait la mémoire d'un UNLINK long d'une connexion coupée (test `unlink_of_a_cut_connection_still_frees_its_keys`).
4. - [x] **Décisions tranchées le 2026-12-26** : DURABILITY_DESIGN §17 (ordre de travail compris).
   - [x] 26 (disque lent). - [x] 21 et le format v2 (blocs). - [x] arbre et dump en millisecondes (dump v10). - [x] 22 (promotion, 2026-12-27). - [ ] 31 à 34, 43, 51, 52, 54 (f193d41 à adapter : tolérant au rejeu).
5. - [x] **Relancé** au code de 15119b4 : suite glibc debug 846/846, intégration no_std release 230/230 et debug 230/230, builds no_std bons, fuzz
   (cœur hostile 4 000 graines, GC, dumps abîmés, différentiel de save) bon. Débit pipeline 64, 3 passages alternés : SET 3,87 → 3,85 M/s,
   GET 3,80 → 3,86 M/s (dans le bruit). Test instable, **déjà avant ces correctifs** : `bgsave_starts_on_a_full_base_under_writes` (machine chargée,
   debug : 2 échecs sur 31 avant, 1 sur 30 après) : BGSAVE refusé à tort sur une base pleine, à corriger.
6. - [x] `audit` fusionnée dans `main` le 2026-12-26.
   - [ ] Publier une nouvelle version : les versions déjà publiées ont ces bugs.
7. - [ ] **Finir l'audit** : TTL (script `struct/ttl.py` faux, à corriger), LRU / LFU, AMAC avec éviction, graine 5 du différentiel AMAC, graine 32
   du différentiel ZSet, SQPOLL, Miri, coupure pendant une synchro de réplica, chasse libre dans le code fouillis, contre-vérification croisée.
8. - [ ] Corriger les écarts de doc listés en fin de chaque rapport (ARCHITECTURE.md surtout : List, mémoire, save sans COW).

## Leçons pour la machine
- Le quasi-gel venait surtout des core dumps : ~390 Gio d'adresses réservées, donc jusqu'à 8,3 Gio de RAM et plus de 3 min par plantage, hors des cgroups.
  `ulimit -c 0` ne suffit pas quand `core_pattern` est un pipe : `prlimit --core=1:1`.
- Limites qui ont tenu : 3 agents actifs, 4 threads, 8 Gio, 40 Mio/s d'écriture, une commande cargo à la fois. Demande de l'utilisateur : `cargo test`
  pour ces agents, pas nextest. Les limites du cgroup `audit.slice` sont perdues au redémarrage : les reposer avec `systemctl --user set-property`.
- Dossiers `target` cachés (`.target` et un lien), sinon Baloo les indexe.
- Un serveur de test tué par son plafond affiche une alerte « mémoire insuffisante » chez l'utilisateur : lancer avec `RADIXOX_MAXMEMORY=1gb`.
- Comparer à profil égal : les tests d'intégration lancent par défaut un binaire glibc en debug.

## Agent par agent : fait, pas fait, reprise
Tiré des rapports des agents (`audit/<agent>.md`, plus détaillés). « Lu » veut dire lu dans le code, sans test.

### save (branche audit-save, 7 commits)
- **Fait** : sites de mutation d'oxidart et valart énumérés et lus ; 6 bugs corrigés. Test différentiel de l'arbre : 2 373 saves, 0 écart. Différentiel
  serveur no_std release : 59 saves, environ 88 000 écritures pendant les saves, 0 écart (mais l'ancien binaire passe aussi : il ne prouve pas les bugs). Fuzz
  du chargeur : 420 000 dumps abîmés, aucun panic. `--test bgsave` 14/14.
- **Pas fait** : suite oxidart complète sur le code final, tests valart, tests lib `bgsave` et `merge` ; essai serveur du bug bitset sur le binaire corrigé ;
  save sous maxmemory serré (éviction et GC seulement lus) ; erreurs d'écriture injectées dans le thread de fusion ; Miri ; no_std debug ; coût en perf.
  Peu ou pas lus : zset/btree.rs, overflow.rs, space.rs, autosave.rs, fs_task.rs.
- **Reprendre par** : le suspect exec/bgsave.rs:642 (une écriture qui rend 0 est resoumise sans fin), puis la save sous éviction.

### gc (branche audit-gc, 3 commits)
- **Fait** : fuzz à modèle du pool, GC, poignées et compactages (12 graines) ; memcpy & co. aux bornes et en recouvrement ; SmallVec sous Miri ; 2 bugs
  corrigés. Compactage des listes, tombes de ZSet, tampons prêtés au noyau, refcount : lus, sans défaut trouvé.
- **Pas fait** : Miri sur pool, large et handle ; fuzz direct de `Large` (realloc) ; deux défauts injectés prévus pour éprouver le fuzz ; valart hash, set,
  save et scan, save_barrier.rs, resident.rs, fin de node.rs ; intégration complète ; coût en perf du bug 11.
- **À savoir** : le fuzz n'a PAS trouvé le bug 11 (ZSet relu vide), trouvé par lecture. L'améliorer avant de s'y fier.
- **Reprendre par** : chercher ce même motif (table gardée entre deux tranches), et `on_owner()` toujours vrai en no_std (raw_alloc.rs).

### maxmem (branche audit-maxmem, 7 commits)
- **Fait** : RAM réelle mesurée au cgroup, à 64 Mio ; admission corrigée pour les écritures essayées ; budget d'entrée ; politiques noeviction et
  volatile-* prouvées par lecture. `--test maxmemory` en glibc debug : 22/22, 1 ignoré.
- **Pas fait** : tableau complet de toutes les commandes ; scénarios écrits mais jamais lancés (`scripts/maxmem/b.py`) : AOF et réécriture, réplica en charge,
  600 connexions, CONFIG SET à la baisse, tables de pages à 1 Gio ; LRU / LFU (`--features eviction`) ; no_std debug ; débit après bb9dfdd ; test de save sous éviction :
  1 passage par version au lieu de 10, grosse base jamais lancée ; d4337dd non vérifié.
- **Reprendre par** : `b.py`, puis la décision 4 (lectures non bornées).

### aof (branche audit-aof, 9 commits)
- **Fait** : fuzz de convergence maître, réplica et fichiers sur toutes les commandes d'écriture (700 graines comparées à la fin, 12 en chemin) ; fuzz du binaire
  sans libc, graines 2 à 10, avec évictions et réplica tué ; 8 bugs corrigés, 1 ouvert. Expirations : 4 000 graines.
- **Pas fait** : suite lib et builds no_std sur les deux derniers commits ; intégration complète ; fuzz du binaire avec les derniers correctifs (WAIT,
  promotion, fsync, rotation) ; 400 graines avec comparaison en chemin ; éviction sur un réplica ; débit après 6bed2a9 ; preuve nouvelle pour `always`.
- **Reprendre par** : `repro/aof-b8-test.rs` (promotion en chaîne, décision 3), puis l'éviction locale d'un réplica.

### input (branche audit-input, 8 commits)
- **Fait** : fuzz du protocole, 4 graines, environ 224 000 lots, ni crash ni gel ; différentiel contre Valkey ; 8 bugs corrigés ; mesures MGET, HMGET et
  SRANDMEMBER contre Valkey ; indices AMAC hors ZSet lus, sans défaut.
- **Pas fait** : preuve de chaque unwrap / index d'oxidart et valart ; fin du fuzz AMAC contre sans AMAC (graine 5 : une divergence, harnais corrigé mais non
  rejoué) ; cause du crash de la graine 32 du différentiel ZSet ; AMAC avec éviction ; Miri ; rien relancé après le découpage en commits.
- **Reprendre par** : graine 32 puis graine 5 (`scripts/input/`), sur un binaire qui contient 5b5040f.

### struct (branche audit-struct, 6 commits)
- **Fait** : comparaison à Valkey ou à un modèle : List 1,26 M commandes, ZSet 1,55 M, clés et KRANGE 2,25 M, bits 2,59 M, SCAN 2,45 M, Set 586 k ; 6 bugs
  corrigés dont le crash ZSet ; autres doigts AMAC du ZSet lus, sains.
- **Pas fait** : TTL, évicteur et recul d'horloge (`scripts/struct/ttl.py` est faux : clé absente notée présente après PERSIST) ; fuzz Rust avec contrôle interne à
  chaque pas ; Miri ; SWAR contre scalaire ; compress.rs et prefetch_batch.rs en entier ; intégration complète.
- **Reprendre par** : corriger `ttl.py` et le relancer, puis les décisions 6, 7 et 8.

### loop (branche audit-loop, 12 commits)
- **Fait** : fuzz du cœur contre un noyau hostile (2 000 graines) ; stress du binaire sans libc (121 456 éléments, 0 perte, 0 doublon ; environ 50 000 coupures) ;
  6 arrêts sous charge ; 7 fichiers d'intégration ; ring.rs, pile, clone, futex et signaux lus ; 11 bugs corrigés.
- **Pas fait** : suite complète ; SQPOLL ; vrai débordement de CQ ; fuzz avec maxmemory, AOF, réplication ou save ; no_std debug ; débit après correctifs ;
  capacité du fuzz à retrouver chaque bug ; 7a8d31d compilé isolément ; test automatique d'efd7081.
- **Reprendre par** : les connexions fantômes (décision 5, `scripts/loop/ghost.py`), puis le suspect EMFILE à l'accept.

### crash (branche audit-crash, 6 commits)
- **Fait** : vrais kernel panics et arrêts de VM ; coupures simulées par dm-log-writes sur ext4, XFS et btrfs ; EIO, disque plein, fsync lent ; Valkey 9.2.1 dans
  le même banc ; 7 bugs corrigés, 2 ouverts. Tests lib : 115.
- **Pas fait** : coupure pendant la synchro d'un réplica ; panique visant l'instant exact du fsync ; EDQUOT, EIO sur les métadonnées ; f2fs, zfs, vfat ; SQPOLL ;
  intégration (aof, bgsave, replication, shutdown) et builds no_std après correctifs ; test permanent pour f0cb7cc ; everysec avec EIO sur Valkey.
- **Reprendre par** : les décisions 1 et 2, où Valkey fait mieux. Banc : `scripts/crash/` ; les images et noyaux des VM sont restés dans
  `~/rust/radixox-audit/crash/.target/crashvm` : à garder si on veut rejouer sans tout reconstruire (`mkbase.sh` est censé les refaire).

### Agent principal
- **Fait** : bases de référence, limites machine, crash ZSet et memset reproduits et intégrés, synthèse.
- **Pas fait** : contre-vérification des 48 autres correctifs, fusion, seconde vague dans le code fouillis.
