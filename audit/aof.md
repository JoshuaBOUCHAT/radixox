# Audit `aof` (branche audit-aof, base a664d33) : clôture

Racine : « rejouer dump + AOF, ou suivre le flux, redonne l'état du maître au même point ; aucun accusé avant le fsync en always ».

## Bugs (origine : lignes de a664d33)
| # | gravité | symptôme | ORIGINE | preuve | correctif | testé |
|---|---|---|---|---|---|---|
| B1 | critique | membre tiré par `SPOP k` (>= 1 Mio, >= 16 Kio sous maxmemory) revit au redémarrage et reste sur le réplica | radixox/src/exec/journal.rs:228 lit le membre dans `out`, or exec/mod.rs:132 n'y met que l'en-tête d'une grande valeur | reproduit, binaire sans libc | 18b92b9 | oui, lib + binaire sans libc |
| B2 | critique | après `SPOP k n` de plus de 1 048 574 membres, le serveur refuse de démarrer | journal.rs:228 : un seul SREM, au-delà de MAX_MULTIBULK_LEN (cmd.rs:629) | reproduit, binaire sans libc | 3d857a8 | oui, lib + binaire sans libc |
| B3 | critique | maxmemory : commandes exécutées deux fois et réponses décalées derrière un Z*STORE qui attend de la place | radixox/src/uring/core/window.rs:657 : la branche AMAC ne regarde pas `aof_stopped` | reproduit, binaire sans libc : 195 séries fausses sur 240 | 6bed2a9 | oui : 0 sur 240, tests/pipeline_order.rs |
| B4 | haute | fsync raté oublié : écritures acceptées après un segment peut-être troué | radixox/src/exec/aof.rs:676 : toute base publiée efface l'erreur | reproduit (test sur l'écrivain) | 9dd074a, doublon de 05d4ac1 (crash) : n'en garder qu'un | oui |
| B5 | haute | réplica promu puis tué aussitôt : redevient réplica avec ses propres blocs, reprise partielle sur un état divergent | radixox/src/uring/core/repl.rs:1036 et aof.rs:681 : rien ne retient les blocs avant le manifeste, échec jamais réessayé | blocs locaux sous l'ancien rôle : reproduit ; reprise divergente ensuite : déduite | 7be0a52 | oui (lib) |
| B6 | moyenne | `WAIT 1` répond 1 alors que le réplica est encore vide | repl.rs:762 : cible en ligne dès le dump envoyé, marque 0 | reproduit (faux réseau) | e6ebd1c | oui (lib) |
| B7 | moyenne, rare | après une frame d'environ 1 Gio, la suite de l'AOF est jetée au redémarrage | journal.rs:301 : MAX_PAYLOAD = taille d'une frame, sans le début du bloc | lu dans le code ; l'échec avant correctif n'a pas été exécuté | 07c941d | oui après correctif (test --ignored, 2 Gio) |
| B8 | haute | réplica du milieu promu : ses cibles, rattachées à l'ancien maître, gardent des données fausses | repl.rs:1036 : promote change le replid sans le dire aux cibles | état divergent reproduit (reports/aof-b8-test.rs) ; reprise partielle comme cause : lue, pas relevée dans INFO | aucun, à décider | - |
| B9 | haute | une rotation ratée une fois puis réussie laisse les écritures en MISCONF (levé seulement par une écriture du flux : réécriture, redémarrage) | aof.rs:658 : seul write_done lève write_err | reproduit (test sur l'écrivain) | 41279b5 | oui |
Fuzz de convergence ajouté : e86f2c8.

## À décider
- B8 : couper les liens des cibles à la promotion (simple, coûte un dump complet), ou commande interne changeant le replid (protocole). Contredit DURABILITY_DESIGN §10.9 (« ses cibles continuent »).
- Un réplica avec maxmemory évince localement (décision MEMORY_ARCH §10.5), sans trace dans son AOF : après promotion ou relance, il ne vaut plus le maître. Lu, non reproduit.
- Zone abîmée au milieu du dernier segment : voir D1 de `crash`.

## Suspects (lus, non reproduits)
- Bloc > 512 Mio impossible en RXBLOCK (limite écrite §10.9) : reconnexions en boucle jusqu'à sa sortie du backlog.
- replid nul après un chargement raté : deux nœuds à replid nul pourraient se croire de la même histoire.
- ZADD de plusieurs membres arrêté par OutOfMemory (zcommand.rs) : effet partiel, réponse d'erreur, donc rien au flux.
- SPOP dont le SREM dépasse 128 Mio (depuis 3d857a8) : plusieurs blocs, donc effet partiel possible si coupure entre eux.

## Verdict
- Chaque écriture journalisée une fois, dans l'ordre : NON TENU avant B1-B3 ; tenu depuis sur tout ce qui a été testé.
- Rejeu et réplica = maître : tenu sur le fuzz, sauf B8 et éviction sur réplica.
- Expirée = absente (DET2) : tenu, 4000 graines x 600 commandes.
- always : ordre write, fsync, réponse lu et couvert par les tests existants ; pas de preuve nouvelle ici.
- Preuves : suite lib 115/115 à e6ebd1c ; fuzz en processus 700 graines (comparaison finale seulement) puis 12 avec comparaison en chemin ; il voit B1 quand on le réintroduit. Binaire sans libc (aof/target/w/fuzz.py), graines 2 à 10 : aucun écart, jusqu'à 812 940 évictions, réplica tué jusqu'à 4 fois. Ce binaire date d'avant B4, B9, B5, B6, B7.

## Non couvert
Suite lib complète et builds no_std sur les deux derniers commits ; build `--lib --no-default-features` : résultat non vu ; intégration complète sur le binaire sans libc avec les derniers correctifs ; 400 graines avec comparaison en chemin (jamais lancées) ; maxmemory avec éviction sur réplica ; coût en débit du test ajouté par B3 (non mesuré) ; test permanent always + bloquantes + pannes.

## Écarts de doc (DURABILITY_DESIGN)
§11 : RADIXOX_AOF_MAX_PENDING_MB défaut 64, §7.6 dit 4 ; RADIXOX_MIN_REPLICAS_TO_WRITE listé mais absent ; §8.4 et §8.4bis se contredisent sur SAVE ; « 600 / 3000 graines vertes » portaient sur un générateur sans listes, bitsets, bloquantes ni RENAME.
