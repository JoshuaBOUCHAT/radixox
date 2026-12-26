# Pistes d'optimisation et de durcissement (relevées le 2026-12-05)

Notées pendant un audit de bugs centré sur le moteur AMAC (RUNTIME_ARCH.md §8bis). **Rien
ici n'est mesuré** : ce sont des hypothèses. Règle du projet : hypothèse, puis mesure
courte (débit compté côté serveur, `total_commands_processed`, passages alternés ;
RUNTIME_ARCH §12.1), puis seulement le changement. Chaque piste indique le code actuel,
l'idée et ce qu'il faut mesurer.

Correctifs faits pendant cet audit (pour le contexte) : réveil perdu d'un bloqué quand le
producteur passe par une série AMAC (`window.rs`, `Amac::cut`) ; panique (donc arrêt du
serveur en release) sur `SET … EX/PX` et `SETEX` énormes posés sur une self-val
(`ExpAndRadix` bornée, parseur à la Redis) ; réponses d'`INFO`, `LASTSAVE` et `CONFIG`
réordonnées après les frames suivantes du même lot (`stops_window`) ; débordement de
`Persistence::dirty` (`SPOP k <u64::MAX>`).

---

## 1. Initialisation des tableaux par fenêtre et par série (AMAC)

**Code actuel.**
- `OxidArt::amac_descend` (`oxidart/src/prefetch_batch.rs`) initialise 5 tableaux de
  `PREFETCH_BATCH = 64` voies (`idx`, `cursor`, `step`, `found`, `key_of`), soit environ
  2 Ko, à **chaque série**, même pour une série de 2 frames et `lanes = 16`.
- `amac_fields` : 7 tableaux de 64 (environ 2,5 Ko) à chaque série qui porte un champ.
- `Amac::plan` (`radixox/src/uring/core/window.rs`) : `flat` (1 Ko), `field` (environ
  2 Ko), `hints` (512 o), `start`, soit environ 3,5 Ko à **chaque fenêtre**, avant même le test
  `enabled` (donc aussi avec `RADIXOX_AMAC=0` ou sous le seuil mémoire).
- `Amac::descend_fields` : `items: [(Hint, &[u8], ZProbe); B]`, environ 2,5 Ko par série
  avec champs.

**Idée.** Ne toucher que les `k` voies utilisées (tableaux `MaybeUninit`, ou état de voie
regroupé dans une struct `[Lane; 64]` initialisée sur `..k`). Pour `Amac::plan` : rendre
tôt quand `!enabled`, et n'écrire `hints`, `field` et `flat` que là où `plan` les remplit
(ils ne sont lus que sur `span(k)` des frames avec indice).

**Mesure.** Charge mixte (beaucoup de séries courtes, cassées par des commandes sans
indice) : `perf stat` (instructions par commande) et débit compté serveur ; GET/SET p64
pour vérifier l'absence de régression. Gain attendu faible sur les longues séries, peut-être
visible sur les mixtes (l'écart mixte de −0 à 5 % contre le prototype n'est pas expliqué,
RUNTIME_ARCH §8bis : « +110 instructions/op dans la boucle de fenêtre »). C'est un candidat
sérieux pour cet écart.

## 2. Tampons de la fenêtre AMAC : FAIT (2026-12-05)

`WindowState` est passée de `Vec` à des tableaux fixes dans `OxidArt` (une seule fenêtre à
la fois ; RUNTIME_ARCH §8bis). Recycler des `Vec` d'une fenêtre à l'autre avait été écarté
(mémoire à vie indéterminée non déplaçable).

Cause mesurée : dans `large`, une classe sans objet vivant rend son slab dès qu'il se vide.
Les `Vec` de la fenêtre (classes de 16, 32 et 128 o) créaient donc un slab (TLSF, 16
granules) et le détruisaient à chaque série.

Mesure (release, pipeline 64, memtier 4×25, serveur sur un cœur, compteurs de slabs
temporaires dans les deux binaires, 2 passages alternés avant / après, `perf stat` sur le
serveur) :

| Charge | Slabs créés/cmd avant → après | Cycles/cmd avant → après | Commandes en 6 s |
|---|---|---|---|
| A : 1M SET de clés neuves | 0,090 → 0,0025 | 1 820–1 850 → 1 760 (−3 à −5 %) | — |
| B : GET/SET 78/22, 1M clés | 0,024 → 0,0021 | 1 194–1 208 → 1 188 (≈ −1 %) | 18,4–18,6 M → 18,5–18,6 M |
| C : SET/GET/DEL 2/7/1 | 0,038 → 0,0021 | 1 323–1 338 → 1 304–1 312 (−1,5 à −2 %) | 18,2–18,4 M → 18,5–18,6 M |
| D : GET seul (témoin) | 0,0020 → 0,0020 | 1 017–1 024 → 1 027–1 029 (inchangé) | inchangé |

Après le changement, le churn restant (environ 0,002 création par commande) est le même
dans toutes les charges, témoin compris : il vient d'ailleurs que de la fenêtre.

**Reste éventuel** : hystérésis dans `large` (garder un slab vide par classe) pour les
autres temporaires courts ; gain attendu très faible maintenant (même niveau que le témoin).

## 2 bis. Profil complet du binaire `no_std` sous charge (2026-12-05)

Méthode : `radixox-nostd`, profil cargo `profiling` reconstruit avec
`-C force-frame-pointers=yes` (le déroulage DWARF échoue sur ce binaire statique), `perf
record --call-graph fp` 4 s au milieu de 7 s de memtier (pipeline 64 sauf mention), serveur
sur un cœur, échantillons classés par cadre feuille (allocateur `large` / `RxAlloc`, pool,
horloge) et attribués au premier cadre applicatif.

| Charge | Débit (compté serveur) | Allocateur + horloge | Détail |
|---|---|---|---|
| GET/SET 78/22 | 3,65 M/s | 0,6 % | libérations du pool, `gc_relocate` |
| SET/GET/DEL | 3,9–4,2 M/s | 1,2 % | `Node::page_resize`, `drop_raw` |
| Hash (HSET/HGET, un gros Hash) | 2,3 M/s | 1,3 % | copies d'arguments, GC |
| Set (SADD/SISMEMBER) | 3,2 M/s | 1,1 % | idem |
| ZSet (ZADD/ZSCORE) | 2,4 M/s | 3,6 % | 1,9 % = lecture des octets des membres (`handle::space`), pas une allocation |
| List (LPUSH/RPOP) | 4,8 M/s | **8–9 %** | voir ci-dessous, **corrigé** |
| GET/SET sans pipeline | 0,28–0,30 M/s | 0,3 % | le noyau domine |

**Corrigé : `RPOP` / `LPOP` / `SPOP` sans compte.** Un `Vec` d'un élément (8 o) par
commande, dans une classe sans objet vivant : création d'un slab de 64 Kio (TLSF), puis
destruction (`free_granules`, `Instant::now()` donc `clock_gettime`, `compact_fifo`) à chaque
commande. Désormais `OxidArt::cmd_lpop_one` (aussi `try_bpop` et le service des bloqués) et un
chemin à un élément dans `cmd_spop`. Mesure, 2 passages alternés : LPUSH/RPOP **4,83–4,86 M →
5,40–5,64 M commandes/s (+11 à +17 %)**, allocateur 8–9 % → 0,4–0,6 %.

**Restent (décision du 2026-12-05 : pas assez significatif pour le travail demandé,
gardé pour plus tard ; la gestion du churn dans les slabs eux-mêmes serait la piste la plus
propre) :**
- **Hystérésis dans `large`.** Un slab vide est rendu tout de suite (`Slabs::give`) : tout
  temporaire seul dans sa classe recrée puis détruit un slab à chaque utilisation. C'était la
  cause commune de la fenêtre AMAC et de RPOP. Garder un slab vide par classe (au plus
  43 × 64 Kio, ou seulement les petites classes) protégerait de toute la catégorie, au prix
  de mémoire gardée dans l'allocateur : à arbitrer avec la règle de mémoire déplaçable.
- **`free_route` appelle `Instant::now()`** (`clock_gettime` par le vDSO) à chaque
  libération d'une suite de granules. Une horloge du tour en cache suffirait pour le
  `decay`.
- **`ZPOPMIN` / `ZPOPMAX` sans compte** : `Vec<(SharedByte, f64)>` d'un élément dans
  `cmd_zpop`, même schéma possible (non profilé).
- Churn de fond d'environ 0,002 création de slab par commande dans toutes les charges, GET
  seul compris : origine non identifiée (des `free_granules` apparaissent sous
  `Core::finish_frame` sans pipeline).

## 2 ter. Profil global par fonction (2026-12-05)

### Méthode (et pièges rencontrés)

- Binaire : `radixox-nostd`, profil cargo `profiling` reconstruit avec
  `-C force-frame-pointers=yes` (le déroulage DWARF échoue sur ce binaire statique).
- **Échantillonnage sans IBS = inutilisable pour l'attribution par fonction** : sur AMD,
  l'adresse glisse après les instructions lentes. Deux « points chauds » ainsi désignés
  ont été démentis par A/B (voir plus bas).
- **IBS** : `perf record -e ibs_op/cnt_ctl=0/ -c 100003 -C <cpu de la boucle>`
  (`kernel.perf_event_paranoid` ≤ 0). L'adresse de l'échantillon est exacte, **mais si
  la pile est enregistrée (`--call-graph`), son premier cadre part de l'adresse
  d'interruption, qui glisse** : lire l'adresse de l'échantillon (`perf script -F ip
  --hide-call-graph`) et la résoudre par `addr2line -a -f -i` (fonction la plus interne).
- Scripts : `prof/ibs.sh` (charges) et `prof/ibs_ip.py` (analyse) dans le scratchpad de la
  session du 2026-12-05.

### Résultats (cycles par commande, CPU de la boucle, pipeline 64, débit compté serveur)

| Charge | Débit | Noyau | User | Parse + aiguillage | Plus gros postes user |
|---|---|---|---|---|---|
| GET (1M clés) | 5,03 M/s | 302 | 493 | 100 (20 %) | arbre 146, boucle/fenêtre 140 |
| GET/SET 78/22 | 3,37 M/s | 507 | 679 | 101 (15 %) | arbre 249, boucle/fenêtre 162 |
| LPUSH/RPOP | 5,51 M/s | 289 | 437 | 98 (22 %) | boucle/fenêtre 99, arbre 86 |
| HSET/HGET (un gros Hash) | 2,43 M/s | 433 | 1 213 | 114 (9 %) | `exec_hinted` 187, valart 262 |
| ZADD/ZSCORE | 2,37 M/s | 339 | 1 226 | 144 (12 %) | ZSet 346 (`amac_fields` + `zset::amac::step` 160) |

**Points à creuser, par ordre d'intérêt :**
1. **Le noyau prend 37 à 43 % des cycles du cœur de la boucle** (290 à 510 cycles par
   commande en pipeline 64), autant que le travail utilisateur sur GET. Symboles noyau
   illisibles sans `kptr_restrict` = 0 : à profiler avec les symboles (réception multishot,
   envois, copies) avant toute conclusion.
2. **Parse + aiguillage : 100 à 145 cycles par commande** (plan de travail détaillé :
   `PARSE_PLAN.md`). Micro-banc à chaud
   (`radixox-lib`, `parse_dispatch_bench`, ignoré par défaut) : **588 instructions et
   environ 150 à 170 cycles par GET**, dont environ 40 % dans `Cmd::parse` et
   `walk_multibulk` (en-têtes chiffre par chiffre avec `checked_mul`, contrôles de bornes,
   ajout au `SmallVec` par un appel non inliné), environ 24 % dans `dispatch_inner` et
   environ 16 % dans `dispatch` (recopies du `Cmd` de 136 o à travers `Result` et
   `Parse::Done`). Un parseur spécialisé pour les petits en-têtes (1 à 3 chiffres) et sans
   recopie du `Cmd` pourrait diviser ce coût par 2 à 3 : environ 50 à 100 cycles par
   commande, soit 10 à 20 % du temps utilisateur sur GET et List.
3. **Hash : `Exec::exec_hinted` à 187 cycles par commande** (adresse exacte) : attente
   mémoire à l'exécution malgré la phase 1 bis. À regarder par IBS en mode mémoire
   (`perf mem`) pour savoir quel chargement attend.
4. **ZSet : la phase 1 bis coûte environ 160 cycles par commande** (`amac_fields` +
   `zset::amac::step`) : à mettre en regard de ce qu'elle fait gagner à l'exécution.

### Hypothèses vérifiées par A/B (binaires `no_std` release, passages alternés)

- **`write_usize`** : chiffres maintenant écrits en place dans le tampon de sortie (aussi
  `encode_int_bulk`). −13 à −60 instructions par commande, **débit inchangé** sur 3
  passages. Gardé (plus simple, sans coût).
- **Passage du nom de commande en minuscules par SWAR** : **aucun gain**, annulé ; le
  coût attribué venait du glissement.
- **Le parse ne manque pas le cache** (`perf mem` : chargements du parse en L1 à plus de
  99 %) : son coût vient du nombre d'instructions, pas d'attentes.

## 3. Recherche de rang refaite pour une feuille à suffixe sur le tas

**Code actuel.** `batch_entry_ref` (`prefetch_batch.rs`), cas
`EntryRef::Leaf { sfx: Some(sfx), .. } if sfx.is_heap()` : refait
`self.node(*idx).find(key[*cursor])` pour retrouver le rang `e`, alors que `probe` (ou
l'étape `Entry(e)`) venait de le calculer.

**Idée.** Faire porter le rang par `Probe::Here` / `EntryRef` (ou le passer à
`batch_entry_ref`), et supprimer le second `find` (recherche SWAR, plus un `expect`).

**Mesure.** Clés à suffixe long (UUID, `scripts/uuidload`) : instructions par descente
dans `amac_descend`.

## 4. `key_tag` : boucle de copie par morceaux de 8 octets

**Code actuel.** `key_tag` copie chaque morceau dans un `[0u8; 8]`. Il est appelé à chaque
`touch` (toute insertion de clé neuve dans une fenêtre) et à chaque `resolve` dès que
`touched` n'est pas vide.

**Idée.** Lecture non alignée `u64::from_le_bytes(chunk.try_into())` pour les morceaux
complets, traitement à part du reste ; ou réutiliser le hash déjà calculé ailleurs s'il en
existe un. Gain probablement petit : ne vaut que si le profil le montre.

## 5. Contrôle `watched_producer` sur le chemin AMAC

**Code actuel (correctif du 2026-12-05).** Chaque frame de série teste
`!self.blocked.is_empty()` avant de s'exécuter. Le coût est une lecture et un branchement
bien prédit.

**À vérifier.** Avec des bloqués présents en permanence (files de jobs BLPOP), chaque
frame de série paie `produced_key` et une recherche dans `by_key`. Si une charge réelle
mélange bloqués et pipeline, mesurer ; sinon rien à faire.

## 6. Préchargement en avance : distances fixes

**Code actuel.** `Amac::prefetch_ahead` précharge le nœud de `k+4` et la valeur de `k+2`,
distances choisies pour des commandes de coût proche (GET/SET).

**Idée.** Pour les commandes plus lourdes (HSET sous `with_hint`, ZADD), des distances plus
courtes suffisent peut-être, et inversement. Piste de réglage seulement si un profil
Hash/ZSet montre des attentes DRAM en phase 2 (IBS, méthode de RUNTIME_ARCH §8bis).

---

## Tests à approfondir (pas des optimisations)

- **Fuzz** `uring::tests::fuzz_commands_never_panic` (`FUZZ_SEED`, `FUZZ_ITERS`,
  `FUZZ_DUMP` + `fuzz_replay` pour réduire un cas) : les arguments sont tirés sans
  grammaire, donc la plupart des commandes finissent en erreur d'arité ou de syntaxe. Un
  générateur par modèle de commande (bonne arité, options valides, comptes et bornes aux
  limites) irait bien plus loin dans le code de chaque famille (List, ZSet, bitset).
- Le différentiel serveur `radixox/tests/amac.rs` n'utilise qu'une connexion. Le réveil
  perdu venait d'une interaction entre connexions dans la même fenêtre : un différentiel à
  plusieurs connexions (frames entrelacées, bloquants, Pub/Sub) couvrirait cette classe
  de bugs.
- **Corrigé le 2026-12-26 (TTL en millisecondes).** Résolution des TTL : `PSETEX k 2` / `SET k v PX 999` donnent une échéance `now + 0`, donc
  une clé vivante jusqu'à la fin de la seconde courante (de 0 à 1 s au lieu de 2 ms). C'est
  conforme au choix « TTL à la seconde » (`ExpireArg::resolve`), mais à documenter dans le
  README si ce n'est pas déjà fait.
