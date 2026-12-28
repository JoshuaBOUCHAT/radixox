# Audit RadixOx du 2026-12-24 (base a664d33)

60 bugs et défauts : 50 ont un correctif, 10 n'en ont pas. Audit arrêté faute de temps : il ne prouve pas l'absence d'autres bugs.

- **Pour reprendre** : [`audit/COMPTE_RENDU.md`](audit/COMPTE_RENDU.md) (fait, pas fait, ordre de travail). Les 49 correctifs intégrés sont
  dans `main` depuis le 2026-12-26 ; les branches `origin/audit-*` gardent les originaux des agents.
- **Statut « intégré »** : vérifié par l'agent principal, dans `audit` et `main`. **« branche »** : corrigé par un agent sur sa branche, pas revérifié
  ni fusionné. **« ouvert »** : pas de correctif.
- Sauf mention, chaque bug a été reproduit par l'agent. Origines : fichier:ligne sur a664d33. Détails et preuves : `audit/<agent>.md`.
- `src/` = `radixox/src/`, `lib/` = `radixox-lib/src/`.

## 1. Le serveur tombe ou se fige
| # | Gravité | Bug | Origine | Correctif |
|---|---|---|---|---|
| 1 | critique | Pipeline ordinaire sur un gros ZSet à scores égaux (DEL, ZADD, ZADD) : SIGSEGV | oxidart/src/zset/btree.rs:708 `insert_finger` : lit les membres d'une feuille notée par AMAC avant de vérifier qu'elle vit | **intégré** 5b5040f |
| 2 | critique | `BLPOP k 1e19` (toutes les bloquantes) : panic | src/uring/core/block.rs:123 `Duration::from_secs_f64` ; lib/cmd.rs:1033 ne borne pas | **intégré** e3ea1ea |
| 3 | haute | `CONFIG GET ****…b` : serveur figé | src/exec/maxmem.rs:105 `glob` : récursion exponentielle | **intégré** 6c1e11a |
| 4 | haute | maxmemory et peu de slots : panic « slot libre » | src/uring/core.rs:1983, 2106 : accepts en attente non décomptés | **intégré** d003975 |
| 5 | haute | `BLPOP` à 100 000 clés : figé 10,7 s | src/uring/core/block.rs:113 : dédoublonnage quadratique | **intégré** fe3580c |
| 6 | haute | 400 000 GET derrière un BLPOP : plus de 50 s | src/uring/conn.rs:112 : tampon décalé en entier à chaque frame | **intégré** aca58f1 |
| 7 | moyenne | EAGAIN passager du noyau : arrêt sans save | src/server.rs:477, 485, 601, 609, 618 : toute erreur de soumission est fatale | **intégré** 842e286 |
| 8 | dev seulement | Binaire sans libc en debug : plante au démarrage | radixox-mem/src/lib.rs `memset` : `[b; 8]` compilé en appel à lui-même | **intégré** 1cc9629 |

## 2. Données perdues, fausses, ou redémarrage impossible
| # | Gravité | Bug | Origine | Correctif |
|---|---|---|---|---|
| 9 | critique | List avec TTL modifiée pendant un BGSAVE puis expirée : panic au démarrage sur un dump valide | oxidart/src/load.rs:904, 982 (panic en 1037) : ses trous passent à la clé suivante | **intégré** 427b389 |
| 10 | critique | Même cas avec Hash ou Set (sessions) : dump valide refusé | oxidart/src/load.rs:1187 `skip_terms` : cardinal partiel dans le condensé | **intégré** 2071d05 |
| 11 | critique | SAVE répond OK, un ZSet d'environ 930 membres est relu vide | oxidart/src/zset/btree.rs:1825 `header_of` (utilisé en 1910) : table racine → en-tête périmée entre deux tranches de compactage | **intégré** d81baf4 |
| 12 | critique | Des bits écrits après T0 entrent dans le dump, sommes de contrôle justes | oxidart/src/bitset/save.rs:39 : une seule position pour deux sérialiseurs | **intégré** ad8265b |
| 13 | critique | `SPOP k` d'un grand membre absent de l'AOF et du réplica : il revit | src/exec/journal.rs:228 : lit le membre dans `out`, qui n'a que l'en-tête des grandes valeurs (exec/mod.rs:132) | **intégré** c4f00ce |
| 14 | critique | `SPOP` de plus de 1 048 574 membres : l'AOF empêche de redémarrer | src/exec/journal.rs:228 : un seul SREM, au-delà de la limite du parseur (cmd.rs:629) | **intégré** f0123ec |
| 15 | critique | maxmemory : commandes jouées deux fois et réponses décalées derrière une écriture en attente | src/uring/core/window.rs:657 : la branche AMAC ignore `aof_stopped` | **intégré** fb88573 |
| 16 | haute | maxmemory + AOF sur XFS : chaque arrêt propre perd la fin de l'AOF | src/exec/aof.rs:997 `flush_sync` : `pwrite` non aligné sur un fichier O_DIRECT | **intégré** df99810 |
| 17 | haute | SHUTDOWN refusé (disque plein), puis le serveur ne redémarre plus | src/exec/aof.rs:995 : blocs oubliés avant l'écriture | **intégré** df99810 |
| 18 | haute | fsync raté (EIO) effacé par une réécriture : écritures reprises après un trou | src/exec/aof.rs:676 : la base publiée efface toute erreur | **intégré** f49d8fe |
| 19 | haute | fsync raté refait par la rotation, réussi à tort, puis coupure : refus de démarrer | src/exec/aof.rs:887 | **intégré** f49d8fe |
| 20 | haute, rare | `always`, EIO, relance sans reboot : écritures accusées perdues à la coupure suivante (49 sur 49) | src/exec/aof.rs:299 `recover` : relit le cache de pages, pas le disque (fsyncgate) | **intégré** 5608807 (relecture vérifiée par strace ; l'essai en VM est celui de l'agent) |
| 21 | haute | Zone abîmée au milieu du dernier segment : toute la suite est jetée et détruite (306 écritures accusées sur 400) | src/exec/aof.rs:308, 330 : tout bloc invalide est pris pour une fin coupée | corrigé le 2026-12-26 (corruption prouvée = refus ; fin copiée ; DURABILITY_DESIGN §9) |
| 22 | haute | Réplica du milieu d'une chaîne promu : ses cibles gardent des données fausses | src/uring/core/repl.rs:1036 : replid changé sans prévenir les cibles (cause lue) | **corrigé** le 2026-12-27, DURABILITY_DESIGN §17.3 |
| 23 | haute | Réplica promu puis tué aussitôt : reprend sur un état divergent (suite déduite) | src/uring/core/repl.rs:1036, src/exec/aof.rs:681 | **intégré** 950099f |
| 24 | haute | Rotation ratée puis réussie : écritures refusées (MISCONF) | src/exec/aof.rs:658 : l'erreur n'est levée que par `write_done` | **intégré** 21096b4 |
| 25 | haute, rare | Horloge qui recule pendant la save : dump refusé | oxidart/src/save.rs:281, 291 : conteneur expiré à T0 relié à tort | **intégré** 0ca73d8 |
| 26 | moyenne | `everysec` : si un fsync traîne, la perte n'est plus bornée à 1 s (442 écritures en 9 s) | src/exec/aof.rs:730 : aucune limite sur l'écrit non fsyncé | corrigé le 2026-12-26 (perte bornée à 3 s, DURABILITY_DESIGN §7.6) |
| 27 | moyenne | Dump abîmé ou hostile : panic ou grosse prise de mémoire | oxidart/src/load.rs:286 `refill`, ordre des clés non vérifié | **intégré** 9bf5312 |
| 28 | moyenne | `WAIT` compte un réplica qui charge encore | repl.rs:762 : cible en ligne dès le dump envoyé, marque 0 | **intégré** b9aba3a |
| 29 | moyenne, rare | Frame d'environ 1 Gio : la suite de l'AOF est jetée (lu, non reproduit avant correctif) | src/exec/journal.rs:301 `MAX_PAYLOAD` | **intégré** 6258562 |
| 30 | faible | Rotation réessayée après un fsync de dossier raté : segment cité supprimé | src/exec/aof.rs:606 | **intégré** df5a32b |

## 3. `maxmemory` dépassé
| # | Gravité | Bug (pic mesuré) | Origine | Correctif |
|---|---|---|---|---|
| 31 | haute | Une seule lecture dépasse la limite : MGET 512 Mio pour 128 ; pour 64 : MGET 240, HMGET 242, SRANDMEMBER négatif 412, GETRANGE à 12 clients 112 | src/exec/mod.rs:459, 843, hash.rs:164, sset.rs:99, string.rs:257 : réponse construite d'un bloc, hors admission | **fait** le 2026-12-27 (DURABILITY_DESIGN §17.7) |
| 32 | haute | Écritures mal estimées, pour 64 Mio : BITOP 1 013, SETRANGE 386, RENAME 202, SUBSCRIBE 183, APPEND 104, SETBIT 99 ; ZUNIONSTORE | src/uring/core.rs:4782 `write_cost` : ne regarde que la frame ; cmd.rs:2150 `may_grow` ; window.rs:866 | **intégré** ee9e456 ; RENAME le 2026-12-27 (DURABILITY_DESIGN §17.7) |
| 33 | moyenne | EXPIRE sur 2 M de petites clés : 74 Mio pour 64 | lib/cmd.rs:2150 : EXPIRE absent de `may_grow` | **corrigé** le 2026-12-27 (DURABILITY_DESIGN §17.7) |
| 34 | faible | HSCAN à COUNT énorme : 1,3 Mio au-delà du registre | réponse construite d'un bloc | **fait** le 2026-12-27, avec 31 |
| 35 | moyenne | Bitset clairsemé 4 fois trop gros (33,7 Mio au lieu de 8,7) | lib/large.rs:807 `CLASSES` : pas de classe de 1 024 o | **intégré** 9a5a46f |

## 4. Connexions
| # | Gravité | Bug | Origine | Correctif |
|---|---|---|---|---|
| 36 | haute | Connexions neuves fermées quand d'autres coupent (~80 % sous rafale) | src/server.rs:291, 405 : un close en file ferme la connexion qui reprend le slot | **intégré** 44b7189 |
| 37 | haute | Configuration ignorée en silence, **mot de passe compris**, si /proc/self/environ est illisible | lib/sys.rs:303 | **intégré** 62f9bd0 |
| 38 | haute | Clients bloqués qui continuent d'envoyer : les autres sont fermés en -OOM | src/uring/core.rs:2299 `account_rx` | **intégré** 992417d |
| 39 | haute | Connexion muette pour toujours après suspension puis KEYS / HGETALL | src/uring/core.rs:3804 `park` change l'époque | **intégré** 1e22784 |
| 40 | moyenne | Connexion plus jamais lue après une annulation tardive | src/uring/core.rs:2229 : ECANCELED reçu après la reprise | **intégré** e62fe3d |
| 41 | moyenne | Interblocage : le LPUSH qui débloquerait un BLPOP n'est jamais lu | src/uring/core.rs:3256 | **intégré** 65c5582 |
| 42 | moyenne | SUBSCRIBE appliqué à un client déjà coupé : le client suivant ne reçoit rien | src/uring/core.rs:3423 | **intégré** e6ed6eb et 15119b4 |
| 43 | moyenne | Connexions fantômes : client bloqué et suspendu qui coupe, élément suivant perdu | src/uring/core.rs (throttle) : départ invisible, recv annulé | **ouvert**, décision 5 |
| 44 | moyenne | Après un crash, port pris plus de 100 s et RAM saturée (le quasi-gel du PC) | lib/sys.rs:19 : ~390 Gio réservés, poussés dans le core dump | **intégré** 6b9634c |
| 45 | moyenne | Erreur contenant un CR/LF du client : réponse coupée, client désynchronisé | shared_frame.rs:125 | **intégré** b1e5c08 |
| 46 | faible | RADIXOX_TIMEOUT ferme abonnés et clients bloqués | src/uring/core.rs:1602 | **intégré** 895f538 |
| 47 | faible | Un minuteur gardé en mémoire par BLPOP servi | src/uring/core/block.rs:397 | **intégré** 29694e3 |

## 5. Résultats faux
| # | Gravité | Bug | Origine | Correctif |
|---|---|---|---|---|
| 48 | moyenne | `DECRBY k -9223372036854775808` écrit une valeur fausse | lib/cmd.rs:1438, oxidart/src/counter.rs:57 | **intégré** 9eaed6d |
| 49 | moyenne | SCAN sans fin si la clé vide existe | oxidart/src/krange.rs:475, 525 | **intégré** 1cff5d0 |
| 50 | moyenne | SRANDMEMBER / HRANDFIELD : 241 membres sur 1 000 jamais tirés | valart/src/set.rs:752, hash.rs:773 | **intégré** 84ae512 |
| 51 | faible | SPOP : même biais (lu) | valart/src/set.rs:720 | **ouvert**, décision 7 |
| 52 | moyenne | ZSCAN oublie un membre présent dont le score baisse | oxidart/src/zcommand.rs:900 | **ouvert**, décision 6 |
| 53 | faible | PTTL / PEXPIRETIME négatifs | src/exec/string.rs:81, 159, 400 | **intégré** b5ebec6 |
| 54 | faible | INCR / HINCRBY acceptent "007", "+5", "-0" | oxidart/src/value.rs:549, 664, hcommand.rs:362 | branche struct f193d41, **ne pas intégrer avant la décision 8** |
| 55 | faible | `BITCOUNT k -5 -10` rend 1 au lieu de 0 | oxidart/src/bcommand.rs:94 | **intégré** 1b3a535 |
| 56 | faible | `SPOP k 0` / `SPOP k 1` : mauvais format de réponse | oxidart/src/scommand.rs:185 | **intégré** 05e739c |

## 6. Latents et perf
| # | Type | Problème | Origine | Correctif |
|---|---|---|---|---|
| 57 | latent | Compactage après `deln` pendant une save : plantage ; aucun appelant côté serveur | oxidart/src/compact.rs:165, 181 | **intégré** 056ef87 |
| 58 | latent | Flux des correctifs de save illisible ; non atteignable d'après la lecture | oxidart/src/save.rs:936 `drain_big` | **intégré** 0bdcca6 |
| 59 | perf | maxmemory sous 256 Mio : 30 Mio de réponse en 14,5 s au lieu de 0,03 s (loopback) | src/server.rs:751 `sock_buf_maxmem` : tampon d'envoi trop petit | **ouvert**, décision 9 |
| 60 | perf | maxmemory + AOF : une relecture disque bloquante par écriture | src/direct.rs:164 : fin d'un fichier fermé gardée sous le même descripteur | **intégré** b250d1b |
| 61 | faible | `BGSAVE` refusé de temps en temps sur une base pleine sous écritures (`not enough free memory for the save reserve`) : 6 Kio de trop mesurés, ~3 % des essais de `bgsave_starts_on_a_full_base_under_writes` | src/uring/core.rs `save_room_free` ; vu le 2026-12-27, déjà là en 27b8bd1 ; crédit de réemploi mis hors de cause | **ouvert** |

## Pannes noyau et disque, contre Valkey 9.2.1 (même banc)
| Scénario | RadixOx (avec correctifs) | Valkey |
|---|---|---|
| Kernel panic ou arrêt brutal de la VM sous écritures | tenu : `always` 17 coupures, 0 perte ; `everysec` 7, au plus 643 ms | tenu : 0 perte ; 687 ms |
| Coupure de courant simulée (ext4, XFS, btrfs) | tenu : `always` 2 050 états, 0 mauvais ; `everysec` 995 ms au plus | `always` bon ; `everysec` refuse de démarrer dans 28 états sur 400 |
| EIO sur fsync | non tenu sur a664d33 (18, 19, 20), tenu ensuite | `always` : même faiblesse que 20 |
| Disque plein | tenu en service ; bug 17 à l'arrêt | pas testé |
| Panne pendant le rename, la réécriture ou la reprise | tenu (simulation) | rename et réécriture vérifiés ; reprise pas testée |
| Octets abîmés au milieu de l'AOF | **non tenu** (21) | refuse de démarrer |
| fsync très lent en `everysec` | **non tenu** (26) | fait attendre les clients |
| Coupure pendant la synchro d'un réplica | pas testé | pas testé |

L'instant exact du fsync n'a pas été visé : les paniques tombaient au hasard sous écritures continues.

## Ce qui est vrai ou non sur a664d33
| Affirmation | Verdict | Après correctifs |
|---|---|---|
| Le dump est l'état à T0 et se recharge | **faux** (9 à 12, 25) | aucun écart trouvé, pas prouvé |
| Aucun pointeur ou idx périmé | **faux** (1, 11) | arbre pas fini |
| La RAM ne dépasse jamais maxmemory | **faux** (31 à 34) | plus de cas connu (31 à 34 faits le 2026-12-27) ; reste les noms de clé et membres de ZSet de plusieurs Mio (DURABILITY_DESIGN §17.7) |
| Rejeu AOF et réplica = maître | **faux** (13 à 15) | tenu en test, sauf 22 |
| `always` ne perd rien d'accusé | tenu sur disque sain | reste 21 |
| AMAC = exécution une par une | **faux** (1, 15) | pas fini : une divergence à éclaircir |
| Aucun client ne peut arrêter le serveur | **faux** (1 à 6) | plus de cas connu |
| Structures = leur modèle | **faux** (1, 48 à 52) | tenu en test, sauf 51 et 52 ; TTL pas fini |

## Décisions
**61 (trouvé après l'audit, haute, corrigé le 2026-12-26)** : TTL comptés en secondes ; `PX 100` durait de 0 à 1 s, `PX 1000` de 1 à 2 s :
un verrou `SET NX PX` court pouvait être pris par deux clients. Arbre, dump (v10) et AOF en millisecondes ; anciens fichiers refusés.

**Tranchées par l'utilisateur le 2026-12-26** : 1 à 4 et 8 en DURABILITY_DESIGN §17 ; 5 : POLL_ADD ; 6 : parcours par hash ; 7 : mesurer d'abord ;
8 : refuser aux clients, accepter au rejeu ; 9 : ne rien changer. Les options ci-dessous sont gardées pour mémoire.

1. **AOF abîmé au milieu** (21) : copier la fin avant de tronquer, refuser de démarrer si un bloc valide suit (comme Valkey), ou noter l'offset durable (change le format).
2. **fsync lent** (26) : faire attendre les écrivains après 2 s, comme Valkey.
3. **Promotion en chaîne** (22) : couper les cibles (resynchronisation complète) ou étendre le protocole.
4. **Réponses et EXPIRE sous maxmemory** (31, 33, 34) : flux par tranches, refus au-delà d'un plafond, ou envoi par référence. Et : RENAME vers un nom plus long (202 Mio pour 64) doit-il pouvoir répondre -OOM ? La partie de bb9dfdd qui le fait n'est pas intégrée.
5. **Connexions fantômes** (43) : surveiller la coupure par POLL_ADD, une opération io_uring de plus.
6. **ZSCAN** (52) : parcourir par hash, ou corriger la doc.
7. **SPOP biaisé** (51) : payer une remontée de feuille par tirage, ou documenter.
8. **INCR sur "007"** (54) : un ancien AOF qui en contient répondra une erreur au rejeu.
9. **Tampon d'envoi** (59) : plancher de 64 Kio, à vérifier sur un vrai réseau.

## Avant de fusionner
Fait le 2026-12-26 : 49 correctifs intégrés dans `audit`, vérifications dans [`audit/COMPTE_RENDU.md`](audit/COMPTE_RENDU.md). Restent hors de
`audit` : f193d41 (décision 8), la partie RENAME de bb9dfdd (décision 4) et les 10 défauts ouverts.

## Pas couvert
TTL (script de test faux, aucun verdict), politiques LRU / LFU, AMAC avec éviction, SQPOLL, Miri sauf SmallVec, save sous éviction répétée,
coupure pendant une synchro. Un crash du différentiel ZSet (graine 32) n'a pas de cause établie ; le bug 1 est l'hypothèse. La seconde
vague prévue (chasse libre dans le code fouillis, contre-vérification croisée entre agents) n'a pas eu lieu.
