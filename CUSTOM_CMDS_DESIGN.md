# CUSTOM_CMDS_DESIGN — Commandes custom en Rust

> **Statut : conception arrêtée le 2026-12-05 (décisions en §11), rien d'implémenté.** Cadre déjà décidé le 2026-10-30
> (COMMANDS_PLAN.md §6) : `MULTI ATOMIC` abandonné, **commandes écrites en Rust, liées
> statiquement** au serveur, en trois niveaux (fonction tout-ou-rien, parcours filtré,
> machine à états) ; **journal d'annulation**, pas d'écritures mises de côté ; **les effets
> sont journalisés, pas la commande**. Ce document dit comment le brancher dans le code
> actuel (boucle io_uring, AMAC, flux AOF, barrière de save, `no_std`). TX_DESIGN.md
> reste la référence du journal d'annulation (§6) et de `DELPREFIX` (§7).

---

## 0. Résumé

```rust
// crate de l'utilisateur : bin qui dépend de `radixox` (lib no_std + alloc)
use radixox::custom::{Def, Arity, Flags, Keys, Ctx, Args, Abort};

// APP TRANSFER <from> <to> <n>
fn transfer(cx: &mut Ctx, a: &Args<'_>) -> Result<i64, Abort> {
    let (from, to, n) = (a.bytes(0)?, a.bytes(1)?, a.i64(2)?);
    let have = cx.get_i64(from)?.unwrap_or(0);        // lecture
    if have < n {                                      // tout est annulé, réponse d'erreur
        return Err(Abort::code("NOFUNDS", format_args!("balance {have} < {n}")));
    }
    cx.set_i64(from, have - n)?;                       // annulable, effet écrit dans le flux
    cx.incr_by(to, n)?;
    Ok(have - n)                                       // → `:n` ; commit
}

static COMMANDS: &[Def] = &[
    Def::func("transfer", Arity::Exact(3), Flags::WRITE, Keys::range(0, 2), transfer),
];

fn main() { radixox::server::run(COMMANDS) }        // std ; no_std : radixox::nostd_main!(COMMANDS)
```

| Propriété | Comment |
|---|---|
| Isolation | gratuite : mono-thread, un niveau 1 s'exécute d'un bloc |
| Atomicité | journal d'annulation par clé / champ (TX_DESIGN §6) ; `Err` → rejoué à l'envers, réponse effacée |
| Lire ses écritures | automatique : on écrit dans l'arbre |
| Durabilité, réplication | les **effets** (commandes intégrées, temps absolus) écrits dans le flux en un groupe d'un seul bloc, retirés sur `Err` ; un réplica n'a pas besoin du binaire |
| Save | gratuite : toute écriture passe par l'API d'`OxidArt`, donc par la barrière |
| Coût pour le chemin chaud | un bras `app` de plus dans le `match` du nom |

---

## 1. Enregistrement

**Une table statique, fournie au démarrage, jamais modifiée.** `&'static [Def]` : pas
d'allocation, pas de structure à vie longue qui grandit (ARCHITECTURE §5), rien à protéger.

- `radixox::server::run(commands)` remplace `server::main()` (qui devient `run(&[])`).
- Binaire sans libc : le contenu de `src/bin/nostd.rs` (`_start`, `panic_handler`,
  allocateur, `_Unwind_Resume`) passe dans une macro `radixox::nostd_main!(COMMANDS)`,
  pour que l'utilisateur n'ait pas à recopier de l'assembleur. `radixox-nostd` devient
  `nostd_main!(&[])`. Le code des commandes doit donc être `no_std` + `alloc` (même règle
  que le reste de `radixox`, project_no_std).
- **Espace de noms `APP` (décidé le 2026-12-05)** : une commande custom s'appelle
  `APP <SOUS-COMMANDE> args…` (`APP TRANSFER a b 10`), comme `CLIENT LIST` ou
  `CONFIG GET`. Une seule intégrée de plus (`app`) dans `dispatch_inner` ; tout le reste
  est à la table. **Aucune collision possible** avec une intégrée présente ou future, ni
  de règle de nommage à faire respecter.
- **Vérifié au démarrage** (refus de démarrer sinon) : sous-commandes en minuscules ASCII,
  ≤ 64 o, uniques, arité cohérente avec `Keys`. La table est triée une fois (ou exigée
  triée) → recherche dichotomique.
- `COMMAND INFO` / `COMMAND LIST` les montrent comme des sous-commandes de Redis :
  `app|transfer` ; `APP HELP` liste la table.

### 1.1 `Def`

```rust
pub struct Def {
    pub name: &'static str,
    pub arity: Arity,          // Exact(n) | AtLeast(n) | Between(a, b) — arguments, nom exclu
    pub flags: Flags,          // WRITE, DENY_OOM, ADMIN, NO_REPLICA_READ…
    pub keys: Keys,            // positions des clés : Range(first, last, step) | Fn(fn(&Args) -> …)
    pub run: Run,
}
pub enum Run {
    Func(fn(&mut Ctx, &Args) -> Result<(), Abort>),                 // niveau 1
    Scan(&'static ScanDef),                                          // niveau 2 (§5)
    Job(fn(&mut Ctx, &Args) -> Result<Box<dyn Job>, Abort>),         // niveau 3 (§6)
}
```

`Keys` sert à : `COMMAND INFO` / `COMMAND GETKEYS`, le préchargement (§3.4), `WATCH` (à
venir : les clés écrites sont de toute façon notées par `Ctx`), plus tard le routage si
on shard. Sans `WRITE`, toute écriture via `Ctx` rend `Abort::ReadOnly` (vérifié à
l'exécution, pas seulement déclaré).

---

## 2. Parse et aiguillage

Le parseur vit dans `radixox-lib` et ne connaît pas la table ; il n'a pas à la connaître.

- `dispatch_inner` : une branche `b"app" => Cmd::Custom { sub: args[0], args: borrowed!(1) }`
  (au moins un argument). Arguments **empruntés, `SmallVec` comme `Cmd::Command`** :
  l'auteur voit `&[&[u8]]` derrière `Args` (décidé le 2026-12-05). Une commande inconnue
  reste `ERR unknown command` comme aujourd'hui. Coût pour le chemin chaud : un bras de
  plus dans le `match` du nom, rien d'autre.
- `execute_into` : `Cmd::Custom` → recherche de `sub` dans la table → absente :
  `ERR unknown subcommand '…'. Try APP HELP.` (forme de Redis pour `CLIENT`) ; arité
  fausse : `ERR wrong number of arguments for 'app|…' command`.
- `is_write()` / `write_weight()` de `Cmd::Custom` dépendent de la table : ils passent du
  côté `radixox` (fonction `custom::weight(&cmd)`) ; `Cmd` les rend « inconnu » et
  `exec_normal` consulte la table. **v1 (décidé le 2026-12-05) : une commande custom passe
  toujours par le chemin normal, fenêtre fermée** : `hint_keys` rend `false` pour
  `Cmd::Custom`, ce qui coupe la série. L'entrée dans les séries AMAC (§3bis) est pour plus
  tard ; les contrats de §3ter la gardent possible sans casser l'API.
- `allowed_unauthenticated` : non. `allowed_in_pubsub` : non.
- `COMMAND COUNT` / `COMMAND LIST` / `COMMAND INFO` : intégrées + table.

---

## 3. Niveau 1 : fonction tout-ou-rien

### 3.0 Signature

```rust
fn transfer(cx: &mut Ctx, a: &Args<'_>) -> Result<impl Reply, Abort>
```

- **`Args<'a>` emprunté**, pas possédé : les arguments sont des tranches du tampon de
  réception, comme les clés des intégrées (`Cmd<'a>`). Ce qui doit être gardé dans
  l'arbre est copié par `Ctx` au moment de l'écrire (comme `SET` le fait déjà). Accesseurs
  qui rendent tous un `Result` (jamais de panique sur une donnée client) :
  `a.len()`, `a.bytes(i)`, `a.str(i)`, `a.i64(i)`, `a.u64(i)`, `a.f64(i)` (les parseurs
  de `cmd.rs`, `arg_f64` compris), `a.opt(i, &["NX", "XX"])` pour les mots-clés,
  `a.rest(i)` (itérateur). Erreurs → `Abort::Syntax` / `Abort::NotInteger`, messages de
  Redis.
- **Retour = une valeur typée qui sait s'encoder**, pas un `Frame` ni des octets écrits
  à la main :

  ```rust
  pub trait Reply { fn encode(self, out: &mut Out); }   // Out : le tampon de la connexion
  ```

  | Type rendu | RESP2 |
  |---|---|
  | `()` / `Ok` | `+OK` |
  | `i64`, `u32`, `usize` ; `bool` | `:n` ; `:1` / `:0` |
  | `&[u8]`, `&str`, `SharedByte`, `Vec<u8>` | `$len…` |
  | `Option<T>` | `T` ou `$-1` |
  | `Vec<T>`, `[T; N]`, `(A, B, …)` | `*n` puis chaque élément |
  | `Status("QUEUED")`, `Nil`, `NilArray` | `+…`, `$-1`, `*-1` |
  | `Streamed` | rien : la réponse a déjà été écrite par `cx.reply()` (grands tableaux de taille inconnue d'avance, `krange` par exemple) |

  Encodage direct dans `o.out` : pas de `SharedFrame` intermédiaire (qui alloue un `Vec`
  par tableau). Une seule frame de réponse par commande, vérifié en debug (`Streamed` :
  `cx.reply()` doit avoir ouvert exactement une frame).
- **`Err(Abort)`** = annulation (journal rejoué, sortie tronquée, effets retirés du flux)
  puis la réponse de l'abandon. **Seule voie d'erreur** : pas de réponse d'erreur avec
  écritures gardées. Un seul type d'erreur pour tout `run`, pour que `?` marche aussi bien
  sur les erreurs de `Ctx` / `Args` que sur celles de l'auteur :

  | Constructeur | Réponse |
  |---|---|
  | `Abort::code("NOTADMIN", format_args!("user {d} is not admin"))` | `-NOTADMIN user 10 is not admin` |
  | `Abort::msg("insufficient funds")` | `-ERR insufficient funds` |
  | `Abort::reply(v)` (`v: impl Reply`) | réponse **normale** quelconque (`:0`, `$-1`, tableau…) **après annulation** |
  | levées par `Ctx` / `Args` | `-WRONGTYPE …`, `-ERR syntax error`, `-ERR value is not an integer…`, `-ERR too many writes, use a job`, `-READONLY …`, `-OOM …` (messages de Redis) |

  - **Code d'erreur libre** (premier mot, comme `WRONGTYPE` ou `BUSY`) : c'est ce que les
    clients exposent et ce sur quoi on branche (`redis-py` : `ResponseError` dont le texte
    commence par le code ; Jedis, ioredis pareil). Une erreur RESP2 est **une ligne de
    texte** : pas de tableau ni de valeur structurée côté erreur ; pour ça, `Abort::reply`.
  - **Assainissement** : le code est vérifié (majuscules, chiffres, `_`, ≤ 32 o, sinon
    `ERR`) ; dans le message, `\r` et `\n` deviennent des espaces. Un message qui cite une
    donnée client ne peut donc pas injecter de RESP dans la réponse.
  - Le message est formaté dans un petit tampon inline (`format_args!`, pas d'allocation
    sous ~64 o).
  - `enum` d'erreurs de l'auteur : il écrit `impl From<MonErreur> for Abort` et utilise
    `?` partout.
- **Effacement du type de retour** : la table statique ne peut garder que des pointeurs de
  fonction d'un seul type. `Def::func(name, …, f)` est générique en `R: Reply` et range
  `f` avec un aiguillage monomorphisé `shim::<R>` (`fn(*const (), &mut Ctx, &Args, &mut
  Out) -> Result<(), Abort>`). À vérifier à l'écriture : cast de pointeur de fonction
  dans un `const fn` ; à défaut, une `macro_rules! command` génère l'aiguillage. Rien de
  visible pour l'auteur.
- Rendre une valeur lue sans la copier : `cx.get(k)` rend déjà un `SharedByte` (§3.1),
  qu'on rend tel quel ; relâché après l'encodage.
- RESP2 seulement, comme le reste du serveur (`HELLO 3` → `NOPROTO`) ; `Reply::encode`
  prendra la version du protocole le jour où RESP3 arrive.

Exemple complet :

```rust
fn transfer(cx: &mut Ctx, a: &Args<'_>) -> Result<i64, Abort> {
    let (from, to, n) = (a.bytes(0)?, a.bytes(1)?, a.i64(2)?);
    if n <= 0 { return Err(Abort::msg("amount must be positive")); }
    let have = cx.get_i64(from)?.unwrap_or(0);       // WRONGTYPE / non entier → Abort, propagé
    if have < n { return Err(Abort::msg("insufficient funds")); }
    cx.set_i64(from, have - n)?;
    cx.incr_by(to, n)?;
    Ok(have - n)                                      // → `:n`
}

fn top_users(cx: &mut Ctx, a: &Args<'_>) -> Result<Vec<SharedByte>, Abort> {
    let mut v = Vec::new();
    cx.krange(a.bytes(0)?, None, a.u64(1)? as usize, |k, _| v.push(SharedByte::from_slice(k)))?;
    Ok(v)                                             // → `*n` de bulk strings
}
```

### 3.1 `Ctx`

`Ctx` emprunte `&mut OxidArt` et le tampon de sortie de la connexion, plus trois tampons
**temporaires** (bornés par la commande, permis par ARCHITECTURE §5) : journal
d'annulation, effets, clés touchées. Il n'expose **jamais** `OxidArt` directement :
sinon une écriture échapperait au journal d'annulation et au flux.

| Famille | Méthodes (v1) |
|---|---|
| Clés | `exists`, `type_of`, `ttl_ms`, `expire_at(k, abs_ms)`, `persist`, `del` |
| String | `get(k) -> Option<SharedByte>`, `get_i64`, `set(k, v, Ttl::Keep\|At(ms)\|None)`, `incr_by` |
| Hash | `hget`, `hset`, `hdel`, `hlen` |
| Set | `sismember`, `sadd`, `srem`, `scard` |
| ZSet | `zscore`, `zadd`, `zrem`, `zincrby` |
| List | `lpush`/`rpush`, `lpop`/`rpop` (réveil des bloqués, §3.6) |
| Parcours borné | `krange(prefix, from, n, |k, v| …)`, `mget(&[k], |i, v| …)` (descentes entrelacées) |
| Temps | `now_ms()` = `art.now`, figé pour la commande : déterministe |
| Réponse | `reply()` : `ok`, `int`, `bulk`, `nil`, `array(n)`, `error` — écrit directement dans `o.out` |

**Les lectures rendent des `SharedByte`** (clone, rc+1 ; décidé le 2026-12-05), pas des
emprunts. Le compte est dans l'en-tête juste devant les données (`[len u16][rc u8][lfu
u8][données…]`) : lire la valeur, ou seulement sa longueur, charge déjà cette ligne ;
l'incrément ne coûte pas de miss, seulement une ligne salie (réécrite à l'éviction) et
le décrément au relâchement. En échange : aucune contrainte de durée de vie pour
l'auteur, une valeur lue peut être gardée à travers une écriture et rendue telle quelle
en réponse. Les clones sont relâchés avant la fin de la commande (l'auteur ne peut pas
les garder : `run` ne garde rien entre deux appels), l'audit d'unicité du GC passe.
Entier stocké (`Value::Int`) : `get_i64` direct ; `get` le formate (allocation), comme `GET`.
Aucun idx exposé (règle d'or §1.1).

### 3.2 Chaque écriture, trois notes

Avant d'écrire, `Ctx` :
1. **annulation** : l'état antérieur de ce qui change (entrées `Undo` de TX_DESIGN §6.2 :
   `Key`, `Ttl`, `HashField`, `SetMember`, `ZMember`, `Container`) ;
2. **effet** : la commande intégrée équivalente, temps absolu (`SET k v PXAT t`,
   `HSET`, `ZADD k score m`, `DEL`, `PEXPIREAT`, `LPUSH`…), encodée en RESP dans le tampon
   d'effets ;
3. **clé touchée** (dédupliquée en fin de commande) : réveil des bloqués, `WATCH`.

Coût : une descente de plus par écriture pour lire l'ancien état. Optimisation plus tard :
variantes d'`OxidArt` qui rendent l'ancienne valeur en écrivant (`set` → `Option<RawVal>`).

### 3.3 Fin

- `Ok(())` : journal d'annulation jeté (les conteneurs détachés partent en libération par
  tranches, comme UNLINK) ; effets poussés dans le flux (§4) ; clés touchées → bloqués.
- `Err(abort)` : journal rejoué à l'envers par les mêmes points de mutation (barrière de
  save comprise) ; `o.out` tronqué à son début (la réponse partielle disparaît) ; réponse
  `-ERR …` (ou le préfixe choisi par `Abort`) ; effets et clés touchées jetés.
- Erreur de type (`hget` sur une string) : `Abort::WrongType` que l'auteur propage avec
  `?` → rollback, `-WRONGTYPE …`.

### 3.4 Bornes

Une fonction n'est pas préemptible : elle ne doit pas être longue (ARCHITECTURE §1.2).
- Plafond du journal d'annulation (`RADIXOX_CUSTOM_MAX_WRITES`, défaut 10 000 entrées) et
  des parcours (`krange` ≤ N) : dépassé → `Abort::TooLarge` (« use a Job »), rollback.
- Le reste (boucles de calcul pur) est la responsabilité de l'auteur : c'est du code de
  confiance, comme le serveur.
- Préchargement et descentes entrelacées : §3bis.

### 3.5 Admission

Les vérifications d'`exec_normal` / `admit_write` s'appliquent si `WRITE` : réplica en
lecture seule, `MISCONF`, plafond du flux AOF, `maxmemory` (`DENY_OOM` : refus avant
d'exécuter, poids déclaré ou 1). Pendant l'exécution, pas de vérification `maxmemory` en
v1 (comme une intégrée : une commande peut dépasser d'elle-même).

### 3.6 Clients bloqués

`produced_key(&cmd)` ne voit qu'une clé ; pour une custom, ce sont les clés touchées de
type List / ZSet après commit : même service (`self.blocked.watched(k)` puis service
direct). À faire après le commit, jamais avant : un rollback ne doit pas avoir servi un
élément.

### 3.7 Panique

`panic = "abort"` : une panique dans une commande custom arrête le serveur, comme dans le
reste du code. Pas de garde `Drop` (pas d'unwind). Écrit en tête de la doc de l'API :
« aucune donnée client ne doit pouvoir provoquer de panique » vaut aussi pour vous ; les
accesseurs d'`Args` rendent des `Result`, jamais d'index qui panique.

---

## 3bis. AMAC : un plan d'accès déclaré avant l'exécution

> **Pas en v1** (décision du 2026-12-05) : en v1, les commandes custom ne passent pas par
> AMAC, pas de `plan`, pas d'étages, pas de rejeu spéculatif. Cette section garde l'étude
> pour plus tard ; §3ter liste ce que la v1 doit respecter pour ne pas la fermer.

### 3bis.1 Le problème

```
DELUSERIFADMIN <deleter_id> <deleted_id>
  if cx.get("user:<deleter_id>:admin") == "1" { cx.deln("user:<deleted_id>:") }
```

Exécutée naïvement : descente de la clé admin (miss DRAM à chaque étage), puis descente du
préfixe (autres miss). Les deux chemins sont pourtant connus **dès les arguments** : on
peut les descendre ensemble, et avec ceux des 63 autres frames de la fenêtre (pipeline ou
autres connexions). C'est exactement ce que fait le moteur pour les intégrées
(RUNTIME_ARCH §8bis) : phase 1 `amac_descend` (lecture pure, N voies, un `Hint` par
clé), phase 2 exécution dans l'ordre, fenêtre d'oxidart ouverte, chaque accès repris à son
indice.

Il faut donc que la commande **dise ses accès avant de s'exécuter**, puisque le moteur
ne peut pas les deviner : rejouer la fonction « à blanc » ne marche pas, la branche prise
dépend des valeurs lues (une lecture à blanc rend `None`, le `deln` n'est jamais vu).

### 3bis.2 API : `plan` puis `run`, reliés par des poignées

```rust
fn plan(a: &Args, p: &mut Plan) -> Result<(), Abort> {
    p.key(format_args!("user:{}:admin", a.str(0)?));   // → Acc(0) : point
    p.prefix(format_args!("user:{}:", a.str(1)?));     // → Acc(1) : sous-arbre
    Ok(())                                             // Err : erreur d'argument, rien n'est descendu
}

fn run(cx: &mut Ctx, a: &Args) -> Result<(), Abort> {
    if cx.get(Acc(0))? == Some(b"1") {
        cx.deln(Acc(1))?;                              // détache, libération par tranches
        cx.reply().int(1);
    } else {
        cx.reply().int(0);
    }
    Ok(())
}

Def::func("deluserifadmin", Arity::Exact(2), Flags::WRITE, run)
    .with_plan(plan)
```

- `plan` est **pur et bon marché** : pas de `Ctx`, seulement les arguments. Il rend des
  accès numérotés dans l'ordre de déclaration : `key(k)` (une valeur), `prefix(p)` (la
  racine du sous-arbre, `locate_prefix`), plus tard `field(k, f)` (conteneur puis champ
  valart, `amac_fields` existe déjà pour HGET / SISMEMBER).
- Une clé qui **est** un argument : `p.key_arg(0)`, empruntée au tampon de réception,
  zéro copie. Une clé calculée est écrite dans un tampon **temporaire de la fenêtre**
  (alloué à l'ouverture, rendu à sa fermeture : permis, borné par l'opération ;
  feedback « pas de tampons gardés » respecté).
- `Ctx` accepte une poignée `Acc(i)` **ou** une clé brute partout. Brute ou non planifiée :
  descente normale (correct, juste sans recouvrement) ; un compteur `INFO` /
  debug « accès hors plan » aide l'auteur. Pas d'obligation de tout planifier.
- Les commandes dont les clés sont les arguments (`Keys::Range`) ont un plan implicite :
  rien à écrire.
- Clé de second saut (« lire `user:x:team`, puis `team:<valeur>` ») : étages de plan,
  §3bis.6.

### 3bis.3 Exécution dans la fenêtre

`hint_keys` reçoit une branche `Cmd::Custom` qui appelle `plan` et pousse ses accès ;
`execute_hinted` construit un `Ctx` **en mode fenêtre** avec la tranche de `Hint` de la
commande. Chaque méthode de `Ctx` passe par la version `*_hinted` de l'opération
(`get_hinted`, `set_cond_hinted`, `del_hinted`, `with_hint` pour les conteneurs) ; les
règles de la fenêtre s'appliquent telles quelles (suppression par `remove_in_window`,
insertion par `set_raw` + `touch`, indice invalidé par `touched` / `moved` → cette clé
seule redescend). Le journal d'annulation ne change rien : rejouer l'annulation, ce sont
des `set` / `del` normaux, eux aussi sûrs dans une fenêtre.

**Ce qui change la forme ne peut pas se faire fenêtre ouverte** (`normalize` interdit) :
`deln` (coupe + `try_recompress` du parent), la greffe d'annulation d'un `deln`. Deux
temps :

- **v1 — fermer la fenêtre.** `Ctx::deln` fait `end_window` puis `Amac::cut` (mécanisme
  déjà utilisé pour un producteur attendu par un bloqué), puis `detach_prefix` hors
  fenêtre. Le recouvrement est quand même acquis : la descente du préfixe a été faite en
  phase 1, ses lignes sont en cache ; la redescente coûte du calcul, pas des miss (même
  constat que RUNTIME_ARCH §8bis point 3). Les frames suivantes de la série redescendent
  aussi, sur des lignes encore chaudes. Prix : une série coupée par `deln` exécuté.
- **v2 — `deln` dans la fenêtre.** Couper le lien parent → racine du sous-arbre tout de
  suite (aucun nœud libéré : le sous-arbre détaché part au journal ou à la libération par
  tranches), **reporter le `try_recompress` du parent à `end_window`** (liste « à
  normaliser », traitée avec les valeurs mortes, ancêtres d'abord), et noter le préfixe
  coupé : `resolve` fait redescendre toute clé qui commence par un préfixe coupé (petite
  liste, comparaison d'octets). Une série de 64 `DELUSERIFADMIN` reste alors entière.
  À valider avant : qu'une insertion fenêtre ouverte sous un parent non recompressé
  (nœud à un seul enfant, sans valeur) reste correcte, et que `end_window` rend la forme
  canonique (`assert_canonical` dans le différentiel `amac.rs`).

Un `Err` qui doit annuler un `deln` (greffe) : fenêtre fermée d'abord, comme en v1.

**Indice d'un préfixe = préchargement seulement (v1).** La validation des indices
(`touched`) compare des empreintes de clés exactes : elle ne voit pas qu'une frame plus tôt
a inséré ou retiré `user:X:foo` sous le préfixe `user:X:` (ce qui peut déplacer la racine
du sous-arbre : `split_child`, recompression). Un `Acc` de préfixe n'est donc pas repris
comme emplacement : `deln` relocalise (`locate_prefix`) sur des lignes chaudes. Le
reprendre demanderait une invalidation par préfixe (liste des clés touchées comparée au
préfixe), à n'ajouter que si la mesure le justifie.

### 3bis.4 Ce que ça donne sur l'exemple

Fenêtre de 64 `DELUSERIFADMIN` (pipeline ou 64 connexions) : 128 descentes entrelacées sur
16 voies en phase 1, au lieu de 128 descentes en série. Phase 2 : chaque `get` est servi
à son indice (≈ une lecture de ligne déjà en cache) ; les `deln` exécutés coupent la
série en v1, pas en v2. À mesurer comme le reste (compté côté serveur, A/B alterné) :
custom avec plan contre sans plan, et contre la même logique en deux commandes client.

### 3bis.5 Dans la série des autres, sans point d'interruption dans `run`

> **Invariant.** La fenêtre AMAC est une unité de **préchargement**, pas de transaction.
> Seules les **descentes** (lectures pures) sont entrelacées entre frames ; les
> **exécutions** ne le sont jamais. Le `run` d'une custom s'exécute en entier, sans rendre
> la main, dans la phase 2 d'une seule fenêtre, entre la frame d'avant et celle d'après.
> Aucune décision n'est prise sur une valeur de la phase 1 : elle ne sert qu'à choisir
> quoi descendre ; `run` relit tout. Rien ne « traverse » deux fenêtres.
>
> Conséquence : **ne jamais injecter une écriture de la commande dans la fenêtre** pour
> plus tard (« `get` maintenant, `del` mis en file AMAC ») : entre les deux, d'autres
> frames s'exécuteraient (un `SET user:10:admin 0`, un `SET user:X:…`) et la commande
> agirait sur une décision périmée. Le `del` se fait dans `run`, juste après le `get` ;
> c'est seulement **sa descente** qui a été faite à l'avance.

Une custom avec plan entre **dans la même série** que les intégrées : ses accès sont des
voies AMAC comme les autres. Plusieurs custom dans la fenêtre ne posent pas de problème,
parce que le moteur sépare deux choses :

| Phase | Nature | Qui |
|---|---|---|
| 1 : descentes | lecture pure, **spéculative**, entrelacée entre toutes les frames | `plan` (déclaratif) |
| 2 : exécution | **séquentielle**, dans l'ordre des frames, chaque frame d'un bloc | `run` (synchrone) |

`run` n'attend jamais le moteur : quand il est appelé, les indices sont déjà là, dans
`Ctx`. Pas de `Future`, pas de point d'interruption, donc **l'isolation et le
tout-ou-rien restent gratuits** : trois transactions de la fenêtre s'exécutent l'une
après l'autre, chacune d'un bloc ; si la première écrit une clé que la troisième a
planifiée, l'indice de la troisième est invalidé (`touched`) et elle redescend, comme
aujourd'hui entre un `SET` et un `GET` de la même fenêtre.

Un point d'interruption **au milieu de `run`** casserait tout : une autre frame
s'exécuterait entre deux écritures (isolation perdue), le journal d'annulation devrait
survivre à d'autres écritures. Exclu. Les seuls points d'interruption sont ceux des
niveaux 2 et 3 (entre deux tranches), avec une atomicité par tranche annoncée.

### 3bis.6 Clés dépendantes : des étages de plan, pas de `run` asynchrone

Le seul besoin d'« asynchrone » vient d'une clé qui dépend d'une valeur
(`get user:x:team`, puis `team:<valeur>`). Là, c'est le **plan** qui a des étages, pas
`run` :

```rust
fn plan(a: &Args, st: &mut Stage) -> Result<(), Abort> {
    match st.n() {
        0 => { st.key(format_args!("user:{}:team", a.str(0)?)); st.more() }   // Acc(0)
        1 => if let Some(t) = st.peek(Acc(0)) {                               // valeur spéculative
                 st.key(format_args!("team:{}", Str(t)));                     // Acc(1)
             },
        _ => {}
    }
    Ok(())
}
```

- Une voie AMAC est déjà une machine à états écrite à la main (descente étage par étage) :
  un étage de plan n'est qu'un état de plus. Quand la voie finit l'étage 0 d'une frame,
  elle lit la valeur (`peek`), rappelle `plan` avec `n = 1` et repart aussitôt sur la
  nouvelle clé ; les autres voies ne l'attendent pas.
- La valeur lue en phase 1 est **spéculative** : une frame plus tôt dans la fenêtre peut
  l'écrire en phase 2. Elle ne sert qu'à **choisir quoi précharger**, jamais de résultat :
  en phase 2, `run` relit `Acc(0)` pour de vrai, recalcule sa clé, et si elle diffère de
  celle du plan, `Ctx` la descend normalement. Une spéculation fausse coûte une
  descente, jamais une réponse fausse.
- `peek` en phase 1 ne supprime pas une valeur expirée et ne touche pas aux refcounts
  (lecture pure, comme `amac_descend`).
- Plafond d'étages (2 ou 3) et d'accès par frame ; au-delà, chemin normal.

Pourquoi pas `async fn plan` poll à la main (`Waker::noop`, sans runtime) : faisable en
`no_std`, mais l'état de chaque future vit dans une boîte allouée par frame et par
fenêtre, sa taille dépend du code de l'auteur, et le moteur perd la main sur l'ordre de
reprise. L'étage explicite (`st.n()`) n'alloue rien et garde l'état dans la voie. L'`async`
pourra venir plus tard comme sucre au-dessus, si les plans à étages deviennent courants.

### 3bis.6bis Variante : `run` rejoué en spéculation (pas de `plan` à écrire)

Pour les commandes à descentes dépendantes, écrire les étages à la main double la logique
(`INCR user:<HGET user:10 name>` : l'étage 1 refait le calcul de clé de `run`). Variante,
dans l'esprit de la « reconnaissance » de Calvin (OLLP) : **la phase 1 rejoue `run`
lui-même, en mode spéculatif**, autant de fois qu'il découvre une nouvelle clé.

- `Ctx` en mode spéculatif : une lecture d'une clé **déjà descendue** rend sa valeur
  (`peek`, lecture pure) ; une lecture d'une clé **inconnue** la note et rend
  `Err(Abort::Pending)`, que le `?` de l'auteur propage : le rejeu s'arrête là. Une
  écriture note sa clé (son point d'insertion sera préchargé) et ne fait rien. Rien
  n'est répondu, rien n'est journalisé.
- La voie AMAC descend les clés notées, puis rejoue `run` : il va plus loin, jusqu'à la
  clé inconnue suivante ou la fin. Plafond de rejeux (3) ; au-delà, chemin normal.
- Étage 0 gratuit : les clés qui sont des arguments (`Keys`) et un `plan` éventuel sont
  descendus avant le premier rejeu, en parallèle ; le rejeu ne sert qu'aux sauts
  dépendants. Sans ça, deux lectures indépendantes dans `run` seraient découvertes l'une
  après l'autre (le recouvrement entre frames de la fenêtre reste, pas celui dans la
  frame).
- Coût : `run` exécuté 1 + (nombre de sauts) fois, mais sur des lignes en cache — du
  calcul contre des miss DRAM, le même pari que la redescente de §8bis.
- Condition : `run` déterministe et sans effet hors de `Ctx` (vrai par construction :
  `no_std`, pas d'I/O ; un `static mut` de l'auteur le casserait, déjà déconseillé §7).
  Les écritures spéculatives ne sont pas visibles aux lectures spéculatives suivantes :
  ça ne coûte qu'une prédiction moins juste, la phase 2 relit tout pour de vrai.

Choix proposé : `plan` explicite (un étage) pour les commandes simples en v1 ; rejeu
spéculatif quand une commande à saut dépendant le demande. Les étages manuels de §3bis.6
restent possibles pour qui veut des voies sans rejeu.

### 3bis.7 Garde-fous

- `plan` et `run` doivent parler des **mêmes** clés : vérifié en debug (chaque `Acc(i)`
  résolue est comparée à `locate`, assertion déjà présente dans `resolve`).
- `plan` ne voit pas l'arbre : il ne peut rien y garder (règle d'or §1.1).
- Le différentiel `radixox/tests/amac.rs` tire des commandes custom de test (avec et sans
  plan, avec `deln`, avec `Err`) : réponses et arbre identiques au chemin normal.
- Plafond : au plus `B` accès planifiés par frame (la fenêtre porte 64 clés indicées) ;
  au-delà, la commande passe par le chemin normal.

---

## 3ter. Contrats de la v1 qui gardent AMAC possible

Rien d'AMAC en v1, mais ces choix ne coûtent rien maintenant et évitent de casser l'API
des auteurs plus tard :

1. **Clés passées par `impl Into<KeyRef>`** dans toutes les méthodes de `Ctx` : une clé
   brute aujourd'hui ; une poignée `Acc(i)` demain s'ajoute comme une conversion de plus.
2. **Un seul point d'accès à l'arbre dans `Ctx`** (une couche interne `locate → opération`) :
   passer en mode fenêtre (`*_hinted`, `with_hint`) sera un changement local à `Ctx`,
   pas une réécriture de chaque méthode.
3. **`Def` construit par fonctions** (`Def::func(…)`, champs privés) : `.with_plan(…)`
   s'ajoutera sans changer les déclarations existantes.
4. **`Keys` obligatoire dès la v1** (il sert déjà à `COMMAND INFO` / `GETKEYS`) : il
   deviendra l'étage 0 gratuit du plan (§3bis.6bis).
5. **Contrat de `run`, écrit dans la doc dès la v1** : déterministe, aucun effet hors de
   `Ctx`, pas d'état global mutable. Il rend possibles le rejeu spéculatif et la
   relecture par effets ; le relâcher plus tard serait impossible sans casser des
   commandes.
6. **Pas d'idx exposé** : les lectures rendent des valeurs (`SharedByte`), jamais un
   emplacement. Un indice AMAC reste ainsi une affaire interne.
7. **`run` ne rend jamais la main** (synchrone, pas de `Future`) : l'atomicité ne repose
   que sur ça. Ce qui doit s'interrompre est un niveau 2 ou 3, atomique par tranche,
   et l'annonce.

---

## 4. Effets dans le flux (AOF, réplication)

Aujourd'hui `journal::plan` / `finish` poussent la **frame reçue** (`Verbatim`,
`IfChanged`) ou une réécriture (`SRem`, `Blocking`). Pour une custom :

**Décidé le 2026-12-05 : un seul modèle, celui des intégrées.** Chaque écriture de `Ctx`
pousse son effet **directement dans le flux**, comme une commande normale (une commande
intégrée encodée, la même que ce qu'une intégrée journalise) ; `Err` **retire du flux tout
ce que la commande y a écrit**. Pas de tampon d'effets à part, pas d'enveloppe, pas de
format nouveau.

- `Stream` reçoit un groupe : `group_begin() -> mark` (longueur de `cur`),
  `group_abort(mark)` (tronque `cur`), `group_end()`. **Pendant un groupe, `push` ne
  ferme jamais le bloc** (le test `FILL` attend `group_end`) : rien de la commande n'est
  dans un bloc fermé, donc pris par l'écrivain ou un réplica, tant qu'elle n'a pas fini ;
  tronquer est sûr. Un bloc peut dépasser `FILL` d'autant (déjà permis : une grosse frame
  fait un bloc à elle seule) ; le plafond d'écritures (§3.4) le borne.
- Tout le groupe est dans **un seul bloc** (crc d'un bloc entier) : un bloc arraché à la
  relecture perd la commande entière ou rien ; un réplica applique des blocs entiers.
  L'atomicité de la durabilité vient gratuitement.
- `journal::plan` rend `Journal::Skip` pour `Cmd::Custom` (la frame `APP …` n'est jamais
  écrite) ; `Ctx` encode les effets. Sans AOF ni réplica (`journal` absent), `Ctx`
  n'encode rien.
- Relecture et réplica : `journal::apply` tel quel, ce ne sont que des intégrées ;
- les effets sont **déterministes par construction** (temps absolus, valeurs calculées) :
  pas besoin du binaire sur le réplica, ni du même binaire à la relecture de l'AOF ;
- durabilité (`holds`, `release_upto`, `everysec`/`always`) : inchangée, c'est
  `journal_finish` qui s'en charge ;
- pas de changement de format : `journal::VERSION` ne bouge pas.

Option écartée en v1 : journaliser la commande elle-même (`Flags::DETERMINISTIC`) pour
les commandes à fort effet de levier (une ligne → 10 000 effets). Elle exige le même
binaire partout et au rejeu ; à reprendre si la taille de l'AOF le justifie.

---

## 5. Niveau 2 : parcours filtré fourni

Le serveur fournit le parcours (machinerie de SCAN : curseur = dernière clé rendue,
SCAN_DESIGN.md) ; l'auteur ne fournit que le filtre.

```rust
pub struct ScanDef {
    pub prefix_arg: usize,                               // argument qui donne le préfixe
    pub filter: fn(&mut Ctx, key: &[u8], v: ValRef<'_>, a: &Args) -> Result<Act, Abort>,
    pub reply: ScanReply,                                // Count | Keys | Custom(fn…)
}
pub enum Act { Skip, Emit, Delete }                      // écritures plus riches : via Ctx
```

- Un job de fond intégré (`jobs.rs`) : tranche de `job_budget` clés par tour, connexion
  parquée, les autres servies.
- **Atomique par tranche seulement** : chaque tranche est un niveau 1 (journal
  d'annulation, effets en un groupe du flux par tranche). Une `Err` annule la tranche en cours et
  arrête ; les tranches précédentes restent. Documenté comme tel (comme `KEYS` / `UNLINK`
  préfixe ne sont pas des instantanés).
- Cas d'usage visés : « supprimer les `session:*` dont le champ `seen` < t »,
  « compter / lister les `user:*` qui vérifient p », migration de format de valeur.

## 6. Niveau 3 : machine à états

```rust
pub trait Job: 'static {
    fn step(&mut self, cx: &mut Ctx, budget: usize) -> Result<Step, Abort>;  // Continue | Done
    fn cancel(&mut self, _cx: &mut Ctx) {}            // déconnexion, SHUTDOWN
}
```

- `'static` : l'état ne peut pas emprunter l'arbre ; `Ctx` n'expose pas d'idx. Entre deux
  tranches l'état ne tient que des clés et des données possédées (règle d'or §1.1, par
  le type).
- Même parcage que `RangeJob` (`exec::defer` / `take_deferred`, `park_deferred_range`) :
  généraliser `DEFERRED` à `enum Deferred { Range(RangeJob), Custom(Box<dyn Job>) }`.
- Réponse accumulée dans le tampon du job (`BigBuf`, comme `KeysJob`), envoyée à `Done`.
- Atomique par tranche (§5). Une tranche = un `step`, budget passé par le cœur.

---

## 7. Ce qui ne change pas / garde-fous

- Barrière de save, GC des `SharedByte`, compactage : rien à faire, `Ctx` passe par l'API
  d'`OxidArt` / `valart`.
- Pas d'I/O dans une commande (pas de fichier, réseau, sommeil) : `Ctx` n'en offre pas,
  et le crate est `no_std`. Un besoin d'I/O = une fonctionnalité du serveur, pas d'une
  commande.
- État persistant d'une commande = **des clés dans l'arbre** (sauvées, répliquées). Un
  `static mut` de l'auteur ne l'est pas : déconseillé, et contraire à « tout octet à vie
  indéterminée est déplaçable » (ROOTS_DESIGN §1).
- `MULTI` / `EXEC` (à venir) : une custom peut être mise en file ; son atomicité propre
  tient, `EXEC` garde la sémantique Redis autour.

---

## 8. Dépendances côté oxidart

- **Détacher / regreffer une valeur sans la matérialiser** : `OxidArt::take` rend une
  `Value` (un Hash devient un `Vec` : copie O(n)). Il faut une API publique
  `take_raw(k) -> Option<Detached>` / `put_raw(k, Detached, exp)` sur `RawVal` (idx du
  conteneur gardé), pour `Undo::Container` (DEL ou écrasement d'un gros Hash / Set /
  ZSet / List / Bitset) sans copie (TX_DESIGN §6.2).
- Lecture de l'ancien état d'un champ en écrivant (optimisation §3.2, facultative).
- `DELPREFIX` + greffe (TX_DESIGN §7) : seulement si `Ctx::delprefix` est voulu en v1.

---

## 9. Ordre de réalisation

1. `APP` → `Cmd::Custom` dans `cmd.rs` (+ tests du parseur) ; table, vérifications au
   démarrage, `server::run(commands)`, `COMMAND COUNT/INFO`.
2. `Ctx` niveau 1, **strings et TTL seulement** : lectures, `set`/`del`/`incr_by`/
   `expire_at`, réponse, journal d'annulation `Key`/`Ttl`, `Abort`. Exemple
   `examples/custom_transfer.rs`.
3. Groupes du flux (`group_begin` / `group_abort` / `group_end`), effets écrits par `Ctx`, test : AOF relu par un binaire **sans**
   la commande ; réplica sans la commande.
4. Hash / Set / ZSet / List champ par champ ; `take_raw`/`put_raw` (§8) ; réveil des
   bloqués.
5. `nostd_main!` ; test d'intégration contre un binaire sans libc avec une commande.
6. Niveau 2 (parcours filtré), puis niveau 3 (`trait Job`).
7. Plus tard, sur mesure : AMAC (§3bis) — `plan` + `Acc`, `Ctx` en mode fenêtre, `deln`
   qui ferme la fenêtre, puis rejeu spéculatif pour les sauts dépendants.

**Tests** : modèle de référence (BTreeMap) avec commandes custom aléatoires qui abandonnent
au hasard → après `Err`, arbre identique (listing, nombre de nœuds, `assert_canonical`) ;
rollback pendant un BGSAVE (dump = vue T0) ; flux : maître avec custom → relecture /
réplica → `DEBUG DIGEST` égal.

---

## 10. Écarté

| Option | Raison |
|---|---|
| Lua / scripts | gros chantier, interprète dans un serveur `no_std`, latence imprévisible |
| WASM | runtime à embarquer, copies aux frontières, plafond d'instructions à gérer ; à revoir seulement si le chargement à chaud devient un besoin |
| `dlopen` de plugins | impossible dans un binaire statique sans libc ; ABI Rust instable |
| Écritures mises de côté puis appliquées au commit | chaque lecture devrait consulter le tampon, pour chaque type (COMMANDS_PLAN §6) |
| Journaliser la commande custom elle-même | réplicas et relecture liés au binaire (§4, option plus tard) |
| Exposer `&mut OxidArt` | contourne annulation, effets et bloqués |

## 11. Décisions et questions ouvertes

Tranché le 2026-12-05 :
- liaison statique, `server::run(COMMANDS)` / `nostd_main!` ;
- espace de noms `APP <sous-commande>` (§1) ;
- `fn(&mut Ctx, &Args) -> Result<impl Reply, Abort>` (§3.0), `Args` = `&[&[u8]]`
  emprunté (`SmallVec` du parseur) ;
- `Err(Abort)` seule voie d'erreur, tout annulé ; code d'erreur libre (`-NOTADMIN …`) ou
  réponse normale après annulation (`Abort::reply`) (§3.0) ;
- plafond d'écritures d'un niveau 1 : 10 000 par défaut, `RADIXOX_CUSTOM_MAX_WRITES` ;
- effets écrits directement dans le flux, retirés sur `Err` : même modèle que les
  intégrées (§4) ;
- pas d'AMAC en v1, contrats §3ter ;
- lectures en `SharedByte` (§3.1) : produire un `&[u8]` lit déjà l'en-tête qui porte le
  compte, l'incrément est négligeable.

Ouvert : rien de bloquant pour l'étape 1 (§9).

## 12. Ajouts du 2026-12-26 (commandes ACID)

- **`cx.once(id)`** : l'identifiant et la réponse sont enregistrés avec les effets ; un second essai
  rend la première réponse. Sans ça, un client sans réponse (coupure, `WAITAOF` non confirmé) qui
  réessaie peut exécuter deux fois.
- **`Flags::DURABLE`** : la réponse attend toujours la garantie de `WAITAOF` (DURABILITY_DESIGN §17.5), sans que
  le client ait à le demander.
- **`cx.publish(canal, message)`** : envoyé après le commit, et après la confirmation si `DURABLE`.
- **`maxmemory`** : §3.5 date d'avant la limite stricte. Une écriture de `Ctx` qui ne tient pas rend
  `Abort` `-OOM` (tout est annulé) ; plafond des effets en octets, en plus du nombre d'écritures.
  Une politique `allkeys-*` peut évincer des données transactionnelles : à documenter
  (`volatile-*`, clés sans TTL).
- **Kit de test** pour les auteurs : échec injecté à chaque écriture, crash et rejeu, réplica ;
  l'état doit être identique.
- `now_ms()` suppose l'horloge en millisecondes (DURABILITY_DESIGN §17.2).
- Rappel : `MULTI` / `EXEC` n'annule rien sur une erreur à l'exécution ; « tout ou rien » passe par
  une commande Rust de niveau 1. Les niveaux 2 et 3 ne sont atomiques que par tranche.
