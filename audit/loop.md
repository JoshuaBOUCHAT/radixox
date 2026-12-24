# Audit « loop » : boucle io_uring, connexions, Pub/Sub, clients bloqués, exécution sans libc
Branche audit-loop, a664d33..7e481e5, 12 commits. Testé = test en échec avant et vert après. Vérifications faites sur la pointe :
tests `uring::` et `sys::`, builds no_std, intégration client/pubsub/shutdown/list/concurrency/output_limits/input_budget et
stress sur le binaire sans libc. Chaque commit compile seul, sauf 7a8d31d non vérifié isolément. NON FAIT : suite complète.

## Bugs (origines sur a664d33 ; chemins sous radixox/src sauf mention)
| Gravité | Symptôme | Origine et cause | Preuve | Correctif | Testé |
|---|---|---|---|---|---|
| haute | connexions neuves fermées aussitôt quand d'autres coupent (~80 % des PING échouent sous RST, 0 après) | server.rs:291 et 405 : pose du fichier immédiate (register) alors que le close du même slot attend en SQ, puis ferme la nouvelle connexion | reproduit, binaire sans libc | ef4fa01 | oui, new_connections_survive_reset_churn |
| haute | BLPOP k 1e300 arrête le serveur (toutes les commandes bloquantes) | uring/core/block.rs:123 : Duration::from_secs_f64 panique ; radixox-lib/src/cmd.rs:1033 ne borne pas le délai | reproduit, binaire sans libc | aucun ici : fait par `input` (doublon) | par input |
| haute | maxmemory + éviction et peu de slots : panic « slot libre », arrêt | uring/core.rs:1983 et 2106 : accepts en attente non décomptés des slots | reproduit, faux noyau | 93daae7 | oui |
| haute | configuration ignorée en silence, mot de passe et port compris (setcap, binaire non lisible, pas de /proc) | radixox-lib/src/sys.rs:303 : seule source = /proc/self/environ, échec muet | reproduit, binaire chmod 111 | a61e476 | oui (unitaire + binaire) |
| moyenne | après un crash, port pris et clients figés plus de 100 s ; mémoire et disque saturés par systemd-coredump | radixox-lib/src/sys.rs:19 : ~390 Gio réservés, tous poussés dans le core | reproduit : > 100 s avant (tué à la main), 0,8 s après, un essai chacun | 7a8d31d | oui |
| moyenne | EAGAIN passager du noyau : arrêt sans save | server.rs:477, 485, 601, 609, 618 : erreur de soumission fatale | reproduit, strace inject EAGAIN | efd7081 | à la main, pas de test automatique |
| moyenne | connexion ouverte mais plus jamais lue (budget d'entrée) | uring/core.rs:2229 : ECANCELED arrivé après la reprise, rien ne réarme le recv | reproduit, faux noyau | 88182ca | oui |
| moyenne | idem après suspension puis KEYS/UNLINK | uring/core.rs:3804 : park change l'époque, la reprise ne reconnaît plus la connexion | reproduit, faux noyau | 6db4e10 | oui |
| moyenne | interblocage : le LPUSH qui débloquerait un BLPOP n'est jamais lu | uring/core.rs:3256 : connexion suspendue puis vidée jamais relancée | reproduit, faux noyau | 81154a2 | oui |
| moyenne | un client ne reçoit jamais les messages d'un canal | uring/core.rs:3423 : SUBSCRIBE appliqué à un client déjà coupé dans la fenêtre, entrée orpheline sur le slot | reproduit, faux noyau | 117ab85 | oui |
| moyenne | connexions fantômes : BLPOP + beaucoup de commandes derrière, puis coupure (35 sur 40 encore là après 5 s, budget 1 Mio) | uring/core.rs, throttle : recv annulé, départ du client invisible ; garde slot et budget, élément suivant perdu | reproduit, binaire sans libc | aucun, à décider | - |
| basse | RADIXOX_TIMEOUT ferme abonnés et clients bloqués | uring/core.rs:1602 : seule la dernière réception compte | reproduit, faux noyau | 5790695 | oui |
| basse | mémoire : un minuteur gardé par BLPOP servi jusqu'à son échéance | uring/core/block.rs:397 : entrée jamais retirée du tas | reproduit, faux noyau (2 003 pour 2 000) | 834aafd | oui |

7e481e5 : fuzz du cœur (`cargo test -p radixox --lib hostile_kernel`, 2 000 graines sans échec). Il assouplit aussi deux
invariants de test trop stricts. Sa capacité à retrouver chaque bug n'a pas été vérifiée.

## À décider
- Connexions fantômes : surveiller RDHUP par POLL_ADD (recommandé, une op de plus dans `refs`), ou fermer les plus grosses.
- 7a8d31d : les données ne sont plus dans le core dump. Démarrage 6,34 / 6,35 ms, RSS et pages énormes égaux, 24 -> 28 VMA ;
  débit SET trop bruité pour conclure (2,51 et 2,17 M/s avant, 1,75 et 2,21 après), chemin chaud inchangé.
- ENOMEM d'io_uring_enter reste fatal (le tolérer risque une boucle à vide).

## Suspects (lus dans le code, non reproduits)
- EMFILE/ENFILE à l'accept : réarmé aussitôt, boucle à vide possible sans message.
- RADIXOX_RING_BUFS > 32768 donne 0 tampon ; RADIXOX_RING_BUF_KB énorme déborde u32.
- Slot `starved` périmé repris par un lien de réplication en connexion : recv armé deux fois.
- Clients bloqués non réveillés quand le serveur devient réplica (Redis : -UNBLOCKED).
- Variable d'environnement non UTF-8 ignorée sans message.
- Perf : SQPOLL attend jusqu'à 1 ms avant de réveiller le thread SQ ; KEYS continue après le départ du client.

## Verdict des racines (après correctifs)
- Réponses exactes, dans l'ordre, une fois : tenu (fuzz avec oracle, stress).
- Aucun client n'en bloque un autre : NON TENU tant que les connexions fantômes gardent le budget.
- Ressources rendues une fois, jamais en vol : tenu (fuzz ; ~50 000 coupures avec 2 tampons de 4 Kio, rien de perdu).
- Clients bloqués, conservation : tenu (121 456 éléments sur le dernier stress, 0 doublon, 0 perte), hors connexions fantômes.
- Arrêt propre : tenu (6 SIGTERM sous charge, SIGSTOP/SIGCONT un sur deux, dernier SET confirmé relu à chaque fois).
- Barrières de ring.rs, pile, clone, futex, signaux : lus, rien trouvé, non vérifiés par outil.

## Non couvert
Fuzz sans maxmemory, AOF, réplication ni save ; SQPOLL ; vrai débordement de CQ ; binaire sans libc en debug.

## Écarts de doc
RUNTIME_ARCH 4.2 (jobs dans `refs`, TCP_USER_TIMEOUT 30 s contre 60 s), 4.1 (FilesUpdate chaîné), 6.2 bis (seuils) ;
ARCHITECTURE (« aucun thread », MEMORY_ARCH « rien d'implémenté », List « pas de commandes »).

## Incident
Ma première reproduction « environnement illisible » a fait écouter l'ancien binaire sur 127.0.0.1:6379 pendant ~1 s (16:48:12,
port libre avant) et écrire un dump.rxd vide de 74 o dans mon worktree, supprimé. Ensuite : espace réseau privé.
