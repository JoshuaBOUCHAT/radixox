# SAVE_DESIGN — Save progressive (snapshot COW applicatif)

> État : conception validée le 2026-10-09, implémentation en cours.
> Lire avant de toucher à la persistance, à `oxidart/src/lib.rs` (mutations),
> à `valart/` ou à `radixox-lib/src/save_barrier.rs`.
> Remplace l'ancien format par nœud et l'undo-log de l'ancienne version d'`ARCHITECTURE.md`
> (avant le 2026-10-19) ; principes de fichier et de recovery : `ARCHITECTURE.md` §3.

## Reprise — état au 2026-10-10 (à lire en premier)

**Fait** (branche `custom_parser`) : étapes 1 à 8. `BGSAVE` écrit `RADIXOX_DIR/dump.rxd` (défaut `.`) : DFS par tranches de 512 nœuds, double buffer de 2 Mo, fichier unique avec pied crc32 (§5 « Fichier », §5quater « Étape 7 »). Commits : `ffe6d63` (fix famine du yield monoio), `886d792` (étape 7), `7536903` (fix SETNX/HINCRBY, hors save). Tous les tests passent (`cargo test --release -p oxidart`, `-p radixox-lib`, `-p radixox`).

**Étape 8 faite (2026-10-10)** : reload en masse au démarrage, voir §5 « Contiguïté des préfixes et reload en masse » et §5quater « Étape 8 ». Fix au passage : `persist` ressuscitait une clé expirée pas encore nettoyée.

**Ensuite, pour clore la save** : ~~commande `SAVE` synchrone~~ (fait, §5bis) ; ~~vidage par tranches de la liste différée valart~~ (fait, §2.B) ; ~~reload en flux~~ (fait, §5quater « Reload par fragments ») ; `rename` final via `std::fs` sur le thread de service (bloquant, à passer en io_uring) ; mémoire des images et de la liste différée dans `INFO` ; `hislab` en dépendance `path` (`oxidart/Cargo.toml`) à repasser sur une version publiée. Compression zstd par tranches faite (§5 « Compression », `RADIXOX_SAVE_ZSTD`) ; reste à la mesurer sur des valeurs réalistes.

**Saves automatiques : faites le 2026-10-20** (`exec/autosave.rs`, voir « Saves automatiques » plus bas). **Reporté jusqu'à la boucle io_uring maison (décision 2026-10-11)** : AOF (optionnel, fsync chaque seconde, base = snapshot + fin de journal ; voir l'analyse coût snapshot ∝ taille de la base / AOF ∝ débit d'écriture). Raison : sous monoio, ça ajouterait encore des tâches minuterie et des boucles d'attente, de la dette pour la migration. À porter vers la boucle maison, déjà dépendant de monoio : la tâche BGSAVE (`yield_now` entre tranches de DFS, de compression et de vidage), `write_loop` (écritures `write_all_at` en vol), la surveillance du signal d'arrêt (`resp_cmd/shutdown.rs`, sondage toutes les 20 ms), l'attente de fin de BGSAVE avant la save d'arrêt, le `SaveDone` d'UNLINK. Dans la boucle maison, tout ça devient des travaux avancés d'une tranche par tour (save, compression, vidage, évicteur), le signal via `signalfd` lu par io_uring.

**Pièges connus**
- **Yield sous monoio** : ne jamais écrire un `yield` à base de `cx.waker().wake_by_ref()` ; monoio remet alors la tâche en tête de file et elle affame les connexions. Utiliser `oxidart::async_command::yield_now` (réveil par micro-tâche). Détail et mesures : §5quater « BGSAVE minimal ».
- **Le curseur de save** se libère **avant** `finish_save` (il peut contenir des valeurs possédées).
- **`SET n 42` stocke une chaîne** ; seul `INCR`/`INCRBY` crée un `Value::Int`.

**Benchs** (`scripts/stress_save.sh`)
- Variables : `MODES="nosave save"`, `RUN_TIME` (s), `PIPELINE` (défaut 1), `RATIO` (défaut `1:4`), `SERVER=valkey`, `OUT_DIR` (le dump y est écrit ; prendre un tmpfs pour comparer à Valkey). Serveur sur CPU 0-1 sous `systemd-run --scope -p MemoryMax=4G`, memtier sur CPU 2-7, 1M clés de 100 B.
- Durée ≈ 2 × (load + `RUN_TIME` + ~2 s) ; viser < 30 s par lancement, l'annoncer avant. Écrire la sortie dans un fichier (`systemd-run` lancé dans un pipe a renvoyé des 143).
- Mémoire : le pic du scope (`journalctl --user | grep "run-p.*memory peak"`) compte parent + fils de fork une seule fois, **et le fichier dump s'il est en tmpfs**.
- Sans pipeline, 93 % du CPU serveur est du temps noyau (réseau) et memtier (4 threads) est probablement la limite : pour mesurer un gain serveur, utiliser `PIPELINE=32` ou un client plus fort.
- Les mesures sans pipeline faites avant `ffe6d63` sont faussées par la famine du yield.
- À faire un jour : comparaison avec Valkey sur 3–5M clés en forte écriture (CoW du fork), en relevant `MemoryMax`.

## 0. Vocabulaire

| Terme | Sens |
|---|---|
| **T0** | Instant du `begin` de la save. La **vue T0** est l'état de la base à cet instant, et c'est ce que le dump contient. |
| **Barrière** (`before_write`) | Appel placé juste avant toute modification ou libération d'un nœud. Si le nœud n'a pas encore été sérialisé, elle en fait une copie T0. |
| **Image** | Copie T0 d'un nœud, stockée dans une `BTreeMap<idx, image>`. Oxidart : copie de capture qui possède un clone de la valeur et une copie de la compression (voir §2.A). Valart : copie bit à bit sans refcount. |
| **Capture** | Création d'une image. Au plus une par nœud et par save. |
| **Bitset `intact`** | Copie du bitmap de présence HiSlab au T0 (`copy_occupancy`). Bit à 1 = présent à T0, ni modifié ni sérialisé. Sert aussi de dirty flag. |
| **Point de passage** | Seule fonction autorisée à donner un `&mut` sur un nœud, ou à le libérer. La barrière y est placée. |
| **Liste différée** | Pendant une save, **toute** clé/valeur qui sort d'un nœud valart et les **conteneurs Hash/Set supprimés** y sont mis de côté au lieu d'être détruits. Vidée à la fin de la save. |

## 1. Ce qui peut changer pendant une save

### Oxidart — `TaggedHiSlab<Node>` (64 B)
- Champs écrits dans le dump : `compression` (`CompactPath`, inline ≤ 7 octets sinon heap), `childs` (6 inline), `tag`+`val`, l'expiration dans `exp_and_radix`, `overflow_idx`.
- Champs **non écrits** (pas de barrière) : `parent_idx`, `parent_radix`, et le tag TTL de HiSlab (`map.tag`/`untag`).
- Hors du nœud mais modifiés sur place : `OverflowArena` (Vec + freelist) et `HugeOverflow` (HiSlab `thread_local`).
- Mutations : `set_internal`, `set_cond`, `split_node`, `create_node_with_val`, `push_child_idx`, `remove_child`, `try_recompress`, `del`, `deln`, `free_subtree_iterative`, `delete_node_inline` (expiration paresseuse dans `get`), `delete_node_for_eviction`, `expire`, `persist`, `get_or_create_hash`/`set`, `get_zset_mut`, `incrby` (via `node_value_mut`).
- Libérations (`map.remove`) : `del`, `free_subtree_iterative`, `try_recompress` (enfant absorbé), `delete_node_inline`, `delete_node_for_eviction`, `free_chunk` (UNLINK).
- Piège : `get_mut()` / `node_value_mut()` donnent un `&mut` même aux commandes qui ne font que lire (`hash_root`, `cmd_zcard`, `cmd_zscore`…).

### Valart — un seul `HiSlab<ValNode>` (128 B), partagé par les Hash et les Set
- Dans le nœud : entrées inline (`SharedByte` clé/valeur), bitmap et rang des enfants, pointeur `overflow` (bloc mimalloc modifié sur place : `push`, `remove`, `realloc`, `shrink_if_sparse`), `parent_or_card` (cardinalité sur la racine).
- Points de passage existants : `hash_node_mut`, `set_node_mut`, `free_hash_node`, `free_set_node`. L'allocation n'a pas besoin de barrière.
- Hors du slab : `hash_collisions` / `set_collisions` (`Vec<Vec<T>>`, quasi jamais utilisés).

### ZSet, List — `HiSlab` statiques, modifiés via `zset_mut` / `list_mut`.

### Compaction HiSlab, GC — pas encore implémentés. Compaction HiSlab gelée pendant une save (elle déplace des idx) ; le GC des `SharedByte` continue, sans barrière, en sautant valart (MEMORY_ARCH.md §8.5).

## 2. Protection

### A. Images

**Oxidart** — `NodeImage` autonome (`oxidart/src/save.rs`) :
```rust
struct NodeImage {
    compression: CompactPath,   // copie profonde
    tag: Tag,
    val: ValUnion,             // Bytes : clone (rc+1), droppé avec l'image ; Int : copie ; conteneurs : idx
    exp_and_radix: ExpAndRadix,
    childs_start: u32,         // enfants (inline + overflow + huge) aplatis
    childs_len: u32,           //   dans OxidSave::childs: Vec<(u8, u32)>
}
struct OxidSave { barrier: SaveBarrier<NodeImage>, childs: Vec<(u8, u32)>, t0: u64 }
```
- Règle : *modifier les enfants de X, c'est modifier X* (`push_child_idx` / `remove_child` passent par `node_mut(X)` avant de toucher l'overflow ; `remove_node` avant de libérer l'overflow). L'`OverflowArena` et la `HugeOverflow` n'ont ni bitset ni COW à elles : pour un nœud intact, la save les lit dans l'arena vivante (inchangée depuis T0).
- Enfants aplatis plutôt que copies d'`Overflow`/`HugeOverflow` avec index réécrits (décision 2026-10-10) : plus simple, pas d'allocation par capture (un seul `Vec` réutilisé, vidé à `finish`), lecture triviale côté parcours.
- **Drop d'une image oxidart** : jamais converti en `Node` (son `Drop` détruirait le conteneur). `NodeImage::drop` : si `tag == Bytes` → drop du clone ; la compression se droppe seule ; tout autre tag → rien.

**Valart** — `ManuallyDrop<ValNode>` bit à bit, **sans toucher aux refcounts** (jusqu'à 6 entrées inline + un bloc overflow de 255, trop de sauts mémoire). Le bloc overflow est copié (`mi_malloc` + memcpy, allocation propre car c'est un pointeur et sa taille varie) et l'image pointe sur la copie ; la copie est libérée avec l'image. La save utilise les mêmes accesseurs (`key`, `val`, `child`) sur l'image que sur un nœud vivant. Implémenté : `enum ValNodeImage { Hash(ManuallyDrop<HashNode>), Set(ManuallyDrop<SetNode>) }`, `HashNode::image_copy` / `free_image`, `HashOverflow::shallow_copy` / `free_shallow` (idem Set).

`SaveBarrier::before_write(idx, || image)` reçoit une closure de construction.

### B. Liste différée (valart) et drop différé des conteneurs
Côté valart (images sans refcount), pendant une save, **rien de ce qui sort d'un nœud n'est détruit** :
```rust
deferred_bytes: Vec<SharedByte>,        // via ValTrees::dispose (HDEL, SREM, SPOP, HSET qui écrase)
deferred_drops: Vec<(NodeType, u32)>,   // hash_drop / set_drop pendant une save
```
- **Pas de bitset `captured`** (décision 2026-10-10, prouvée sous ASan) : la règle « on ne diffère que ce qui sort d'un nœud capturé » est fausse. HDEL/SREM font remonter une entrée d'une feuille (capturée, image qui la référence) vers un ancêtre déjà sérialisé (donc non capturé) ; une suppression depuis l'ancêtre la détruirait alors que l'image de la feuille n'est pas encore lue. Test `valart::hash::tests::save_entries_moved_up_then_removed` (use-after-free sous ASan avec l'ancienne règle). Coût : 8 octets par entrée supprimée pendant la save.
- Les nœuds libérés hors `hash_drop`/`set_drop` sont toujours vides (ni entrée, ni overflow) : la barrière les capture, rien d'autre à différer.
- **Un `take` consomme le nœud en entier** : le parcours copie la liste de tous ses enfants (idx), le pointeur de valeur et la compression. Ensuite le nœud ne concerne plus la save.
- **Aucun pointeur brut ne survit à une pause** : avant de rendre la main, le parcours termine le nœud en cours (sérialise sa valeur). Seuls des idx restent dans la pile, valides grâce au COW.
- La liste différée est vidée **après** la save, par tranches (fait 2026-10-10) : `end_save` ferme la barrière, puis `drain_deferred(budget)` détruit les valeurs et les conteneurs différés (destruction de conteneur reprenable, `*_drop_step` avec une pile d'idx ; coût 1 par nœud + 1 par entrée, un nœud toujours en entier). Côté serveur, la tâche BGSAVE vide la liste avec `SAVE_TRANCHE_BUDGET` et un `yield` entre deux tranches, avant de libérer l'emplacement de save : un nouveau BGSAVE attend la fin du vidage (`begin_save` vide quand même d'un coup ce qui resterait, par sécurité). `finish_save` = `end_save` + vidage complet, pour les tests et les appels synchrones.
- Hors save : comportement normal, aucun coût.
- Un conteneur supprimé pendant la save n'est pas détruit, donc ses nœuds valart restent intacts : pas de capture en masse.
- Valart est un `static` global : sa `SaveBarrier<ValNodeImage>` est un champ de `ValTrees`. Deux saves ne se chevauchent jamais (assertion).

À adapter :
1. **Variantes sans valeur de retour** (`del()`, `hash_remove`, `set_remove`…) : DEL/HDEL/SREM n'ont besoin que d'un compteur (on évite de ramener la valeur en cache, même hors save). Côté valart, la valeur sortie d'un nœud capturé part alors directement dans la liste différée. Les commandes qui ont besoin de l'ancienne valeur (GETDEL, SPOP, GETSET) la `clone()`.
2. **`drop_raw` sur un Hash/Set pendant une save** → `Deferred::Container` au lieu de `hash_drop` / `set_drop`.
3. Côté oxidart, rien d'autre : la valeur est tenue par le clone de l'image, la compression par sa copie profonde.

### C. Pendant une save, on limite les modifications
- **Les lectures ne modifient rien** : une clé expirée est renvoyée absente sans supprimer le nœud. Elle sera nettoyée après.
- **L'évicteur TTL est en pause.**
- Les getters gardent `&mut self` : hors save, une lecture qui trouve une clé expirée la supprime et recompresse ; pendant une save, elle renvoie seulement « absent ». Les commandes qui ne font que lire (`hash_root`, `cmd_zcard`, `cmd_zscore`…) lisent la valeur par référence après avoir trouvé le nœud, sans demander de `NodeValMut` (qui passerait par `node_mut` et déclencherait une capture).

### D. ZSet (v3, 2026-10-27) et List (v1)
**ZSet : progressif, derrière la barrière** (`oxidart/src/zset/save.rs`). Le ZSet est écrit
dans l'enregistrement de sa clé (format v3 : cardinal T0 puis `(score f64, membre)` dans
l'ordre), par le DFS, en flux (`Container::ZSet`, budget 1 par feuille + 1 par entrée) :
- en-têtes (slab des ZSet) : `SaveBarrier<ZImage>`, point de passage `zset_mut` ; image =
  copie profonde du bloc (petite forme) ou en-tête du B+tree (grande) ;
- feuilles du B+tree : `SaveBarrier<Leaf>`, points de passage `leaf_mut` / `free_leaf` ; la
  save suit le chaînage T0 des feuilles ; nœuds internes et index jamais lus (reconstruits
  au rechargement, feuilles pleines par `from_sorted`), donc sans barrière ;
- listes différées : poignées libérées (ZREM) et ZSet supprimés pendant la save, vidées
  par `drain_deferred` ; la libération par tranches des grands ZSet (`zset::lazy`) est
  gelée pendant une save (comme UNLINK, §F) ;
- le GC continue : les images gardent des poignées, la save lit l'en-tête vivant d'un ZSet
  intact (bloc déplacé compris).
Mesuré (1 M membres, serveur release) : PING max 0,87 ms pendant le BGSAVE (avant : 340 ms
de boucle bloquée au `begin`). Lecture des dumps v1 / v2 (section ZSet du début) gardée.

**Rechargement d'un grand ZSet sans transitoire (2026-10-29).** Le rechargement de l'index
YCSB (`_indices`, 5 M membres) montait à 2094 Mo pour 1475 au repos (+42 %) : (1) tous les
membres copiés en `SharedByte` dans un `Vec` sans capacité, avant `from_sorted` ; (2) surtout,
la vérification du condensé du pied **matérialisait** le ZSet (`value_from_raw_ref` : copie
profonde, 5 M poignées, arbre et index neufs) le temps d'une somme. Désormais : au-delà de
`MAX_MEMBERS`, `zset_large` (`load.rs`) lit chaque membre emprunté à la fenêtre
(`bytes_ref`), crée sa poignée et l'envoie droit dans `BTree::from_sorted` par un itérateur
qui lit le flux (ordre vérifié contre le membre précédent ; en cas d'erreur, arbre partiel
et poignées rendus) ; l'index est rempli en parcourant les feuilles (`ZLarge::from_tree`) ;
le condensé lit ZSet et List en place (`digest.rs`, `raw_terms`). YCSB 5 M : pic du
rechargement 2094 → 1377 Mo (= régime établi), durée 4,4 → 3,0 s, RSS au repos 1475 → 1376 Mo
(table des poignées 82 → 42 Mo). Mesure en processus : `oxidart/examples/zset_reload.rs`.

**List (v4, 2026-10-27) : CoW, derrière la barrière** (`oxidart/src/list/save.rs`,
ANALYSE_ART_UNIFIE.md §14.4). Écrite dans l'enregistrement de sa clé (cardinal T0 puis
éléments dans l'ordre), en flux (`Container::List`, budget 1 par bloc + 1 par élément) :
- en-têtes (slab des List) : `SaveBarrier<List>`, points de passage `list_mut` /
  `free_list` ; image = l'en-tête (`first`, `len`) ;
- blocs : `SaveBarrier<BlockImage>`, points de passage `block_mut` / `free_block` ; image =
  bloc suivant + valeurs vivantes **clonées** (rc + 1 : le GC les épingle, une valeur
  retirée pendant la save reste lisible par l'image, sans liste différée de valeurs) ;
- une List supprimée pendant la save garde ses blocs (liste différée, rendue par tranches
  après) ; la libération par tranches des grandes List (`list::lazy`) est gelée.
Au `begin` : deux copies de bitmap, rien d'autre. Dumps v1 à v3 (List dans la section du
début) toujours lus.

Historique (ZSet v1, 2026-10-21) :
Sérialisés **intégralement au `begin`**, de façon bloquante, dans une section du fichier indexée par idx de slab. L'enregistrement d'une clé ZSet/List référence cet idx T0. Pas de barrière sur leurs slabs.

**Coût mesuré (2026-10-21)** : 340 ms de boucle bloquée au `begin` pour un ZSet d'1 M membres
(crc des petits morceaux 31 %, encodage 20 %, zstd ~22 %), linéaire. YCSB crée un ZSet
`_indices` d'un membre par clé : à 5 M clés, une réécriture AOF bloque ~1,5 s (max mesuré
1,566 s), et le buffer de la section reste en mémoire toute la save. Sans ZSet ni List, le
`begin` prend 19 µs (1 M clés String). Corrigé par la v3 ci-dessus.

### E. Buckets de collision valart
Copiés intégralement au T0 (rarissimes), **en profondeur** (clones rc+1) : ils sont modifiés et droppés sans barrière ni liste différée. Fait : `CollisionBuckets::snapshot_t0` au `begin_save`, `get_t0` dans les parcours T0, `clear_t0` à `finish_save`.

### F. UNLINK
- Avant chaque `free_chunk`, `deln_async` regarde si une save est active ; si oui, il **attend un waker** enregistré dans la barrière. `finish` réveille tous les wakers et les libérations reprennent.
- La coupe (`remove_child` sur le parent) passe par la barrière comme toute mutation : une seule capture. Coupe pendant la save → le sous-arbre reste visible via l'image du parent et il est dumpé (il existait à T0). Coupe avant T0 → inaccessible depuis la racine T0, jamais parcouru.
- Les nœuds du sous-arbre ne sont pas touchés tant que la save tourne : pas de capture en masse, pas d'époque, pas de `forget`.
- Coût accepté : un UNLINK lancé pendant une save répond à la fin de la save (le compte se fait pendant la libération).

## 3. Barrières

| Slab | Barrière | Points de passage |
|---|---|---|
| Oxidart `Node` | `SaveBarrier<NodeImage>` | `node_mut(idx)` / `try_node_mut(idx)`, `remove_node(idx)` (modifier l'overflow d'un nœud = appeler `node_mut` sur lui avant ; `remove_node` avant de libérer son overflow) |
| Valart `ValNode` | `SaveBarrier<ValNodeImage>` (une seule pour Hash et Set) | `hash_node_mut`, `set_node_mut`, `free_hash_node`, `free_set_node` |
| Collisions valart | aucune | copie au T0 |
| ZSet (en-têtes, feuilles du B+tree) | `SaveBarrier<ZImage>`, `SaveBarrier<Leaf>` | `zset_mut`, `leaf_mut`, `free_leaf` (§D) |
| List | en-têtes + blocs (images clonées) | flux, CoW (v4) |

Audit : plus aucun `map.get_mut`, `map.remove` ou `nodes.get_unchecked_mut` hors des points de passage (sauf `set_parent_idx` et `map.tag`/`untag`, non sérialisés). Fait côté oxidart (étape 1).

## 4. Parcours

- **DFS** (jamais BFS : la frontière d'un BFS peut contenir des millions de feuilles).
- **Un seul DFS classique** : une pile, un buffer de chemin (préfixe de la clé courante), un buffer de sortie. Pas de voies multiples ni de vol de travail (décision 2026-10-10, voir §5ter).
- **Visite d'un nœud** (`save_node`) : pop d'une frame → `barrier.take(idx)` → lire le nœud (slab ou image) → **prefetch de la valeur** (bloc `SharedByte`, ou racine valart d'un Hash/Set) → étendre le chemin avec la compression → empiler les enfants → **prefetch du nouveau haut de pile** → encoder l'en-tête de l'enregistrement et le **mettre en attente** (pas encore écrit). Voir §4bis.
- **Écriture différée** (`emit_oldest`) : un enregistrement est écrit `PIPE_DEPTH = 2` enregistrements après sa visite, quand sa valeur est en cache. Pour un conteneur, la visite intermédiaire prefetch ses entrées.
- Le bloc overflow d'oxidart et une compression heap peuvent encore fauter (lus juste après la visite) : accepté.
- **La pile DFS ne contient que des nœuds oxidart** : `Frame { idx, depth, radix }`. Pas de pile polymorphique.
- **Conteneurs : sérialiseurs monomorphes** `hash_ser_begin/step` et `set_ser_begin/step` (valart), un curseur `ValSer` (pile d'idx valart) partagé. Le DFS garde au plus un conteneur en cours (`Container::{None, Hash, Set}`) : le choix Hash/Set se fait une fois par démarrage ou reprise, jamais par entrée. `*_ser_begin` écrit la cardinalité T0 (lue par `SaveBarrier::peek`, sans consommer la racine) ; `*_ser_step` traite des nœuds entiers jusqu'à épuiser le budget (par nœud : prefetch des entrées, enfants empilés, prefetch du haut de pile, écriture). Un gros conteneur s'étale sur plusieurs tranches dans le même flux, sans découpage.
- **Un nœud (oxidart ou valart) est traité en entier dans une tranche** : le budget peut déborder d'un nœud. Après une pause, seuls des idx restent dans les deux piles.
- Ordre des frères indifférent : seule la contiguïté des sous-arbres compte (voir §5).
- **Tranches** : la save est une task monoio ; elle fait une tranche puis `yield_now().await` (comme `deln_async`). Elle rend la main quand un budget de travail est épuisé, pas après N nœuds. Budget partagé entre le DFS et le sérialiseur de conteneur. Coûts : 1 par nœud lu (oxidart ou valart), 1 par bloc annexe lu (overflow, compression heap, bucket de collision), 1 par valeur/champ/membre écrit, +1 par 4 KB copiés pour une grosse valeur. Constante `SAVE_TRANCHE_BUDGET = 1024` (à créer côté serveur), à ajuster sur le p99.99 de memtier pendant une save.
- Clés expirées au T0 : non écrites.

Mesures (10M nœuds, idx mélangés, parcours seul sans sérialisation) : linéaire 3,9 ns/nœud ; DFS strict + prefetch des enfants 13,4 ; 16 voies 11,1 ; 32 voies 10,6 ; plancher matériel aléatoire ~7 ns/ligne. L'écart DFS/voies (~3 ns/nœud, ~30 ms pour 10M) devient marginal une fois la sérialisation ajoutée, et la save tourne par tranches : sa durée totale compte peu.

## 4bis. Pipeline d'écriture : algorithme et invariants

Code : `oxidart/src/save.rs` (`save_step`, `save_node`, `emit_oldest`, `SaveCursor`, `Pending`, `PVal`). Mesure : −25 % sur les String, −42 % sur les Hash à 1 champ (1M clés).

### Pourquoi
Sans pipeline, un enregistrement est écrit à la fin de sa propre visite. Pour une String, le prefetch de la valeur n'a que l'empilement des enfants pour se masquer. Pour un Hash, c'est pire : la racine valart, puis le champ et la valeur (dont on ne connaît l'adresse qu'après avoir lu la racine) sont trois accès dépendants, payés en série.

### Algorithme
`SaveCursor::pending` est une file (FIFO) d'au plus `PIPE_DEPTH + 1 = 3` enregistrements visités mais pas encore écrits. Chaque enregistrement en attente (`Pending`) contient :
- `head` : l'en-tête déjà encodé (tag, lcp, longueur du suffixe, TTL, suffixe), buffer recyclé ;
- `val` (`PVal`) : de quoi écrire la valeur plus tard (`Bytes`, `Int`, racine `Hash`/`Set`, idx `ZSet`/`List`).

```
visite k     : take, prefetch valeur (SharedByte ou racine valart), enfants, en-tête → file
               si la file a ≥ 2 éléments : warm(file[n-2])   // conteneur visité à k-1 :
                                                             // racine en cache → prefetch entrées
               si la file a > 2 éléments : emit_oldest()     // écrit l'enregistrement de k-2
pile vide    : warm(file[1]) puis emit_oldest(), jusqu'à vider la file ; puis T_END
conteneur    : emit_oldest d'un Hash/Set écrit l'en-tête + la cardinalité et démarre son
               sérialiseur ; save_step le termine (sur plusieurs tranches s'il le faut)
               avant toute autre écriture ou visite
```

### Invariants (à respecter par toute modification de ce code)

**I1 — Ordre.** Les enregistrements sont écrits exactement dans l'ordre de leur visite DFS : la file est une FIFO, et un conteneur démarré bloque la file jusqu'à sa fin (`cur.container` est traité en tête de boucle, avant toute visite ou écriture). C'est ce qui rend le **lcp calculé à la visite** valide à l'écriture : `prev_len` et `min_trunc` sont mis à jour à la visite, jamais à l'écriture.

**I2 — Aucune mutation pendant une tranche.** `save_step` tient `&mut OxidArt` du début à la fin ; valart (global) n'est touché que par `take`/`peek`/sérialiseurs. Toutes les mutations de la base ont lieu **entre** deux appels à `save_step`. C'est l'hypothèse qui rend I3 sûr. Ne jamais appeler une commande, un `yield`, ou quoi que ce soit qui mute l'arbre à l'intérieur d'une tranche.

**I3 — Copie sans refcount = durée de vie d'une tranche.** `PVal::Bytes { owned: false }` est une copie bit à bit de la `SharedByte` d'un nœud lu dans le **slab** (`T0::Slab`). Elle ne possède rien : elle reste valide seulement tant que le nœud n'est pas modifié, c'est-à-dire jusqu'à la fin de la tranche (I2). Après le `take`, le nœud n'est plus intact : une mutation ultérieure ne le capturerait pas et pourrait libérer la valeur. D'où I5.

**I4 — Valeur lue dans une image : clone immédiat.** Une image n'existe que jusqu'au `take` suivant (`SaveBarrier::last`). La `SharedByte` d'un nœud lu en `T0::Image` est donc clonée (`owned: true`) dès la visite.

**I5 — `own_pending()` avant toute pause.** Chaque `return false` de `save_step` (budget épuisé, conteneur pas fini) appelle `cur.own_pending()`, qui clone les copies sans refcount. Entre deux tranches, `pending` ne contient que des valeurs possédées, des entiers et des idx. **Tout nouveau point de sortie de `save_step` doit faire de même.** Contrôle négatif : sans `own_pending`, use-after-free sous ASan dans `test_save`.

**I6 — Conteneur en attente = un idx de racine, consommé seulement à l'écriture.** `PVal::Hash/Set(root)` ne garde que l'idx. La racine reste dans la vue T0 (intacte ou en image) jusqu'à son `take` par `*_ser_step` : `warm` et `*_ser_begin` utilisent `peek`, jamais `take`. L'idx reste valide entre les tranches grâce à la barrière valart et au drop différé des conteneurs (§2.B).

**I7 — Le prefetch ne lit que la vue T0.** `prefetch_root_entries` passe par `peek` : il lit l'image si le nœud a été modifié, sinon le slab. Il ne fait que des prefetch (aucune donnée lue n'est utilisée), mais il déréférence des pointeurs d'entrées : il doit donc lire une version valide du nœud, jamais le vivant d'un nœud capturé.

**I8 — Fin.** `T_END` n'est écrit que si la pile est vide, la file vide et aucun conteneur en cours.

**I9 — Granularité.** Une tranche ne s'arrête jamais au milieu d'un nœud (oxidart ou valart) ni d'un enregistrement : le budget peut être dépassé d'un nœud plus un enregistrement. Entre deux tranches : seulement des idx dans les piles, le chemin courant, et la file (I5).

**I10 — Abandon.** Dropper un `SaveCursor` entre deux tranches est sûr (valeurs possédées, `PVal::drop`). `finish_save` libère les images et la liste différée.

## 5. Format et fichiers

Varints à préfixe façon UTF-8 (la longueur se lit dans le premier octet).

```
enregistrement :
  u8     tag        bits 0-3 : type (String, Int, Hash, Set, ZSet, List) ; bit 7 : TTL présent
  varint lcp        préfixe commun avec la clé précédente (0 pour la première clé)
  varint len_suffixe
  [varint ttl_restant = expiration − T0 (millisecondes, v10)]   si bit 7
  suffixe
  valeur :
    String → varint len | octets
    Int    → varint zigzag
    Hash   → varint nb | (varint len | champ | varint len | valeur)*
    Set    → varint nb | (varint len | membre)*
    ZSet/List → varint idx dans la section ZSet/List
```
- TTL : écart par rapport au `T0` de l'en-tête (1 à 3 octets en général). Les clés expirées au T0 ne sont pas écrites, donc l'écart est toujours ≥ 0. Un drapeau d'unité dans l'en-tête permettra de passer aux ms.

### Fichier (implémenté 2026-10-10, remplace dossier + MANIFEST)
```
dump.rxd      en-tête | section ZSet/List | enregistrements | T_END | pied
pied          u32 LE crc32 (IEEE, crc32fast) de tout ce qui précède | "RXDE"
              (v2, 2026-10-20 : u32 crc | u32 condensé du contenu | "RXDE", et position du
              journal dans l'en-tête : DURABILITY_DESIGN.md §6.3–6.4)
```
- Un seul fichier, puisque depuis l'étape 5 tout est dans un seul flux : plus de `zl.rxd` ni de `MANIFEST`. Le pied remplace le MANIFEST : `check_footer` détecte la troncature (pied absent) et la corruption (crc). `parse_dump` s'arrête à `T_END` et ignore le pied.
- Écrit dans `dump.rxd.tmp`, puis fsync du fichier, `rename` sur `dump.rxd` (atomique, remplace l'ancien), fsync du dossier. **Le dump est valide à partir du rename.** Dossier : `RADIXOX_DIR` (défaut `.`).
- crc32 IEEE (crc32fast, accéléré matériellement) au lieu de crc32c : crc32c n'était pas disponible hors ligne, même rôle.

### Contiguïté des préfixes et reload en masse
- **Pas de tri entre frères.** Le DFS garantit qu'un sous-arbre est écrit d'un bloc : toutes les clés sous un préfixe sont contiguës (`user:1…` juste après `user:`), quel que soit l'ordre `user:b, user:c, user:a`. C'est tout ce qu'il faut : dans oxidart, l'ordre entre frères n'a pas d'importance.
- **Reload en masse** : clés codées par rapport à la précédente (`lcp` + suffixe) ; le constructeur garde la pile des nœuds ouverts, remonte à la profondeur `lcp` et ajoute la suite comme nouvel enfant. Pas de recherche ni de split par clé, nœuds alloués dans l'ordre DFS. Le fichier est un seul flux depuis la racine.
- **Zéro split, construction ascendante (implémenté 2026-10-10, `oxidart/src/load.rs`)** : l'idée initiale (lire un enregistrement d'avance, nœud de la clé à `max(lcp_préc, lcp_suiv)`) est **fausse** : avec `abcd, abcx, ab_` (ordre DFS valide), rien n'annonce le branchement à la profondeur 2 quand on crée `abc`, il faudrait le couper ensuite. À la place : la pile contient les nœuds *ouverts* (profondeur de fin, valeur, enfants déjà construits dans un `Vec` partagé) ; une clé de lcp `l` ferme les nœuds ouverts de fin `> l`. Un nœud n'est alloué qu'à sa fermeture, quand son début `max(fin du nœud en dessous, l)` est connu, donc avec sa compression définitive ; si `l` le coupe, un nœud de branchement sans valeur est ouvert à `l` et devient son parent. Aucune lecture d'avance, aucun split. Nœuds alloués en post-ordre, sous-arbres contigus dans le HiSlab ; seul retour arrière : `parent_idx` écrit sur les enfants à l'allocation du parent.
- **Clés expirées au reload** (`t0 + ttl < now`, même règle que `is_expired`) : on les saute sans casser le chaînage, car en ordre DFS `lcp(A, C) = min(lcp(A, B), lcp(B, C))` (profondeur de l'ancêtre commun) ; le constructeur garde ce minimum à travers les clés sautées. Le chemin construit (`kept`) ne contient que les clés gardées (la clé courante, sautée ou non, est reconstruite à part par le lecteur).
- Comparaison Redis : chargement par `dictAdd` (taille pré-annoncée par `RESIZEDB`, mais un accès aléatoire au tableau de buckets par clé, donc un défaut de cache par clé dès qu'il dépasse le cache). Ici : parent en haut de pile, nœuds alloués à la suite dans le HiSlab, sous-arbres contigus en mémoire après le reload. Coût dominant attendu : l'allocation des valeurs (`mi_malloc`, ~20–50 ns par valeur). À mesurer à l'étape 8.
- Le T0 (et l'unité du TTL) est dans l'en-tête de `dump.rxd`.
- Écriture : buffers de 256 KB–1 MB soumis à io_uring dès qu'ils sont pleins ; ordre temp → fsync → rename.

### Compression (implémentée 2026-10-11, remplace la décision du 2026-10-10)
- **Tout sur la boucle de service, pas de thread** (règle de l'utilisateur : architecture mono-boucle). La compression zstd avance par tranches entre deux `yield`, comme le DFS. Code : `oxidart/src/compress.rs` (`ZstdStream`, `ZstdReader`), `radixox/src/bin/resp_cmd/bgsave.rs`.
- **Paramètres** : `RADIXOX_SAVE_ZSTD=<niveau>` (**défaut 3**, choix de l'utilisateur 2026-10-11 : dump compact, bon compromis général ; 0 : dump brut). (`RADIXOX_SAVE_BACKLOG_MB`, brut en attente de compression jusqu'à 64 Mio pour fermer la barrière COW tôt, **retiré le 2026-12-17** : sans images, une barrière ouverte plus longtemps ne coûte plus de mémoire ; la compression se fait à la volée dans les tampons prêtés, voir « Fait : tampons prêtés par la réserve du GC » plus bas.)
- **Pipeline d'un tour** : une tranche de DFS dans `raw` (crc du fichier brut au fil de l'eau, pied ajouté dans `raw` à la fin du DFS) → une tranche de compression (`COMPRESS_SLICE` = 150 µs, au moins un bloc) de `raw` vers `fill` → écriture de `fill` par le double buffer existant. La barrière se ferme et la liste différée se vide à la fin du DFS ; l'emplacement de save n'est libéré qu'après la fin de la frame et la finalisation du fichier.
- **Format : une seule frame zstd standard** contenant le fichier brut (flux + pied) ; `zstd -d` le redonne. Même nom `dump.rxd` ; au reload, `load_file` reconnaît le magic zstd et décompresse au fil de la lecture (`ZstdReader`, un `Read`), le constructeur ne change pas. Le crc du pied porte sur le brut.
- **Pourquoi pas les morceaux indépendants de 1–4 MB prévus avant** (mesuré, `oxidart/examples/zstd_tranche.rs`) : à partir du niveau 12, chaque début de frame coûte 3–6 ms d'un bloc (initialisation des tables) ; une frame unique ne le paie qu'une fois et gagne ~3 % de ratio. Les morceaux indépendants servaient à décompresser en parallèle (inutile en mono-thread) et à garder un morceau brut (zstd le fait déjà par bloc).
- **Durée d'une tranche** : zstd compresse par bloc, un appel qui complète un bloc le compresse en entier. Taille max de bloc (`ZSTD_c_maxBlockSize`, expérimental, libzstd 1.5.7) selon le niveau : ≤ 5 → 32 KB, 6–11 → 8 KB, 12–15 → 2 KB, ≥ 16 → 1 KB. Et `windowLog`/`hashLog`/`chainLog` plafonnés à 20 (fenêtre 1 MB) : au niveau 19 les tables par défaut (~80 MB) sont remises à zéro au premier appel (8,6 ms d'un bloc) ; plafonnées, premier appel ~1 ms, ratio −1,7 %, débit ×2.
- Mesures `zstd_tranche` (dump 8 MB, valeurs façon JSON, une frame, blocs selon le niveau) : niveau 1–3 ratio 4,2, ~400 MB/s, appel p99 ~0,1 ms ; niveau 9 ratio 4,6, ~80 MB/s, p99 0,16 ms ; niveau 12 ratio 4,4, ~37 MB/s ; niveau 19 (plafonné) ratio 5,1, ~6 MB/s, p99 0,55 ms, max 0,9 ms.
- Mesures sous charge (`stress_save.sh`, pipeline 32, 1:4, run 8 s, même session ; **valeurs memtier très compressibles : ratio ~1000×, vitesse de compression non représentative**) :

  | | GET p99 | p99.9 | p99.99 | save | tranche de compression max |
  |--|--|--|--|--|--|
  | sans save | 1,175 ms | 1,367 ms | 1,647 ms | | |
  | save brute | 1,159 | 1,935 | 2,223 | 118 ms | |
  | zstd 3 | 1,159 | 1,719 | 2,039 | 111 ms (compression 9,7 ms) | 0,21 ms |
  | zstd 19 | 1,327 | 5,791 | 6,559 | 321 ms (compression 198 ms) | 1,37 ms |

  zstd 3 ne coûte rien de visible. zstd 19 reste lourd sur la boucle (tranches ~1 ms, p99.9 ×3) : à réserver aux charges qui l'acceptent ; avant le plafond des tables, tranche max 9,5 ms et p99.99 12,5 ms.
- À faire : bench avec des valeurs réalistes (ratio ~4–5, compression 10–100× plus longue : au niveau 19, ~17 s de compression pour 105 MB, étalée sur la boucle) ; régler `COMPRESS_SLICE` et le tampon ; avec la boucle io_uring maison, ne compresser que dans les temps morts au-delà d'un budget minimal par tour.
- Écarté : compression par valeur façon Redis (allonge les tranches, mauvais ratio sur petites valeurs) ; dictionnaire zstd ; thread de compression ou de décompression (architecture mono-boucle).

## 5bis. Comportement côté serveur (valeurs par défaut)

- **`SAVE`** (implémentée 2026-10-11, `resp_cmd/bgsave.rs::save_sync`) : **complètement bloquante**, la plus rapide possible : ni tranche ni `yield`, le DFS tourne d'une traite (`save_step` par pas de 65 536 nœuds, seulement pour borner le buffer), écriture par `write` bloquants de 8 MB (copie dans le cache du noyau, qui écrit sur disque en parallèle du DFS), puis fsync + rename + fsync du dossier. Aucune mutation possible pendant la save, donc ni image ni liste différée. Brut par défaut (`RADIXOX_SAVE_SYNC_ZSTD=<niveau>` pour compresser). Refusée pendant un BGSAVE. Mesure 10M clés (JSON ~85 B, SSD SATA) : brut 2,03 s dont DFS 0,36 s (le reste = disque, ~520 MB/s), 831 MB ; zstd 1 2,38 s, 171 MB ; zstd 3 2,56 s, 177 MB ; Valkey `SAVE` 20,4 s, 934 MB. Sur ce disque le brut gagne de peu ; sur un disque plus lent, zstd 1 gagnerait (5× moins d'octets).
- **Arrêt avec save** (`resp_cmd/shutdown.rs`, opt-in `RADIXOX_SAVE_ON_EXIT=1`) : SIGINT/SIGTERM lèvent un drapeau (seule chose faite dans le gestionnaire), une tâche le vérifie toutes les 20 ms, attend la fin d'un BGSAVE en cours, fait une `SAVE` puis `exit(0)` (`exit(1)` si la save échoue). Un second signal quitte immédiatement (`_exit(130)`), sans save. Opt-in pour qu'un Ctrl-C en développement ne laisse pas un dump rechargé au démarrage suivant.
- **`BGSAVE`** répond tout de suite. Une seconde demande pendant une save → erreur `Background save already in progress`. Saves automatiques : voir plus bas.
- **Fichier** : `RADIXOX_DIR/dump.rxd` (nom fixe en v1). Au démarrage, on recharge le dump existant **avant** d'accepter des connexions.
- **FLUSHDB et `deln` synchrones pendant une save** : correct sans règle spéciale (chaque libération passe par la barrière), mais capture tout le sous-arbre. Pour éviter cette dérive mémoire, les faire passer par le chemin async (waker).
- **Mémoire** : images + liste différée exposées dans `INFO`, sans limite en v1.
- **Erreur disque** (ENOSPC, fsync) : abandon de la save (le DFS s'arrête, la barrière se ferme), suppression du fichier temporaire, le dump précédent reste intact ; la liste différée est vidée normalement.
- **TTL** : en millisecondes, comme l'arbre. **Dump v10 (2026-12-26)** : seule version lue ; les v1 à
  v9 sont refusées avec un message (choix de l'utilisateur, bêta), leur code de lecture est retiré.
  L'octet d'unité et la section ZSet / List du début ont disparu de l'en-tête.
- **Une seule save à la fois** (assertion, y compris côté valart qui est un `static` global).

## 5ter. Options écartées (ne pas reproposer)

| Option | Raison |
|---|---|
| `fork()` + COW du noyau | Pages de 2 MB (THP) copiées sur une écriture d'un octet ; oxidart est une lib in-process (ARCHITECTURE.md §3). |
| Parcours linéaire du slab | Dumpe les sous-arbres coupés par un UNLINK en cours (orphelins), et obligeait à bloquer UNLINK pendant la save. |
| BFS | La frontière peut contenir des millions de feuilles. |
| Format par nœud avec ids | Lié au layout interne ; inutile avec un DFS. |
| Clé complète par enregistrement | Remplacée par `lcp` + suffixe (DFS = sous-arbres contigus). |
| Blocs `[longueur][nb_clés][données][checksum]` et bit « suite de conteneur » | Venaient des fichiers par voie ; avec un seul flux séquentiel, un conteneur s'étale sur plusieurs tranches sans découpage. |
| Pile DFS polymorphique (frames Ox/Val/Coll), puis `ContainerSer` unique | Test de type dans la boucle ; remplacés par la pile DFS oxidart seule + `HashSer`/`SetSer` monomorphes. |
| Tri des frères / fusion triée | La contiguïté des préfixes suffit au reload en masse. |
| TTL en date absolue u64 | Écart à T0 en varint : 1 à 3 octets. |
| Astuce « premier octet ≠ 0 = pas de TTL » | Une clé peut commencer par `0x00` (Redis accepte tous les octets) ; le bit 7 du tag est sans ambiguïté. |
| `Vec<bool>` comme bitset | 1 octet par élément en Rust (pas de spécialisation comme `std::vector<bool>`). |
| `BTreeMap` dans un bump allocator | `BTreeMap::new_in` reste instable même en 1.100 (seuls Box/Vec sont stabilisés). |
| Bump allocator pour l'undo-log | Inutile en v1 ; on mesure d'abord avec la `BTreeMap` std. |
| Free différé dans l'allocateur (hook dans `SharedByte::drop`) | Coûte hors save ; remplacé par rc+1 (oxidart) et la liste différée ciblée (valart). |
| rc+1 sur les entrées valart à la capture | Jusqu'à des centaines de sauts mémoire par capture. |
| Bloquer UNLINK pendant la save (verrou lecteurs/écrivain) | Remplacé par un waker dans la barrière, attendu avant chaque `free_chunk`. |
| Époque de coupe + `forget` pour les UNLINK commencés avant T0 | Inutile : toute libération en cours attend le waker, le sous-arbre coupé n'est pas parcouru. |
| Parcours à K voies + vol de travail (`StealStack`, segments, un fichier par voie) | Gain mesuré ~20 % sur le parcours seul, marginal avec la sérialisation et le découpage en tranches ; complexité (vol, segments, reload par segment, K fichiers) non justifiée. DFS simple + prefetch du haut de pile. À ne reconsidérer que si un bench de bout en bout le justifie. |
| Stores non-temporels pour la copie du bitmap | ×1,5 seulement ; si la pause du `begin` gêne, passer à la copie paresseuse par bloc de 512 slots. |
| Clones de `SharedByte` gardés par le parcours | Salit les lignes de cache et impose une 2e passe aléatoire ; on sérialise directement. |

## 5quater. État du code (2026-10-09, branche `custom_parser`, commit « valart branché dans oxidart, fix mimalloc, SaveBarrier + SAVE_DESIGN.md »)

- `radixox-lib/src/save_barrier.rs` : `BitSet` (`get`/`set`/`clear`/`next_set`/`words_mut`) et `SaveBarrier<T>` (`begin_with(snapshot)`, `before_write(idx, &T)` qui fait un `ptr::read`, `forget`, `is_intact`, `unsafe take(idx) -> T0::{Slab, Image(&T)}`, `epoch`, `finish`). 6 tests sur un arbre jouet, propres sous ASan. *(Historique : remplacé à l'étape 3, voir plus bas.)*
- `~/rust/hislab` : `copy_occupancy(&self, out: &mut Vec<u64>) -> u32` sur `HiSlab` et `TaggedHiSlab` (+ test). Oxidart et valart en dépendance `path = "../../hislab"` le temps du chantier (repasser sur une version publiée ensuite). Commité dans hislab (ed38da3, non publié), avec la croissance eager de lvl2/lvl3 dans `bitmap_tree.rs`.
- Fix mimalloc : `SharedByte`, `CompactPath` et les blocs overflow valart appellent `mi_malloc`/`mi_zalloc`/`mi_free` (crate `libmimalloc-sys`) au lieu de `MiMalloc.alloc`, qui passe par `mi_malloc_aligned` et sur-alloue (−8 % de RSS à 100 B).

### Étape 1 faite (2026-10-10)
- `oxidart/src/lib.rs` : points de passage `node_mut` / `try_node_mut` / `remove_node` / `set_parent_idx` (exception sans barrière) ; `get_node_mut` supprimé. `create_node_with_val` passe par `push_child_idx`. `free_subtree_iterative` et `free_chunk` (UNLINK) retirent le nœud **avant** de libérer son overflow.
- Champ `saving: bool` (remplacé par la `SaveBarrier` à l'étape 3) : `get_idx` ne supprime plus une clé expirée pendant une save, `evict_expired` renvoie 0. `set_saving` en `cfg(test)`.
- Lectures sans capture : `get_ref(key) -> NodeValRef` (tag + `&ValUnion`) remplace `get_mut` ; `hash_root`, `set_root`, `cmd_zcard/zrange/zscore/zrem` passent par là. `get_or_create_hash/set` et `get_zset_mut` lisent d'abord et n'appellent `node_mut` (via `install_value_raw`) que pour créer. `NodeValMut` ne sert plus qu'à `incr`.
- `del(key) -> bool` (ne ramène pas la valeur, ne compte pas une clé expirée) ; `take(key) -> Option<Value>` pour GETDEL.
- Corrections au passage : `get_zset_mut` ne libérait pas une valeur expirée et héritait de son TTL ; un Hash/Set/ZSet créé avec TTL est maintenant tagué pour l'évicteur (le Hash/Set ne l'était pas) ; `deln("")` / `deln_async("")` vident vraiment la valeur de la racine (`deln_async` ne la supprimait pas) ; DEL d'une clé expirée renvoie 0.

### Étape 2 faite (2026-10-10)
- valart : seuls accès mutables au slab = `hash_node_mut` / `set_node_mut`, seules libérations = `free_hash_node` / `free_set_node` (maintenant `&mut self`, pour la barrière).
- `ValTrees::dispose(node, bytes)` : seul point où une clé/valeur sortie d'un nœud est détruite (HDEL, SREM, SPOP, valeur écrasée par HSET). Pendant une save : liste différée pour tout (étape 3, voir §2.B). Les entrées *déplacées* entre nœuds (remontée de feuille, relocation overflow, refill) ne passent pas par là : rien n'est détruit.
- `hash_set -> bool` (champ nouveau), `hash_remove -> bool` ; `hash_get_mut` supprimé (HINCRBY passe par `hash_set`). `set_pop` renvoie un clone, l'original passe par `dispose`.
- Buckets de collision : modifiés et droppés sans barrière ; la copie au T0 (§2.E) devra donc être **profonde** (clone rc+1 des `SharedByte`), pas bit à bit.

### Étape 3 faite (+ liste différée valart de l'étape 4), 2026-10-10
- `SaveBarrier<I>` : `before_write(idx, || image)`, images possédées droppées au `take` suivant ou à `finish`, `take` sûr ; plus d'`epoch` ni de `forget`.
- Oxidart : `NodeImage` + `OxidSave` (`save.rs`), barrière dans `try_node_mut` / `remove_node` ; `begin_save` / `finish_save` (démarrent aussi valart) ; `is_saving()` remplace le booléen de l'étape 1.
- Valart : `ValNodeImage`, barrière dans `hash_node_mut` / `set_node_mut` / `free_*_node`, `dispose` différé pendant une save, `hash_drop` / `set_drop` différés (`*_drop_now` à `finish_save`).
- Tests : DFS T0 synchrone de référence (`save.rs::reference`, `hash_for_each_t0` / `set_for_each_t0`) ; `test_save.rs` (mutations aléatoires SET/DEL/TTL/INCR/HSET/HDEL/SADD/SREM/SPOP/deln entrelacées, FLUSHDB pendant une save) ; contrôles négatifs (barrière oxidart coupée → échec ; `dispose` sans différé → use-after-free ASan).
- `radixox_lib::raw_alloc` + `--cfg radixox_sysalloc` pour ASan.
- Bug préexistant vu sous ASan, hors save, corrigé (0082b1a) : `SmallVecIterator` lisait l'ancien emplacement du vec sur `into_iter` en mode inline.


### Étape 4 faite (2026-10-10)
- UNLINK : `SaveDone` (future dans `async_command.rs`) attendu avant chaque `free_chunk` ; les wakers sont dans `OxidSave::waiters`, réveillés par `finish_save`. Test `deln_async_waits_for_save` (coupe immédiate, rien libéré pendant la save, vue T0 complète).
- Serveur : FLUSHDB pendant une save passe par `deln_async("")` (sinon capture de tout l'arbre) ; hors save, `deln` synchrone comme avant.
- Buckets de collision copiés en profondeur au T0 (test `save_collision_buckets_t0`).
- Reste en TODO : vider la liste différée par tranches (aujourd'hui d'un coup à `finish_save`).

### Étape 5 faite (+ format de l'étape 7 et tranches de l'étape 6), 2026-10-10
- Le DFS écrit directement le binaire (pas de couche intermédiaire) : `OxidArt::save_start(out) -> SaveCursor` (fige T0, écrit en-tête + section ZSet/List), `save_step(cur, out, budget) -> bool` (tranche), `finish_save()`. Un pas : `take` T0, prefetch de la valeur, chemin, enfants empilés, prefetch du nouveau haut de pile, puis écriture de l'enregistrement. `lcp = min(min_trunc, prev_len)` en O(1).
- Hash/Set : `ValSer` + `hash_ser_begin/step`, `set_ser_begin/step` (monomorphes, reprenables, prefetch des entrées et du haut de pile ; cardinalité T0 lue par `SaveBarrier::peek`).
- Format v1 dans `save.rs::format` : un seul flux `en-tête | section ZSet/List | enregistrements | T_END` (la section ZSet/List est dans le même flux, plus de `zl.rxd`). Varints à préfixe : `radixox_lib::varint`.
- `parse_dump(buf) -> Dump` (servira au reload). Le DFS de référence de test et `*_for_each_t0` sont supprimés : tous les tests passent par le chemin binaire (`save.rs::reference::{save_all, expected, decoded}`).
- Tests : aller-retour avec tranches de budget aléatoire et mutations entre tranches (TTL compris), compression lcp, rejet des dumps corrompus.
- Mesure (`oxidart/examples/save_bench.rs`, 1M insertions ≈ 880k clés, valeurs 100 B, sans I/O) : String 149 ms / 93 MB, Hash 1 champ 276 ms / 100 MB.
- Reste : fichier + I/O io_uring + crc32c + MANIFEST + rename (étape 7), BGSAVE/SAVE côté serveur, reload (étape 8), vidage par tranches de la liste différée.

### Pipeline d'écriture (2026-10-10, mergé)
- Voir §4bis (algorithme et invariants I1–I10). Mesure (1M insertions) : String 149–162 → 118–122 ms, Hash 1 champ 256 → 147 ms.

### BGSAVE minimal + test de stress (2026-10-10)
- `BGSAVE` (parser `Cmd::BgSave`, `resp.rs`, `resp_cmd/delayed.rs::bgsave_task`) : task monoio, tranches de `SAVE_TRANCHE_BUDGET = 512` (1024 au départ), `yield` entre deux tranches ; le dump est sérialisé en mémoire puis **jeté** (pas d'I/O, étape 7). Log serveur : `[bgsave] X MB en T, N tranches, tranche max M`. monoio repasse par io_uring après `2 × nb_tâches` tâches (`max_round`), donc la save ne peut pas affamer les connexions.
- Script `scripts/stress_save.sh` (~45 s au total) : load 1M clés 100 B, puis 15 s de 80 % GET / 20 % SET (memtier 4×20, serveur CPU 0-1), sans puis avec BGSAVE lancé 1 s après le début du run.
- Script `scripts/stress_save.sh` : `MODES="nosave save"` et `RUN_TIME` (s) en variables. Bug corrigé : le `wait` attendait aussi le serveur lancé en `&`, donc le script ne rendait jamais la main ; il n'attend plus que le `redis-cli BGSAVE`.
- Résultats (1M clés 100 B ; sans save : run 15 s ; avec save : run 8 s, BGSAVE à t+1 s) :

  | | sans save | avec save |
  |--|--|--|
  | load | 185 882 SET/s | 187 205 SET/s |
  | run | 187 644 ops/s | 195 076 ops/s |
  | GET p99 | 0,575 ms | 0,471 ms |
  | GET p99.9 | 0,847 ms | 0,671 ms |
  | GET p99.99 | 1,351 ms | **9,727 ms** |

  BGSAVE sous charge : 105 MB en 79 ms, 2050 tranches, tranche max 4,3 ms. Pic mémoire du scope serveur 193,5 MB, aucun OOM kill (journal noyau sur 7 jours).
- Re-run même environnement, 2 × 8 s de run (32 s au total) : sans save 165 936 ops/s, GET p99 0,783 / p99.9 1,047 / p99.99 2,143 ms ; avec save 168 494 ops/s, GET p99 0,695 / p99.9 1,055 / p99.99 **5,279 ms**. BGSAVE 105 MB en 87 ms, 2050 tranches, tranche max 688 µs. Pics mémoire du scope 183,5 / 192,7 MB. Machine globalement plus lente que le premier run (load 169k contre 187k SET/s).
- Même test sur Valkey 9.1.2 (`SERVER=valkey`, 1 thread, CPU 0-1, RDB sur tmpfs) : sans save 152 680 ops/s, GET p99 1,023 / p99.9 1,127 / p99.99 1,479 ms ; avec save 149 962 ops/s, GET p99 1,047 / p99.9 1,183 / p99.99 1,735 ms. BGSAVE par fork : ~2,1 s, RDB 22,9 MB (LZF, les valeurs memtier se compressent bien), CoW 8 MB, pic mémoire du scope 183,4 MB. Le fork coûte peu à 1M clés ; RadixOx sérialise 25× plus vite (87 ms) mais en tranches dans le thread de service, d'où le p99.99 plus touché (+3 ms contre +0,25 ms).
- `SAVE_TRANCHE_BUDGET = 512` (au lieu de 1024) : sans save 169 660 ops/s, GET p99 0,735 / p99.9 0,959 / p99.99 2,511 ms. Avec save, run 1 : p99.99 43 ms (blocage ponctuel non reproduit, tranche max 614 µs, `TCP_NODELAY` actif) ; run 2 : 169 728 ops/s, GET p99 0,719 / p99.9 0,975 / p99.99 **2,783 ms**. BGSAVE 82 ms, 4100 tranches, tranche max 667 µs. À 512, le surcoût de la save sur le p99.99 tombe à ~+0,3 ms (contre ~+3 ms à 1024), sans coût mesurable sur la durée de la save.
- **Bug de famine trouvé en pipeline** (`--pipeline=32`) : p99.99 = durée exacte de la save (48,9 ms pour 48,9 ms de save, 71 ms pour 71 ms). Instrumentation : 70,4 ms sur 71,5 ms passés *dans* les tranches. Cause : monoio remet en tête de file (`push_front`, `scheduler.rs`) une tâche qui se réveille pendant son propre poll ; le `YieldNow` par `wake_by_ref` repassait donc avant les connexions à chaque tour, jusqu'à épuiser `max_round`, et les connexions réveillées par les CQE restaient derrière jusqu'à la fin de la save. Même défaut dans `oxidart::async_command::yield_now` (KEYS, UNLINK). Fix : réveil via une micro-tâche (`monoio::spawn(async move { waker.wake() })`), rangé en queue ; `yield_now` d'oxidart est maintenant public et partagé par la save. Les mesures sans pipeline ci-dessus datent d'avant ce fix.
- Après fix, `--pipeline=32`, run 5 s, `SAVE_TRANCHE_BUDGET = 512` :

  | | 1:4 sans save | 1:4 avec save | 1:1 sans save | 1:1 avec save |
  |--|--|--|--|--|
  | run | 2 888 397 ops/s | 2 734 550 ops/s | 2 616 697 ops/s | 2 614 162 ops/s |
  | GET p99 | 1,279 ms | 1,495 ms | 1,503 ms | 1,463 ms |
  | GET p99.9 | 1,447 ms | 2,287 ms | 1,839 ms | 2,223 ms |
  | GET p99.99 | 1,703 ms | 2,863 ms | 3,183 ms | 2,831 ms |

  BGSAVE : 136 ms (1:4) / 134 ms (1:1) dont ~48–52 ms de calcul, 4100 tranches, tranche max 595–723 µs, plus long écart sans la main 1,0 ms. Avant fix : p99.99 48–49 ms en pipeline.
- Valkey, même config pipeline 32 / run 5 s : 1:4 sans save 1 820 114 ops/s, GET p99.99 3,183 ms ; avec save 1 792 116 ops/s, p99.99 4,095 ms. 1:1 sans save 1 678 484 ops/s, p99.99 3,871 ms ; avec save 1 667 792 ops/s, p99.99 3,999 ms. Fork 2,0–2,3 ms (`latest_fork_usec`), BGSAVE ~2 s, CoW 48 MB (1:4) / 79 MB (1:1).
- Mémoire (pic cgroup du scope = parent + fils, pages partagées comptées une fois ; **le RDB de 22,9 MB sur tmpfs y est compté**) : Valkey 154 → 224 MB (1:4) et 154 → 255 MB (1:1), soit CoW + fichier ; RadixOx 184 → 193 MB dans les deux ratios (+9 MB dont le tampon de sortie de 4 MB ; dump jeté, rien d'écrit). Correction du run sans pipeline plus haut : les +29 MB de Valkey étaient ~8 MB de CoW + ~23 MB de fichier.
- Lecture : débit et p99/p99.9 intacts (les écarts sont du bruit entre deux runs) ; seul le p99.99 GET prend ~8 ms, cohérent avec la tranche max de 4,3 ms plus la file accumulée derrière. Piste : budget de tranche en temps plutôt qu'en nœuds, ou budget plus petit (1024 nœuds Hash/valeurs longues → tranches inégales).
- Attention, lancer `systemd-run --scope` dans un pipe a renvoyé des 143 : écrire dans un fichier.

### Étape 7 faite (2026-10-10)
- `radixox/src/bin/resp_cmd/bgsave.rs` (remplace `delayed::bgsave_task`). `SaveFile` partagé (`Rc<RefCell>`) : fichier monoio, offset, `fill` (rempli par `save_step`), `spare`, crc, `in_flight`, `walk_done`, erreur.
- Double buffer, modèle proactif : quand `fill` ≥ 2 MB et rien en vol, la tâche de save échange les buffers et lance `write_loop`. Celle-ci, son `write_all_at` fini, réécrit tout ce qui s'est accumulé dans `fill` ; sinon elle s'arrête, ou finalise si le DFS est terminé. Si une écriture est en vol et `fill` ≥ 2 MB, le DFS ne produit plus et cède seulement (backpressure).
- La barrière se ferme à la fin du DFS, sans attendre le disque ; `save_running()` (thread-local) refuse un nouveau BGSAVE jusqu'à la finalisation. Le pied est ajouté à la fin du DFS (crc des morceaux déjà pris + reste de `fill`).
- Erreur d'écriture : le DFS s'arrête au tour suivant (curseur libéré **avant** `finish_save`), le fichier temporaire est supprimé, l'emplacement de save est libéré.
- Tests : `oxidart` `file_footer_detects_truncation_and_corruption` ; `radixox/tests/bgsave.rs` (30 000 clés + Int/Hash/Set/TTL, fichier relu par `check_footer` + `parse_dump` ; dossier absent → l'emplacement de save est libéré).
- Mesure (pipeline 32, 1:4, run 5 s, fichier sur tmpfs) : sans save 3 019 203 ops/s, GET p99.99 1,535 ms ; avec save 2 828 976 ops/s, GET p99 1,303 / p99.9 2,159 / p99.99 2,575 ms. BGSAVE : 105 MB en 128 ms (DFS 124 ms, fsync + rename 2,2 ms), 4100 tranches, tranche max 82 µs, 51 écritures, écriture max 2,9 ms. Pic mémoire du scope 184,5 → 289,4 MB, soit +105 MB = le fichier lui-même sur tmpfs : aucun surcoût RAM visible au pic.
- Reste : `SAVE` synchrone ; `rename` et ouverture du dossier passent par `std::fs` / monoio sur le thread de service (rapides, mais bloquants pour `rename`) ; vidage par tranches de la liste différée ; reload (étape 8).

### Étape 8 faite (2026-10-10)
- `oxidart/src/load.rs` : `DumpReader` (lecteur séquentiel : en-tête + section ZSet/List, puis `next_head` / `value` / `raw_value`) ; `parse_dump` passe par lui. `OxidArt::load_dump(&[u8]) -> Result<LoadStats, DumpError>` : arbre vide exigé, pas de save en cours, construction ascendante (§5), Hash/Set insérés directement dans valart (`hash_create`/`hash_set`, `set_create`/`set_add`, sans `Vec` intermédiaire), nœuds à TTL alloués par `insert_tagged`. Valeurs en attente dans un `RawVal` (libéré par `Drop` si le dump est illisible en cours de route). La seed valart du dump n'est pas reprise (inutile avec `hash_set`/`set_add`).
- Serveur : `resp_cmd/bgsave.rs::load_at_startup`, appelé dans `main` **avant** le `bind`. Fichier absent → démarrage à vide ; illisible, tronqué (`check_footer`) ou invalide → `main` renvoie l'erreur, le serveur ne démarre pas et le fichier n'est pas touché. Log `[load] … clés (… expirées sautées), … MB, lecture …, total …`. `std::fs::read` bloquant : acceptable au démarrage (rien n'est servi).
- Tests : `test_save.rs` `reload_roundtrip_random` (30 rounds : contenu identique, nombre de nœuds ≤ l'original, puis 300 mutations identiques sur les deux arbres comparées à chaque pas, SPOP coupé car aléatoire), `reload_shapes` (`abcd, abcx, ab_`, clé vide, préfixes, fan-out 90 → overflow léger + huge), `reload_skips_expired_and_evicts` (expirées sautées, TTL restant recalculé, l'évicteur retrouve les clés taguées), `reload_rejects_non_empty_tree_and_bad_dump` ; propres sous ASan. `radixox/tests/bgsave.rs` : `restart_reloads_the_dump` (BGSAVE, arrêt, redémarrage, relecture + écriture qui splitte un nœud rechargé), `corrupted_dump_prevents_startup`.
- Le test aléatoire a trouvé un bug préexistant : `persist` sur une clé expirée mais pas encore nettoyée lui retirait son TTL et la ressuscitait (`expire` vérifiait déjà). Corrigé.
- Mesure (`oxidart/examples/save_bench.rs`, 1M insertions ≈ 884k clés, valeurs 100 B, profil performance, sans I/O) : reload String **50 ms (57 ns/clé)**, Hash 1 champ **77 ms (87 ns/clé)**, même nombre de nœuds que l'arbre d'origine (1 107 758). Pour comparaison, l'insertion par `set` des mêmes clés (ordre aléatoire) prend ~290 ms ; la save ~100 ms (String) / ~125 ms (Hash).
- Reste (hors étape 8) : lecture du fichier par io_uring / mmap si le temps de lecture compte sur de gros dumps (non mesuré à froid).

### Reload par fragments (2026-10-11)
- `DumpReader<R: Read>` (`oxidart/src/load.rs`) : la source est lue par morceaux de 1 MB (`READ_CHUNK`) dans une fenêtre allouée une fois (`buf[pos..end]` à lire) ; seul l'enregistrement en cours doit y tenir (une valeur plus grande l'agrandit ; longueur > 4 GB = dump rejeté). Décodage direct dans la fenêtre (`get_varint` / `get_bytes`), recharge seulement si ça déborde (`#[cold]`). La mémoire du reload ne dépend plus de la taille du fichier.
- `OxidArt::load_file(R: Read)` : fichier complet (flux + pied), crc calculé au fil de la lecture sur les octets sortis de la fenêtre, pied vérifié après `T_END`, puis fin de source exigée. `load_dump(&[u8])` : flux brut sans pied. Erreur : `LoadError { Io, Dump }`. `parse_dump` passe par le même lecteur.
- Serveur : `load_at_startup` ouvre le fichier et appelle `load_file` (plus de `std::fs::read` du fichier entier ni de `check_footer` séparé).
- Tests : `reload_file_by_fragments` (source qui rend 1 à 13 octets par lecture, valeur de 3 MB > fenêtre), `reload_file_rejects_truncation_corruption_and_trailing_bytes` (coupes, octet modifié vu par le crc seul, octet en trop) ; propres sous ASan.
- Piège évité : agrandir la fenêtre de 1 MB (`resize`, donc mise à zéro) à chaque recharge rend le reload quadratique avec une source à petites lectures (47 s pour le test, 0,03 s après).
- Mesure (même bench que l'étape 8) : en mémoire String 55 ms / Hash 80 ms (contre 50 / 77 ms avec le lecteur sur tranche, l'écart = copie dans la fenêtre + tests de bord) ; depuis un fichier sur tmpfs, crc compris : 58–61 ms / 92–93 ms.
- Compression : branchée comme un `Read` (`ZstdReader`), voir §5 « Compression » ; pas de thread de décompression (architecture mono-boucle), la décompression se fait au fil de la lecture au démarrage.

### Nœuds 128 o à feuilles inline (2026-10-17)
- L'arbre passe aux nœuds v2 (`oxidart/src/node.rs`) : une clé sans descendant est une **feuille inline** dans le nœud parent (radix + suffixe + valeur + TTL éventuel), plus un nœud.
- **Format de dump inchangé** (enregistrements lcp + suffixe) : un dump de l'ancien arbre se recharge dans le nouveau et inversement (testé dans `test_diff.rs`).
- **Image** (`NodeImage`) : préfixe copié, self-val possédée, enfants aplatis dans `OxidSave::childs`, feuilles (radix, valeur possédée, échéance, suffixe copié) aplaties dans `OxidSave::leaves`. Modifier la page de débordement d'un nœud, c'est modifier le nœud : elle n'est accessible que par `node_mut`.
- **Visite** (`save_node`) : un enregistrement pour la self-val puis un par feuille, enfants empilés ; le nœud est toujours traité en entier (I9), la file `pending` peut donc dépasser `PIPE_DEPTH + 1` le temps d'écrire ses feuilles. Après chaque feuille, le chemin est retronqué à la clé du nœud (`min_trunc`), ce qui garde le lcp exact (I1).
- **Reload** : un nœud ouvert qui se ferme sans enfant devient une feuille inline de son parent ; les autres sont alloués comme avant.
- Oracle des tests : l'ancien arbre est gardé dans le crate `oxidart-legacy` (non publié, dépendance de test).

## 5quinquies. Méthode de travail

- **Tests** : mono-thread obligatoire (`RUST_TEST_THREADS=1` dans `.cargo/config.toml`, statics globaux). `cargo test -p radixox-lib -p oxidart -p valart`.
- **ASan** (nightly installé) : `ASAN_OPTIONS=detect_leaks=0 RUSTFLAGS="-Zsanitizer=address -C target-cpu=native --cfg radixox_sysalloc" cargo +nightly test -p <crate> --target x86_64-unknown-linux-gnu --target-dir <scratch>`. `--cfg radixox_sysalloc` bascule `radixox_lib::raw_alloc` (SharedByte, CompactPath, overflows valart) sur malloc/free : sans lui ASan ne voit pas les blocs mimalloc. `detect_leaks=0` : les tests monoio d'oxidart fuient leur runtime (préexistant). Pour chaque test de COW, faire un **contrôle négatif** (désactiver la protection, vérifier qu'ASan signale un use-after-free).
- **Test de référence de l'étape 5** : mutations aléatoires sur un vrai `OxidArt` (SET, DEL, HSET, HDEL, SADD, SREM, UNLINK, EXPIRE, expirations) entrelacées avec les pas de la save ; le dump doit être identique à un `getn("")` + contenu des conteneurs pris à T0.
- **Benchs** : profil `powerprofilesctl set performance` avant toute mesure ; runs courts (`TEST_TIME=10 LOAD_TIME=5 ./bench_memtier.sh`, `MT_PIPELINE=1` puis `256`), ordres de grandeur suffisants. Memtier avant/après l'étape 1 (le refactor touche le hot path), puis pendant une save (p99.99) pour régler `SAVE_TRANCHE_BUDGET`.

## 6. Ordre de réalisation

1. ✅ Points de passage oxidart, lectures sans `NodeValMut` dans les commandes de lecture, signatures sans valeur de retour, lectures sans modification pendant une save. Refactor pur : tous les tests existants passent.
2. ✅ Points de passage valart, même principe.
3. ✅ `SaveBarrier` avec closure de capture, `NodeImage` / `ValNodeImage`, barrières branchées.
4. ✅ Liste différée, drop différé des conteneurs, pause de l'évicteur, waker UNLINK, copie profonde des buckets au T0 (reste : vidage par tranches).
5. ✅ DFS (synchrone d'abord) et test aléatoire sur un vrai `OxidArt` (SET, DEL, HSET, SADD, UNLINK, expirations mélangés aux pas de la save) comparé à l'état T0, sous ASan.
6. DFS par tranches + prefetch (valeur, compression, overflow, haut de pile), testé contre le DFS synchrone ; bench ns/clé.
7. ✅ Format, fichier de données, crc, section ZSet/List, I/O (fichier unique avec pied, plus de MANIFEST).
8. ✅ Reload en masse depuis le fichier, et test aller-retour.
8bis. ✅ Vidage par tranches de la liste différée valart.
9. ✅ Reload en flux (lecture par morceaux).
10. ✅ Compression zstd par tranches (§5 « Compression ») ; reste : bench sur valeurs réalistes.

## Fin de save sans pic : feuilles des images libérées par tranches (2026-10-19)

À la fin du DFS, toutes les images ont été consommées (`take`), mais le tableau aplati de
leurs feuilles (`OxidSave::leaves`, une copie de valeur par feuille) restait entier :
`end_save` le libérait d'un bloc (8,8 ms pour ~480 000 feuilles, 1 M clés sous écriture,
p99.99 du serveur à 10 ms pendant une save). Désormais `end_save` le déplace dans
`OxidSave::leftover`, et `OxidArt::drain_deferred(budget)` le libère par tranches avant la
liste différée valart (le BGSAVE l'appelle déjà tranche par tranche). `finish_save` et
`begin_save` vident le reste d'un coup. Test : `image_leaves_are_freed_by_slices`.

## Plafond de CPU du BGSAVE (2026-10-18)

Mesure : sans plafond, la save prenait ~60 % du thread pendant ~100 ms (1M
clés) ; les tranches étaient courtes (≤ 62 µs) mais les clients faisaient la
queue : p99.9 0,46 → 0,94 ms. `RADIXOX_SAVE_CPU_SHARE` (0,1 par défaut) : la
tâche ne travaille que si temps de tranches + compression ≤ part × temps
écoulé, sinon elle cède. Résultat : ~550–690 ms sous charge, p99.9 au niveau
de la référence (0,46–0,74 ms selon le run, contre 0,79–0,86 pour Valkey).

Signal d'inactivité : aucune lecture réseau depuis 1 ms (`note_read`, un
compteur par lecture) → pas de plafond (~50 ms sur serveur inactif). Écarté :
« le `yield` est revenu tout de suite » — des requêtes déjà arrivées dans le
noyau attendent que la boucle les relève ; la save comblait ces trous et le
p99.9 remontait à 0,87 ms.

**Depuis le 2026-10-20 : le plafond n'est qu'un plancher.** Le défaut de la
version monoio (ne pas voir les requêtes déjà arrivées dans le noyau) est
corrigé par `IORING_SQ_TASKRUN` : quand la boucle n'a plus rien pour les
clients et que le noyau n'a rien pour nous, la save avance sans plafond
(RUNTIME_ARCH.md §8.2). Le tour ne prend sur les clients que ce qui manque à la
save pour atteindre sa part, repos compris. Sous charge p1 avec 2 workers
io-wq (la boucle a ~20 % de temps libre) : 877–896 ms → 158–159 ms, latence
inchangée.


**Plancher sous saturation (mesuré 2026-10-21/22).** Les 10 % sont un plancher : au repos la
save prend tout (RUNTIME_ARCH.md §8.2). YCSB à 100 threads sur 1 cœur : save de 166 Mo en
118 s pour 11,8 s de CPU (exactement 10 %) : le CPU 0 était plein (idle 0–1 %, softirq 37 %
non compté au thread). Avec les envois délégués, le même cœur garde 16 % de repos et la
save passe de 8,5 s à 1,5 s (47 % du CPU). Coût d'une save lente : plus de copies de la
barrière (+535 Mo vus sous YCSB), GC et éviction bloqués plus longtemps. Piste : **plancher
adaptatif** qui monte avec la mémoire des copies (puis avec la proximité de `maxmemory`), et
sortir crc + zstd de la boucle (worker de persistance, DURABILITY_DESIGN.md §16). Mesure à
faire d'abord : coût par clé d'une save sur des données YCSB (Hash 1 champ de 100 o
aléatoires) machine au repos, réparti DFS / crc / zstd (2,4 µs/clé vus sous charge et avec
un jeu, contre 0,28 µs/clé sur des String de memtier).

## Saves automatiques (2026-10-20)

Calquées sur Valkey (`save`, `stop-writes-on-bgsave-error`, `LASTSAVE`, `INFO persistence`),
`radixox/src/exec/autosave.rs` (sans I/O, testé seul) branché dans le cœur :

- **Règles** : `RADIXOX_SAVE`, syntaxe de `save` (paires `<secondes> <changements>`), défaut de
  Valkey `3600 1 300 100 60 10000`, `""` = désactivé. Invalide → refus de démarrer.
- **Déclenchement** (timer toutes les 100 ms, le `serverCron` de Redis) : une règle est atteinte
  si `dirty ≥ changements` et plus de `secondes` depuis la dernière save réussie (au départ : le
  démarrage) ; pas de BGSAVE en cours ; après un échec, 5 s avant de réessayer.
- **`dirty`** : compté avant l'exécution, par élément (`Cmd::write_weight` : MSET ses paires, DEL
  ses clés, HSET ses champs, FLUSHDB la taille de la base). Majorant : une écriture sans effet
  compte aussi (Redis ne compte que les changements réels). Fin de BGSAVE réussi : `dirty -=
  dirty au début` (les écritures pendant la save ne sont pas dans le dump) ; SAVE : `dirty = 0`.
- **Échec** (démarrage ou écriture) : `rdb_last_bgsave_status:err` ; avec des règles actives et
  `RADIXOX_STOP_WRITES_ON_BGSAVE_ERROR` (oui par défaut), les écritures des clients
  authentifiés reçoivent `-MISCONF …` jusqu'à une save réussie ; les lectures passent.
- **Arrêt** : règles actives ⇒ save sur SIGINT / SIGTERM, comme Redis (`RADIXOX_SAVE_ON_EXIT`
  force l'un ou l'autre).
- **`INFO`** passe par le cœur (`After::Info`) : `# Server`, `# Persistence` (`loading`,
  `rdb_changes_since_last_save`, `rdb_bgsave_in_progress`, `rdb_last_save_time`,
  `rdb_last_bgsave_status`, `rdb_last_bgsave_time_sec`, `rdb_current_bgsave_time_sec`,
  `rdb_saves`, `aof_enabled:0`), `# Stats`.
- Tests et scripts de bench : `RADIXOX_SAVE=""` (Valkey y tourne avec `--save ""`).
- Pas fait : `CONFIG GET/SET save` (pas de commande CONFIG), `BGSAVE SCHEDULE`, `rdb_last_cow_size`
  (toujours 0 ici).



## Une save à la fois par processus ; arbre détruit pendant une save (2026-10-28)

Les slabs de valart, des ZSet et des List sont **globaux** : leur état de save est celui du
processus, pas d'un arbre. Avec plusieurs arbres dans un processus (tests du faux noyau à
plusieurs nœuds, `URING_SEEDS=3000`), trois défauts se cachaient :

- **Arbre détruit pendant une save** : l'état « save en cours » des slabs globaux lui
  survivait, et toutes les saves suivantes tombaient (« vidage pendant une save », 10 tests
  en cascade). `impl Drop for OxidArt` termine sa save et vide une fois.
- **Vidage des différés pendant la save d'un autre arbre** : `drain_deferred` attend
  désormais qu'aucune save globale ne soit active (ses images peuvent encore lire ce qui
  est différé).
- **Deux saves simultanées** : `OxidArt::save_busy()` (cet arbre ou un slab global en save) ;
  `BgSave::start` et la save synchrone refusent alors (« Background save already in
  progress »), comme Redis. Pour un seul arbre (production), rien ne change.

Passe longue `URING_SEEDS=3000 cargo test -p radixox --lib` : 75/75 (avant : 5 à 10 échecs).

## COW dans une arène de save, réserve du GC prêtée (conception 2026-12-17, ABANDONNÉE le même jour pour la save sans COW ci-dessous ; mesures toujours valables)

### Mesure de l'existant (2026-12-17, `scripts/same_limit.sh`, `INFO` `save_cow_*`)

1 Gio `allkeys-lru`, 60 clients Zipf 1:4 + 7 lecteurs lents, BGSAVE au début de la mesure,
`RADIXOX_SAVE_RESERVE=256mb` (pour que les écritures passent), trois passes :

| | A | B | C |
|---|---|---|---|
| save | 4 s | 3 s | 4 s |
| SET/s | – | 12 k | 16 k |
| nœuds capturés | 31,1 k | 29,5 k | 43,5 k |
| feuilles / enfants copiés | 40,6 k / 147 k | 39,3 k / 138 k | 59,2 k / 196 k |
| tas alloué par les captures (net) | 7,3 Mio | 7,2 Mio | 8,5 Mio |
| pool alloué par les captures | 0 | 0 | 0 |
| valeurs tenues par la seule image à la fin | 88 Ko | 88 Ko | 135 Ko |
| pic du tas / du registre pendant la save | +9,2 / +11,2 Mio | +11,8 / +21,5 Mio | +10,4 / +22,1 Mio |

Save sans trafic : +2,1 Mio de tas (écrivain), +0 au registre.

- **~200–245 o par nœud capturé, ~0,7 capture par SET** : `Vec` d'images (capacité 4,5 Mio,
  puissances de deux) + `BTreeMap` (2,5–3,8 Mio, ~87 o par image). Moins de 1 % de la limite.
- **Anciennes valeurs retenues négligeables** : les SET vont surtout à des clés neuves, une
  clé chaude n'est capturée qu'une fois.
- **Le reste de la hausse du registre (~+12 Mio) = données neuves** écrites pendant la save
  (éviction en pause). Avec `save_reserve` 0, c'est lui qui faisait refuser presque toutes
  les écritures de la save (54 à 65 k `-OOM` à 1 Gio), plus que le COW.
- **Défauts** : capacité des `Vec` gardée après chaque save (`clear_images`, `truncate` de
  `leftover`) ; doublement des `Vec` (pic caché à la réallocation) ; `BTreeMap` et `Vec` dans
  le tas, hors de toute borne propre à la save.
- Non expliqué : avec la réserve de 256 Mio, 60–80 k ops/s contre ~240 k sans (à voir).

### Décisions (utilisateur, 2026-12-17)

1. **Arène de save** : ce qui meurt avec la save est alloué en bump dans des blocs du pool
   (64 Kio) pris pour elle ; ce qui lui survit (valeurs et nœuds neufs) est alloué
   normalement. À la fin, objets relâchés, puis les blocs rendus d'un coup.
2. **GC mort pendant la save** ; sa réserve lui est prise (sauf `GC_MIN`, 2 pages) et sert
   aux écritures et à l'arène. Copies et données neuves épuisent la place → `-OOM`
   jusqu'à la fin de la save, sans attente ni éviction (déjà le cas, 73ca08c).
3. Pas de pré-éviction ni de GC avant la save pour la faire tenir : la réserve du GC est
   déjà faite de pages vides.

### Arène

- Blocs pris dans les pages vides du pool (la réserve prêtée), **jamais marqués par le GC**,
  comptés au registre à la prise (garantie stricte inchangée). Bump par bloc, pas de
  libération individuelle.
- Y vont : enregistrements d'image, suffixes copiés (> 7 o), copies des petits Hash/Set
  (`HashSmall`, `SetSmall`), segments de l'index. Les **valeurs** n'y vont pas : l'image en
  garde un clone (rc + 1), l'ancienne valeur reste dans son bloc d'origine.
- **Enregistrement d'image**, contigu : en-tête (préfixe, tag, self-val, échéance, nombre
  d'enfants, nombre de feuilles), puis les enfants `(radix, idx)`, puis les feuilles
  (radix, tag, valeur, échéance, suffixe). Remplace `childs` / `leaves` aplatis : plus de
  doublement, plus de capacité gardée. Un enregistrement ne chevauche pas deux blocs
  (le plus gros, nœud de 256 entrées, tient dans un bloc).

### Index : table de hachage extensible

Besoins (`SaveBarrier`) : une insertion par nœud capturé (jamais deux, le bit `intact` le
garantit), `peek` et `take` quand le parcours atteint le nœud, vidage à la fin ; **aucun
parcours ordonné** (le `BTreeMap` trie pour rien).

- Entrée 8 o : indice du nœud (`u32`), position de l'image (`u32` : bloc + décalage en
  unités de 8 o).
- Segments d'un bloc (8 192 entrées), adressage ouvert, hachage multiplicatif, sondage
  linéaire : un défaut de cache par recherche en général.
- Répertoire de 2^p segments ; segment rempli à ~75 % → coupé en deux sur le bit de hachage
  suivant (un bloc neuf, la moitié des entrées y passe ; l'ancien segment est réécrit sur
  place). Pas de rehachage global. ~23 segments pour 140 k images.
- `take` : entrée marquée consommée, sans pierre tombale (rien n'est rendu avant la fin, un
  nœud n'est pris qu'une fois) ; compteur à part pour `pending_images`.
- ~11 o par image (8 o à 75 %) contre ~87 o mesurés pour le `BTreeMap`.
- Écartés : table directe par indice de nœud (pages touchées presque toutes par des
  écritures aléatoires, ~24 Mio à 6 M nœuds) ; position rangée dans le nœud (un slot libéré
  pendant la save est réutilisé, l'image doit se retrouver par l'indice) ; journal trié (ni
  les captures ni le parcours ne suivent l'ordre des indices).

### Admission : une capture n'échoue jamais au milieu d'une écriture

Pendant une save, le coût d'une écriture inclut la borne de l'image du nœud qu'elle
touchera s'il est encore intact. Le nœud est connu par l'indice AMAC avant l'exécution de la
commande (l'admission se fait commande par commande après `amac_descend`) : borne exacte
`image_bound(nœud)` (en-tête + enfants + feuilles + suffixes). Sans place dans l'arène :
`-OOM` avant toute modification. Une écriture qui touche plusieurs nœuds (split, nœud
parent) : borne de chacun.

### Fin de save

- `barrier.finish` : plus aucun accès aux images.
- Par tranches (comme aujourd'hui, `drain_deferred` : relâcher 480 k valeurs d'un coup
  prenait ~9 ms) : rc − 1 des valeurs `Bytes` des feuilles d'image et des clones gardés par
  les copies de petits conteneurs.
- Compteur d'objets vivants à 0 → **tous les blocs de l'arène rendus d'un coup** au pool :
  sa réserve du GC est reconstituée sans compactage. Ne restent que les trous des anciennes
  valeurs (0,1 Mio mesuré), que le GC reprend avec ses 2 pages.

### Gains attendus (à vérifier)

- Mémoire du COW : ~8 → ~4 Mio à 1 Gio (index ~3,8 → ~0,5 Mio, capacité perdue des `Vec`),
  0 gardé après la save, 0 trou.
- `-OOM` pendant la save : ~0 à la charge mesurée (pic +22 Mio contre ~28 Mio de réserve du
  GC à 1 Gio), sans clé en moins (réserve déjà payée).
- Recherche en une ligne au lieu de 4–5 niveaux de `BTreeMap`.

### Ordre

1. Tests : écritures qui dépassent la place pendant une save (`-OOM` sans attente, 0
   infraction) ; fin de save (écritures reprises, blocs de l'arène rendus, réserve du GC
   reconstituée) ; capacité rendue après la save ; fuzz des images contre l'existant
   (`test_diff`, `test_save`).
2. Arène + enregistrements + index pour oxidart (barrière générique sur la position).
3. Admission avec `image_bound` via l'indice AMAC.
4. Prêt de la réserve du GC pendant la save (`oom_limit` : `GC_MIN` seulement).
5. Mesure `same_limit.sh` tendu (`-OOM` pendant et après la save, débit, `save_cow_*`).
6. Puis valart, ZSet, List, bitset (chacun a son COW de save).

### Questions ouvertes

- GC du pool entièrement arrêté pendant la save, ou seulement les blocs de l'arène exclus ?
- Enregistrement de feuille compacté (40 o aujourd'hui) ?
- Débit avec `RADIXOX_SAVE_RESERVE` élevé (voir plus haut).

## Save sans COW : nœud vidé à la première écriture (conception 2026-12-17 ; côté oxidart implémenté le 2026-12-17, voir « État » en fin de section)

Décisions de l'utilisateur, 2026-12-17 : plus d'images de nœud en mémoire. À la première
écriture sur un nœud intact pendant une save, **toutes ses feuilles T0 (et sa valeur
propre) sont écrites dans un second flux, le flux COW**, puis son bit `intact` passe à 0.
Le bitmap existant répond seul à « déjà réglé ? » : 0 octet de plus par clé ni par nœud.
But : plus de pic mémoire pendant une save, éviction et GC actifs sous `maxmemory`.

### Même idée que Valkey 9.2 (save sans fork), mieux adaptée à l'arbre

Valkey 9.2 (`forkless-policy prefer-forkless`, blog « Fork()-less Save and Full Sync »,
issue valkey-io/valkey#2878) : une écriture sur une clé pas encore sauvegardée la fait
sauvegarder d'abord ; chaînes ≤ 512 o copiées en mémoire, au-delà client bloqué jusqu'à
l'écriture (jusqu'à ~75 ms mesurés sur de grosses listes) ; suivi par « époque » de 4 o par
clé ; clés dans le désordre dans le même RDB ; itération dans un thread de fond (file sous
mutex) ; aucune borne mémoire décrite si le disque est lent. Mesuré (synchro complète
6 Go) : pic 12,4 → 6,3 Go, COW 5,9 Go → 0, p99 écritures +50 %, synchro +20 %.

Ici : suivi par nœud avec le bit `intact` (0 o par clé) ; grosses valeurs clonées, jamais
d'attente du client pour elles ; mémoire bornée si le disque traîne ; mono-thread.

### Règles

- **Vider un nœud** = écrire dans le flux COW chaque feuille T0 (clé complète : préfixe
  connu de la descente + radix + suffixe ; valeur ; échéance ; clés expirées à T0 sautées)
  et la valeur propre, puis `intact` ← 0. Une écriture suivante sur le nœud voit 0 : rien.
- **Est vidé avant d'être changé** tout nœud dont le contenu, le préfixe ou le parent
  change pendant la save : écriture, suppression, découpe, fusion (source *et* nœud
  absorbé), réparentage. Le parent change en touchant la ligne du nœud : déjà en cache.
- **Le parcours lit l'arbre vivant** : nœud intact → écrit ses feuilles (flux principal) et
  passe le bit à 0 ; nœud à 0 → saute ses feuilles ; dans les deux cas descend dans ses
  enfants. Plus d'images, d'index ni de squelette. Un emplacement libéré a été vidé ; réutilisé,
  il n'est jamais intact (règle actuelle). Les enfants intacts déplacés ont été vidés.
- **Invariant** : flux principal ∪ flux COW = T0, disjoints, chaque clé une fois. Union
  vérifiée par les tests contre une copie T0.
- **Parcours en ordre lexicographique strict** (feuilles et enfants dans l'ordre des radix,
  au lieu de « frères dans un ordre quelconque », §5) : sert à la fusion au chargement.
- **Grosse valeur** (≥ `COW_SERIALIZE_MAX`, à fixer) : pas écrite dans la commande ; clone
  (rc + 1, ligne d'en-tête déjà préchargée) + chemin dans la **liste des objets lourds**.
  Même liste pour les suppressions massives (sous-arbre détaché, DEL d'un gros conteneur) :
  gardés en vie, sérialisés par les tranches de la save à la fin du parcours, puis lâchés
  (le rc − 1, accès mémoire compris, a lieu là, hors du chemin chaud, avec son préchargement).
- **Enregistrement borné** : au-delà de `COW_FLUSH_MAX_BYTES` par vidage (nœud large de
  grosses valeurs), les feuilles suivantes vont dans la liste des objets lourds.
- **Conteneurs** (Hash, Set, ZSet) : même règle sur leurs propres nœuds et bits,
  enregistrement (clé, champ, valeur) ; List et bitset gardent leur mécanisme actuel.
- **Expiration paresseuse** suspendue pendant la save, comme aujourd'hui. **Compactage des
  nœuds** toujours gelé en v1 (il déplace les idx de la pile du parcours).

### Coût dans le chemin chaud et AMAC

Ne paie que la première écriture sur un nœud intact. Mesuré à 1 Gio tendu : ~0,7 vidage par
SET, ~1,4 feuille par nœud vidé, soit ~0,4 valeur sœur à lire par SET en plus de la valeur
écrite (déjà préchargée par PF2). On assume le défaut de cache, mais caché par l'AMAC :

- **PF1 (frame k + 4)** : avec le nœud, le mot du bitmap `intact` qui le concerne (save
  active seulement).
- **PF2 (frame k + 2)** : le nœud est en cache ; si save active et bit à 1, préchargement des
  **premières** valeurs sœurs seulement (`SISTER_PREFETCH_HEAD`, 1 ou 2) : Zen 4 tient ~22
  défauts en vol (reference_zen4_mab), un nœud large ne doit pas évincer les préchargements
  des autres frames.
- **Exécution (frame k), vidage d'un coup, en pipeline** (décision utilisateur 2026-12-17) :
  au début du vidage, les K premières sœurs sont en vol (`SISTER_PREFETCH_AHEAD` = K, les
  premières déjà lancées par PF2) ; puis **au début de la copie de chaque `SharedByte` i, on
  lance la sœur i + K**. La copie de i (CPU) recouvre le chargement de i + K (mémoire) :
  au plus K chargements en vol, un seul défaut d'amorçage par nœud quelle que soit sa taille.
  Les pointeurs sont dans le nœud, déjà en cache. Même principe que l'écriture différée du
  parcours (`PIPE_DEPTH`, §4bis). Copie dans le tampon COW (écriture séquentielle), ou clone
  pour les grosses valeurs.
- Hors des séries AMAC (`exec_normal`) : défauts payés directement, cas rares.
- Plus aucun rc + 1 sur toutes les sœurs ni rc − 1 en fin de save (coût de la COW actuelle).

### Fichiers et tampons

- Deux flux (principal, COW), **deux tampons `O_DIRECT` alignés chacun, quatre en tout** :
  l'un se remplit pendant que le noyau écrit l'autre.
- **Préallocation** (`fallocate`, déjà dans `fs_task.rs`) : estimation haute (taille du
  dernier dump + marge ; borne pour le flux COW), agrandie par morceaux si dépassée,
  `ftruncate` à la taille réelle à la fin. `ENOSPC` connu dès le début, pas de mise à jour
  de taille par écriture en `O_DIRECT`.
- **Disque en retard** : une commande ne peut pas s'arrêter au milieu d'une fenêtre AMAC ;
  l'admission vérifie avant la fenêtre la place dans le tampon COW pour le pire cas
  (écritures de la fenêtre × `COW_FLUSH_MAX_BYTES`), sinon la connexion attend (comme les
  écrivains de l'AOF, DURABILITY_DESIGN.md §7.6).
- **Format** : flux principal trié ; flux COW découpé en **séries triées** (chaque tampon trié
  par clé avant écriture, via un petit tableau de positions). Pas de fusion sur disque :
  **le chargeur fusionne** flux principal et séries (tas de k têtes) et donne un seul flux
  trié au constructeur en masse (§5). Save finie à la dernière écriture ; disque écrit une
  fois (le SSD SATA fixe déjà la durée : 3–4 s à 1 Gio, insensible à 10 % ou 20 % de CPU).
  Le flux COW est ajouté au même fichier (une seule écriture atomique : fsync, rename).

### Conséquences sous `maxmemory`

- **Éviction reprise pendant la save** : évincer vide le nœud (valeur sur disque) puis rend
  la mémoire tout de suite. Fin des `-OOM` de save dus à l'éviction en pause.
- **GC du pool actif** : aucun pointeur gardé d'une tranche à l'autre hors des clones de la
  liste des objets lourds (rc > 1, recopiés par le GC, project_gc_copy_shared).
- **Réserve de save presque fixe** : 4 tampons + liste des objets lourds bornée, au lieu
  d'une réserve proportionnelle au débit d'écriture.

### Ordre

1. Tests : save sous écritures (insertions, écrasements, suppressions, découpes, fusions,
   évictions, sous-arbres supprimés) = T0, contre une copie T0 (`test_save`, `test_diff`) ;
   ordre lexicographique du flux principal ; chargement avec séries ; disque lent.
2. Parcours lexicographique + format (séries) + chargeur fusionnant.
3. Vidage des nœuds + 4 tampons `O_DIRECT` + préallocation ; retrait des images.
4. Liste des objets lourds ; enregistrement borné ; admission avant la fenêtre.
5. Préchargements PF1/PF2 et pipeline du vidage, mesurés (débit pendant la save vs sans save).
6. Éviction et GC actifs pendant la save ; mesure `same_limit.sh` tendu contre la save actuelle.
7. Conteneurs ; réécriture de l'AOF par le même mécanisme (décidé).

### État (2026-12-17)

**Fait, côté oxidart** (`oxidart/src/save.rs`, `lib.rs`, `load.rs`) :
- plus d'images ni de `SaveBarrier` pour les nœuds oxidart : bitmap `intact` seul ;
  `before_write` vide le nœud (`save_flush` : chemin par les `parent_idx`, clés > `pos`
  écrites dans `OxidSave::cow`, grandes chaînes > `COW_INLINE_MAX` = 16 Kio et conteneurs
  dans `OxidSave::heavy`) ;
- **trouvé en implémentant** : garder des idx dans la pile du parcours d'une tranche à
  l'autre n'est pas sûr sans images (une fusion `normalize` libère le nœud absorbé et
  raccroche ses enfants intacts à un parent déjà fini). Le parcours ne garde donc que
  `pos` (dernière clé traitée) et **redescend de la racine à chaque tranche** (`seek`) :
  une restructuration ne déplace jamais une clé dans l'ordre lexicographique. Une pause
  n'est permise qu'après avoir avancé `pos` (sinon boucle sans fin à budget 1) ;
- ordre de vidage dans `normalize` : l'enfant absorbé est vidé avant la libération de
  son parent (son chemin se lit par les `parent_idx`) ;
- sous-arbres détachés pendant le parcours (`cut_prefix` : UNLINK préfixe, FLUSHDB,
  `deln`) : nœuds partiellement parcourus vidés, puis parcourus dans les correctifs
  (**remplacé le 2026-12-19** : parcourus à leur place dans la section principale, voir
  « Sous-arbres détachés dans l'ordre ») ;
  `deln` pendant une save compte les clés et diffère la libération (`free_after`) ;
- format v5 : section principale (ordre lexicographique strict), `T_END`, correctifs
  (sous-arbres détachés, valeurs gardées, puis `cow`), `T_END`. Chargement : masse puis
  correctifs insérés par `set_raw` (doublon refusé) ; condensé compris ;
- tests : `random_restructuring_during_save`, `merges_and_splits_ahead_of_walk_keep_t0`,
  `overwritten_before_walk_go_to_patches`, plus tous les tests de save existants.

**Fait, côté serveur** (`radixox/src/exec/bgsave.rs`) : les correctifs partent sur disque.
Dès que `cow` atteint `SPILL_CHUNK` (2 Mio) et qu'aucun vidage n'est en vol, le parcours le
prend (`save_cow_take`) et l'écrit dans `<tmp>.cow` (second fichier, même file
d'écriture que le dump, `O_DIRECT` sous `maxmemory` comme lui). Le curseur est retenu
avant la queue (`hold_tail`) : à la fin du parcours, le fichier est relu par morceaux de
`CHUNK` (`Op::FileRead`, `pread`) et recopié dans le dump (compressé avec lui) ; la queue
restée en mémoire suit, puis `T_END`. `<tmp>.cow` est supprimé à la fin comme à
l'abandon. `INFO persistence` : `rdb_last_bgsave_cow_spilled` (octets vidés sur disque).
Tests : `bgsave_spills_patches_to_disk_and_reads_them_back` (faux noyau),
`bgsave_under_writes_spills_patches_and_dumps_t0` (binaire, 200k clés réécrites sous
`maxmemory`, dump = T0).

**Trouvé en passant** : une libération par tranches (FLUSHALL, UNLINK de préfixe) est gelée
pendant la save, mais `free_step` la comptait comme du travail : la boucle au repos tournait
dessus sans jamais donner sa tranche à la save (blocage). Elle ne compte plus pendant une
save (`free_jobs_ready`).

**Fait : éviction pendant la save** (`maxmemory` et évicteur TTL). Premier essai, éviction
partout : **12,7 Mio au-dessus d'un plafond de 64 Mio** (22 infractions) — évincer dans un
nœud intact le vide dans les correctifs (mémoire en plus) alors que ce qu'il rend n'est que
des trous du pool jusqu'au GC. Règle retenue :
- l'éviction ne visite que les nœuds **déjà réglés** (`save_settled` : bit `intact` à 0 —
  finis par le parcours, vidés, ou créés après T0) : aucun vidage, sauf un parent encore sur
  le chemin du parcours qu'un enfant évincé vide (`normalize`), une fois par nœud au plus ;
  la part évinçable grandit avec le parcours ;
- seulement les valeurs que la save ne tient pas (`written_in_patches` : en ligne,
  ≤ `COW_INLINE_MAX`) : grandes chaînes et conteneurs restent tenus jusqu'à la fin, les
  évincer perdrait la clé sans rien rendre ;
- admission : une écriture qui ne tient pas **attend** (≤ `MEM_WAIT_MAX`) que le parcours
  règle d'autres nœuds (`save_walking`), sans réévincer à chaque réveil (sinon 64 clés par
  milliseconde : 27k clés évincées pour 1 000 écritures) ; ou que les correctifs partent
  sur disque (`BgSave::draining`) plutôt qu'évincer.
Mesuré (test `writes_keep_evicting_during_a_save`, 64 Mio pleins, `allkeys-random`) :
0 infraction ; `-OOM` pendant la save de ~100 % à 0–42 % ; reste dû aux trous que le GC
n'a pas encore évacués et aux tampons de la save (morceaux de 2 Mio) pris sur les données
(quelques Mio évincés pour eux à 64 Mio).

**Fait : tampons prêtés par la réserve du GC** (idée de l'utilisateur, 2026-12-17). Avant,
une save allouait ses tampons au démarrage (2,5 Mio × 3, plus la copie alignée `O_DIRECT`,
plus jusqu'à 64 Mio de brut en attente de compression) : sur une base pleine, pris sur les
données (éviction ou `-OOM` au démarrage de chaque save). Maintenant :
- le pool prête des pages entières de la réserve du GC (`pool::lend_page`, au plus la
  réserve, `max(2 pages, vivants / 32)`), déjà retirée de la limite des données ; comptées
  dans la réserve tenue, hors du réutilisable ; le GC ne démarre pas de passe tant qu'il ne
  lui reste pas une page (`gc_budget`), et marque dans ce qui reste ;
- `SAVE_BUFS` = 4 tampons : une page chacun, ou des parts égales (1 Mio à 64 Mio de
  `maxmemory`, réserve de 2 pages) ; sans pool, 4 × 1 Mio alignés sur le tas ;
- le sérialiseur s'arrête à `STAGE_LIMIT` = 64 Kio (`save_step_limited`), les grandes
  chaînes partent par morceaux (`COPY_PIECE`, la sortie ne grossit jamais d'une valeur
  entière) ; la sortie est compressée (`compress_into`) ou recopiée tout de suite dans le
  tampon du dump ; tous les tampons en attente du disque, la production s'arrête ;
- les correctifs passent d'oxidart à leur tampon à chaque tranche (`save_cow_move`) ;
  plein, il part dans `<tmp>.cow` ; à la fin du parcours : fichier relu dans un tampon,
  puis le tampon en cours, puis ce qui reste en mémoire ;
- `O_DIRECT` sans recopie (`Direct::prepare_padded`) : tampons alignés, dernier bloc
  complété de zéros sur place, fichier tronqué à sa fin logique comme avant.
Mesuré (`writes_keep_evicting_during_a_save`, 64 Mio pleins) : `-OOM` pendant la save
0 à 2 sur 3 000 à 9 000 écritures (avant : 0 à 42 %), une clé évincée par clé écrite (avant :
~27), 0 infraction, pic 53–54 Mo.

Limite : une entrée de conteneur (champ de Hash, membre) part entière dans la sortie du
parcours, au-delà de `STAGE_LIMIT` si elle est grande.

**Toujours en `O_DIRECT` (2026-12-30)**, saves et AOF, `maxmemory` ou non (repli sur le cache si
le système de fichiers refuse). Avant, sans `maxmemory`, la save passait par le cache de pages.
Mesuré sur SSD SATA (300 000 clés de 1 000 o aléatoires, 80 K/s demandés, `everysec`,
`target/epoll-scripts/why.py`), latence max pendant une réécriture : 259 ms → 19 et 69 (2
passages) ; save seule en direct : 34 et 55 ; Valkey 5 à 22. RAM en plus : ~4 à 9 Mio.
Sans save (`aofcost.py`, `everysec`), même débit et cache de pages 80 à 530 → 0 Mio ; max 1 à
9 ms contre 2 à 3. **Contrepartie, disque qui cale** (SATA après plusieurs Gio écrits, `fdatasync` de
80 à 260 ms) : le cache de pages servait de réserve cachée ; sans lui, les 4 Mio
d'`aof_max_pending` se remplissent et les clients attendent (max 48 à 236 ms contre 2 à 21).
Avec `RADIXOX_AOF_MAX_PENDING_MB=64` : 4 ms (un passage).

**Reste** : préallocation (`fallocate` / `ftruncate`) ; une écriture
dans un nœud intact le vide sans que l'admission ne compte ce vidage (borné par nœud, mais
pas réservé) ; liste des valeurs gardées non bornée ; lectures qui ne purgent toujours pas
les clés expirées pendant une save (§2.C) ; `same_limit.sh` tendu à refaire machine au repos
(mesuré pendant qu'un jeu prenait 2 cœurs : 49k ops/s contre 139k, -OOM 48 743 contre
65 160 — chiffres de débit inutilisables) ;
préchargements PF1/PF2 et pipeline du vidage ; séries triées fusionnées au chargement (v1 :
insertion clé par clé) ; réécriture de l'AOF par le même mécanisme (elle passe déjà par le
BGSAVE).

### Décisions de l'utilisateur (2026-12-18)

- **Tampons de save hors de la réserve du GC** : le prêt de e1095c8 est retiré
  (`pool::lend_page`, « GC sans passe pendant le prêt »). Avec le GC évinceur
  (MEMORY_ARCH §10.7), le GC est l'éviction : le priver de passe pendant une save ramènerait
  les `-OOM` de save. La save prend ses tampons comme n'importe quelle allocation, dans la
  réserve prête (§10.7) ; ils ne coûtent de la mémoire que pendant la save.
- **`SAVE_BUFS` = 4 × 256 Kio** par défaut (au lieu d'une page ou 1 Mio chacun), réglable
  plus tard selon le disque et la limite.
- **Une seule bitmap : `already_saved`**, un bit par index dans chaque slab logique
  (nœuds oxidart, puis valart, ZSet, List). Elle ne dit que « déjà sauvé » : le parcours
  ne sait pas et n'a pas à savoir si c'est lui ou un vidage dans les correctifs qui l'a
  fait. C'est le sens actuel de `intact` inversé (renommage) ; à étendre aux autres slabs,
  ce qui retire leurs images (`SaveBarrier`). Taille fixée à T0 (longueur du slab) : un
  index au-delà est créé après T0, donc déjà sauvé ; la mémoire de la save est bornée par
  là (1 bit par emplacement, ~600 Kio pour 5 M de nœuds), à prendre dans la réserve prête
  et à compter.
- **Éviction pendant une save : seulement dans les nœuds déjà sauvés** (règle de 3bc9aa8
  maintenue). Évincer dans un nœud non sauvé est refusé : ça brise le contrat d'une save
  exacte à T0. Conséquence pour le GC évinceur (MEMORY_ARCH §10.7) : au début d'une save,
  presque rien n'est évinçable ; dans un bloc désigné, les valeurs de nœuds non sauvés sont
  déplacées, jamais évincées, et le rendement des passes baisse d'autant.
- **Compactage des nœuds pendant une save : permis** (décidé). Le parcours ne garde plus
  d'idx (seulement `pos`), le gel n'a plus de raison d'être ; le bit `already_saved` suit
  le nœud déplacé. Nécessaire pour que le GC évinceur rende des blocs de pages de nœuds
  pendant une save.

### Save brute + thread de fusion (décision de l'utilisateur, 2026-12-18)

Remplace les « séries triées fusionnées par le chargeur » et le passage par `<tmp>.cow`
relu en fin de dump.

- **La save écrit deux fichiers bruts, sans zstd** : flux principal (trié) et flux des
  correctifs (séries triées, une par tampon de 256 Kio). Plus de contexte zstd dans le
  thread métier (aujourd'hui niveau 3 en flux, fenêtre 1 Mio : ~2,5 Mio non comptés). La
  save T0 est valide dès que la paire est écrite et `fsync` : `LASTSAVE` à ce moment.
- **Les 4 tampons de la save (4 × 256 Kio = 1 Mio) sont prêtés au thread de fusion** :
  aucune allocation de plus, une nouvelle save ne démarre pas avant leur retour (« une save
  à la fois »). Le thread lit la paire, fusionne en un seul flux trié, compresse, écrit,
  `fsync`, prévient la boucle (`eventfd`) ; le thread métier fait le `rename` et reprend les
  tampons. Plantage pendant la fusion : au démarrage, la paire est fusionnée puis chargée
  (même code). Le chargeur ne lit plus qu'un flux trié (construction en masse).
- **Le thread ne touche à rien du métier** : ni l'allocateur global (mono-thread, sans
  atomiques), ni les slabs, ni les statiques. E/S bloquantes (`pread` / `pwrite`, `O_DIRECT`).
- **zstd sans allocation** : `ZSTD_initStaticCCtx` dans un tampon fourni (feature
  `experimental` de `zstd-safe`, déjà active). Compression par morceaux (`ZSTD_compressCCtx`,
  une trame par morceau de 64 Kio) : la fenêtre est le morceau lui-même, pas de tampon de
  fenêtre en plus. Mesuré (`ZSTD_estimateCCtxSize_usingCParams`, libzstd 1.6.0) :

  | niveau | fenêtre | contexte |
  |---|---|---|
  | 3 | 8 / 16 / 32 / 64 Kio | 71 / 117 / 209 / 393 Kio |
  | 19 | 8 / 32 / 128 / 256 Kio | 256 / 512 / 2 304 / 3 328 Kio |

  v1 retenue : **niveau 3, fenêtre 64 Kio (`windowLog` 16, `hashLog`/`chainLog` 14)**. Plus
  fort plus tard (budget plus grand, à mesurer sur un vrai dump). Chargeur : `DCtx` ~93 Kio,
  chaque trame décompressée d'un coup dans 64 Kio.
- **Budget v1 du thread (1 Mio = les 4 tampons)** :

  | usage | taille |
  |---|---|
  | pile (page de garde `mprotect` comprise) | 240 Kio |
  | contexte zstd (niveau 3, fenêtre 64 Kio) | 393 Kio |
  | morceau fusionné brut (= fenêtre, entrée de zstd) | 64 Kio |
  | sortie compressée (`ZSTD_compressBound(64 Kio)`, alignée `O_DIRECT`) | 68 Kio |
  | lecture du flux principal | 128 Kio |
  | lecture des correctifs | 128 Kio |
  | marge | 3 Kio |

  Pile à 240 Kio et non 256 pour tenir dans 1 Mio ; à réduire après mesure de la pile
  réelle (zstd en un coup en demande peu).
- **Correctifs à plusieurs séries** : la lecture des correctifs est découpée en fenêtres de
  4 Kio par série, 32 séries par passe. Au-delà (correctifs > 8 Mio), passes
  intermédiaires sur le fichier des correctifs. Cas courant : correctifs ~1 % du dump.

### État : save brute + thread de fusion (implémenté le 2026-12-19)

Consigne de l'utilisateur : « sans se soucier de la pression mémoire » ; la mémoire de la
save suit la mémoire utilisée, comme la réserve du GC.

- **Deux fichiers bruts** (`radixox/src/exec/bgsave.rs`) : `<tmp>.main` reçoit la sortie
  du curseur jusqu'à la queue (en-tête, section principale, `T_END`, valeurs gardées) ; `<tmp>.cow` reçoit les correctifs au fil du parcours, puis, à partir
  de `at_tail`, la sortie du curseur (correctifs restés en mémoire, `T_END`) et le pied.
  **Bout à bout, la paire est exactement le format v5** : chargeur inchangé. crc par flux,
  combiné (`crc32fast::Hasher::combine`) pour le pied. Plus de zstd dans le thread métier,
  plus de relecture de `<tmp>.cow` (`FileOp::Read`, `Op::FileRead` retirés).
- **Fin** : écritures → fsync de `.main` puis de `.cow` (la boucle tronque aussi les fins
  `O_DIRECT`) → **thread de fusion** (`exec/merge.rs`) : lit les deux fichiers par
  tampons, une seule trame zstd en flux (`ZSTD_initStaticCStream` dans l'arène, aucune
  allocation), écrit `<tmp>` (écritures bufferisées), `fdatasync`, `fadvise(DONTNEED)` des
  trois fichiers → la boucle attend sa sortie par **`IORING_OP_FUTEX_WAIT` sur le mot `tid`**
  (`CLONE_CHILD_CLEARTID` : réveil par le noyau à la sortie du thread, pile comprise ; pas
  d'eventfd) → `rename`, suppression de la paire, fsync du dossier. `LASTSAVE` au rename
  (la reprise d'une paire après plantage pendant la fusion n'est pas faite : on garde alors
  le dump précédent, comme une save interrompue).
- **Helper de thread** (`radixox/src/thread.rs`) : `clone` direct en assembleur x86_64
  (`CLONE_VM | FILES | FS | SIGHAND | THREAD | SYSVSEM | PARENT_SETTID | CHILD_CLEARTID`,
  sans `SETTLS` : `%fs` partagé, le C n'y lit que le canari), `Mapping` (mmap anonyme
  `NORESERVE`, page de garde), `exited` / `join` (futex). Hors x86_64 : exécution sur
  place. Règles du code d'un tel thread : ni allocation, ni panique, ni état du métier.
  Marche dans le binaire sans libc et dans les processus de test (glibc).
- **Mémoire** (`merge::Plan`) : budget = `utilisée / 32` (registre des pages), entre
  2 Mio et 32 Mio. Un tampon d'E/S = budget / 16 en puissance de deux, de 256 Kio à
  2 Mio ; 4 tampons, pile 256 Kio, et le reste au contexte zstd : la plus grande fenêtre
  de 2^16 à 2^24 qui tient, tables grandies d'autant (`hashLog`, `chainLog`). Niveau :
  `RADIXOX_SAVE_ZSTD` (3 par défaut, 0 = brut). Une seule arène `mmap` : rien de résident
  avant usage, pile et contexte seulement pendant la fusion. Le thread prend deux des
  quatre tampons (lecture, sortie). **Non comptée par le registre des pages** (v1).
  Mesuré : 2 Mio → fenêtre 64 Kio, arène 2,2 Mio ; 114 Mo utilisés → 512 Kio, arène
  3,3 Mio ; plafond (≥ 1 Gio) : fenêtre 16 Mio, tampons de 2 Mio.
- Prêt des pages de la réserve du GC retiré de la save (décision du 2026-12-18) ;
  `pool::lend_page` reste dans le pool, inutilisé.
- Mesure (binaire sans libc, 633k clés de 100 o, valeurs très compressibles) : 66,5 Mo
  bruts en 117 ms, fusion 23 ms → 0,9 Mo ; rechargement identique.

- **Depuis le 2026-12-27**, avec zstd et au moins deux CPU, le thread démarre avec le parcours et a sa
  propre arène (`merge::Parallel`, DURABILITY_DESIGN §17.4). Il lit alors les fichiers bruts tels que
  la save les écrit : sans `O_DIRECT` posé par lui, cache rendu au fil de l'eau.
- **Ajouté après mesure (même jour)** : sans zstd (`RADIXOX_SAVE_ZSTD=0`), le thread ne
  recopie plus la paire dans un troisième fichier : il **ajoute `.cow` au bout de
  `.main`** (`O_DIRECT`, repli `copy_file_range` / lecture + `pwrite`), et `.main` devient
  le dump (7,7 Gio recopiés pour rien sinon). Le thread se fixe sur `RADIXOX_FILE_CPUS`
  (`sched_setaffinity`) ; ses lectures et écritures sont en `O_DIRECT` (`Sink` : relit le
  bloc de tête partiel, complète la fin par des zéros, `ftruncate`, `fdatasync`), sources
  en `fadvise(DONTNEED)` avant et après. Bench 15M clés : fusion brute 21,7 s puis 44 s
  pour 1,75 Go ajoutés — limite du SSD SATA (plein à 82 %, débit soutenu usé), pas du code :
  le `SAVE` au premier plan, inchangé, écrit 8,2 Go en 152 s (~54 Mo/s) sur la même
  machine ce jour-là.

- **Correctifs prioritaires (2026-12-19, après mesure)** : quand le disque ne suit pas,
  les correctifs s'accumulaient dans `OxidSave::cow` (un `Vec`, `drain` en tête : recopie
  du reste à chaque tampon), le parcours prenant les tampons d'écriture. Bench 2M clés
  (~1,1 Gio), `GET`:`SET` 1:1 sans pipeline, 60 connexions, SSD SATA : +1,4 Gio pendant
  la save, p99.9 100 ms, débit 93k. Désormais le parcours est suspendu tant que des
  correctifs restent en mémoire faute de tampon (`BgSave::cow_blocked`), et l'écriture
  suivante prend d'abord un tampon de correctifs (ordre de chaque flux gardé). Même bench :
  save 12,9 s, données vivantes stables (+0), cgroup +88 Mio, débit pendant 164k (avant
  200k), p99.9 1,75 ms ; Valkey 9.2.1 forkless au même moment : 13,6 s, +6 Mio, débit
  pendant 102k (avant 158k), p99.9 9,8 ms. Limite restante : des écritures plus rapides
  que le disque feraient encore grossir les correctifs (le parcours ne peut que s'arrêter).
- **K écritures en vol (même jour, demande de l'utilisateur)** : 8 tampons de budget/32
  (même mémoire, 1 Mio au plafond), jusqu'à `WRITES_IN_FLIGHT` = 6 écritures en vol,
  plusieurs par fichier (offset fixé à la soumission, emplacement dans le `user_data` :
  `K_FILE_W | lane << 8`). Correctifs d'abord ; le principal laisse toujours une place.
  `Direct` garde la fin la plus lointaine par fichier, quel que soit l'ordre des CQE.
  Les tampons pleins partent dès la fin de chaque tranche. Correctifs vidés par curseur de
  tête (`OxidSave::cow_head`, tassés à moitié partis) : le `drain` en tête recopiait tout
  le reste à chaque tampon (tranches de 17 à 56 ms). Mesure (même bench) : fichiers bruts
  4,85 s (55 % de correctifs), tranche max 3,9 ms, p99.99 5,8 ms, +110 Mio ; pas de gain
  net sur ce SSD SATA contre une écriture en vol (4,0 s), la save est dominée par la
  fusion zstd (8 s sur 13,5).
- **io-wq** : `RADIXOX_FILE_CPUS` plafonnait les workers bornés à 1 (les K écritures
  passaient l'une après l'autre) : un worker par écriture en vol (18bec4b). Fichiers
  bruts 1,1 Go en 2,4 s (2 ou 3 cœurs).
- **Correctifs en morceaux de 64 Kio** (`CowBuf`, 489fe7a) : plus de `Vec` qui double.
- **Les tampons ne grossissent jamais (demande de l'utilisateur)** : correctifs en
  attente au-delà d'un tampon d'E/S (`BgSave::cow_full`) → les écritures des clients
  attendent le disque (même parcage que l'AOF en retard, `Gate::over_cap`), les lectures
  continuent ; reprise sous la moitié d'un tampon (`cow_low`, `aof_unpark`). Le parcours
  reste suspendu tant que des correctifs attendent. Bench 2 cœurs (2M clés, 1:1) : mémoire
  +370 → +39 Mio (≈ l'arène), correctifs 530 → 277 Mo, débit pendant la save 140k (166k
  sans le parcage ; ~80k pendant la seconde du parcours), p99.99 7 ms ; Valkey forkless
  2 cœurs : 65k, p99.99 15 ms.
- **Tampons d'E/S de 512 Kio au plus** (8e136f6, 4 Mio en tout) : fichiers bruts 2,44 s
  contre 2,36 s à 1 Mio, même débit disque.
- **Fenêtre zstd de 1 Mio au plus** (`WLOG_MAX` = 20) : zstd -3 sur 100 Mo
  d'enregistrements JSON variés : 64 Kio → 41,4 % du brut, 1 Mio → 37,8 %, 16 Mio →
  37,5 %. Arène au plafond 27,6 → 6,9 Mio (tampons 4 Mio, contexte 2,5 Mio, pile).
- **Pioche de tampons (demande de l'utilisateur)** : 32 tampons de 64 Kio (2 Mio,
  `SAVE_BUFS` × `IO_BUF`) partagés par les deux flux ; le principal ne prend un tampon
  que s'il en reste plus de `COW_RESERVE` = 8 libres, les correctifs prennent toujours.
  La save s'arrête donc d'elle-même quand les correctifs ont besoin de place ; le
  parcage des écrivains reste la borne (correctifs en attente > un tampon : pioche vide).
  Les correctifs d'une fenêtre de commandes passent à la pioche dès la fin de la fenêtre
  (`BgSave::take_cow`), pas à la tranche suivante. 8 écritures en vol
  (`WRITES_IN_FLIGHT`). Le thread de fusion prend toute la pioche (1 Mio en lecture,
  1 Mio en sortie). Pas d'écriture directe des correctifs dans la pioche : les
  encodeurs d'oxidart écrivent dans un `Vec`, `CowBuf` reste une zone tampon vidée tout
  de suite. Bench rx2 (2 cœurs, 2M clés, 1:1) contre 8 × 512 Kio : bruts 2,06 s
  (512 Kio × 6 en vol) / 2,23 s (64 Kio × 16) / 2,05 s (64 Kio × 8) — ~530 Mo/s, la
  limite du SSD SATA dans les trois cas ; mémoire en plus +10 / +7 / +7 Mio ; arène
  6,9 → 4,9 Mio ; débit pendant la save ~200k (avant ~295k) dans les trois cas.
- **Fenêtre zstd réglable** (`RADIXOX_SAVE_ZSTD_WINDOW`, taille à la Redis, demande de
  l'utilisateur) : imposée, prise telle quelle (l'arène grandit d'autant), 1 Kio à
  128 Mio (limite par défaut d'un décodeur zstd). Sans elle : automatique, 1 Mio au plus
  (petit, bon pour `maxmemory`). Sur les valeurs memtier (répétées à plusieurs Mio
  d'écart) : dump 2M clés ~330 Mo à 1 Mio contre 70–120 Mo à 16 Mio.
- **Bench ~8 Gio (15M clés, 2 cœurs rx2, 1:1, 2026-12-19)** : BGSAVE 49–53 s (bruts
  8,3 Go en 17 s, fusion zstd 32–35 s → 1,2–1,6 Go), débit pendant ~200k (avant ~295k).
  Mémoire : pic 9,72 Gio avec la save, **9,75 Gio sans** (même charge, mou des SET de
  tailles aléatoires) → la save ne coûte rien de mesurable en plus (arène 4,9 Mio).
  Queue : SET p99.99 158–242 ms (GET 2,2 ms, sans save 2,3 ms) : écrivains garés le
  temps d'une écriture calée du SSD (PNY CS900, SATA sans DRAM) : écriture de 64 Kio
  max 320 ms = attente max des garés 319 ms, 54 attentes > 10 ms. Passages suivants :
  le disque, saturé (~50 Go écrits en quelques minutes), n'a plus fini les bruts en 70 s.
  Correctif : les correctifs en attente passent à la pioche dès qu'une écriture rend son
  tampon (`bgsave_next`), pas à la tranche suivante bridée par la part de CPU. Log
  `[bgsave]` : écriture max, attente max des écrivains garés, attentes > 10 ms.
- **Même bench, dump sur tmpfs (`/dev/shm`, demande de l'utilisateur : limites hors
  SSD)** : BGSAVE 35,1 s (bruts 8,3 Go en 10,2 s, fusion 24,7 s → 1,57 Go), écriture
  max 3,7 ms, écrivains garés au plus 2,5 ms, SET p99.99 2,6 ms (158–242 ms sur le
  SSD SATA). Débit : avant 299k, parcours 276k (−8 %), fusion 196k (−35 % : zstd sur le
  CPU 1 avec les workers d'envoi). `RADIXOX_SAVE_MERGE_NICE` (0 par défaut) : à 19 ou
  10, débit pendant la save 288–290k mais la fusion n'avance presque plus (save pas
  finie en 75–95 s) : sur 2 cœurs saturés, pas de milieu ; avec un cœur de plus, la
  fusion aurait le sien.
- **Fusion triée : plus utile (mesure du 2026-12-19)**. Rechargement d'un dump brut sur
  tmpfs, même base, save au repos (tout trié) contre save sous charge 1:1 (42 % de
  correctifs, insérés un par un) : 2M clés 495 → 549 ms (+11 %), 15M clés (8,3 Go)
  3,33 → 3,83 s (+15 %), stable sur 3 chargements. Trier 3,5 Go de correctifs coûterait
  plus que les 0,5 s gagnées. Les deux flux n'ont donc plus besoin d'être fusionnés ;
  piste proposée : un seul fichier, tampons de 64 Kio des deux flux entrelacés + index,
  save finie à son fsync, compression en bonus derrière (non décidé).

- **Budget de save fixe sous `maxmemory` (2026-12-20, décision de l'utilisateur)** : le
  travail de la save ne peut pas suivre la mémoire libre dynamiquement ; une save doit
  toujours pouvoir finir. Budget total `merge::save_mem` = `maxmemory` / 128 à la
  puissance de deux en dessous, **1 Mio au moins** (2 Mio à 256 Mio, 4 Mio dès 512 Mio et
  sans limite, plafond). C'est la taille totale permise, découpée en tampons de 64 Kio :
  pendant le parcours, toute la pioche (16 / 32 / 64 tampons, un quart gardé aux
  correctifs) ; la fusion (deux fichiers, après la fin de la save) reprend **la même
  mémoire** (pile 256 Kio, lecture et sortie de budget / 8 chacune, contexte zstd dans le
  reste). Paramètres zstd réduits pour tenir au budget, fenêtre imposée comprise
  (`RADIXOX_SAVE_ZSTD_WINDOW` n'agrandit plus l'arène) ; mesuré au niveau 3 : 1 Mio →
  fenêtre 16 Kio (contexte 328 Kio), 2 Mio → 64 Kio (972 Kio), 4 Mio → 1 Mio (2,5 Mio). Arène `MADV_NOHUGEPAGE`, comptée au registre des pages tant qu'elle vit ; hors
  save, `Core::data_limit` garde le budget libre (INFO `save_buffers`, refus de démarrer
  ou de `CONFIG SET maxmemory` si rien ne reste aux données).
- **Pile des grosses valeurs (2026-12-20, conception de l'utilisateur)**
  (`oxidart/src/save_big.rs`). Une grande chaîne (> `COW_INLINE_MAX`) écrasée pendant la
  save n'est plus gardée jusqu'à la fin dans un `Vec` (une clé allouée par entrée) : un
  clone (rc + 1) et sa clé sont empilés dans des **blocs de 64 Kio prêtés par la pioche**,
  dans le budget de la save. Entrée `[clé][valeur]…[en-tête]`, valeur
  `[clé secondaire][len u32][SharedByte]`, en-tête au sommet (`klen`, octets des valeurs,
  nombre, type, échéance) : on dépile une valeur à la fois, la clé part avec la dernière.
  La clé secondaire (vide pour une chaîne) est là pour les champs de Hash plus tard : le
  format ne dépend pas du type. v1 : chaînes seules ; les conteneurs restent dans `heavy`.
  - **Conteneurs (2026-12-20)** : la pile garde aussi les grosses valeurs (> 16 Kio)
    *dans* les conteneurs, au lieu de les recopier dans les morceaux vidés :
    - **Hash** : valeur clonée, champ en clé secondaire, enregistrement `T_HASH_PART` ;
    - **Set** : membre cloné, `T_SET_PART` ;
    - **ZSet** (grande forme ; la petite borne les membres à 64 o) : la **poignée** du
      membre (charge `u32 poignée | u32 longueur`, gardée jusqu'à la fin de la save
      comme toute poignée libérée pendant), score en clé secondaire, `T_ZSET_PART` ;
      **un membre par entrée** (un enregistrement de ZSet est trié, les gros membres
      d'un ZSet viennent de feuilles différentes) ;
    - **List** : un bloc vidé qui contient une grosse valeur part **en entier** (toutes
      ses valeurs clonées, dans l'ordre) en une entrée, `T_LIST_PART` (un seul morceau
      par bloc, exigé par le chargeur) ; clé de l'entrée = numéro du bloc.
    Les petites entrées restent recopiées dans les morceaux. Le format du dump ne change
    pas : ce sont des `T_*_PART` ordinaires.
  - **Entrée réservée** : une entrée = les valeurs d'une clé, écrites en **un**
    enregistrement (`varint k` en tête). L'émetteur la réserve (`claim`), lit ses
    valeurs dans l'ordre d'empilement (`next`, champ `skip` de l'en-tête) pendant que
    d'autres entrées arrivent par-dessus (la réservée ne grossit plus), puis la marque
    écrite (`release`) ; sa place revient quand elle arrive au sommet. Valeur dans un
    bloc : `[len u32 clé secondaire][charge 8 o][clé secondaire]`.
  - **Morceaux repris tout de suite** : les morceaux vidés par les conteneurs n'étaient
    repris qu'au début d'une tranche du parcours ; or le parcours attend tant que des
    correctifs sont en mémoire : ils s'accumulaient hors du budget, sans compter pour
    garer les écrivains. Ils sont repris à chaque passage des correctifs à la pioche
    (`save_absorb_parts`, `save_cow_pending`).
  - **Dépilée par la save en priorité** : `save_cow_move` écrit d'abord la grosse valeur
    commencée (un enregistrement ne se coupe pas), puis les correctifs ordinaires
    (chemin chaud), puis la pile ; le parcours attend tant qu'elle n'est pas vide
    (`cow_blocked`). Ce qui reste à la fin du parcours est écrit par le curseur (phase
    `Heavy`), la valeur commencée finie en tête de la phase `Tail`.
  - **Blocs** : un prêté au démarrage du BGSAVE ; un de plus quand le sommet est à moitié
    plein, s'il reste un tampon libre et que la moitié de la pioche au plus est prêtée
    (`BIG_LEND_DIV`) ; vides, rendus (un gardé) ; tous repris à la fin de la save.
  - **Pile pleine** (aucun bloc prêté libre) : la pile **emprunte un bloc de 64 Kio au
    tas** (`save_cow_big_stolen` dans INFO), une commande ne pouvant pas attendre au
    milieu d'une fenêtre ; 64 Kio pour un millier de valeurs, au lieu de recopier chacune.
    L'emprunt est remplacé par un tampon de la pioche dès qu'elle peut en prêter un
    (contenu recopié), rendu au tas dès qu'il est vide. Seule une entrée plus grande
    qu'un bloc (clé énorme), ou le tas épuisé, fait encore recopier la valeur
    (`save_cow_big_inline`).
- **Budget fixe, rien de plus (2026-12-20, décision de l'utilisateur)**. La save n'a que
  son budget (1 à 4 Mio, `save_mem`), réservé en permanence : pas de réserve en plus
  pour les octets que la pile tient en vie. Ces octets (anciennes valeurs pas encore
  écrites) restent comptés dans les données comme tout le tas, `maxmemory` tient.
  Quand la save déborde de son budget (correctifs au-delà d'un tampon, ou un bloc
  emprunté au tas), **les écrivains attendent le disque** (`cow_full` / `cow_low`) :
  on n'accumule pas, faute de mémoire. Le thread métier attend les fins d'écriture de
  la save dans l'anneau (pas de boucle active), les lectures continuent d'être servies.
  Sur un stockage cloud normal, le disque suit le débit des correctifs ; l'attente est
  l'exception. Le débordement vole au plus une fenêtre de commandes au pool général,
  il laisse donc la place aux allocations des écritures.
  - **Conteneurs entiers (2026-12-20, suite)** : un conteneur T0 dont le nœud d'oxidart
    est vidé avant le parcours (`DEL`, écrasement, écriture d'une clé voisine) n'est
    plus noté dans `heavy` (un `Vec` qui ne descendait qu'à la fin du parcours, ~100 o
    et une allocation de clé par conteneur, sans borne) : il est **empilé** (clé en
    ligne, charge `Val::Cont` = idx + cardinal T0, une entrée par conteneur) et **écrit
    en priorité dans le flux des correctifs**, par tranches de `CTR_STEP_BUDGET`
    entrées, par le même sérialiseur que le parcours (`ValSer`, `ZSer`, `LSer`, `BSer` :
    chacun garde son état, un conteneur côté parcours et un côté correctifs avancent
    ensemble). Fini, ses derniers morceaux sont repris avec sa clé puis sa liaison tombe.
    `heavy` ne sert plus que de secours (clé plus grande qu'un bloc, tas épuisé :
    `save_cow_big_inline`), écrit à la fin du parcours comme avant.
  - **Morceaux avant leur conteneur** : des morceaux d'un conteneur vidés avant que son
    nœud d'oxidart le soit sont déjà dans le flux des correctifs quand le conteneur y
    est écrit. Le chargeur (`load_dump`, `parse_dump`) **garde** un morceau dont la clé
    n'est pas encore chargée et l'applique à l'arrivée de son enregistrement ; un
    morceau resté sans clé à la fin reste une erreur. Le format ne change pas.
  - **Correctif (même jour)** : à la fin de l'écriture d'un ZSet, ses plages coupées
    sont vidées ; leurs gros membres partaient dans la liste des gros membres, reprise
    après la chute de la liaison : perdus. Tout est repris avant (`absorb_parts`).

Reste : ~~fusion triée~~ (abandonnée, voir la mesure du 2026-12-19 plus haut) ; reprise
d'une paire au démarrage ; arène comptée par le registre (et `O_DIRECT` pour la sortie du
thread, le cache de pages compte dans le cgroup) ; niveau zstd qui suit aussi le budget.

### Sous-arbres détachés dans l'ordre (2026-12-19)

Demande de l'utilisateur : un UNLINK (préfixe, FLUSHDB, `deln`) pendant la save est
différé, le sous-arbre sort du lien métier mais reste gardé ; il doit être sauvé « comme
s'il existait », à sa place, pour un T0 parfait — plus à la fin dans les correctifs.

- `save_detach` ne vide plus rien. Il note `DetachedRoot { idx, path, parent_len, seq,
  after }` : `path` = chemin du parent + radix + préfixe du nœud (préfixe exact de ses
  clés, figé), `seq` = rang de la coupe, `after` = `pos` si la coupe tombe sur le chemin
  du parcours (nœuds à moitié parcourus : ses clés ≤ `after` sont déjà écrites). Liste
  `OxidSave::detached` triée par chemin décroissant. Pas noté : entièrement derrière
  `pos`, ou **sous le chemin d'un détaché pas fini** (en attente ou en cours de parcours,
  `OxidSave::walking`) — voir la règle du propriétaire.
- **Règle du propriétaire** : le T0 d'une clé est dans la plus ancienne coupe dont la
  région la contient ; sous le chemin d'une coupe, tout ce qui est créé ou coupé après
  est neuf (aucune clé T0). D'où l'élagage ci-dessus, et l'arbitrage quand la position
  `q` tombe dans la région d'un détaché `d` en attente : le parcours en cours (vivant =
  le plus récent) passe la main à `d` s'il est plus récent que lui, sinon (morceau de la
  région coupé avant `d`) `d` attend qu'il en sorte.
- **Parcours** : avant chaque position (valeur propre d'un nœud, feuille, enfant), le
  parcours regarde si un détaché est dû (`det_due_at` : chemin avant `q`, pas un enfant
  dans lequel on descend, règle du propriétaire) ; si oui il empile la suite du nœud et
  ouvre un **niveau** (`SaveCursor::det` : pile du détaché, `after`, `seq`, chemin à
  restaurer). Un détaché ne bouge plus : sa pile reste valable d'une tranche à l'autre
  (pas de `seek`), elle est vidée avant de revenir au niveau du dessous. Imbrications
  possibles (un détaché dû pendant le parcours d'un autre). À la fin de l'arbre vivant,
  les détachés restants passent dans l'ordre, puis `T_END`.
- `pos` n'avance que vers l'avant (un détaché coupé en plein parcours revisite des
  positions déjà réglées) ; il avance aussi pendant le parcours d'un détaché.
- `Phase::Detached` retirée. Les correctifs ne contiennent plus que les nœuds vivants
  modifiés avant le parcours et les valeurs gardées.
- Trouvé en testant (cinq défauts d'ordre successifs) : `pos` qui reculait ; chemin sans
  le préfixe du nœud ; un englobant pas encore dû masquait un plus petit de sa région ;
  chemin du niveau du dessous écrasé (d'où `resume`) ; détaché neuf sous la région d'un
  ancien qui aspirait les morceaux T0 de l'ancien (d'où l'élagage).
- Tests : `detached_subtrees_are_saved_in_order` (300 manches au hasard, alphabet de 4,
  coupes et clés neuves sous le même préfixe pendant les tranches ; section principale
  strictement triée, dump = T0 ; passé à 50 000 manches et avec alphabet de 6, clés de
  8), `unlinked_prefixes_stay_in_the_main_section` (aucun correctif).

### Questions ouvertes

- `COW_SERIALIZE_MAX` (16 Kio = `POOL_MAX_LEN` ?), `COW_FLUSH_MAX_BYTES`, plafond de la liste
  des objets lourds, `SISTER_PREFETCH_HEAD`, `SISTER_PREFETCH_AHEAD`.
- Flux COW compressé (zstd comme le principal) ou brut (~1 % du dump) ?

### Hash et Set nœud par nœud, sans copie (2026-12-19)

Demande de l'utilisateur : « la save doit marcher sur oxidart exactement partout, node par
node ». Choix : **par nœud, comme oxidart**. valart n'a plus de `SaveBarrier`, d'images, de
liste d'octets différés ni de copie T0 des seaux de collision (`valart/src/save.rs`).

- **Bit intact** par nœud du slab valart (bitmap d'occupation copié au début) et par seau de
  collision (Hash, Set). `before_write` (seuls accès `&mut` et libérations) vide un nœud
  intact : ses entrées partent dans `ValTrees::save.parts` en un morceau étiqueté par la
  racine du conteneur (remontée des pointeurs retour), puis le bit tombe. Les seaux passent
  par `hbucket_touch` / `sbucket_touch` (racine passée par la commande). Ce qui sort d'un
  nœud est détruit tout de suite (écrit avant) ; l'écrasement sur place est permis pendant
  la save. L'indice de racine (`set_*_root_hint`) n'est pas un contenu : pas de vidage.
- **Parcours d'un conteneur** (`ValSer`, `ser_begin` / `ser_step`) : DFS préfixe des nœuds
  dans l'ordre des radix ; nœud ou seau intact → un morceau, bit baissé. Entre deux appels,
  seuls la racine et le **chemin de radix du dernier nœud entré** restent : la pile est
  refaite depuis la racine (`ser_seek`), un nœud libéré entre-temps n'est jamais relu.
  Valart ne fait ni découpe ni réparentage : une entrée ne change de nœud qu'après le
  vidage des deux, un nœud neuf n'est jamais intact → chaque entrée T0 est écrite une fois.
- **Racine stable** pendant la save : un conteneur supprimé n'est détruit qu'après
  (`deferred_drops`, simple libération retardée, rien de copié) ; compactage gelé.
- **Clé des morceaux** : oxidart lie chaque racine T0 à sa clé et son échéance T0
  (`OxidSave::binds`) quand le parcours visite la clé ou quand le vidage d'un nœud oxidart
  la garde pour la fin (`heavy`) ; déliée quand son parcours est fini. Toute écriture d'un
  conteneur passe d'abord par `value_mut` sur le nœud oxidart de sa clé : un conteneur pas
  encore visité est donc toujours dans `heavy` avant que valart ne vide un de ses nœuds.
  La clé T0 reste juste après RENAME. Racine non liée (clé expirée à T0) : morceau ignoré.
  `absorb_val_parts` (début de chaque tranche, et en `Tail`) recopie les morceaux dans les
  correctifs : `T_HASH_PART` / `T_SET_PART`, clé T0, échéance T0 en TTL, morceau, `0` ;
  termes du condensé (préfixe clé/type/échéance T0, inchangé : les dumps v5 restent lisibles).
- **Format v6** : Hash/Set (petits compris) en morceaux `varint k | k entrées`, fin
  `varint 0` (le cardinal T0 n'est plus écrit : le terme de tête du condensé le prend dans
  la valeur de la clé). Chargeur : v ≤ 5 cardinal puis entrées, v6 morceaux (tampon tant
  que ça tient dans un bloc compact, puis arbre valart) ; un `*_PART` des correctifs est
  ajouté au conteneur de sa clé (`load_part`, `cmd_hset` / `cmd_sadd`), sauté et compté au
  condensé si la clé a expiré depuis.
- `oxidart-legacy` (oracle) écrit ses conteneurs d'un coup sur l'état vivant : sa save
  sous écritures n'est plus testée (trois tests retirés), seule `test_diff` l'utilise, hors
  écriture.
- Tests : `valart::save::tests` (Hash, Set, collisions forcées, chaînes profondes, mutations
  entre chaque tranche sur plusieurs conteneurs, conteneur supprimé), `containers_written_
  during_save_are_t0` (gros Hash/Set, HSET/HDEL/SADD/SREM/SPOP/RENAME/DEL/EXPIRE pendant le
  parcours, rechargé avec condensé) ; contrôle négatif : sans vidage, les deux échouent.

#### ZSet (format v7, 2026-12-19)

`oxidart/src/zset/save.rs`, même règle :

- **Bits intacts** : en-têtes (slab des ZSet) et feuilles du B+tree. Les nœuds internes
  et l'index ne sont jamais lus (le rechargement les reconstruit).
- **Vidage** :
  - `zset_mut` (seul point de passage des écritures) pose le ZSet en cours ;
  - `leaf_mut` / `free_leaf` vident une feuille intacte, étiquetée par ce ZSet ;
  - l'en-tête intact d'une petite forme vide ses entrées à la première écriture ;
  - celui d'une grande forme n'a rien à vider.
- **Parcours** (`ZSer`) : feuilles dans l'ordre, morceau par feuille intacte.
  - Entre deux tranches il ne garde que la dernière clé `(score, poignée)` vue et
    redescend (`lower_bound`) jusqu'à l'entrée strictement suivante.
  - Les poignées libérées pendant la save sont différées : la clé reste comparable.
  - Un ZSet redevenu petit a vidé ses feuilles en les libérant.
- **Plages coupées** (`cut_middle`) : feuilles décrochées sans écriture et gardées
  (`lazy`, gelé pendant la save). Elles sont notées (`note_cut`) et leurs feuilles
  intactes sont vidées à la fin du parcours de leur ZSet. Il faut les reprendre avant
  de délier (`absorb_zset_parts`).
- **Liaison par la commande** : ZADD sur un ZSet existant ne touche pas le nœud oxidart
  de la clé (`ensure_container`). Tant que son parcours n'a pas commencé
  (`zset::save::unvisited`, bitmap `pending`), la commande lie donc elle-même le ZSet à
  sa clé (`OxidArt::zset_w` → `OxidSave::bind_live`). Cette clé et son échéance sont
  encore T0 : un nœud ni parcouru ni vidé n'a pas changé.
- **Liaisons** : `binds` est indexé par espace (`NS_VAL`, `NS_ZSET`) et racine ;
  correctifs `T_ZSET_PART` (10).
- **Condensé v7 des ZSet** : un terme par entrée (préfixe, membre, score), plus un terme
  de présence. Le cardinal T0 d'un grand ZSet n'est pas connu de la save. Un dump v ≤ 6
  se vérifie avec l'ancienne formule (`content_digest_v`, `value_terms(…, version)`).
- **Chargeur** : en v7, les premières entrées vont en tampon tant que la petite forme
  suffit ; ensuite la grande se construit au fil des morceaux (`zset_large` avec tête).
  Les parts sont ajoutées par `zset.add` (un doublon = dump invalide).
- **Tests** : `zsets_written_during_save_are_t0` (16 graines). Il échoue si l'on retire
  le vidage des feuilles, la liaison par la commande ou les plages coupées.

#### Bitsets (format v8, 2026-12-19)

`oxidart/src/bitset/save.rs`.

- **Unité de vidage** : une seule écriture change un bitset, SETBIT (un bit). Les
  bascules classique ↔ compacte et la libération des formes ne changent aucun bit. Le
  « nœud » de la save est donc une **tranche logique** de 4096 offsets, quelle que soit la
  forme (classique, compacte, en bascule). La save lit le contenu logique
  (`Bitset::scan`) et non les nœuds d'une forme.
- **Bascules** : elles avancent maintenant pendant la save (`background_step` n'est plus
  gelé).
- **Vidage** (`get_mut(idx, off)`) : bitset présent à T0, et tranche de `off` ni
  parcourue ni vidée (bitset pas commencé, ou tranche ≥ la position du parcours en
  cours). Ses offsets T0 partent dans `parts` et `(bitset, tranche)` entre dans
  `flushed`. Coût : une entrée par tranche vidée, rien par bitset.
- **Parcours** (`BSer`) : tranche par tranche, en sautant les vides (premier offset
  ≥ position) et les vidées. Une tranche est écrite entière. Position = numéro de
  tranche (`walking`).
- **Liaison par la commande** (`bitset_w`), comme les ZSet. Correctifs
  `T_BITSET_PART` (11), espace `NS_BITSET`.
- **Condensé v8** : un terme par offset plus un terme de présence ; v ≤ 7 vérifié à
  l'ancienne formule.
- **Format v8** : morceaux `varint k | k offsets` (premier tel quel, puis écarts), fin
  `varint 0`. Un bitset vide est permis dans la section principale : ses morceaux sont
  dans les correctifs.
- **Tests** : `bitsets_written_during_save_are_t0` (formes classique et compacte,
  bascules avancées entre les tranches, bit effacé jusqu'à la suppression). Il échoue
  sans vidage, sans liaison, ou si la tranche en cours n'est pas vidée.

#### List (format v9, 2026-12-19)

`oxidart/src/list/save.rs`. L'ordre compte.

- **Bits intacts** par bloc et par en-tête.
- **Vidage d'un bloc** (`block_mut`, `free_block`) :
  - ses valeurs partent dans `parts`, étiquetées par le **numéro du bloc** ;
  - `flushed` garde son successeur T0 (le `next` d'un bloc intact est encore T0), son
    nombre de valeurs et deux sommes de condensé.
- **Vidage d'un en-tête** : seul le premier bloc T0 compte (`heads`).
- **Parcours** : il suit la **chaîne T0**, quoi que la List soit devenue (découpes,
  fusions, LTRIM détaché, blocs libérés et cases réutilisées).
  - Un bloc intact écrit ses valeurs.
  - Un bloc vidé écrit un **trou** `(bloc, nombre, A, S)`.
  - Position = prochain bloc T0.
- **Chargement** :
  - les trous sont remplis par les morceaux `T_LIST_PART` de leur bloc (clé vide :
    un numéro de bloc est unique dans une save), à la fin, en place, dans l'ordre T0 ;
  - un morceau sans trou (List expirée à T0 ou depuis) est ignoré ;
  - un trou sans morceau rend le dump invalide.
- **Pas de liaison** à une clé, contrairement aux ZSet et aux bitsets.
- **Condensé v9 des List** : `K × Σ h(valeur)·(2·rang + 1)` (mod 2⁶⁴, `K` impair tiré
  de la clé), plus un terme de présence.
  - Il est linéaire dans le rang : un bloc vidé de rang de départ `r` compte
    `A + 2·r·S`, avec `A = Σ h_j·(2j + 1)` et `S = Σ h_j` calculés au vidage.
  - Le parcours l'ajoute au trou, et une clé sautée au reload le compte par ses trous.
  - L'ordre reste vérifié.
- **Tests** : `lists_written_during_save_keep_t0_order` (16 graines : LPUSH, LPOP,
  LSET, LINSERT, LREM, LTRIM, LMOVE, RENAME, DEL, EXPIRE). Il échoue si l'on décale
  les trous d'une position, et il atteint l'invariant si l'on retire le vidage.

**Bilan (2026-12-19)** : plus aucune image. `SaveBarrier` n'a plus d'utilisateur
(`oxidart-legacy` retiré le même jour). Les nœuds d'oxidart, les nœuds et seaux de valart, les
en-têtes et feuilles de ZSet, les tranches de bitset et les blocs de List sont tous
vidés avant leur première écriture, puis parcourus à leur place.

Reste :
- rouvrir le GC du pool sur valart pendant la save, maintenant qu'il n'y a plus
  d'images ;
- les libérations par tranches (`zset::lazy`, `list::lazy`) restent gelées pendant
  la save : elles gardent les plages coupées et les List supprimées lisibles ;
- les bascules de bitset avancent désormais pendant la save.
