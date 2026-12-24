# Audit maxmem : rapport de clôture

Branche `audit-maxmem` (base a664d33), 7 commits. Mesures : binaire no_std release, `maxmemory 64mb`, `noeviction`,
`memory.peak` du cgroup propre au serveur. Origines : fichier:ligne sur a664d33.

## Bugs
« Testé » : test de régression en échec sur le binaire de base et réussi après correctif (no_std release et glibc debug), sauf mention.

| Gravité | Symptôme | Origine | Preuve | Correctif | Testé |
|---|---|---|---|---|---|
| haute | Quelques clients bloqués (`BLPOP`) qui continuent d'envoyer font fermer les autres : un `PING` coupé en deux reçoit `-OOM`, 20 connexions sur 20 | core.rs:2299 `account_rx` : les frames complètes des connexions en attente comptent dans le budget, seules les frames coupées des autres sont fermées | reproduit | fcc5c60 | oui |
| haute | Connexion muette pour toujours (arrêt à 138 000 PONG sur 250 000) | core.rs:3804 `park` : change l'époque d'une connexion déjà suspendue, la reprise ne la reconnaît plus | reproduit (KEYS, HGETALL) | 677d3d0 | oui |
| haute | `SETRANGE k 200000000 x` : 386 Mio pour 64 | core.rs:4782 `write_cost` : ne regarde que la frame ; string.rs:276 construit en plus un tampon de même taille | reproduit | bb9dfdd | oui |
| haute | `BITOP NOT` d'un bitset étalé : 1 013 Mio | core.rs:4782, même cause (étendue des sources ignorée) | reproduit | bb9dfdd | oui |
| haute | `APPEND` de 1 Mio répété : 104 Mio | string.rs:225 et core.rs:4782 : recopie de toute la valeur non comptée | reproduit | bb9dfdd | oui |
| haute | `RENAME` vers des clés de 4 Kio, base pleine : 202 Mio | cmd.rs:2150 `may_grow` : RENAME absent | reproduit | bb9dfdd | oui |
| haute | `SUBSCRIBE` de 300 000 canaux : 183 Mio | window.rs:866 : les noms gardés par une connexion ne passent jamais par l'admission | reproduit | bb9dfdd | oui |
| haute | `CONFIG GET ****…z` : 1,2 s pour 14 étoiles, exponentiel, serveur bloqué | maxmem.rs:105 `glob` : récursion, un choix par étoile et par lettre | reproduit | 1541d59 | après correctif 0,0 s sur no_std ; le nouveau test unitaire a passé (lib) |
| moyenne | `SETBIT` tous les 150 bits : 98,6 Mio (bascule de forme) | core.rs:4782 : agrandissement et bascule non comptés | reproduit | bb9dfdd | rejoué, 0 infraction |
| moyenne | `ZUNIONSTORE` : 58 charges au-delà du plafond (cgroup 61,6) | core.rs:4789 : 128 o par membre sans leur longueur, sources Set comptées 0 | reproduit | bb9dfdd | oui |
| moyenne | Bitset clairsemé 4 fois trop gros : 33,7 Mio au lieu de 8,7 pour 400 000 bits | large.rs:807 `CLASSES` : pas de classe de 1 024 o alignée ; chaque bloc de 1 Kio (bitset.rs:158) prend 4 Kio | reproduit | a9d795b | assertion unitaire + mesure |
| haute | `MGET` d'une clé répétée : 240 Mio au cgroup ; `HMGET` 242 ; `SRANDMEMBER k -2000000` 412 | réponse construite d'un bloc (hash.rs:164, sset.rs:99) | reproduit | aucun, voir À décider | - |
| haute | 12 clients, `GETRANGE` de 8 Mio : 110 à 112 Mio | string.rs:257 : recopie par client | reproduit | aucun | - |
| moyenne | `EXPIRE` de 2 M clés d'un octet à base pleine : 73,9 Mio | cmd.rs:2150 : EXPIRE absent de `may_grow`, le TTL agrandit les nœuds | reproduit | aucun | - |
| basse | `HSCAN COUNT 1e8` : 1 infraction au registre, +1,3 Mio (cgroup 52,9) | réponse construite d'un bloc | reproduit | aucun | - |
| test | `take_block_prefers_charged_blocks_at_the_cap` échoue sous `cargo test` | pool.rs:2408 : mémoire sale laissée par les tests précédents | reproduit | d4337dd | NON VÉRIFIÉ |

Le binaire testé diffère de bb9dfdd par un seul commentaire. Les commits intermédiaires n'ont pas été compilés un à un.
Doublon : l'agent `loop` a aussi corrigé `park` et l'interblocage budget d'entrée / BLPOP (`input_progress`). Conflit probable
dans core.rs avec fcc5c60 et 677d3d0 : à fusionner à la main, puis relancer les tests des deux branches.

## Test `writes_keep_evicting_during_a_save` : réécrit (2228966), validation INCOMPLÈTE
- Cause : après stabilisation il reste 1,44 Mio sous la limite, soit environ 8 300 écritures avant la première éviction, et une
  save dure ~80 ms en release. L'ancien test ne déclenchait donc aucune éviction. Ce n'est pas un bug du serveur.
- Réécriture : marge consommée avant chaque T0, jusqu'à 16 saves de suite, dump comparé à T0 à chaque save. Trois versions :
  64 Mio normale, 64 Mio save bridée, grosse base de 512 Mio (`#[ignore]`).
- Binaire no_std corrigé : 1 passage réussi pour chacune des deux versions 64 Mio (pic 50 384 et 50 612 Kio, 0 -OOM). Glibc
  debug : 1 passage chacune (pic 52 280 et 53 512 Kio, 4 -OOM au plus).
- Avant fcc5c60, version normale : 12 réussis sur 14 dans la série la plus propre, les 2 échecs venant du bug de budget
  d'entrée ; une autre série, machine chargée, a eu 5 échecs de même cause probable, non prouvée.
- Dans tous les passages réussis : plafond tenu, 0 infraction, dump = T0.
- PAS FAIT : les passages répétés demandés sur le binaire corrigé, et la grosse base (0 passage).
- La borne de sur-éviction tolère l'éviction de fond : 106 049 évictions pour 59 494 écritures dans le passage no_std.

## À décider
- Lectures à grosse réponse (MGET, HMGET, GETRANGE, SRANDMEMBER / HRANDFIELD / ZRANDMEMBER à compte négatif, SCAN et variantes
  à grand COUNT, KRANGE, ZUNION / ZINTER / ZDIFF sans STORE, SPOP / LPOP / ZPOP à grand compte) : les passer en flux comme
  HGETALL, ou refuser au-delà du budget de sortie. Restructuration. Seules celles du tableau sont mesurées en dépassement ;
  SPOP, LPOP, SCAN, SSCAN et ZUNION sont restées sous 64 Mio dans mes essais.
- EXPIRE : le refuser à base pleine rend le plafond strict mais s'écarte de Redis ; sinon une marge.
- RENAME vers un nom plus long peut maintenant répondre -OOM (Redis ne le fait pas) : choix à confirmer.

## Suspects (supposés, non mesurés)
- core.rs:513 `KERNEL_FIXED_BYTES` = 3 Mio fixes, tables de pages comprises. En pages de 4 Kio elles valent 1/512 de la
  mémoire : 2 Mio à 1 Gio, 32 à 16 Gio. Dépassement possible si les budgets d'E/S sont pleins en même temps.

## Verdict des racines
| Point | Verdict |
|---|---|
| Racine (RAM ≤ maxmemory) | NON TENUE : réfutée ; écritures ci-dessus corrigées, lectures et EXPIRE ouvertes |
| 1. Tout compté avant d'être écrit | pas fini : pages, tas, pool lus en partie ; aucun oubli trouvé. HiSlab écrit le slot juste avant de le compter |
| 2. Pas de double compte | pas fini : aucun défaut dans ce qui est lu |
| 3. L'admission majore chaque commande | RÉFUTÉE ; corrigée pour les écritures essayées |
| 4. Marges hors registre | INDÉCISE (tables de pages) |
| 5. Pendant GC, BGSAVE, AOF, réplica, CONFIG SET, connexions | BGSAVE à 64 Mio : TESTÉE ; le reste seulement par les tests existants, qui passent |
| 6. Politiques | noeviction et volatile-* : PROUVÉES par lecture (`evict_round`, `evict_for_memory`), et testées pour volatile-random ; LRU / LFU non testés |

## Écarts de doc et de tests
- MEMORY_ARCH : §10.5 budget 10 %, code 1/32 ; §10.3 cible 5 %, code 2 %. Commentaire d'`account_rx` : 1,5 × le budget, code 1 ×.
- maxmemory.rs:716 calcule son budget avec 1/10 (4,8 Mio) au lieu de 2 : assertion trop large.

## Non couvert
Scénarios écrits mais jamais lancés (`target/mm/b.py`) : AOF et réécriture, save sous mélange de tailles, réplica en charge,
600 connexions, CONFIG SET 256 vers 64 Mio, volatile-* en tailles mêlées, tables de pages à 1 Gio. Rien avec
`--features eviction`, rien en no_std debug, effet du surcoût d'admission sur le débit non mesuré.
