# Audit `struct` : structures contre leur modèle abstrait
Base a664d33, branche `audit-struct`, 6 commits. Lignes d'origine données sur a664d33. Oracle : Valkey local ou modèle Python ; binaire no_std release sauf mention.

## Bugs
| # | Gravité | Symptôme | Origine | Preuve | Correctif | Testé |
|---|---|---|---|---|---|---|
| 1 | Critique | Un client ordinaire arrête le serveur (SIGSEGV) : `DEL k`, `ZADD k` de 200 membres au même score, `ZADD k 7 x` dans un pipeline | oxidart/src/zset/btree.rs:708 `insert_finger` : `search` lit les membres (ex-aequo) de la feuille notée par AMAC avant que `path_up` vérifie qu'elle vit encore | Reproduit : no_std release, glibc release, glibc debug (serveur parti, signal non capturé) ; reports/struct-repro/zset_segv.py | c02275d | Oui, 403/403 ; rejeu des lots sans plantage |
| 2 | Moyenne | `SCAN` sans fin si la clé "" existe (`COUNT 1`) | oxidart/src/krange.rs:475 `range_walk`, :525 `scan_keys` : position vide = « début », donc confondue avec la clé "" | Reproduit | 8da176e | Oui (587/588 ; l'échec est `writes_keep_evicting_during_a_save`, déjà connu) |
| 3 | Moyenne | `DECRBY k -9223372036854775808` écrit une valeur fausse (5 devient -9223372036854775803) au lieu d'une erreur | oxidart/src/counter.rs:57 `wrapping_neg`, et chemin AMAC radixox/src/exec/mod.rs:435 | Reproduit | Chez `input`, pas ici | Voir `input` |
| 4 | Moyenne | `SRANDMEMBER`/`HRANDFIELD` : des membres ne sortent jamais (241 sur 1000 en 40 000 tirages) | valart/src/set.rs:752 `set_random`, valart/src/hash.rs:773 `hash_random` : la descente ne s'arrête que sur une case sans enfant | Reproduit | b39528e (tous atteignables, pas exactement uniforme) | Oui, 347/347 |
| 5 | Moyenne | `ZSCAN` oublie un membre présent du début à la fin si son score baisse pendant l'itération (0 fois, Valkey 1) ; contredit ANALYSE_ART_UNIFIE §13 | oxidart/src/zcommand.rs:900 `zscan_page` : position = (score, membre), et le score change | Reproduit | Aucun, voir À décider | - |
| 6 | Faible | `SPOP k` : mêmes membres défavorisés, jamais tirés tant que leur case a un enfant | valart/src/set.rs:720 `set_pop`, même cause que 4 | Lu dans le code | Aucun, voir À décider | - |
| 7 | Faible | `INCR`/`HINCRBY` comptent "007", "+5", "-0" au lieu de répondre une erreur | oxidart/src/value.rs:549 et :664, hcommand.rs:362 : `str::parse` trop permissif | Reproduit | f193d41, voir À décider | Oui |
| 8 | Faible | `BITCOUNT k -5 -10` rend 1 au lieu de 0 (2 octets) | oxidart/src/bcommand.rs:94 : bornes ramenées à 0 avant comparaison | Reproduit | 2c5f345 | Oui, 295/295 |
| 9 | Faible | `SPOP k 1` rend une chaîne au lieu d'un tableau, `SPOP k 0` une erreur au lieu de `[]` | oxidart/src/scommand.rs:185 : la forme suivait la valeur de `count`, pas sa présence | Reproduit | f0daaf8 (un ancien test imposait l'erreur, modifié) | Oui, 295/295 |

Suite d'intégration complète non relancée après c02275d : seulement oxidart, valart, radixox lib et les fichiers touchés.

## Autres doigts et indices AMAC du ZSet (même motif que le bug 1), par lecture
Seul `insert_finger` était fautif. Sains : `locate_finger` (compare poignées et scores, puis `path_up`, aucun membre lu) ; `update` (réinsère par `insert_finger` corrigé) ; `set_score` et l'index membre vers score (recherche refaite) ; zset/amac.rs phase 1 bis (finie avant `begin_window`) ; `ZTouch::prefetch` (adresses seulement).
Corruption silencieuse par ce chemin : aucune d'après la lecture (rien d'écrit avant `path_up`), non prouvé. Coût du correctif : 5484 -> 5488 instructions par ZADD ; débit non concluant.

## À décider
- **f193d41 et anciens AOF** : un `INCR` journalisé sur "007" répondra une erreur au rejeu au lieu de compter ; la valeur rechargée peut différer. Options : intégrer tel quel (= Redis), ou rester permissif au rejeu.
- **ZSCAN** : parcourir par hash du membre comme SSCAN/HSCAN (garantie tenue, ordre des scores perdu), ou corriger la promesse dans la doc. Restructure : non corrigé.
- **SPOP** : s'arrêter sur une case à enfant oblige à remonter une feuille à chaque tirage, ce que `set_pop` évite exprès. Options : payer cette remontée, ou documenter le biais.

## Suspects
- SETBIT très lointain pendant une bascule compact -> classique : agrandissement possible à 512 Mio (lu, non reproduit).
- `INCRBY k 05` accepté, refusé par Valkey : parsing (cmd.rs:911), signalé à `input`.
- KRANGE sur beaucoup de clés expirées ou non chaînes : travail non borné (perf, lu).
- Levé : échéance de feuille non bornée à 56 bits ; un client ne peut pas atteindre la borne.

## Verdict des racines
- Bits : TENU en test (2,59 M commandes en release, 1,87 M en debug no_std), après le bug 8.
- Séquence (List) : TENU en test (1,26 M commandes contre Valkey).
- Set, Hash : contenu TENU en test (Set 586 k commandes ; Hash : seul écart, le bug 7) ; tirages NON TENUS avant b39528e, SPOP reste biaisé.
- Ensemble trié : NON TENU avant c02275d ; ensuite aucun écart sur 1,55 M commandes. ZSCAN : NON TENU.
- Carte triée (clés, KRANGE, KREVRANGE, KEYS, SCAN MATCH) : TENU en test après 8da176e (2,25 M commandes).
- SCAN/SSCAN/HSCAN/ZSCAN sous ajouts et retraits : TENU en test (2,45 M), sauf changement de score.
- TTL : PAS FINI. Mon seul passage a affiché des écarts, mais le script notait comme présente une clé absente après `PERSIST` ; ni corrigé ni relancé, donc aucun verdict.

## Non couvert
Miri ; fuzz Rust avec contrôle interne à chaque pas ; TTL, évicteur et recul d'horloge ; debug no_std hors bitset ; SWAR contre scalaire au-delà des tests existants ; compress.rs et prefetch_batch.rs non lus en entier.

## Écarts de doc
ARCHITECTURE §2.1 (8 inline, ms ; en réalité 16/16/32/256, secondes), §2.2 (List dite sans commandes, seuil Hash/Set <= 8 ; Hash compact jusqu'à 32) ; ANALYSE §13 : score dit rangé dans l'index, il vit dans l'objet du membre.

## Machine
Un serveur de debug lancé une fois hors `cap` (~30 s). 27 plantages de mes fuzz entre 16:35 et 16:41, chacun avec un coredump hors quota : cause possible du quasi-gel, non prouvé.
