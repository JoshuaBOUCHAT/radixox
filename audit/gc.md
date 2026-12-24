# Audit `gc` : allocateur, pool, GC, compactage (base a664d33) — CLÔTURÉ, arbre pas fini
Racine P : aucun pointeur, idx, poignée ou référence utilisé après déplacement ou libération ; rien rendu deux fois, perdu ou recouvert.

## Bugs
| Gravité | Symptôme | ORIGINE (a664d33) | Preuve | Correctif | Testé |
|---|---|---|---|---|---|
| B2 GRAVE | Perte de données : SAVE répond OK, après redémarrage un ZSet de ~930 membres est relu vide | oxidart/src/zset/btree.rs:1825 (`header_of`), utilisé en 1910 : table racine → en-tête gardée entre deux tranches ; DEL d'un ZSet puis reprise de son slot comme racine d'un autre → entrée périmée, `first`/`last` non corrigés quand une feuille de bout bouge | Reproduit sur le binaire no_std de base, 8 passages sur 36 ; test unitaire en échec avant | d1c3923 | Oui : 0 sur 36 avec les mêmes graines, oxidart --lib 270/270, intégration zset 23/23 |
| B1 faible | Plantage ; aucun chemin serveur trouvé (`deln` n'a pas d'appelant côté serveur) | oxidart/src/compact.rs:165 et 181 : pas de garde sur `save.free_after`, rempli par `deln` pendant une save (oxidart/src/lib.rs:1451) → sous-arbre détaché déplacé après `end_save` | Reproduit par test unitaire | bb90173 | Oui (oxidart --lib) |

### Plantage de test_gc_fuzz à 16:38:19 (PID 132704, general protection fault)
Bug du CODE : c'est B1. Commande `no_node_comp` (test de régression de B1, lancé avant le correctif), pile du core dans
`OxidArt::compact_step`. J'avais d'abord noté « boucle infinie » : faux, le processus attendait la fin de l'écriture du core.

## À décider
Rien (les deux correctifs sont locaux, sans octet en plus ; coût du correctif B2 en perf non mesuré : il remonte à la racine
pour chaque feuille de bout déplacée).

## Suspects (lus, non reproduits)
- oxidart/src/bitset/mod.rs:677-694 : une bascule finie par une écriture alors qu'elle est en file est retirée sans remettre
  `queued` à faux ; une bascule ultérieure du même bitset ne serait plus avancée en fond. Pas de réponse fausse attendue.
- raw_alloc.rs `on_owner()` toujours vrai en no_std : une allocation depuis le thread de fusion serait une course silencieuse.
  Je n'en ai trouvé aucune en lisant ce thread.
- `HiSlab::into_iter` fait `mem::forget(self)` : crédit du registre jamais rendu (usage non vérifié).
- `save_busy()` omet la save des bitsets (sans effet connu).
- Compactage de l'index ZSet : même table périmée, mais le nœud est seulement laissé en place (trou, pas de corruption).

## Verdict des racines : NON TENU sur a664d33 (B1, B2) ; PAS FINI après correctifs
- Pool, GC, SharedByte, poignées, compactages contre un modèle : TESTÉE par test_gc_fuzz, graines 1-12 × 60k et 40k opérations.
  Limite : ce fuzz N'A PAS trouvé B2 (trouvé par lecture). Il voit un défaut injecté (contrôle de génération des blocs
  retiré) ; les deux autres mutations prévues n'ont pas tourné.
- memcpy/memmove/memset/memcmp, bornes et recouvrement : TESTÉE (3220624 ; debug, native, x86-64, x86-64-v3).
- SmallVec : TESTÉE sous Miri, 4/4. `inline_childs` : Miri INDÉCIS (il refuse les drapeaux de notre mmap, pas un défaut du code).
- Compactage des listes, tombes de ZSet, tampons prêtés au noyau, refcount et débordement, plages du pool : lus sans
  trouver de défaut. Lecture seulement, sans preuve ligne à ligne consignée ici.

## Hors domaine
- `HiSlab::insert` panique quand la capacité virtuelle est épuisée (domaine maxmem), lu seulement.

## Écarts de doc
- ARCHITECTURE.md dit MEMORY_ARCH « rien d'implémenté » alors que l'essentiel l'est ; commentaire de raw_alloc.rs citant
  `src/bin/uringloop.rs`.

## Non couvert
Miri sur pool/large/handle ; fuzz direct de `Large` (realloc) ; 2 mutations ; valart hash/set/save/scan, save_barrier.rs,
resident.rs, fin de node.rs non lus ; suite d'intégration complète avec le binaire corrigé (seul `zset` a tourné) ;
MEMORY_ARCH.md non relu section par section.
