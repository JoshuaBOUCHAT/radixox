# Mémoire v2 — allocateur maison, GC par évacuation, compactage, maxmemory

> **État : conception terminée (2026-10-22) ; v1 faite le 2026-10-23 : étapes 1 à 8 de §16.10, **pool et GC actifs par défaut** (`--cfg radixox_nopool` pour revenir à mimalloc), avec page la plus occupée, marquage par pages au repos et tranches à travail fixe (§16.10, étape 6). La spécification de la v1, à suivre telle quelle, est en §16.** Mesures de départ : §13.1, §13.2. Ce document rassemble les décisions
> prises en discussion le 2026-10-07 (allocation des `SharedByte`, GC) et le 2026-10-21
> (allocateur global d'abord, puis `maxmemory`), complétées le 2026-10-22 (objets moyens §6,
> sélection et réserve du GC §8.2–8.3, noyau §11). §15 liste ce qui reste ouvert, §14 l'ordre
> de travail. Il complète ARCHITECTURE.md §5 (anti-pic de latence) et remplace, pour la
> mémoire, les mentions « compaction des slabs et GC (prévus) ».
>
> Langue des documents et des commentaires du dépôt : **français**. README : anglais.

**Vocabulaire** (fixé le 2026-10-22) :

| mot | taille | ce que c'est |
|---|---|---|
| **bloc** | 64 Kio | unité du bump et du compteur ; unité du GC niveau A |
| **page** | 2 Mio | une huge page : 32 blocs ; unité de préparation, de rendu au système et du GC niveau B |
| granule | 2 o | unité d'alignement et des compteurs |
| pages de 4 Kio / de 1 Gio | — | pages du noyau, toujours avec leur taille |
| pages des nœuds | — | terme d'oxidart (feuilles inline, slotted page), sans rapport |

---

## 0. Décisions, en une page

| # | Décision | Pourquoi |
|---|---|---|
| M1 | **Le chemin chaud n'alloue que par bump.** Le travail lourd (GC, compactage, éviction) se fait dans les creux de la boucle, ou sous pression mémoire | le disque passe par io-wq, la boucle est souvent au repos : c'est notre avantage sur Valkey, dont la défragmentation active vole du temps au thread principal |
| M2 | **Un seul mécanisme d'allocation : bump + compteur d'objets vivants par bloc**, sans en-tête de bloc, sans atomique ni verrou | mono-thread ; libérer = décrémenter ; un bloc à 0 est réutilisé tel quel ; un objet qui survit au tour (envoi en vol) garde simplement son bloc |
| M3 | **Des pools par durée de vie**, tous à nous sauf les slabs ; l'allocateur système ne sert que de repli, compté | chaque pool a sa politique (taille de bloc, GC ou non) et son compte exact |
| M4 | **Plage virtuelle réservée une fois, pages de 2 Mio en huge pages, blocs de 64 Kio** | pression TLB réduite ; aucun `mmap` sur le chemin chaud ; on rend la mémoire par pages entières |
| M5 | **On alloue dans les pages les plus récentes** (file triée par génération), avec un curseur séparé pour les survivants du GC | les vieilles pages se vident d'elles-mêmes ; les allocations neuves tombent sur des lignes chaudes ; les survivants restent denses |
| M6 | **GC par évacuation, parcours linéaire des slabs**, sans pointeur arrière | zéro octet par objet ; séquentiel et préchargeable ; le parcours remplace la réflexivité pointeur → propriétaire |
| M7 | **Compactage HiSlab** : `insert(pop du dernier)` par lots de 8, en pipeline de préchargement | la slab des nœuds se compacte presque gratuitement, sa fin se rend par pages |
| M8 | **`maxmemory` après l'allocateur**, sur ses comptes exacts ; victimes par CLOCK ; GC avant éviction ; la réserve du GC est **dans** le budget | `maxmemory` borne la mémoire réservée par les données, pas seulement les octets demandés |
| M9 | **GC façon G1 / Immix à deux niveaux**, une seule passe : (A) compacter les **blocs** creux pour ne pas grandir, la mémoire est gardée ; (B) vider des **pages** entières, blocs denses compris, pour baisser le RSS quand l'excédent tenu dure. Réserve = `max(2 pages, vivants/16)` | un bloc plein et immortel épingle toute sa page : rendre la mémoire se décide au niveau de la page, pas du bloc ; recopier au bump rend le placement trivial |
| M10 | **THP 2 Mio par défaut, préparées hors de la boucle** ; hugetlbfs (2 Mio puis 1 Gio) en option plus tard | aucune faute de page dans la boucle ; portée TLB ~6 Gio en 2 Mio (Zen 4), au-delà un coût régulier et non des pics |

---

## 1. Point de départ (code au 2026-10-21)

Trois sources de mémoire aujourd'hui :

| source | quoi | où |
|---|---|---|
| mimalloc, appelé directement | `SharedByte`, pages des nœuds, `CompactPath`, objets `HashSmall` / `SetSmall`, débordements valart | `radixox-lib/src/raw_alloc.rs` (`mi_malloc` direct, pas `mi_malloc_aligned`) |
| `HiSlab` (mmap + `MADV_HUGEPAGE`) | nœuds oxidart de 128 o, slab valart | crate `hislab` (`~/rust/hislab`), slots libres suivis par un arbre de bitmaps |
| glibc (pas de `#[global_allocator]` dans le binaire) | tout le reste : `Vec`, buffers des connexions, journal, réplication | — |

Mesures du 2026-10-09 (mimalloc seul, 1 Gio de valeurs) : surcoût de +40 % (8–32 o) à
+10 % (≥ 100 o), plancher dû aux classes de taille espacées de ~12,5 % ; l'en-tête
`SharedByte` de 6 o (`[len u32 | rc u16 | data]`) s'y ajoute. **Après des suppressions
dispersées (50 % ou 90 % au hasard), 0 octet n'est rendu au système**, même après
`mi_collect(true)` : les pages mimalloc de 64 Kio ne sont jamais entièrement vides. Le RSS reste au
pic historique. C'est le problème que ce chantier résout.

---

## 2. Principe : chemin chaud trivial, travail dans les creux

- **Allocation** : avancer un pointeur, incrémenter le compteur du bloc.
- **Libération** : retrouver le bloc par l'adresse (`(addr - base) >> 16`), décrémenter.
- **Tout le reste** (préparer les pages, les rendre, évacuer, compacter, évincer) se fait :
  1. **dans les creux** : la boucle n'a ni CQE ni connexion prête ; budget illimité, mais
     par **tranches courtes** (~50–100 µs) avec, entre deux tranches, une lecture de la
     queue du CQ (mémoire partagée, sans syscall) : dès qu'un CQE attend, on rend la main.
     Le surcoût vu par la première requête après un creux est borné à une tranche ;
  2. **sous pression** : un budget minimal par tour, proportionnel aux octets alloués depuis
     le tour précédent (un *pacer*). Sans lui, un serveur saturé en continu, qui n'a jamais
     de creux, dériverait jusqu'à la limite.
- **Une tâche lourde à la fois.** Priorité : rendre les pages vides (presque gratuit) →
  compacter → évincer (seulement si les octets vivants dépassent le budget). Pendant une
  save, le GC des `SharedByte` continue (§8.5) ; le compactage HiSlab et l'éviction
  attendent (la save tient des idx, ARCHITECTURE §5).

---

## 3. Socle : plage réservée, pages, générations

- **Au démarrage**, chaque pool réserve une grande plage virtuelle contiguë, alignée sur
  2 Mio (réserver 2 Mio de plus et aligner). La réserve ne coûte rien tant qu'on n'y touche
  pas. Le pool d'une adresse se lit par comparaison de plage : `free` n'a pas besoin qu'on
  lui passe le pool.
- **Page** = 2 Mio = 32 blocs de 64 Kio. Les compteurs de blocs vivent dans un `Vec` à
  part (pas d'en-tête dans le bloc) : 32 × `u16` = 64 o, **une ligne de cache par page**.
- **Génération** : un numéro croissant attribué à chaque page quand elle est mise en service.
  Les pages qui ont des blocs libres sont rangées par génération ; on alloue dans la plus
  récente (on prend en tête, pas besoin d'un tas binaire).
- **Préparer la page suivante hors du chemin chaud** : la première écriture dans une page
  neuve coûte une faute de page et la mise à zéro de 2 Mio (de l'ordre de 200 µs à
  ~10 Go/s). On garde toujours au moins une page d'avance, préparée par
  `MADV_POPULATE_WRITE` (à vérifier : `IORING_OP_MADVISE` l'accepte-t-il ? sinon un petit
  thread auxiliaire, qui ne touche à aucune donnée partagée). Si la préparation est en
  retard, on retombe sur la faute synchrone, comptée dans `INFO`.
- **Rendre une page** : seulement quand ses 32 blocs sont vides (rendre 64 Kio casserait la
  huge page), par `MADV_DONTNEED` envoyé par io_uring, donc asynchrone. **Hystérésis** :
  ne rendre que si les pages libres dépassent `max(2, 2 % des pages utilisées)`, sinon un
  serveur qui oscille autour d'une frontière libère et refait des fautes de 2 Mio en boucle.
- **RSS dynamique** (décision du 2026-10-22, remplace la règle ci-dessus) : rendre au
  système n'est pas une décision à part, c'est la sortie du GC. La chaîne est :
  1. **trop de RAM tenue** = excédent soutenu de pages tenues sur blocs vivants + réserve :
     c'est le déclencheur du niveau B du GC (§8.2). Le niveau A (compacter des blocs) ne
     rend rien, il évite seulement de grandir ;
  2. B vide des pages entières, blocs denses compris → liste des pages libres ;
  3. **cible des pages libres = la réserve** (§8.3), calculée sur les **blocs vivants**
     et non réservés (sinon tenir plus de RAM justifierait une réserve plus grosse) ;
  4. au-delà de la cible, une page libre est rendue (`MADV_DONTNEED`) **si elle est restée
     libre plus de D secondes** (défaut ~10 s, `RADIXOX_MEMORY_DECAY`), les plus anciennes
     libres d'abord. C'est le *decay* de jemalloc (`dirty_decay_ms`) : une rafale
     suppression → réinsertion ne rend rien, un tas qui a vraiment fondu est rendu en
     quelques secondes ;
  5. en dessous de la cible, on garde : ce sont les pages d'avance et la destination du
     GC. S'il en manque, le thread auxiliaire en prépare (§3, §11).

  Rendre ne coûte qu'un `MADV_DONTNEED` asynchrone ; la plage virtuelle reste réservée, une
  page rendue redevient « à préparer ». Pas d'éviction de clés là-dedans : évincer des
  données ne relève que de `maxmemory` (§10), quand les octets **vivants** dépassent le
  budget.
- **Réserve permanente** : au moins une page pour l'allocation et une pour la destination du
  GC (§8.3).

---

## 4. Le mécanisme commun : bump + compteur par bloc

- Bloc courant : pointeur `top`, fin `end`. Si l'objet tient : `top += taille`,
  `vivants[bloc] += 1`. Sinon : on jette la fin de bloc (**pas d'objet à cheval sur deux
  blocs**) et on prend le bloc libre suivant.
- `free(p)` : `vivants[bloc(p)] -= 1` ; à 0, le bloc retourne dans la liste libre de sa
  page ; une page dont les 32 blocs sont libres devient candidate au rendu (§3).
- **Agrandir sur place** si l'objet est le dernier alloué du bloc courant (`top`
  recule ou avance) : utile aux buffers qui grossissent.
- **Un seul compteur par bloc : les granules vivants** (2 o ; 32 768 par bloc, tient dans
  un `u16`). `free` connaît la longueur par l'en-tête ; tout objet fait au moins un
  granule, donc bloc vide ⇔ 0. Le même compteur donne la densité au GC (§8.2) et suit les
  écrasements sur place qui rétrécissent un objet (§6). Le nombre d'objets par bloc ne sert
  qu'au vérificateur de debug (§12). (Décision du 2026-10-22, remplace le double compteur.)

---

## 5. Les pools

| durée de vie | pool | taille de bloc | quand le bloc se vide mal | ce qu'il sert |
|---|---|---|---|---|
| un tour ou presque | **court** | 4–16 Kio | rien : tout meurt vite | débordements des `SmallVec` d'arguments (`Cmd`, radixox-lib), messages de réplication (`RxBlock`, `RxLoadData`…), temporaires |
| variable, grossit | **buffers** | moyenne, agrandissement sur place | rendus quand vides (§7) | `out`, `sending`, `rx`, `spans` des connexions |
| longue, données | **`SharedByte`** | 64 Kio | GC (§8) | valeurs, champs et membres |
| longue, données, un seul propriétaire | **objets de structure** | 64 Kio | GC (§8.6) | pages des nœuds, `CompactPath`, objets `HashSmall` / `SetSmall`, débordements valart |
| longue, > 64 Kio | **grands objets** | N blocs contigus, ou N pages au-delà de 2 Mio | jamais évacués | grosses valeurs |
| fixe | **slabs** (hors allocateur) | 128 o | compactage (§9) | nœuds oxidart, nœuds valart |
| bornée par configuration | **système**, non compté dans `maxmemory` | — | — | AOF en attente (jusqu'à 64 Mio en `continuous`), backlog de réplication, buffers de save |
| inconnue | **repli** : mimalloc en `#[global_allocator]`, compté | — | — | std, crates tierces, démarrage |

**Garde-fou du pool court** : un objet qui vit longtemps, aiguillé là par erreur, épingle
tout son bloc. `INFO` affiche les blocs du pool court vivants depuis plus de N tours :
une erreur d'aiguillage se voit tout de suite.

**Router par durée de vie** : `GlobalAlloc::alloc(layout)` ne reçoit que taille et
alignement, il ne sait pas qui appelle. Les pools s'appellent donc explicitement : nos
types (`SharedByte`, `Node`, `CompactPath`, buffers) appellent leur pool comme `raw_alloc`
le fait déjà ; pour les collections, `allocator-api2` (`Vec<T, A>`, `hashbrown`) sur
stable. On écarte un « pool courant » posé dans une variable de thread : une allocation qui
s'en échappe serait une lecture de mémoire libérée, sans aide du compilateur.

**Migration par étapes** : pendant la transition, `free` aiguille par plage d'adresse ; un
pointeur hors de nos plages part chez mimalloc. On peut donc migrer un type à la fois.

---

## 6. Pool `SharedByte`

- **Règle d'unicité** (2026-10-07) : un `SharedByte` n'a qu'**un seul emplacement dans
  l'arbre** ; les seules autres copies sont temporaires (I/O, réponses en vol, Pub/Sub).
  `COPY`, `SUNIONSTORE`, etc. copient en profondeur. C'est ce qui permet au GC de réécrire
  l'unique pointeur.
- **En-tête compact** (proposé le 2026-10-07, à mesurer) : pointeur sur les données, en-tête
  lu à reculons, `[len_hi u16 si long][len_lo u16, bit 15 = forme longue][rc u16][data…]`.
  rc à `ptr − 2` (offset fixe, pas de branche au clone / drop), longueur à `ptr − 4`.
  Alignement et granule de 2 o.
- **Écraser sur place** (décision du 2026-10-22) : un `SET` sur une valeur existante de
  rc == 1 dont l'emplacement est **au moins aussi grand** que la nouvelle valeur la
  réécrit dans cet emplacement, sans allouer ni libérer : nouvel en-tête, compteur de la
  bloc décrémenté de `granules(ancienne) − granules(nouvelle)`. La fin de l'emplacement
  devient de l'espace mort que la densité du bloc voit et que le GC récupère (il ne
  copie que la longueur courante). Conditions : rc == 1 (une réponse en vol lit encore les
  anciens octets), et pendant une save le nœud intact est d'abord copié (SAVE_DESIGN.md).
  L'argument déjà alloué au parsing est libéré aussitôt après la copie : c'est le dernier
  objet du bloc courant, `top` recule (§4), rien n'est perdu.
- **Allouer à la bonne place dès le parsing** : un `SET` copie la valeur de l'anneau de
  réception directement dans le pool données (une seule copie). Une valeur qui meurt vite
  (commande refusée, `UNLINK` d'arguments) laisse un trou dans un bloc jeune : c'est le
  cas normal du générationnel, le GC voit ces blocs se vider seuls.
- **Objets moyens** : avec des blocs de 64 Kio et pas d'objet à cheval, un objet de 40 Kio
  peut gaspiller jusqu'à 40 Kio en fin de bloc. Avec G = 16 Kio (grands objets ci-dessous),
  la perte est au plus de 16 Kio par bloc. Les objets dont l'emplacement (en-tête compris)
  dépasse **M = 2 Kio** ont leur propre curseur, qui garde une **fenêtre de 8 blocs ouverts**
  (décision du 2026-10-22) :
  - le reste de chaque bloc est compté en granules de 2 o, dans un `u16` (bloc vide =
    32 768, ça tient) ;
  - **placement Best-Fit** : parmi les blocs où l'objet tient, celui dont le reste est le
    plus serré. Boucle scalaire d'abord ; si le profil la montre, `_mm_minpos_epu16`
    (SSE4.1) donne le minimum et son index en une instruction. La recherche reste
    négligeable devant la copie de plusieurs Kio ;
  - aucun bloc ne tient → bloc neuf ; fenêtre pleine → on ferme le **plus plein**, pas le
    plus vieux ; un bloc dont le reste tombe sous M est fermé tout de suite ;
  - exemple : deux objets de 33 Kio ne tiennent jamais ensemble ; chacun laisse ~31 Kio que
    la fenêtre offre aux objets suivants au lieu de les jeter.

  L'optimum est NP-difficile (bin packing). En ligne avec K blocs ouverts, aucun
  algorithme ne fait mieux que ~1,69 × l'optimum dans le pire cas, et Best-Fit qui ferme le
  plus plein atteint 1,7 dès K = 2 (Csirik et Johnson) ; sur des tailles réalistes la
  perte est de quelques pourcents. Les petits objets ne passent jamais par la fenêtre :
  leur chemin reste un bump. **Aucun objet ne chevauche deux blocs, objets moyens
  compris** (décision ferme du 2026-10-22) : un bloc = un compteur, sans exception.
- **Grands objets (> G = 16 Kio de données)** : **jemalloc** avec son thread de fond
  (décision du 2026-10-22, mesures §13.2), en-tête long (§16.2). Jamais évacués par le GC :
  jemalloc rend leur mémoire seul. Écarté pour la v1 : un pool à nous (N blocs contigus
  d'une page jusqu'à 2 Mio, N pages au-delà), à ne reprendre que si jemalloc déçoit.
- **Reload** : le dump est rechargé en masse ; ses valeurs vont directement dans les pages
  « survivantes » et sortent parfaitement denses. Un redémarrage défragmente.

---

## 7. Buffers de connexion

- **Réception** : déjà fait. `BufPool` (`radixox/src/uring/bufs.rs`) est un anneau partagé
  par toutes les connexions, avec un compteur par tampon : c'est déjà le schéma bump +
  compteur.
- **v1, règle simple** : après le CQE d'un envoi, si `sending` est vide et que sa capacité
  dépasse un seuil (~16 Kio), on le rend ; idem pour `out`, `rx` et `spans`. Le cas d'un
  buffer sur cinq qui vit longtemps et en épingle cinq disparaît.
- **v2, envoi symétrique de la réception** : les réponses s'écrivent dans des morceaux pris
  dans un pool partagé, comptés ; la connexion garde la liste de ses morceaux, les envoie
  par `sendmsg` sur plusieurs iovecs, chaque morceau est rendu à son CQE. Une connexion
  inactive ne coûte plus rien. Prépare `SEND_ZC` (qui devra tenir un clone, donc un rc, de
  tout `SharedByte` envoyé sans copie : il est épinglé jusqu'au CQE).

---

## 8. GC par évacuation (pool `SharedByte`, puis objets de structure)

### 8.1 Parcours

**Linéaire sur les slabs** (décision du 2026-10-21, remplace le curseur lexicographique) :
nœuds HiSlab dans l'ordre des slots, leurs blocs, puis la slab valart. Séquentiel, facile à
précharger (file de nœuds façon AMAC), sans logique métier. Curseur = index de slot.

- Une recompression peut déplacer une valeur d'un nœud situé après le curseur vers un nœud
  situé avant : elle est ratée par cette passe. Son bloc ne tombe pas à 0, la passe
  suivante la rattrape. Accepté.
- **Sous-arbres détachés** (`UNLINK prefix*`, `FLUSHDB`) : le parcours y passe aussi. Sans
  danger : `free_detached` (`oxidart/src/lib.rs`) relit les valeurs dans les nœuds au
  moment de libérer, il libère donc la nouvelle adresse. Au pire on a copié une valeur qui
  allait mourir.
- **Valart, même mécanisme** (2026-10-22) : parcours linéaire des slots occupés de la slab
  valart (128 o), curseur = index de slot, au mieux. Par nœud : les entrées inline (clé et
  valeur `SharedByte`) puis celles de son bloc de débordement. Le parcours ignore à quel
  Hash ou Set appartient le nœud. Une entrée qui remonte d'une feuille vers un ancêtre
  déjà visité (HDEL, SREM) est ratée, et la passe suivante la rattrape, comme une
  recompression côté oxidart. Pendant une save, valart est sauté (§8.5).
- **Piste v2 : la save comme passe de GC pour oxidart.** Le DFS de la save visite déjà
  chaque nœud et lit chaque valeur, donc nœud et octets sont en cache. Une valeur dans un
  bloc marqué pourrait être évacuée par la save au moment où son enregistrement est écrit
  (pas à la visite : la file tient encore une copie sans refcount, SAVE_DESIGN I3).
  Après le `take`, le nœud n'est plus intact, donc pas de capture. On évite ainsi un
  second parcours complet pendant la save. Prix : la save, déjà délicate (I1–I9), porte
  du code de GC, et ses tranches s'allongent de la copie. Valart reste au GC autonome
  après `end_save`. À ne regarder que si deux parcours simultanés (save + GC) se voient
  dans les mesures.

### 8.2 Choisir les blocs

Au début d'une passe, on **marque un lot** de blocs creux (octets vivants sous un seuil),
on n'alloue plus jamais dedans, et chaque pointeur rencontré qui tombe dans un bloc marqué
est recopié vers le curseur des survivants, puis réécrit. Une passe coûte un parcours
complet de l'arbre quel que soit le nombre de blocs : il faut donc marquer **un gros lot**
pour amortir.

Décisions du 2026-10-22 :

**Pas de bin packing ici.** Les survivants sont recopiés au bump dans des blocs vides :
K blocs qui portent L octets vivants en deviennent J ≈ ⌈L / 64 Kio⌉, presque l'optimum. Le
placement ne compte que pour les objets moyens, qui passent par la même fenêtre Best-Fit
qu'à l'allocation (§6). Les trier d'avance (First-Fit Decreasing) demanderait de garder la
passe en tampon, ce qu'interdit §8.5.

**Coût d'un bloc** de densité d : on copie d·64 Kio pour rendre (1−d)·64 Kio, soit
**d / (1−d) octets copiés par octet rendu** : 0,4 à 30 %, 1 à 50 %, 4 à 80 %, 9 à 90 %.

**Deux niveaux, deux métiers** (décision du 2026-10-22). Un bloc de 64 Kio et une page
de 2 Mio ne se compactent pas pour la même raison, ni avec le même critère :

| | **A. compacter des blocs** (64 Kio) | **B. rendre des pages** (2 Mio) |
|---|---|---|
| but | **ne pas grandir** : refaire des blocs vides avec nos trous au lieu de prendre une page neuve | **baisser le RSS** |
| la mémoire | on la garde | on la rend au système |
| déclencheur | stock de blocs vides dans nos pages < réserve, **et** f > 15 % (≥ 8 Mio récupérables) ; au repos f > 5 % | excédent tenu = pages tenues − (blocs vivants + réserve) > `max(réserve, 10 % du tenu)`, **soutenu** pendant D secondes |
| unité choisie | le bloc | la page |
| critère | densité du **bloc** : sous 75 % (charge) ou 90 % (repos) | octets vivants de la **page**, croissants |
| blocs denses | jamais touchés | **évacués aussi** : un bloc plein et immortel épingle toute sa page ; la copier coûte 64 Kio et rend 2 Mio |
| destination | n'importe quel bloc vide | blocs vides des pages **gardées**, jamais d'une page candidate |

f = 1 − octets vivants / blocs réservés du pool.

- **A seul ne fait jamais baisser le RSS** : il remplit les trous, les blocs vides
  qu'il produit restent dans des pages par ailleurs occupées. C'est voulu : tant qu'on ne
  cherche pas à rendre, défragmenter sert seulement à ne pas demander de mémoire neuve.
- **B ignore la densité des blocs** : il regarde la page. Une page à 3 % (un bloc
  plein, 31 vides) est le meilleur candidat qui soit. Les pages marquées ne reçoivent plus
  d'allocation dès le marquage, sinon on les remplit pendant qu'on les vide.
- **B ne fait que choisir, la passe fait le travail.** Quand B décide de lâcher une page :
  1. ses 32 bits dans le **bitmap des blocs marqués** (ci-dessous) : un seul `u32` ;
  2. ses blocs vides sortent de la liste libre ; si le bloc courant du bump, le curseur
     des survivants ou un bloc de la fenêtre des objets moyens (§6) est dans cette page, on
     le ferme ;
  3. un bloc de la page qui tombe à 0 en cours de passe **ne sert pas** de destination
     (exception à §8.3) ;
  4. la passe suivante hérite de la page dans son ensemble marqué ; s'il n'y a pas de passe
     prévue, B en demande une. Un objet épinglé (§8.4) retarde la page à la passe
     d'après ;
  5. quand ses 32 compteurs sont à 0, la page est rendue **tout de suite**, sans attendre
     le *decay* de §3 : B l'a déjà attendu avant de décider.

  Les grands objets (> 64 Kio) vivent dans leur propre pool (§5) et n'épinglent donc
  jamais une page de `SharedByte`.
- **Bitmap des blocs marqués** : 1 bit par bloc de 64 Kio de la plage réservée du pool
  (§3), donc indexé par l'adresse : `off = addr − base ; off < len && bit(off >> 16)`.
  Une soustraction, une comparaison, un décalage, une lecture : pas de table de hachage
  (5–20 ns, et grossit avec le nombre de blocs marqués), pas de scan SIMD (borné à
  quelques dizaines de blocs), pas de deux étages. Taille : 1/524 288 de la plage, soit
  16 Kio pour 8 Gio, 128 Kio pour 64 Gio ; il vit en L1/L2 pendant la passe (~1–4 ns par
  test) quand la lecture du nœud qui porte le pointeur coûte jusqu'à ~80 ns. A pose des
  bits un par un, B un `u32` par page ; la passe ne sait pas qui a marqué. Pas dans le
  tableau des compteurs (2 o par bloc, 16 fois plus gros).
- **Une seule passe sert les deux** : les blocs de A et les pages de B forment l'ensemble
  marqué d'une même passe d'évacuation ; le parcours complet (le coût fixe) est partagé. La
  somme de leurs octets vivants est bornée par la réserve (règle d'Immix : une passe dont
  les vivants ne tiennent pas dans la réserve se bloque faute de destination). Sous
  pression, A passe d'abord.
- **L'allocation prépare B sans rien copier** : quand il faut un bloc vide, le prendre
  dans la page **la plus occupée** qui en a un (au lieu de la plus récente, M5) : les pages
  creuses ne reçoivent plus rien, se vident seules, et B n'a souvent plus qu'à attendre le
  *decay* (§3). Arbitrage avec M5 (pages récentes = lignes chaudes) à mesurer.
- **Arrêt** : A s'arrête quand une passe rend moins d'une page de blocs ; B quand
  l'excédent repasse sous son seuil.

Au repos la copie ne coûte presque rien au métier, mais pour A monter le seuil de densité
ne rapporte pas autant qu'on le croit : avec une réserve R, une passe rend au mieux
**R·(1−d)/d** (4 Mio de réserve : 4 Mio rendus à 50 %, 0,44 Mio à 90 %), et la copie
pollue un peu les caches. Valeurs de départ, à régler sur mesures. Références : G1
(`G1MixedGCLiveThresholdPercent = 85`, `G1HeapWastePercent = 5`), Redis `activedefrag`
(`ignore-bytes 100mb`, `threshold-lower 10`).

### 8.3 Réserve

Sans pointeur arrière, un bloc marqué ne se vide en général qu'à la fin de la passe (son
premier objet peut être au début de la slab, le dernier à la fin). Évacuer B blocs de
densité d demande donc **B·d blocs libres d'avance**. Exemple : 10 Mio de réserve, blocs à
80 % → une passe évacue 12,5 Mio et rend 2,5 Mio. Un bloc dont le compteur tombe à 0 en
cours de passe peut aussitôt servir de destination (le compteur le dit), mais on ne compte
pas dessus.

**Taille (décision du 2026-10-22) : `réserve = max(2 pages, H / 16)`**, H = octets
vivants du pool arrondis en blocs (pas les blocs réservés : sinon plus on tient de RAM,
plus la réserve grossit et moins on en rend, §3), réglable par `RADIXOX_GC_RESERVE`. Le nombre de passes pour absorber
une fragmentation f vaut ≈ f·H·d / (R·(1−d)). Avec f = 20 %, d = 50 % : R fixe de 4 Mio →
3 passes à 64 Mio, 51 à 1 Gio, 512 à 10 Gio (le GC ne rattrape jamais) ; R = H/16 →
~3 passes à toute taille ; H/8 → ~1,6, mais 12,5 % de la mémoire retirée à l'utilisateur.
G1 réserve 10 % (`G1ReservePercent`). Le plancher de 2 pages (64 blocs) ne joue que sous
64 Mio.

Ce qui rend la réserve moins chère :
- elle se **recycle** : les blocs rendus par une passe servent de réserve à la suivante,
  elle borne la vitesse du GC, pas ce qu'il peut rendre au total ;
- les blocs libres des pages partielles comptent, pas seulement les pages vides ;
- ce sont les mêmes blocs que la page d'avance préparée hors du chemin chaud (§3) ;
- elle est dans le budget de `maxmemory` (§10.3).

### 8.4 Objets tenus ailleurs (rc > 1) : recopiés, l'ancien rendu au dernier `drop`

**Décision du 2026-12-12** (idée de l'utilisateur ; remplace l'épinglage avec index du
nœud et vérification du pointeur à la relecture, jamais implémenté). Un `SharedByte` d'un
bloc marqué tenu ailleurs (réponse en vol, Pub/Sub, commande en cours, futur `SEND_ZC`)
est **recopié quand même** : l'arbre prend la copie (`rc == 1`, octet rc réécrit, la case
de la table de débordement §10.2 ter reste à l'ancien), l'ancien objet perd un détenteur
(n → n − 1) et garde les autres. Quand le dernier le lâche, rc tombe à 0, le compteur du
bloc baisse et `release_block` rend le bloc marqué qui se vide, même hors passe
(`freed_in_pass`). Code : `SharedByte::gc_relocate(copy_shared)`, compteur
`gc_copied_shared`.

Correct parce que :
- les octets d'un objet partagé ne changent jamais (`overwrite_from`, `to_uppercase`
  exigent `rc == 1` ; `clone_overflow` s'appuie déjà dessus pour copier quand la table
  est pleine) : l'ancien et la copie restent identiques ;
- tout détenteur hors de l'arbre tient un rc (§8.5) : personne ne lit l'ancienne adresse
  sans le compter ;
- aucun code ne compare l'adresse d'un clone tenu à celle de l'arbre (pas de `ptr_eq`) ;
- mono-thread : rien ne bouge entre la lecture de rc et la copie.

Ce que ça donne : les **clés chaudes** (presque toujours en vol sous pipeline) et les
valeurs gardées longtemps par une sortie zéro copie ne retiennent plus leur bloc à chaque
passe. Le prix : la copie, et les deux exemplaires coexistent tant que l'ancien est tenu
(borné par les budgets de sortie). Prérequis : l'**unicité dans l'arbre** (§15). Un
`rc > 1` venu d'un second emplacement de l'arbre (bug d'unicité) serait dédoublé au lieu
d'être épinglé ; `gc_audit_unique` le détecte dans les tests.

**Exception : pendant une save** (`save_busy()`, ou feuilles d'images pas encore vidées
après `end_save`), l'objet reste **épinglé** (`gc_pinned`) : les images tiennent un clone
de tout ce qu'elles capturent jusqu'à la fin, recopier doublerait la mémoire des blocs
marqués pendant toute la save. Ce n'est qu'une question de mémoire : recopier resterait
correct. Testé par tranche (une save peut démarrer entre deux). Les listes différées
ZSet/List vidées après la fin de la save ne sont pas attendues (cas rare, correct).

### 8.5 Interdits

- **GC pendant une save : permis** (décision du 2026-10-22, remplace « pas de GC pendant
  une save »). Déplacer un `SharedByte` ne change pas la vue T0 : mêmes octets, autre
  adresse. Les nœuds ne bougent pas, donc la pile DFS (des idx) et le bitset `intact`
  restent valides. Conditions :
  1. la réécriture du pointeur par le GC **ne passe pas par la barrière** (`before_write`) :
     ce n'est pas une mutation, elle ne doit pas capturer. Un point d'écriture à part,
     réservé au GC, documenté comme tel. Un nœud intact déplacé est lu plus tard par la
     save à sa nouvelle adresse, avec les mêmes octets ;
  2. entre deux tranches, la save ne tient aucun pointeur brut (SAVE_DESIGN I5 :
     `own_pending` clone avant toute pause) et les images oxidart tiennent un clone : tout
     ce que la save garde a rc > 1, donc est épinglé pendant la save (exception de §8.4) ;
  3. **valart est sauté pendant une save** : ses images sont des copies bit à bit **sans
     refcount** (SAVE_DESIGN §2.A), une valeur à rc == 1 peut donc être lue par une image ;
     la déplacer et libérer l'ancienne adresse serait une lecture de mémoire libérée.
     Plus tard si besoin : déplacer quand même, mais différer la libération de l'ancienne
     copie jusqu'à `end_save` (comme `deferred_bytes`). **Écarté : un bitmap des nœuds
     valart capturés que le GC sauterait.** Il serait faux pour la même raison que le
     bitset `captured` écarté par SAVE_DESIGN §2.B : HDEL / SREM font remonter une entrée
     d'une feuille capturée vers un ancêtre non capturé, et l'image de la feuille la lit
     encore ;
  4. le **compactage HiSlab** (§9) reste interdit pendant une save : lui déplace des nœuds,
     donc des idx.
- Rien de daté ne survit à une tranche (règle d'or, ARCHITECTURE §1.1) : le GC ne garde
  entre deux tranches que son curseur (index de slot, toléré parce que le parcours ne
  promet rien) et ses indices épinglés vérifiés à la relecture.
- Tout porteur d'un pointeur vers les octets d'un `SharedByte` au-delà du tour doit tenir
  un clone (rc). Aucune iovec brute vers une valeur sans rc.

### 8.6 Objets de structure

Pages des nœuds, `CompactPath`, objets `HashSmall` / `SetSmall`, débordements valart : un
seul propriétaire chacun, que le parcours linéaire visite **avant** d'atteindre l'objet
(le nœud qui le pointe). Ils sont plus simples à évacuer que les `SharedByte` (pas de rc).
Les pages de nœuds sont redimensionnées en place : réallocation = nouvelle adresse dans le
pool, comme une évacuation.

### 8.7 Chiffres et bascules (2026-10-22)

Valeurs de départ, réglables, à confirmer sur mesures.

| quoi | valeur |
|---|---|
| bloc / page / granule | 64 Kio / 2 Mio / 2 o |
| objets moyens (§6) | emplacement > M = 2 Kio : fenêtre de 8 blocs, Best-Fit |
| grands objets (§6) | données > G = 16 Kio : jemalloc + `background_thread` |
| réserve (§8.3) | `max(2 pages, vivants / 16)` |
| A sous charge | blocs < 75 %, si f > 15 % et ≥ 8 Mio récupérables |
| A au repos | blocs < 90 %, si f > 5 % |
| B | excédent > `max(réserve, 10 % du tenu)` soutenu D = 10 s |
| rendu d'une page libre au-delà de la cible (§3) | après 10 s libre |
| tranche | 50–100 µs ; 512 slots entre deux lectures du CQ (à recaler sur le coût mesuré par slot) |
| « au repos » | la boucle a dormi au moins une fois dans les 10 dernières ms |

**Pacer sous charge** (§2) : une passe visite N slots et doit finir avant que les
allocations aient consommé la réserve R, d'où

`budget du tour (slots) = max(plancher, octets alloués ce tour × N / R)`.

Au repos, pas de limite : on avance par tranches.

**Cycle de vie d'une passe** :

| cas | règle |
|---|---|
| marquage | figé au début de la passe ; B ne marque qu'entre deux passes |
| une save démarre en pleine passe | la passe **continue** (§8.5) ; les `SharedByte` de valart sont sautés jusqu'à `end_save` et rattrapés par la passe suivante |
| la réserve s'épuise en pleine passe | on prend une page neuve (le RSS monte un moment), comptée dans `INFO` ; la passe ne bloque jamais |
| bloc marqué non vide en fin de passe (objet raté ou épinglé) | reste marqué pour la passe suivante ; démarqué au bout de 2 passes |

**Bascules**, de la mémoire la plus large à la plus serrée : au repos A à 90 % (+ B si
excédent) → sous charge A à 75 % + pacer → peu de blocs libres : A passe avant B →
vivants > budget : `maxmemory` (pas en v1).

**`INFO`** : en plus de §10.1, passes abandonnées, pages neuves prises faute de réserve,
blocs démarqués.

**Critères d'acceptation de la v1** :
- RSS après suppression de 90 % des clés puis GC : ≤ vivants × 1,15 + réserve
  (aujourd'hui 10 × les vivants, §13.1) ;
- écrasements au hasard pendant 30 s : RSS stable à ±15 % ;
- débit et p99.9 identiques à mimalloc sur `scripts/bench_vs_valkey.sh` ;
- première requête après un creux : surcoût ≤ une tranche ;
- débit d'évacuation au repos (Mo/s) : relevé, pas imposé.

**Saves fréquentes : tranché le 2026-10-22.** Le GC tourne pendant les saves (§8.5) : des
saves qui se suivent (toutes les 30 s, ou en continu sous AOF : 118 s vues sous YCSB à
1 cœur) ne l'empêchent plus de finir. Reste : sous saves continues, les `SharedByte` de
valart ne sont jamais évacués ; si une charge Hash/Set le montre, passer à la libération
différée de §8.5 point 3.

---

## 9. Compactage HiSlab

Une tâche de fond fait `insert(pop du dernier nœud)` : le dernier slot occupé part dans le
premier slot libre, la fin de la slab se rend par pages de 2 Mio (THP).

### 9.1 Références à mettre à jour

- le **parent** : O(1) grâce à `parent_idx` ;
- le `parent_idx` de **chaque enfant** (jusqu'à 256 en `Wide256`) ;
- `root_idx`, les **tags TTL** (bitmap tagué), le futur **tableau CLOCK** (§10), les indices
  épinglés du GC (tolérés, §8.4).

### 9.2 Pipeline (lots de 8)

| tour | précharge | travail fait pendant l'attente | dépend de |
|---|---|---|---|
| 1 | 8 derniers nœuds (2 lignes chacun) + 8 slots libres (en écriture) | — | rien |
| 2 | 8 parents (2 lignes) + enfants des 8 nœuds | **copie des 8 nœuds** (source et destination déjà en cache) | tour 1 |
| 3 | emplacement exact de l'index de l'enfant chez chaque parent (cellule inline ou page) | réécriture des `parent_idx` des enfants | tour 2 |
| 4 | — | réécriture des index chez les parents, tags TTL, CLOCK | tour 3 |

En régime établi, on recouvre aussi d'un lot à l'autre : préchargements du lot k+1 pendant
la copie du lot k et les réécritures du lot k−1. Les slots libres se prennent dans l'arbre
de bitmaps de hislab (pas de liste chaînée dans les slots, donc pas de sauts dépendants).

**Limite matérielle** : un cœur ne garde qu'un nombre limité de lignes en cours de
chargement (de l'ordre de 10 à 20 selon le CPU). 8 nœuds × 2 lignes l'atteignent déjà :
les enfants d'un `Wide256` passent par lots séparés dans le même pipeline.

### 9.3 Pièges

- **Parent ou enfant dans le même lot** : les derniers slots sont souvent des nœuds créés
  ensemble. Avant toute réécriture, traduire chaque index (parent, enfant) par la table
  ancien → nouveau du lot (8 entrées, recherche linéaire), sinon on écrit dans un slot
  qui vient d'être libéré. Test dédié : une chaîne parent → enfant → petit-enfant dans les
  8 derniers slots.
- **Jobs `Detached`** (`UNLINK prefix*`, `FLUSHDB`) : leur pile garde des index de nœuds,
  et un nœud empilé peut avoir un parent déjà libéré (`parent_idx` vers un slot mort, peut
  être déjà réattribué). Déplacer ce nœud écrirait dans ce slot : corruption silencieuse.
  **v1 : pas de compactage tant qu'un job `Detached` est en cours**, comme pendant une
  save.

---

## 10. maxmemory

### 10.1 Ce qu'on compte

- `used_data` : **blocs réservés** des pools données (`SharedByte`, objets de structure,
  grands objets) + slots vivants des slabs × 128 o. C'est ce que borne `maxmemory`.
- `used_service` : pools court et buffers, repli. Bornés par leurs propres limites
  (buffers de sortie par client, plafond de l'AOF), **pas** par l'éviction : évincer des
  clés pour un client lent n'a pas de sens.
- Système (AOF, backlog, save) : non compté, borné par configuration, affiché.
- `INFO` : par pool, octets vivants et blocs réservés, fragmentation exacte
  (réservé / vivant), RSS, pages prêtes et rendues, passes de GC, octets évacués, objets
  épinglés, fautes de page synchrones.

### 10.1 bis Tout le résident est compté (2026-10-27)

Avant : ~86 Mo sur 236 de RSS (jeu mixte de 140 Mo de commandes) n'apparaissaient nulle
part. Les HiSlab grandissent en touchant des pages, sans appel à l'allocateur ; `INFO` ne
montrait que leurs trous.

- **Mesure, pas estimation** : `mem_tracked_bytes` = pages résidentes (`mincore`) de chaque
  région à nous — pool, `large` (tas Rust et slabs de classes compris), les 7 HiSlab
  (`mem_hislab_<nom>_bytes`, plus `_touched_bytes` et `_live_bytes`), table des poignées,
  tables par bloc du pool et par granule de `large` — plus `BigBuf` et le repli libc
  (`mem_libc_bytes`, compté dans `RxAlloc`). Pourquoi `mincore` : sous THP `always`, une
  première écriture prend tantôt 2 Mio, tantôt 4 Kio ; arrondir à 2 Mio comptait 8 Mo de
  trop, ne pas arrondir 17 Mo de moins (tables de 4 × 64 Mio de `large` : 0,2 Mo écrits,
  8 Mo résidents). hislab 0.2.6 : `touched_bytes`, `resident_bytes`.
- **Écart** `mem_untracked_bytes` = `RssAnon` − compté : 0,2 Mo à vide, 2–3 Mo chargé ou
  après suppressions (pile, binaire, libc pour elle-même). S'il grandit avec les données,
  une région manque : `tests/memory.rs` le vérifie.
- **Défaut trouvé : un HiSlab ne rendait jamais sa fin.** Le compactage se déclenche sur
  les trous *sous* le dernier occupé ; un slab vidé par le haut (tous les ZSet supprimés,
  dernières clés effacées) n'en a aucun. Mesuré : 22 Mo de B+tree et d'index de ZSet
  résidents pour 0 ZSet. **Rognage** (`OxidArt::trim_slabs`, minuteur du GC, 100 ms) :
  fin touchée rendue au-dessus du dernier occupé + 2 Mio gardés, dès qu'elle dépasse 2 Mio
  de plus ; rien ne bouge (pas pendant une save ni un compactage). Vaut aussi pour les
  en-têtes de ZSet et de List, qui n'ont pas de compactage. `mem_hislab_trimmed_bytes`.
- **Défaut trouvé : la file des suites sales de `large` suivait le trafic.** Une entrée
  par libération, périmées gardées jusqu'au `decay` (10 s), capacité jamais rendue :
  390 K entrées, 6 Mo dans la libc pour un chargement. Nettoyée quand elle double (suites
  encore libres et sales, une entrée par suite, la dernière), capacité rendue : bornée par
  les suites libres ; 0,1 Mo au même chargement.

### 10.2 Victimes : CLOCK

Les feuilles inline n'ont pas d'en-tête, et 4 o par clé coûteraient 5 à 10 % sur des
petites clés. CLOCK (seconde chance) : un bit de référence par clé, mis à 1 à l'accès ; un
curseur balaie les nœuds (même mécanique que le futur évicteur TTL à curseur) : bit à 1 →
remis à 0 ; bit à 0 → évincée. Pas de tirage, pas de pool de candidats, pas de tri.

Le bit vit **hors du nœud** : un `u64` par nœud dans un tableau à part, bit `radix % 64`
(le radix d'une entrée est stable, son rang ne l'est pas). 8 o par nœud de 128 o ; en
`Wide256`, 4 clés partagent un bit. Hors du nœud, poser un bit pendant une save ne copie
pas le nœud. Coût : une ligne de cache de plus par lecture, à précharger avec le nœud dans
les descentes entrelacées (à mesurer).

Politiques v1 envisagées : `noeviction`, `allkeys-lru`, `volatile-lru` (CLOCK),
`volatile-ttl` (bitmap TTL existant). LFU plus tard (compteur à 2 bits, ou CLOCK-Pro).

### 10.2 quater Politiques et balayage (décisions de l'utilisateur, 2026-10-28)

- **Par défaut, sans coût** (rien d'écrit à la lecture) : `noeviction`, `allkeys-random`,
  `volatile-random`, `volatile-ttl`. **Feature cargo `eviction`** pour ce qui écrit à chaque
  accès : `*-lru` (CLOCK), `*-lfu` (octet `lfu`, §10.2 ter). Politique demandée mais pas
  compilée : refus au démarrage, pas de repli silencieux.
- **Pas de tirage, un balayage** : curseur de slot sur le bitmap d'occupation
  (`allkeys-*`) ou le bitmap tagué TTL (`volatile-*`) ; le nœud est lu par son indice,
  l'éviction se fait sur place, la recompression par `parent_idx`. Jamais de parcours de
  l'arbre pour choisir. « random » garde le nom Redis mais est un tour de slots : chaque clé
  au plus une fois par tour, pas de biais par le nom (l'ordre lexicographique évincerait
  toujours la même zone de noms), à peu près FIFO.
- **Pas de fusion avec le GC** (« fausse bonne idée, alourdirait le GC ») : l'évicteur a
  son curseur et son rythme, le GC le sien. `TaggedHiSlab` et le tag TTL gardés : l'évicteur
  ne visite que les nœuds qui portent un TTL.
- **Évicteur TTL à curseur fait** (`OxidArt::evict_step`, remplace le tirage à la Redis :
  400 tirages par seconde, chacun recomptant tout le niveau 1 du bitmap) : tranches de
  1 024 nœuds tagués, toutes les 1 ms pendant un tour (100 µs si plus d'un quart des
  nœuds visités avaient des expirées), 1 s entre deux tours ; `attached()` (remontée
  jusqu'à la racine) seulement si le nœud a quelque chose à retirer. Mesuré : 1 M de clés
  `EX 2` toutes retirées moins de 0,5 s après l'échéance.
- **Plus tard** : éviction par préfixes prioritaires (`maxmemory-evict-prefixes`),
  détachement d'un sous-arbre d'un coup, propre à un radix.

### 10.2 bis Compteur dans la valeur (décisions de l'utilisateur, 2026-10-23)

Remplace le tableau à part de §10.2 pour les chaînes et les conteneurs (le tableau reste
l'option des entiers, qui n'ont pas d'en-tête).

- **Où** : dans l'objet, pas dans le nœud — le nœud n'a aucun octet libre (128 o, ligne 1
  pleine, ligne 2 = cellules ; vérifié par `offset_of!`) et une feuille inline paierait une
  cellule de 8 o. Chaînes : l'en-tête du `SharedByte` (la ligne de la valeur, lue de toute
  façon pour répondre). Conteneurs : l'en-tête du petit bloc Hash / Set (6 octets libres)
  ou la racine valart ; les champs et membres ne paient rien. Budget accepté : de l'ordre
  de 2 o par clé (« 10M clés = 20 Mio, largement respectable »).
- **Niche de `rc`** : `rc` passe de 16 à 8 bits, les 8 bits libérés portent le compteur
  (0 o de plus). Fait le 2026-10-28 avec une table de débordement (§10.2 ter) : plus
  aucune hypothèse sur le nombre de détenteurs. Prérequis : **les lectures ne clonent plus** les `SharedByte`. `GET`,
  `HGET`, `MGET`, `HGETALL`… encodent depuis `&SharedByte` / `&[u8]` (on lit pour recopier
  dans la réponse puis on relâche : le clone n'apporte rien et coûte deux écritures dans
  l'en-tête par lecture — un gain en soi, éviction ou pas). Détenteurs légitimes restants :
  l'arbre, l'image de save, les rares commandes qui gardent une valeur (jobs, Pub/Sub) →
  `rc` reste à quelques unités ; `debug_assert` dans `clone` sous le seuil, saturation
  conservée en release.
- **Politique** : LFU par compteur de Morris sur 8 bits (comme Redis), **décroissance par
  l'aiguille de balayage** (pas d'horodatage) ; CLOCK = le même compteur réduit à « touché
  depuis le passage de l'aiguille ».
- **Feature cargo `eviction`** (`radixox-lib`, relayée par `oxidart` et `radixox` :
  `cargo install radixox --features eviction`) : désactivée, le chemin de lecture n'écrit
  rien de plus ; les deux configurations compilent et passent les tests.
- **Balayage** : réutilise les énumérateurs du GC (`GcVisitor`) — un visiteur de plus qui
  lit et fait décroître les compteurs et note les candidats.
- **`volatile-*` très rapides** : les nœuds qui portent une clé avec TTL sont déjà tagués
  dans la `TaggedHiSlab` ; l'aiguille de `volatile-lfu` / `volatile-lru` / `volatile-ttl`
  ne parcourt **que les nœuds tagués**, jamais les clés sans TTL ; `volatile-ttl` lit
  l'échéance déjà dans la feuille.

### 10.2 ter `rc` sur 8 bits et table de débordement (fait le 2026-10-28)

Inquiétude de l'utilisateur : 8 bits de `rc` qui saturent à 255 (l'ancienne saturation à
`u16::MAX` rendait l'objet immortel), c'est une fuite qu'on peut provoquer exprès dès qu'une
fonction tient des valeurs (zéro copie vers la sortie ou le backlog, DURABILITY étape 8 :
256 clients lents sur une même valeur suffisent). Aujourd'hui les lectures relâchent leur
clone avant la commande suivante, mais c'est un invariant global que rien ne vérifie.

- **En-tête à taille fixe** : `[len_lo u16][rc u8][lfu u8]`. `rc` = `0xxxxxxx` (0 à 127)
  ou `1iiiiiii` = indice d'une case de la table, `[u32; 128]` en `static mut` (mono-thread
  comme le pool ; `SharedByte` n'est pas `Send`). `lfu` est libre, jamais emprunté.
- **Entrée et sortie au même seuil** : le 128e détenteur prend une case libre ; quand la
  case redescend à 127, elle est rendue et le compte revient dans l'en-tête. Remplir la
  table demande 128 objets tenus chacun plus de 127 fois en même temps (16 K détentions).
- **Table pleine : `clone` copie** (objet neuf, `rc == 1`). Correct parce que les octets
  d'un objet partagé ne changent jamais (`overwrite_from`, `to_uppercase` exigent
  `rc == 1`) : jamais d'échec, jamais de fuite, seulement de la mémoire, déjà bornée par
  le budget de sortie.
- **GC** : un objet de la table a `rc > 1`, il est épinglé ; son adresse ne change pas.
- **Chemin chaud** : un test (`< 127` au clone, bit 7 au drop), comme le `!= u16::MAX`
  d'avant ; table et copie sur des fonctions `#[cold]`.
- `INFO` : `mem_rc_overflow_slots`, `mem_rc_overflow_copies`. Tests :
  `shared_byte_rc_overflow_table`, `shared_byte_rc_overflow_full_copies` (radixox-lib),
  objet de la table épinglé dans `gc_full_pass_moves_values_and_pins_shared` (oxidart).

### 10.4 Registre des pages (fait le 2026-10-28, `radixox-lib/src/pages.rs`)

But : une borne **stricte** (« `maxmemory` 2 Gio = 2 Gio »). `mincore` (§10.1 bis) dit ce qui
est résident après coup ; pour refuser avant, il faut compter avant que les pages soient
écrites. Le registre est ce compte ; `maxmemory` sera la politique qui le consulte.

- **Principe** : chaque région déclare ce qu'elle peut rendre résident au moment où elle
  grandit (`charge`), et le rend quand elle rend ses pages (`credit`). Par tranche de 2 Mio
  sous THP, par page de 4 Kio en `MADV_NOHUGEPAGE`. Pessimiste : une tranche entière pour
  un octet écrit, jamais l'inverse. `Tranches` part de la frontière sous `base`, pour qu'une
  huge page à cheval (§18.14) soit toujours à quelqu'un.
- **`charge` ne refuse jamais** : une région qui grandit est au milieu d'une écriture.
  Refuser se fera avant la commande, par la réservation de `maxmemory` contre le registre.
- **Le faulting reste paresseux** : compter ne remplit rien. Coût nul sur les chemins
  chauds : HiSlab garde son seul test `idx >= touched_end`, mais `touched_end` est désormais
  la fin de la tranche comptée (la fonction froide tourne une fois par 2 Mio, l'écriture
  de `touched_end` à chaque insertion au sommet a disparu) ; les autres régions grandissent
  déjà sur des chemins lents.
- **Branchements** :

  | région | compte | rend |
  |---|---|---|
  | HiSlab (7) | `grow`, une fois par tranche | `release_above` |
  | pool, données | `page_fault` (page neuve ou rendue) | `release_step` |
  | pool, 5 tables par bloc | avec `next_page` | — |
  | `large`, données | `held + dirty` au granule : suite propre ou neuve prise, propre fusionnée dans une sale | `release_step` |
  | `large`, 5 tables par granule | avec `top` | — |
  | `MapArr` (file, slabs de `large`) | `push` au-delà du touché | `truncate` |
  | table des poignées | `top` | — |
  | `BigBuf` | capacité, à chaque `mremap` | `munmap` |
  | mappings directs | `mmap` | `munmap` |

- **Tables de `large` en 4 Kio** (`MADV_NOHUGEPAGE`) : sous THP, les 5 tables par granule
  prenaient 2 à 4 Mio chacune pour quelques Ko écrits. RSS anonyme : 14,4 → 6,1 Mo à vide,
  67 → 54,7 Mo chargé (jeu `redis-benchmark`). Elles ne servent que sur les chemins lents.
- **Mesuré** (chargé) : registre 64 Mo pour 54,5 Mo résidents mesurés. L'écart (~9,5 Mo)
  vient surtout des 5 tables du pool, comptées par tranche (elles restent sous THP : `live`
  est touchée à chaque libération, pas de pages de 4 Kio sans mesure du TLB).
- **Débit** : SET pipeliné 64 (memtier, 6 × 8 connexions, compté côté serveur, 3 passages
  alternés, gouverneur `powersave`) : 2 354–2 394 k/s avant, 2 364–2 391 après ; CPU du
  serveur 75 % dans les deux cas.
- `INFO` : `mem_charged_bytes`, `mem_charged_peak_bytes`. Tests : `pages::tests`,
  `hislab::test::compaction_primitives` (registre = tranches touchées, rendu au
  `release_above` et à la destruction), `large::tests::random_against_model` (part de
  `large` = `charged_bytes()` à chaque pas, tout rendu à la destruction),
  `tests/memory.rs` (registre ≥ mesuré, écart < 32 Mo, baisse après rognage).

### 10.5 Total strict : décisions de l'utilisateur (2026-10-28), à implémenter

- **`maxmemory` borne le total du processus** (« 2 Gio = 2 Gio »), contre le registre
  (§10.4). Défaut `noeviction` ; message `-OOM` exact de Redis ; noms Redis dans `CONFIG`
  (`maxmemory`, `maxmemory-policy`, `maxmemory-samples` ignoré), `RADIXOX_MAXMEMORY`,
  `RADIXOX_MAXMEMORY_POLICY` ; `CONFIG SET maxmemory` à chaud (en dessous de l'usage :
  éviction de fond, ou `-OOM` en `noeviction`).
- **Réservation avant exécution** : coût borné calculé avant la commande ; `-OOM` sans
  exécution partielle ; une borne haute peut refuser une commande qui aurait tenu (accepté).
- **Démarrage** : save ou AOF plus gros que `maxmemory` → refus de démarrer, message clair.
  **Réplica** : applique tout ce que pousse le maître, évince localement, le signale.
- **Tampons fixes en alternance au lieu de budgets globaux** (remplace les budgets d'entrée
  et de sortie de 1 Gio) :
  - sortie d'un client : 2 tampons ; 64 Kio par défaut, doublés jusqu'à 2 Mio quand le
    producteur les remplit, ramenés à 64 Kio au repos. Les deux pleins : le job est parqué
    et la lecture du client suspendue (contre-pression, pas de fermeture). Les blocs au-delà
    du petit tampon viennent d'une **réserve commune** plafonnée (part du total) ; vide →
    attente. Une connexion à petites réponses ne prend jamais de bloc.
  - réponses de taille inconnue d'avance (`KEYS motif`) : `*N` part avant le premier
    élément en RESP2, compter puis émettre casserait le protocole (job non atomique) →
    construites en entier (`BigBuf`) dans le plafond du client ; au-delà, rien n'est encore
    parti : `-ERR reply exceeds output limit, use SCAN`.
  - save : 2 tampons en alternance (aujourd'hui 10 Mo, `persist.rs:109`).
  - AOF : taille selon le **débit d'écriture**, pas la taille de la base (une petite base
    peut recevoir un flot massif) ; 64 Kio → 2 Mio ; disque trop lent → les écritures
    attendent un tampon libre (au lieu du plafond de 64 Mio).
  - réplicas : 3 tampons ; le 3e pas réutilisable (réplica pas à jour) → trop lent,
    déconnecté, resynchronisation complète.
- **Réserve CoW de la save** : `RADIXOX_SAVE_RESERVE` / `CONFIG` et `BGSAVE RESERVE
  <octets>`, prise dans le total ; une save ne démarre que si la réserve est libre, donc ne
  manque jamais de mémoire ; les copies de la barrière y comptent ; réserve épuisée →
  `-OOM` aux écritures, pas d'éviction (évincer un nœud intact force une copie), la save
  n'est jamais abandonnée.
- **Ordre** : tampons fixes (sortie, save, AOF, réplicas) → `maxmemory` + `noeviction` +
  réservation → politiques gratuites → éviction de fond → feature `eviction`.
- **Avancement** : plafond de sortie par commande + capacité rendue faits (RUNTIME_ARCH
  §6.2 ter, 2026-10-28) ; grandes valeurs envoyées depuis l'arbre sans copie (§6.2 quater) ;
  AOF : plafond des blocs non écrits 64 → 4 Mio (deux tampons de 2 Mio, écrivains en
  attente au-delà ; SET pipeliné + AOF −1 à −3 %, bruit) ; save synchrone par tranches de
  2 Mio (BGSAVE l'était déjà : `bgsave::CHUNK`, tampons en alternance).
  Réplicas en ligne : trop lent au-delà de 6 Mio (+ plus gros bloc), déconnecté
  (`RADIXOX_REPL_ONLINE_LAG_MB`, DURABILITY §10.5).
- **`maxmemory` + `noeviction` fait** (2026-10-28) :
  - limite des données = `maxmemory` − budgets d'E/S non utilisés − réserve de save (hors
    save), comparée au registre (`Core::oom_limit`) ;
  - admission avant exécution : `Cmd::may_grow` (le `denyoom` de Redis : les suppressions,
    pops et TTL passent), coût = 2 × frame + 512 o par élément écrit
    (`write_cost`), plus 128 o par membre des sources pour `Z*STORE` (seule estimation) ;
    `-OOM` exact de Redis, compteur `oom_rejected_commands` ;
  - AMAC coupé pour une fenêtre dont le pire cas dépasserait (chaque écriture passe alors
    par la vérification) ;
  - `CONFIG GET` (motifs `*` `?`) / `SET` (`maxmemory`, `maxmemory-policy`,
    `maxmemory-samples` ignoré, `save-reserve`), `BGSAVE RESERVE <octets>`,
    `RADIXOX_MAXMEMORY` / `_POLICY` / `RADIXOX_SAVE_RESERVE` ; budgets d'E/S = 10 % chacun
    si non fixés ; refus de démarrer si les données chargées ne tiennent pas ;
  - mesuré : `maxmemory 64mb`, `SET` de 1 Ko jusqu'au refus → 30 940 acceptés, RSS 44 Mo ;
    le registre dépasse la limite des données d'au plus une tranche (granularité) ;
  - **défaut trouvé en route** : une connexion arrêtée par son plafond de sortie (client
    qui ne lit pas) retenait les tampons partagés de l'anneau de réception, jusqu'à les
    épuiser — ce qu'elle reçoit est maintenant recopié dans son `rx` comme une connexion
    parquée, et le budget d'entrée suspend sa réception (contre-pression TCP). Mesuré :
    200 Mo envoyés sans lire sous `maxmemory 64mb` → client freiné, pas coupé, un autre
    client servi, serveur à 51 Mo ;
  - tests : `tests/maxmemory.rs`, `exec::maxmem::tests`.
  - **usage effectif** (même jour) : le registre ne descend qu'au rendu des pages ; après un
    `DEL` de tout, plus aucun `SET` ne passait (mesuré : 16 506 puis 0). L'usage =
    registre − réutilisable sans nouvelle page (pages vides du pool, suites libres et
    emplacements libres de `large`, trous des HiSlab : `Core::mem_reusable`, en O(1)) +
    coût déjà admis dans la fenêtre. Trois cycles remplir / tout supprimer sous
    `maxmemory 48mb` : 22 657, 22 688, 22 695 acceptés, RSS 35,7 Mo. Le total reste borné :
    le réutilisable est déjà compté et repris avant toute nouvelle page. `INFO` :
    `used_memory` (effectif), `mem_reusable_bytes`.
- **Politiques gratuites + éviction de fond faites** (2026-10-28) :
  - `OxidArt::evict_for_memory` : curseur de slot sur le bitmap d'occupation
    (`allkeys-random`) ou tagué (`volatile-random`), clés du nœud visité évincées sur
    place ; `volatile-ttl` : sur une fenêtre de nœuds tagués, les entrées à l'échéance la
    plus proche. Chaque clé est rendue avant retrait (`key_to_node` : remontée des
    parents) et part dans le journal comme `DEL` (pas sur un réplica, dont le flux est
    celui du maître). Pendant une save (depuis la save sans COW, 2026-12-17) : seulement
    les nœuds déjà réglés par le parcours ou créés après T0 (`save_settled`), et seulement
    les valeurs que la save ne tient pas (`written_in_patches`) ; une écriture qui ne tient
    pas attend que le parcours règle d'autres nœuds (≤ `MEM_WAIT_MAX`) ou que les correctifs
    partent sur disque (`BgSave::draining`) — SAVE_DESIGN.md « État ». Test :
    `evict_for_memory_reports_exact_keys` (les clés rendues sont exactement celles qui
    disparaissent).
  - **cible = données vivantes estimées** (`live_estimate` = usage − place libre des blocs
    entamés du pool, que le GC rendra) : sinon l'éviction ne voit pas son effet et vide la
    base. L'admission reste stricte (registre).
  - **de fond** : au-delà de `limite − 5 %`, tranches de 1 024 nœuds / 256 clés toutes les
    1 ms (`Timer::MaxMem`, relancé par le minuteur du GC) ; **synchrone** : une écriture qui
    ne passe pas évince 64 clés puis revérifie strictement, sinon `-OOM`.
  - **mémoire système dans le budget** (`system_budget`) : 2 × plafond de l'AOF, backlog de
    réplication + retard toléré par réplica. Sans : AOF actif, pic de RSS 52,6 Mo pour
    `maxmemory 48mb` ; avec : 46,3 Mo.
  - mesuré (`maxmemory 48mb`, `allkeys-random`, 200 000 `SET` de 1 Ko en 0,6 s) : sans AOF
    197 963 acceptés (1 % de `-OOM`), 180 533 évincées, pic de RSS 39 Mo ; avec AOF 170 360
    acceptés (15 % de `-OOM` : les `DEL` passent aussi par l'AOF, et la place libérée attend
    le GC), pic 46,3 Mo ; redémarrage sur l'AOF : même contenu (digest identique).
  - **LRU / LFU (feature `eviction`) faits** : compteur de Morris dans l'octet `lfu` des
    valeurs string (`SharedByte::touch`, incrémenté par `get`, `get_hinted`, `str_hinted`
    seulement avec la feature ; facteur 10 comme Redis ; valeur initiale `LFU_INIT` = 5).
    Aiguille (`oxidart::Heat`) : LFU = −1 par passage, évincée à 0 ; LRU (CLOCK) = au-dessus
    de `LFU_INIT` (lue depuis le dernier passage) → ramenée à `LFU_INIT` et épargnée, sinon
    évincée. **Piège trouvé** : en comptant une valeur neuve comme « lue », le premier tour
    épargnait tout et le suivant évinçait dans l'ordre des slots, la clé chaude (au début)
    comprise — test `lru_hot_key_survives_continuous_eviction`. Entiers et conteneurs sans
    compteur : froids (v1). Coût sur `GET` pipeliné 64 : non concluant (1 620–1 917 k/s
    sans, 1 640–1 824 avec, dérive de ±8 % entre passages, gouverneur `powersave`) ; sans la
    feature, rien n'est écrit à la lecture. Tests : `lru_and_lfu_spare_read_keys`,
    `lru_keeps_hot_keys` (intégration, 900+ clés chaudes sur 1 000 gardées).
- **`KEYS` trop gros** (2026-10-28) : au-delà de la limite de sortie du client, le job
  s'arrête pendant la construction, rend son `BigBuf` aussitôt et répond `-ERR reply
  exceeds output limit, use SCAN` (rien n'était parti : `*N` est écrit à la fin) ; avant,
  la réponse était construite en entier puis la connexion fermée. Test :
  `keys_too_big_is_an_error_not_a_close`.
- **Audit des temporaires et grosses réponses** (2026-10-28) :

  | commande | aujourd'hui | borné ? |
  |---|---|---|
  | `GET` & co. d'une grande valeur | envoyée depuis l'arbre (§6.2 quater) | oui, sans mémoire |
  | `LRANGE`, `ZRANGE` (et variantes) | job par tranches au-delà de 8 192 éléments (**remplacé le 2026-12-28**, DURABILITY_DESIGN §17.7) | oui |
  | `KEYS`, `SCAN`, `ZSCAN` | `BigBuf` sous la limite / pages | oui |
  | écritures (`Z*STORE` compris) | réservation avant exécution | oui (estimation pour `Z*STORE`) |
  | `HGETALL`, `HKEYS`, `HVALS`, `SMEMBERS` | réponse entière dans `out` en une commande | **non** : une grosse collection dépasse le plafond de sortie le temps d'une commande |
  | `ZUNION` / `ZINTER` / `ZDIFF` (sans `STORE`), `MGET` de grosses valeurs | `Vec` temporaire / `out` | **non**, même raison |

  Reste : faire passer les lectures de collection entières par le mécanisme des jobs de
  plage (taille connue d'avance : `HLEN`, `SCARD` → `*N` puis tranches), et les opérations
  d'ensemble de ZSet sans `STORE` par un job ou une réservation sur le budget de sortie.
  Aucune éviction pour un temporaire (décision §10.5).
  - tests : `tests/maxmemory.rs` (`eviction_keeps_writes_going_under_the_limit`).
- **Tests des cas limites et trois bugs corrigés** (2026-10-28) :
  - **sur-éviction** : `pool::reusable_bytes` ne comptait que les pages entièrement vides ;
    un bloc de 64 Kio vidé dans une page encore active n'était compté ni réutilisable ni
    dans `fragment_free_bytes` (blocs tenus seulement), alors que `take_block` le sert avant
    toute page neuve. L'éviction ne voyait son effet qu'aux pages vidées et continuait :
    après un remplissage, l'estimation tombait jusqu'à 28,9 Mo pour une cible de 38,25 Mo
    (11 000 à 14 000 clés de 1 Ko gardées sous `maxmemory 48mb`, 1 456 `-OOM` sur 150 000).
    Maintenant : blocs libres de toutes les pages tenues, sauf ceux des pages en évacuation
    (rendus en fin de passe) → 21 100 à 21 250 clés, estimation 38,1 Mo, ~110 `-OOM`.
  - **`CONFIG SET maxmemory` sur un serveur lancé sans limite** : `io_budgets_auto` restait
    faux, les budgets d'E/S gardaient 1 Gio chacun, limite des données = 0, et
    `allkeys-random` évinçait **toute** la base. Les budgets sont maintenant dérivés dès
    qu'ils ne sont pas fixés par l'environnement ; `CONFIG SET maxmemory` refuse une valeur
    qui ne laisse rien aux données (même règle qu'au démarrage).
  - **mémoire système comptée deux fois** : `oom_limit` retirait tout `system_budget` alors
    que l'AOF en attente et le backlog sont déjà au registre. AOF + réplica sous 48 Mo :
    chaque clé acceptée était évincée, 68 % de `-OOM`. Maintenant, comme pour l'E/S, ce que
    le système tient déjà (le plus grand de l'AOF en attente et du backlog : ils peuvent
    partager des blocs) est rendu à la limite → 3,6 % de `-OOM`.
  - **une frame plus grosse que le budget d'entrée** (10 % de `maxmemory`, 4,8 Mo pour
    48 Mo) ne recevait jamais de réponse : corrigé en best effort (RUNTIME_ARCH §6.2 bis,
    budget global d'entrée) : admise si 2 × sa taille + le budget d'entrée tiennent, sinon
    `-OOM` et fermeture. Le backlog par défaut (64 Mio) dépassait à lui seul une petite
    `maxmemory` : au plus 1/16 de la limite depuis le 2026-12-27.
  - tests (`tests/maxmemory.rs`) : pic de mémoire anonyme (`VmHWM` − résident fichier) sous
    la limite, pas seulement l'état final ; éviction arrêtée à au moins 90 % de la cible
    (`assert_not_over_evicted`) ; Hash / Set / ZSet / List admis puis évincés entiers,
    `ZUNIONSTORE` refusé sans exécution partielle ; AOF + réplica : même condensé sur le
    réplica (qui n'évince rien) et après relance du primaire sur son AOF ;
    `CONFIG SET maxmemory` sous l'usage (`noeviction` puis éviction de fond sans écriture,
    puis rien d'évinçable : `PING` < 50 ms) ; `volatile-random` ne touche aucune clé sans
    TTL, `volatile-ttl` évince des échéances moyennes plus proches ; `volatile-lru` avec la
    feature. Course corrigée : `DBSIZE` lu pendant l'éviction de fond (test instable).
  - **éviction à l'admission pendant une pause du GC** (2026-10-29, révélé par l'essai des
    classes de page, branche `page-classes`) : une passe du GC qui rend moins de 2 Mio
    suspend le déclenchement 10 s ; la place libérée par l'éviction reste dans des blocs
    entamés, l'admission stricte (`charged − réutilisable`) reste fausse, et chaque écriture
    refusée évinçait encore 64 clés : base vidée (`volatile-ttl`, 80 lots de 1 000 `SET` de
    1 Ko sous 48 Mo : ~400 clés restantes sur 4 passages sur 4, une seule passe de GC).
    Corrigé : l'admission n'évince que si les données vivantes estimées (`live_estimate`)
    dépassent ¾ de la limite (plancher : évincer rend souvent de la place réutilisable tout
    de suite — nœuds valart, grands objets —, une garde à la cible refusait 26 % des
    écritures du test des collections) ; tout refus appelle `pool::gc_press` (si ≥ 2 Mio
    sont à récupérer dans des blocs entamés : pause levée, passe suivante au seuil du repos,
    5 %). Même scénario : 17,4 à 18 K clés restantes, 11 à 13 passes de GC, comme `main`.

- **Connexions sous `maxmemory`** (2026-12-17) :
  - **minimum garanti** `RADIXOX_MAXMEMORY_MIN_CLIENTS` (256) : la limite des données
    retire `max(ouvertes, minimum) × 4 Kio` (mémoire noyau d'un socket hors tampons :
    19 Mo pour 5 000 connexions au repos, `memory.stat` du cgroup) plus le slot des
    connexions pas encore ouvertes (`Core::conn_reserve`). En dessous du minimum, un accept
    passe toujours, même serveur plein ; au-delà, sous pression (usage + coût > limite),
    `-OOM` et fermeture (`rejected_connections_oom`). Avant : 5 000 accepts passaient sur
    un serveur déjà en `-OOM`. Test `min_clients_are_always_accepted_then_oom`.
  - **ce qui reste hors de la borne** : les tampons noyau des sockets (bornés par socket,
    RUNTIME_ARCH §6.2 bis, ~1 Mio au plus par connexion) et la file d'accept du noyau
    (`listen` 128). `maxmemory` borne le RSS, pas le cgroup.
  - **budget d'entrée** : frames coupées de beaucoup de connexions bornées (RUNTIME_ARCH
    §6.2 bis) : 2 000 connexions à 60 Ko, RSS 166 → 51 Mo sous `maxmemory 48mb`.

### 10.6 `maxmemory` strict au niveau du cgroup (décision de l'utilisateur, 2026-12-17)

« Si `maxmemory` est posé, il est respecté **absolument** » : `memory.current` du cgroup du
serveur, pas seulement son RSS. Le registre (§10.4) couvre notre mémoire ; s'y ajoute,
**réservé avant**, le pire cas de ce que le noyau tient pour nous :

| poste | pire cas mesuré | réserve |
|---|---|---|
| socket accepté (`sock`, `file`, inode, slot fixe) | 19 Mo / 5 000 connexions au repos | 4 Kio |
| réception (`SO_RCVBUF` posé = v) | ≤ 2v (`ss -m` `r` ≤ `rb`) | 2v |
| envoi (`SO_SNDBUF` posé = v) | 2v + **47 Kio** quel que soit v (4 Kio à 256 Kio) : le noyau vérifie la place avant d'allouer un paquet, puis le remplit jusqu'à la taille GSO | 2v + 64 Kio |
| file d'accept (`listen`) | par place : socket + réception | `MAXMEM_BACKLOG` (16) × (4 Kio + 2v) |
| fixe (anneaux io_uring, tables de pages, binaire) | `memory.current` − registre : 1 à 2 Mo | 3 Mio |

- **Segments TCP bornés (2026-12-28)** : sous 64 Kio de `SO_SNDBUF`, `TCP_MAXSEG` = la moitié (`clamp_mss`).
  Un segment de la boucle locale fait 64 Kio : un petit tampon n'en contenait jamais un plein, le client
  retardait chaque accusé de 40 ms. Réponses de 1 Mo à 64 Mio : 2 → 1 700 Mio/s, sans mémoire en plus.
- **Connexions** : `Core::conn_reserve` = ouvertes × pire cas + place gardée
  (`Config::accept_room`) + file d'accept + fixe, retiré de la limite des données. Place
  gardée : sans éviction (`noeviction`), tout le minimum garanti (`min_clients` − ouvertes :
  rien ne libérerait la place à l'arrivée) ; **avec éviction (2026-12-17)**, seulement les
  connexions en attente plus une marge de `ACCEPT_SPARE` (8). Une connexion qui arrive sous
  le minimum et ne tient pas sous la limite stricte (sans la marge, `Core::strict_limit`)
  fait évincer une tranche tout de suite ; si la place est dans des blocs entamés, elle
  attend le GC (file de `ACCEPT_PENDING_MAX` = 16 connexions, réservées comme des places de
  la file d'accept ; reprise au réveil `MEM_WAIT_POLL`, `-OOM` après `ACCEPT_WAIT_MAX` = 1 s ;
  `accepted_after_wait` dans `INFO`). L'accept est alors **à un coup** (`Op::AcceptOne`) et
  s'arrête à 8 en attente : le multishot vidait toute la file du noyau avant que son
  annulation ne passe (24 connexions sur 39 refusées dans le test). Les suivantes attendent
  dans la file d'accept du noyau, déjà réservée. Le plafond du registre ne retire que ce que
  tiennent vraiment les connexions ouvertes (`conn_reserve_held`). Mesuré à 1 Gio
  (`allkeys-lru`, 60 clients, clés éparses) : réserve 86 → 10 Mio, limite des données 853 →
  928 Mio, 5,74 → 6,17 M clés, pic 950 Mio, 0 infraction. Test
  `min_clients_make_room_by_evicting` (39 connexions d'un coup sur un serveur plein).
  `min_clients` non posé : autant que
  10 % de `maxmemory` en couvre (1 à 256) ; posé : respecté, refus de démarrer s'il ne
  tient pas. Tampons noyau par défaut 64 Kio sous `maxmemory` (256 sans) : 324 Kio réservés
  par connexion, 14 garanties sous 48 Mo. **Fixés au démarrage** (posés sur le socket
  d'écoute) : `CONFIG SET maxmemory` sur un serveur lancé sans limite réserve leur pire
  cas à 256 Kio (refus s'il ne tient pas).
- **Pendant une save** (2026-12-17) : l'admission n'attend plus le GC et n'évince plus.
  Ce que tenait une clé évincée ou écrasée reste à l'image jusqu'à la fin de la save, et le
  GC n'évacue pas ce qu'elle épingle : l'attente finissait en `-OOM` après 200 ms
  (`scripts/same_limit.sh`, 1 Gio + 7 lecteurs lents + BGSAVE : SET p99.9 201 ms, débit
  49 à 72k ops/s). Maintenant `-OOM` tout de suite si l'écriture ne tient pas (p99.9
  1,2 ms) ; sans `save_reserve`, presque toutes les écritures de la save sont refusées.
- **Entrée** : suspension aux 2/3 du budget, fermeture au budget : l'entrée ne le dépasse
  plus (avant : fermeture à 1,5 ×).
- **Mesuré** (`memory.peak` de la scope systemd du serveur, `maxmemory 48mb`, tampons
  16 Kio) : 2 000 connexions sur un serveur plein 36 Mio ; 2 000 frames coupées 23 Mio ;
  flot de `SET` de 300 connexions 47,4 Mio.
- **Sortie (étape 2a, même jour)** : réserve de sortie par connexion tirée. Sous
  `maxmemory`, une connexion ne tire de commandes que si elle a réservé
  C = 2 × (plafond + plus grosse réponse recopiée + 512) dans le budget de sortie
  (`ConnOut::out_res`, `Core::out_reserved`) ; rendue quand rien n'attend ni n'est en vol.
  Plafond par client 64 Kio sous `maxmemory` (2 Mio sans) ; valeurs ≥ 16 Kio envoyées
  depuis l'arbre sans copie (`exec::big_reply`, 1 Mio sans `maxmemory`) : une valeur
  partagée est déjà au registre. C = 161 Kio, 29 connexions productrices sous 48 Mo.
  Une connexion qui attend sa réserve n'est pas du travail (`quiet`) : réveillée par le
  CQE d'un envoi. **Clients qui ne lisent pas** : ils gardaient toutes les réserves, plus
  personne n'était servi ; quand quelqu'un attend, ceux dont l'envoi n'a pas avancé
  depuis 500 ms sont fermés (`output_stalled_closed`, comme `maxmemory-clients`). Mesuré :
  400 clients qui demandent des `GET` de 100 Ko sans lire, 141 → 19 Mio ; la connexion
  d'administration servie. `INFO` : `output_reserved`, `output_reserve_unit`,
  `output_reserve_waits`.
- **Lectures de collections en flux (étape 2b, même jour ; supprimé le 2026-12-28 : pas atomique ;
  lecture d'un coup ou refus, DURABILITY_DESIGN §17.7)** : sous `maxmemory`, `HGETALL`,
  `HKEYS`, `HVALS`, `SMEMBERS`, `LRANGE` / `ZRANGE` (et variantes) au-delà de 256 éléments
  partent en flux (`RangeJob` en mode `stream`) : `*N` d'abord, puis des
  tranches de 16 éléments écrites dans `out` tant qu'il est sous le plafond (64 Kio) et que
  la connexion tient sa réserve ; sinon le job attend (`stream_wait`), relancé à la fin
  d'un envoi ou au relevé. Non atomique ; **ce qui disparaît entre deux tranches est
  complété par des nil** (choix utilisateur : le nombre annoncé est tenu, rien n'est
  refusé). Hash et Set reprennent sur (clé d'ordre, membre) comme HSCAN / SSCAN. Hors
  `maxmemory` : inchangé (réponse entière, plages géantes en `BigBuf`). Mesuré
  (10 clients qui lisent en même temps une collection de 100 000 éléments, 48 Mo) :
  `HGETALL` 97 → 41 Mio, `SMEMBERS` 132 → 42 Mio, `ZRANGE 0 -1` 146 → 28 Mio.
- **Sorties hors tirage (étape 2c, même jour)** : `KEYS` en flux sous `maxmemory`, supprimé lui aussi le
  2026-12-28 (une
  passe compte, la suivante émet `*N` puis les clés par tranches ; disparues → nil,
  apparues → pas émises ; avant, la réponse entière dans un `BigBuf` : 30 `KEYS *` sur
  400 000 clés = 118 Mio pour 48 Mo, après 36 Mio). Pub/Sub : limite dure d'un abonné
  ramenée de 32 Mo à un seizième du budget de sortie (au moins le plafond par client) ;
  les trames sont partagées, la mémoire réelle suit (60 abonnés qui ne lisent pas,
  1 000 messages de 16 Ko : 48,6 → 16,2 Mio). Réveil des bloqués : un élément par
  réponse, borné par la taille d'un élément.
- **Fichiers et mémoire libre résidente (étape 3, même jour)** : le cache de pages compte
  dans le cgroup ; AOF sous écritures : 210 Mio de pic pour 48 Mo (tmpfs exclu : là le
  cache *est* le stockage). Écritures de l'AOF et des saves en **`O_DIRECT`** (`direct.rs`,
  choix utilisateur ; sous `maxmemory` seulement au départ, toujours depuis le 2026-12-30,
  SAVE_DESIGN « Toujours en `O_DIRECT` ») : tampon aligné sur 4 Kio, précédé du
  début du dernier bloc (gardé, relu s'il manque), complété de zéros ; le journal est
  préalloué (zéros déjà tolérés), le fichier d'un BGSAVE est tronqué à sa fin logique
  avant son fsync (`ftruncate` lié). Tampons alignés comptés dans `used_memory` jusqu'au
  CQE (`file_write_buffers`). Lectures (dump, base et segments au démarrage, dump envoyé
  à un réplica) : `fadvise(DONTNEED)` au fil de la lecture. Une tentative précédente
  (`sync_file_range` + `fadvise` après chaque écriture bufferisée) est écartée. Ensuite,
  la mémoire libre encore résidente : `used_memory` soustrait le réutilisable (suites
  sales de `large`, pages vides du pool) mais il reste en RSS ; mesuré 51,6 Mo au registre
  pour 48 Mo (17 Mo de suites sales, surtout les tampons de l'AOF). Le registre a
  désormais un plafond (`pages::set_cap` = `maxmemory` − réserve des connexions, posé à
  chaque tour) : `large` rend ses suites sales avant de charger de la mémoire neuve
  au-delà, et la fin de tour rend pool et tas sans délai à 2 Mio du plafond. AOF
  `everysec` / `no` : 37 / 43 Mio pour 48. Les 11 scénarios du banc (connexions, frames
  coupées, clients qui ne lisent pas, flot, collections, Pub/Sub, KEYS, AOF) restent sous
  48 Mio.
- **Taille de `SO_*BUF` sous `maxmemory` (mesuré le même jour)** : `maxmemory 256mb`,
  `allkeys-random`, boucle locale, 5 s par point, deux tours alternés, débit compté
  côté serveur (machine chargée par un autre processus : ordres de grandeur).

  | `SO_*BUF` | 100 o p32 1:10 | 100 o p1 1:10 | 100 Ko p8 1:1 | `min_clients` | données |
  |---|---|---|---|---|---|
  | 16 Kio | 2,26–2,29 M | 204–207 k | 2–3 k | 198 | 175 Mo |
  | 32 Kio | 2,18–2,29 M | 202–205 k | 5–7 k | 133 | 175 Mo |
  | 64 Kio | 2,27–2,33 M | 205–206 k | 40–42 k | 80 | 174 Mo |
  | 128 Kio | 2,24–2,28 M | 204–209 k | 37–48 k | 45 | 172 Mo |
  | 256 Kio | 2,27–2,33 M | 182–208 k | 46–47 k | 23 | 169 Mo |

  64 Kio est le coude : en dessous, les grosses valeurs s'effondrent (moins d'un segment
  de 64 Kio en vol sur la boucle locale), au-dessus +10 % au plus sur 100 Ko contre 2 à
  3,5 fois moins de connexions garanties. Mais la réserve pire cas pèse sous une petite
  limite : bench d'éviction du README (48 Mo, 60 clients), 59 k clés à 64 Kio (RSS 23 Mo,
  19 Mo réservés jamais utilisés) contre 142 k à 16 Kio. Défaut retenu : `maxmemory / 4096`
  entre 16 et 256 Kio (48 Mo → 16, 256 Mo → 64, 1 Go → 256), décidé une fois au
  démarrage. Plafond ramené à 64 Kio le 2026-12-17 : à 1 Gio, la réserve des connexions
  passe de 112 à 86 Mio seulement, car la règle « 10 % aux clients garantis » en garantit
  alors 256 au lieu de ~90 ; débit inchangé sauf grosses valeurs (−10 % sur 100 Ko). Le dimensionnement dynamique (surplus prêté aux sockets, réduit sous pression
  avec `SO_MEMINFO`) a été étudié puis écarté : gain limité aux petites limites avec
  beaucoup de connexions, complexité forte, surtout avec les threads I/O.
- **Étape 4, admission sur le registre brut (2026-12-17)** : zéro infraction au plafond
  du registre sur tous les scénarios, garantie et non plus marge.
  - *Admission* : `registre + admis + coût ≤ limite + suites sales + pages vides de la
    réserve du GC`. Le reste du réutilisable (trous du pool, emplacements libres des
    slabs) est résident : compté comme utilisé. Avant, l'admission le comptait libre ;
    une croissance du slab des nœuds ou du grand allocateur dépassait alors le plafond
    (`large.rs:462`, 255 k charges en trop au remplissage pipeliné à 64 Mo).
  - *Pool par blocs* : sous `maxmemory`, plus de THP sur ses données (`no_huge_pages`).
    Un `MADV_DONTNEED` de 64 Kio dans une page huge la coupe en différé et le noyau garde
    les 2 Mio, comptés au cgroup, jusqu'à son shrinker : mesuré 20 Mo au-delà de 64.
    Une page neuve ou rendue se compte bloc par bloc (`PageState::gone`). Les blocs
    libres se rendent un par un à la demande (`pool::release_for`), depuis l'admission ou
    la fin de tour au-delà du plafond, et sont recomptés quand `take_block` les reprend.
  - *Grain* : la limite des données retire aussi une tranche de slab (2 Mio) et un bloc
    (`STRICT_GRAIN`), le plus gros que charge d'un coup une écriture admise, et la réserve
    du GC (au moins 4 Mio).
  - *Attente du GC* : si la place manquante tient dans des trous qu'une passe rendra
    (`gc_can_recover` : au moins 2 Mio, ou passe en cours), l'écriture attend, parquée
    comme un écrivain AOF : réveil toutes les 1 ms, `-OOM` après 200 ms. Elle n'évince
    plus (les trous ne rendraient rien tout de suite) et n'est plus refusée : au
    remplissage pipeliné à 64 Mo, 685 k `-OOM` → 16 k. Le plancher d'éviction à
    l'admission (¾ de la limite) n'a plus ce rôle : ¼, simple garde-fou.
  - *Estimation des vivants* : sous `maxmemory`, ne déduit que ce qui peut être rendu
    (suites sales, blocs et pages libres du pool) et les trous qu'une passe rendra. En
    dessous de ce seuil, les trous comptent : sinon l'éviction s'arrête plus bas que ce
    qu'exige l'admission, et une écriture seule reçoit `-OOM` à la cible.
  - *Budgets d'E/S* : 1/32 de `maxmemory` chacun, entre 2 et 64 Mio (avant : 1/10). Ils
    sont retirés de la place des données même vides : à 64 Mo, 13 Mo perdus → 4. Cible
    de l'éviction de fond : limite − 2 % (avant 5 %).
  - Prix de la garantie, visible à petite limite : chaque structure touchée prend une
    tranche de 2 Mio. Avec AOF, réplica et trois types sous 48 Mo, rien ne restait aux
    données (le test est passé à 64 Mo).
- **Reste** : `MGET`, `HMGET`, `Z*` / `S*` multi-clés sans `STORE`, `SRANDMEMBER` /
  `HRANDFIELD` avec compte (réponses d'une seule commande, non bornées) ; les sorties écrites hors tirage (Pub/Sub, service des bloqués,
  jobs).

### 10.7 Éviction par blocs : le GC évinceur (conception, 2026-12-17, à valider)

**Problème** (mesuré le 2026-12-17, 64 Mio pleins, `allkeys-random`, 400 k SET de 200 o
d'un coup : ~0,5 % de `-OOM`, ~60 sur 9 000 en régime établi). L'admission est stricte
sur le registre (pages chargées, §10.6). L'éviction choisit des clés dans l'arbre sans
regarder où sont leurs octets : elle laisse des trous épars (~1,5 % par bloc) qui ne font
pas descendre le registre. Le GC ne les reprend qu'au-delà de 2 Mio de trous, à grands
frais (98 % du bloc recopié pour en rendre 2 %). Il ne tourne donc pas sous pression
d'éviction (`gc_passes:0`), et une écriture tombe de temps en temps sur un registre un
grain au-dessus de la limite. La save n'y est pour rien. Les essais (donneurs, passe
pressée dès 64 Kio, admission au grain) sont sur la branche locale `donors-wip`, avec des
résultats erratiques : abandonnés.

**Principe** (utilisateur) : sous `maxmemory`, on ne choisit plus des clés mais **des
blocs à libérer**, puis le GC vide ces blocs en **évinçant les valeurs froides** et en
**déplaçant les chaudes**. Chaque éviction rend des blocs entiers : le registre descend
vraiment, sans trous à recompacter. C'est le principe des caches à segments (Segcache).

**Deux réserves**, pages déjà chargées, sous `maxmemory` seulement :
- *réserve de déplacement* : la réserve actuelle du GC (`R`, §16.6). Les valeurs chaudes
  qu'on garde y vont ;
- *réserve prête* : des blocs vides, allouables tout de suite par les écritures, comptés
  comme réutilisables par l'admission (une écriture qui y tombe ne charge rien).

**Déclenchement** : dès que les écritures entament la réserve prête (son premier bloc
touché), une passe démarre. Elle désigne les blocs à tuer : ceux qui ont le moins de
vivants d'abord (même gain de 64 Kio par bloc rendu, moins de clés perdues ou déplacées).

**Combien de blocs par passe** (proposition) : une passe parcourt tout l'arbre, quelques ms
à 64 Mio, ~0,2–0,3 s à 15 M de clés. « 1 à 3 blocs » ne suit qu'une petite base. Il faut
désigner de quoi recharger la réserve prête **plus** ce que les écritures consommeront
pendant la passe : débit d'allocation mesuré × durée de la dernière passe. Exemple : à
15 M de clés, 100 k SET/s de 200 o, 20 Mo/s × 0,25 s = 5 Mo, ~80 blocs.

**La passe, par lots** (utilisateur) : le parcours ne peut pas tout retenir. Il collecte
les éléments trouvés dans les blocs désignés par lots de `EVICT_BATCH` (128, dans la
fourchette 100–200 de l'utilisateur), décide pour le lot qui est supprimé et qui est
déplacé, applique, puis avance. Contraintes du code actuel (`oxidart/src/gc.rs`) :
- le visiteur du GC reçoit `&mut SharedByte` sans la clé, et n'a pas le droit de toucher la
  structure de l'arbre (§16.6 : pas de barrière de save). Un lot garde donc, par élément,
  `(nœud, radix ou valeur propre, pointeur de la valeur, taille, chaleur)` ;
- **le lot est tranché dans la même tranche** (rien n'est tenu d'une tranche à l'autre :
  les écritures modifient l'arbre entre deux) ;
- chaque éviction revalide son élément (nœud occupé, même pointeur de valeur, comme
  `evict_for_reuse`), reconstruit la clé (`key_to_node`), l'envoie au journal comme `DEL`
  (AOF, réplicas) et retire l'entrée par le chemin normal (`node_mut`, barrière de save).
  Une fusion de nœuds peut déplacer une entrée vers un slot déjà parcouru : son bloc reste
  marqué et n'est pas rendu à cette passe, sans erreur (repris à la suivante).

**Décision dans un lot** (proposition) : la réserve de déplacement doit pouvoir absorber ce
qu'on garde. Si `L` = vivants des blocs désignés et `R` = réserve de déplacement, il faut
évincer au moins `L − R` sur la passe ; par lot, la part minimale à évincer est
`max(0, 1 − R / L)`, les plus froides d'abord.
- `*-random` : tout le lot est évincé ;
- `*-lru` / `*-lfu` : les froides selon la politique (`Heat::cold`) sont évincées, puis
  d'autres, les plus froides du lot, jusqu'à la part minimale ; le reste est déplacé.
  Approximation acceptée par l'utilisateur : les plus froides **des blocs choisis**, plus
  les plus froides de toute la base (même compromis que Segcache) ;
- `volatile-*` : seules les clés à TTL s'évincent (`volatile-ttl` : échéance la plus
  proche d'abord) ; le reste est déplacé.

**Jamais évincé, toujours déplacé** : chemins de clés (`CompactPath`, une seule sert à
toutes les clés en dessous), pages de nœuds, morceaux de conteneurs (Hash, Set, ZSet,
List, valart), espaces internes (racines réservées), valeurs tenues par une save (`rc > 1`)
et nœuds non réglés par son parcours (`save_settled`). En v1, un conteneur entier n'est
pas évincé par ce chemin. Un bloc rempli surtout de ces objets coûte cher à tuer : la
désignation devra le savoir, au moins en le comptant à la passe précédente.

**Admission** : la réserve prête compte comme réutilisable. Une écriture qui ne tient pas
attend la fin de la passe (≤ `MEM_WAIT_MAX`) et ne déclenche plus d'éviction par clés.
`-OOM` seulement si les écritures vont plus vite que les passes. Les tranches du GC sont
enchaînées tant que des écritures attendent (essai `donors-wip` : une passe à une tranche
par tour durait 126 à 546 ms).

**Ce qui disparaît** sous `maxmemory` avec une politique d'éviction : l'éviction par clés à
l'admission (`evict_round`) et l'évicteur de fond par clés, remplacés par les passes. Le
GC ordinaire (trous de DEL, d'expirations, d'écrasements) reste tel quel.

**Questions ouvertes** :
1. taille de la réserve prête : la RAM prime sur le débit, donc petite (quelques blocs),
   ajustée au débit d'écriture, plafonnée à une fraction de la limite ;
2. l'expiration des TTL : elle aussi laisse des trous, à faire passer par le même chemin
   plus tard ;
3. le coût du parcours entier à grande échelle : une passe qui rend beaucoup de blocs d'un
   coup l'amortit, au prix d'une réserve prête plus grande.

**Décisions de l'utilisateur (2026-12-18)** :
- **Réserve prête : ~256 Kio** (4 blocs de 64 Kio) au départ, à ajuster par la mesure. Son
  rôle : laisser les écritures attendre (et la save prendre ses tampons, SAVE_DESIGN
  « Décisions 2026-12-18 ») pendant qu'une passe tourne.
- **Désigner plus de blocs que nécessaire** : un bloc désigné n'est pas un bloc rendu net.
  Les objets jamais évincés (pages de nœuds, chemins, conteneurs, valeurs tenues par la
  save) et les valeurs chaudes gardées sont déplacés et consomment la réserve de
  déplacement : sur 10 blocs désignés en LRU/LFU, peut-être 3 rendus nets. Proposition :
  la passe mesure son **rendement** (blocs rendus nets / blocs désignés, moyenne glissante
  des passes précédentes) et désigne `cible / rendement` blocs ; un bloc chargé surtout
  d'objets non évinçables (compté à la passe précédente) passe en dernier.
- La réserve de déplacement n'est plus prêtée à la save : le GC peut toujours faire sa
  passe.

**Suite des discussions (2026-12-18, en attente : l'utilisateur y reviendra)** :

*Désignation et arbitrage (décidé)* : on désigne d'abord les blocs **avec le moins de
résidents** ; dans un bloc désigné, chaque valeur est **déplacée ou évincée selon son score**
LRU/LFU ; en `allkeys-random`, toutes les clés du bloc sont évincées. Rendement de départ
proposé 0,3 (exemple de l'utilisateur : 10 blocs désignés → ~3 rendus), puis moyenne
glissante.

*Unité d'éviction* : la **clé** (un `DEL` propagé à l'AOF et aux réplicas), jamais une
`SharedByte` seule (un membre de ZSet ou un champ de Hash retiré seul corromprait les
données). Le bloc est l'unité de mémoire rendue, la clé l'unité de suppression.

*Contrat v1 proposé par l'utilisateur (à confirmer)* : **seules les clés chaîne sont
évincées.**
- Petites chaînes (≤ 16 Kio, pool) : par blocs, curseur `VALUE`, et **`VALUE_TTL`** pour les
  clés à TTL (idée de l'utilisateur : les valeurs à TTL dans leurs propres blocs, par
  construction). Sous `volatile-*`, seuls les blocs `VALUE_TTL` sont désignés ; l'expiration
  ordinaire troue `VALUE_TTL` et plus `VALUE` (répond en partie à la question 2 ci-dessus).
- Grandes chaînes (> 16 Kio, `large.rs`, hors pool) : jamais dans un bloc ; échantillonnage
  par clés (l'évicteur actuel restreint à elles, filtré sur le TTL sous `volatile-*`). Sans
  ça, une base de valeurs de 100 Kio n'est pas évinçable. Les évincer rend tout de suite.
- Conteneurs et entiers : **jamais évincés**. Plus de chaîne à évincer → `-OOM` (écart avec
  Redis, à documenter : README, `INFO`). Une écriture sur un conteneur prend sa place en
  évinçant des chaînes.
- Les structures suivent **par ruissellement** : une clé évincée libère nœud et chemin
  (trous des blocs de structures), réutilisés par les nouvelles clés, compactés par le GC
  ordinaire. À mesurer : les nouvelles clés ne tombent pas toujours dans les mêmes classes
  de pages. L'admission distingue les trous de structures (pour les nœuds) de ceux des
  valeurs.
- Un TTL changé après coup (`EXPIRE`, `PERSIST`, `KEEPTTL`) n'entraîne pas de recopie : le
  GC reclasse la valeur dans le bon curseur quand il la déplace, d'après le TTL du nœud.
- Le TTL doit être connu avant d'allouer la valeur : `SET k v EX 10` donne l'option après
  la valeur ; le parseur lit les options avant d'allouer (commande entière dans le tampon).
- v2 : **tranches d'échéance** (Segcache), un curseur par tranche (ex. < 1 min, < 10 min,
  < 1 h, au-delà) : un bloc dont la dernière échéance est passée est mort entier, sans
  recopie (les clés restent à retirer de l'arbre). 4 tranches × 2 curseurs × 64 Kio =
  512 Kio fixes : pour plus tard.

*Variante écartée si le contrat v1 tient* : arbitrer entre types par une **température de
coupure commune** `h` sortie par la passe (chaînes par blocs, conteneurs et entiers par
échantillonnage sous `h`, `random` au prorata des octets). Trouvé en passant : seules les
chaînes ont un compteur de chaleur (`value::heat_raw`) ; `Heat::cold` tient conteneurs et
entiers pour toujours froids (un ZSet très lu est évincé avant une chaîne jamais lue). À
corriger si on évince un jour autre chose que des chaînes (1 octet dans l'en-tête des
conteneurs).

*État du code sur la séparation des blocs* (`radixox-lib/src/pool.rs`) : un bloc n'appartient
qu'à un curseur. Déjà à part : `STRUCT` (+ survivants : pages de nœuds `packed`/`small`/
`space`, débordements valart, petits ZSet), nurseries 16–128 o (`class_alloc`, pages de
nœuds), `HANDLED` (+ survivants : objets à poignée des ZSet), grands objets hors pool.
**`MAIN` mélange** valeurs chaîne, chemins (`CompactPath` passe par `short_alloc`), membres
de conteneurs valart, temporaires (arguments parsés, réponses) ; `SURVIVOR` remélange tout.
À faire : curseur choisi **au parsing** selon la commande (la valeur de SET est allouée à
`cmd.rs:601`, avant l'exécution) : `VALUE` / `VALUE_TTL` pour les valeurs, `PATH` pour les
chemins, `MEMBER` pour les membres, pool court pour les temporaires (« pool court des
temporaires », §5, jamais fait). Zéro copie de plus ; coût : un bloc ouvert de 64 Kio par
curseur et par curseur de survivants. Écartée : recopie dans `VALUE` à l'insertion
(`donors-wip`, une copie par SET).

*Ordre proposé* (sur main, un commit par étape verte) :
1. chronologie de référence (ci-dessous) à 64 Mio pleins, `main` ;
2. curseurs `VALUE` / `VALUE_TTL` au parsing, rien d'autre ; mesurer que ça ne coûte ni débit
   ni RAM ;
3. GC évinceur sur ces blocs seulement ; grandes chaînes par clés ;
4. admission : attente de la passe, retrait de l'éviction par clés des petites chaînes ;
5. cas de la save (nœuds non sauvés déplacés, compactage des nœuds permis, SAVE_DESIGN
   « Décisions 2026-12-18 ») ;
6. ensuite : `PATH`, `MEMBER`, temporaires, tranches d'échéance, thread de fusion de la save.
Critère des étapes 1–4 : 0 `-OOM` et 0 infraction à 64 Mio pleins avec des chaînes.

*Propositions sans réponse* : alterner une tranche de GC et une tranche de commandes pendant
qu'une écriture attend (les lectures continuent) au lieu d'enchaîner les tranches jusqu'à
`MEM_WAIT_MAX` ; plafond de désignation par passe (éviter la sur-éviction de `donors-wip`) ;
coût du parcours entier (~0,25 s à 15 M de clés) accepté et amorti en désignant plus de
blocs par passe sur les grandes bases, à mesurer à 1 M de clés.

*Positionnement* (de mémoire, non vérifié) : Redis/Valkey ne bornent pas le processus
(compteur de l'allocateur, fork et tampons hors compte) ; memcached a des classes de slabs
et un rééquilibrage, sans persistance ni structures riches ; Segcache fait l'éviction par
segments et par TTL, cache pur ; Dragonfly a une save sans fork, `maxmemory` approximatif ;
Garnet déborde sur disque au lieu d'évincer. Aucun ne réunit borne stricte au cgroup,
éviction par blocs, save exacte à T0 sans fork ni COW et conteneurs Redis.

**Mesure d'abord** : avant le code, une chronologie sur le scénario à 64 Mio (registre,
limite, trous, réserves, évictions, passes, toutes les 50 ms) pour comparer `main` et le
GC évinceur sur les mêmes courbes.

**Fait le 2026-12-20 (première version ; plus le défaut depuis le 2026-12-21, remplacée par
le réemploi sans découpe du §10.8, `RADIXOX_BLOCK_EVICT=1` pour la retrouver).** L'utilisateur a voulu voir d'abord si l'éviction par blocs
suffisait, ou s'il fallait aussi un GC anticipé. Les curseurs `VALUE` / `VALUE_TTL` (étape 2)
ne sont pas faits : les blocs désignés sont ceux des curseurs `MAIN` et `SURVIVOR`, qui
mélangent valeurs, chemins et membres. Seules les chaînes du pool y sont évincées, le reste
est déplacé.
- **Pool** : `values`, un bit par bloc de valeurs ; `born`, le rang d'ouverture du bloc ;
  `Mark::Evict(n)` désigne au plus `n` blocs de valeurs fermés, par tranche de vivants
  (8 tranches), puis **les plus anciens d'abord** (Segcache). L'ordre par vivants seuls
  redésignait tout de suite un bloc de survivants plein de valeurs chaudes épargnées : en
  LRU, 412 clés chaudes sur 1 000 survivaient (`lru_keeps_hot_keys`). Les vivants
  déplacés sont estimés à `EVICT_KEEP` (½) pour rester dans le budget du GC. Une passe
  d'éviction ne suspend pas le GC, même si elle rend peu.
- **Passe** (`GcPass::new_evict`, `OxidArt::gc_visit_evict`) : dans chaque nœud, les
  chaînes des blocs marqués que la politique désigne (`Heat::cold`, TTL seulement sous
  `volatile-*`) passent par `evict_entries` : `DEL` au journal, barrière de save,
  normalisation. Le reste du nœud est ensuite déplacé ; valart, listes et ZSet sont déplacés
  comme d'habitude. Une passe s'arrête d'évincer quand elle atteint son budget d'octets
  (valeur + 64 o par clé) : sans ça, un rendement sous-estimé vidait la base. Au-delà
  du budget de recopie (réserve du GC), elle évince aussi les chaudes. Pendant une save,
  seulement les nœuds réglés et les valeurs que la save ne tient pas.
- **Dimensionnement et avance** : on désigne (déficit sous la cible + réserve prête de
  256 Kio + avance) / rendement (moyenne glissante, départ 0,3). **L'avance est
  nécessaire** : une passe parcourt tout l'arbre (15 à 35 ms à 1 M de clés), et les
  écritures consomment pendant ce temps à peu près ce qu'elle rend ; sans avance, chaque
  écrivain attend la fin d'une passe. Avance = débit d'allocation des écritures
  (`pool::written_bytes`, sans les recopies du GC, relevé toutes les 100 ms) × durée d'une
  passe × 2, au plus 1/32 de la limite (à 1/8, sur-éviction de 25 % sous écritures). La
  passe démarre d'autant sous la cible. Un débit estimé par « blocs rendus / intervalle
  entre deux passes » mesurait la vitesse de l'éviction elle-même (4,4 Go/s sans aucune
  écriture) : abandonné.
- **Admission** : une écriture qui ne tient pas attend une passe (au plus `MEM_WAIT_MAX`)
  au lieu d'évincer des clés. C'est aussi le cas quand elle attend des trous que le GC
  ordinaire rendrait : ce GC n'est lancé que toutes les 100 ms et sa place est prise par
  les passes d'éviction (p99.9 bloqué à ~90 ms avant ce correctif).
- **Repli par clés** (`evict_round`) : `volatile-ttl` (l'échéance la plus proche d'abord,
  les blocs ne sont pas triés par échéance) ; une passe qui n'a rien pu marquer ou rien
  évincé (conteneurs, grandes chaînes, pas de TTL sous `volatile-*`) jusqu'au `Timer::Gc`
  suivant (100 ms) ; compactage des nœuds en cours ; accept (`min_clients`).
- `INFO` : `block_evict`, `evict_passes`, `evict_blocks_marked`, `evict_blocks_freed`,
  `evict_yield`, `evict_rate_bytes`, `evict_pass_us`, `evict_lead_bytes`.

**Mesuré** (`scripts/stress_evict.sh` : `allkeys-lru`, 1:1 SET:GET de 100 o, Zipf 0,99
sur 4 × la capacité, 40 clients en pipeline 32, 12 s ; sans `maxmemory` : 3,7 M ops/s,
p99 0,57 ms) :

| Mio | save | ops/s avant → après | p99 (ms) | p99.9 (ms) | `-OOM` | infractions |
|---|---|---|---|---|---|---|
| 64 | non | 204 k → 2,24 M | 95,7 → 6,6 | 96,8 → 7,7 | 4 541 → 0 | 0 |
| 64 | oui | 183 k → 1,82 M | 97,3 → 7,5 | 98,3 → 25 | 4 121 → 0 | 0 |
| 128 | non | 83 k → 1,97 M | 102 → 15,5 | 401 → 18,8 | 2 359 → 0 | 0 |
| 128 | oui | 107 k → 1,44 M | 99 → 17 | 204 → 79 | 2 454 → 0 | 0 |

Rendement mesuré 0,7 à 1 (désignés ≈ rendus) : dans les blocs les moins vivants, presque
tout est évinçable. Avant, l'éviction par clés laissait des trous que seul le GC rendait
(passe de 4 ms toutes les 100 ms) : les écrivains attendaient. Il reste des attentes de
l'ordre de la ms (p99), le temps d'un parcours entier de l'arbre par passe.

**Pics de latence : mesures et essais du 2026-12-20 (soir).** `INFO` gagne `mem_waits`,
`mem_wait_us_total`, `mem_wait_us_max` (écritures qui ont attendu la place) et `gc_cpu_us`.
Charge de référence ci-dessus, plus des tailles mélangées (95 % de 8 o à 1 Kio, 5 % de 1 à
16 Kio).
- **Plafond du banc en tailles mélangées** : sans `maxmemory`, 0,96 M ops/s, p99 4,8 ms,
  p99.9 7,8 ms. À 128 Mio on y est (0,88 M, p99.9 11 ms). À 64 Mio, le débit est le même,
  mais la queue est à ~95 ms : quelques écritures attendent ~100 ms
  (`mem_wait_us_max`).
- **Le GC n'est pas limité par le CPU.** Des mini-tranches de 20 µs intercalées entre les
  fenêtres, avec une part visée de 0 %, 35 % ou 70 %, ne changent rien : le GC prend ~2,8 s
  sur 8 s dans les trois cas. Essai retiré.
- **Tailles mélangées : le manque vient des trous, pas des vivants.** Trace au moment de
  l'attente : registre 51 Mio pour une limite de 46,7, dont 13 à 15 Mio de trous dans les
  blocs, ~30 Mio vivants. En 1:1 Zipf, chaque `SET` écrase une clé chaude avec une
  nouvelle taille et laisse un trou de l'ancienne. Le compactage marche (passe de ~100
  blocs : ~4 Mo recopiés, ~6,4 Mio rendus, 2 ms), mais c'est le coût d'un allocateur bump
  sous écrasements : chaque octet de trou se paye en recopie des vivants voisins.
- **Un contrôleur unique sur la marge de l'admission** (limite − utilisé, trous compris),
  qui choisit compactage ou éviction, améliore les valeurs de 100 o (p99 7 → 4 ms), mais
  casse `lru_keeps_hot_keys` (318 à 709 clés chaudes sur 1 000). Les passes d'éviction
  tournent presque sans arrêt (elles évincent pour des trous et des structures qu'aucune
  éviction ne rend), et chaque valeur est revue avant d'avoir pu être relue : le CLOCK
  suppose qu'une valeur n'est revue qu'après un tour de la mémoire. Les variantes
  (compactage sur la marge, éviction sur les vivants ; éviction du manque sous la cible)
  cassent soit le LRU, soit les tailles mélangées (20 k ops/s, p99 3 s). Retiré.
- Aussi essayés puis retirés, sans effet mesuré : priorité aux écrivains qui attendent (pas
  de famine des grosses écritures), part déplacée mesurée au lieu de ½, plafond de recopie
  au lieu du mode forcé.
- **Gardé** : le recalcul de `out_over` (budget de sortie dépassé) au plus toutes les 1 ms
  tant qu'il est levé. Avant, il ne l'était qu'au relevé de 100 ms, et les connexions avec
  une réponse en attente restaient arrêtées jusque-là. Le test « bloc marqué ? » se fait
  sur l'adresse seule (`SharedByte::gc_addr`), sans lire l'en-tête.

**À décider** : la queue des tailles mélangées sous une petite limite vient des trous des
écrasements. Trois pistes, toutes des changements d'architecture :
1. réécrire sur place (un `SET` dont la valeur tient dans l'emplacement de l'ancienne,
   `rc == 1`), ce qui supprime le trou à la source ;
2. des classes de taille réutilisées pour les valeurs moyennes (fenêtre Best-Fit), comme
   jemalloc ;
3. une marge de trous assumée (cible plus basse quand les écrasements sont nombreux) : de
   la RAM contre de la latence.

Pour le LRU sous éviction par blocs : la survie d'une valeur chaude dépend du délai entre
deux visites. Il faudrait une notion de temps (époque de passe dans l'octet de chaleur)
plutôt que « lue depuis la dernière visite ».

**Reste** : curseurs `VALUE` / `VALUE_TTL` au parsing (étape 2) ; le parcours entier par
passe (désigner plus de blocs par passe sur les grandes bases, à mesurer à 15 M de clés) ;
tranches d'échéance pour `volatile-ttl` ; passes enchaînées tant que des écrivains
attendent (proposition sans réponse ci-dessus) ; mesurer avec des valeurs de 1 Ko et à
1 Gio.

### 10.8 Réemploi des emplacements, sans découpe (fait le 2026-12-21)

**Le problème : un effet de cliquet sous churn.** Avec des tailles variables, un écrasement
tombe rarement dans la même taille. Un emplacement libéré ne pouvait resservir qu'à une
valeur plus petite ; la découpe laissait un reste (~66 o dans le banc mélangé, tailles
espacées de 67 o) que personne ne demande ; rien ne faisait regrandir un emplacement. Les
emplacements rapetissaient donc sans fin, les trous grossissaient, et seul le GC les
reprenait en recopiant les voisins (~1 Go recopié par run de 8 s). L'éviction par blocs
(§10.7) ne faisait que déplacer ce coût : passes de 55 ms enchaînées, p99.9 de 20 ms.

**Mécanisme** (`radixox-lib/src/pool.rs`, `shared_byte.rs`) :
- **Table de réemploi** : les emplacements libérés d'un bloc fermé, tenu et non marqué y
  sont rangés par classe TLSF : exacte par 2 o sous 64 o, puis 8 sous-classes par
  puissance de 2 (12,5 %) ; 120 classes, masque `u128` des classes non vides. Entrée de
  16 o (décalage, granules, génération du bloc) ; anneau par classe. La table est rangée
  **par classe** (`c × 2²⁰ + i`, 16 Mio virtuels par classe), chaque classe comptée au
  registre page par page jusqu'à sa propre profondeur : une classe chargée ne fait pas
  payer les 119 autres (rangée par profondeur jusqu'au 2026-12-21 : ~1,9 Ko par niveau,
  31 Mio à 16 384 entrées). Plafond par classe : 4 096 entrées sans `maxmemory` ; avec,
  `min(maxmemory/64 ÷ taille de la classe, maxmemory/256 ÷ 16 o)`, entre 4 096 et 2²⁰
  (`pool::set_recycle_budget`, appelé au démarrage et par `CONFIG SET maxmemory`).
  `RADIXOX_RECYCLE_CAP` impose un plafond fixe (0 coupe le réemploi).
- **Validation paresseuse** : `block_gen` (un `u32` par bloc) avance à chaque rendu de bloc ;
  une entrée dont le bloc a changé de génération ou est marqué par le GC est jetée
  (balayage au relevé, au `Timer::Gc` et au début d'une passe).
- **Une valeur prend un emplacement entier**, sans découpe, dans sa classe ou au plus
  `KEEP_CLASS_SPAN = 2` classes au-dessus (`Pool::alloc_value`), sinon le bump. Les
  allocations qui ne savent pas noter leur emplacement (chemins de clé…) gardent la
  découpe (`alloc_short`), le reste retournant à la table.
- **La taille de l'emplacement voyage avec la valeur, sans octet de plus** : si
  l'emplacement est plus grand que `slot(len)`, le mot de longueur vaut `CLASSED (0x4000) |
  len` et la taille de l'emplacement (`u16`) suit les données, dans la marge (≥ 2 o).
  Longueur 0 jamais marquée (le mot `0x4000` seul est la longueur nue 16 Kio). À la
  libération, l'emplacement **retourne entier dans sa classe d'origine** : jamais
  rétrogradé, au pire occupé un temps par une valeur un peu plus petite. Le GC recopie à
  la taille exacte et efface la marque.
- **Écrasement sur place** (`overwrite_from`) : gardé si la nouvelle taille tient dans
  l'emplacement à moins de 2 classes (une valeur peut regrandir jusqu'à sa capacité) ;
  sinon nouvel objet et retour de l'emplacement entier. Sans cette borne, une valeur de
  16 Kio réécrite en 8 o gardait 16 Kio (560 000 clés au lieu de 946 000).
- **Admission `maxmemory`** : les octets de la table comptent comme réutilisables, **jusqu'à
  un crédit borné et retiré de la limite des données** (voir « Garantie stricte » plus bas) ;
  l'emplacement déjà alloué de la valeur d'un `SET` (au découpage) est déduit du coût
  (plancher 128 o) ; si l'écriture ne tient pas, éviction par clés à l'admission (au
  hasard de la politique, au plus 32 tranches de 32 clés) avant d'attendre, et une passe du
  GC est lancée tout de suite si des écritures attendent.

**Mesures** (1 Gio, 95 % de 8 à 1 013 o et 5 % de 1,1 à 16 Kio, Zipf 0,99, GET:SET 1:1,
40 connexions, pipeline 32, 8 s) :

| | ops/s | p99 | p99.9 | p99.99 | Clés | Succès GET | RSS |
|---|---|---|---|---|---|---|---|
| Éviction par blocs (§10.7) | 0,96 M | 9,6 ms | 20 ms | – | 753 000 | – | – |
| Table avec découpe | 1,48 M | 2,4 ms | 3,4 ms | 4,5 ms | 671 000 | 79,2 % | 990 Mo |
| **Sans découpe (défaut)** | **1,55 M** | **2,2 ms** | **3,0 ms** | **3,9 ms** | **946 000** | **80,9 %** | 945 Mo |
| Valkey 9.2.1, 850 Mio | 1,28 M | 3,4 ms | 5,3 ms | 7 ms | 873 000 | 80,9 % | 934 Mo |

Sans découpe, l'écart tenu/vivant tombe de 113 à 12 Mo et les emplacements jetés (classe
pleine) de 3,4 M à quelques centaines. **Sans `maxmemory`**, même charge sur ~1 Go
vivant : sans réemploi, pool tenu 1,98 Go et RSS 3,6 Go ; avec, 1,05 Go et 1,2 Go, et
1,94 M ops/s, p99.9 1,3 ms (contre 1,88 M, 2,1 ms). Le réemploi sert donc partout.

**Essayé et écarté** (mêmes conditions) : éviction exacte par « dette » de classe (les
tailles que le bump a dû servir ; 77,6 % de succès, p99.99 8,7 ms) ; deux passes qui
n'évincent que pour des classes vides puis non pleines (biais vers les grosses valeurs) ;
restes jetés au lieu de rangés (422 000 clés) ; table comptée vivante pour que le GC ne
voie pas ses emplacements (sans effet) ; plafond de 256 entrées par classe (784 000 clés).
À nombre de clés égal, le taux de succès est celui de Valkey : l'algorithme d'éviction
n'était pas en cause, seulement la densité.

**Une seule taille de valeur (2026-12-21, soir).** `scripts/evict_scale.sh` (valeurs de
100 o, Zipf 1:4 sans pipeline) gardait 837 000 clés à 512 Mio contre 2,96 M avant ce
mécanisme : pool à 64 Mo vivants sur 212 tenus, attentes du GC jusqu'à 1,9 s. Compteurs par
chemin d'éviction : tout venait des tours de l'admission, et presque entièrement d'écritures
qui épuisaient leurs 8 tours (256 clés) sans tenir. Trois causes, corrigées dans
`window.rs` :

- **Le nœud d'une nouvelle clé n'était jamais couvert.** L'éviction rend le nœud de la clé
  évincée au HiSlab (qui redonne le slot libre le plus bas, sans page de plus), mais
  l'admission ne comptait que la table : chaque nouvelle clé creusait un déficit d'un nœud.
  Désormais la part « nœud » du coût (`NODE_COVER`, 128 o) est couverte par les slots libres
  (`OxidArt::node_free_bytes`, O(1)), relus après chaque tranche.
- **Des tranches qui n'aidaient pas.** Une fois la table pleine pour la classe (4 096
  entrées), ce qu'une tranche rend devient des trous non comptés : la suivante n'aide pas
  davantage. Après `EVICT_STALL_ROUNDS` (2) tranches de suite sans baisse du manque,
  l'écriture attend le GC. À 1, la queue des tailles mélangées s'allongeait (p99.9 ×1,5).
- **Les écritures en attente réévinçaient à chaque réveil** (~1 ms) : avec 60 clients, des
  rafales de ~250 000 clés toutes les ~6 s, la table débordait d'autant et la base se vidait
  par à-coups. Une écriture en attente n'évince plus tant que le GC peut rendre la place
  (`gc_can_recover`). La tranche de 64 du dernier recours fait attendre l'écriture au lieu
  d'un `-OOM` quand elle a évincé, et le GC est pressé après toute fenêtre qui a évincé
  (les trous du débordement, sinon, attendaient le seuil de fragmentation).

Mesures (2026-12-21, A/B en alternance, une autre application chargeait la machine : à
lire en relatif). Une taille, `evict_scale.sh` : 512 Mio 837 000 → 2,89 M clés (2,95 M
avec l'éviction par blocs), 1 Gio 4,74 M → 6,09 M, 4 Gio 21,3 M → 26,3 M ; 0 infraction ;
plus de rafales (éviction continue, table qui ne déborde plus pendant le Zipf). Tailles
mélangées à 1 Gio (`ab.sh`) contre HEAD 04163f4 : 949 000–967 000 clés contre
942 000–952 000, 1,33–1,37 M ops/s contre 1,26–1,31 M, p99.9 3,4–3,6 ms contre 3,5–3,8,
attente max 23–27 ms contre 37–53.

**Garantie stricte et queues de latence (2026-12-21, nuit).** Deux défauts trouvés en
mesurant des tailles mélangées (95 % de 8 o à 1 Kio, 5 % de 1 à 16 Kio) sous `allkeys-lru`,
pipeline 32, avec `maxmemory_cap_violations` :

- **Le registre passait `maxmemory`** (déjà dans HEAD 2b6f029 : 3 passages sur 6 en
  infraction à 128 Mio, jusqu'à 2 000 charges par passage à 64 Mio, dépassement de 2 à
  3 Mio). L'admission comptait **toute** la table comme réutilisable, alors qu'une entrée
  ne sert que sa classe (et les deux au-dessus) : une écriture qui ne trouve pas sa classe
  prend un bloc neuf. Le registre montait ainsi jusqu'à la limite plus la table entière, qui
  dépassait la marge gardée sous `maxmemory`. Les valeurs allouées **au découpage**, avant
  toute admission, faisaient alors franchir le plafond (sur 521 infractions d'un passage,
  5 charges franchissent : 4 au découpage, 1 hors fenêtre ; toutes les autres suivent, le
  registre restant au-dessus). Une table plus grande et plus de tranches aggravaient le
  surcompte.
- **Correction** : le crédit de la table est borné et **retiré de la limite des données**
  (`Core::data_limit`) ; `admission_reusable(credit)` ne compte que `min(table, crédit)`.
  Le registre ne peut donc plus dépasser la limite d'avant, quelle que soit la valeur du
  crédit et le taux de réussite de la table. Une part fixe de la table (essayé : 50 %) ne
  suffit pas (512 Mio et 1 Gio en taille unique remontent à 13–30 ms de p99.99) ; ne pas
  compter la table du tout non plus (64 Mio mélangé : p99.99 97 ms, l'éviction ne fait plus
  baisser le manque : ce qu'elle libère va dans la table). Le crédit est la marge qui laisse
  l'éviction avancer sans attendre le GC, payée en densité quand la table tient moins que
  lui (la limite effective est `limite − max(0, crédit − table)`).
- **Crédit adaptatif** (`Core::adjust_credit`, à chaque relevé du GC, 100 ms) : visé
  `CREDIT_HEADROOM` (2) × la table + le plancher, entre le plancher
  `min(8 Mio, maxmemory/8)` et le plafond `min(16 Mio + maxmemory/64, maxmemory/8)`
  (`pool::recycle_credit_bounds` ; 8 Mio à 64 Mio, 18 à 128, 20 à 256, 24 à 512, 32 à
  1 Gio). Il monte **tout de suite à l'admission** (`window::raise_credit`) dès que la table
  l'atteint : relevé seulement toutes les 100 ms, il restait en retard à la bascule
  remplissage → Zipf, l'éviction cessait d'avancer et des écritures attendaient
  `MEM_WAIT_MAX` entier (200 ms). Il ne redescend que de 1/4096 par relevé (moitié en
  ~5 min) : à 1/16, la table le rattrapait toutes les ~2 s en régime établi, chaque hausse
  baissait la limite de 10 à 20 Mio d'un coup, à évincer aussitôt, et une partie de ces
  octets tombait dans des blocs marqués par le GC : les écritures attendaient une passe
  (1 Gio, une taille : p99.99 31 ms contre 2,2). Plancher 2 Mio essayé : 64 Mio mélangé
  perd un tiers des clés (p99.99 50 ms). Le plafond fixe (crédit toujours au plafond)
  donnait les mêmes queues mais coûtait 5 à 11 % des clés en taille unique. Sous
  `noeviction`, crédit nul (`Core::recycle_credit`) : sans éviction à faire avancer, il ne
  ferait que retirer de la place (les tests à 48 Mio refusaient un `SET` de 6 Mo).
  INFO : `maxmemory_recycle_credit`, `maxmemory_recycle_held`.
- **Relevé tardif** : `exec_window` relevait le réutilisable avant le découpage des frames,
  qui alloue les valeurs, en partie dans la table : relevé désormais après.
- **Queues de latence** (régime établi, 4 s de Zipf avant la mesure) : au-delà de 96 Mio, les
  écritures attendaient le GC, p99.9 ≈ durée d'une passe. La table de 4 096 entrées
  débordait (10 % des entrées jetées à 128 Mio), et 8 tranches d'éviction ne suffisaient
  pas (512 Mio : 7 046 attentes en 8 s, 338 à 32 tranches). Corrigé par la table
  dimensionnée d'après `maxmemory` et `EVICT_FIRST_ROUNDS` = 32.
- Test : `mixed_value_sizes_never_cross_the_cap` (`tests/maxmemory.rs`, feature
  `eviction`) échoue sur HEAD à chaque passage (dépassement de 2,3 à 3,3 Mo).

Mesures (`probe.sh` du scratchpad : remplissage pipeliné de 1,5 × la capacité, puis Zipf 0,99
1:1, 40 connexions, pipeline 32, 6 s ; « établi » = 4 s de Zipf avant la mesure ; un seul
passage par case) :

| Cas | HEAD : clés, ops/s, p99.9, p99.99 | Corrigé : clés, ops/s, p99.9, p99.99 |
|---|---|---|
| 64 Mio, mélangé | 30 600, 1,73 M, 4,5 ms, 9,2 ms | 32 188, 1,90 M, 3,2 ms, 9,4 ms |
| 64 Mio, une taille | 203 488, 3,33 M, 1,1 ms, 3,6 ms | 198 301, 3,25 M, 1,1 ms, 1,4 ms |
| 128 Mio, mélangé | 88 667, 1,78 M, 2,7 ms, 4,4 ms | 74 352, 1,78 M, 2,6 ms, 4,1 ms |
| 256 Mio, mélangé | 205 076, 1,83 M, 2,2 ms, 3,4 ms | 189 369, 1,83 M, 2,3 ms, 3,0 ms |
| 256 Mio, une taille | 1,29 M, 2,40 M, 18 ms, 27 ms | 1,29 M, 2,78 M, 1,4 ms, 7,9 ms |
| 256 Mio, une taille, établi | 1,27 M, 2,47 M, 17 ms, 22 ms | 1,28 M, 2,87 M, 1,3 ms, 2,6 ms |
| 512 Mio, une taille, établi | 2,82 M, 2,43 M, 35 ms, 47 ms | 2,84 M, 2,77 M, 1,3 ms, 3,7 ms |
| 512 Mio, mélangé, établi | 451 352, 1,77 M, 2,3 ms, 3,5 ms | 434 531, 1,76 M, 2,3 ms, 3,2 ms |
| 1 Gio, une taille, établi | 6,18 M, 2,01 M, 85 ms, 106 ms | 5,98 M, 2,73 M, 1,4 ms, 2,3 ms |
| 1 Gio, mélangé, établi | 942 531, 1,71 M, 2,3 ms, 3,6 ms | 926 577, 1,75 M, 2,3 ms, 3,2 ms |

HEAD passe `maxmemory` d'un passage à l'autre en mélangé (0 infraction dans ces passages-ci,
48 à 2 000 dans d'autres) ; le corrigé jamais (une trentaine de passages). Le prix : 2 à
4 % de clés en moins au-delà de 512 Mio en mélangé, 8 % à 256 Mio, 16 % à 128 Mio (des
clés que HEAD gardait en dépassant la limite) ; en taille unique, égal à ±3 %.
`write_cost` garde `2 × raw` : le second `raw` compte deux fois l'AOF et le
backlog (déjà dans `system_budget`), mais `raw = 0` est faux (les valeurs du tas `large`,
non `pool_slot`, ne sont pas couvertes) ; à reprendre à part.

**Reste** : des attentes jusqu'à 200 ms pendant le remplissage pipeliné (hors mesure) ; une passe du GC parcourt tout l'arbre et les octets libérés dans
un bloc marqué ne reviennent qu'en fin de passe (27 % des libérations à 512 Mio). Rendre
chaque bloc dès qu'il est évacué n'y changerait presque rien : la passe suit l'arbre, pas
les blocs, les survivants d'un bloc sont répartis sur toute la passe et il ne se vide
qu'à la fin ; le levier serait des passes plus courtes ou ciblées (pas mûr) ; le GC recopie encore ~1,1 Go par run sous `maxmemory` (à comprendre) ;
`write_cost` surestime un SET (~660 o admis pour ~240 réels) ; blocs par classe de taille pour les petites valeurs (supprime la
perte interne de l'arrondi, à mesurer sur un banc de petites valeurs).

### 10.3 Déclenchement

- **Deux niveaux** : l'éviction de fond démarre à `maxmemory − réserve − marge` ; la
  commande ne fait que tester `used_data > maxmemory`, n'évince elle-même (petit budget) que
  si le fond est dépassé, et ne répond `-OOM` que si rien n'est évinçable ou en
  `noeviction`.
- **La réserve du GC (§8.3) est dans le budget** : à la limite sans réserve, on ne peut plus
  compacter et on évince des données qu'un GC aurait gardées.
- **GC avant éviction** ; n'évincer que si les octets vivants dépassent le budget.
- **Entre deux victimes froides, prendre celle de la page la plus vide** : l'éviction aide le
  GC au lieu de trouer la mémoire au hasard.
- Grosses valeurs évincées : détachées puis libérées par tranches (mécanisme d'`UNLINK`).

---

## 11. Huge pages et noyau

- THP doit être en mode `madvise` ou `always` (`/sys/kernel/mm/transparent_hugepage/enabled`).
  Sinon tout marche, en pages de 4 Kio : à afficher dans `INFO` et au démarrage.
- Réservation : `MAP_NORESERVE`. Sous `vm.overcommit_memory=2`, la réservation compte dans
  la limite de commit : alternative `PROT_NONE` puis `mprotect` par page, au moment de la
  préparation (hors chemin chaud).
- `MADV_DONTNEED` d'une page entière alignée rend la huge page ; un `MADV_DONTNEED` partiel la
  casserait.

Ajouts du 2026-10-22 :

- **Préparer une page** (thread auxiliaire ou io-wq, jamais la boucle) : `MADV_POPULATE_WRITE`
  (5.14+), puis `MADV_COLLAPSE` (6.1+) si le noyau a dû donner des pages de 4 Kio faute de
  zone libre de 2 Mio ; vérifier par `AnonHugePages` (`/proc/self/smaps_rollup`), compté dans `INFO`.
  Avec `defrag=defer+madvise`, une faute sur une région `MADV_HUGEPAGE` peut compacter de
  façon synchrone : sans danger si **toutes** les fautes ont lieu hors de la boucle.
- **État au 2026-10-27 : pas fait.** Ni le pool ni les HiSlab ne préparent de page : chaque
  page neuve de 2 Mio est prise par la commande qui la touche, la boucle (et tous les
  clients) attend. Mesuré sur la machine de dev (THP `always`, `defrag=defer+madvise`) :
  première écriture dans 2 Mio alignés **p50 145 µs, p99 250–300 µs, max 340–410 µs**
  (4 Kio : 1 µs ; total par Gio 77 ms en 2 Mio contre 283 ms en 4 Kio). Le pool en compte
  57 sur un chargement de 140 Mo (`mem_pool_sync_faults`) ; une slab de nœuds de 128 o en
  prend une tous les 16 K nœuds : piste probable d'une part du p99.9 de chargement (YCSB
  *load*), à vérifier. `compact_stall` = 95 depuis le démarrage sur cette machine (origine
  non attribuée). **Piste retenue** : `IORING_OP_MADVISE` + `MADV_POPULATE_WRITE`, exécuté
  par un worker io-wq (la mise à zéro et une éventuelle compaction hors de notre thread) ;
  le pool demande la page suivante quand il en entame une neuve, le cœur demande celle
  d'après pour une slab dont la partie touchée approche de la dernière page préparée
  (hislab n'expose que la frontière). 1–2 pages d'avance par région, comptées par
  `mincore` (§10.1 bis). À vérifier d'abord : que `MADV_POPULATE_WRITE` passe par io_uring
  depuis un worker. Mesure : `mem_pool_sync_faults` et p99.9 du chargement YCSB, avant/après.
- **Pas de réservation THP par programme** : Linux n'a pas d'appel « garde-moi une huge
  page ». Notre réserve préparée en tient lieu. Seul hugetlbfs réserve vraiment.
- **Découpage des THP sous-utilisées** (6.12+, `shrink_underused`, compteur
  `thp_underused_split_page` dans `/proc/vmstat`) : une page de réserve préparée est toute à
  zéro, la cible idéale. De mémoire du code (`thp_underused()`), le shrinker ne fait rien
  quand `khugepaged/max_ptes_none` vaut 511 (le défaut) ; à vérifier dans les sources, et
  la doc de déploiement dira de ne pas le baisser.
- **Portée du TLB** : un raté de TLB n'est pas une faute, le walker matériel relit la table
  en RAM (3 niveaux en 2 Mio, coût fixe ~20–40 cycles). Zen 4 : L1 DTLB 72 entrées
  (144 Mio en 2 Mio), L2 DTLB 3 072 (**6 Gio** en 2 Mio, 12 Mio en 4 Kio) ; Intel récents
  3–4 Gio. Au-delà, un coût régulier de quelques pourcents (à mesurer avec
  `ls_l1_d_tlb_miss.all_l2_miss`), pas des pics ; les préchargements des descentes
  entrelacées le cachent en partie. Redis désactive les THP (`disable-thp`) à cause du CoW
  de son `fork` et vit avec des ratés dès quelques dizaines de Mio ; RadixOx ne forke pas.
- **Le jitter vient de ce que le noyau fait à nos pages**, pas du TLB. Une fois touchée,
  une page ne refait plus de faute, quelle que soit la taille du tas, sauf si le noyau la
  retire ou la modifie :

  | source | parade (déploiement) |
  |---|---|
  | compaction (kcompactd) qui migre nos pages | `mlock` + `vm.compact_unevictable_allowed=0` |
  | NUMA balancing (fautes provoquées pour migrer) | `numactl --cpunodebind --membind`, ou `kernel.numa_balancing=0` |
  | swap | `mlock`, `MemorySwapMax=0`, `MemoryMin=` |
  | khugepaged | inutile si nos pages naissent en huge pages ; ne touche que le repli |

  Option envisagée : `RADIXOX_MLOCK=1` (`mlock2(MLOCK_ONFAULT)`, demande
  `LimitMEMLOCK=infinity`).
- **Plus tard, hugetlbfs** (`MAP_HUGETLB`), la seule vraie réservation : pool fixé par
  l'admin, réservé au `mmap`, jamais migré ni swappé. D'abord en 2 Mio (rien ne change au
  design). Puis **1 Gio** pour les gros serveurs dédiés (tas de plusieurs dizaines de Gio) :
  le L1 DTLB de Zen 4 garde les pages de 1 Gio, soit 72 Gio couverts ; réservation au boot
  (`hugepagesz=1G hugepages=N`), tout préparé au démarrage (`MAP_POPULATE`, mise à zéro
  ~100 ms par page), plus de rendu à l'OS en dessous du Gio. Les pages de 2 Mio deviennent
  des subdivisions logiques. À n'activer que si `perf stat` montre des parcours de table
  qui comptent.

---

## 12. Tests

Le GC est la pierre angulaire du projet : il lui faut au moins le filet de la save sous
mutation (SAVE_DESIGN.md).
- **Mode stress** : GC et compactage à **chaque tranche**, branchés sous les tests
  différentiels contre l'oracle `oxidart-legacy` et les tests de modèle (`BTreeMap`).
- **Vérificateur debug** après chaque tranche : recompte des octets et objets vivants de
  chaque bloc ; chaque pointeur de l'arbre tombe sur un objet vivant d'un bloc non rendu ;
  chaque `parent_idx` et index d'enfant cohérents ; tags TTL et CLOCK suivent leurs nœuds.
- **Cas dédiés** : chaîne parent → enfant → petit-enfant dans un même lot de compactage ;
  objet épinglé pendant toute une passe puis relâché ; recompression qui fait passer une
  valeur derrière le curseur ; `UNLINK prefix*` en cours pendant le GC.
- **AddressSanitizer**, procédure de SAVE_DESIGN.md.
- Faux noyau (`radixox/src/uring/tests.rs`) : préparation et rendu de pages asynchrones,
  tranches interrompues par un CQE.

---

## 13. Mesures

**Avant de commencer** (machine au repos, profil `performance`) :
1. allocations par commande (allocateur global qui compte, profil `profiling`, memtier
   GET/SET pipeline 1 et 16, quelques secondes) : nombre et tailles ;
2. part de `malloc` / `free` / `mi_*` dans le profil CPU (`perf record`) ;
3. octets par clé et RSS après suppressions aléatoires (50 %, 90 %), à comparer aux
   chiffres mimalloc de §1.

Le résultat fixe l'ordre : si les temporaires pèsent, le pool court passe avant ; sinon le
pool `SharedByte` d'abord (le gros de la RAM).

### 13.1 Mesures de départ (2026-10-21)

Machine au repos, profil `performance`, build `profiling`, serveur sous `systemd-run`
(`MemoryMax=6G`), `RADIXOX_SAVE=""`, AOF coupé. memtier : `-t 2 -c 25 -d 100`,
`--distinct-client-seed --randomize`, 1 M clés.

**Allocations par commande.** Build `--cfg radixox_sysalloc` (toutes les allocations, y
compris celles de `raw_alloc`, passent par la libc) et une bibliothèque `LD_PRELOAD` qui
compte `malloc` / `calloc` / `realloc` / `free` par classe de taille, remise à zéro et
relevée par signal autour d'un nombre fixe de requêtes (1 M, 200 k pour GET pipeline 1).

| charge | allocations / commande | dont | `realloc` / commande |
|---|---|---|---|
| SET, clés neuves, pipeline 16 | 2,31 | 1 × ≤ 128 o (la valeur), **1 × ≤ 8 o** (la réponse), 0,3 × ≤ 32 o (structure) | 0,007 |
| SET, écrasement, pipeline 16 | 2,01 | 1 × ≤ 128 o, 1 × ≤ 8 o | 0,007 |
| GET, pipeline 16 | 0,006 | buffers | 0,007 |
| GET, pipeline 1 | 0,11 | buffers (16 o – 2 Kio) | 0,10 |
| 1 SET : 10 GET, pipeline 16 | 0,19 | ≈ les SET | 0,007 |

Le GET n'alloue presque rien. Le SET alloue sa valeur, qui vit, et **un temporaire de 8 o :
la réponse `+OK`**, construite par `Frame::SimpleString(SharedByte::from_slice(b"OK"))`
(`exec/string.rs`, 9 endroits de ce genre dans `exec/`). **Corrigé le 2026-10-21** :
`SharedFrame::SimpleString` porte un `&'static str` ; recompté sur le SET par écrasement,
2,01 → 1,006 allocation par commande (ne reste que la valeur). En dehors de lui, les temporaires du chemin
chaud sont négligeables : **le pool court n'est pas prioritaire**.

**Part de l'allocateur dans le CPU** (`perf record -F 1999` sur le processus, 4 s, build
normal donc mimalloc) : fonctions `mi_*`, `malloc`, `free`, `realloc`, noyau compris dans le
total.

| charge | débit | allocateur | noyau |
|---|---|---|---|
| SET, écrasement, pipeline 16 | 1,42 M ops/s | **8,3 %** | 35,9 % |
| 1 SET : 10 GET, pipeline 16 | 1,70 M ops/s | 1,4 % | 41,9 % |

Sur les écritures, un bump (avancer un pointeur, décrémenter un compteur) peut reprendre
l'essentiel de ces 8 % ; sur un mélange courant, le gain CPU est faible.

**Octets par clé et RSS après suppressions** (clés `key:0000000` à `key:0999999` chargées
par `redis-cli --pipe`, puis `DEL` d'une moitié tirée au hasard, puis de 80 % du reste,
puis rechargement complet ; RSS lu dans `/proc/<pid>/status`) :

| valeur | RSS à vide | 1 M clés | o / clé | 500 k clés | 100 k clés | o / clé vivante à 100 k | rechargé à 1 M |
|---|---|---|---|---|---|---|---|
| 100 o | 8,4 Mo | 141,1 Mo | 135 | 141,1 Mo | 141,1 Mo | **1 358** | 155,4 Mo |
| 16 o | 8,3 Mo | 63,2 Mo | 56 | 63,3 Mo | 63,3 Mo | **562** | 63,3 Mo |

**Aucun octet n'est rendu** : après la suppression de 90 % des clés, le RSS est celui du
plein, soit 10 fois la mémoire vivante. Le rechargement réutilise les trous, mais pas tous
(+10 % à 100 o). C'est le chiffre que ce chantier doit faire tomber : RSS à 100 k clés
proche de 100 k × 135 o + la réserve.

**Conséquence sur l'ordre** : on garde §14. Pool `SharedByte` d'abord (la mémoire), puis
le GC ; le pool court plus tard. La réponse `+OK` est corrigée à part (ci-dessus).

**Critères à chaque étape** : octets par clé à nombre de clés fixe ; RSS après
suppressions aléatoires puis une passe de GC ; débit et p99.9 identiques à mimalloc sur
`scripts/bench_vs_valkey.sh` ; latence de la première requête après un creux (borne =
une tranche).

### 13.2 Grosses valeurs : mimalloc ou jemalloc (2026-10-22)

Programme C (dans le scratchpad de la session, à refaire au besoin) : 512 Mo de valeurs,
fixes de 100 Kio ou log-uniformes de 4 Kio à 2 Mio, écrites ; `free` de 50 % au hasard ;
RSS à t+0, t+1 s, t+12 s ; `free` de 90 % du reste ; mêmes relevés ; réallocation de tout.
Chaque cas sous `systemd-run --scope -p MemoryMax=1G`. mimalloc compilé depuis les sources
de `libmimalloc-sys` 0.1.47 (v2 = celle du dépôt, et v3), jemalloc 5.3 du système.

RSS en Mo (100 Kio fixes / 4 Kio–2 Mio) :

| allocateur | plein | −50 %, t+12 s (vivants 256) | −90 % du reste, t+12 s (vivants ~25) | rechargé |
|---|---|---|---|---|
| mimalloc v2 (dépôt) | 559 / 561 | 559 / 561 | 280 / 290 | 539 / 549 |
| mimalloc v3 | 581 / 553 | 582 / 553 | 582 / 373 | 584 / 589 |
| jemalloc, réglages par défaut | 555 / 535 | 555 / 535 | 524 / 530 | 607 / 537 |
| **jemalloc, `background_thread:true`** | 585 / 544 | **288 / 276** | **44 / 47** | 549 / 537 |
| glibc | 516 / 516 | 516 / 285 | 516 / 88 | 516 / 514 |

- mimalloc ne rend rien après −50 % et garde 11 × les vivants après −90 %.
- jemalloc sans thread de fond ne rend rien non plus : son *decay* n'avance que sur des
  appels d'allocation. Avec `background_thread`, il revient à vivants + ~20 Mo en ~10 s
  (`dirty_decay_ms` par défaut 10 000). C'est le réglage de Redis (`jemalloc-bg-thread yes`).
- glibc rend bien les objets servis par `mmap` (au-delà de son seuil dynamique) et rien
  des autres : écarté.

**Décision** : objets de plus de G = 16 Kio de données → jemalloc avec `background_thread`.

---

## 14. Ordre de travail

0. Mesures de départ (§13).
1. **Socle** : plage réservée, pages de 2 Mio avec génération, préparation et rendu
   asynchrones, réserve, comptes par pool ; repli mimalloc compté en `#[global_allocator]`.
2. **Pool `SharedByte`** : bump + compteurs, sans GC ; un bloc n'est réutilisé que vide.
3. **Grands objets** (> 64 Kio).
4. **Pool court**, puis **buffers de connexion** rendus quand vides (§7 v1).
5. **GC par évacuation** (§8), curseur des survivants, réserve, épinglés ; puis objets de
   structure (§8.6).
6. **Compactage HiSlab** (§9).
7. **`maxmemory`** (§10).
8. Envoi par morceaux partagés (§7 v2).

### 14.1 Périmètre de la v1 (2026-10-22)

**Le pool `SharedByte` seul, avec le GC niveau A.** Un pool sans GC (étape 2) sert à
mesurer le chemin chaud, jamais à passer par défaut : le bump ne réutilise un bloc que
vide, et sous des écrasements au hasard un bloc ne se vide qu'une fois **toutes** ses
valeurs écrasées (collectionneur de coupons) ; le RSS monterait à plusieurs fois les
octets vivants, pire que mimalloc (+10 % au rechargement, §13.1).

Dans la v1 :
- **en-tête compact dès la v1** : pointeur sur les données, en-tête lu à reculons, forme
  courte (bit 15 de `len_lo` à 0) sous 32 Kio, la quasi-totalité des valeurs : une branche
  bien prédite et une lecture de `u16` alignée. Granule et alignement de 2 o ; plus aucune
  écriture de `u32` aligné (le code actuel en fait une) ;
- **écrasement sur place** (§6) et **un seul compteur** en granules (§4) ;
- **objets > G = 16 Kio** : jemalloc, compté ; `free` aiguille par le bit « externe » de l'en-tête (§16.2) ;
- **GC niveau A** sur le parcours linéaire des slots occupés de la HiSlab (§8.1), puis la
  slab valart. Le parcours ignore la logique métier mais connaît le **layout** : par slot,
  le tag dit quels mots sont des `SharedByte` (valeur du nœud, feuilles inline, champs et
  membres valart). C'est l'API à poser en premier : un énumérateur d'emplacements
  `&mut SharedByte` par plage de slots, dans oxidart et valart ;
- **tenus ailleurs** : la règle d'unicité (§6) dit qu'un `SharedByte` de l'arbre a rc == 1 ;
  rc > 1 → recopié, épinglé seulement pendant une save (§8.4). Pas de comptage d'occurrences dans une même structure : si un
  cas de double emplacement apparaît, on le corrige par une copie profonde ;
- **interrupteur `--cfg`** sur le modèle de `radixox_sysalloc` pour revenir à mimalloc
  (comparaisons, ASan) ;
- **mode débogage** : blocs libérés remplis d'un motif ou en `PROT_NONE`, vérificateur
  qui recompte granules et objets par bloc, une passe de GC entre chaque commande dans les
  tests différentiels, et un **journal activable** (`RADIXOX_GC_LOG`) : objets évacués,
  objets épinglés, blocs rendus à la liste libre, pages libérées ;
- **simple** : faute de page synchrone dans la boucle acceptée mais comptée dans `INFO`,
  liste des blocs libres LIFO, pas de niveau B, pas de `maxmemory`.

Grosses valeurs : **jemalloc + `background_thread`**, tranché par la mesure de §13.2.
**La spécification complète de la v1, sans décision restante, est en §16.**

---

## 15. Questions ouvertes

- ~~Contenu des gros conteneurs valart entre deux tranches de GC~~ : réglé le 2026-10-22,
  le parcours est linéaire sur la slab valart et ignore les conteneurs (§8.1).
- **Prérequis du GC** : partage légitime d'un `SharedByte` à deux endroits de l'arbre, à
  éliminer partout (copie profonde), à auditer commande par commande **avant** d'activer
  le GC. Une valeur à deux emplacements aurait rc == 2 et serait épinglée pour toujours (au
  mieux), ou déplacée par un emplacement en laissant l'autre pointer sur un bloc libéré si
  les deux tombent à rc == 1 par un autre chemin. Un `debug_assert!(rc == 1)` dans le
  parcours du GC sur les tests différentiels le détecte.
- Allocation dans la page la plus occupée (aide le niveau B, §8.2) contre la plus récente
  (lignes chaudes, M5) : à mesurer.
- ~~Grosses valeurs : mimalloc ou jemalloc~~ : jemalloc, mesuré (§13.2).
- Seuils M = 2 Kio et G = 16 Kio (§6) : décidés, à recaler si la répartition des tailles
  mesurée le demande. Taille de bloc du pool court (§5) : ouvert (hors v1).
- `IORING_OP_MADVISE` avec `MADV_POPULATE_WRITE` (§3).
- Coût du bit CLOCK sur un bench de GET (§10.2), avec et sans préchargement.
- Taille des tranches ; valeurs de départ du déclenchement et des seuils de densité (§8.2)
  et facteur de la réserve (§8.3), à régler sur mesures.
- Découpage des THP sous-utilisées (§11) : confirmer dans les sources que
  `max_ptes_none = 511` le désactive, et son interaction avec `mlock`.

Ajouts du 2026-10-22 (pas encore tranchés) :

- **La save bloque compactage et éviction** (le GC des `SharedByte`, lui, continue
  depuis le 2026-10-22, §8.5) alors que sous AOF les saves sont
  longues (118 s vues sous YCSB à 1 cœur) et se suivent, et que c'est pendant la save que la
  mémoire monte (copies de la barrière). Pistes : **GC derrière le curseur de la save** (un
  nœud déjà écrit par le DFS n'est plus intact : y déplacer ses `SharedByte` ne déclenche
  aucune capture ; seuls les nœuds intacts sont interdits) ; **maxmemory pendant une save** :
  évincer une clé intacte déclenche une copie, donc consomme au lieu de rendre → au plafond,
  refuser les écritures, abandonner la save, ou compter les copies dans une réserve à part
  (Valkey ne compte pas non plus son CoW dans `maxmemory`).
- **Pool par save pour les copies de la barrière** : elles vivent exactement une save ; toutes
  leurs blocs meurent à `end_save` → rendre des pages entières au lieu de `drain_leftover`
  par tranches, et le compteur du pool donne la « mémoire des copies de save » à mettre
  dans `INFO` (DURABILITY_DESIGN.md §16).
- **Worker de persistance optionnel** (DURABILITY_DESIGN.md §16) : invariant à écrire —
  l'allocateur est sans verrou ni atomique et le rc de `SharedByte` est un `u16` non
  atomique ; un worker ne tient jamais un `SharedByte` et n'alloue jamais dans nos pools ;
  le thread métier ne lui passe que des octets encodés (pool système).
- **Fragmentation des grands objets** (§6, jamais évacués) : des suites de N blocs libérés au
  hasard trouent les pages, une page ne se rend qu'entièrement vide → liste des suites
  libres triée par longueur, placement qui regroupe les grands objets.
- **Mode débogage du GC** (repris dans le périmètre v1, §14.1) : un pointeur périmé après évacuation est une lecture de mémoire
  libérée silencieuse → en test, remplir les blocs évacués d'un motif ou les passer
  `PROT_NONE` jusqu'à réutilisation ; une passe de GC entre chaque commande dans les tests
  différentiels.
- **Préparer les pages hors boucle est obligatoire sous pression mémoire** (§3) : avec
  `defrag=defer+madvise`, une faute sur une région `MADV_HUGEPAGE` peut lancer une
  compaction directe du noyau sur le thread fautif (vu : machine à ~500 Mo libres pendant un
  jeu).
Ajout du 2026-10-23 (après l'étape 1, à reprendre plus tard) :

- **Objets hors de l'arbre : externes en v1, provisoire.** Tout l'état est pseudo-statique
  (slabs en `static mut`, cœur unique) : le GC peut visiter n'importe quelle structure, il
  suffit d'un énumérateur, pas seulement l'arbre. Deux pistes pour sortir les membres de
  ZSet, canaux Pub/Sub et noms de client de jemalloc :
  - **les visiter** : énumérateurs pour `ZSET_SLAB`, `subs` / `channels`, `Client::name`.
    Pour le ZSet, un membre est à deux endroits (`sorted` et `scores`, `rc == 2`) : un
    visiteur propre au ZSet déplace les deux ensemble (mêmes octets, donc ni l'ordre ni le
    hachage ne changent ; écrire une clé de `BTreeSet` / `HashMap` en place demande de
    l'`unsafe`) ; ou attendre le ZSet sur HiSlab (ANALYSE_ART_UNIFIE.md §13), où un membre
    n'aurait qu'un emplacement propriétaire ;
  - **des blocs réservés aux objets longs** (pool par durée de vie, M3) : bien pour Pub/Sub
    et les noms (peu de mouvement, volume négligeable) ; mauvais pour un ZSet qui bouge
    sans être visité (un bloc bump ne se réutilise que vide, collectionneur de coupons
    comme en §14.1, là où jemalloc réutilise les trous un par un).

- **Le GC a besoin de repos sur la boucle** : il tourne par le même chemin que la save
  (tranches au repos + plancher). Les gains de RUNTIME_ARCH.md §17.6 (envois et recv
  délégués, attente groupée) sont ce qui lui donne ce repos sous charge.

---

## 16. Spécification d'implémentation de la v1 (2026-10-22)

Cette section suffit pour implémenter la v1 sans décision restante. Elle reprend les choix
des sections précédentes et fixe chaque valeur, nom et emplacement. En cas de conflit avec
une section plus haute, **§16 fait foi pour la v1**. Vocabulaire : en tête du document.

### 16.1 Périmètre

Dans la v1 : en-tête compact, pool `SharedByte` (bump, compteurs, pages, rendu au système),
grands objets dans jemalloc, écrasement sur place, GC niveau A (y compris pendant les
saves), énumérateurs oxidart / valart / List, mode débogage, `INFO`, réglages.

Hors v1 : GC niveau B (on rend seulement les pages devenues vides d'elles-mêmes), objets
de structure (`CompactPath`, pages des nœuds, blocs `HashSmall` / `SetSmall`, débordements
valart : ils restent dans mimalloc), pool court, buffers de connexion, compactage HiSlab,
`maxmemory`, générations (M5 : la v1 prend les blocs libres en LIFO), thread auxiliaire
de préparation des pages, hugetlbfs.

### 16.2 En-tête de `SharedByte`

`SharedByte` garde un seul champ `ptr: NonNull<u8>`, qui pointe désormais **sur les
données**. L'en-tête est lu à reculons, en `u16` alignés (l'adresse des données est
toujours paire) :

```text
forme courte (pool)        : [len_lo u16][rc u16][données…]          en-tête 4 o
forme longue (externe)     : [len_hi u16][len_lo u16][rc u16][données…]   en-tête 6 o
rc     = *(ptr − 2)
len_lo = *(ptr − 4) ; bit 15 = EXTERNE
len    = EXTERNE ? (len_hi << 15) | (len_lo & 0x7FFF) : len_lo     (len_hi = *(ptr − 6))
```

- **EXTERNE = 0** : objet du pool, `len ≤ G = 16 384`. Emplacement = 4 + len arrondi au
  granule supérieur (2 o) ; ses granules = `(4 + len + 1) / 2`.
- **EXTERNE = 1** : objet alloué par jemalloc, base = `ptr − 6`. Longueur max
  2³¹ − 1 (`assert!`). Toute valeur de plus de G octets est externe.
- **Externe forcé** : `SharedByte::from_slice_external(data)` donne toujours la forme
  longue, quelle que soit la taille. Sert aux `SharedByte` qui vivent longtemps hors de
  l'arbre (§16.9).
- `rc` : `u16` saturant, inchangé (à `u16::MAX`, immortel).
- `free` (dernier `drop`) lit EXTERNE : 1 → `jemalloc::free(ptr − 6)` ; 0 → pool (§16.4).
  Pas de test de plage d'adresse sur ce chemin.
- `to_uppercase` (seul autre constructeur interne) passe par les mêmes fonctions.
- Repli de la plage épuisée (§16.3) : l'objet est alloué externe, même s'il est petit.

Tests unitaires (`radixox-lib`) : longueurs 0, 1, 2, 16 383, 16 384, 16 385, 1 Mio ;
forme forcée externe ; `rc` saturé ; `to_uppercase` partagé et non partagé.

### 16.3 Plage, blocs, pages

Nouveau module `radixox-lib/src/pool.rs`, état dans un `static mut` (le serveur est
mono-thread ; les tests le sont déjà, `RUST_TEST_THREADS=1`), initialisé à la première
allocation.

- **Plage** : `mmap(PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE)` de
  `RADIXOX_POOL_VIRT_GB` Gio (défaut **256**) + 2 Mio, base alignée sur 2 Mio,
  `madvise(MADV_HUGEPAGE)` sur toute la plage. Si `mmap` échoue : pool désactivé, tout
  externe, message au démarrage.
- **Compteurs** : `live: *mut u16`, un par bloc (granules vivants), dans un second `mmap`
  `MAP_NORESERVE` de `nb_blocs × 2` o (8 Mio de virtuel pour 256 Gio).
- **Bitmaps** (1 bit par bloc, même technique) : `marked` (GC), `open` (bloc courant d'un
  curseur : le compteur à 0 ne le libère pas).
- **Page** (2 Mio, 32 blocs) : `struct PageState { free_mask: u32, state: u8 }`,
  `state ∈ {Unused, Active, Empty, Released}`, dans un `Vec` indexé par numéro de page,
  agrandi au fil des pages mises en service.
  - `Unused` : jamais touchée (au-delà de `next_page`).
  - `Active` : au moins un bloc occupé ou ouvert.
  - `Empty` : 32 blocs libres, mémoire encore tenue ; entrée dans `empty_pages`.
  - `Released` : rendue par `MADV_DONTNEED` ; réutilisable comme une page neuve.
- **Listes** :
  - `pages_with_free: Vec<u32>` (pile LIFO) : pages `Active` dont `free_mask != 0`.
    Suppression paresseuse : au dépilement, ignorer une page dont le masque est vide ou
    l'état n'est plus `Active`.
  - `empty_pages: VecDeque<(u32, Instant)>` : pages `Empty` et l'instant où elles le sont
    devenues (les plus anciennes devant).
  - `released_pages: Vec<u32>` : pages `Released`.
- **Prendre un bloc** (`take_block`) : dans l'ordre, (1) dépiler `pages_with_free`, bit le
  plus bas du masque ; (2) une page de `empty_pages` (la plus récente, en queue) ; (3) une
  page de `released_pages` ; (4) `next_page += 1` (si la plage est pleine : repli externe,
  compteur `mem_pool_range_full`). Les cas 3 et 4 font une faute de page synchrone dans
  la boucle (v1), comptée dans `mem_pool_sync_faults`. Le bloc pris est marqué `open`.
- **Libérer un bloc** (compteur tombé à 0 et bloc non `open`, ou bloc fermé avec un
  compteur à 0) : bit mis dans `free_mask` ; si le masque était vide, la page est empilée
  dans `pages_with_free` ; si le masque devient plein (`u32::MAX`), la page passe `Empty`
  et entre dans `empty_pages`. Démarquer le bloc s'il était marqué.
- **Rendre des pages** (`release_step`, appelé seulement depuis `idle_step`, jamais sous
  charge) : tant que `empty_pages.len() × 2 Mio > réserve` (§16.6) et que la plus ancienne
  est vide depuis plus de `RADIXOX_MEMORY_DECAY` secondes (défaut **10**) :
  `madvise(base_page, 2 Mio, MADV_DONTNEED)` (appel direct en v1), état `Released`.

### 16.4 Allocation et libération dans le pool

Trois curseurs bump : `main` (emplacements ≤ M = 2 Kio), `medium` (fenêtre, > M), `survivor`
(destination du GC, toutes tailles ≤ G). Un curseur = bloc courant + `top` + `end`.

- **`alloc_main(size)`** : si `top + size ≤ end` : `top += size`, `live[bloc] += size / 2`.
  Sinon fermer le bloc (bit `open` à 0 ; s'il a `live == 0`, le libérer), `take_block`,
  recommencer. Pas d'objet à cheval sur deux blocs, jamais.
- **`alloc_medium(size)`** : fenêtre de 8 blocs ouverts, reste de chacun en granules
  (`[u16; 8]`, 0 = case vide). Best-Fit : parmi les cases dont le reste ≥ taille, celle
  au plus petit reste (boucle scalaire). Aucune : prendre un bloc ; si la fenêtre est
  pleine, fermer la case au plus petit reste. Une case dont le reste tombe sous M est
  fermée tout de suite. Chaque case a son propre `top` (bump dans son bloc).
- **`alloc_survivor(size)`** : comme `main`, sur son propre bloc courant (≤ M) ; au-delà de
  M, une seconde fenêtre de 8 blocs réservée aux survivants (même code que `medium`).
- **`free_pool(ptr)`** : `bloc = (ptr − 4 − base) >> 16`, `g = granules(len)`. Si l'objet
  est le dernier du bloc courant de son curseur (`ptr − 4 + 2g == top`), `top -= 2g`.
  Puis `live[bloc] -= g` ; à 0 et bloc non `open` → libérer le bloc (§16.3).
- **Comptes globaux** : `live_bytes` (somme des emplacements vivants), `held_blocks`
  (blocs de pages `Active` non libres). Servent au déclenchement (§16.6) et à `INFO`.

### 16.5 Écrasement sur place

`SharedByte::overwrite_from(&mut self, src: &[u8]) -> bool` : vrai et fait si `rc == 1`,
EXTERNE == 0, `src.len() ≤ G` et `granules(src.len()) ≤ granules(self.len())` ; alors copie
des données, nouveau `len_lo`, `live[bloc] -= granules(ancien) − granules(nouveau)`,
`live_bytes` ajusté. Sinon faux et rien ne change.

Branché dans `OxidArt::set_raw` (`oxidart/src/lib.rs`), aux deux endroits qui remplacent
une valeur existante : la branche *self-val* (`take_self` + `put_self`) et la branche
`Step::SameLeaf` (`update_leaf`). **Toujours après `node_mut(idx)`** : la barrière de save
a alors déjà capturé le nœud s'il était intact, et sa capture tient un clone, donc
`rc == 2` et l'écrasement est refusé tout seul. Si la nouvelle valeur est `Tag::Bytes` et
l'ancienne aussi, tenter `overwrite_from` ; en cas de succès, mettre à jour le TTL comme
aujourd'hui et laisser tomber la `SharedByte` de l'argument (dernier objet du bloc
courant : `top` recule, §16.4).

### 16.6 GC niveau A

**Énumérateurs** (le parcours ne connaît que le layout, §8.1) :

- `hislab` : ajouter `slot_span(&self) -> u32` (= `lvl1.len() << 9`) et
  `next_occupied(&self, from: u32) -> Option<u32>` sur `HiSlab` et `TaggedHiSlab`
  (nouvelle version du crate `hislab`, à publier avant radixox).
- `OxidArt::gc_visit(&mut self, from: u32, budget: u32, f: &mut impl FnMut(&mut SharedByte)) -> Option<u32>`
  : visite les slots occupés de `map` à partir de `from`, au plus `budget` slots, rend le
  slot suivant (ou `None` à la fin). Par nœud : la valeur propre si `tag == Bytes` ; chaque
  feuille `Bytes` (`node.iter()` puis `leaf_val_mut(radix)`) ; les entrées des blocs
  `SetSmall` (`small.rs`, `n` entrées de `SharedByte`) ; un bloc `HashSmall` (`packed.rs`,
  depuis le 2026-12-14) ne contient aucun `SharedByte` et se déplace d'un bloc. Accès au nœud par
  `map.get_unchecked_mut`, **pas par `node_mut`** : réécrire un pointeur vers les mêmes
  octets n'est pas une mutation et ne doit pas passer par la barrière (§8.5). C'est la
  seule exception au point de passage ; un commentaire le dit à cet endroit.
- `ValTrees::gc_visit(...)` (même signature) : slots occupés de `nodes` ; par nœud
  (`HashNode` / `SetNode`) les clés et valeurs inline puis celles du bloc de débordement ;
  puis, une fois les slots finis, les `CollisionBuckets` (Hash puis Set).
- Listes : `gc_visit_lists(...)` sur `LIST_SLAB` (`VecDeque::iter_mut`).
- ZSet : **non visité** (chaque membre est dans `sorted` et dans `scores`, `rc == 2`). Ses
  membres sont alloués externes (§16.9) et n'épinglent donc aucun bloc.

**La fonction appliquée à chaque `SharedByte`** (`pool::gc_relocate(&mut SharedByte)`) :

1. EXTERNE → rien. Adresse hors plage → rien.
2. `marked` faux pour son bloc → rien.
3. `rc != 1` et save en cours → épinglé : `gc_pinned += 1`, rien. Hors save : recopié
   comme en 4, octet rc de la copie mis à 1, `gc_copied_shared += 1` ; le `drop` fait
   n → n − 1 et l'ancien est rendu au dernier détenteur (§8.4, 2026-12-12).
4. Sinon : `new = alloc_survivor(emplacement)`, copie de l'en-tête et des données,
   `let old = mem::replace(sb, new); drop(old);` (le `drop` fait tomber rc à 0 et libère
   l'ancien emplacement par le chemin normal). `gc_evacuated_objects/bytes += …`.

**Réserve** : `R = max(2 pages, live_bytes / RADIXOX_GC_RESERVE_DIV)`, diviseur par défaut
**32** (16 jusqu'au 2026-12-17 ; à 1 Gio sous `maxmemory`, 1/32 donne +2,4 % de clés sans
effet mesurable sur le GC, §10.6).

**Déclenchement** (évalué au plus toutes les 100 ms, depuis `run_jobs` et `idle_step`,
seulement s'il n'y a pas de passe en cours) :

- `held = held_blocks × 64 Kio` ; `f = 1 − live_bytes / held` ; `récupérable = held − live_bytes`.
- `au_repos` = `idle_step` a été appelé dans les 10 dernières ms.
- **au repos** : passe si `f > 5 %` ; seuil de densité **90 %**.
- **sous charge** : passe si `f > 15 %` **et** `récupérable ≥ 8 Mio` **et** blocs libres
  disponibles (blocs libres des pages `Active` + pages `Empty`) < R ; seuil **75 %**.
- Une passe qui a rendu moins de 2 Mio de blocs suspend le déclenchement pendant 10 s.

**Marquage** (début de passe, figé ensuite) : blocs non `open`, `live > 0`, densité
`live × 2 / 65 536` sous le seuil ; tri par densité croissante ; on marque tant que la
somme de leurs octets vivants ≤ R. Liste `marked_list: Vec<(u32 /*bloc*/, u8 /*passes*/)>`.

**Passe** : curseur `(phase, slot)` avec `phase ∈ {Oxidart, Valart, Lists}`. Valart est
**sauté si une save est en cours** au moment d'y entrer (`OxidArt::is_saving()`), et la
passe se termine alors après les listes. Fin de passe : pour chaque bloc encore marqué
(`live > 0`), `passes += 1` ; à 2, démarqué (`gc_unmarked_blocks += 1`) ; les autres restent
marqués pour la passe suivante, qui démarre aussitôt si le déclenchement le permet.

**Cadence** :

- `idle_step` : une tranche de **512 slots** par appel (la boucle `idle_work` enchaîne les
  appels tant que personne n'attend), ordre : jobs de connexion, libérations, save, **GC**,
  puis `release_step`.
- `run_jobs` (sous charge, une fois par tour) : `budget = max(64, alloc_tour × N / R)`
  slots, avec `alloc_tour` = octets alloués dans le pool depuis le tour précédent et `N` =
  somme des `slot_span` d'oxidart, valart et des listes.
- Une page neuve prise faute de bloc libre pendant une passe : permis, compté dans
  `gc_fresh_pages`.

**Pendant une save** (§8.5) : la passe continue sur oxidart et les listes ; aucune
capture (accès sans barrière) ; valart sauté ; compactage HiSlab inexistant en v1.

### 16.7 jemalloc

- Dépendance `tikv-jemalloc-sys` dans `radixox-lib`, **sans** la fonctionnalité
  `unprefixed_malloc_on_supported_platforms` : les symboles restent préfixés, jemalloc ne
  remplace pas le `malloc` du processus et ne sert qu'aux objets externes.
- Configuration par le symbole `malloc_conf` préfixé (vérifier le nom exact,
  `_rjem_malloc_conf`, dans la documentation de la version retenue) :
  `"background_thread:true,dirty_decay_ms:10000,muzzy_decay_ms:0"`. Au démarrage, relire
  `opt.background_thread` par `mallctl` et le signaler dans `INFO` (`mem_external_bg_thread`).
  Le thread de fond de jemalloc ne touche à aucune donnée de RadixOx.
- Comptes tenus par RadixOx : `mem_external_bytes` (somme des `6 + len` vivants),
  `mem_external_objects`.

### 16.8 Interrupteurs, réglages, `INFO`, journal

- `--cfg radixox_sysalloc` (existant, ASan) et nouveau `--cfg radixox_nopool` : pas de pool
  ni de jemalloc, tous les `SharedByte` en forme longue alloués par `raw_alloc` (mimalloc,
  ou malloc sous `radixox_sysalloc`). Le GC devient un no-op (aucune adresse dans la plage).
- `--cfg radixox_gc_debug` : blocs libérés remplis de `0xDB` ; vérificateur appelable
  (`pool::verify(&OxidArt)`) qui recompte les granules de chaque bloc à partir des
  énumérateurs et les compare à `live` ; une passe de GC complète forcée après chaque
  commande dans les tests différentiels.

| variable | défaut | effet |
|---|---|---|
| `RADIXOX_GC` | `1` | `0` : pas de GC (pool et rendu des pages actifs) |
| `RADIXOX_GC_RESERVE_DIV` | `32` (16 avant le 2026-12-17) | réserve = `max(2 pages, vivants / div)` |
| `RADIXOX_MEMORY_DECAY` | `10` | secondes avant de rendre une page vide au-delà de la réserve |
| `RADIXOX_POOL_VIRT_GB` | `256` | plage virtuelle du pool |
| `RADIXOX_GC_LOG` | `0` | `1` : une ligne sur stderr par passe (début, blocs marqués, fin : évacués, épinglés, démarqués, durée) et par page rendue |

À ajouter au tableau *Configuration* du README.

`INFO`, nouvelle section `# Memory` (ou ajout à la section existante) :
`mem_pool_live_bytes`, `mem_pool_held_bytes`, `mem_pool_fragmentation` (f, 2 décimales),
`mem_pool_pages_active`, `mem_pool_pages_empty`, `mem_pool_pages_released`,
`mem_pool_sync_faults`, `mem_pool_range_full`, `mem_external_bytes`,
`mem_external_objects`, `mem_external_bg_thread`, `gc_enabled`, `gc_running`,
`gc_passes`, `gc_evacuated_objects`, `gc_evacuated_bytes`, `gc_pinned`,
`gc_copied_shared`, `gc_unmarked_blocks`, `gc_fresh_pages`, `gc_last_pass_ms`, `gc_reserve_bytes`.

### 16.9 `SharedByte` vivant hors de l'arbre

Ils épingleraient leur bloc pour toujours (le GC ne les voit pas) : ils sont **convertis en
externe** à l'endroit où ils sont gardés (`SharedByte::into_external(self) -> SharedByte`,
copie si l'objet est du pool, sinon rien) :

- membres de ZSet : à l'insertion dans `ZSetInner` (`oxidart/src/zset_inner.rs`, `insert`) ;
- Pub/Sub : clés de `subs` (`radixox/src/uring/core.rs`) et `channels` des connexions
  (`radixox/src/uring/conn.rs`) ;
- nom de client (`radixox/src/exec/client.rs`, `name`).

Les temporaires (arguments de commande, trames de réponse, journal, réplication, motif
d'un job KEYS) restent dans le pool : ils meurent vite, leur bloc se vide seul.

**Sauf s'ils sont pris en sandwich (mesuré le 2026-10-29).** Le parseur décode tout un lot
pipeliné avant de l'exécuter : un argument temporaire parsé avant les valeurs *stockées*
des commandes suivantes du lot (même curseur MAIN) devient, une fois rendu, un trou qui ne
recule pas le sommet et reste jusqu'au GC. Compteur temporaire du pool par origine
(YCSB A, 5 M, 3 cœurs, fin de chargement) : raccourcis de suffixes 1–3 Mo, suffixes
libérés 0–15 Mo, pages de nœuds 34 Mo (main) / 110 Mo (groupes), et **130 à 210 Mo de
temporaires coincés**, tous de 24–31 o : le membre du `ZADD _indices` que YCSB fait à
chaque insertion, alloué en `SharedByte` alors que le ZSet le recopie (petit bloc ou
poignée). Membres de `ZADD` et `ZINCRBY` empruntés au tampon (`&'a [u8]`, comme la clé) : fragmentation
0,12 → 0,03, aucune passe de GC au chargement (3 avant, 60 Mo évacués), pic RSS
1590 → 1433 Mo (−10 %), débit inchangé. **Règle** : un argument que l'exécution recopie
reste emprunté ; seul ce qui est stocké tel quel (valeur de SET, champs de HSET, membres
de SADD) devient un `SharedByte`. Le pool court des temporaires (§5) reste la protection
générale.

**Audit d'unicité (prérequis, §15)** : avant d'activer le GC par défaut, le test
différentiel en mode `radixox_gc_debug` vérifie après chaque commande que chaque
`SharedByte` visité par les énumérateurs a `rc == 1`. Tout cas `rc > 1` hors ZSet est un
partage à remplacer par une copie profonde.

### 16.10 Ordre d'implémentation

Chaque étape : tests verts, commit, push (règle du dépôt) ; mesure courte quand indiquée.

1. **En-tête** (§16.2) + jemalloc pour > G + `from_slice_external` / `into_external` et
   leurs branchements (§16.9) ; le reste encore dans mimalloc. Mesure : débit et RSS sur
   `scripts/bench_vs_valkey.sh` (pas de régression).
   **Fait le 2026-10-23.** tikv-jemalloc-sys 0.6.1 (jemalloc 5.3.0), `_rjem_malloc_conf`
   exporté depuis `raw_alloc.rs` ; `INFO` relit `background_thread` (l'état effectif,
   plutôt que `opt.background_thread`) et le thread `jemalloc_bg_thd` est bien là dans le
   binaire release. `free` des externes par `sdallocx` (taille connue). `OwnedByte` n'est
   plus `Send`. ZSet : un membre existant garde l'objet stocké (aucune copie au changement
   de score), seuls les nouveaux sont convertis.
2. **Pool** (§16.3, §16.4) sans GC, derrière `--cfg radixox_pool` (désactivé par défaut à
   cette étape). Tests unitaires du pool : rembobinage du `top`, réutilisation d'un bloc à
   0, page vide puis rendue, plage pleine → externe, fenêtre Best-Fit.
   **Fait le 2026-10-23** (`radixox-lib/src/pool.rs`). Écarts à §16.3–16.4 :
   - `release_step` tourne sur un **timer** du cœur (`Timer::MemRelease`, 1 s ; 10 ms
     tant qu'il en reste), au plus 4 pages par appel : `idle_step` ne tourne que s'il y a
     du travail de fond, une boucle au repos complet n'aurait jamais rendu ses pages ;
   - `PageState` porte un drapeau `in_stack` : une page n'est jamais deux fois dans
     `pages_with_free` (la suppression paresseuse seule laissait des doublons s'accumuler) ;
   - un bloc **ouvert** dont le compteur tombe à 0 repart du début (le `top` revient à la
     base du bloc), pas seulement quand l'objet libéré est le dernier ;
   - le curseur `survivor` et le bitmap `marked` attendent l'étape 6 (GC) ;
   - `INFO` : les `mem_pool_*` de §16.8 (+ `mem_pool_reserve_bytes`), absents tant que le
     pool n'a rien alloué.
   Essai : 1M × 100 o → 104 o par valeur dans le pool, fragmentation 0,00, RSS 136 Mo ;
   FLUSHDB puis 12 s → 47 pages rendues (réserve 2), RSS 42 Mo.
   **Sans GC, le pool ne tient pas les écrasements** (mesuré le 2026-10-23, comme prévu en
   §14.1) : 1M × 100 o puis 5 s de SET au hasard → RSS 250 Mo contre 142 Mo pour mimalloc,
   fragmentation 0,53 (presque aucun bloc ne se vide) ; YCSB A (`bench_compare.sh`) : pic
   de RSS 2 119 Mo contre 1 569 Mo.
3. **Écrasement sur place** (§16.5). Test : SET répétés de même taille → `live_bytes`
   stable, aucune allocation ; SET pendant une save → valeur sauvegardée = ancienne.
   **Fait le 2026-10-23.** Au-delà de §16.5, branché aussi dans les **champs de Hash** (le
   cas de YCSB A) : petit bloc (`HashMut::set`) et valart (`hash_set`, collisions
   comprises). **Correction de §16.5 :** `rc == 1` ne protège que des captures qui clonent
   (nœud oxidart, petit bloc, vue T0 des collisions). L'image d'un nœud valart
   (`HashNode::image_copy`) copie ses `SharedByte` bit à bit (rc reste à 1, les remplacées
   vivent par `deferred_bytes`) : valart refuse l'écrasement tant qu'une save est active.
   Un test retire cette garde et voit le dump faux (`overwrite_during_save_keeps_t0`).
   Pas d'écrasement si la présence du TTL d'une feuille change (elle changerait de
   taille) : chemin normal. La capacité est celle de la valeur courante (un écrasement
   plus court perd la fin). Mesure, 1M × 100 o puis 5 s de SET au hasard : même taille →
   RSS 136 Mo stable, fragmentation 0,00 ; tailles de 50 à 150 o → 246 Mo, fragmentation
   0,52 (le GC, étape 6).
4. **`hislab`** : `slot_span`, `next_occupied` ; publication.
   **Fait le 2026-10-23** (hislab af853d3, 0.2.4), **publié sur crates.io** le même jour
   (tag `v0.2.4`) ; le workspace en dépend depuis crates.io.
5. **Énumérateurs** (§16.6) et `pool::verify` ; test différentiel en `radixox_gc_debug`
   avec l'audit d'unicité.
   **Fait le 2026-10-23** (`oxidart/src/gc.rs`). `gc_visit` / `gc_visit_valart` /
   `gc_visit_lists` (contrat de §16.6 ; les collisions de valart sont visitées d'un coup en
   fin de slab), `gc_visit_all`, `gc_census` + `pool::verify_census` : par bloc, recensé ≤
   `live` (l'égalité est impossible quand d'autres objets vivent hors de l'arbre, l'oracle
   des tests différentiels alloue dans le même pool) ; égalité exacte du total dans un test
   dédié (`gc_census_matches_tree_bytes`). Blocs libérés remplis de `0xDB` sous
   `radixox_gc_debug`.
   **Audit d'unicité** (`gc_audit_unique`) après chaque opération des tests différentiels
   et, sous `radixox_gc_debug`, après chaque commande du serveur (`run_cmd`, sauf job
   parqué ; `RADIXOX_GC_AUDIT=0` le coupe). **Aucun partage dans l'arbre trouvé.** Les cas
   vus étaient légitimes et sont exclus : save en cours, **et feuilles d'images après
   `end_save` tant que `drain_deferred` ne les a pas vidées** (`save.leftover`, clones) ;
   valart et les listes sont des slabs globaux, audités seulement quand un seul `OxidArt`
   vit dans le processus (compteur `LiveTree` ; tests à plusieurs nœuds) et valart hors de
   **sa** save (`ValTrees::is_saving`, pas celle de l'arbre : c'est aussi la condition du
   GC). Le harnais différentiel donne désormais des copies indépendantes à l'arbre testé et
   à l'oracle, comme le serveur. Deux tests d'intégration à garantie temporelle
   (`kill9_continuous_keeps_an_exact_prefix`, marge de 200 ms ; `restart_reloads_the_dump`,
   TTL) ne tiennent pas l'audit O(arbre) par commande : verts avec `RADIXOX_GC_AUDIT=0`
   (remplissage `0xDB` toujours actif).
6. **GC niveau A** : marquage, passe, cadence, save, journal, `INFO`. Tests : passe forcée
   entre chaque commande (différentiel), passe pendant une save (dump identique à celui
   d'une save sans GC), objet épinglé tout le long d'une passe puis relâché, valeur ratée
   (recompression derrière le curseur) rattrapée à la passe suivante.
   **Fait le 2026-10-23.** Pool : marquage (`gc_begin`), curseur et fenêtre des survivants,
   fin de passe (`gc_end_pass`), démarquage à la libération d'un bloc ; relocalisation par
   `SharedByte::gc_relocate` ; pilote `oxidart::gc::GcPass` (oxidart → valart → listes) ;
   cœur : `Timer::Gc`, tranches dans `run_jobs` et `idle_step`, `INFO` (`gc_*`),
   `RADIXOX_GC`, `RADIXOX_GC_LOG`. Écarts à §16.6 :
   - **déclenchement par un timer de 100 ms** (`run_jobs` et `idle_step` ne tournent que
     s'il y a déjà du travail : sans timer, aucune passe ne démarrerait) ;
   - **au repos = rien reçu depuis 10 ms** (`last_rx`), pas « `idle_step` appelé » ;
   - **la save de valart est testée à chaque tranche** de la phase valart, pas seulement à
     l'entrée : une save peut démarrer entre deux tranches, et l'image d'un nœud valart
     copie ses `SharedByte` bit à bit. C'est `ValTrees::is_saving` (valart est global) ;
   - **aucun bloc marquable = passe faible** : déclenchement suspendu 10 s (sinon un
     marquage à vide toutes les 100 ms) ;
   - passe forcée des tests (`gc_full_pass`) : ferme d'abord tous les curseurs, marque tous
     les blocs non vides sans limite de réserve, démarque à la fin ; lancée après **chaque
     opération** des tests différentiels dès que le pool est compilé (pas seulement en
     `radixox_gc_debug`), saves en cours comprises : le dump reste exact.
   Mesures (1M × 100 o, `taskset` serveur sur le CPU 0, profil `powersave`) : 5 s de SET
   de 50 à 150 o au hasard → fragmentation **0,05** (0,52 sans GC), tenu 109 Mo pour
   104 Mo vivants, 20 passes de ~280 ms sous charge, 228 K ops/s p99 0,35 ms (pas d'A/B
   encore) ; DEL de 90 % puis 3 s de repos → tenu **10,5 Mo** pour 10,4 Mo vivants ; après
   le délai, 59 pages rendues, RSS 80 Mo. **Limite** : ces 161 blocs restent épars sur 20
   pages (une page ne se rend qu'entière) ; le critère de l'étape 7 (« RSS après −90 % puis
   GC ≤ vivants × 1,15 + R ») demande de regrouper les survivants (niveau B, ou le choix de
   page de §15 : allouer dans la page la plus occupée).
   **Branche `gc-page-occupancy` (2026-10-23, décision à valider par l'utilisateur)** :
   - `take_block` prend dans la **page la plus occupée** : pages actives trouées en listes
     doublement chaînées par nombre de blocs libres (1 à 31) + masque des listes non vides,
     O(1) exact (remplace la pile LIFO paresseuse et `in_stack`). Seul, sans effet mesuré
     sur le scénario « DEL 90 % » (20 et 23 pages actives) : après une suppression
     uniforme, toutes les pages sont à ~10 %, marquer bloc par bloc ne vide aucune page ;
   - **niveau B réduit au marquage** (`Mark::Pages`) : au repos, si les pages actives
     dépassent `vivants × 1,15 + R` (+ 1 page de marge ; **ramené à `vivants + R` le
     2026-12-06**, voir la fin de cette étape) alors que les blocs ne sont plus
     fragmentés, une passe marque **tous** les blocs des pages les plus creuses (denses
     compris, pages sans bloc ouvert, dans la réserve) ; ces pages sortent des listes
     (`evacuating`) pour que les survivants n'y retournent pas, et y reviennent en fin de
     passe si elles ne se sont pas vidées ;
   - mesure, même scénario : **6 pages actives au lieu de 20**, RSS 52 Mo au lieu de 80 ;
     pool = 6 pages + 2 de réserve = 16 Mio pour 10,4 Mo vivants, soit le critère de l'étape
     7 (12 + 4 Mio). Deux passes `Pages` (102 puis 52 blocs, 8 ms et 1 ms) après les passes
     de niveau A au repos. Débit non comparé (profil `powersave`, mesures bruitées : 168 K à
     228 K ops/s selon le passage, sans changement de code).
   - **Tranches à travail fixe** (choix de l'utilisateur, 2026-10-23) : une tranche
     s'arrête au premier plafond atteint, **10 000 slots visités ou 2 blocs (128 Kio)
     recopiés**, la même sous charge (une par tour, dans `run_jobs`) et au repos
     (enchaînées dans `idle_step`). Remplace le budget `max(64, alloués × N / R)` de §16.6 :
     les temporaires (arguments, rendus aussitôt) gonflaient « alloués » sans consommer de
     bloc, et le GC travaillait trop par tour sous charge. `INFO` : `gc_max_slice_us`, pour
     régler les plafonds sur mesure (ordre de grandeur attendu : 100–200 µs pour 10 000
     slots). Le compteur `allocated` du chemin chaud est retiré.
   - **Plafond de temps en plus (2026-10-27)** : l'ordre de grandeur ne tenait pas à froid.
     YCSB A 1M (Hash d'un champ) : `gc_max_slice_us` = **1 800–2 080 µs** (un défaut de
     cache par slot, plus le petit bloc du Hash), et le READ p99.9 à 1 941 µs contre 689
     GC coupé. Une tranche s'arrête désormais aussi à **50 µs** (`GC_SLICE_TIME`, horloge
     lue tous les 64 slots) : tranche max 146 µs, p99.9 617 µs (= GC coupé), débit inchangé
     (254 K), passes plus longues en durée (85 → 350 ms) mais étalées. Les plafonds de slots
     et d'octets restent (garde-fous à chaud).
   - **bench_compare.sh (YCSB A, 500 K enregistrements, 2026-10-23, avant les tranches
     fixes)** : 1 cœur, pool = mimalloc (231 K contre 227 K ops/s, p99 838 contre 863 µs,
     RSS 191 contre 183 Mo) ; 3 cœurs, pool −8 % une fois ramené au Valkey de chaque run
     (ratio 1,17 contre 1,26), GC coupé compris (1,15). `perf` (qualitatif, machine
     chargée) : allocation + libération du pool ≈ mimalloc sur la boucle (~1,7 % contre
     ~2,2 %) ; le surplus = GC sous charge (`gc_relocate` + `gc_slice` ≈ 3,5 %), passes
     déclenchées au repos (creux de 10 ms du client) pour reboucher les trous laissés par
     les temporaires du chargement. À remesurer avec les tranches fixes ; la vraie racine
     est le pool court des temporaires (§5).
   - **A/B après les tranches fixes** (2026-10-23, machine au repos, `SERVER_CORES=3`,
     500 K / 4 M, paires alternées B A B A) : RadixOx 431 732 / 429 139 / 438 452 /
     434 169 ops/s (mimalloc / pool / mimalloc / pool), soit −0,6 % et −1 % bruts, −2 %
     ramené au Valkey de chaque run (ratios 1,210 / 1,210 / 1,234 / 1,186) : le −8 % a
     disparu. READ p99 +3 à 4 %, p99.9 +6 à 20 % (786→831, 617→747 µs), p99.99 égal ; RSS
     +8 à 10 Mo (YCSB A ne supprime rien). Le critère de l'étape 7 (« p99.9 identique »)
     n'est pas strictement tenu : à trancher (activer avec ce surcoût, ou d'abord le pool
     court des temporaires, §5).
   - **Seuil par pages ramené à `vivants + R` (2026-12-06, décision de l'utilisateur)** :
     après `scripts/bench_prod.sh` (500 K clés de cache + données des profils, 430 Mo
     vivants, réécritures cache puis session), les blocs n'étaient fragmentés qu'à 4 %, mais
     248 pages actives tenaient 74 Mo de blocs libres épars : 520 Mo ≤ 430 × 1,15 + 27, donc
     aucune passe `Pages`, et ce mou restait indéfiniment (seuil franchi ou non selon le
     hasard du run ; à 10 Go vivants, la marge × 1,15 + R dépasse 2 Go). Avec `vivants + R` :
     213 pages actives (pleines), pool résident 533 → 476 Mo, RSS 563 → 506 Mo (Valkey
     517 Mo), une passe `Pages` de 12 ms au repos. Un run, effet sous charge non mesuré.
     **Restent ouverts** : `Mark::Pages` ne tourne qu'au repos (10 ms sans requête), un
     serveur toujours sollicité garde ce mou ; R (vivants / 16) gardé en pages vides
     (~24 Mo ici, 640 Mo à 10 Go), plafond à discuter.
7. **Pool + GC activés par défaut** (`radixox_pool` retiré, `radixox_nopool` devient
   l'interrupteur) une fois les critères de §8.7 tenus : RSS après −90 % puis GC
   ≤ vivants × 1,15 + R (seuil `Pages` ramené à vivants + R le 2026-12-06) ; écrasements au hasard 30 s : RSS stable à ±15 % ; débit et
   p99.9 identiques à mimalloc ; première requête après un creux ≤ une tranche.
   **Fait le 2026-10-23, sur décision de l'utilisateur**, sans attendre le pool court : le
   critère « p99.9 identique » n'est pas strictement tenu (+6 à 20 % à 3 cœurs, débit −1 à
   −2 %, étape 6). `radixox_pool` retiré ; `radixox_nopool` (ou `radixox_sysalloc`, ASan ne
   voyant pas les objets du pool) ramène la forme courte dans mimalloc et rend le GC inerte.
8. Mettre à jour `ARCHITECTURE.md`, le README (configuration, `INFO`) et l'état en tête de
   ce document. **Fait le 2026-10-23.**

---

## 17. Objets de structure dans le pool (après la v1, 2026-10-23)

Suite de §8.6 : les allocations de l'arbre quittent mimalloc pour devenir déplaçables par le
GC. Mesure de départ (1M clés uuid4 base64 → 1M valeurs, + 100K `probe`, 1,1M clés en
tout) : arène mimalloc 42 Mo, slab des nœuds 35 Mo, pool (valeurs) 28 Mo, RSS 122 Mo ;
après suppression de la moitié par `UNLINK c*`, **rien de l'arbre n'est rendu** (RSS 114 Mo
au bout de 16 s, seul le pool baisse). Recensement des tailles (test temporaire) :

| objet | uuid b64 | YCSB `user<chiffres>` |
|---|---|---|
| suffixes `CompactPath` sur le tas | 1M (un par clé), tous ≤ 24 o, 24 Mo | 1M, 73 % ≤ 16 o, reste ≤ 24 o, 18 Mo |
| pages des nœuds | 96K, 6,5 Mo, 87 % ≤ 64 o, max 768 o | 61K, 2,6 Mo, max 112 o |
| préfixes `CompactPath` sur le tas | 0 | 0 |
| nœuds (slab de 128 o) | 276K, 35 Mo | 411K, 53 Mo |

### 17.1 `CompactPath` (fait, branche `pool-structures`)

- Forme tas = un objet du pool des `SharedByte`, **sans compteur de références** (choix de
  l'utilisateur : propriétaire unique, le `rc` serait 2 o par clé et un test pour rien).
  Pointeur sur les données, en-tête lu à reculons en `u16` : forme courte `[len u16]`
  (≤ 16 Kio, pool ou mimalloc sans pool), forme longue `[len_hi][len_lo | 0x8000]` dans
  jemalloc. Données à adresse paire : le bit 0 distingue toujours le tas de l'inline.
- `pool::short_alloc` / `short_free` / `short_shrink` (publics, choix pool ou mimalloc au
  même endroit pour `SharedByte` et `CompactPath`), `pool::ENABLED`.
- GC : trait `oxidart::gc::GcVisitor` (`bytes` + `path`, une closure sur `&mut SharedByte`
  en est un) ; `Node::for_each_path_mut` (préfixe, suffixes des feuilles, `Loc.sfx`) ;
  `CompactPath::gc_relocate` (jamais épinglé) ; `pool_slot` pour `verify_census`. Copies
  bit à bit vérifiées : les images de save recopient le suffixe (`from_slice`), le transit
  `Raw` de `node.rs` ne traverse pas de GC.
- Mesure (même scénario) : arène mimalloc **12 Mo** (pages des nœuds seules), pool 56 Mo
  (48,6 Mo vivants : valeurs + chemins), RSS chargé 120 Mo ; après suppression de la
  moitié, RSS **96 Mo** au bout de 16 s (114 Mo avant), pool 32 Mo.

### 17.2 Pages des nœuds (fait, branche `pool-structures`)

- Deux curseurs de plus dans le **même** `Pool` (§17.3) : `STRUCT` et `STRUCT_SURVIVOR`,
  qui n'allouent que des multiples de 8 et restent donc alignés sur 8 (les pages
  contiennent des `u32` / `u64` lus alignés) ; leurs blocs ne mélangent pas les deux
  alignements. Taille des pages inchangée (`alloc_class`, la marge de croissance).
- `pool::struct_alloc` / `struct_free` : pool jusqu'à 16 Kio, jemalloc au-delà ou plage
  pleine, mimalloc sans pool ; le `free` est aiguillé par l'appartenance à la plage (une
  page n'a pas d'en-tête). `relocate8` et `struct_slot` pour le GC et le recensement ;
  `GcVisitor::page`, `Node::page_mut` ; la page est visitée avant les valeurs et les
  suffixes, lus ensuite à sa nouvelle place.
- Mesure (scénario uuid de §17) : arène mimalloc **< 1 Mo**, RSS chargé **118 Mo**, après
  suppression de la moitié **90 Mo** au bout de 16 s (pool 66 → 38 Mo).

### 17.2 ter Débordements à taille fixe par forme (spec 2026-10-28, à valider, à implémenter sur `main`)

**Constat.** Le modèle voulu par l'utilisateur depuis le nœud de 128 o (2026-10-16) : la
capacité d'une forme se compte en **cellules de 8 o** (une cellule = un `ValUnion`, un TTL,
un suffixe `CompactPath`, ou deux idx d'enfant de 4 o), comme le corps du nœud ; le bloc de
débordement (`node.ptr`, appelé « page » dans le code) a **une taille fixe par forme** et
**pas d'en-tête** : les métadonnées en plus (radix, tags) sont prises sur le corps du nœud.
Le code a dérivé pendant v2 (`c99018f`, 2026-10-17), sans décision de l'utilisateur :
`Overflow8` compté en *entrées* (8 de plus), en-tête de 16 o (radixs + tags des entrées
9–16) **dans le bloc**, et bloc de taille `alloc_class(16 + enfants + feuilles)` réalloué à
chaque classe franchie (`page_grow`, `page_trim` sous ¾). `Wide32` a déjà un bloc sans
en-tête, mais de taille variable aussi.

**Coût mesuré du modèle dérivé** (`main` c096419, serveur réel, 1M clés UUID, juste après le
chargement) : pool vivant 78,1 Mo, tenu 93,5 Mo → **15,4 Mo de trous** (fragmentation
0,16) ; le GC les rebouche en 3 passes (182 000 objets, 9,8 Mo déplacés). Pendant un
chargement pur aucune valeur n'est libérée : les trous sont ceux des objets de structure,
surtout des blocs de nœud qui grossissent (le pool est bump + compteur par bloc de 64 Kio,
§6 : un trou n'est réutilisé qu'au bloc vide ou après évacuation).

**Layout cible** (nœud de 128 o inchangé ; ligne 1 inchangée sauf `pg_block8`) :

| forme | entrées | ligne 1 (métadonnées) | ligne 2 (64 o) | bloc externe |
|---|---|---|---|---|
| `Inline` | ≤ 8 | `radixs[8]`, `tags[8]`, maps u16 | 8 cellules (64 o) | aucun (`ptr` = `TRASH`) |
| `Overflow8` | ≤ 16 | `radixs[0..8]`, `tags[0..8]`, maps u16 (16 entrées) | `[0..8]` radixs 8–15, `[8..16]` tags 8–15, puis **6 cellules** (48 o) | **64 o fixes, que des cellules** (8) |
| `Wide32` | ≤ 32 | maps u32 ×3 (union `keys`) | bitmap 256 bits + `tags[32]` (comme aujourd'hui) | **256 o fixes, que des cellules** (32) |
| `Wide256` | ≤ 256 | — | bitmap 256 bits | **à trancher** (voir plus bas) |

- `Overflow8` : deux segments, nœud (≤ 8 entrées, cap 48 o) puis bloc (≤ 8 entrées, cap
  64 o), placement canonique inchangé (`plan` : plus long préfixe d'entrées qui tient dans le
  nœud, le reste dans le bloc). Capacité en feuilles à suffixe (16 o) : 3 + 4 = 7 (contre
  4 + 8 aujourd'hui) ; en enfants (4 o) : 16 ; en feuilles nues (8 o) : 6 + 8 = 14.
- **Recherche** : les radixs des entrées 9–16 sont en ligne 2, déjà préchargée avec le nœud
  (`prefetch_body`) ; `search_needs_page` et l'étape AMAC `PageSearch` disparaissent, seule
  la cellule d'une entrée du bloc demande un préchargement (`Entry`, 64 o = une ligne).
- **Montées** : `Inline → Overflow8` à la 9ᵉ entrée ou au-delà de 64 o de cellules ;
  `Overflow8 → Wide32` au-delà de 16 entrées ou si `plan(48, 64)` échoue ; `Wide32 → Wide256`
  au-delà de 32 entrées ou de 256 o de cellules.
- **Descentes** (hystérésis, comme aujourd'hui) : `Wide256 → Wide32` à ≤ 24 entrées si ça
  tient en 256 o ; `Wide32 → Overflow8` à ≤ 12 entrées si `plan(48, 64)` tient ;
  `Overflow8 → Inline` quand tout tient en 64 o avec une marge (à fixer, par ex. ≤ 6 entrées
  et ≤ 48 o) pour ne pas osciller au bord.
- **Allocation** : un bloc est alloué **une fois**, au changement de forme, et libéré à la
  descente ; jamais réalloué pendant la croissance. `pg_block8` devient inutile pour
  `Overflow8` / `Wide32` (taille donnée par la forme). Étape 1 : `pool::struct_alloc(64)` et
  `(256)` (bump, alignés sur 8). Étape 2 (idée de l'utilisateur) : **slab dédié à deux classes**
  (64 o et 256 o), blocs de 64 Kio pris dans les pages de 2 Mio du registre, **bitset
  d'occupation hors bloc** (table indexée par numéro de bloc, comme `live` / `open` du pool),
  recherche d'une case libre en 2 chargements AVX-512 (Zen 4 : avx512f/bw ; repli scalaire
  BMI sur 16 mots), **libération typée O(1)** (bloc = `ptr & !0xFFFF`, case = `(ptr >> 6) &
  1023`, le nœud sait que c'est un bloc de nœud et sa forme), blocs alignés sur 64 o
  (une ligne pour `Overflow8`), octets libres comptés réutilisables pour `maxmemory` (O(1)).
- **`Wide256`** (bitmap dans le nœud ; maps 3 × 256 bits + `tags[256]` ≈ 352 o + jusqu'à 256
  entrées ne tiennent pas dans 128 o) : seul cas où un en-tête de bloc est inévitable. Options
  à trancher par l'utilisateur : (a) bloc fixe (par ex. 4 Kio : 352 o d'en-tête + 468
  cellules), (b) garder un bloc variable pour cette seule forme (rare : il faut > 32 entrées
  dans un nœud ; jamais sous un alphabet hexadécimal ou décimal, seulement près de la racine
  ou sur des clés binaires).
- **Inchangé** : format des feuilles `[sfx?][ttl?][val]` et des cellules `[idx… | libre |
  …feuilles]`, adressage par rang (popcount des maps), format du dump (la save ne parcourt
  que `node.iter()`), visite du GC (`page_mut` : bloc de taille fixe, déplaçable tant qu'il
  est dans le pool).
- **Renommage proposé** : « page » → « débordement » (`ovf_*`) : « page » désigne aussi les
  pages de 2 Mio de l'allocateur.
- **À mesurer** (`tree_bench mem` avec octets vivants, serveur réel avec GC, comme §17.2 ter
  constat) : o/clé (cellules vides des blocs fixes contre l'arrondi actuel), trous après
  chargement, déplacements du GC, plus longue tranche de GC, débit de chargement et de lecture.
- **Ordre** : (1) validation de ce layout (et de `Wide256`) par l'utilisateur ; (2) formes à
  blocs fixes sur `main`, oracle `oxidart-legacy` + `test_diff` ; (3) slab à deux classes ;
  (4) mesures ; (5) seulement ensuite, rebaser l'essai des groupes de collision
  (branche `linear-small`).
- **Suite (2026-10-29)** : blocs fixes abandonnés (saut Overflow8 → Wide32 mal rempli : Wide32 à 48 %, +6,5 Mo
  vivants sur 1M UUID ; le contenu des nœuds hors Inline s'étale de 64 à 200 o, deux tailles fixes y perdent la moitié
  du bloc quelles qu'elles soient). Retenu à la place : **classes de page faites main**, en cellules de 8 o hors
  en-tête, 2, 4, 6, 8, 12, 16, 24, 32… (deux par doublement après 4 ; classe 1 mesurée neutre, retirée), branche
  `page-classes` (`cell_class`, réduction avec hystérésis d'un quart). Mesures 1M UUID : vivant +0,5 Mo contre `main`,
  débit identique à < 1 % (Zipf / uniforme / chargement, p1 et p64, AMAC +34–36 % toujours). Recensement des pages
  (forme, octets de données → nombre) : Overflow8 16:4031, 32:10211, 48:13525, 64:10930, 96:19407, 128:3965 ; Wide32
  96:1910, 128:48, 192:2485, 256:324 (classe 1 encore présente : 8:1433).
  **Prochaine étape (utilisateur)** : slab dédié aux classes 2, 4, 6, 8, 12 et peut-être 16 cellules (le slab à bitset
  de l'étape 3 ci-dessus, avec ces classes au lieu de 64 / 256 o ; à trancher : classes de la taille totale, en-tête
  de 16 o des Overflow8 compris, ou des données), au-delà le pool ; puis fusion avec l'essai des groupes de collision
  (`linear-small`).
- **Fait (2026-10-29, `main`) : plus d'en-tête de page en petite forme.** Formes renommées par comportement :
  `Inline`, `Overflow`, `Large` (ex-Wide32), `VeryLarge` (ex-Wide256). Petites formes : `keys = radixs[16]` en
  ligne 1, `tags[16]` en tête du body, **par rang** (communs au nœud et à la page : un déversement ne bouge que des
  cellules ; `Seg::shared_keys`), 48 o de cellules dans le nœud (plus de limite de 8 entrées dans le nœud, seulement
  les 48 o), page = cellules seules. Recherche : une comparaison SSE2 sur les 16 radixs de la ligne 1 (`search16`),
  la page n'est jamais lue pour chercher ; `search_needs_page`, l'étape AMAC `PageSearch` et `prefetch_page_all`
  supprimés. Seule `VeryLarge` garde un en-tête. Classes de cellules **2, 4, 8, 12, 16, 24, 32…** (6 retirée :
  48 o chevauche deux lignes une case sur deux dans un slab). Mesures `tree_bench`, 1M clés, contre `main` 591cbb8 :
  RSS o/clé uuid 102,8 → 96,5 (−6 %), ycsb 81,8 → 79,7, user-email 67,2 → 65,1, memtier-rand 57,4 = ; avec TTL uuid
  134,3 → 117,5 (−12,5 %), ycsb 111,2 → 98,6 (−11 %) ; vitesse uuid chargement 322 → 288 ns, GET présent 506 → 432,
  DEL 737 → 697 ; `pipe` uuid fenêtre 64 (AMAC) 3,05 → 4,0 Mops/s (+30 %). Le slab n'a donc plus que des cases
  sans en-tête : 16, 32, 64, 96, 128 o (classes 2–16), partagées par `Overflow` et `Large`.
- **Fait (2026-10-29, `main`) : nurserie anti-churn des pages de nœud** (choix utilisateur : le slab sert à absorber
  le churn du chargement, pas à stocker). `pool::class_alloc` (appelé par `page_resize`) : pour 16, 32, 64, 96 et
  128 o, **une seule nurserie par classe** = un bloc de 64 Kio ouvert du pool, découpé en cases de la classe, bitset
  des cases libres (64 mots + un mot résumé, recherche O(1) par `trailing_zeros`) ; une case libérée est reprise tout
  de suite. **Pleine, elle se ferme (`close_block`) et devient un bloc normal du pool** : son compteur de vivants est
  déjà juste, la libération et le GC la traitent comme les autres ; une nurserie neuve la remplace. La libération ne
  change pas : bloc ouvert → `rewind` (chemin froid), qui remet la case libre. Bloc ouvert : jamais marqué par le GC ;
  `Mark::All` ferme les nurseries avec les curseurs. `RADIXOX_NURSERY=0` coupe (A/B). Mesure serveur, 1M UUID,
  juste après le chargement (deux passages par mode, identiques) : pool tenu 92,54 → 90,77 Mo pour 78,87 Mo vivants,
  **trous 13,7 → 11,9 Mo (−13 %)**, fragmentation 0,15 → 0,13 ; débit de chargement inchangé (2,18–2,20 M/s). Les
  ~12 Mo restants ne viennent donc pas surtout des pages (hypothèse toujours à vérifier : suffixes `CompactPath`
  réalloués au `split_leaf`). Variante à essayer plus tard (utilisateur) : deux nurseries par classe, la précédente
  gardée le temps que ses nœuds proches d'un changement de classe churnent.
- **Fenêtre de nurseries (2026-10-29, `main`)** : la variante ci-dessus généralisée. Compteur temporaire des trous par
  origine (YCSB A 5 M, fin de chargement, après le correctif `ZADD` de §16.9) : pages libérées dans un bloc fermé
  34 Mo (main) / 110 Mo (groupes de collision), toutes de classe 16 à 192 o : une page change de classe longtemps
  après que sa nurserie a été rendue. **Chaque classe garde 32 blocs ouverts** (`RADIXOX_NURSERY_WINDOW`, 1 à 64 ;
  1 = l'ancienne nurserie unique) ; masque `nursery_avail` par classe (bit = bloc avec une case libre, choix par
  `trailing_zeros`) ; tous pleins, le plus ancien (tourniquet) se ferme et devient un bloc normal. `rewind` retrouve
  la nurserie d'un bloc en O(1) par la table `fill` (sans objet sur un bloc sans poignée : indice + 1 tant qu'il est
  en fenêtre, remis à 0 à la fermeture et au rendu du bloc) — une recherche linéaire dans 160 blocs coûtait +2,8 %
  d'instructions. `tree_bench mem` 1 M (`fresh100`, sans GC) : main ycsb 184,6 → 178,3 o/clé, uuid 199,3 → 190,9,
  memtier-rand 163,2 → 156,6 (−3 à −4 %) ; groupes 174,1 → 159,5, 193,1 → 178,3, 152,2 → 138,9 (−8 à −9 %) ;
  instructions +0,3 %. Serveur YCSB 5 M (groupes) : fragmentation du chargement 0,09–0,10 → 0,03–0,05, pic RSS
  1400 → 1356 Mo (32) / 1344 Mo (64). Coût fixe : au plus 5 × 32 blocs ouverts (10 Mio) une fois les classes remplies.

### 17.4 Petits blocs Hash/Set et débordements valart (fait, branche `pool-structures`)

- `small.rs` : `struct_alloc` / `struct_free` (taille `8 + cap × W × 8`, déjà multiple de
  8), `block_bytes` ; débordements valart (`overflow.rs`) : `struct_alloc` + remise à zéro
  (le pool ne rend pas de mémoire à zéro), taille arrondie à 8 à l'allocation comme à la
  libération (`child_cap × 4` peut ne pas l'être) ; en test de valart, toujours
  l'allocateur système (ASan).
- **Une seule passe de GC** (choix de l'utilisateur) : elle parcourt les nœuds, là où sont
  les pointeurs. `visit_val` déplace le petit bloc (`GcVisitor::page`) puis visite ses
  entrées à sa nouvelle place ; valart a son trait `ValVisitor` (`bytes`, `block`),
  `gc_block` donne le bloc sans tag au visiteur et remet le tag ; oxidart fait la
  passerelle (`Bridge`). Le bloc d'un nœud valart est visité avant ses entrées.
- Plus aucune arène mimalloc dans le serveur. Mesure, 1M de Hash à un champ façon YCSB
  (`user<chiffres>`, `field0`, 100 o) puis `UNLINK user1*` … `user5*` (56 % des clés) :
  pool 178 → 74 Mo, slab des nœuds 53 → 29 Mo (compactage), **RSS 246 → 118 Mo** au bout
  de 16 s.

### 17.5 Mémoire contre Valkey (2026-10-23, `main` 875fb11)

Méthode (scripts du scratchpad, non versionnés) : 1M clés par scénario, mêmes données et
mêmes clés supprimées pour tous (RadixOx `UNLINK prefix*`, Valkey `SCAN MATCH` + `UNLINK`),
un cœur chacun, sans persistance, RSS stabilisé (15 s ; 30 s pour Valkey avec
`activedefrag`, qui travaille progressivement). Tailles de valeurs en cloche (normale bornée)
à la demande de l'utilisateur : des valeurs toutes à 100 o tombent dans une seule classe de
jemalloc et avantagent Valkey sur les suppressions groupées (avec 100 o fixes : Valkey
164 → 94 Mo, RadixOx 140 → 86 Mo). Valkey 9.1.2 compilé depuis les sources (jemalloc
modifié ; le paquet d'Arch, compilé avec le jemalloc du système, refuse `activedefrag`),
`active-defrag-ignore-bytes 1mb`.

| scénario | RadixOx | Valkey | Valkey `activedefrag` |
|---|---|---|---|
| chaînes `key:N` 0–200 o, suppression 56 % | **142 → 86** | 170 → 138 | 168 → 102 |
| UUID → UUID 22 o, suppression 50 % | 108 → 70 | 93 → 93 | **93 → 66** |
| Hash à un champ 0–200 o, suppression 56 % | **246 → 118** | 330 → 330 | 329 → 168 |
| chaînes 0–200 o puis réécriture 100–300 o | **142 → 258** | 168 → 342 | 168 → 287 |

Pics (`VmHWM`) : RadixOx 142 / 114 / 246 / 258, Valkey `activedefrag` 168 / 96 / 329 /
341. Cas faible de RadixOx : clés aléatoires courtes (peu de préfixes communs). Non mesuré :
le CPU de chaque mécanisme ; un seul passage par case.

### 17.6 Suite

1. **Compactage de la slab valart** (même mécanisme que §17.2 bis, idx d'enfants propres).
2. ~~Publier `hislab` 0.2.5, fusionner `pool-structures` dans `main`~~ : fait le 2026-10-23.
2. **Compactage HiSlab** (§9) : le plus gros poste restant (35 Mo uuid, 53 Mo YCSB) ; la
   slab ne rétrécit jamais. **En arrière-plan** (tranches au repos, comme le GC), avec
   **libération sur critères** (excédent tenu qui dure, comme le niveau B) — idée de
   l'utilisateur, 2026-10-23, à reprendre plus tard. Spec (discussion du 2026-10-23) :
   - **machine à états** : déclenchée sur critère de défragmentation, suit `occupés` et
     `span` ; ne rend que la **fin** de la slab (adresse = `idx × 128`) : on déplace les
     slots occupés les plus hauts vers les trous les plus bas, puis on rend les pages de
     2 Mio (16 384 nœuds) devenues libres en fin. Une page de fin déjà vide se rend sans
     rien déplacer ; vérifier que `insert` comble les trous par le bas (alors les
     insertions aident) ;
   - **critères (utilisateur), avec hystérésis** : déclenchement si le libre sous la fin
     dépasse **3 Mio** (**4 Mio** au-delà de ~200–500 Mio de slab) ; une page n'est rendue
     que s'il reste **≥ 2 Mio** libres ensuite ; si les insertions pendant le compactage
     ont ramené le libre sous le seuil, on ne rend rien. Variante à mesurer : seuil
     proportionnel `max(2 Mio, slab / 128)` ;
   - **coût d'un déplacement** = lignes de cache touchées au hasard : copie (2 lignes
     source + 2 destination) **4**, parent (`parent_idx` + radix → `set_child_idx`) **2**,
     **+1 par enfant** (son `parent_idx`, jusqu'à 256) ; tranche ≤ **~4 096 unités**
     (~200–400 µs si chaque défaut est payé à son tour). **Pipeline de 8 nœuds à déplacer**
     (§9.2, correction de l'utilisateur) : pendant le lot courant, préchargement des
     sources, des trous de destination, des parents et des enfants des 8 nœuds suivants,
     dont les défauts se recouvrent ; coût par unité ≈ latence d'un défaut / profondeur du
     pipeline. Un nœud n'est jamais coupé entre deux tranches (un 256 enfants = 262
     unités). Le bit de TTL de la `TaggedHiSlab` suit le nœud. **À mesurer** : coût réel
     par unité, avec et sans pipeline ;
   - **interdits** : pendant une save (DFS et occupation T0 indexés par `idx`, §8.5) ; tant
     qu'un job long (KEYS, `UNLINK prefix*`, libération de FLUSHDB) ou un curseur SCAN tient
     des `idx` (v1 : attendre ; plus tard, les corriger) ; `root_idx` suit. La slab valart
     (idx d'enfants à elle) se compacte à part, même mécanisme.

### 17.2 bis Compactage de la slab des nœuds (fait, branche `pool-structures`)

- `hislab` 0.2.5 (**publié** sur crates.io le 2026-10-23, tag `v0.2.5`) : `len`,
  `last_occupied`, `move_down` (vers le plus petit trou, le tag TTL suit), `release_above`
  (`MADV_DONTNEED` des pages de 2 Mio libres en fin, borne du plus haut slot touché).
- `oxidart::compact` : `compact_want` (trous sous la fin > 3 Mio, 4 Mio au-delà de 256 Mio
  de slab ; cible = `arrondi(occupés + 2 Mio, page)`, aucune passe si la cible n'est pas
  sous la fin), `compact_step` (tranche bornée en unités), `relink` (parent ou `root_idx`,
  `parent_idx` des enfants, tampon réutilisé), fin : rendu au-dessus de `max(dernier
  occupé, occupés + libre gardé)` (les insertions pendant la passe sont prises en compte).
- Serveur : déclenché par `Timer::Gc` quand aucune passe de GC ne tourne, ni save, ni job ;
  tranches dans `run_jobs` et `idle_step` ; arrêtée sans rendu si une save ou un job
  apparaît ; `INFO` `compact_*` ; journal sous `RADIXOX_GC_LOG`.
- Tests : 200K clés dont TTL, 3/4 supprimées, compactage par tranches de 512 unités →
  `check` (parents, radix, tags), contenu, TTL ; fuzz différentiels : compactage complet
  forcé tous les 64 pas hors save (slab dense vérifiée, oracle d'accord).
- Mesure (scénario uuid) : 51 536 nœuds déplacés, 12 Mio rendus ; slab 35 → 21 Mo ; RSS
  après suppression de la moitié **74 Mo** au bout de 16 s (90 avant, 114 au départ).
  **~120 ns par unité** sans pipeline (tranche de 4 096 unités = 489 µs) → tranche
  ramenée à **1 024 unités**.
- **Pipeline de machines à états** (conception de l'utilisateur, 2026-10-23) :
  `oxidart::compact::PIPELINE` = 8 déplacements en vol, étapes `claim` (source la plus
  haute non prise, trou le plus bas réservé par `reserve_lowest`, préchargement des deux)
  → `Header` (préchargement du parent et de la page de la source) → `Links` (préchargement
  de la ligne `parent_idx` de chaque enfant et de la page du parent, où l'entrée de
  l'enfant peut se trouver ; sautée s'il n'y a rien à attendre) → `Commit` (copie
  `move_to`, parent, enfants, d'un coup, `idx` relus à ce moment-là). Une machine finie
  est remplacée au tour suivant ; le pipeline est vidé en fin de tranche. `hislab` :
  `prev_occupied`, `reserve_lowest` / `unreserve`, `move_to`, `slot_ptr`. Test dédié :
  chaînes profondes en fin de slab (nœud et parent en vol ensemble), tranches de 7 unités.
- Mesure (scénario uuid, plus longue tranche de 1 024 unités) : **41 µs** (~40 ns par
  unité) avec K = 8, 48 µs avec K = 1 (étapes préchargées, une seule machine) : ×3 par
  rapport à la version sans pipeline, surtout grâce au préchargement par étapes ; K = 8 ne
  gagne ici que 15 % (petite slab, haut de slab encore en cache) — à remesurer sur une
  grosse slab froide.
- **Remesure par le temps total** (`INFO compact_total_us`, 2026-10-23, L3 de 32 Mio,
  profil `performance`) — ns par nœud déplacé :

  | K | 1,1M clés (51 536 nœuds) | 5M clés (211 186 nœuds) |
  |---|---|---|
  | 1 | 127 | 135 |
  | 2 | 92 | 116 |
  | 4 | 88 | 109 |
  | **8** | 116 (bruit, passe de 5 ms) | **83 – 87** (deux runs) |
  | 16 | — | 127 – 135 (deux runs) |

  K = 8 retenu (choix de l'utilisateur confirmé). Lecture (hypothèse, à confirmer par
  `perf stat` : défauts L1, préchargements abandonnés) : un déplacement touche ~8 lignes,
  K = 8 en demande déjà ~64 pour une vingtaine de tampons de défauts du L1 ; ~87 ns pour ~8
  lignes ≈ 11 ns par ligne, la limite de parallélisme mémoire du cœur ; à K = 16 les
  préchargements débordent et se gênent. Plus longue tranche de 1 024 unités sur la grosse
  slab froide : 120–150 µs → tranche ramenée à **512 unités**.
- **`perf stat` pendant le compactage seul** (banc temporaire, 5M clés, compteurs activés
  par `--control` autour de la passe, 210 657 nœuds) — **l'hypothèse ci-dessus est
  fausse** :

  | K | ns/nœud | cycles | IPC | défauts L1 en vol (moy.) | remplissages DRAM |
  |---|---|---|---|---|---|
  | 1 | 157 | 179M | 1,44 | 2,4 | 0,6M |
  | 8 | 91 | 104M | 2,43 | 6,1 | 1,0M |
  | 16 | 126 | 143M | 1,75 | 5,5 | 1,4M |

  Les tampons de défauts ne sont pas saturés (6 en vol sur ~24). À K = 8 la passe est
  **limitée par les instructions** : ~1 200 instructions par déplacement (IPC 2,4 ≈ 500
  cycles ≈ 91 ns), la mémoire est presque recouverte. K = 16 : distance de préchargement
  trop longue (un tour ≈ 2 400 cycles), les lignes sont évincées du L1 avant usage
  (remplissages DRAM +40 %, IPC 1,75). **Suite** : réduire les instructions par
  déplacement — suspect principal `node.iter()`, qui décode toutes les entrées (feuilles
  comprises) pour trouver les enfants, deux fois (étape `Links` et validation) ; parcours
  par le bitmap des enfants seul ; à confirmer par `perf record`.

### 17.3 Principe : des pages communes à tous les pools (utilisateur, 2026-10-23)

Les blocs et les pages de 2 Mio sont un **système de pagination commun** : rendre 2 Mio au
système pour un pool puis redemander 2 Mio juste après pour un autre est le contresens à
éviter. Un « pool » est un curseur (ou une fenêtre) qui prend ses blocs dans le stock
commun d'un seul `Pool` ; seul ce stock rend de la mémoire, sur une réserve **globale**.
Déjà vrai pour `SharedByte` et `CompactPath` (même `Pool`) ; les pages des nœuds, les petits
blocs Hash/Set et les débordements valart seront des curseurs de plus (alignement 8), pas
un second allocateur. Deux nuances :

- **affinité des pages par mobilité** : un bloc non déplaçable (pool court des temporaires,
  buffers de connexion) épingle sa page pour le niveau B ; `take_block` doit regrouper les
  blocs non déplaçables dans leurs propres pages, tout en puisant dans le même stock et la
  même réserve ;
- **HiSlab** : plage `mmap` à elle (adresse = `idx × 128`), donc pas de pages communes. La
  partager demande une HiSlab par chunks de 2 Mio pris dans le `Pool` (table
  `idx → chunk`) ; à trancher avec le compactage. D'ici là, une réserve globale (pool +
  slab) éviterait au moins de rendre d'un côté ce que l'autre reprend.


## 18. Sans jemalloc : grands objets et objets épinglés (2026-10-26)

**Décision (utilisateur, 2026-10-26)** : tout ce qui est alloué passe par l'allocateur de
RadixOx ; jemalloc est retiré. Ordre de la suite : allocateur complet → nouveau ZSet (né
dans l'allocateur) → `maxmemory` avec éviction.

### 18.1 Mesure de départ

`--cfg radixox_heapcount` (`INFO` : `mem_heap_bytes`, allocateur par défaut compté),
serveur rx-2s, chargements successifs :

| phase | RSS | pool + slabs | hors de l'allocateur |
|---|---|---|---|
| vide | 14 Mo | — | glibc 4,8 Mo (anneaux, tampons) |
| 1M UUID | 145 Mo | pool 81 + slab des nœuds 45 | +0 |
| + 1000 ZSet × 1000 | +94 Mo | 0 | glibc +59 Mo (`BTreeSet`, `HashMap`), jemalloc +20 Mo (membres) |
| + 2000 strings de 64 Kio (125 Mio) | +166 Mo | 0 | jemalloc 164 Mo de RSS |

Une valeur de 64 Kio + en-tête tombe dans la classe de 80 Kio de jemalloc : +25 %.

### 18.2 Ce qui passe par `external` aujourd'hui

- **grands** (> 16 Kio) : `SharedByte` forme longue, `CompactPath` long, objets de
  structure au-delà de 16 Kio ou plage du pool pleine (`struct_alloc`) ;
- **petits épinglés** (§16.9, le GC ne les voit pas) : membres de ZSet (jusqu'au nouveau
  ZSet), clés Pub/Sub, noms de client.

L'API `raw_alloc::external::{malloc, free(ptr, size)}` reste ; seule l'implémentation
change. `free` reçoit la taille : pas d'en-tête d'allocateur.

### 18.3 Plage et granule

Plage à elle (`RADIXOX_LARGE_VIRT_GB`, défaut 64), `MAP_NORESERVE`, **`MADV_NOHUGEPAGE`** :
granule G = 4 Kio, unité d'allocation et de rendu. Sans huge pages, un trou de 4 Kio se
rend sans casser de page de 2 Mio ; les grands objets se lisent en séquence, la TLB y
compte peu. Mono-thread, état en `static mut` comme le pool.

### 18.4 Tas de granules (≥ 16 Kio) : TLSF

- Un objet = une suite de `n = ⌈taille / G⌉` granules (64 Kio + 6 o → 17 granules,
  68 Kio : +6 % au lieu de +25 %).
- Suites libres indexées en TLSF (deux niveaux : `log2 n`, puis 16 sous-classes ; deux
  masques de bits) : allocation et libération en O(1), meilleur ajustement à une
  sous-classe près.
- Étiquettes de bord dans un tableau parallèle (un `u32` par granule, `MAP_NORESERVE`) :
  longueur, libre, sale ; au premier et au dernier granule d'une suite libre, au premier
  d'une suite allouée. La libération fusionne avec les voisines **de même état**.
- Pas de suite assez grande : le sommet de la plage avance.

### 18.5 Rendu au système, sans thread de fond

- Une suite libérée est **sale** (pages tenues). File FIFO `(début, longueur, instant)`.
- `release_step` (déjà appelé par la boucle pour le pool) rend les suites sales plus
  vieilles que `RADIXOX_MEMORY_DECAY` par `MADV_DONTNEED`, avec un budget d'octets par
  appel ; la suite devient **propre** et fusionne avec ses voisines propres. Une entrée de
  FIFO périmée (suite réallouée ou fusionnée entre-temps) est sautée : vérifiée sur
  l'étiquette à son début.
- Réallouer une suite sale ne coûte aucun défaut de page ; une propre en coûte un par
  granule touché. Suite à mesurer : `MADV_DONTNEED` par l'anneau (`IORING_OP_MADVISE`).

### 18.6 Petits épinglés (< 16 Kio) : slabs par classe

- Classes : multiples de 8 jusqu'à 128, de 16 jusqu'à 256, puis ×1,25 environ jusqu'à
  16 Kio (43 classes ; alignement 8).
- Slab = suite de 16 granules (64 Kio) prise au tas, liste libre intrusive, compteur.
  Granule → slab par le tableau d'étiquettes. Slab vide : rendue au tas (sale, puis
  rendue au système par le §18.5).
- Après le nouveau ZSet, il n'en restera que les clés Pub/Sub et les noms de client.

### 18.7 Comptes (`INFO`)

`mem_external_bytes` / `mem_external_objects` (demandés, inchangés) ; nouveaux :
`mem_large_held_bytes` (granules alloués), `mem_large_dirty_bytes`,
`mem_large_released_bytes`, `mem_slab_held_bytes`, `mem_slab_live_bytes` ;
`mem_external_bg_thread` disparaît.

### 18.8 Ordre

1. Tas de granules + tests (modèle aléatoire, invariants de fusion) ;
2. slabs + tests ;
3. `external` branché dessus, `tikv-jemalloc-sys` retiré ;
4. rendu par `release_step` ; mesure du scénario du §13.2 (512 Mo, −50 %, −90 %) et des
   valeurs de 64 Kio ;
5. `INFO`, docs.

### 18.9 Fait (2026-10-26) et mesures

`radixox-lib/src/large.rs` (tas TLSF + slabs, tests contre un modèle aléatoire avec
vérification des invariants), branché sous `raw_alloc::external` ; `tikv-jemalloc-sys`
retiré ; rendu appelé par le minuteur `MemRelease` de la boucle avec celui du pool.
`mem_large_held_bytes` compte aussi les granules des slabs.

Serveur, mêmes chargements que le §18.1 :

| phase | jemalloc | allocateur RadixOx |
|---|---|---|
| 1M UUID + 1000 ZSet × 1000 | 239 Mo | 239–244 Mo (slabs des membres : 24 Mo pour 21 demandés) |
| + 2000 strings de 64 Kio | 405 Mo | **377 Mo** (68 Kio par objet au lieu de 80) |
| DEL d'une sur deux, t+12 s | — | **314 Mo** : 66,4 Mo rendus, 0 sale restant |

Reste hors de l'allocateur : glibc pour les ZSet (`BTreeSet` + `HashMap`, ~59 Mo par
million de membres : disparaît avec le nouveau ZSet), les listes (`VecDeque`), et les
structures du serveur (~5 Mo fixes : anneaux, connexions, tampons).

Grandes valeurs seules (scénario du §13.2), 3000 strings de taille normale N(160 Kio,
32 Kio) bornée à [64, 256] Kio, 469 Mo vivants, même serveur, `RADIXOX_MEMORY_DECAY` = 10 s :

| phase | vivants | jemalloc (`background_thread`) | allocateur RadixOx |
|---|---|---|---|
| plein | 469 | 549 | **489** |
| −50 %, t+0 | 233 | 548 | 493 (decay : rien rendu) |
| −50 %, t+12 s | 233 | 440 | **255** |
| −90 % du reste, t+12 s | 23 | 51 | **42** |
| rechargé | 469 | 522 | **497** |

Plein : +4 % sur les vivants (arrondi ≤ 4 Kio par objet) contre +17 %. Après decay, tout
le libéré est rendu (vivants + 22 Mo) ; jemalloc rend progressivement (courbe de decay) et
tient encore 207 Mo de plus à t+12 s.

### 18.10 Ce qui reste dans glibc (2026-10-26)

Build de mesure : `RUSTFLAGS="-C target-cpu=native --cfg radixox_heapcount"
CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
CARGO_TARGET_DIR=target/heapcount cargo build --release -p radixox` ; `INFO` donne
`mem_heap_bytes` / `mem_heap_peak_bytes`, `RADIXOX_HEAP_TRACE=65536` la pile de chaque
allocation d'au moins 64 Kio (agrégée par `scripts/heap_sites.py`).

- **Fixe, 4,8 Mo** : tables `outs` (1,9 Mo, `uring/core.rs:606`) et `ins` (0,84 Mo, :605),
  un emplacement par connexion possible ; le reste en petits objets. Une connexion en usage :
  ~50 o de plus.
- **`KEYS *` sur 1M clés : pic de 87 Mo** — réponse construite dans le `Vec` du job par
  doublements (`exec/jobs.rs:84`, 11,5 Mo au dernier) puis recopiée dans le tampon de
  sortie (`uring/core.rs:484`, 8,2 Mo) ; la réponse elle-même fait ~44 Mo.
- **AOF** : tampon d'écriture de la base, 10 Mo (`exec/persist.rs:109`) ; tranches du
  journal de ~70 Ko (`exec/journal.rs:344`).
- Tampons de sortie des connexions : +0,6 Mo au pic d'un chargement pipeliné.
- Données : ZSet 59 o/membre (nouveau ZSet), Pub/Sub ~240 o/abonné, List (`VecDeque`).

Pistes : KEYS écrit directement dans le tampon de sortie ; nouveau ZSet ; à décider, un
`#[global_allocator]` sur l'allocateur de RadixOx (repli glibc hors du thread métier).

(Le `--cfg radixox_heapcount` de cette mesure n'existe plus : depuis §18.12, `INFO` compte
toujours le tas, et `RADIXOX_HEAP_TRACE` marche sur toute build.)

### 18.11 Grosses réponses : `BigBuf` (KEYS, 2026-10-26)

`radixox-lib/src/big_buf.rs` : tampon sur un mapping à lui (`MAP_NORESERVE`,
`MADV_HUGEPAGE`), grandi par `mremap` (le noyau déplace les entrées de table de pages,
aucune copie des données), rendu par `munmap` à la destruction ; `INFO` :
`mem_bigbuf_bytes`. Le KEYS écrit sa réponse dedans en une passe (en-tête `*N\r\n` dans la
place réservée en tête, comme avant). À `unpark`, si `out` est vide et que rien n'est
retenu par l'AOF, la connexion envoie directement depuis ce tampon (`ConnOut::big`, avant
tout ce qui arrive ensuite dans `out`, envois partiels compris) ; sinon, copie dans `out`
comme avant.

Pourquoi pas un mode « réponse en blocs chaînés » : en RESP2 l'en-tête `*N` précède la
première clé, donc la réponse est tenue en entier jusqu'à la fin du parcours de toute
façon ; et des références aux clés (8–16 o) ne survivent pas aux tranches (règle d'or :
split, suppression, `drop_front`, GC, compactage).

`KEYS *` sur 1M UUID (réponse ~44 Mo) : pic glibc 91,9 → 5,9 Mo (inchangé par le KEYS) ;
pic de RSS = 145 + 43 Mo, retour à 147 Mo dès l'envoi fini.

### 18.12 Allocateur global (2026-10-27)

Le binaire déclare `#[global_allocator] RxAlloc` (`radixox-lib/src/raw_alloc.rs`,
`heap`) : tout le tas Rust du processus (`Vec`, `Box`, `String`, tampons, tables) va au
tas de `large` (§18.4, §18.6). mimalloc et jemalloc ne sont plus des dépendances.

- **Route** (`large::Route::of(size, align)`) : alignement ≤ 8 et < 16 Kio → slab de la
  classe ; sinon, taille arrondie à l'alignement, et une classe **multiple** de
  l'alignement le sert (ses emplacements sont à des multiples de sa taille depuis un
  début de slab aligné sur 4 Kio) ; sinon une suite de granules (alignée sur 4 Kio).
  Au-delà de 4 Kio d'alignement : la libc. `realloc` reste sur place si l'ancienne et la
  nouvelle taille ont la même route, sinon copie.
- **Réentrance** : toute entrée dans le tas pose `BUSY`. Une allocation qui revient
  pendant ce temps (les `Vec` / `VecDeque` du tas lui-même, l'initialisation qui lit
  l'environnement) part dans la libc. Un bloc se rend là d'où il vient, reconnu à son
  adresse (`large::owns`, plage fixée à l'initialisation, lisible de tout thread).
- **Threads** : le tas sert le premier thread qui alloue (le thread principal ; identité =
  adresse d'un `thread_local!` constant, sans allocation). Un autre thread alloue dans la
  libc ; s'il rendait un bloc du tas, le processus s'arrête avec un message (jamais le
  cas : un seul thread métier, SQPOLL et io-wq sont des threads noyau).
- **Comptes** : `INFO` `mem_heap_bytes` / `mem_heap_peak_bytes` (octets demandés vivants
  dans le tas, hors arrondi de classe) dans toute build ; ~5,5 Mo au démarrage. Ces blocs
  comptent aussi dans `mem_large_*` / `mem_slab_*`. Le rendu au système des suites libres
  (§18.5) vaut pour eux.
- **Repli** : `--cfg radixox_sysalloc` (ASan) n'installe pas `RxAlloc` ; `radixox_nopool`
  passe les objets courts à la libc au lieu de mimalloc (les mesures avec ou sans pool
  d'avant le 2026-10-27 comparaient à mimalloc).

Mesures (débit compté côté serveur, pipeline 64 sauf mention, deux passes alternées
contre la glibc) : SET 4,01–4,08 contre 3,99–4,03 M/s ; GET 3,91–3,92 contre 3,93–3,94 ;
ZADD 1,17–1,20 contre 1,15–1,20 ; SET sans pipeline 293 contre 291–293 K/s ; HSET dans le
bruit (instructions de la glibc elle-même entre 4 635 et 4 763 par HSET selon le passage).
L'allocateur pèse ≤ 0,1 % des instructions d'un HSET : le serveur alloue rarement sur ses
chemins chauds. Les méthodes de `RxAlloc` ne sont pas `#[inline]` : sinon la LTO les recopie
à chaque `push`.

### 18.13 Plus rien chez la libc (2026-10-28)

Avant : `RxAlloc` repliait sur la libc (réentrance du tas, autre thread, alignement au-delà
de 4 Kio, plage pleine), et les `malloc` de la libc elle-même et du C lié (zstd) n'étaient
comptés nulle part. Une borne stricte de la mémoire (« 2 Gio, pas un octet de plus ») en
demande la fin.

- **Le binaire exporte `malloc`** & co. (`free`, `calloc`, `realloc`, `reallocarray`,
  `aligned_alloc`, `memalign`, `posix_memalign`, `valloc`, `pvalloc`,
  `malloc_usable_size` : `src/bin/uringloop.rs`, `raw_alloc::heap::c`). Vérifié par
  `nm -D` : ils sont dans la table dynamique, la glibc les prend à notre binaire. Seulement
  dans le binaire : les tests des crates gardent la libc.
- **`free` sans taille** : la route se retrouve depuis l'adresse. `owner[g]` vaut `NONE`
  au début de chaque suite du tas (posé à l'allocation), l'indice du slab dans ses
  granules : slab → taille de classe, sinon longueur de la suite dans l'étiquette.
- **Les tables du tas ne passent plus par l'allocateur global** : la file des suites sales,
  les slabs et leurs indices libres sont des `MapArr` (mapping `MAP_NORESERVE` à capacité
  bornée, `MADV_NOHUGEPAGE` : sous THP `always`, chaque table prenait 2 Mio dès sa première
  case, mesuré 12 Mo). La compaction de la file se fait sur place, en deux passes, avec une
  table par granule (`last`). L'initialisation lit l'environnement par `getenv`, sans
  allouer. Plus de réentrance.
- **Ce que le tas ne sert pas part en mapping direct** (`raw_alloc::direct`) : un `mmap` par
  bloc, en-tête `[MAGIC, base, len]` juste avant les données, de tout thread. Autre thread,
  alignement au-delà de 4 Kio, plage pleine. Plage refusée au démarrage : on retente en la
  divisant par deux jusqu'à 1 Gio, puis tout passe en direct. `INFO` :
  `mem_direct_bytes` (remplace `mem_libc_bytes`), compté dans `mem_tracked_bytes`.
- **`calloc` et `alloc_zeroed` n'écrivent pas les pages neuves** : une suite neuve
  (au-dessus de `top`) ou propre (rendue par `MADV_DONTNEED`) est déjà à zéro ; seul un
  emplacement de slab ou une suite sale est remis à zéro.
- Mesuré (jeu de `redis-benchmark`, depuis un répertoire vide) : non compté 0,2 Mo à vide
  et 3,05 Mo chargé, contre 0,2 et 3,16 Mo avant ; `mem_direct_bytes` = 0.
  `tests/memory.rs` l'exige.
- Test : `raw_alloc::tests::c_api_roundtrip` (toutes les fonctions, zéro après
  réutilisation, alignements jusqu'à 1 Mio, autre thread, tout rendu).
- **Binaire statique** (`--target x86_64-unknown-linux-musl`) : static-pie de 2,6 Mo,
  aucune bibliothèque partagée, démarre sous `env -i`. Notre `malloc` remplace celui de
  musl (vérifié par `nm` sur une build avec symboles) ; musl ne garde que son allocateur
  interne `__simple_malloc` pour ses propres usages rares. Mesuré : non compté 0,1 Mo à
  vide, 2,97 Mo chargé ; save zstd OK.

### 18.14 Huge pages à cheval et HiSlab intégré (2026-10-28)

Après §18.13, il restait 3,05 Mo non comptés chargé (0,2 Mo à vide). Ce n'était pas une
région oubliée :

- **Cause** : les 7 HiSlab (`memmap2::map_anon`, tailles non multiples de 2 Mio) sont
  collés par le noyau en une VMA. Sous THP `always`, la première écriture au début d'un
  slab prend une page de 2 Mio **alignée**, qui commence donc avant lui, dans la fin
  inutilisée du voisin. `resident_bytes` mesurait de `base` à la fin touchée : la part
  avant `base` n'était à personne. Slab des en-têtes de ZSet : 40 o écrits, 716 Ko comptés,
  ~1,3 Mo hors compte ; List : 16 o, 592 Ko, ~1,45 Mo. Vérifié par groupes de VMA :
  `MAP_NORESERVE` (pool, `large`, poignées) exact à 16 Ko près, tout l'écart chez les
  HiSlab.
- **Correctif** : réservation des HiSlab alignée et dimensionnée sur 2 Mio (une page ne
  chevauche plus deux slabs) ; `resident::region` mesure aussi la fin de chaque réservation
  après sa dernière frontière de 2 Mio (défense pour les autres régions). Mesuré : non
  compté 0,2 Mo à vide **et** chargé. `tests/memory.rs` exige < 1 Mo (avant : 6).
- Coût visible : un slab d'en-têtes presque vide affiche sa huge page entière (2 Mio).
  C'était déjà résident, désormais compté. Piste : `MADV_NOHUGEPAGE` tant qu'un slab est
  petit.
- **hislab intégré** dans `radixox-lib/src/hislab/` (seuls utilisateurs publiés : oxidart et
  valart) et réduit : plus de `memmap2` ni de `rand`, plus de `BufferSlab`, de tirages
  `random_occupied*`, d'itérateurs et `retain` de tags. `random_tagged(below)` prend une
  fonction de tirage et ne fait plus d'allocation (avant : un `Vec` par tirage, sur le
  chemin de l'évicteur TTL). Les versions publiées restent sur crates.io, sans suite.

## 19. Objets à poignée (2026-10-26 ; implémenté le 2026-10-27, `radixox-lib/src/handle.rs`)

**But.** Un objet référencé par **plusieurs** structures (membre de ZSet : index + B+tree,
ANALYSE_ART_UNIFIE.md §13.4) reste déplaçable par le GC, sans parcourir ces structures et
sans `rc` partagé (`rc > 1` = épinglé). Les structures gardent une **poignée** `u32` ; une
table dense donne l'adresse ; l'objet connaît sa poignée (pointeur de retour). Ce n'est pas
un GC traçant : la propriété reste explicite (ZREM libère) ; c'est un relocateur.

### 19.1 Table

- Plage `mmap` à elle, `MAP_NORESERVE`, **5 o par poignée** (depuis le 2026-12-14, 8
  avant) ; `RADIXOX_HANDLES_MAX` (défaut 2^28 poignées, 1,25 Gio virtuels). Case de 40
  bits, lue par 8 o non alignés masqués (3 o de marge au bout) :
  - `…00` : objet du pool, `(adresse − base du pool) / 2` dans les 38 bits hauts (plage
    encodable : 512 Gio ; au-delà, l'objet passe par la table annexe) ;
  - `…10` : objet externe (plus de 2 Kio, pool plein ou absent), rang dans une **table
    annexe** d'adresses complètes (`u64`, `mmap` à elle, liste libre intrusive) ;
  - `…1` : case libre, `poignée suivante` dans les bits hauts.
  Une case sur ~13 chevauche deux lignes de cache : `handle::prefetch_slot` précharge
  alors les deux.
- Allocation : tête de liste, sinon sommet. Libération : en tête de liste (et la case
  annexe rendue si l'objet était externe).
- Seuls l'allocation, la libération et le GC écrivent la table ; lire un objet = une
  lecture de case puis l'objet.

### 19.2 Objets

- Curseurs dédiés du pool (`HANDLED`, `HANDLED_SURVIVOR`) : leurs blocs ne contiennent que
  des objets à poignée, donc se parcourent.
- En-tête de 6 o : `[longueur u16 : bit 15 = mort][poignée u32]`, puis les octets ; granule
  de 2 o comme le reste du pool.
- **Bump seul, objets ≤ 2 Kio** (`MEDIUM`) : la fenêtre Best-Fit des objets moyens place
  depuis le haut du bloc, ce qui casserait le parcours. Un objet à poignée plus grand va
  dans l'allocateur des grands objets (§18 ; en-tête `[longueur u32][poignée u32]`), que le
  GC ne déplace pas.
- Libérer : bit « mort » dans l'en-tête (la longueur reste, pour sauter l'objet), compte
  du bloc décrémenté comme pour tout objet du pool (recul du sommet si c'était le
  dernier) ; la poignée retourne à la liste libre.
- Fin de remplissage de chaque bloc à poignée : un `u16` par bloc (en granules), tenu à la
  fermeture du curseur, borne du parcours.

### 19.3 Évacuation

Pour un bloc marqué de la classe à poignée (la passe du GC décide quels blocs, §16.6) : on
parcourt le bloc de son début à sa fin de remplissage ; pour chaque objet vivant : copie
au curseur `HANDLED_SURVIVOR`, `table[poignée] = nouvelle adresse`, ancien rendu. Aucune
structure n'est visitée : le coût est celui du bloc, pas de la base. Tranches bornées en
octets copiés, comme le reste du GC.

### 19.4 Save

- Les images de save gardent des poignées, pas des adresses ; l'écriture lit l'objet par
  sa poignée au moment où elle l'écrit. Le GC peut donc déplacer pendant une save.
- Un objet libéré pendant une save attend la fin de la save (liste différée de poignées),
  pour que la poignée d'une image reste valide.

### 19.5 Coût et comptes

- Par objet : 4 o (poignée dans l'en-tête) + 8 o (case) ; chaque structure qui le
  référence garde 4 o au lieu d'un pointeur de 8 (net à peu près nul dès deux références).
- Lecture des octets : une lecture dépendante de plus (case), à précharger dans les
  chaînes AMAC (ANALYSE_ART_UNIFIE.md §13.6).
- `INFO` : `mem_handles_live`, `mem_handles_table_bytes`, plus les octets du pool déjà
  comptés.

### 19.6 Tests (avant tout usage)

Modèle aléatoire : allouer, libérer, évacuer des blocs marqués ; après chaque étape, chaque
case vivante pointe vers un objet dont l'en-tête porte cette poignée, chaque objet vivant
d'un bloc à poignée est pointé par sa case, les octets sont intacts, les comptes du pool
justes.

### 19.7 Implémentation (2026-10-27)

- Pool : curseurs `HANDLED` / `HANDLED_SURVIVOR`, bitmap « bloc à poignée » et fin de
  remplissage (`u16` par bloc, écrite à la fermeture du curseur) ; le bitmap s'efface quand
  le bloc est rendu. `Pool::evacuate_handled` parcourt les blocs marqués de la liste du
  pool, un bloc à la fois, et marque « mort » l'ancien en-tête avant de le rendre (un bloc
  évacué à moitié, plage pleine, reste parcourable).
- GC : phase `Handled` en dernier dans `GcPass` (`at` = rang dans la liste des blocs
  marqués), après la phase `ZSets` (blocs des petites formes).
- Forme lue à l'adresse : dans la plage du pool, en-tête `[u16][u32]` ; sinon (membre de
  plus de 2 042 o, pool plein ou désactivé) externe `[u32 longueur][u32 poignée]`.
- Table pleine : `None` jusqu'à la commande, qui répond `OOM`.
- `INFO` : `mem_handles_live`, `mem_handles_table_bytes`.
- La liste différée pendant une save (§19.4) n'est pas encore faite : la save écrit encore
  les ZSet d'un bloc au `begin` (ANALYSE_ART_UNIFIE §13.12).

## 20. Contrôle des mappings et huge pages (2026-12-06, conception)

Rien d'implémenté. Décisions et pistes de la session du 2026-12-06 (audit des connexions).

### 20.1 Ce que le noyau fait sans qu'on le demande

- Machine de dev : THP `always`, `defrag` `defer+madvise`, `khugepaged/max_ptes_none` 511, mTHP
  (16 Kio à 1 Mio) à `never`, seule la taille 2 Mio active (`inherit`). Arch, CachyOS et RHEL
  sont en `always` par défaut ; Debian et Ubuntu en `madvise`.
- En `always`, toute plage anonyme non marquée peut recevoir une huge page à la faute **ou
  plus tard par khugepaged** ; avec `max_ptes_none` 511, une seule page de 4 Kio touchée dans
  une zone de 2 Mio suffit à la faire monter à 2 Mio résidents.
- `MADV_NOHUGEPAGE` (drapeau `VM_NOHUGEPAGE` de la VMA) interdit la faute en huge page,
  khugepaged et les mTHP ; `MADV_COLLAPSE` le respecte aussi. Il vaut pour la plage telle
  qu'elle est au moment de l'appel : à poser juste après le `mmap`, avant toute écriture.
- `madvise` vaut sur toute sous-plage alignée sur 4 Kio : une réservation peut avoir des
  sections en 2 Mio et d'autres en 4 Kio (la VMA est découpée). Une section huge doit être
  alignée sur 2 Mio, début et fin. Passer de huge à 4 Kio ne casse pas les huge pages déjà
  en place.
- **`defrag` `defer+madvise`** : une faute dans une plage `MADV_HUGEPAGE` sans page de 2 Mio
  libre fait un **compactage synchrone** dans la faute, sur le thread métier. C'est déjà le cas
  du pool, de HiSlab et de `BigBuf` : source possible de p99.99 jamais mesurée (§20.4).

### 20.2 Prendre le contrôle en amont

- **`prctl(PR_SET_THP_DISABLE, 1, PR_THP_DISABLE_EXCEPT_ADVISED)`** au démarrage : le
  processus se comporte comme en `madvise` quel que soit le réglage système ; aucune plage
  ne reçoit de huge page sans `MADV_HUGEPAGE` explicite (libc, pile, anneaux io_uring
  compris). Constante présente dans les en-têtes de la machine (`linux/prctl.h`) ; version
  du noyau qui l'a fusionnée à vérifier (série de 2025, man-pages 6.18). Repli sur un noyau
  plus ancien (`EINVAL`, cible ≥ 6.12) : `MADV_NOHUGEPAGE` explicite sur tout ce qui n'est
  pas voulu en huge.
- Journaliser au démarrage la politique THP (`enabled`, `defrag`, `max_ptes_none`).
- `INFO` : `AnonHugePages` de `/proc/self/smaps_rollup` et les compteurs THP de
  `/proc/vmstat` (`thp_fault_alloc`, `thp_fault_fallback`, `thp_collapse_alloc`,
  `compact_stall` ; système, pas par processus) ; `tests/memory.rs` : `smaps_rollup` contre
  le registre des pages.
- Autres leviers : `MAP_NORESERVE` (réserver sans engager), `MAP_FIXED_NOREPLACE`,
  `MADV_POPULATE_WRITE` (5.14, préfaute sans écrire), `MADV_GUARD_INSTALL` (pages de garde
  sans découper la VMA), `MAP_HUGETLB` (pool hugetlbfs réservé par l'admin : 2 Mio garantis,
  sans compactage ; écarté tant qu'il faut une config système).

### 20.3 `Region` : 4 Kio au départ, promotion dynamique

Décidé (utilisateur, 2026-12-06) : **promotion dynamique**. Une région (réservation virtuelle
large, `MADV_NOHUGEPAGE` au départ) passe en huge chaque zone de 2 Mio alignée
**entièrement remplie** : même résident qu'en 4 Kio, une entrée de TLB au lieu de 512 ; la
dernière zone, partielle, ne gaspille rien.

- La faute reste en 4 Kio : jamais de compactage sur le thread métier.
- Promotion : `MADV_HUGEPAGE` puis `MADV_COLLAPSE` sur la zone pleine, **envoyés par
  io_uring** (`IORING_OP_MADVISE`) : `io_madvise_prep` force toujours l'asynchrone
  (`REQ_F_FORCE_ASYNC`), l'appel `do_madvise` tourne dans un worker io-wq du noyau ; aucune
  restriction sur la valeur d'advice côté io_uring. Le compactage et la copie de 2 Mio se font
  hors du thread métier. **À mesurer** : attente du thread métier s'il touche la zone pendant
  la fusion (verrous de la VMA / des tables de pages ; ordre de grandeur attendu : la copie,
  ~100 µs).
- Variante « service de fond » : `MADV_POPULATE_WRITE` par io_uring sur la zone suivante,
  marquée huge, pour l'avoir résidente avant d'y arriver ; coûte jusqu'à 2 Mio d'avance,
  réservé aux régions déjà grandes.
- Registre des pages : une zone compte selon son état (pleine : 2 Mio dans les deux cas).
- Utilisateurs, dans l'ordre : table des connexions `ins` / `outs` (`VirtualVec`, 64 K slots
  réservés, ~24 Mo virtuels, 368 o par slot mesurés le 2026-12-06 : 96 + 272) ; table des
  curseurs SCAN (`Cursors::slots`, bornée par `max` = 65 536) ; arène FIFO du journal ;
  **HiSlab** (aujourd'hui une huge page dès le premier nœud par slab, ~14 Mo minimum pour une
  base presque vide), chantier mesuré à part (A/B débit et résident d'une petite base).
- Base existante : `MapArr` (`radixox-lib/src/large.rs:105`).
- **Fait (2026-12-06)** : `radixox_lib::virtual_vec::VirtualVec<T>` (réservation, pages de
  4 Kio comptées au registre avant écriture, `release` des pages entières au-delà de la
  longueur, éléments jamais déplacés ; pas encore de promotion en 2 Mio) ; table des
  connexions `conn::Slots` dessus (RUNTIME_ARCH §4.3). Démarrage, 10 000 slots, binaire
  sans libc : résident anonyme 12,7 → 9,9 Mo, registre des pages 23,5 → 19,7 Mo. Reste :
  curseurs SCAN, arène FIFO du journal, HiSlab, promotion.

### 20.4 À investiguer : p99.99, lectures ou écritures ?

Hypothèse : les fautes de page n'arrivent qu'à la première écriture d'une page neuve
(croissance d'une slab, page neuve du pool), donc la queue de latence liée au compactage
serait côté écritures. Les lectures peuvent aussi attendre une fusion khugepaged en cours
sur leur zone, ou les invalidations de TLB après un rendu de pages (`MADV_DONTNEED`).
Mesure à faire : p99.99 d'une charge en lecture seule sur base préchargée contre une charge
d'écriture en croissance, deltas de `/proc/vmstat` (`thp_fault_alloc`, `compact_stall`,
`thp_collapse_alloc`) pendant la fenêtre ; corréler les pics.

**Mesures du 2026-12-06** (`scripts/thp_bench.sh run`, af60817, `radixox-nostd` sur le CPU 0,
memtier 4 × 20 clients sur 2-5, 1 M clés de 100 o, THP `always` + `defrag` `defer+madvise`,
profil `performance`, un passage par cas : ordres de grandeur). Mémoire fragmentée par
`FRAGMENT_GB=15` (`scripts/thp_fragment.py` : 15 Gio pris, une page de 4 Kio sur deux rendue,
derniers blocs de 2 Mio pris en huge pages ; reste 10 Mio en blocs de 2 Mio libres).

| Cas | Phase | p1 : ops/s, p99.9 / p99.99 (ms) | p16 : ops/s, p99.9 / p99.99 (ms) | Noyau pendant la phase (p1) |
|---|---|---|---|---|
| non fragmentée (14 Gio de blocs libres) | croissance | 278 k, 0,48 / 0,79 | 2,41 M, 0,94 / 1,08 | 70 huge pages, 0 compactage |
| | lecture | 276 k, 0,42 / 0,78 | 2,41 M, 0,86 / 1,10 | rien |
| | réécriture | 277 k, 0,45 / 0,85 | 2,34 M, 0,91 / 1,15 | rien |
| fragmentée (passage 3) | croissance | 274 k, **1,13 / 2,51** | 2,39 M, 1,42 / 1,42 | **17 compactages synchrones**, 3 replis en 4 Kio, 11,6 k pages migrées, 55 k pages de cache reprises par kswapd |
| | lecture | 275 k, 0,42 / 0,79 | 2,37 M, 0,74 / 1,09 | rien |
| | réécriture | 274 k, 0,43 / 0,80 | 2,30 M, 0,90 / 1,27 | rien |

- **Hypothèse confirmée pour la croissance** : sans bloc de 2 Mio libre, les fautes en huge
  page des régions `MADV_HUGEPAGE` (pool, HiSlab) compactent sur le thread métier ; p99.99
  ×3 en p1 (0,79 → 2,51 ms), ×1,3 en p16 ; le débit ne bouge pas.
- **Lecture et réécriture sans croissance : pas d'effet** quand le noyau est calme. Un
  passage précédent (passage 2, même réglage) avait montré lecture p99.99 4,96 ms et
  réécriture 6,66 ms en p1, avec 31 huge pages allouées ailleurs dans le système pendant la
  lecture : activité de fond du noyau (kcompactd, kswapd) encore en cours après la
  croissance, **non reproduit** au passage 3. À confirmer avec plusieurs passages : les
  lectures peuvent pâtir de la migration de nos pages par le compactage de fond.
- Conséquence pour §20.3 : la faute en 4 Kio + promotion par `MADV_COLLAPSE` via io_uring
  retire ce coût du thread métier ; à mesurer avec le même script quand `Region` existera.
- Sans sudo, `defrag` n'a pas été varié (`thp_bench.sh defrag never|always` à lancer par
  l'utilisateur) ; `thp_bench.sh compact` (sudo) remet la mémoire en état.


## Petit Hash compact (2026-12-14)

`Tag::HashSmall` n'est plus un bloc de `SharedByte` mais un seul objet de structure
(`oxidart/src/packed.rs`) : en-tête de 8 o, puis une empreinte d'un octet, la longueur du
champ et celle de la valeur pour chaque entrée (tableaux de `cap` places, paliers 4 à 32),
puis les champs et valeurs bout à bout dans l'ordre d'insertion. Recherche : empreintes
comparées huit par huit (SWAR), un candidat vérifié par longueur et `memcmp`. Seuils : 32
champs, 255 o par champ ou valeur, 4 Kio de données ; au-delà, valart (sans retour). Les
lectures prêtent des `&[u8]` (`OxidArt::hash_ref`) et la réponse s'écrit depuis le bloc ;
HSET emprunte ses arguments au parse. Mesuré (`scripts/bench_big.sh`, section `types`, 3M
hashes de 5 champs) : 357 → 192 o par hash (Valkey 228), 1,52 → 2,05 M ops/s en pipeline 16.
Le Set (`SetSmall`, `small.rs`) garde l'ancien format.
