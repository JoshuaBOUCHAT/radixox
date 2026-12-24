# Audit `crash` : pannes noyau / courant, AOF et saves (base a664d33, branche audit-crash)

## Bugs (lignes sur a664d33)
| # | gravité | symptôme | origine | preuve | correctif | testé |
|---|---|---|---|---|---|---|
| 1 | haute | `maxmemory` + XFS : chaque arrêt propre perd la fin de l'AOF (écritures accusées) | radixox/src/exec/aof.rs:997 (`flush_sync`) : `pwrite` non aligné sur un fichier resté en O_DIRECT → EINVAL. De plus server.rs:550 n'attend pas l'écriture en vol (lu) | reproduit en VM (31 états sur 40) | 7c49241 | oui : 200 états XFS, 0 mauvais |
| 2 | haute | `SHUTDOWN` refusé (disque plein), le serveur continue, puis ne redémarre plus | aof.rs:995 : `writing.clear()` avant l'écriture ; en échec les blocs sont oubliés, trou de séquence | reproduit (test avec /dev/full) | 7c49241 | oui, test unitaire |
| 3 | haute | everysec : fsync EIO, réécriture, coupure avant la publication → refus de démarrer | aof.rs:887 : la rotation refait le fsync raté ; il réussit à tort et le segment abîmé n'est plus le dernier | reproduit (VM et test) | 05d4ac1 | oui, test unitaire |
| 4 | haute | fsync EIO pendant une réécriture : les écritures reprennent à la suite d'un trou, perdues à la coupure | aof.rs:676 : la publication efface toute erreur de fsync, même sur des blocs que la base ne contient pas | reproduit (test) | 05d4ac1 | oui, test unitaire |
| 5 | haute, rare (EIO requis) | always : EIO, arrêt, relance sans reboot : écritures accusées ensuite perdues à la coupure (49 sur 49) | aof.rs:299 (`recover`) : relit le cache de pages, que le disque n'a pas (fsyncgate) | reproduit en VM | f0cb7cc | oui, VM : 0 perdue ; pas de test dans la suite |
| 6 | faible | fsync du dossier en échec après le rename du manifeste, nouvel essai, coupure → refus de démarrer | aof.rs:606 : le nouvel essai supprime un segment déjà cité | reproduit (test) | 92c1265 | oui, test unitaire |
| 7 | perf | `maxmemory` + AOF : après quelques réécritures, une relecture disque bloquante par écriture | radixox/src/direct.rs:164 : fin d'un fichier fermé gardée sous le même numéro de descripteur | reproduit (strace : 19 pread pour 20 SET → 0) | d61c238 | oui |
| 8 | haute, PAS CORRIGÉ | zone abîmée au milieu du dernier segment : 306 écritures accusées sur 400 (always) jetées et détruites, simple avertissement | aof.rs:308 et :330 : tout bloc invalide est pris pour une fin coupée, le reste est tronqué | reproduit en VM | aucun (D1) | - |
| 9 | moyenne, PAS CORRIGÉ | everysec : si le fsync dure, la perte n'est plus bornée (442 écritures accusées en 9 s, aucune attente) | aof.rs:730 : aucune limite sur l'écrit non fsyncé pendant qu'un fsync est en vol | reproduit en VM (dm-delay 6 s) | aucun (D2) | - |

État des tests : 115 tests de la lib passent avec tous les correctifs. Les tests d'intégration (aof, bgsave, replication, shutdown) et les deux builds `--no-default-features` n'ont PAS été lancés (clôture).

## Scénarios
« Tenu » = avec les correctifs.
| scénario | RadixOx | preuve | Valkey 9.2.1 |
|---|---|---|---|
| kernel panic sous écritures (donc aussi autour des fsync ; instant du fsync pas ciblé) | tenu : always 17 coupures, 0 perte ; everysec 7, perte max 643 ms | VM, vraie panique ou SIGKILL de QEMU, client dehors, binaire corrigé | vérifié : always 4, 0 perte ; everysec 5, 687 ms |
| coupure de courant, cache disque perdu | tenu : always 1 800 états avant correctifs + 250 après, 0 mauvais ; everysec 995 ms max | simulation dm-log-writes en VM (ext4, XFS, btrfs) | vérifié sur ext4 : always 500 bons ; everysec 28 refus de démarrer sur 400 |
| EIO sur fsync | non tenu avant (bugs 3, 4, 5), tenu après | VM (cible `error`) + tests | always vérifié : même faiblesse que 5 (100 accusées puis refus de démarrer) ; everysec pas testé |
| disque plein | tenu en service ; bug 2 à l'arrêt, corrigé | VM (seulement à la préallocation) + test | pas testé |
| écriture déchirée en fin de journal | tenu | simulation (15 % des écritures déchirées à 512 o) | everysec : refus dans une partie des états ci-dessus |
| octets abîmés au milieu | NON TENU (bug 8) | VM | vérifié : refuse de démarrer |
| panne pendant le rename / la réécriture | tenu | simulation, 4 à 8 réécritures par passage, coupures au hasard ; ordre des opérations lu | vérifié par le même banc (réécritures always et dumps ext4) |
| panne pendant la reprise | tenu : 189 cas, 0 mauvais | simulation | pas testé |
| fsync très lent en everysec | NON TENU (bug 9) | VM | vérifié : fait attendre les clients (4,24 s max) |
| coupure pendant une synchro de réplica | non testé | lecture partielle | pas testé |

De mémoire, pas vérifié : PostgreSQL s'arrête (PANIC) au premier fsync raté et rejoue son WAL ; SQLite protège son WAL par des sommes de contrôle ; RocksDB laisse choisir le mode de reprise du WAL.

## À décider
- D1 (bug 8) : copier la queue avant de tronquer (simple) ; refuser si un bloc valide suit ; ou noter l'offset durable dans chaque bloc (change le format).
- D2 (bug 9) : garer les écrivains quand un fsync dure plus de 2 s. La doc §7.4 dit que le plafond §7.6 borne déjà : faux, il ne compte que ce qui n'est pas écrit.

## Suspects (lus, pas reproduits)
- appendonlydir créé sans fsync du dossier parent (aof.rs:343) : aucune perte vue sur ext4, XFS, btrfs ; durci dans 97b50f5.
- Manifeste absent alors que des segments existent (aof.rs:273) : le serveur repart de dump.rxd ou vide et supprime ces fichiers.
- Sans AOF, dump.rxd.tmp* et replica-sync.rxdb.tmp restent après une panne jusqu'à la save ou synchro suivante (place seulement).

## Verdict de la racine
Always : tenu hors EIO dès l'origine, sauf corruption au milieu (bug 8) ; après EIO, tenu avec les correctifs. Everysec : tenu si le fsync avance (≈ 1 s), non tenu s'il traîne (bug 9). Réplica en synchronisation : pas fini.

## Limites des bancs
- dm-log-writes : échantillon aléatoire, pas exhaustif ; états où le système de fichiers ne se monte pas sautés. Un passage XFS everysec avant correctif (350 états, 303 sautés) est écarté.
- Paniques : cache=unsafe ; prouve la perte de la mémoire de l'invité, rien sur le cache du disque (couvert par dm-log-writes).
- Relance de f0cb7cc : segments relus du disque ; surcoût au démarrage pas mesuré.
- Rejouer : target/crashvm/{matrix.sh, panic.py, err/run.py} dans ce worktree.

## Hors domaine
VM de 2,5 Gio, overcommit par défaut : panic au démarrage, « valart: mmap du slab impossible: os error 12 » (valart/src/lib.rs:156).

## Non couvert
EDQUOT, EIO sur les métadonnées, f2fs / zfs / vfat, SQPOLL, gros volumes, synchro de réplica.
