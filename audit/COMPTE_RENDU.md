# Compte rendu de l'audit du 2026-12-24, et reprise

Lire d'abord [`../AUDIT.md`](../AUDIT.md) : les 60 défauts, leur origine, les décisions. Ce fichier dit ce qui a été fait et par où reprendre.

## Fait
- Huit agents en parallèle, un par domaine : save, gc, maxmem, aof, input, struct, loop, crash. Base a664d33. Cible : le binaire sans libc.
- 60 défauts : 2 intégrés dans `audit` et revérifiés (1 : crash ZSet, 5b5040f ; 8 : memset en debug, 1cc9629), 48 corrigés sur les branches
  des agents mais ni revérifiés par l'agent principal ni fusionnés, 10 sans correctif.
- `audit` au code de 5b5040f : suite complète glibc debug 784/784 ; intégration no_std release 210/211 (l'échec est
  `writes_keep_evicting_during_a_save`, test trop faible en release, réécrit dans 2228966, pas fusionné).
- Rien n'est poussé, `main` n'a pas bougé.

## Où est quoi
| Quoi | Où |
|---|---|
| Synthèse, rapports, scripts de reproduction | branche `audit`, `AUDIT.md` et `audit/` (worktree `~/rust/radixox-audit/integ`) |
| Correctifs | branches locales `audit-{save,gc,maxmem,aof,input,struct,loop,crash}`, worktrees `~/rust/radixox-audit/<agent>` |
| Règles des agents, limiteur `cap`, garde-fou | `audit/scripts/commun/` |

Ces branches n'existent que sur cette machine. Ne pas supprimer les worktrees ni les branches avant la fusion. Les dossiers `.target` (~24 Gio)
sont de simples builds, supprimables. Les scripts ont été copiés tels quels depuis des dossiers temporaires : chemins et ports à adapter, copie non
testée. Les images disque et noyaux des VM n'ont pas été copiés.

## À faire, dans l'ordre
1. **Intégrer les critiques**, un `git cherry-pick -x` à la fois dans `audit` : reproduire sans, vérifier avec, relancer les tests du domaine.
   - [ ] 2 `BLPOP` : 5809d75
   - [ ] 9 et 10 rechargement : cd0ccc9, 21a8dda, puis le test 2a1b45f
   - [ ] 11 ZSet relu vide : d1c3923
   - [ ] 12 bitset après T0 : 0cc4bf0 (rejouer l'essai serveur, jamais fait sur le binaire corrigé)
   - [ ] 13 et 14 `SPOP` : 18b92b9, 3d857a8
   - [ ] 15 commandes jouées deux fois : 6bed2a9 (mesurer le débit)
2. - [ ] **Les autres « haute »** : AOF et fsync (branche crash, puis aof), connexions (loop), puis admission maxmemory (bb9dfdd).
3. - [ ] **Doublons, n'en garder qu'un** : 0a0151d / 1541d59, 05d4ac1 / 9dd074a, 6db4e10 / 677d3d0, a372408 / 117ab85. `core.rs` à fusionner à la main.
4. - [ ] **Trancher les 9 décisions** d'`AUDIT.md`. Ne pas intégrer f193d41 (INCR sur "007") avant la décision 8.
5. - [ ] **Tout relancer** : suite complète, intégration no_std release et debug, builds `--no-default-features`, débit avant / après.
6. - [ ] Fusionner `audit` dans `main`, puis publier. **Pas de nouvelle version avant l'étape 1** : ces bugs sont dans `main`.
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
