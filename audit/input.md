# Audit `input` (branche audit-input, base a664d33)

8 correctifs commités en local, un par bug. Binaire visé : no_std. Lignes données sur a664d33.

## Bugs
| Gravité | Symptôme pour l'utilisateur | Origine | Preuve | Correctif | Testé |
|---|---|---|---|---|---|
| Grave | `BLPOP k 1e19` (et BRPOP, BLMOVE, BRPOPLPUSH, BZPOP*) arrête le serveur | core/block.rs:123 : `Duration::from_secs_f64` panique ; cmd.rs `timeout` (~1033) ne borne pas | reproduit | 5809d75 | oui |
| Grave | `CONFIG GET ****…b` (30 étoiles) fige le serveur | exec/maxmem.rs:106 `glob` : récursion exponentielle | reproduit | 0a0151d | oui |
| Grave | `BLPOP` à 100 000 clés fige 10,7 s (400 000 : > 40 s, puis 0,21 s) | core/block.rs:113 : dédoublonnage quadratique | reproduit | 2f0de8e | oui |
| Grave | 400 000 GET envoyés derrière un BLPOP : > 50 s, puis 0,29 s | uring/conn.rs:112 : `rx` est un Vec décalé en entier à chaque frame | reproduit | 152792f | oui |
| Grave | `MGET v v v…` (2 Kio envoyés, v = 1 Mio x 300) prend 512 Mio avec `maxmemory=128mb` | exec/mod.rs:843 `encode_mget` et :459 (AMAC) écrivent toute la réponse ; l'admission ne contrôle que les écritures, `out_backpressure` n'agit qu'entre commandes | mesuré | aucun (À décider) | - |
| Grave | Pipeline sous `maxmemory` : un INCR joué deux fois, réponses décalées | core/window.rs:647-692 : fenêtre AMAC mal reprise après une écriture mise en attente | reproduit | 6bed2a9 (branche audit-aof ; même correctif, pas doublé ici) | oui, le même diff |
| Moyen | Un PUBLISH ferme un abonné en pleine fenêtre : son SUBSCRIBE suivant s'applique à un slot libre | core.rs:3425 `finish_frame` applique la suite d'une connexion déjà fermée | reproduit (faux noyau) | a372408 | oui |
| Moyen | Réponse d'erreur coupée en deux, client désynchronisé | shared_frame.rs:125 : CR/LF du client recopiés dans l'erreur | reproduit | 6a10598 | oui |
| Moyen | `DECRBY k -9223372036854775808` écrit une valeur fausse | cmd.rs:1438 et counter.rs:57 : négation de i64::MIN | reproduit | bc43800 | oui |
| Moyen | `maxmemory` < 256 Mio : 30 Mio de réponse en 14,5 s au lieu de 0,03 s (sur loopback) | server.rs `sock_buf_maxmem` : SO_SNDBUF = maxmemory/4096, soit 32 Kio à 128mb. Attente de l'ACK à chaque paquet : cause supposée | mesuré : lent à 32 Kio, normal à 64 et plus | aucun (À décider) | - |
| Faible | PTTL / PEXPIRETIME négatifs après un PEXPIREAT lointain | exec/string.rs:81, 159, 400 : secondes x 1000 déborde | reproduit | f8f031f | oui |

« Testé » : test de régression par correctif. Suite complète no_std : 792/793 ; l'échec venait de la course close/install (`loop`) dans mon test, réécrit, puis protocol 10/10. Rien relancé après le découpage en commits.

### MGET non borné : mesures (300 x 1 Mio, pic de RSS en Mio)
| | RadixOx 128mb | RadixOx sans limite | Valkey |
|---|---|---|---|
| MGET, valeur répétée | 512 | 819 | 22 |
| HMGET, champ répété | 515 | 823 | 324 |
| SRANDMEMBER s -5000 (60 Ko) | 290 | 293 | 328 |

- Avec maxmemory, le plafond est dépassé d'un facteur 4 : contredit MEMORY_ARCH §10.5.
- Valkey amplifie aussi pour HMGET et SRANDMEMBER, pas pour MGET.
- Surcoût au-delà de la taille de la réponse : `realloc` (raw_alloc.rs:320) alloue, copie, puis libère. Lu, et cohérent avec les pics sans limite : 235, 463, 513, 819 Mio pour 100, 200, 250, 300 Mio.
- C'est très probablement la cause de l'OOM de 17:04 (1500 x 1 Mio, sans maxmemory).

## À décider
- Borner la réponse d'une seule commande : (a) calculer la taille et refuser au-delà d'un plafond, comme KEYS ; (b) réserver la taille exacte : supprime le doublement, ne borne rien ; (c) réponse par tranches : MGET n'est plus atomique ; (d) grandes valeurs envoyées par référence, comme GET : une valeur répétée ne coûte presque rien.
- SO_SNDBUF : plancher de 64 Kio, à compter dans la réserve par connexion. Vérifier d'abord sur un vrai réseau.
- RXHELLO / RXLOAD ouverts à tout client (protégés par l'authentification seulement).

## Suspects
- Crash de la graine 32 (différentiel Valkey, ZSet, 229 000 commandes) : cause NON ÉTABLIE. `insert_finger` (btree.rs, corrigé par `struct` c02275d) est l'hypothèse ; la vérification sous gdb n'a pas pu démarrer.
- AMAC contre sans AMAC, graine 5 (debug) : une divergence (un Set et un champ de Hash absents d'un seul côté). Peut-être un défaut du harnais (TTL de 1 s, serveurs lancés l'un après l'autre) ; harnais corrigé, NON REJOUÉ.
- Écritures à indice après un ZUNIONSTORE admis : `near_limit` (window.rs:142) ignore `zset_store_cost`, léger dépassement possible. Lu seulement.

## Verdict des racines
- A (aucune entrée ne provoque panic, UB, boucle infinie, allocation non bornée) : NON TENU sur la base. Panics, gels et réponses fausses trouvés sont corrigés ; l'allocation non bornée reste. Fuzz de protocole : 4 graines, environ 224 000 lots, ni crash ni gel. Les unwrap/index d'oxidart et valart n'ont pas tous été démontrés.
- B (fenêtres AMAC = commandes une par une) : NON TENU sur la base (INCR joué deux fois ; doigt ZSet lu avant contrôle). PAS FINI ensuite : graines 1 et 3 sans divergence (203 000 commandes), graine 5 à éclaircir ; autres indices vérifiés par lecture, sans défaut.

## Hors domaine et écarts mineurs
- Course close/install (`loop`) : connexions neuves perdues (2 sur 3000).
- Doublons possibles à la fusion : `loop` (5809d75, a372408), `struct` (INCR, f193d41).
- `INCRBY k 05` accepté ; INCR sur un mauvais type ne répond pas WRONGTYPE ; score `1e400` accepté comme inf ; LREM / LPOS avec i64::MIN acceptés ; ZADD INCR écrit `0` pour -0.
- Perf : une grosse frame est reparcourue à chaque recv (EXISTS à 1 M de clés : 3,58 s après correctif).

## Non couvert
- Miri ; AMAC avec éviction ; fin du fuzz AMAC ; `maxmemory` et `save-reserve` à 2^64-1.
