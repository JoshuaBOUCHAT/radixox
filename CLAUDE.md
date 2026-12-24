# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

> **À chaque session** : lire [`ARCHITECTURE.md`](ARCHITECTURE.md) (vue d'ensemble point
> par point, invariants, carte des documents), puis le document du sujet touché :
> - **travail à faire en priorité : l'audit du 2026-12-24** (60 défauts, dont des critiques encore dans `main`) →
>   [`AUDIT.md`](AUDIT.md) (défauts, origines, décisions) puis [`audit/COMPTE_RENDU.md`](audit/COMPTE_RENDU.md) (ordre de
>   reprise, correctifs sur les branches `origin/audit` et `origin/audit-*`) ; avant de corriger un bug, vérifier qu'il n'y est pas déjà ;
> - serveur réseau, connexions, Pub/Sub, commandes bloquantes, boucle io_uring →
>   [`RUNTIME_ARCH.md`](RUNTIME_ARCH.md) ;
> - persistance, mutations d'`oxidart/src/lib.rs`, `valart/`,
>   `radixox-lib/src/save_barrier.rs` → [`SAVE_DESIGN.md`](SAVE_DESIGN.md) ;
> - SCAN → [`SCAN_DESIGN.md`](SCAN_DESIGN.md) ; transactions → [`TX_DESIGN.md`](TX_DESIGN.md) ;
>   ZSet → [`ANALYSE_ART_UNIFIE.md`](ANALYSE_ART_UNIFIE.md) §13 ;
> - AOF, réplication, journal des commandes → [`DURABILITY_DESIGN.md`](DURABILITY_DESIGN.md) ;
> - allocation, GC, compactage des slabs, `maxmemory` → [`MEMORY_ARCH.md`](MEMORY_ARCH.md) ;
> - binaire sans `std` ni libc (fait le 2026-10-29, binaire par défaut depuis 0.7.0 ; serveur dans `radixox/src/server.rs`) →
>   [`NOSTD_PLAN.md`](NOSTD_PLAN.md).
> - commandes Redis manquantes (lots 1–3, puis MULTI/EXEC et commandes custom en Rust) →
>   [`COMMANDS_PLAN.md`](COMMANDS_PLAN.md) ;
> - commandes custom en Rust (table statique, `Ctx`, effets dans le flux) →
>   [`CUSTOM_CMDS_DESIGN.md`](CUSTOM_CMDS_DESIGN.md) ;
> - racines réservées d'oxidart, règle « tout octet à vie indéterminée est déplaçable »,
>   Pub/Sub (PSUBSCRIBE, PUBSUB), clients bloqués, ROLE →
>   [`ROOTS_DESIGN.md`](ROOTS_DESIGN.md) ;
> - threads I/O (le métier ne fait plus que du métier : SPSC, pointeurs en vol, mémoire
>   prêtée, Pub/Sub, sommeil ; v1 arrêtée le 2026-12-12, non implémentée, **mise en attente
>   le 2026-12-22** au profit de l'alternative §17 : agrégateurs + commandes `TAG`, à
>   prototyper) →
>   [`NET_THREADS_DESIGN.md`](NET_THREADS_DESIGN.md) ;
> - bitset natif (B-tree de nœuds de 64 o sur slab global, GC, insertion SIMD) →
>   [`BITSET_DESIGN.md`](BITSET_DESIGN.md).

## Projet

RadixOx : base clé-valeur en mémoire qui parle RESP2 (sous-ensemble des commandes Redis),
bâtie sur OxidArt, un radix tree adaptatif. Mono-thread, boucle io_uring maison sans
runtime (noyau ≥ 6.12), Linux uniquement, Rust 2024.

## Workspace

```
oxidart/        arbre des clés : TTL, préfixe / glob / range, descentes entrelacées, save
valart/         radix compacts pour les valeurs Hash et Set
radixox-lib/    SharedByte, parseur RESP (cmd.rs) et encodeur, barrière de save
radixox/        lib no_std : `exec` (commandes, encodage, jobs, BGSAVE), `uring` (cœur sans
                I/O de la boucle + faux noyau), `ring` (anneau io_uring sur rustix),
                `server` (couche io_uring, configuration, signaux) ; binaires `radixox`
                (src/bin/radixox.rs : sans libc par défaut, std si `std` est lié dans le
                build — `cfg(radixox_std)` posé par build.rs d'après radixox-lib) ;
                tests d'intégration
radixox-mem/    memcpy & co. en Rust pour le binaire sans libc
scripts/        bench_big.sh (chiffres du README, 15M clés, ~1 h), readme_bench.sh (petites sections du README), bench_vs_valkey.sh, bench_zipf.sh (accès Zipf, CPU par cœur), stress_save.sh,
                scan_vs_valkey.py (SSCAN/HSCAN, CPU serveur)
```

`HiSlab` (slab mmap + THP) vit dans `radixox-lib/src/hislab/` (ancien crate `hislab`, intégré
le 2026-10-28 ; `~/rust/hislab` n'est plus utilisé par RadixOx).

## Commandes

```bash
cargo build --release -p radixox          # binaire target/release/radixox : SANS std ni libc par défaut (depuis 0.7.0), statique
cargo build --release -p radixox --features std   # le même en processus std (glibc) ; alias `cargo glibc`
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p radixox --target x86_64-unknown-linux-musl --target-dir target/portable   # binaire statique portable (sans RUSTFLAGS : native, AVX-512 du 7600X → SIGILL ailleurs) ; README « Portable and static builds »
cargo run --release --bin radixox         # écoute 127.0.0.1:6379 (RADIXOX_BIND / RADIXOX_PORT)

cargo nextest run --workspace --features oxidart/regex   # tout, en parallèle (~36 s ; cargo test : plusieurs minutes)
cargo nextest run -p radixox -E 'kind(lib)'              # faux noyau seul (~6 s)
cargo test -p oxidart --features regex    # arbre
cargo test -p radixox-lib                 # parseur, SharedByte, barrière
cargo build -p radixox-lib -p valart -p oxidart --no-default-features --features oxidart/regex   # #![no_std] + alloc : ne doit pas casser
cargo build -p radixox --lib --no-default-features   # lib radixox no_std
cargo nostd                               # = build --release -p radixox (alias) ; le binaire sans libc est le défaut
RADIXOX_TEST_BIN=$PWD/target/release/radixox cargo test -p radixox --test '*'   # intégration contre le binaire sans libc (les tests lient std : sans la variable, ils lancent le binaire glibc de leur build)
cargo test -p radixox                     # intégration : lance le binaire sur un port de test
cargo test -p radixox --features eviction  # + LRU/LFU (tests sous cfg(feature = "eviction"))
```

- Tests en mono-thread obligatoires sous `cargo test` (`RUST_TEST_THREADS=1` dans
  `.cargo/config.toml`) : les slabs sont des statics globaux. `cargo nextest` (installé par
  `cargo install cargo-nextest --locked`, config `.config/nextest.toml`) lance un processus
  par test, donc en parallèle sans rien partager ; doctests à part (`cargo test --doc`).
- **Lancer les tests : `cargo nextest run --workspace --features oxidart/regex`** (pas
  `cargo test`, plusieurs minutes en série).
- Benchs et tests lourds : courts (ordre de grandeur), sous
  `systemd-run --scope -p MemoryMax=…`, profil CPU `performance`. memtier toujours avec
  `--distinct-client-seed --randomize`. Méthode : RUNTIME_ARCH §12.1.
- Configuration (`RADIXOX_*`) : tableau dans le README, section *Configuration*.

### Écrire un test

- Chaque test doit passer **seul, dans son propre processus** (nextest), et aussi avec
  les autres tests du fichier dans un même processus (`cargo test`) : pas de dépendance à
  l'ordre, pas d'état laissé pour le test suivant.
- **Test d'intégration** (`radixox/tests/*.rs`) : **jamais de port fixe**.
  - Serveur partagé par fichier :
    ```rust
    static PORT: LazyLock<u16> = LazyLock::new(common::free_port);
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| common::start_server(*PORT));
    let mut c = common::conn(*PORT);
    ```
  - Serveur propre au test : `let port = common::free_port();` ; un second serveur =
    un second `free_port()` (jamais `port + 1`).
  - Lancer un serveur à la main (`Command::new(common::server_bin())`, env, AOF…) :
    toujours `.spawn_tied()` (`use common::SpawnTied`), jamais `.spawn()` : le serveur
    meurt avec le test et une relance sur le même port attend qu'il soit libre.
  - Dossiers temporaires : nom du test + `std::process::id()`.

## Profils cargo

`release` : LTO fat, `codegen-units = 1`, **`panic = "abort"`** (un panic arrête le
serveur : aucune donnée client ne doit pouvoir en provoquer un), symboles retirés.
`profiling` : release + symboles (pour `perf`).
