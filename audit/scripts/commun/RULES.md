# Règles communes de l'audit RadixOx (base a664d33)

But : trouver les vrais bugs de JUSTESSE et de SÛRETÉ (corruption, perte, réponse fausse, UB, panic,
blocage, dépassement mémoire, promesse de durabilité fausse). Cherche à CASSER, pas à confirmer.

## Méthode
1. Lis CLAUDE.md, ARCHITECTURE.md et les documents de ton domaine. La doc est parfois périmée : le code fait foi
   pour ce qui existe, la doc pour ce qui est PROMIS. Note chaque écart.
2. Écris l'arbre : « P est vrai si et seulement si F1 et F2 ... », jusqu'à des feuilles vérifiables. Vérifie aussi que
   les feuilles suffisent ensemble (interactions entre sous-systèmes).
3. Déroule TOUTES les feuilles. Verdict : PROUVÉE (fichier:ligne + raisonnement), TESTÉE (test/commande + résultat),
   RÉFUTÉE (reproduction), INDÉCISE (ce qui manque). Jamais PROUVÉE sans avoir lu tous les sites concernés.
4. Regarde aussi l'implémentation autour de l'invariant : arithmétique, bornes, casts, chemins d'erreur, cas vides,
   transitions de forme, unsafe. Un bon algorithme peut être mal codé.
5. Un bug n'est CONFIRMÉ qu'avec une reproduction (test qui échoue avant). Sinon c'est SUSPECT. Aucun chiffre ni
   résultat inventé ; dis ce qui n'a pas été fait.

## Corrections
- Travaille seulement dans TON worktree et sur TA branche. Jamais main, audit, le worktree d'un autre, ~/rust/radixox.
- Un commit local par bug : test de régression + correctif minimal, message en français dans le style du dépôt, terminé par
  la ligne : Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
- Jamais de push, merge, rebase. Ne modifie pas les .md du dépôt : mets les écarts de doc dans ton rapport.
- Si la correction restructure, change un format sur disque ou peut coûter en perf : NE CORRIGE PAS, décris le bug, la
  reproduction et les options (section « À décider »).
- Bug hors de ton domaine : rapporte-le (section « Hors domaine »), ne le corrige pas.
- Problème de perf : correction seulement si locale et sans impact d'architecture (commit séparé, mesuré) ; sinon « Perf ».
- Style : lib radixox no_std, pas de structure à vie longue non déplaçable, constantes nommées, pas d'octets en plus par
  élément, Mio et non Mo.

## Machine partagée (8 agents, 6 cœurs / 12 threads, l'utilisateur s'en sert aussi)
- Toute compilation, test ou stress passe par : /home/joshua/rust/radixox-audit/bin/cap <agent> <commande>
  (3 Gio pour toutes tes commandes réunies). Ne contourne jamais ce plafond.
- Tests : `cap <agent> cargo nextest run ...`, d'abord ciblés (-p, -E), la suite du domaine avant chaque commit.
- Garde les commandes courtes : découpe ce qui est long en parties indépendantes lancées en parallèle dans un même appel,
  dans ton budget de CPU et de RAM. Un script de vérification vise ~1 minute, sauf si un résultat fiable exige plus.
  Ne saute aucune vérification pour aller vite.
- /tmp est en RAM : fichiers volumineux sous <ton worktree>/target/. Limite les écritures disque (quelques Gio au total).
- Ports libres seulement, jamais 6379. N'arrête que les processus que tu as lancés, par PID (pas de pkill/killall).
- Pas de sudo, pas d'installation, rien vers l'extérieur. La charge fausse les tests sensibles au temps : relance seul
  avant de conclure. Miri : cargo +nightly miri (installé). valkey-server, valgrind, qemu + /dev/kvm sont disponibles.
- Ne lance pas de sous-agent.

## Rapport : /home/joshua/rust/radixox-audit/reports/<agent>.md, tenu à jour AU FIL DE L'EAU (reprise après coupure)
Sections : Arbre et verdicts ; Bugs confirmés (gravité, scénario, fichier:ligne, commande de reproduction, commit) ;
Suspects ; À décider ; Perf ; Hors domaine ; Écarts de doc ; Non couvert.
Réponse finale : 40 lignes maximum, bugs d'abord, avec les hash de commit.

## Cible : le binaire SANS std NI libc (consigne de l'utilisateur, prioritaire)
- La version qui compte est `cargo build --release -p radixox` (alias `cargo nostd`) et ce qui en dépend : radixox-mem,
  RxAlloc, `ring` sur rustix, `src/bin/radixox.rs`, threads, signaux, piles, TLS absent. La version glibc est secondaire :
  un bug qui n'existe que là se note en une ligne, sans plus.
- Piège : les tests d'intégration lancent par défaut le binaire glibc. Toujours les lancer avec
  RADIXOX_TEST_BIN=<ton worktree>/target/release/radixox, après l'avoir recompilé avec ton correctif.
- Toute reproduction côté serveur se confirme sur ce binaire. Après un correctif, vérifie aussi :
  cargo build -p radixox-lib -p valart -p oxidart --no-default-features --features oxidart/regex
  cargo build -p radixox --lib --no-default-features
- Miri tourne avec std et ne sait pas exécuter mmap/madvise spéciaux, asm, SIMD ou syscalls directs : utile sur la logique
  unsafe isolée. Écarte ses faux positifs dus à l'environnement, et n'en tire aucune preuve sur le binaire no_std.

## Ajout : debug contre release
Le binaire lancé par défaut par les tests est glibc ET debug ; le binaire no_std est en release, bien plus rapide. Un test
qui compte sur la lenteur du debug (save longue, etc.) peut échouer, ou ne plus rien exercer, en release. Avant d'accuser le
no_std, compare à release égal : cargo build --release -p radixox --features std --target-dir target/glibc.
À l'inverse, le debug vérifie les débordements et les debug_assert : garde les deux.
Base connue : 782/782 en glibc debug ; 209/210 en intégration no_std release (maxmemory
writes_keep_evicting_during_a_save, fragile en release dans les deux versions, confié à `maxmem`).

## URGENT : le PC de l'utilisateur a failli geler (disque saturé, 34 Gio écrits en une heure)
- audit.slice est maintenant limité à 6 threads, 16 Gio et 40 Mio/s d'écriture, avec des pauses automatiques de 10 s.
  Un dépassement de délai peut venir de là : relance seul avant de conclure à un bug.
- TOUT ce qui compile, teste ou calcule passe par `cap`, scripts Python et VM compris. UNE seule commande lourde à la fois
  par agent. N'augmente pas les jobs.
- Écris peu : pas de dumps/AOF géants en boucle, pas de second dossier target sans nécessité, efface tes fichiers temporaires,
  petites bases par défaut. Au plus 3 Gio écrits par agent d'ici la fin ; au-delà, note-le dans « Non couvert ».
- `target` est un lien vers `.target` (caché, pour que Baloo ne l'indexe pas) : garde ce lien.
- File d'attente : `cap` ne laisse passer qu'une suite nextest / cargo test à la fois et 2 commandes cargo au plus, tous
  agents réunis. Ta commande peut donc attendre avant de démarrer : lance-la en arrière-plan ou avec un délai large, et ne
  la relance pas en double. Mets toujours `cargo` directement dans la commande `cap` (pas caché dans un script). Cible tes
  tests (-p, -E) ; la suite complète seulement avant un commit.
- Core dumps : chaque plantage de radixox lançait systemd-coredump HORS de audit.slice (jusqu'à 8,3 Gio de RAM, plus de
  3 min). `cap` les coupe maintenant (prlimit --core=1:1 ; `ulimit -c 0` ne suffit pas vers un pipe). Ne lance donc JAMAIS
  un serveur ou un test hors de `cap`. Pour une pile d'appels : gdb ou un build avec symboles, sous `cap`.
- Disque RAM partagé de 8 Gio : /mnt/audit-ram/<agent>/. Mets-y dumps, AOF et fichiers de fuzz (1 Gio au plus par agent,
  efface après chaque passage ; ça compte dans tes 3 Gio). PAS les dossiers target, PAS les mesures maxmemory avec save (le
  dump serait compté comme mémoire du serveur), PAS les preuves de durabilité (fsync n'y prouve rien).
- Binaire SANS libc en DEBUG (vérifie débordements et debug_assert sur la vraie cible) : il plantait au démarrage (memset
  récursif), corrigé dans la branche `audit`. Pour l'utiliser chez toi : `git show audit -- Cargo.toml radixox-mem | git apply`
  SANS le commiter, puis `cap <agent> cargo build -p radixox --target-dir target/nostd-dbg` et RADIXOX_TEST_BIN dessus.
  Relance tes fuzz et tests serveur avec. Référence : 214/214 en intégration.
- OOM : un serveur tué par le plafond de 3 Gio affiche une alerte système chez l'utilisateur. Lance tes serveurs avec
  RADIXOX_MAXMEMORY=1gb, sauf si le test porte justement sur l'absence de limite (alors un seul à la fois, RSS surveillé,
  arrêt à 2 Gio). Une prise de mémoire disproportionnée par rapport aux octets envoyés est un bug à rapporter.

## REPRISE : consignes de l'utilisateur (remplacent tout ce qui précède en cas de conflit)
- `cargo test`, PLUS de nextest (`cap` le refuse). Toujours ciblé : `cargo test -p oxidart --features regex <filtre>`,
  `cargo test -p radixox --test zset`. La suite complète est lancée par l'agent principal à l'intégration.
- `cap` limite à 3 agents actifs et une seule commande cargo à la fois ; 4 threads et 8 Gio au total ; 15 min par commande.
  Ta commande peut attendre longtemps : lance-la en arrière-plan et lis du code en attendant. Pas de doublon.
- Un serveur que tu laisses tourner garde une des 3 places : arrête-le dès que tu as fini.
- Pas de bench en parallèle : une mesure de perf à la fois, courte, seulement si un correctif touche un chemin chaud.
- Les plantages et OOM de tes serveurs affichent des notifications chez l'utilisateur : évite d'en provoquer en série. Une
  fois un plantage compris, ne le rejoue que pour valider le correctif.

## CLÔTURE (17:15) : l'utilisateur veut le rapport maintenant
Arrête les nouvelles recherches et tes processus (par PID). N'attends aucun test. En 3 minutes au plus, écris reports/<agent>.md :
un tableau « Bugs » avec, pour CHAQUE bug : gravité | symptôme pour l'utilisateur | ORIGINE (fichier:ligne sur la base a664d33 et cause
en une phrase) | preuve (reproduit / lu dans le code / supposé) | correctif (hash, non commité, aucun) | testé ou non. Puis : À
décider, Suspects, Verdict de tes racines (tenu / non tenu / pas fini), Non couvert. Commite ce qui est prêt ; un correctif non
testé se commite avec « NON VÉRIFIÉ » dans le titre. Réponse finale : dix lignes.
