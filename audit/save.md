# Audit `save` (branche audit-save, base a664d33) : arrêté à la clôture, revue NON terminée

## Bugs
| # | Gravité | Symptôme | Origine (sur a664d33) | Preuve | Correctif | Testé |
|---|---|---|---|---|---|---|
| 1 | CRITIQUE | Le serveur ne redémarre plus sur un dump valide (« List à trous chargée ») : List avec TTL modifiée pendant le BGSAVE, expirée au redémarrage | oxidart/src/load.rs:904 et 982 (panic en 1037) : les trous d'un enregistrement expiré sauté ne sont pas effacés, ils passent à la clé suivante | Reproduit en unitaire ET sur le binaire no_std release d'origine | cd0ccc9 | Oui, unitaire + serveur (2a1b45f) |
| 2 | CRITIQUE | Dump valide REFUSÉ au démarrage : Hash ou Set avec TTL modifié pendant le BGSAVE puis expiré au redémarrage (cas des sessions) | oxidart/src/load.rs:1187 `skip_terms` : le condensé prend le cardinal partiel de la tête, sans les morceaux venus des correctifs | Reproduit en unitaire. Sur le serveur d'origine, le bug 1 a masqué celui-ci : pas isolé | 21a8dda | Oui, unitaire ; le test serveur 2a1b45f (Hash, Set, List) passe après correctifs |
| 3 | GRAVE, silencieux | Le dump contient des bits écrits APRÈS T0 ; crc et condensé justes | oxidart/src/bitset/save.rs:39 (`walking: Option`) : une seule position pour deux sérialiseurs simultanés (parcours, pile des grosses valeurs) | Reproduit en unitaire ET sur le binaire no_std release d'origine : 8 dumps faux sur 10 (24 bitsets ; SETBIT et DEL dans le même envoi que BGSAVE ; jusqu'à 5 bits en trop par bitset dans les écarts affichés) | 0cc4bf0 | Unitaire seulement ; le même essai serveur sur le binaire corrigé a été coupé par la clôture : À REJOUER |
| 4 | Critique mais rare | Dump refusé au rechargement si l'horloge murale recule pendant la save et qu'un conteneur expiré à T0 est réécrit | oxidart/src/save.rs:281 `bind`, 291 `bind_live` : ils relient un conteneur déjà expiré à T0, d'où des morceaux orphelins | Reproduit en unitaire (horloge simulée) | 41f9fff | Oui, unitaire |
| 5 | Moyenne (fichier abîmé ou hostile) | Panic au chargement (« radix déjà présent », node.rs:1711) ; grosse prise de mémoire pour une longueur aberrante | oxidart/src/load.rs : ordre des clés non vérifié ; load.rs:286 `refill` agrandit la fenêtre d'après une longueur lue, avant la donnée | Reproduit (fuzz ; pic mémoire mesuré) | fa4386b | Oui : 420 000 dumps abîmés, aucun panic |
| 6 | Latent | Flux des correctifs illisible | oxidart/src/save.rs:936 `drain_big`, phase Tail : la pile est écrite avant la fin d'un correctif entamé | Reproduit par le test différentiel de l'arbre ; non atteignable par BgSave d'après ma lecture (`cow_blocked`) | c9b55be | Oui, unitaire |

Repro unitaire : `cargo test -p oxidart --features regex --lib <filtre>` : `expired_list_with_holes`, `expired_containers_with`,
`bitset_walk_paused`, `clock_going_back`, `damaged_dumps`, `absurd_length`, `random_differential`.
Serveur : `RADIXOX_TEST_BIN=... cargo test -p radixox --test bgsave restart_after_sessions`.

## Résultats
- Différentiel de l'arbre, code final sauf 2a1b45f (tests seuls) : 2 373 saves menées au bout, 427 abandons, 2,4 M d'opérations
  pendant les saves, 0 écart.
- Différentiel serveur, binaire no_std release, contre l'état lu avant BGSAVE : 59 saves, 271 590 clés, ~88 000 écritures
  pendant les saves (estimation par lots de 500), 99 Mio de correctifs, 0 écart. Il ne prouve pas les bugs : l'ANCIEN binaire
  passe aussi les 6 graines rejouées. Clés à TTL court exclues ; bitsets comparés par BITCOUNT sur 60 plages.
- `--test bgsave` sur le binaire release : 14/14.
- Compilations no_std (oxidart, valart, radixox-lib, lib radixox) : bonnes sur le code final.
- PAS FINI : suite complète oxidart sur le code final (lancée, arrêtée), tests valart, tests lib `bgsave` et `merge` de radixox.
  À lancer à l'intégration. Coût des correctifs sur les perfs : non mesuré.

## À décider
- `.tmp` vides possibles si un BGSAVE est abandonné pendant la création de ses fichiers (lu, non reproduit).

## Suspects (lus, non reproduits)
- exec/bgsave.rs:642 `write_done` : une écriture qui rend 0 est resoumise sans fin (merge.rs rend EIO).
- exec/merge.rs : `&mut Job` dans le thread pendant que le thread principal lit `job.cancel` (alias théorique).
- exec/merge.rs : pas de repli si O_DIRECT est accepté par fcntl mais refusé à l'écriture.
- Dumps de version < 5 avec clés en double ou désordonnées : le panic du bug 5 y reste possible.
- Conteneurs vides forgés avec un condensé valide : non vérifiés.

## Verdict de la racine « dump terminé = état à T0, rechargement fidèle »
NON TENUE sur a664d33 (bugs 1 à 4). Après correctifs : aucun écart trouvé, mais pas prouvée.
- Barrière sur les mutations : oxidart `node_mut`, `remove_node` (lib.rs:644, 652) ; valart `*_node_mut`, `free_*_node`,
  `*bucket_touch` : sites énumérés et lus. Contournements voulus : parent, indices de racine, GC (mêmes octets), compactage
  (interdit pendant une save).
- Types et formes, UNLINK préfixe, FLUSHDB, RENAME, TTL, abandon puis relance : testés par les différentiels.
- Éviction et GC pendant la save : lus seulement ; mes différentiels serveur tournaient loin de maxmemory.
- Thread de fusion : lu, exercé par les tests serveur, pas d'injection d'erreur.

## Écarts de doc
- ARCHITECTURE.md §2.1, 3, 4 : décrit encore les images COW ; TTL de l'en-tête dit en ms, le code est en secondes.
- SAVE_DESIGN (2026-12-18) : compactage permis pendant une save ; le code l'interdit.
- bgsave.rs, merge.rs : « format v5 », VERSION vaut 9. digest.rs : termes ZSet/List d'avant v7. Commentaires « images » restants.

## Non couvert
zset/btree.rs, overflow.rs, space.rs (lus en partie), autosave.rs, fs_task.rs ; Miri ; binaire no_std en debug ; save sous
maxmemory serré ; erreurs d'écriture injectées.
