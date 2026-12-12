# Threads I/O : le métier ne fait plus que du métier (design v1, 2026-12-12)

> **Statut : conception arrêtée pour la v1, rien d'implémenté.** Première version notée le
> 2026-10-24 (branche `net-threads-design`, ec34993) ; refondue le 2026-12-12 avec
> l'utilisateur (modèle « io_uring en espace utilisateur », pointeurs sans copie,
> mémoire des workers prêtée par le métier). Le **métier reste mono-thread** : une seule
> base, atomicité totale ; tout le réseau, le parse et l'encodage sortent de son thread.

Liens : RUNTIME_ARCH §6.2 quinquies (modèle d'envoi actuel, mesures Pub/Sub, plafond à
3 cœurs), CUSTOM_CMDS_DESIGN (commandes Rust), DURABILITY_DESIGN §3 (journal),
MEMORY_ARCH (allocateur, GC).

---

## 0. Décisions (2026-12-12, utilisateur)

| sujet | décision |
|---|---|
| modèle | « notre io_uring en espace utilisateur » : un SPSC par worker et par sens ; le worker envoie `Req{…, user_data}` déjà parsée, le métier rend `Resp{…, user_data}` ; le métier ne voit ni socket ni RESP |
| données | zéro copie **vu du métier** : les réponses portent des pointeurs (`SharedByte` de l'arbre) ; le worker encode et choisit copie ou iovec |
| vie des pointeurs | tout pointeur qui traverse est gardé côté métier dans un anneau des envois en cours (`rc` > 0, jamais libéré) ; le worker acquitte, le métier relâche |
| acquittement | **cumulé par numéro de séquence de connexion** (comme TCP), pas global : un client lent n'épingle que son flux |
| encodage | RESP construit par le worker (« tiens, prends ça et démerde-toi ») |
| routage | **table slot → worker côté métier seul** ; listes d'abonnés et bloquées gardent des slots |
| mémoire des workers | **toute** prêtée par le métier par blocs ; le worker alloue lui-même dedans |
| accept | **un seul socket d'écoute** ; le métier choisit le worker de chaque connexion, le descripteur lui est transmis |
| migration | connexions entières (jamais de vol de messages) ; demande du worker, ordonnée par la réponse du métier ; **v2** |
| journal | contenu produit par le métier seul (effets, jamais les conditions : DURABILITY §3.1) |
| limites par connexion | **gérées par le worker**, propriétaire de ses tampons (sortie, entrée, contre-pression) ; budget global au métier (mémoire prêtée + pointeurs en vol) |
| cohabitation | **deux binaires** : `radixox-nostd` actuel inchangé, nouveau modèle dans un binaire à part (la v1 est un essai), **sans std dès le départ** (mémoire, anneaux, SPSC, futex, threads par `clone3`) |
| entrées/sorties | ni SQPOLL ni io-wq : chaque thread fait ses I/O lui-même, d'où la possibilité de beaucoup de workers |
| `Req` | une structure simple avec tous les champs de la commande ; variadiques en `SmallArray` (en ligne si petit) ; `CompactBytes` réservé aux réponses simples |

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
| acquittement cumulé global | un client lent épinglerait tout ce qui suit |
| sonnette en XOR | deux envois sans lecture remettraient le bit à 0 : OU obligatoire (§7) |

---

## 3. Architecture

```
socket d'écoute (worker 0)            thread métier (1)                 workers (N)
──────────────────────────            ─────────────────                 ───────────
accept → Open{fd, addr, cpu} ───────► choisit le worker, slot + epoch
                                      Adopt{fd, slot, epoch} ─────────► arme recv multishot
                                                                        recv → assemble → parse
                                      ◄─────── Req{slot, seq, cmd} ──── (tranches dans SES tampons)
                                      exécute (copie ce qu'il stocke)
                                      garde les pointeurs en vol
                                      Resp{slot, seq, réponse} ───────► encode RESP (copie / iovec)
                                                                        send, sendmsg
                                      ◄──── Ack{slot, jusqu'à seq, octets} ─ rend ses tampons de réception
                                      relâche les pointeurs ≤ seq
```

- Chaque worker : son anneau io_uring (`DEFER_TASKRUN`, recv multishot, tampons fournis),
  ses connexions, sa mémoire (prêtée, §5). Il ne décide rien : il exécute les ordres du
  métier (adopter, fermer, envoyer) et lui rapporte les faits (connexion ouverte, coupée,
  octets envoyés, inactivité).
- Métier : un seul point d'attente (son anneau : AOF, fichiers, timers, plus un futex
  pour la sonnette, §7). Aucune I/O réseau, sauf les liens de réplication en v1 (§9).
- Rien n'est partagé en écriture entre threads hors les SPSC et les sonnettes ; les
  octets des `SharedByte` sont lus par les workers sans être modifiés (le `rc` n'est
  touché que par le métier).

---

## 4. Protocole

### 4.1 Messages

Entrées de 64 o (une ligne de cache), requête courante en ligne, arguments longs par
pointeur dans les tampons du worker.

| sens | message | rôle |
|---|---|---|
| W → M | `Open{fd, addr, incoming_cpu}` | nouvelle connexion (worker 0) |
| M → W | `Adopt{fd, slot, epoch}` | le worker choisi prend la connexion |
| W → M | `Req{slot, seq, cmd}` | commande parsée ; `cmd` emprunte les tampons du worker |
| W → M | `Exec{slot, seq, [cmd…]}` | bloc `MULTI … EXEC` complet (§4.5) |
| M → W | `Resp{slot, seq, réponse}` | réponse ou push, vocabulaire fermé (§4.4) |
| M → W | `Fanout{trame, n}` + n slots | Pub/Sub : une trame pour plusieurs connexions du worker (§6) |
| W → M | `Ack{slot, seq, octets_envoyés}` | cumulé : tout jusqu'à `seq` est envoyé (ou jeté) ; voie contrôle (§4.9) |
| W → M | `Closed{slot, epoch, raison}` | le client a coupé, erreur de protocole, ou limite par connexion dépassée (§4.8) |
| M → W | `Close{slot, epoch}` | le serveur coupe (`CLIENT KILL`, limite, `QUIT`, arrêt) |
| W → M | `Idle{slot}` | délai d'inactivité atteint (la décision suit la configuration) |
| W ↔ M | `Mem` (§5) | prêt et retour de blocs mémoire |

### 4.2 Numéro de séquence par connexion

- Chaque connexion est un flux ordonné : réponses **et** pushs (Pub/Sub, réveil d'une
  bloquée) portent un numéro de séquence attribué par le métier, l'unique émetteur.
- `Ack` cumulé par connexion : le métier relâche tous les pointeurs ≤ `seq` de cette
  connexion. C'est la généralisation de `out_at` et des positions absolues d'aujourd'hui.
- Le worker vérifie la continuité (trou ou doublon = bug, détecté tout de suite).

### 4.3 Anneau des envois en cours (métier)

Par connexion : les pointeurs émis (`SharedByte` clonés, tampons alloués par le métier
pour `INFO` & co) et leur `seq`. Le `rc` reste > 0 tant qu'un pointeur est en vol, donc
rien n'est libéré sous les pieds du worker ; le GC recopie déjà une valeur partagée au
lieu de la déplacer (`rc` > 1). Ces pointeurs comptent dans le budget global du métier
(§4.8). Pub/Sub : une entrée par worker, pas par abonné (§6).

### 4.4 Requêtes et réponses

- **Requête** : le worker parse ; `cmd` ne contient que des tranches de ses tampons de
  réception (**le parse n'alloue plus** : aujourd'hui `sb(args[1])` alloue la valeur dans
  le pool, à changer à l'étape 1). Une frame à cheval sur plusieurs tampons fournis est
  réassemblée par le worker dans sa mémoire. Le métier copie dans un `SharedByte` ce qu'il
  stocke, au moment de l'écrire (la copie d'aujourd'hui, pas une de plus).
- La **réponse vaut acquittement** des tampons de la requête : le worker les rend à son
  anneau. Connexion coupée entre-temps : le worker garde les tampons jusqu'à la réponse,
  qu'il jette.
- **Erreurs de protocole et d'arguments** : répondues par le worker lui-même, sans
  déranger le métier.
- **Réponse en vocabulaire fermé** : `Ok`, `Int`, `Nil`, `Err(statique | pointeur)`,
  `Bulk(SharedByte)`, en-tête de tableau, octets déjà encodés (`INFO`, `CLIENT LIST`…).
  Le worker encode avec la règle hybride de RUNTIME_ARCH §6.2 quinquies : petite valeur
  copiée dans son tampon d'envoi et acquittée tout de suite ; grosse en iovec (plus tard
  `SEND_ZC` sur vraie carte). Un iovec de 128 o coûte ~5× plus au noyau qu'un tampon
  contigu : le zéro copie s'arrête au worker pour les petites valeurs.
- **v1 (décidé le 2026-12-12) : en ligne ou par pointeur.** Entrées de 64 o (une ligne de
  cache : pas de faux partage), mais la place libre dépend du message. Un seul type,
  **`CompactBytes<const N: usize>`**, codage de `CompactPath` (oxidart/src/compact_path.rs)
  généralisé : en ligne, octet de tête `(len << 1) | 1` puis jusqu'à `N − 1` octets ;
  sinon pointeur `SharedByte` (adresse alignée : bit 0 à 0), avec acquittement. `N ≥ 8` ;
  stockage `[u8; N]`, capacité en constante associée (pas de `[u8; N - 1]` en Rust
  stable). Chaque message prend le `N` qui lui reste ; `assert!(size_of::<Entry>() == 64)`
  à la compilation. Une valeur en ligne n'a ni `rc` ni acquittement. Codage partagé avec
  `CompactPath`, propriété propre à chacun (`CompactPath` : propriétaire unique sans `rc`). `Ok`, `Int`, `Nil`,
  erreurs statiques et en-têtes de tableau sont la réponse elle-même. Pas d'arène en v1.
- **Après la v1, si la mesure le justifie** : chaînes de ~47 o à quelques Kio copiées
  dans une **arène circulaire par worker** (jusqu'à ~1–4 Kio), libérée
  par le seul index de lecture du worker, sans acquittement ni `rc` ; règle : le worker
  recopie dans ses tampons d'envoi et ne garde jamais d'octets de l'arène (sinon un client
  lent la bloquerait) ; arène pleine ou pression mémoire → pointeur. Pub/Sub : trame
  copiée une fois par worker, sans compteur.
- Mode embarqué (§11) : la même réponse, lue directement par l'application.

### 4.5 MULTI / EXEC

Le worker met en file les commandes parsées et répond `+QUEUED` lui-même ; une erreur
de syntaxe marque la transaction (`EXECABORT` au `EXEC`). `EXEC` → un seul message
`Exec` ; le métier exécute le lot d'un tenant et rend un tableau. `WATCH` va au métier
(versions des clés). Mémoire de la file bornée par connexion (§5).

### 4.6 Bloquées, pushs, grosses réponses

- Bloquée servie, message Pub/Sub : une `Resp` sans requête en face, dans le flux de la
  connexion, ordonnée par la séquence. Aucun cas particulier côté worker.
- Grosses réponses (`KEYS`, plages, jobs par tranches) : par morceaux, avec un **crédit** :
  le métier produit la tranche suivante quand le worker a acquitté la précédente ; la
  mémoire en vol est bornée.

### 4.7 Fermetures

- Client qui coupe : `Closed{slot, epoch}` → le métier nettoie (abonnements, bloquées,
  `WATCH`), relâche les pointeurs en vol de ce slot ; le worker attend ses réponses en
  vol (tampons) puis libère.
- Serveur qui coupe : `Close` du métier, après la dernière réponse à envoyer.
- Un message qui vise un slot fermé puis réutilisé porte un ancien `epoch` : le worker le
  jette et l'acquitte.

### 4.8 Limites (décidé le 2026-12-12)

- **Par connexion : le worker**, propriétaire de ses tampons, voit exactement ce qu'il
  garde (octets encodés + pointeurs en attente d'envoi).
  - Sortie (`client-output-buffer-limit`, abonnés lents compris) : il coupe et envoie
    `Closed{slot, epoch, OutputLimit}` ; le métier nettoie et relâche les pointeurs.
  - Contre-pression : file d'envoi au-delà du seuil → le worker cesse de transmettre les
    requêtes de la connexion, puis de lire son socket (TCP freine le client). Le métier
    n'a plus d'équivalent d'`output_full` : il ne reçoit simplement plus rien de ce client.
  - Entrée (taille de requête, budget d'entrée) : le worker, qui parse.
- **Global : le métier**, sans mécanisme de plus : la mémoire des workers est prêtée par
  lui (§5), donc bornée et comptée ; les pointeurs en vol sont dans son anneau (§4.3).
  Mêmes valeurs de configuration qu'aujourd'hui, transmises aux workers.

### 4.9 Anneaux pleins (le métier ne bloque jamais)

- **Deux voies W → M** : **requêtes** (`Req`, `Exec`), que le métier peut freiner, et
  **contrôle** (`Ack`, `Closed`, `Open`, `Idle`, `Mem`), qu'il vide **toujours**. Une seule
  voie interbloquerait : métier qui freine → voie pleine de requêtes → le worker ne peut
  plus acquitter → le métier ne libère rien, son débordement ne se vide pas.
- Contrôle plein : le worker retient l'acquittement dans l'état de la connexion (cumulé :
  seul le dernier `seq` compte, O(1), sans file) et l'envoie plus tard.
- Requêtes pleines : le worker cesse de parser puis de lire ses sockets (TCP freine).
- **M → W plein** : file de débordement par worker côté métier (FIFO ; dès qu'elle n'est
  pas vide, tout message pour ce worker y passe, pour l'ordre), vidée quand le worker sonne
  « place libérée ». Réponses : le métier cesse de lire les requêtes de ce worker (frein à
  la source, débordement borné au lot en cours). Pushs (Pub/Sub, bloquées réveillées,
  venus d'autres workers) : comptés dans le budget du métier ; au-delà d'un plafond,
  **frein global** (lecture des requêtes de tous les workers ralentie jusqu'à résorption :
  système saturé, publieurs ralentis, mémoire bornée).
- Taille : 4 096 à 16 384 entrées par anneau (256 Kio – 1 Mio) ; plein = rare.

### 4.10 État de connexion

| métier | worker |
|---|---|
| authentification, nom, `SELECT`, abonnements, `WATCH`, bloquée, séquence, pointeurs en vol, worker propriétaire | socket, tampons, parse en cours, file `MULTI`, file d'envoi et limites, adresse, dernière lecture |

`CLIENT LIST` se construit côté métier (adresse reçue à `Open`, activité dans les `Ack`).

---

## 5. Mémoire des workers

- **Toute** la mémoire d'un worker est prêtée par le métier, par blocs (tampons de
  réception fournis à l'anneau, réassemblage, tampons d'envoi, file `MULTI`, structures
  des connexions). Le worker alloue lui-même dedans (bump + classes de taille locales) ;
  il rend un bloc vide au métier, ou sur demande (rognage, comme `RADIXOX_MEMORY_DECAY`).
- Pourquoi : `RxAlloc` n'a qu'un thread propriétaire. Tout autre thread qui alloue passe
  par `direct::alloc` (un mmap par allocation : inutilisable) ; libérer de la mémoire du
  propriétaire depuis un autre thread fait avorter (`foreign_free`). Le code des workers
  n'utilise donc **jamais** l'allocateur global : garde en debug (allocation globale
  depuis un worker → abort), conteneurs à allocateur explicite.
- Comptabilité exacte par construction : le métier sait ce qu'il a prêté (`maxmemory`,
  `INFO`). Réserve : le worker redemande un bloc sous un seuil bas, pour ne pas attendre.
  Refus (budget épuisé) → le worker cesse de lire (contre-pression TCP).
- Règle générale : **on ne libère que ce qu'on possède** ; tout ce qui traverse revient à
  son propriétaire par acquittement (pointeurs du métier) ou n'est jamais libéré par
  l'autre (tampons du worker).

### 5.1 Plus tard : blocs de `SharedByte` remplis par les workers (option B)

Le métier prête des blocs du pool ; le worker y copie les valeurs (bump) et envoie des
`SharedByte` prêts ; le métier ne fait plus que relier un pointeur dans l'arbre. Le
worker cède le bloc plein et en reçoit un autre dans le même message.
- **Compteur coupé en deux** : le worker compte ses allocations (+n) chez lui ; le métier
  compte ses libérations (−m) dans **sa** table indexée par bloc (hors du bloc : pas de
  faux partage), négatif tant que le bloc n'est pas cédé. À la cession : vivants = n − m.
  Un seul écrivain par compteur, sans atomique.
- `rc` écrit une fois par le worker à la création, puis par le métier seul (publication
  SPSC `Release`/`Acquire`).
- Un bloc non cédé n'est jamais recyclé ni compacté par le GC.
- Grosses valeurs (> bloc) : par tranche à copier (option A). Les deux formes cohabitent.
- Quand : si le profil montre le `memcpy` des valeurs côté métier (écritures de grosses
  valeurs).

---

## 6. Pub/Sub et routage

- Table `slot → worker` côté métier, écrite par lui seul. Publish : pour chaque abonné,
  lecture d'un octet (ce que coûte déjà `outs[slot]`) ; le métier écrit dans l'anneau de
  chaque worker concerné `Fanout{trame, n}` suivi des slots de sa part, sans liste
  temporaire. La trame est construite une fois ; un incrément de `rc` par worker.
- Le worker acquitte la trame une fois tous ses sockets servis.
- Abonné lent : coupé par son worker à la limite de sortie (§4.8).
- Réserve (§2) : listes d'abonnés par worker (le métier n'envoie qu'un message par
  worker) si le très gros fan-out coûte trop au métier.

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
  1. sortie : le métier bascule la table et pose `Handoff{slot → B, jusqu'à seq S}` dans
     l'anneau de A ; tout message de seq > S part directement chez B, qui le garde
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

- Liens de réplication (v1) : volume faible, protocole très lié au métier.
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
- réponse : `cx.reply()` produit le vocabulaire fermé (§4.4), encodé par le worker.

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

Un worker = un cœur partagé + une couche système. io_uring (recv multishot, `SEND`,
`SENDMSG`) ou epoll (prêt en lecture → `read`, prêt en écriture → `writev`, rustix sans
libc). L'interface entre les deux : « octets arrivés pour la connexion N », « N octets
envoyés ». Passation : `epoll_ctl(DEL)` chez A, `ADD` chez B. Intérêt : io_uring souvent
bloqué en conteneur (seccomp de Docker récent, hébergeurs). Après la v1.

---

## 13. v1

### 13.1 Périmètre

Tout passe par les workers sauf §9 : Pub/Sub, bloquées, grosses réponses, `MULTI`,
`AUTH`, `CLIENT LIST`/`KILL`, délais d'inactivité, limites, `SHUTDOWN`. io_uring
seulement, placement à l'accept, pas de migration. Binaire à part ; `radixox-nostd` reste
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
1. **Parse sans allocation** : `Cmd` ne porte que des tranches ; le métier alloue les
   valeurs à l'écriture. A/B, aucun thread.
2. Briques seules : SPSC, sonnette, attente adaptative, sommeil sur futex dans l'anneau,
   allocateur des workers dans des blocs prêtés ; tests déterministes d'entrelacement.
3. Un worker, GET/SET : accept, `Open`/`Adopt`, recv, parse, encodage, envoi, `Ack`.
   Premières mesures.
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
- **`Req`.** Une structure simple qui porte tous les champs de la commande (tranches des
  tampons du worker) ; arguments variadiques en `SmallArray` (en ligne s'ils sont peu
  nombreux). `CompactBytes<N>` ne sert qu'aux réponses simples (§4.4).
- **Mémoire des workers.** Blocs demandés à `RxAlloc` par le métier et prêtés (§5) : la
  RAM reste comptée exactement par le code actuel ; le worker alloue dans ses blocs.
- **Réponses composées** (`HGETALL`, `HMGET`, `SMEMBERS`, `LRANGE`, `ZRANGE`, `SCAN`,
  `INFO`…). Leurs éléments ne sont pas des `SharedByte` autonomes : champs de Hash, Set
  et ZSet rangés dans les nœuds valart, que le GC déplace. Pas de pointeur possible vers
  eux : en v1 le métier encode la réponse RESP dans un tampon à lui, envoyé par pointeur
  avec acquittement. La sérialisation de ces commandes reste au métier en v1.
  Piste après la v1 (utilisateur) : chaque connexion prête au métier son tampon
  d'écriture et le métier y écrit directement ces réponses.
- **Questions ouvertes** : §16.

## 16. Questions ouvertes

1. Réplication : reste au métier (§9), donc garder du code socket dans le nouveau
   binaire ; ou nouveau binaire sans réplication en v1.
2. Nombre de workers par défaut et placement des cœurs (métier seul sur son cœur
   physique, pas de worker sur son frère SMT).
3. Taille des blocs prêtés (pages de 2 Mio jamais compactées ?) et prêt de taille exacte
   pour une valeur plus grosse qu'un bloc.
