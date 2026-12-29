# Threads I/O : le métier ne fait plus que du métier (design v1, 2026-12-12)

> **Statut : conception arrêtée pour la v1, rien d'implémenté.** Première version notée le
> 2026-10-24 (branche `net-threads-design`, ec34993) ; refondue le 2026-12-12 avec
> l'utilisateur (modèle « io_uring en espace utilisateur », mémoire des workers prêtée
> par le métier) ; protocole arrêté le 2026-12-14 (§4 : anneau de pointeurs larges, le
> métier encode dans son tampon et ne transmet que des pointeurs, arguments sans copie,
> valeurs écrites par les workers). Le **métier reste mono-thread** : une seule base,
> atomicité totale ; le réseau, le parse et l'assemblage des envois sortent de son thread.
>
> **2026-12-22 : v1 mise en attente** (complexité jugée trop forte par l'utilisateur :
> mémoire partagée, pointeurs en vol, jalons). Alternative notée en **§17** : des
> agrégateurs qui multiplexent les clients sur deux connexions par agrégateur (pipeline
> ordinaire + commandes étiquetées `TAG`), sans mémoire partagée. Rien n'est décidé ni
> implémenté ; prochaine étape = prototype de mesure (§17.7).

> **2026-12-28 : version simple faite**, en option (`RADIXOX_IO_THREADS`) : les workers ne font que
> `recv` et `send`, le métier garde parse et encodage. Description et mesures : RUNTIME_ARCH §6.6.

Liens : RUNTIME_ARCH §6.2 quinquies (modèle d'envoi actuel, mesures Pub/Sub, plafond à
3 cœurs), CUSTOM_CMDS_DESIGN (commandes Rust), DURABILITY_DESIGN §3 (journal),
MEMORY_ARCH (allocateur, GC).

---

## 0. Décisions (2026-12-12, utilisateur)

| sujet | décision |
|---|---|
| modèle | « notre io_uring en espace utilisateur » : par worker, un anneau de requêtes et un de contrôle (W → M), un anneau de sortie `Out` et un d'iovec (M → W) ; le métier ne voit ni socket ni parse |
| requêtes | `Req` de 64 o déjà parsée ; arguments = pointeurs dans les tampons de réception du worker (**zéro copie, zéro allocation** pour les clés) ; l'entrée `Out` qui couvre la Req les libère (§4.3) |
| valeurs stockées | écrites par le worker en `SharedByte` dans 4 blocs de 64 Kio prêtés, stockées telles quelles (option B, **v1**, §5.1) |
| réponses | **encodées par le métier** dans son tampon de sortie (blocs de 64 Kio, pages dédiées) ; transmises en pointeurs larges `{ptr, len, conn}` de 16 o, iovec au format du noyau si une ZC coupe le groupe ; le worker ne fait qu'assembler et `sendmsg` (§4.2, §4.4) |
| ZC | grosse valeur désignée par un iovec (`SharedByte`, `rc` + 1) ; seuil mesuré sur le coût du métier, sans doute plus bas qu'aujourd'hui |
| acquittement | **`Ack{conn, n}` cumulé par connexion** (comme TCP), après chaque complétion d'envoi ; libère blocs et ZC via la chaîne de jalons ; les iovec se libèrent à la lecture, sans message (§4.5) |
| débordement | entrées `Out` ≤ Req : les réponses ne débordent jamais ; pushs : file de débordement par worker + frein global sur la lecture des requêtes (§4.6) |
| routage | **table slot → worker côté métier seul** ; listes d'abonnés et bloquées gardent des slots |
| mémoire des workers | **toute** prêtée par le métier par blocs ; le worker alloue lui-même dedans |
| accept | **un seul socket d'écoute** ; le métier choisit le worker de chaque connexion, le descripteur lui est transmis |
| migration | connexions entières (jamais de vol de messages) ; demande du worker, ordonnée par la réponse du métier ; **v2** |
| journal | contenu produit par le métier seul (effets, jamais les conditions : DURABILITY §3.1) |
| limites | entrée et contre-pression : le worker ; sortie : le métier (il connaît les octets en vol de chaque connexion) ; budget global au métier |
| ce que fait le worker seul | tout ce qui ne dépend pas de la base : `PING`, `ECHO`, `QUIT`, `HELLO`, `AUTH`, erreurs d'arité / syntaxe, `+QUEUED`, inactivité |
| cohabitation | **deux binaires** : `radixox-nostd` actuel inchangé, nouveau modèle dans un binaire à part (la v1 est un essai), **sans std dès le départ** (mémoire, anneaux, SPSC, futex, threads par `clone3`) |
| entrées/sorties | ni SQPOLL ni io-wq : chaque thread fait ses I/O lui-même, d'où la possibilité de beaucoup de workers |
| workers | `RADIXOX_IO_THREADS`, **1 par défaut** |
| réplication | **hors v1** (piste : le worker 1 écrit l'AOF, plus tard) |

---

## 1. Pourquoi

### 1.1 Un seul thread de réception plafonne (mesures du 2026-10-24)

Loopback, Ryzen 7600X, Zipf 0,99, 1:4, 100 o, 80 conns, sans pipeline :

| travail par op | coût | où |
|---|---|---|
| recv multishot (notification, task_work, CQE, copie) | ~1,3 µs | le thread qui fait `enter`, ou le thread SQPOLL |
| send (loopback : réception du pair + netfilter inclus) | ~3,8 µs | workers io-wq, se délègue bien |
| métier (exécution, encodage, parse) | ~0,4 µs ; ~0,25 µs en pipeline 64 | la boucle |

Un recv délégué à io-wq coûte plus au propriétaire qu'il ne lui retire : dans io_uring
une requête appartient au thread qui l'a soumise, on ne répartit la réception qu'en
répartissant les anneaux. Plafond d'un thread de réception : ~700–900 K ops/s (estimé).

### 1.2 Ce que le métier paie aujourd'hui hors métier (mesuré le 2026-12-12)

`perf` sur le thread métier seul, SQPOLL (CPU 1), memtier pipeline 64, SET:GET 1:4,
100 o, 200 clients, 3,17 M ops/s ; échantillons rattachés au premier cadre de RadixOx de
leur chaîne d'inlining (`llvm-addr2line -i`) :

| part | % |
|---|---|
| parse (`Cmd::parse`, `dispatch_inner`, `walk_multibulk`…) | 19,2 |
| réseau côté utilisateur (`ConnOut`/`ConnIn`, `collect_frames`, `prepare`, `account_rx`…) | 10,3 |
| sérialisation (`encode_frame`, `write_usize`, `SharedFrame`) | 6,0 |
| copies, noyau | 2,4 |
| **sortirait du métier** | **≈ 38** |
| métier (arbre, commandes) | 38,6 |
| boucle de fenêtre et AMAC (dont ~5 % à sortir les commandes du lot) | 20,6 |

Plafond ×1,6 pour le métier si les SPSC ne coûtaient rien ; réaliste ×1,3–1,5 en
pipeline (cas le plus favorable à la boucle actuelle).

**Sans pipeline, sans SQPOLL (mesuré le 2026-12-12, étape 0)** : memtier 200 clients,
SET:GET 1:4, 100 o, 272 k ops/s comptés serveur ; thread métier occupé à 100 % :

| part | % |
|---|---|
| noyau | **94,0** (dont `io_send` 84 : sur loopback l'envoi déroule aussi la réception chez le client en softirq, 39 ; `io_recv` 7 ; nftables 13 et `tpacket_rcv` 9 = pare-feu et socket `AF_PACKET` de la machine, bruit d'environnement) |
| métier | 2,1 |
| réseau côté utilisateur | 1,6 |
| fenêtre | 0,8 |
| parse | 0,6 |
| sérialisation, copies, autre | 0,9 |

Soit ~3,7 µs de thread métier par op, dont ~0,2 µs en espace utilisateur : sans
pipeline, le métier est presque entièrement occupé par les appels système d'envoi. Les
sortir est le gain attendu ; le critère ×2 de §13.2 est prudent, la limite passe aux
workers et aux clients. Sur vraie carte l'envoi coûte moins (pas de réception du pair
dans le même contexte) : proportion à remesurer à deux machines.

**Latence d'une seule connexion** (memtier 1 client, sans pipeline, SET:GET 1:4, 100 o) :
13,2 µs en moyenne, p50 15, p99 23, p99.9 39 µs, 66 k ops/s ; avec SQPOLL 13,0 µs,
p99 23 µs. Référence du critère « ≤ 1,5 × » (§13.2) : **≤ ~20 µs en moyenne**.

À 3 cœurs (`SEND_ASYNC`, 2 workers io-wq), le thread métier est le goulot : 97 % occupé
sur fanout-1000, workers à 52 % ; il y coûte 40 ns user par livraison contre 18 à 1 cœur
(défauts de cache entre cœurs soupçonnés : tampons et `rc` écrits ici, lus là-bas).

---

## 2. Options écartées

| option | pourquoi non |
|---|---|
| K anneaux SQPOLL | un cœur brûlé par anneau sous trafic : jugé invendable |
| K anneaux servis par le même thread | le travail retombe sur ce thread (`DEFER_TASKRUN`) |
| recv simples sur io-wq (`RECV_ASYNC`) | mesuré en perte, y compris sous SQPOLL (RUNTIME_ARCH §6.4) |
| multiplexeur eBPF, kernel bypass | recherche / machines dédiées seulement (version du 2026-10-24) |
| vol de messages entre workers | casse l'ordre du flux d'une connexion, les tampons appartiennent à l'anneau du propriétaire, cache froid ; on déplace des connexions entières (§8) |
| worker Pub/Sub dédié | le mapping existe toujours (déplacé), et l'ordre devient dur : deux émetteurs pour une connexion (l'accusé de `SUBSCRIBE` doit précéder le premier message) ; bloquantes non couvertes |
| listes d'abonnés par worker | gardée en réserve : si l'écriture des slots dans les anneaux coûte trop au métier sur les très gros fan-out (§6) |
| copie des réponses dans une zone (version du 2026-10-24) | remplacée par les pointeurs + acquittement (§4) |
| encodage RESP par le worker, réponses en vocabulaire fermé (version du 2026-12-12) | réponses composées impossibles à désigner (valart déplace ses champs), `rc` + acquittement pour chaque petite valeur ; le métier encode (6 % de son temps en pipeline, §1.2) et ne transmet que des pointeurs larges |
| réponse écrite dans l'emplacement de la requête (anneau unique) | une bloquée coinçait l'index cumulé ; l'anneau `Out` séparé avec « entrées ≤ Req » donne la même garantie |
| « c'est libre » par iovec | iovec déjà libérés à la lecture ; un Ack cumulé par connexion dit tout (flux ordonné) |
| copie chez le worker du reste d'un client lent | RAM et CPU à chaque envoi pour un cas rare ; l'épingle est bornée par la limite de sortie et le GC recopie les `SharedByte` partagés |
| acquittement cumulé global | un client lent épinglerait tout ce qui suit |
| sonnette en XOR | deux envois sans lecture remettraient le bit à 0 : OU obligatoire (§7) |

---

## 3. Architecture

```
socket d'écoute (worker 0)            thread métier (1)                 workers (N)
──────────────────────────            ─────────────────                 ───────────
accept → Open{fd, addr, cpu} ───────► choisit le worker, slot + epoch
                                      Adopt{fd, slot} (anneau Out) ───► arme recv multishot
                                                                        recv → assemble → parse
                                                                        valeurs → SharedByte (blocs prêtés)
                                      ◄──── Req{slot, epoch, cmd, ptrs} (arguments dans SES tampons)
                                      exécute, encode dans son tampon
                                      Out{ptr, len, conn | n req} ────► rend les tampons des n Req
                                        (iovec si ZC)                   recopie les iovec, sendmsg
                                      ◄───────── Ack{conn, jusqu'à n} ─ (voie contrôle)
                                      jalons : drop des ZC, blocs rendus
```

- Chaque worker : son anneau io_uring (`DEFER_TASKRUN`, recv multishot, tampons fournis),
  ses connexions, sa mémoire (prêtée, §5). Il ne décide rien : il exécute les ordres du
  métier (adopter, fermer, envoyer) et lui rapporte les faits (connexion ouverte, coupée,
  entrées envoyées) ; il répond seul à ce qui ne dépend pas de la base (§4.3).
- Métier : un seul point d'attente (son anneau : AOF, fichiers, timers, plus un futex
  pour la sonnette, §7). Aucune I/O réseau (réplication hors v1, §9).
- Rien n'est partagé en écriture entre threads hors les SPSC et les sonnettes ; les
  octets du tampon de sortie et des `SharedByte` sont lus par les workers sans être
  modifiés (le `rc` n'est touché que par le métier, sauf à la création d'une valeur par
  un worker, §5.1).

---

## 4. Protocole (modèle arrêté le 2026-12-14)

Principe : le métier est la **source des données**, rien de plus. Il ne reçoit que ce
dont il a besoin (une commande parsée, des pointeurs sur ses arguments), il écrit ses
réponses en octets RESP dans **son** tampon de sortie, et ne transmet au worker que des
pointeurs larges vers ces octets. Le worker fait les entrées/sorties, le parse,
l'assemblage des iovec ; il répond seul à tout ce qui ne dépend pas de la base.

### 4.1 Anneaux par worker

| anneau | sens | entrée | contenu |
|---|---|---|---|
| requêtes | W → M | 64 o | `Req` (§4.3) ; le métier peut cesser de le lire (frein) |
| contrôle | W → M | 16 o | `Ack`, `Closed`, `Open`, `Mem`, `SetName` ; le métier le vide **toujours**, en premier |
| sortie `Out` | M → W | 16 o | réponses, pushs, et contrôle (`Adopt`, `Close`, configuration, `Mem`) |
| iovec | M → W | 16 o | tableaux d'iovec désignés par les entrées `Out` (bump) |

Deux voies W → M, car une seule interbloquerait : métier qui freine → voie pleine de
requêtes → le worker ne peut plus acquitter → le métier ne libère plus rien.
Tailles de départ : 4 096 entrées par anneau (requêtes 256 Kio, contrôle, `Out` et iovec
64 Kio chacun), à revoir à la mesure.

### 4.2 Entrée de sortie `Out`

```rust
#[repr(C)]
struct Out {     // 16 o : 4 par ligne de cache
    ptr: u64,
    len: u32,    // < 0xFFFF_0000       : segment contigu (ptr, len) du tampon de sortie
                 // 0xFFFF_0000 | n     : ptr → n iovec dans l'anneau d'iovec
                 // autres valeurs hautes : contrôle (Adopt, Close, Config, Mem…), argument dans ptr
    conn: u32,   // slot (24 bits) | nombre de Req couvertes (8 bits ; une fenêtre ≤ 64)
}
```

- **Une entrée par groupe de réponses d'une connexion** : le métier exécute les frames
  d'une connexion à la suite et écrit leurs réponses à la suite ; le groupe est un seul
  segment contigu. Seules les ZC le coupent : `[réponses + en-tête $len][ZC][\r\n + suite]`,
  2 × ZC + 1 iovec — c'est la structure de la réponse, pas un défaut de contiguïté.
- **iovec au format du noyau** (`{base, len}`) : écrits tels quels par le métier ; le
  worker les **recopie** dans son tableau d'envoi (il regroupe de toute façon plusieurs
  entrées d'une connexion dans un `sendmsg`, et avance son tableau sur un envoi partiel).
- **Libération de l'anneau d'iovec sans message** : il est alloué dans l'ordre des
  entrées `Out`. Le métier tient, dans sa mémoire, `iov_end[k]` (fin des iovec de
  l'entrée k) et une copie de l'index de lecture `Out` du worker ; il ne relit l'index
  publié (`load(Acquire)`, une ligne chez le worker) que quand sa copie dit « plein » :
  une fois par tour d'anneau. Cas courant : écritures locales seulement, aucun atomique.
- Ordre FIFO par worker : un `Close` passe avant toute réutilisation du slot ; ce sens n'a
  pas besoin d'`epoch`. Une plage en ligne à cheval sur deux blocs du tampon passe en forme
  iovec (deux segments).

### 4.3 Requêtes : zéro copie des arguments

- `Req` (64 o) : `{slot, epoch, commande, arguments}` ; les arguments sont des **pointeurs
  dans les tampons de réception du worker** (clé d'un GET, d'un SET, champ, membre,
  bornes) : le métier les lit sur place, **aucune allocation**. Arguments nombreux : la Req
  pointe un objet dans la mémoire du worker (`SmallArray` en ligne si peu nombreux).
- **L'entrée `Out` qui couvre une Req vaut acquittement** de ses tampons (champ « Req
  couvertes ») : compteur par tampon fourni chez le worker (mode incrémental : un tampon
  mêle plusieurs connexions), rendu au noyau quand toutes ses Req sont couvertes.
- `epoch` nécessaire dans ce sens seulement : une Req peut arriver pour un slot que le
  métier vient de fermer ; il la jette.
- **Copies, toutes chez le worker** : frame à cheval sur deux tampons (réassemblage) ;
  arguments d'une commande bloquante (parquée, elle garderait son tampon indéfiniment) ;
  file `MULTI`. Valeurs stockées : écrites par le worker en `SharedByte` dans ses blocs
  prêtés (§5.1), stockées telles quelles par le métier.
- Le worker répond seul : `PING`, `ECHO`, `QUIT`, `HELLO`, `AUTH`, erreurs d'arité et de
  syntaxe, `+QUEUED`. Inactivité : le worker ferme et envoie `Closed{Idle}`.
- Copie des lignes des clés : arrivées dans le cache du cœur du worker (copie du noyau),
  lues par le métier d'un autre cœur. À précharger au début de la fenêtre AMAC.

### 4.4 Réponses : le métier encode, le worker envoie

- Le métier encode comme aujourd'hui (`out`, réponses composées comprises : `HGETALL`,
  `ZRANGE`, `INFO`…) dans son **tampon de sortie** : blocs de 64 Kio, pages dédiées de
  `RxAlloc` (octets à vie courte qui ne bougent pas : pas de mitage des pages
  déplaçables ; une page dont tous les blocs sont rendus part d'un coup).
- **ZC** au-delà d'un seuil : la valeur (`SharedByte`, `rc` + 1) est désignée par un
  iovec au lieu d'être copiée. Seuil **mesuré sur le coût du métier** (copie contre
  clone + jalon + `drop` à l'Ack, qui retouche un en-tête souvent froid), probablement
  plus bas qu'aujourd'hui : le métier est le goulot, les workers et le noyau peuvent payer.
- Worker : regroupe par connexion, recopie les iovec, un `sendmsg` par connexion et par
  tour. Aucun tampon d'écriture.

### 4.5 Libération : Ack cumulé par connexion, jalons

- Le worker publie sur la voie contrôle `Ack{conn, n}` après chaque complétion d'envoi :
  toutes les entrées `Out` ≤ n de cette connexion sont envoyées (flux TCP ordonné ; une
  entrée envoyée en partie ne compte pas ; une connexion fermée acquitte tout).
- Métier, par connexion : une **chaîne de jalons écrite dans le tampon de sortie** (pas de
  `Vec` : règle « tout octet à vie indéterminée est déplaçable »), ~24 o :
  `{suivant, n° d'entrée, SharedByte (ZC) | bloc quitté}`. Un jalon n'est écrit que pour
  une ZC ou un changement de bloc ; une réponse ordinaire n'en écrit pas.
- Compteur par bloc de sortie : connexions qui y ont des octets non acquittés + jalons
  qu'il contient. À l'Ack : parcours depuis la tête tant que `n° ≤ n` (`drop` des ZC,
  en préchargeant les en-têtes des jalons suivants ; décrément des blocs quittés).
  O(ZC + changements de bloc), sans atomique.
- Client lent : épingle ses blocs et ses ZC, **borné par la limite de sortie** ; le GC
  recopie déjà un `SharedByte` à `rc` > 1 au lieu de le déplacer (ancienne copie rendue au
  dernier `drop`). Pas de copie « au cas où » chez le worker.
- Le métier connaît les octets en vol par connexion : c'est son `output_full`, et la
  limite de sortie (`client-output-buffer-limit`) reste chez lui → `Close`.

### 4.6 Anneaux pleins : le métier ne bloque jamais

- **Réponses : nb d'entrées `Out` ≤ nb de Req** (une entrée couvre ≥ 1 Req) : l'anneau de
  sortie ne peut pas déborder du fait des réponses. Une bloquée n'est pas couverte avant
  son réveil : la règle tient.
- **Pushs** (message Pub/Sub, contrôle) : hors de la règle. Anneau `Out` d'un worker plein
  → file de débordement de ce worker côté métier (FIFO ; dès qu'elle n'est pas vide, tout
  ce qui va à ce worker y passe, pour l'ordre), comptée dans le budget. Au-delà d'un
  seuil : **frein global**, le métier cesse de lire les requêtes de **tous** les workers
  (les publieurs d'un worker remplissent l'anneau d'un autre), continue de vider la voie
  contrôle et de reverser le débordement. Pas d'interblocage : un worker vide son anneau
  sans attendre le métier, et coupe un abonné lent à sa limite de sortie.
- Voie contrôle pleine : le worker garde l'Ack dans l'état de la connexion (cumulé : seul
  le dernier compte, O(1)) et l'envoie plus tard. Requêtes pleines : il cesse de parser
  puis de lire ses sockets (TCP freine).

### 4.7 MULTI / EXEC

Le worker met en file les commandes parsées (arguments recopiés dans sa mémoire, file
bornée par connexion) et répond `+QUEUED` ; une erreur de syntaxe marque la transaction
(`EXECABORT` au `EXEC`). `EXEC` → une seule Req qui pointe la file ; le métier exécute le
lot d'un tenant et rend un tableau. `WATCH` va au métier (versions des clés).

### 4.8 Grosses réponses, bloquées

- Grosses réponses (`KEYS`, plages, jobs par tranches) : **comme aujourd'hui** ; le métier
  parque la connexion sur les octets en vol (§4.5) au lieu de `output_full`.
- Bloquée servie : ses réponses partent dans le flux de la connexion comme les autres,
  et couvrent sa Req.

### 4.9 Fermetures

- Client qui coupe : `Closed{slot, epoch, raison}` → le métier nettoie (abonnements,
  bloquées, `WATCH`), relâche les jalons de ce slot ; le worker attend ses envois en
  cours puis libère.
- Serveur qui coupe (`CLIENT KILL`, limite de sortie, `QUIT`, arrêt) : `Close` dans
  l'anneau `Out`, après la dernière réponse.
- Arrêt (`SHUTDOWN`) : plus d'accept, plus de lecture de requêtes nouvelles ; tout ce qui
  est reçu est exécuté et envoyé, anneaux vidés, `Close` partout, `join` des workers,
  piles et blocs rendus.

### 4.10 État de connexion et configuration

| métier | worker |
|---|---|
| nom (`CLIENT SETNAME` lui est transmis : le registre de `CLIENT LIST`/`KILL` voit tous les workers), adresse (reçue à `Open`), abonnements, `WATCH`, bloquée, octets en vol et jalons, worker propriétaire | authentification, socket, tampons de réception, parse en cours, file `MULTI`, dernière lecture (inactivité) |

Configuration utile aux workers (`requirepass`, limites d'entrée, délai d'inactivité) :
message de contrôle dans l'anneau `Out` à chaque `CONFIG SET` concerné.

---

## 5. Mémoire des workers

- **Toute** la mémoire d'un worker est prêtée par le métier, par blocs de 2 Mio (tampons
  de réception fournis à l'anneau, réassemblage, tableaux d'iovec d'envoi, file `MULTI`,
  structures des connexions). Le worker alloue lui-même dedans (bump + classes de taille
  locales) ; il rend un bloc vide au métier, ou sur demande (rognage, comme
  `RADIXOX_MEMORY_DECAY`).
- Pourquoi : `RxAlloc` n'a qu'un thread propriétaire. Tout autre thread qui alloue passe
  par `direct::alloc` (un mmap par allocation : inutilisable) ; libérer de la mémoire du
  propriétaire depuis un autre thread fait avorter (`foreign_free`). Le code des workers
  n'utilise donc **jamais** l'allocateur global : garde en debug (allocation globale
  depuis un worker → abort), conteneurs à allocateur explicite.
- Comptabilité exacte par construction : le métier sait ce qu'il a prêté (`maxmemory`,
  `INFO`). Réserve : le worker redemande un bloc sous un seuil bas, pour ne pas attendre.
  Refus (budget épuisé) → le worker cesse de lire (contre-pression TCP).
- Règle générale : **on ne libère que ce qu'on possède** ; tout ce qui traverse revient à
  son propriétaire par acquittement (octets du métier) ou n'est jamais libéré par
  l'autre (tampons du worker).

### 5.1 Valeurs stockées : `SharedByte` écrits par les workers (option B, dans la v1)

Décidé le 2026-12-14 : le métier n'alloue ni ne copie les valeurs qu'il stocke.
- Le métier prête à chaque worker **K = 4 blocs de 64 Kio** du pool (recharge quand il en
  reste moins d'un). Le worker y écrit les valeurs (`val` d'un SET, champs d'un HSET…)
  au format `SharedByte` (bump) et envoie des `SharedByte` prêts ; le métier ne fait plus
  que relier un pointeur dans l'arbre. Le worker cède un bloc plein et en reçoit un autre
  dans le même message.
- **Compteur coupé en deux** : le worker compte ses allocations (+n) chez lui ; le métier
  compte ses libérations (−m) dans **sa** table indexée par bloc (hors du bloc : pas de
  faux partage), négatif tant que le bloc n'est pas cédé. À la cession : vivants = n − m.
  Un seul écrivain par compteur, sans atomique.
- `rc` écrit une fois par le worker à la création, puis par le métier seul (publication
  SPSC `Release`/`Acquire`). Le worker ne retouche jamais une valeur envoyée.
- Un bloc prêté n'est ni recyclé ni compacté par le GC (comme une nursery) ; cédé, c'est
  un bloc ordinaire du pool (valeurs mortes rendues par les `drop` normaux, GC).
- Valeur plus grande qu'un bloc : reste dans le tampon de réception, le métier la copie
  (rare).

---

## 6. Pub/Sub et routage

- Table `slot → worker` côté métier, écrite par lui seul.
- Publish : la trame est encodée **une fois** dans le tampon de sortie ; chaque abonné
  reçoit une entrée `Out` qui la désigne, avec un jalon par abonné et un compteur sur la
  trame (rendue au dernier Ack). Débordement et frein global : §4.6.
- Abonné lent : coupé à sa limite de sortie (§4.5).
- Réserve (§2) : listes d'abonnés par worker (une entrée par worker et non par abonné) si
  le très gros fan-out coûte trop au métier.

---

## 7. Sonnettes, attente, sommeil

### 7.1 Sonnette

- Un mot atomique, un bit par worker. Worker : écrit dans son SPSC, publie sa queue,
  **puis** `ready.fetch_or(1 << id, Release)`. Métier : `ready.swap(0, Acquire)`, parcourt
  les bits (`trailing_zeros`), vide chaque anneau. Pas de perte : bit posé après la
  publication, anneau vidé après la prise du bit ; au pire un passage pour rien.
- Contention de la ligne : sonner **une fois par lot**, et seulement si l'anneau était
  vide à l'écriture.
- \> 64 threads : tableau de mots + mot de résumé.
- Équité : départ tournant, budget par anneau et par tour.
- Sens métier → worker : même mécanisme, une sonnette par worker.

### 7.2 Sommeil

- Bit « endormi » réservé dans la sonnette, posé avant d'attendre. Le worker ne fait
  `futex_wake` que si son `fetch_or` le renvoie : aucun appel système sous charge.
- Un seul point d'attente par thread : le futex est armé **dans l'anneau**
  (`IORING_OP_FUTEX_WAIT`, noyau ≥ 6.7 ; on exige 6.12). Métier : AOF, fichiers, timers et
  sonnette dans le même `enter`. Worker : sockets et sonnette de réponses idem. Repli :
  `MSG_RING`.

### 7.3 Attente active légère, adaptative

- Le piège : une connexion qui enchaîne sans pipeline, chaque côté qui s'endort dès qu'il
  n'a plus rien → deux réveils par requête (quelques µs chacun) pour ~200 ns de travail.
- Instructions : `pause` ; mieux, attendre sur la ligne de la sonnette (`MONITORX` /
  `MWAITX` sur AMD — à vérifier en espace utilisateur sous Linux —, `UMONITOR` / `UMWAIT`
  / `TPAUSE` sur Intel), repli `pause`.
- Pendant l'attente : sonnette **et** drapeau `IORING_SQ_TASKRUN` de son anneau (mémoire
  partagée avec le noyau, lecture gratuite). Avec `DEFER_TASKRUN` la queue de complétion
  ne bouge qu'à notre `enter` : drapeau levé → `enter(GETEVENTS)` sans attente
  (comme server.rs aujourd'hui).
- Durée : longue si du travail est attendu (worker avec des requêtes en vol ; métier qui
  vient de recevoir), courte sinon ; ajustée sur le délai observé entre « plus rien » et
  le travail suivant (comme un mutex adaptatif) ; plafond configurable.
- Métriques : réveils/s, attentes actives suffisantes, sommeils. Réveils ≈ requêtes = le
  ping-pong.

---

## 8. Placement, migration, nombre de workers

- **v1** : un seul socket d'écoute (worker 0). `Open{fd, addr, incoming_cpu}` → le métier
  choisit (le moins chargé ; le worker du cœur de la file réseau via `SO_INCOMING_CPU`) →
  `Adopt`. Un descripteur appartient au processus : rien à transférer, il suffit que le
  worker choisi l'utilise (`MSG_RING` + `IORING_MSG_SEND_FD` si les sockets deviennent
  des fichiers enregistrés).
- **v2, migration** d'une connexion entière, demandée par le worker, orchestrée par le
  métier (seul écrivain de la table) :
  1. sortie : le métier bascule la table et pose `Handoff{slot → B, jusqu'à l'entrée S}` dans
     l'anneau de A ; toute entrée au-delà de S part directement chez B, qui le garde
     jusqu'à recevoir le socket ; A annule son recv, passe socket, restes non envoyés
     (≤ S) et parse en cours à B (`MSG_RING`) ; B recolle par séquence ;
  2. entrée : le métier ne traite les requêtes de B pour ce slot qu'après le
     `HandoffDone` de A (anneau FIFO : toutes les requêtes lues par A sont passées).
- **v3** : politique automatique (charge, hystérésis) et nombre de workers dynamique
  (réduire = migrer toutes les connexions d'un worker ; augmenter = démarrer puis migrer).
- Limite : une seule connexion très chargée reste sur un worker (un flux TCP se lit et
  s'écrit dans l'ordre).

---

## 9. Ce qui reste au métier

- Liens de réplication : **hors du binaire v1** (décidé le 2026-12-14) ; piste pour plus
  tard : le worker 1 écrit l'AOF.
- AOF et fichiers, sur son anneau. Le **contenu** du journal est produit par le métier
  seul (`journal_finish` ; `Ctx` des commandes custom) ; `appendfsync always` : le métier
  retient la réponse jusqu'au fsync (les `holds` en positions absolues disparaissent).
- Timers, GC, compactage, `maxmemory`, BGSAVE : inchangés.

---

## 10. Commandes custom (CUSTOM_CMDS_DESIGN)

Trois fonctions, le type de chacune dit où elle tourne :
- `parse` (worker, sans `Ctx` : ne peut pas toucher l'arbre) → `Parsed<'a>` qui emprunte
  les tampons du worker ; erreur d'argument répondue par le worker ; peut calculer les
  clés du `plan` AMAC (§3bis), ce qui ouvre les séries AMAC aux customs sans coût métier ;
- `run` (métier) : `Req::Custom{id, parsed}`, l'id indexe la table statique ;
- réponse : `cx.reply()` encode dans le tampon de sortie du métier (§4.4), comme toute commande.

Journal : effets seuls (CUSTOM_CMDS_DESIGN §4) ; `parse` n'est jamais rejoué.

---

## 11. Embarqué

Un thread de l'application est un « worker » : même SPSC, `Req`/`Resp`, sans socket ni
RESP. La réponse est le `SharedByte` lui-même (lecture directe de l'arbre) ; type Rust
dont le `Drop` envoie l'acquittement. À soigner : valeur gardée longtemps = mémoire
épinglée (limite, métrique, option « copier et acquitter ») ; aller-retour isolé = deux
réveils (API par lots / asynchrone) ; application mono-thread : appel direct de `Core`,
sans anneau.

---

## 12. Repli epoll

Conçu le 2026-12-28 sur les workers de RUNTIME_ARCH §6.6 ; étapes 1 à 3 faites le même jour. But : tourner là où io_uring
est interdit (seccomp de Docker) ou trop vieux (noyau < 6.12). Pas un mode rapide : un appel système
par `recv` et par `send`.

**Principe : le métier ne sait pas ce qu'il y a derrière.** Il donne des `Order`, reçoit des
`Completion` ; le contrat (réception continue, `more` jusqu'à la dernière, un envoi en vol par
connexion) ne parle pas d'io_uring. Sans io_uring, il y a donc toujours au moins un worker, et le
métier n'a ni anneau ni epoll : il dort sur son futex, avec le délai du prochain timer.

### 12.1 Worker réseau

- **Descripteurs** : `Open` les rend non bloquants et les ajoute une fois, `EPOLLIN | EPOLLOUT |
  EPOLLRDHUP | EPOLLET`. Un front n'est annoncé qu'une fois : deux bits par slot (lisible, inscriptible)
  le retiennent, effacés sur `EAGAIN`. Ni `epoll_ctl` ensuite, ni réveil en boucle quand les tampons
  manquent.
- **Recv** : lisible, relancée et un tampon libre → `recv` à la suite dans le tampon courant. Le worker
  lit l'anneau de tampons à la place du noyau (même mémoire, même `provide`) et remplit `bid`,
  `buf_more`, `more` comme lui. Un `recv` par connexion et par tour, pour l'équité.
- **Send** : essai tout de suite ; `EAGAIN` → l'ordre attend le bit inscriptible. Un envoi partiel est
  rendu tel quel : le cœur sait déjà renvoyer la suite, iovecs compris.
- **Annulation** : rien n'est en vol dans le noyau. L'ordre en attente est oublié, le worker produit
  lui-même `ECANCELED`.
- **Réveil** : epoll n'attend pas un futex. La cloche du worker devient un `eventfd` dans son epoll ;
  même protocole (écrire, barrière, réveiller seulement s'il dort).
- **Mémoire** : fixe, dans la région : un descripteur, un ordre d'envoi et quelques bits par slot.

Mesuré une fois, machine occupée, 32 connexions, 2 workers (ordre de grandeur) : 241 K/s contre 237 à
io_uring sans pipeline, 1,98 M/s contre 2,02 en pipeline 16 ; CPU des workers à 2–5 points près.

### 12.2 Ce que le métier fait encore dans son anneau

| quoi | sans io_uring |
|---|---|
| liens de réplication sortants | fait : chez les workers, dans les deux modes (`Order::Connect`) |
| fichiers (AOF, saves, renommages) | threads bloquants, même file d'ordres : deux pour l'AOF (écritures, `fsync`), un pour les saves ; l'ordre de la file remplace `IO_LINK` |
| fin du thread de fusion (futex) | le métier regarde toutes les 10 ms (`MERGE_POLL`) : la fusion dure des secondes |
| signaux | `signalfd` dans l'epoll du worker 0, qui sonne le métier (`signal_master`) |

**Threads de fichiers** (`workers/files.rs`, ✅ 2026-12-28, `RADIXOX_FILE_THREADS=yes`, aussi avec
io_uring) : un pour les écritures des saves, un pour les suites de fichiers (création, renommage,
suppression, réservation), et si l'AOF est activé au démarrage un pour ses écritures et un pour ses
`fsync`. Le `fsync` lié à une écriture (`continuous`) reste sur le thread des écritures.
Un appel à la fois, dans l'ordre. Mémoire fixe au registre, aucun tampon à eux. Le thread de fusion
reste à part. Un ordre ne retient qu'un **numéro** de descripteur (io_uring prend le fichier à la
soumission) : à l'arrêt, les files sont vidées avant la save finale.

Latences, SET/GET 1:1 de 1 000 o à 80 K/s, métier sur un cœur, fichiers **en RAM** (tmpfs : isole le
travail du métier, ne dit rien du disque), 2 passages, ms :

| | p99 save | p99.9 save | p99 `everysec` | p99.9 `everysec` |
|---|---|---|---|---|
| anneau seul (défaut) | 0,74–0,80 | 2,04–2,05 | 2,00–2,02 | 2,38–2,40 |
| io-wq (`RADIXOX_FILE_CPUS`) | 0,46–0,51 | 1,08–1,14 | 0,60–0,62 | 1,28–1,37 |
| threads | 0,44–0,48 | 1,02–1,05 | 0,47–0,49 | 1,17–1,22 |

**L'AOF n'y est presque pour rien** : ces chiffres `everysec` contiennent une réécriture automatique
(400 Mo venaient d'être chargés). Même charge ensuite, 2 passages, p99 / p99.9 en ms :

| | sans AOF | `everysec` sans réécriture | `everysec` avec réécriture |
|---|---|---|---|
| anneau seul | 0,21 / 0,38 | 0,21–0,24 / 0,63–0,65 | 1,96–1,98 / 2,22–2,53 |
| anneau + threads de fichiers | 0,21 / 0,34–0,40 | 0,21 / 0,34–0,37 | 0,29–0,30 / 0,78–1,10 |
| epoll (1 worker) | 0,26–0,27 / 0,78–0,94 | 0,25–0,26 / 0,69–1,11 | 0,36–0,40 / 1,15–1,70 |

**Lecture corrigée le même jour** : « anneau seul » laissait la compression du dump sur le cœur du
métier (`RADIXOX_CPU_PIN` sans `RADIXOX_FILE_CPUS`), les deux autres non. Threads sans
`RADIXOX_FILE_CPUS` : p99 1,12–1,14, p99.9 2,03–2,04 pendant une réécriture. Une bonne part du gain
vient donc de la compression sur un autre cœur, pas des écritures.

**Pauses trouvées et corrigées** (sonde PING + `perf` horodaté), les mêmes dans tous les modes :

| cause, dans le métier | pause | correction |
|---|---|---|
| `fallocate` du palier suivant de l'AOF, tous les 64 Mio | 13–15 ms | demandé hors de la boucle à mi-palier (`FsWork::Reserve`) ; s'il tarde, le journal attend, pas le métier |
| dernier `close` des temporaires supprimés d'une save (rend leurs pages) | 25–30 ms pour 400 Mo | `BgSave::retire` : fermés par la file `Trash` |

Et une propre aux threads : les suites de fichiers partageaient le thread des saves, les correctifs
n'avaient plus de tampon et les écritures des clients attendaient (max 11 ms) ; elles ont le leur.
Durées en RAM (tmpfs), où ces appels coûtent plus que sur ext4 (`fallocate` y était < 1 ms).

Après, réécriture comprise, max en ms : 1,8–2,0 (threads), 2,3 (epoll), 2,6–5,5 (anneau), 2,0–9,5
(io-wq). Sans réécriture : 1,7–3,6. Un jeu tournait : une partie du reste est l'attente du cœur
(107 ms en 7 s pour le métier).

**Contre Valkey 9.2.1** (même charge en RAM, thread principal sur un cœur, fichiers et réécriture sur
2 autres, réécriture lancée à la main, 2 ou 3 passages, un jeu tournait), ms :

| | RadixOx, anneau + threads : p99 / p99.9 / max | Valkey : p99 / p99.9 / max |
|---|---|---|
| réécriture | 0,30–0,33 / 0,81–0,89 / 1,8–2,0 | 0,46 / 0,85–0,97 / 2,4–5,2 |
| `everysec` | 0,26–0,29 / 0,72–0,98 / 1,8–2,1 | 0,43–0,44 / 0,82–0,90 / 1,9–2,1 |
| sans AOF | 0,26–0,29 / 0,61–0,81 / 1,8 | 0,39 / 0,73–0,81 / 1,8–1,9 |

Le max de ~2 ms existe sans AOF chez les deux : sans doute le plancher de la machine ce jour-là.

**`fsync` lents** (2026-12-29) : écritures et `fsync` de l'AOF partageaient un thread. Une seule
écriture (4 Mio) passait par `fsync`, et `aof_max_pending` (4 Mio) garait les clients au bout de
~100 ms. Même charge, fichiers en RAM, chaque `fsync` retardé par `strace -e inject`, un passage de 5 ou 8 s,
un jeu tournait, débit / max :

| `fsync` | un thread | deux threads | Valkey 9.2.1 |
|---|---|---|---|
| 500 ms | 48 K/s / 401–416 ms | 80 K/s / 1,9 ms | 80 K/s / 6,1 ms |
| 1,5 s | 3 K/s / 4,5 s | 80 K/s / 1,9 ms | 80 K/s / 16,8 ms |

**Reprise, dans l'ordre** :
1. `everysec` sur SSD saturé : pauses de 0,4 à 2,4 s, io-wq comme threads (débit 80 → 41–63 K/s).
   Une cause trouvée et corrigée le 2026-12-29 pour les threads (« `fsync` lents » ci-dessous).
   Reste : io-wq, et le vrai SSD, où une écriture peut attendre le `fsync` en cours ;
2. `always` : à départager sur un disque stable (un passage à 1 K/s avec les threads contre 14 avec
   io-wq, SSD dégradé entre les deux : ne prouve rien, mais à vérifier) ;
3. compression du dump hors du cœur épinglé du métier par défaut (~1 ms de p99 pendant une save) ;
4. réplica : `fdatasync`, `rename`, `open` encore bloquants (`uring/core/repl.rs`) ;
5. vrai conteneur Docker (seulement simulé par seccomp), noyaux < 6.12 jamais essayés ;
6. threads de fichiers par défaut avec io_uring ? Après 1 et 2. Regrouper les écritures voisines
   d'une save (`pwritev`) seulement si un NVMe le justifie.

À refaire sur un vrai disque au repos avant de changer le défaut (le SSD était pris ce jour-là), avec
`always` et une save pendant l'AOF.

**Valeurs froides sur disque (idée, plus tard)** : la clé reste dans l'arbre, la valeur part dans un
fichier jetable au redémarrage. Lectures au hasard : il en faut beaucoup à la fois, donc io_uring
(IOPOLL si le NVMe a des files de polling), sinon plusieurs threads sur une file commune ou l'AIO de
Linux (`io_submit`, fin sur `eventfd`). `FileOrder` y gagnera une lecture ; à part des threads ci-dessus.

### 12.3 Ordre

1. ✅ (2026-12-28) Liens de réplication chez les workers, sous io_uring : le métier n'a plus de socket.
2. ✅ (2026-12-28, `RADIXOX_IO_ENGINE=epoll`) Worker epoll (`workers/epoll.rs`) ; `workers/net_tests.rs` tourne sur les deux, puis la suite d'intégration, le métier
   gardant son anneau pour les fichiers.
3. ✅ (2026-12-28) Threads de fichiers, sommeil sur futex, signaux, fin de la fusion : plus d'io_uring du tout. Choix au lancement : io_uring
   s'il s'ouvre, sinon epoll, dit dans `INFO` et au démarrage.

---

## 13. v1

### 13.1 Périmètre

Tout passe par les workers : Pub/Sub, bloquées, grosses réponses, `MULTI`,
`AUTH`, `CLIENT LIST`/`KILL`, délais d'inactivité, limites, `SHUTDOWN`. Sans
réplication. io_uring seulement, placement à l'accept, pas de migration. Binaire à part ; `radixox-nostd` reste
tel quel : A/B direct entre les deux binaires.

### 13.2 Critères de réussite (fixés avant de coder)

| charge | critère |
|---|---|
| pipeline 64, SET:GET 1:4 | ≥ +20 % |
| sans pipeline, centaines de clients | ≥ ×2 |
| **une connexion qui enchaîne sans pipeline** | latence ≤ 1,5 × celle d'aujourd'hui |
| mémoire au repos | pas pire |

### 13.3 Étapes

0. Ce document ; mesures de référence : répartition sans pipeline ni SQPOLL et latence
   d'une seule connexion (**faites le 2026-12-12**, §1.2).
1. **Parse sans allocation**, en deux temps, sans thread :
   a. *(fait le 2026-12-14)* champs de recherche empruntés : HDEL, HMGET, HINCRBY,
      HINCRBYFLOAT, SREM, SISMEMBER, ZSCORE, ZREM portent des `&[u8]` (ZSCORE −110
      instructions). Restent possédés ce qui est stocké (SET, HSET, SADD, LPUSH…), SMOVE et
      le Pub/Sub (`After` survit au tampon de la frame).
   b. contexte d'allocation injectable au parse, pour que le worker alloue les valeurs
      stockées dans ses blocs prêtés (§5.1).
2. Briques seules : SPSC, sonnette, attente adaptative, sommeil sur futex dans l'anneau,
   allocateur des workers dans des blocs prêtés, tampon de sortie par blocs (pages
   dédiées de `RxAlloc`) et chaîne de jalons ; tests déterministes d'entrelacement.
3. Un worker, GET/SET : accept, `Open`/`Adopt`, recv, parse, `Req` à pointeurs, valeurs
   en `SharedByte` dans les blocs prêtés (§5.1), entrées `Out` et iovec, `sendmsg`, `Ack`.
   Premières mesures ; seuil ZC (§16).
4. Fonction par fonction, la suite d'intégration tournant contre les deux binaires : Pub/Sub,
   bloquées, grosses réponses, `MULTI`, limites, `CLIENT`, inactivité, arrêt.
5. N workers, attente adaptative réglée, mesures contre §13.2.

### 13.4 Tests

- Suite d'intégration contre les deux binaires (`RADIXOX_TEST_BIN`).
- Protocole (sonnette, sommeil, fermeture, débordement, crédit, epoch) : entrelacements
  déterministes pas à pas, comme le faux noyau teste `Core`.
- Métriques `INFO` : profondeur des anneaux, réveils/s, part de l'attente active,
  mémoire prêtée par worker.

---

## 14. Dimensionnement (estimé, à mesurer à deux machines)

Coût réseau par op sans pipeline, vraie carte : recv ~1,3 µs + softirq ~1–1,5 µs + send
~1–2 µs + SPSC ~0,1–0,2 µs ≈ 3,5–5 µs. Métier pur ~190 ns par GET/SET (§1.2) → plafond
~3,5–4,5 M ops/s si les fenêtres rassemblent assez de connexions pour l'AMAC.

| sans pipeline | cœurs réseau | métier | machine |
|---|---|---|---|
| 1 M | ~4–5 | 1 | 8 cœurs |
| 2 M | ~7–10 | 1 | 12–16 cœurs |
| 4 M | ~14–20 | 1, à sa limite | 24–32 cœurs |

4 M ops ≈ 8 M paquets/s : en cloud, la limite de paquets de la VM cédera avant le métier.
Le métier sur son propre cœur physique (aucun worker sur son frère SMT).

**Argument** : une seule base, atomicité totale (transactions et commandes Rust sans
coordination, save cohérente) jusqu'à plusieurs millions d'ops/s ; Dragonfly coordonne
ses shards pour le multi-clés, Redis Cluster découpe la base. Sur très grosse machine et
clés indépendantes, un système entièrement découpé passe devant.

---

## 15. Choix d'implémentation de la v1 (2026-12-12)

- **Deux binaires.** `radixox-nostd` n'est pas touché. Le nouveau modèle vit dans un
  binaire à part ; la v1 est un essai. Tout ce qui est critique est écrit sans std dès le
  départ : mémoire prêtée et allocation des workers, anneaux io_uring, SPSC, sonnettes,
  futex (appels système directs, rustix). Threads : un petit helper `clone3` propre dès
  le départ, sans `std::thread` : pile prise au tas de `RxAlloc` (suite de granules de
  4 Kio, alignée, sans huge pages, étiquettes hors bande ; comptée dans la mémoire ;
  allouée et rendue par le métier, propriétaire) avec page de garde (`mprotect` du
  premier granule, remis en lecture-écriture avant de rendre la pile), `CLONE_VM | FS | FILES
  | SIGHAND | THREAD | SYSVSEM | PARENT_SETTID | CHILD_CLEARTID`, trampoline enfant en
  assembleur dans le même bloc que l'appel, `join` par futex sur le tid effacé par le
  noyau, puis la pile rendue au tas.
- **Garde d'allocation sans std.** Aujourd'hui `on_owner()` vaut toujours vrai sans std
  (raw_alloc.rs) : une allocation globale depuis un worker corromprait le tas sans bruit.
  Les piles des workers étant dans le tas, `on_owner()` devient « `rsp` hors du tas »
  (`!large::owns(rsp)`, une comparaison) : allocation depuis un worker → `abort`. Pas de `CLONE_SETTLS` : le binaire n'a pas de TLS
  (`%fs` = 0), tout accès TLS d'un worker fait une faute franche. Masque de signaux
  hérité : `spawn` après le blocage de SIGINT/SIGTERM (server.rs), seul le métier lit
  la signalfd.
  Le code des workers n'utilise ni `thread_local!` ni l'état global de `mono.rs` ni les
  slabs statiques.
- **Entrées/sorties.** Ni SQPOLL ni io-wq (aucun `IOSQE_ASYNC`) : chaque thread exécute
  ses I/O lui-même, ce qui permet beaucoup de workers. Anneaux en `SINGLE_ISSUER +
  DEFER_TASKRUN + TASKRUN_FLAG` comme aujourd'hui (ring.rs) : le noyau n'interrompt
  jamais le thread, le travail des complétions se fait à son `enter`.
- **`Req`.** 64 o, tous les champs de la commande (pointeurs dans les tampons du
  worker) ; arguments variadiques en `SmallArray` (en ligne s'ils sont peu nombreux)
  dans la mémoire du worker (§4.3).
- **Mémoire des workers.** Blocs demandés à `RxAlloc` par le métier et prêtés (§5) : la
  RAM reste comptée exactement par le code actuel ; le worker alloue dans ses blocs.
- **Réponses** : encodées par le métier dans son tampon de sortie, réponses composées
  comprises (§4.4) ; le worker n'encode rien.
- **Questions ouvertes** : §16.

## 16. Questions ouvertes

Tranché le 2026-12-14 (ancienne liste) : réplication hors v1 ; 1 worker par défaut
(`RADIXOX_IO_THREADS`) ; blocs de 2 Mio pour la mémoire propre des workers, 4 × 64 Kio de
pool pour les valeurs (§5.1), valeur plus grosse qu'un bloc copiée par le métier.

Reste, à mesurer plutôt qu'à décider :
1. Seuil ZC : coût métier de la copie contre clone + jalon + `drop` à l'Ack.
2. Tailles des anneaux (4 096 entrées au départ) et des blocs de sortie (64 Kio).
3. `MWAITX` / `UMWAIT` en espace utilisateur sous Linux sur le 7600X (§7.3), repli `pause`.
4. Banc des entrelacements déterministes (§13.4) : étendre le faux noyau de `uring`
   plutôt qu'écrire un banc à part.
5. Placement des cœurs : métier seul sur son cœur physique (aucun worker sur son frère
   SMT) ; à valider à la mesure.

---

## 17. Alternative : agrégateurs et commandes étiquetées (2026-12-22, non décidée)

Idée de l'utilisateur, notée à la place de la v1 mise en attente. Au lieu de partager la
mémoire entre threads (§4, §5), des **agrégateurs** reçoivent les connexions des clients
(TCP, souvent sans pipeline) et les multiplexent vers RadixOx sur peu de connexions
pipelinées (AF_UNIX en local). On copie, on ne partage rien.

### 17.1 Pourquoi

- Sans pipeline, le métier passe **94 % de son temps dans le noyau** (§1.2 : 272 k ops/s,
  `io_send` surtout) ; en pipeline 64 il fait ~3,2 M ops/s. Agrégé, il ne voit plus que
  des pipelines profonds : son meilleur régime.
- Le travail réseau passe aux agrégateurs (~270 k ops/s par cœur, comme aujourd'hui le
  métier sans pipeline) : même nombre de cœurs que la v1 (§14).
- **Disparaît** : arguments sans copie, mémoire prêtée et allocateur injectable, `Ack`
  cumulés et jalons, threads `clone3` sans std et garde d'allocation, sonnettes et
  attente adaptative. Un agrégateur qui plante ne fait pas tomber la base ; il s'écrit et
  se teste seul (std possible).
- Côté RadixOx : écoute AF_UNIX, commande `TAG`, parcage virtuel (§17.3). Le cœur sans
  I/O (`uring/core`) ne change pas de modèle.

### 17.2 Deux connexions par agrégateur

| connexion | contenu | ordre |
|---|---|---|
| **rapide** | pipeline RESP ordinaire : commandes courtes, atomiques, sans état de connexion (GET, SET, HSET, INCR…), blocs `MULTI`…`EXEC` | réponses dans l'ordre, appariées en FIFO par l'agrégateur |
| **étiquetée** | `TAG <id> <commande…>` : bloquantes (`BLPOP`, `BRPOP`, `BLMOVE`, `BZPOPMIN`…), grosses ou longues (`KEYS`, `SCAN`, jobs par tranches) | réponses dans le désordre, appariées par l'étiquette |

Le choix se fait dans l'agrégateur par une table des noms de commande. Un `HGETALL` sur un
très gros hash reste sur la voie rapide et retarde les autres clients de l'agrégateur :
même coût qu'une connexion pipelinée aujourd'hui, accepté en v1.

### 17.3 Format : rester en RESP valide

- Requête : une vraie commande, `TAG 12 BLPOP liste 0` : parse et dispatch normaux (comme
  `EXEC`, qui porte d'autres commandes).
- Réponse : `*2\r\n:12\r\n<réponse>` : l'agrégateur lit l'en-tête et l'entier, recopie la
  suite telle quelle ; le client reçoit des octets identiques. (Pas de préfixe hors RESP
  du genre `DATA 12` : un état de plus dans les deux parseurs.)
- Une commande `TAG` bloquée **ne parque pas la connexion** (aujourd'hui une bloquée parque
  toute sa connexion) : elle se parque comme un client virtuel (connexion, étiquette) et
  la connexion continue d'être lue. Les jobs par tranches peuvent garder la voie étiquetée
  jusqu'à leur fin (attente entre grosses commandes seulement).

### 17.4 Règles d'ordre dans l'agrégateur, par client

1. **Bascule** : un client ne change de connexion (rapide ↔ étiquetée) que s'il n'a plus
   rien en vol sur l'autre. Sinon `SET k` (rapide) puis `KEYS *` (étiquetée) pourraient
   être lus par RadixOx dans l'ordre inverse (deux sockets). Un aller-retour, à la
   bascule seulement.
2. **Barrière** : tant qu'un client a une commande étiquetée en vol, ses commandes
   suivantes restent en file chez l'agrégateur (sémantique d'une connexion Redis : un
   `GET` après un `BLPOP` attend sa fin).
3. **`MULTI`…`EXEC`** : tamponné entier par l'agrégateur puis envoyé d'un seul tenant sur
   la voie rapide : rien ne s'intercale, l'atomicité tient.

### 17.5 Hors v1, limites

- `WATCH` : état de connexion, logique du client entre `WATCH` et `EXEC` → connexion
  dédiée par client, plus tard.
- Pub/Sub : troisième voie plus tard ; un message part **une fois par agrégateur** avec la
  liste des abonnés, l'agrégateur fait le fan-out (gros gain sur le fan-out, §6).
- `AUTH`, inactivité, limites par client : chez l'agrégateur. `CLIENT LIST` ne montre que
  les agrégateurs : à documenter.
- Coûts : un saut de plus (latence d'une connexion seule : le critère « ≤ 1,5 × », ~20 µs,
  §13.2, est probablement juste ou raté, à mesurer) ; CPU total de la machine plus élevé
  (copies, saut AF_UNIX amorti par les lots) mais hors du métier, qui est le goulot.
- Les clients **déjà pipelinés ne gagnent rien** : le métier garde parse (19 %), encodage
  (6 %) et réseau côté utilisateur (10 %, §1.2). Évolution naturelle : l'agrégateur
  envoie des commandes déjà parsées (format binaire sur la voie étiquetée).

### 17.6 Existant

- Proxys Redis qui multiplexent (twemproxy, Codis, predixy, Envoy) : faits pour le
  sharding ; sans étiquette côté serveur (ni RESP2 ni RESP3 n'en ont), ils refusent
  bloquantes, `MULTI`, Pub/Sub. L'étiquette est exactement ce qui leur manque.
- **AWS ElastiCache, « Enhanced I/O multiplexing » (Redis 7, 2023)** : des threads I/O
  regroupent les commandes de milliers de clients en lots multi-clients vers le moteur,
  sur autant de canaux que de threads ; jusqu'à +72 % de requêtes/s (5 200 clients,
  r6g.xlarge, contre Redis 6). En 7.1, ces threads font aussi parse et encodage. Dans le
  processus, pas en processus séparés ; rien de publié sur les bloquantes.
- Clients multiplexés (StackExchange.Redis, Lettuce) : une connexion pipelinée partagée,
  bloquantes interdites, Pub/Sub sur sa propre connexion : la même séparation en voies.
- memcached, protocole « meta » : champ *opaque* `O` renvoyé dans la réponse (l'étiquette
  existe) ; mcrouter s'en sert.

### 17.7 Prototype de mesure (avant toute décision)

~1 jour :
1. RadixOx écoute aussi sur une socket AF_UNIX (`ring.rs` sait déjà les sockets).
2. Agrégateur minimal, GET/SET seulement, voie rapide sans étiquette.
3. memtier 200 clients sans pipeline → 2 à 4 agrégateurs → RadixOx ; comparer à 272 k
   ops/s et aux critères §13.2 (×2 sans pipeline, latence d'une connexion ≤ 1,5 ×).

Si le gain est là : protocole `TAG`, parcage virtuel, règles §17.4. Variante ensuite
possible : mêmes agrégateurs en threads du processus reliés par des anneaux d'octets
(copie, sans durées de vie partagées), comme ElastiCache, pour supprimer le saut AF_UNIX.
