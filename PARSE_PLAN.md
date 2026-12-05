# Parse et aiguillage des commandes : plan d'optimisation

> Document de travail pour l'agent qui reprend le chantier (rédigé le 2026-12-05). Il
> rassemble les mesures déjà faites, les invariants à garder et quatre chantiers ordonnés.
> Lire d'abord `ARCHITECTURE.md` (§6 checklist : un panic arrête le serveur, toute
> longueur reçue est bornée) et `OPTIM_NOTES.md` §2 ter (méthode de profilage et pièges).
> Code concerné : `radixox-lib/src/cmd.rs` (parseur RESP, `dispatch`, `Cmd`) et ses
> appelants dans `radixox/src/uring/core/window.rs` (`collect_frames`).

## 0. État (2026-12-05, fin de session)

| Chantier | État | Micro-banc GET (instr / cycles) | En charge |
|---|---|---|---|
| 5.1 en-têtes | **fait** (94bb221) | 588 / 171 → 518 / ~158 | avec 5.2 |
| 5.2 collecte | **fait** (3c75b76) : 16 places `MaybeUninit` du cadre, reparcours dans un `Vec` au-delà (plus simple que le tampon auto-référent, vaut aussi pour l'inline) | → 460 / ~118–128 | GET/SET +2 à +4 %, LPUSH/RPOP +2 à +4 % (3 passages) ; ZADD : bruit |
| 5.5 score | **fait** (commit local, après 3c75b76) : chemin rapide de Clinger, repli `str::parse` | ZADD 930 → 813 instr, ~−20 cycles | **A/B à refaire, machine au repos** (fait sous charge d'un jeu : non jugeable) |
| 5.3 / 5.4 | **reportés** à la conception de MULTI / EXEC (décision de l'utilisateur) | | |

**Constat pour la reprise de 5.3 / 5.4** (IBS après 5.2, GET) : `dispatch_inner` = 10 %
des instructions mais **41 % des cycles** (environ 50 cycles). Le bloc chaud est le point
de jonction de `Ok(match &*lc { … })` (`cmd.rs`, ligne du `match`) : le compilateur y
réassemble les 136 o du `Cmd` champ par champ (les 4 premiers octet par octet), depuis des
variables de pile écrites juste avant, **pour toutes les commandes**. La cible de 5.4 est
donc dans `dispatch_inner`, pas dans `Result` / `Parse::Done`. Essais : `#[inline(always)]`
sur `dispatch` → +4 instructions, **+20 cycles** (annulé). Piste retenue pour la reprise :
une fonction par commande qui écrit seulement sa variante (`fn(args, &mut MaybeUninit<Cmd>)`),
appelée depuis le registre du hachage parfait : supprime la jonction et donne `parse_into`.
Prototyper d'abord sur GET / SET / LPUSH / ZADD et mesurer avant de convertir les ~150
branches. Question ouverte : arité du registre « à la Redis » (exacte ou minimum, les
bornes fines restant dans la fonction) ou min / max complets (§4 bis.1).

## 1. Pourquoi

Profil IBS du binaire `no_std` en charge (pipeline 64, 1 cœur, débit compté côté
serveur) : parse + aiguillage = **100 à 145 cycles par commande**, soit 20 % du temps
utilisateur sur GET (493 cycles), 22 % sur LPUSH/RPOP (437), 15 % sur GET/SET (679).
Les chargements du parse sont en L1 à plus de 99 % (`perf mem`) : **le coût vient du
nombre d'instructions, pas d'attentes mémoire**. Un GET est découpé en 588 instructions
pour 27 octets de requête.

Objectif réaliste : passer de ~590 à ~250–300 instructions par GET, soit **50 à 80 cycles
gagnés par commande** en charge (10 à 15 % du temps utilisateur sur GET et List).

## 2. Comment mesurer (obligatoire avant et après chaque chantier)

1. **Micro-banc** `parse_dispatch_bench` (dans `cmd.rs`, ignoré par défaut) : 64 frames
   pipelinées, 200 000 tours, à chaud.
   ```bash
   cargo test --release -p radixox-lib parse_dispatch_bench -- --ignored --nocapture
   TMP_ONLY=GET cargo test --release -p radixox-lib parse_dispatch_bench -- --ignored --nocapture
   ```
   Le ns/cmd varie de ±10 % d'une exécution à l'autre : compter aussi les instructions,
   qui sont stables (`perf stat -e instructions:u,cycles:u` sur le binaire de test lancé
   avec `TMP_ONLY`, divisé par 12 800 000 commandes).
2. **Répartition par étape** (section 3) : IBS, `kernel.perf_event_paranoid` ≤ 0.
   ```bash
   cargo test --profile profiling -p radixox-lib --no-run   # binaire avec symboles
   TMP_ONLY=GET perf record -e ibs_op/cnt_ctl=1/ -c 10007 -o x.data -- taskset -c 2 <binaire> parse_dispatch_bench --ignored
   ```
   `cnt_ctl=1` donne les instructions, `cnt_ctl=0` les cycles. **Pièges déjà rencontrés** :
   - sans IBS, l'adresse des échantillons glisse sur AMD : l'attribution par fonction est
     fausse (deux « points chauds » démentis par A/B) ;
   - avec `--call-graph`, le premier cadre de la pile part de l'adresse d'interruption
     (glissement) : lire l'adresse de l'échantillon (`perf script -F ip --hide-call-graph`) ;
   - le binaire de test est PIE : adresse pour `addr2line` = ip − début du mmap r-xp +
     pgoff + (vaddr − offset du segment exécutable, `readelf -lW`) ;
   - un compteur atomique temporaire dans le code mesuré fausse tout (essayé).
3. **A/B en charge réelle**, seul juge : binaires `cargo nostd` avant / après, memtier
   pipeline 64, `--distinct-client-seed --randomize`, serveur `taskset -c 0` sous
   `systemd-run --user --scope -p MemoryMax=4G`, débit = delta de
   `total_commands_processed`, **au moins 3 passages alternés** (le premier A/B du
   formatage des chiffres montrait +6 à +9 %, qui a disparu sur 3 passages). Charges :
   GET/SET 78/22 sur 1M clés, LPUSH/RPOP, ZADD/ZSCORE. Un script prêt à adapter se
   trouvait dans le scratchpad de la session (`prof/ab_digits.sh`) : boucle memtier +
   `perf stat -p` + delta de `total_commands_processed`.

## 3. Où partent les instructions (mesuré, 2026-12-05)

Micro-banc, IBS à adresse exacte, chaque ligne rangée dans son étape. Instructions /
cycles par commande :

| Étape | GET | SET | LPUSH | ZADD |
|---|---|---|---|---|
| 1. En-têtes (`*N`, `$N`) : `header` | 131 / 25 | 187 / 52 | 213 / 51 | 183 / 82 |
| 2. Parcours (`walk_multibulk`) + collecte (`SmallVec<8, &[u8]>`) | 243 / 50 | 289 / 100 | 311 / 90 | 309 / 99 |
| 3. Nom : copie + minuscules + `match` | 73 / 25 | 85 / 21 | 49 / 24 | 99 / 21 |
| 4a. Arité + construction du `Cmd` | 47 / 15 | 61 / 13 | 48 / 20 | 131 / 24 |
| 4b. Recopies du `Cmd`, retours, destructions | 65 / 37 | 89 / 19 | 128 / 54 | 106 / 23 |
| Valeurs (`SharedByte`, pool) | — | ~80 / ~25 | ~90 / ~20 | — |
| Score (`str::parse::<f64>` + validation UTF-8) | — | — | — | ~150 / ~30 |
| **Total (banc compris)** | **588 / 169** | **895 / 261** | **947 / 290** | **1 170 / 320** |

La copie des valeurs dans le pool (SET, LPUSH) est un travail utile : elle n'est pas à
optimiser ici.

## 4. Invariants à garder

- **Jamais de panique** sur une donnée client (`panic = "abort"` en release). Toute
  longueur lue est bornée : `MAX_MULTIBULK_LEN`, `MAX_BULK_LEN` (512 Mio), `MAX_NAME_LEN`
  (16), `MAX_INLINE_LEN`.
- **Sémantique de `Parse`** : `Done(cmd, n)` (n octets consommés), `Incomplete` (frame
  coupée : on attend la suite sans rien consommer), `Invalid(msg)` (erreur de protocole :
  la connexion est fermée après les réponses précédentes). Une frame peut être coupée
  à n'importe quel octet (test `frames_split_byte_by_byte` du faux noyau).
- **Commandes inline** (`walk_inline`, telnet / nc) : même `dispatch`.
- **Erreurs à la Redis** : messages de `CmdError` inchangés (les clients et les tests les
  comparent), arité vérifiée avant les arguments, commande inconnue → `Cmd::Invalid` et la
  connexion continue.
- **Nom insensible à la casse**, au plus 16 octets (`zremrangebyscore`), octets
  quelconques possibles (un nom avec un octet nul ne doit pas devenir une commande connue).
- **`COMMANDS` / `INTERNAL_COMMANDS`** : le test `command_table_matches_dispatch` relit le
  texte source de `dispatch_inner` (`b"nom" =>`) pour vérifier la table. Toute refonte de
  l'aiguillage doit adapter ce test, et garder la table exacte (`COMMAND COUNT`, README).
- **`Cmd` reste l'interface** de tout le serveur : `exec::hint_keys` (AMAC),
  `write_weight`, `produced_key`, `journal::plan`, `stops_window`, `main_key`. Changer sa
  forme touche tout cela : chantier 4 seulement, et à part.
- **`no_std`** : `radixox-lib` doit construire sans `std`
  (`cargo build -p radixox-lib -p valart -p oxidart --no-default-features --features oxidart/regex`).
- Tests à faire passer : `cargo test -p radixox-lib` (parseur, dont les frames coupées),
  `cargo test -p radixox` (intégration, dont `protocol.rs`), le fuzz
  `fuzz_commands_never_panic` sur plusieurs graines (`FUZZ_SEED=1..8 FUZZ_ITERS=30000`),
  `RADIXOX_TEST_BIN=$PWD/target/release/radixox-nostd cargo test -p radixox --test '*'`.

## 4 bis. Contrainte de conception : MULTI / EXEC

Le parseur doit être pensé pour les transactions (COMMANDS_PLAN.md §6 : sémantique de
Redis à la lettre, `+QUEUED`, `-EXECABORT` sur erreur à la mise en file, pas d'annulation
à l'exécution, un `EXEC` journalisé d'un bloc, et l'idée d'AMAC dans `EXEC`). Rien n'est
implémenté. Ce que cela impose aux chantiers ci-dessous :

1. **Deux usages du parse.** À la mise en file, Redis ne vérifie que le nom et l'arité
   (et ACL / OOM) : une erreur à ce moment fait `-EXECABORT` à l'`EXEC`. Les erreurs de
   syntaxe des arguments n'apparaissent qu'à l'exécution, dans la réponse de la commande.
   Il faut donc une **validation légère** (nom → entrée de table → arité), sans construire
   le `Cmd`, puis le parse complet à l'`EXEC`. Cela donne plus de valeur au hachage
   parfait (§5.3) : son entrée de table porte l'arité et des drapeaux, en plus de la
   fonction.
2. **Les commandes en file survivent au tour.** Un `Cmd` emprunte le tampon de réception
   (`'a`) : il ne peut pas rester en file (ARCHITECTURE §1.1, rien de daté ne survit au
   tour). La file garde les **octets bruts** des frames, dans une mémoire déplaçable
   (pool ou racines réservées d'oxidart, ROOTS_DESIGN.md ; pas de `Vec` à vie longue), et
   l'`EXEC` les reparse. Le parseur doit donc accepter n'importe quel tampon contigu à lui
   (pas seulement les morceaux de l'anneau). Le coût du parse compte alors deux fois par
   commande d'une transaction.
3. **L'`EXEC` est un lot.** Pour y appliquer AMAC, l'`EXEC` reparse toute la file dans un
   tableau de commandes (comme `collect_frames`), puis `hint_keys`, descente et exécution
   dans l'ordre, sans rendre la main entre deux séries (atomicité). §5.4 (écrire le `Cmd`
   directement à sa place finale) doit servir aussi ce chemin : prévoir une API
   `parse_into(tampon, emplacement)` commune à la fenêtre et à l'`EXEC`. Une file de plus
   de `B` = 64 commandes se découpe en plusieurs séries ; les tableaux fixes de la fenêtre
   AMAC (128 / 64 entrées) restent dimensionnés par série.
4. **Drapeaux par commande**, à porter par la table du §5.3 plutôt qu'en `match`
   dispersés : refusée dans `MULTI` (`MULTI` imbriqué, `WATCH`), bloquante (BLPOP & co
   deviennent non bloquantes dans un `EXEC`, comme Redis), barrière (`stops_window`),
   écriture (`write_weight`, refus sur réplica), réponse écrite par le cœur après la
   fenêtre (`INFO`, `LASTSAVE`, `CONFIG` : dans un `EXEC`, leur réponse doit tomber à sa
   place dans le tableau de réponses ; voir le bug corrigé par d0aaf58).
5. **Le tampon de la file ne doit pas bouger pendant l'`EXEC`** (les `Cmd` l'empruntent) :
   pas de GC ni de compactage du pool entre le reparse et la fin de l'exécution (c'est
   déjà le cas tant que l'`EXEC` ne rend pas la main).

**Effet sur l'ordre des chantiers** : 5.1 et 5.2 restent premiers (gain immédiat,
indépendants des transactions). Pour 5.3, concevoir la table comme **le registre des
commandes** (nom, arité min / max, drapeaux, fonction), et pas seulement comme un
aiguillage : la validation à la mise en file en dépend. 5.4 doit produire `parse_into`.

## 5. Les chantiers, dans l'ordre

Chaque chantier est autonome : mesurer (section 2), changer, mesurer, A/B en charge,
commit séparé avec les chiffres dans le message.

### 5.1 En-têtes : chemin rapide pour 1 à 3 chiffres

**Actuel** (`header`, `cmd.rs`) : boucle chiffre par chiffre avec
`checked_mul(10).and_then(checked_add)`, ce qui fait une multiplication avec test de
débordement dans la chaîne de dépendances (3 cycles par chiffre), et un `d.get(p)` contrôlé
par octet. Trois en-têtes par GET, quatre par SET : 131 à 213 instructions.

**Proposé** : lire les octets qui suivent le préfixe par une seule lecture bornée
(`d.get(p..p + 4)` quand elle tient, sinon chemin actuel) et traiter directement les formes
`D\r\n`, `DD\r\n`, `DDD\r\n` (chiffres validés par masque, valeur sans multiplication
contrôlée : au plus 999). Tout le reste (4 chiffres et plus, `-1`, frame coupée,
caractère invalide) garde le chemin actuel, qui reste la référence. Les noms et clés
courtes et la plupart des valeurs ont 1 à 3 chiffres.

**Gain attendu** : 60 à 120 instructions et 15 à 40 cycles par commande.
**Risques** : frame coupée au milieu d'un en-tête (doit rester `Incomplete`), `$-1`, `*0`,
zéros de tête (`$03` : Redis l'accepte ? vérifier le comportement actuel et le garder).

### 5.2 Collecte des arguments : tampon à pointeur, sans branchement à l'accès

**Actuel** (`Cmd::parse`) : `SmallVec<8, &[u8]>` (union inline / tas, champ `size` qui
dit le mode). Chaque `push` passe par un **appel non inliné** de la fermeture
(`call <Cmd>::parse::{closure#0}` au désassemblage) et teste le mode ; chaque `deref`
(dans `dispatch`) et la destruction le testent aussi. Avec le parcours, 243 à 311
instructions, ~30 % des cycles.

**Proposé** (idée de l'utilisateur) : un tampon d'arguments local au parse, qui ne bouge
jamais : `[MaybeUninit<&[u8]>; 16]` dans le cadre de `Cmd::parse`, plus `ptr`, `len`,
`cap`. `ptr` pointe sur le tableau inline, puis sur le tas en cas de débordement (rare :
MSET de plus de 8 paires, HSET de plus de 7 champs…). L'accès est `slice::from_raw_parts(ptr,
len)` sans branchement, l'ajout coûte un seul test `len == cap`. Le type n'est pas déplaçable
(pointeur vers lui-même) : le construire en place et ne jamais le rendre par valeur ;
l'exposer seulement en `&[&[u8]]`. Variante plus simple à essayer d'abord : 16 places fixes
et un chemin lent séparé (le `SmallVec` actuel) pour les frames de plus de 16 arguments,
décidé d'après `*N` avant le parcours.
Forcer l'inlining de la fermeture de `walk` (`#[inline(always)]` sur `walk_multibulk` ou
une fermeture explicite) et vérifier au désassemblage que plus aucun `call` ne reste par
argument.

**Gain attendu** : 80 à 150 instructions et 20 à 50 cycles par commande.
**Garder** : `SmallVec` pour les usages longs et déplaçables (`ZSet::Small`,
`Block.keys`), où son union est voulue.

### 5.3 Nom → commande : hachage parfait

**Actuel** : le nom est copié dans `[u8; 16]` (**appel à `memcpy`** pour au plus 16
octets), passé en minuscules octet par octet, puis `match &*lc` sur 156 noms (129
branches). Le `match` est compilé en **saut par table sur la longueur**, puis en
comparaisons entre noms de même longueur : jusqu'à 35 noms de 6 lettres, 31 de 4, 25 de 5.
Coût mesuré : 49 à 99 instructions, **21 à 25 cycles par commande**.

**Proposé** : charger le nom en deux mots `u64` sans écrire en mémoire (lectures qui se
recouvrent, comme `radixox_mem::copy_le64`, sans dépasser la fin), minuscules par `| 0x20`
sur les lettres (SWAR), hacher `(longueur, mots)` vers une table d'indices construite à la
compilation (`const fn`, ou script qui génère la table à partir de `COMMANDS`), vérifier
par une comparaison de 16 octets, puis appeler la fonction de la commande par une table
de pointeurs `fn(&[&[u8]]) -> Result<Cmd, CmdError>` (un appel indirect, très bien prédit
en pipeline). Les branches actuelles du `match` deviennent des fonctions (ou restent un
`match` sur l'indice, compilé en saut par table : plus simple, à mesurer d'abord).

**Plafond de gain : 15 à 20 cycles par commande.** À faire **après** 5.1 et 5.2.
**Essai déjà fait, à ne pas refaire** : passer seulement le nom en minuscules par SWAR et
l'écrire d'un bloc n'a rien gagné en charge (annulé, `OPTIM_NOTES.md` §2 ter) ; le gain
viendrait de la suppression de la copie et des comparaisons, pas des minuscules seules.
**Risques** : test `command_table_matches_dispatch` (relit `b"nom" =>` dans la source) à
adapter ; nom avec octet nul ou non ASCII ; `Cmd::Invalid` pour les inconnus ; alias
(`setex | psetex`, `lpop | rpop`, `substr`…) qui partagent une branche et lisent `lc[0]`.

### 5.4 Recopies du `Cmd` (136 o) et construction

**Actuel** : `dispatch_inner` rend `Result<Cmd, CmdError>` (136 o), `dispatch` le déballe
(deux copies zmm de 64 o et un prologue de 5 registres), `Cmd::parse` l'enveloppe dans
`Parse::Done`, puis `collect_frames` le recopie dans l'`Item` du tableau de la fenêtre.
65 à 128 instructions, 19 à 54 cycles par commande. Pile de 424 o dans `dispatch_inner`.

**Proposé**, du moins intrusif au plus intrusif :
1. écrire la commande directement à sa place finale : `Cmd::parse_into(d, &mut
   MaybeUninit<Item>)`, ou `#[inline(always)]` sur `dispatch` et `Cmd::parse` pour que le
   compilateur supprime les copies (vérifier au désassemblage) ;
2. sortir les variantes rares et grosses du `Cmd` (`Box` ou indirection) pour réduire sa
   taille : à mesurer, car chaque frame de la fenêtre le recopie aussi.

Attention : un essai précédent a déjà montré qu'une `Cmd` sortie trop tôt du tableau
coûtait +30 cycles (commit a4de5fb) ; tout changement ici se vérifie par A/B.

### 5.5 Bonus : score des ZSet

`arg_f64` passe par `core::str::from_utf8` (validation UTF-8, ~60 instructions) puis
`str::parse::<f64>` (~90). Un score ne peut être valide que s'il est en ASCII : vérifier
l'ASCII (SWAR) puis `from_utf8_unchecked`, ou un parseur de flottants sur octets pour les
formes courantes (entier, décimal court), avec repli sur `parse` pour le reste (`inf`,
exposants). Mêmes erreurs qu'aujourd'hui (`CmdError::NotFloat`, NaN refusé).

## 6. Ce qui est hors du périmètre

- Le temps noyau du cœur de la boucle (37 à 43 % des cycles) : visé par les threads d'I/O
  (`NET_THREADS_DESIGN.md`, sur la branche `net-threads-design`), pas par ce chantier.
- L'encodage des réponses (`shared_frame`) : 6 à 31 cycles par commande, déjà retouché
  (chiffres écrits en place, commit 526a033).
