# RadixOx

**An in-memory key-value store that speaks the Redis protocol, with its keys kept in
order.** Rust, an adaptive radix tree instead of a hash table, a hand-written io_uring
loop, one thread per dataset, and a single static binary **without any libc**.

Because the keys are sorted, prefix and range queries are cheap: `SCAN MATCH user:*` only
walks the `user:` subtree, `KRANGE` returns the next N keys of a prefix, and
`UNLINK user:*` drops a whole namespace in one command. `redis-cli` and the usual Redis
client libraries work for the [supported commands](#commands).

**No libc, one file.** `radixox` is built `#![no_std]` by default: its own
`_start`, system calls straight to the kernel (`rustix`), its own io_uring ring, its own
allocator and `memcpy`. No glibc, no musl, no shared library: a 2.9 MB static file you copy
to any Linux ≥ 6.12 x86-64 machine and run, even under `env -i`; `cargo install radixox`
builds it too. It costs nothing (same throughput as the glibc build, 1 MB less private
memory) and passes the whole test suite. [Download it](https://github.com/JoshuaBOUCHAT/radixox/releases/tag/v0.7.1)
or [build it](#portable-and-static-builds).

## At a glance

Against Valkey 9.2.1 on the same cores, with **15 million keys (7.9–9.3 GiB), 250 times the
CPU's cache**, so nearly every access goes to DRAM as in production. Values of 64 to
1,024 bytes, `GET`:`SET` 9:1, loopback, 2026-12-14 (several cores, snapshots and restart:
2026-12-21; [setup and details](#benchmarks)):

| | RadixOx | Valkey 9.2.1 |
|---|---|---|
| Memory for 15M keys | **7.9 GiB** (567 B/key) | 9.3 GiB (665 B/key) |
| 1 core, no pipeline | **262 k ops/s**, p99 0.29 ms | 178 k ops/s, p99 0.67 ms |
| 1 core, pipeline 16 | **1.43 M ops/s**, p99 0.89 ms | 1.07 M ops/s, p99 1.52 ms |
| 3 cores, no pipeline | **576 k ops/s**, p99 0.15 ms | 423 k ops/s, p99 0.19 ms |
| 3 cores, pipeline 16 (another RadixOx setting) | **2.82 M ops/s**, p99 0.58 ms | 2.50 M ops/s, p99 0.50 ms |
| `BGSAVE` under load: duration / extra memory | **35 s** / +0.4 % | 51 s / +31 % (fork, default); 54 s / ~0 (forkless, opt-in) |
| Restart from the dump | **17.3 s** (read from disk) | 21.3 s (read from the page cache) |
| Memory after deleting 63 % of the keys | **3.2 GiB** (−60 %) | 8.9 GiB (−4 %) |
| `SCAN MATCH user:1234*` (11,111 matches) | **4 ms** | 1,970 ms |
| 3M user profiles (hashes of 5 fields): memory / ops/s, pipeline 16 | **0.54 GiB** / **2.05 M** | 0.64 GiB / 1.17 M |
| Leaderboard ZSet of 10M members: memory / ops/s | 0.55 GiB / **236 k** | 0.55 GiB / 178 k |
| 15M UUID keys (worst case of a radix tree): memory / ops/s | 1.85 GiB / **282 k** | **1.74 GiB** / 203 k |

Higher throughput in every test here, and a lower p99 in nearly all of them. Less memory
for plain keys and values and for small hashes, and memory given back after deletions.
**More memory than Valkey for random keys (+6 %) and for sorted sets with long members.** Every weak point is listed in
[Where Valkey is better](#where-valkey-is-better). AOF, `maxmemory`, eviction, replication
and blocking commands are in [Smaller measurements](#smaller-measurements).

## Status

Ready for caches, session stores and prefix or pagination indexes. **Not yet for primary
data that must survive anything**:

- no `MULTI`/`EXEC`, no Lua, no cluster, no TLS, no ACLs (one password), RESP2 only;
- replication is asynchronous, the failover is manual;
- Linux only; io_uring needs 6.12, otherwise epoll (see [Deployment](#deployment)).

## Quick start

Static binary, nothing to build or install (Linux ≥ 6.12, x86-64 with AVX2):

```bash
curl -L https://github.com/JoshuaBOUCHAT/radixox/releases/download/v0.7.1/radixox-0.7.1-x86_64-linux-v3.tar.gz | tar xz
./radixox-0.7.1-x86_64-linux-v3/radixox          # 127.0.0.1:6379
```

From source:

```bash
git clone https://github.com/JoshuaBOUCHAT/radixox && cd radixox
cargo build --release -p radixox                 # target/release/radixox, static, no libc
./target/release/radixox                         # 127.0.0.1:6379
# or: cargo install radixox                      # the same binary, from crates.io
# glibc build: cargo build --release -p radixox --features std

redis-cli SET user:10:msg:1 hello
redis-cli SET user:10:msg:2 world
redis-cli KRANGE user:10:msg: "" 10              # both, in order
redis-cli UNLINK 'user:10:*'                     # the whole namespace
```

- `--features eviction` adds the LRU and LFU policies (one extra write per read, so the
  default build leaves them out).
- The default build is tuned for the build machine (`target-cpu=native` in
  `.cargo/config.toml`): copy it only to machines with the same CPU features.

### Portable and static builds

`target-cpu=native` lets the compiler use everything the build machine has (AVX-512 on a
Zen 4), and the binary then dies with `SIGILL` on a CPU without it. For a binary you ship
elsewhere, set the CPU level explicitly (`RUSTFLAGS` replaces the setting of
`.cargo/config.toml`):

```bash
# without any libc (the default: no glibc, no musl; static, non-PIE, ~2.9 MB),
# any x86-64 with AVX2 (Intel Haswell 2013+, AMD Zen 1+, current cloud VMs)
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p radixox --target-dir target/portable
# → target/portable/release/radixox

# from crates.io: outside this repository `.cargo/config.toml` does not apply, so name
# the CPU level (without it, plain x86-64: the SIMD paths fall back to scalar code)
RUSTFLAGS="-C target-cpu=native" cargo install radixox

# glibc (dynamic), same CPU level
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p radixox --features std --target-dir target/portable

# static with musl (static-pie, ~3.4 MB), same CPU level
rustup target add x86_64-unknown-linux-musl
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p radixox --features std \
  --target x86_64-unknown-linux-musl --target-dir target/portable
# → target/portable/x86_64-unknown-linux-musl/release/radixox
```

The default `radixox` binary is built `#![no_std]`: its own `_start`, system calls
through `rustix`, its own `io_uring` ring, `memcpy` & co. in Rust (`radixox-mem`), zstd
linked as C on RadixOx's allocator. It passes the whole integration suite
(`RADIXOX_TEST_BIN=…/radixox cargo test -p radixox`; the tests themselves are `std`
programs, and in their build the binary is the glibc one). Against the glibc build
(`--features std`), the differences: replication
targets must be IP addresses or `localhost` (no DNS resolver), a second SIGINT / SIGTERM
during the shutdown save kills the process by the signal's default action (instead of
`_exit(130)`), and the binary is not position independent (no ASLR of the executable).

`x86-64-v2` (SSE4.2) or plain `x86-64` also build, for older machines; the SIMD paths then
fall back to scalar code. The static binary still uses RadixOx's own allocator (it
replaces musl's `malloc`), runs under `env -i`, and needs Linux ≥ 6.12 like the others.

Cost, measured on one core (Ryzen 7600X, 1M keys, `GET`:`SET` 4:1, throughput counted by
the server, 3 alternated runs, 2026-10-29):

| Build | No pipeline | Pipeline 32 |
|---|---|---|
| `native`, glibc | 277 k ops/s | 3.10 M ops/s |
| `x86-64-v3`, glibc | 279 k ops/s | **3.17 M ops/s** |
| `x86-64-v3`, musl static | 278 k ops/s | 2.74 M ops/s (−13 %) |
| `x86-64-v3`, no libc (default since 0.7.0) | 286 k ops/s | 3.20 M ops/s |

- `x86-64-v3` costs nothing here: the AVX-512 paths do not pay on these workloads.
- musl costs 13 % under pipelining and nothing without: pipelining is where the server's
  own CPU work dominates, while without it the network round trip hides the difference.
  The likely cause is musl's slower `memcpy` / `memcmp` (the allocator is ours in both
  builds); not profiled yet.
- Without any libc, nothing is lost (against `x86-64-v3` glibc measured the same day:
  282 k / 3.25 M, within noise).
- Memory of an idle server (2026-12-14, `x86-64-v3` builds): 4.1 MB resident without
  libc, 7.3 MB with glibc. Most of that gap is glibc's code, shared with every other
  process of the machine; the private memory, which nothing shares, is 4.1 MB against
  5.1 MB. Binary files: 2.9 MB without libc, 3.3 MB glibc (dynamic), 3.4 MB musl.

## What Redis doesn't have

- **`KRANGE prefix from count` / `KREVRANGE`**: the next `count` keys under `prefix` after
  the key `from` (exclusive, `""` = from the start), with their values. Pagination of feeds,
  logs or threads with no sorted set to maintain and no server-side state.
- **Prefix-pruned `SCAN` and `KEYS`**: only the subtree of the pattern's literal prefix is
  walked (`user:*:email` → `user:`).
- **A strict `SCAN`**: no duplicates, an exact `COUNT` (1,000 by default), and every key
  present during the whole scan is returned exactly once, even while the data changes.
- **`UNLINK prefix*`**: the keys disappear at once, and the memory is freed in the
  background.
- **Snapshots without `fork` or copy, by default**: a node about to be written is saved
  first, so the save needs no second process and no copy of the data (+0.4 % of memory at
  the peak for 8 GiB; Valkey 9.2 has an opt-in forkless save, compared in
  [Snapshots and restart](#snapshots-and-restart)).
- **A strict `maxmemory`**: the limit covers the whole process (network buffers, AOF,
  replication backlog, allocator, and the kernel's socket buffers, reserved at their worst
  case), and an `-OOM` comes before the memory is used, not after. Under `maxmemory`, each
  connection producing replies reserves its share of the output budget first, a client that
  stops reading is closed when others wait, and a reply that does not fit is refused
  before anything is sent. A Pub/Sub
  subscriber is closed once it holds a sixteenth of the output budget. AOF and snapshot
  files are written with `O_DIRECT` (with or without `maxmemory`) and read without keeping their page cache, which the
  cgroup would count; free memory still resident is returned to the kernel before the
  limit is reached. Writes are admitted against every byte the process holds (free but
  resident memory counts as used, freed 64 KiB blocks are returned on demand), and a write
  whose room the compacting GC is about to free waits for it (up to 200 ms) instead of
  failing.
- **Binary-safe ordered keys**, compared like `memcmp`.
- **A real bitset type**: `SETBIT` / `GETBIT` / `BITCOUNT` / `BITPOS` with Redis's bit
  numbering and answers, but on a type of its own (`TYPE` says `bitset`, `GET` is a
  `WRONGTYPE`). A sparse bitset is a B+tree of its set offsets, a dense one a plain bit
  array, and it switches between the two in slices, both forms live meanwhile, so a
  `SETBIT key 4294967295 1` costs a few bytes instead of 512 MB. Its length is derived
  from its content (`SETBIT k 100 0` does not grow it, clearing the last bit deletes the
  key).

## Benchmarks

Ryzen 5 7600X (6 cores, 12 threads, 32 MB of L3), 30 GB of RAM, Linux 7.3, power profile
`performance`, loopback. RadixOx at `cd939e8`, Valkey 9.2.1 (distribution package, its
defaults; `--save ""`; CachyOS build for `x86-64-v4`). **One server at a time**, on CPU 0. Valkey's background threads and
its `BGSAVE` child run on CPU 1, a core of their own. memtier 2.5.1 on 6 other CPUs, 60
connections, `--distinct-client-seed --randomize`, 10 s per point, one run per point.
Throughput is also counted by the server (`total_commands_processed`), and the two agree.
Memory is the server's cgroup `anon`: the process and its forked child, without the page
cache. Reproduce with `DIR=<directory on disk> scripts/bench_big.sh` (about an hour).

### A dataset larger than the caches

15M keys `user:N`, random values of 64 to 1,024 bytes (544 on average), 7.9 to 9.3 GiB
in memory: nearly every access misses the 32 MB L3. `GET`:`SET` 9:1, uniform access (every
key equally likely) or Zipf 0.99 (a hot set, as in a cache).

| | ops/s | p50 | p99 | p99.9 | p99.99 |
|---|---|---|---|---|---|
| **Uniform** | | | | | |
| RadixOx, no pipeline | **262,209** | **0.24 ms** | **0.29 ms** | **0.34 ms** | **0.45 ms** |
| Valkey, no pipeline | 178,423 | 0.34 ms | 0.67 ms | 1.42 ms | 1.56 ms |
| RadixOx, pipeline 16 | **1,433,437** | **0.77 ms** | **0.89 ms** | **1.12 ms** | **1.63 ms** |
| Valkey, pipeline 16 | 1,069,316 | 0.78 ms | 1.52 ms | 1.63 ms | 2.04 ms |
| RadixOx, pipeline 64 | **2,113,935** | **1.82 ms** | **2.75 ms** | **3.26 ms** | **3.84 ms** |
| Valkey, pipeline 64 | 1,546,704 | 2.75 ms | 3.65 ms | 4.19 ms | 5.38 ms |
| **Zipf 0.99** | | | | | |
| RadixOx, no pipeline | **266,738** | **0.23 ms** | **0.32 ms** | **0.38 ms** | **0.47 ms** |
| Valkey, no pipeline | 200,702 | 0.30 ms | 0.58 ms | 0.59 ms | 0.62 ms |
| RadixOx, pipeline 16 | **1,508,626** | **0.70 ms** | **0.86 ms** | **1.06 ms** | **1.50 ms** |
| Valkey, pipeline 16 | 1,149,217 | 0.74 ms | 1.43 ms | 1.50 ms | 1.59 ms |
| RadixOx, pipeline 64 | **2,377,287** | **1.66 ms** | **2.37 ms** | **2.56 ms** | **3.10 ms** |
| Valkey, pipeline 64 | 1,707,106 | 2.45 ms | 3.36 ms | 3.63 ms | 4.06 ms |

- **On one core: +47 % without pipelining (+33 % with Zipf access), +31 to 39 % with it.** Inside a window of up to
  64 pipelined commands, the tree descents of all keys advance level by level with
  prefetches, so their DRAM misses overlap instead of following each other.
- Loading the 15M keys (pipeline 64, 16 connections) takes 6.0 s against 14.0 s.
- RadixOx's p99.9 stays near its p99. Valkey's no-pipeline p99.9 is twice its p99 on
  uniform access.

### More cores

Same dataset. RadixOx keeps a single data thread. Its extra cores go to the kernel:
the SQPOLL thread that submits its I/O (`RADIXOX_SQPOLL_CPU`), or io-wq workers that run
its sends (`RADIXOX_SEND_ASYNC=1 RADIXOX_IOWQ_CPUS=…`). Valkey uses `io-threads`. Uniform
access, `GET`:`SET` 9:1. Measured on 2026-12-21 at `fbaf37e`, both servers the same day.

| | no pipeline | p99 | pipeline 16 | p99 | pipeline 64 | p99 |
|---|---|---|---|---|---|---|
| RadixOx, 2 cores (SQPOLL) | **286,319** | **0.27 ms** | **2,289,430** | **0.56 ms** | **3,016,485** | 1.94 ms |
| Valkey, 2 cores (`io-threads 2`) | 228,893 | 0.33 ms | 1,628,437 | 0.77 ms | 2,724,849 | **1.85 ms** |
| RadixOx, 3 cores (sends on io-wq) | **575,830** | **0.15 ms** | 1,800,420 | 0.69 ms | 2,634,400 | 1.89 ms |
| RadixOx, 3 cores (SQPOLL + sends on io-wq) | 294,113 | 0.28 ms | **2,823,718** | 0.58 ms | **2,954,498** | 1.97 ms |
| Valkey, 3 cores (`io-threads 3`) | 422,707 | 0.19 ms | 2,500,178 | **0.50 ms** | 2,718,086 | **1.77 ms** |

- Without pipelining, 3 cores give **576 k ops/s, +36 %** over Valkey: the sends leave the
  data thread.
- Pipelined, RadixOx is ahead by 9 to 41 %, but its single data thread is the ceiling
  (~3 M ops/s). Valkey's I/O threads scale and its p99 is lower at pipeline 64, and at
  pipeline 16 on 3 cores.
- The best RadixOx setting depends on the load: sends on io-wq without pipelining, SQPOLL
  with it. One setting does not win both.

### Memory over time

The same 15M keys, measured while the server runs:

| | RadixOx | Valkey |
|---|---|---|
| Loaded | **7.9 GiB** | 9.3 GiB |
| After 2 min of `SET` with new value sizes, under load | **8.0 GiB** | 9.2 GiB |
| 30 s after the load stops | **8.0 GiB** | 9.2 GiB |
| After deleting 63 % of the keys at random, 30 s later | **3.1 GiB** | 8.9 GiB |

- Each `SET` of another size frees a slot and needs a new one. RadixOx keeps freed slots
  by size class and reuses them whole: a slot taken by a slightly smaller value keeps its
  size and goes back to its class when freed, so slots never shrink under churn and the
  free space does not pile up. Memory grows 1.3 % over 2 min of writes and stays 13 %
  below Valkey while they go on (before this, RadixOx sat at 9.7 GiB, 5 % above Valkey).
- After mass deletions, RadixOx compacts its pages and returns them to the system: 3.1 GiB
  left for 5.5M keys. Valkey keeps its RSS: jemalloc cannot return pages where a few
  values still live. Valkey's `activedefrag` (off by default) could recover part of it; the
  distribution package used here is built without the jemalloc it needs, so it was not
  measured.

### Snapshots and restart

`BGSAVE` of the 15M keys after 5 s of a saturating load (no pipeline, `GET`:`SET` 9:1),
dump on a SATA SSD. RadixOx writes its files from an io_uring worker on CPU 1
(`RADIXOX_FILE_CPUS=1`), the core Valkey's child uses, and without compression
(`RADIXOX_SAVE_ZSTD=0`: memtier's values repeat from key to key, and zstd would shrink them
30 times, which real data would not do). RadixOx's row was measured on 2026-12-21 at
`fbaf37e`, after the throughput runs; Valkey's on 2026-12-14.

| | `BGSAVE` | Dump | ops/s during the save | Memory: before → peak | p99.99 over 90 s around it | Restart |
|---|---|---|---|---|---|---|
| RadixOx | **35 s** | 7.7 GiB | **226,130** (−15 %) | **8.1 → 8.1 GiB** (+0.4 %) | 0.93 ms | **17.3 s** |
| Valkey, fork (default) | 51 s | 7.8 GiB | 167,692 (−6 %) | 9.2 → 12.1 GiB (+31 %) | **0.82 ms** | 21.3 s |
| Valkey, forkless (opt-in) | 54 s | 7.8 GiB | 148,477 (−17 %) | 9.4 → 9.4 GiB (~0) | 2.32 ms | 21.2 s |

- **No fork and no copy.** RadixOx saves from its serving thread, in slices. A write that
  would change a node not saved yet first sends that node to disk (a second file, joined
  to the first at the end), so no old value is kept in memory: +29 MiB at the peak. By
  default, Valkey's child shares the parent's pages until they are written, and every
  write copies a whole 4 KB page. Under this load that is +2.9 GiB at the peak: the
  9.2 GiB Valkey needed 12.1 GiB of RAM to save.
- Valkey 9.2 added an opt-in forkless save (`forkless-infrastructure-enabled yes` at
  startup, then `forkless-policy prefer-forkless`). It costs nothing at save time but
  2 % more memory all the time (9.5 → 9.7 GiB loaded here), and under this load it was the
  slowest variant, with the highest tail.
- The save costs RadixOx's serving thread 15 % of its throughput (against the same run's
  1-core figure, 266,932 ops/s). Valkey's child works on its own core.
- **Restart: the two servers do not read from the same place.** RadixOx writes its dump
  with direct I/O and drops from the page cache what it has read, so its restart reads
  from the disk (8.2 GB at ~490 MB/s here, the SSD's speed). Valkey reads its dump back
  from the page cache, where its save left it. Right after writing 16 GB (the `BGSAVE`
  then a `SAVE`), this SATA SSD read at only ~200 MB/s and RadixOx's restart took 43 s.
  The 17.3 s above is the load time the server reports, measured apart once the disk had
  rested.

### Data types at scale

One core, 60 connections. Each type is loaded into a fresh server, and its memory is
measured once the load has settled.

| Workload | Memory | Load | ops/s, no pipeline | p99 | ops/s, pipeline 16 | p99 |
|---|---|---|---|---|---|---|
| **User profiles**: 3M hashes of 5 fields (8–64 B values); `HGETALL` / `HGET` / `HINCRBY` / `HSET`, 5/3/1/1 | | | | | | |
| RadixOx | **0.54 GiB** (192 B/hash) | **15.0 s** | **267,404** | **0.30 ms** | **2,051,878** | **0.66 ms** |
| Valkey | 0.64 GiB (228 B/hash) | 19.0 s | 194,667 | 0.59 ms | 1,170,532 | 1.37 ms |
| **Leaderboard**: one ZSet of 10M members `player:N`; `ZINCRBY` / `ZREVRANK` / `ZSCORE` / `ZREVRANGE 0 9 WITHSCORES` / `ZRANGEBYSCORE … LIMIT 0 10`, 4/3/1/1/1 | | | | | | |
| RadixOx | 0.55 GiB (59 B/member) | **19.0 s** | **235,648** | **0.33 ms** | **942,381** | **1.49 ms** |
| Valkey | 0.55 GiB (59 B/member) | 26.0 s | 178,307 | 0.65 ms | 639,348 | 2.66 ms |
| **Random keys**: 15M UUID keys of 36 B, 36 B values; `GET`:`SET` 4:1 (`scripts/uuidload`, throughput only) | | | | | | |
| RadixOx | 1.85 GiB (132 B/key) | **6.1 s** | **282 k** (Zipf: 283 k) | | **3.54 M** (pipeline 64; Zipf: 3.79 M) | |
| Valkey | **1.74 GiB** (124 B/key) | 8.8 s | 203 k (Zipf: 220 k) | | 2.33 M (pipeline 64; Zipf: 2.51 M) | |

- **A small hash is one contiguous block**: a byte of hash per field, the lengths, then
  the fields and values. A lookup compares the field hashes eight at a time and checks
  one candidate. Readers answer straight from the block, without copying a value out.
  16 % less memory than Valkey's `listpack`, and +75 % pipelined. Up to 32 fields of at
  most 255 bytes each; beyond that the hash becomes a radix tree, like Valkey's
  `hash-max-listpack-*` limits.
- Ranks and ranges of a sorted set run on a counted B+tree: +35 % without pipelining,
  +54 % with it. Valkey 9.2 also moved its large sorted sets from a skiplist to a B+tree,
  and both take 59 bytes per member here. RadixOx keeps one object per member (score and
  bytes), reached through a 5-byte handle slot, and two structures that hold only the
  handle: a B+tree entry (score and handle, for order and ranks) and an index entry (one
  byte of hash and the handle, for `ZSCORE`).
- Random keys share no prefix, which is the worst case of a radix tree: 6 % more memory
  than Valkey, and the speed advantage stays (+39 % without pipelining, +52 % with it,
  hot keys scattered in the key space).

### Prefix scan

`redis-cli --scan --pattern 'user:1234*' --count 1000` over the 15M keys, 11,111 matches,
wall time including the client: **RadixOx 4 ms, Valkey 1,970 ms**. Valkey scans the whole
keyspace and filters it. RadixOx walks the `user:1234` subtree only, so the gap grows with
the size of the database.

### Where Valkey is better

- **Sorted sets with longer members take more memory**: RadixOx pays each byte of a
  member, Valkey rounds to its allocator's size classes. With 11-byte members both take
  59–62 bytes per member; with 19-byte members, RadixOx 67 and Valkey 62.
- **Random keys** (UUIDs, hashes) take 6 % more memory: a radix tree saves nothing on
  keys without a common prefix.
- **Under a small `maxmemory`** (64 MiB), Valkey holds nearly twice as many keys: RadixOx's
  fixed reserves weigh more there (see [A strict limit at every size](#a-strict-limit-at-every-size)).
- **During a `BGSAVE`**, RadixOx's serving thread loses 15 % of its throughput and its
  p99.99 is 0.93 ms against 0.82 ms. Valkey pays in memory instead, with a child on
  another core.
- **Pipelined loads on several cores**: one data thread is the ceiling (~3 M ops/s here).
  Valkey's I/O threads scale and keep a lower p99 at pipeline 64.
- **`appendfsync always` without pipelining**: Valkey is 47 % faster with a lower tail
  (below).
- No `MULTI`/`EXEC`, Lua, cluster, TLS or ACLs (see [Status](#status)).

### Smaller measurements

The following sections use 1M keys of 100 bytes, same machine and placement
(`DIR=<directory on disk> scripts/readme_bench.sh`, `scripts/evict_scale.sh`). RadixOx's
rows were measured on 2026-12-21 at `fbaf37e`, machine idle. Valkey's are older: Valkey
9.1.2 on 2026-10-29, and Valkey 9.2.1 on 2026-12-17 for [A strict limit at every
size](#a-strict-limit-at-every-size). Compare throughputs across these dates with care:
the same machine moves by a few percent from one day to another.

**Blocking commands.** 60 connections wait in `BRPOP` on one shared queue, and 20 producer
connections `LPUSH` 100-byte items into it as fast as they can (no pipeline). Every item
pushed was consumed by the end (queue empty for both servers).

| | Items handed over per second | `LPUSH` p50 | p99 | p99.9 |
|---|---|---|---|---|
| RadixOx | **135,442** | **0.14 ms** | **0.23 ms** | **0.29 ms** |
| Valkey | 75,549 | 0.23 ms | 0.44 ms | 0.47 ms |

When a client is waiting, RadixOx's `LPUSH` hands it the item directly, and the item is
never stored in the list.

#### Append-only file

`SET` only, 100 bytes, AOF on the SSD. The log's writes and fsyncs run on CPU 1 for both
servers.

| | pipeline 1 | p99.9 | pipeline 16 | p99.99 |
|---|---|---|---|---|
| RadixOx, no AOF | 269,175 | 0.39 ms | 2,242,660 | 0.85 ms |
| RadixOx, `everysec` | **245,755** | **0.57 ms** | **1,346,308** | **159 ms** |
| Valkey, `everysec` | 172,685 | 6.72 ms | 663,070 | 193 ms |
| RadixOx, `always` | 34,853 | 12.1 ms | **307,087** | 129 ms |
| Valkey, `always` | **51,242** | **6.0 ms** | 227,872 | **64 ms** |

- With `everysec`, RadixOx loses 9 % without pipelining and keeps 60 % of its pipelined
  throughput, 2.0× Valkey's.
- With `always`, every reply waits for the fsync that covers it (group commit). Without
  pipelining, **Valkey is ahead (+47 %) and has half the tail**. RadixOx is ahead from
  pipeline 16 on.
- Both have tail spikes of tens to a hundred milliseconds under a pipelined write flood.
  That is the SSD's fsync, not the event loop.

#### `maxmemory`

3M keys of 100 bytes written with pipeline 64 into a server limited to `maxmemory 200mb`:

| | Keys kept | Process RSS once full | Next `SET` |
|---|---|---|---|
| RadixOx, `noeviction` | 1,321,060 | **158 MB** | `OK` (see below) |
| Valkey, `noeviction` | **1,472,451** | 224 MB | `-OOM` |
| RadixOx, `allkeys-lru` | 1,351,931 | **178 MB** | `OK` |
| Valkey, `allkeys-lru` | **1,468,766** | 225 MB | `OK` |

**The two limits do not mean the same thing.** RadixOx's covers the whole process: buffers,
AOF, backlog, allocator and its reserves. It keeps a thirty-second each for input and output
buffers (2 to 64 MB), and checks the cost of a write before running it. With 200 MB set, the
process peaks at 158 to 180 MB. Valkey counts its dataset, and the process ends 12 % above
the figure set. Valkey keeps more keys, and RadixOx stores more keys per MB of RSS (7,600 to
8,400 against 6,500 to 6,600). Under `noeviction`, RadixOx refused the fill with `-OOM` past
1.32M keys; the single `SET` sent once the fill was over still found room.

#### Eviction (LRU / LFU)

A cache under pressure: Zipf 0.99 accesses over 3M keys, 1:4 SET:GET, no pipeline, 6 s of
warm-up and then 8 s of measurement. The limits were chosen so that **both processes end at
the same RSS, 42–43 MB** (RadixOx `maxmemory 64mb`, Valkey `24mb`).

| | GET hit rate | ops/s | p99 | Keys held |
|---|---|---|---|---|
| RadixOx `allkeys-random` | 71.5 % | **273,555** | **0.24 ms** | 187 k |
| RadixOx `allkeys-lru` (CLOCK) | 73.4 % | 270,583 | 0.26 ms | 181 k |
| RadixOx `allkeys-lfu` (Morris counter) | **73.5 %** | 265,969 | 0.27 ms | **232 k** |
| Valkey `allkeys-lru` | 71.9 % | 246,259 | 0.53 ms | 169 k |

- LRU beats random eviction by 2 points.
- At the same footprint, RadixOx holds more keys than Valkey (181 k against 169 k with
  LRU), and its hit rate is 1.5 points higher, with half the p99.
- In this window LFU evicted nothing: its 232 k keys still fitted under the limit, so its
  row does not show its eviction choices. Under a `SET`-only fill at the same limit, it
  evicts as LRU does (8.5M keys in 6 s, against 9.2M).
- `volatile-*` policies and `volatile-ttl` exist as well. The random and TTL policies are in
  every build, LRU and LFU need `--features eviction`.

#### A strict limit at every size

What each server does when its limit is the size of the machine's budget. For each size,
RadixOx runs with `maxmemory` set to that size. Valkey runs with the largest `maxmemory`
whose real peak still fits (the cgroup's `memory.peak`, everything counted), found by trial
and error: what one would have to set in production. Load: a pipelined fill of 1.2 × the
capacity in 100-byte values, then Zipf 0.99 over 4 × the capacity, 1:4 SET:GET, 60 clients
without pipeline, 10 s of warm-up then 8 s of measurement (`scripts/evict_scale.sh`;
RadixOx alone with `RX_ONLY=1`).

| Size | Server, `maxmemory` | Peak | Keys held | GET hits | ops/s | p99 |
|---|---|---|---|---|---|---|
| 64 MiB | RadixOx, 64 MiB | **58 MiB** | 202 k | 75.7 % | **293,133** | **0.32 ms** |
| | Valkey, 54 MiB | 63 MiB | **390 k** | **77.2 %** | 213,446 | 0.54 ms |
| 256 MiB | RadixOx, 256 MiB | **229 MiB** | 1.27 M | 71.8 % | **276,821** | **0.33 ms** |
| | Valkey, 238 MiB | 253 MiB | **1.76 M** | **72.4 %** | 207,226 | 0.54 ms |
| 512 MiB | RadixOx, 512 MiB | **465 MiB** | 2.89 M | **70.2 %** | **279,166** | **0.28 ms** |
| | Valkey, 486 MiB | 509 MiB | **3.60 M** | 70.0 % | 205,734 | 0.56 ms |
| 1 GiB | RadixOx, 1 GiB | **945 MiB** | 6.09 M | **68.0 %** | **280,614** | **0.27 ms** |
| | Valkey, 983 MiB | 1,022 MiB | **7.30 M** | 67.9 % | 208,665 | 0.54 ms |
| 4 GiB | RadixOx, 4 GiB | **3,957 MiB** | 26.3 M | **63.6 %** | **279,126** | **0.28 ms** |
| | Valkey, 3,896 MiB | 4,035 MiB | **28.9 M** | 63.5 % | 204,933 | 0.56 ms |

The same 512 MiB run with 7 slow clients added (they send `GET`s on hot keys non-stop and
read 32 KiB/s each), same settings:

| | Peak | Keys held | GET hits | ops/s | p99 |
|---|---|---|---|---|---|
| RadixOx, 512 MiB | **465 MiB** | **2.89 M** | **68.7 %** | **272,743** | **0.34 ms** |
| Valkey, 486 MiB | 797 MiB | 1.82 M | 67.5 % | 179,628 | 1.13 ms |

- **RadixOx never goes over its limit**, and the limit needs no tuning. Each charge is
  admitted against everything the process holds: not one charge over the cap in these runs.
- **Valkey holds 10 to 39 % more keys from 256 MiB on**, and nearly twice as many at
  64 MiB, but only once its limit has been tuned under the real budget, which it
  overshoots by 9 MiB to 4 % (fragmentation, buffers). The gap narrows with size: the rest
  comes from the I/O budgets and from the tree's nodes on these sparse numeric keys
  (dense keys favour RadixOx, see [A dataset larger than the
  caches](#a-dataset-larger-than-the-caches)).
- The price of the guarantee: RadixOx leaves 3 to 11 % of its limit unused, reserved for
  the worst case (the open clients' kernel buffers full, the compaction reserve, the I/O
  budgets). Under an eviction policy, a client that connects to a full server makes room
  by evicting, instead of having it reserved in advance.
- The hit rate is Valkey's from 512 MiB on (within 0.2 points), 0.6 and 1.5 points lower
  at 256 and 64 MiB, with a p99 40 to 50 % lower.
- **Slow readers**: Valkey's output buffers are unbounded by default and count in its
  `maxmemory`. It ends 56 % above its limit, evicts half of the dataset to make room, and
  its p99 doubles. RadixOx bounds each client's output: nothing changes for the others.
- Weak point: a pipelined fill once the limit is reached waits for the compacting GC to
  free room. At 4 GiB it takes 81 s, against 42 s for Valkey, and ~1,900 of its writes
  were refused with `-OOM` along the way.

#### Replication

Primary on CPU 0, replica on CPU 1, 1M keys, then a load on the primary:

| | Full sync of 1M keys | pipeline 1 | pipeline 32 |
|---|---|---|---|
| RadixOx | **713 ms** | **259,995 ops/s** (−4 %) | **3,047,659 ops/s** (−5 %) |
| Valkey | 2,535 ms | 182,713 ops/s (−5 %) | 1,743,568 ops/s (−19 %) |

The percentages compare with the same server without a replica. After the load, the
content digests (`DEBUG DIGEST`) of the primary and the replica were identical for both
servers. Valkey ran with `repl-diskless-sync-delay 0`, so its 2.5 s does not include its
default 5 s wait.

### Caveats

- Loopback only: the clients' TCP stack runs on the same machine. Two-machine figures are
  still to be done.
- One run per point. Repeated runs move by a few percent, so a few percent between two
  lines is noise.
- memtier's Zipf ranks are key numbers: the hottest keys (`user:1`, `user:2`…) are close
  together in the tree, which helps RadixOx's cache. The UUID runs scatter the hot keys
  and keep the same advantage.
- Valkey is the distribution package, built for this CPU (`x86-64-v4`) with the system's
  jemalloc. Without the jemalloc of Valkey's sources, `activedefrag` cannot be enabled.
- Valkey moves fast: 9.2 (November 2026) brought the B+tree sorted sets and the forkless
  save measured here. Older comparisons in this README are against older versions.

## Commands

149 Redis commands (`COMMAND COUNT` also counts the 7 RadixOx-specific ones: `KRANGE`,
`KREVRANGE`, `REPLICATE` and the internal `RX*` replication commands).

| Category | Commands |
|---|---|
| Strings, counters | `GET` `SET` (`EX` `PX` `NX` `XX`) `SETNX` `SETEX` `PSETEX` `MGET` `MSET` `MSETNX` `GETSET` `GETDEL` `GETEX` `APPEND` `STRLEN` `GETRANGE` `SUBSTR` `SETRANGE` `INCR` `DECR` `INCRBY` `DECRBY` `INCRBYFLOAT` |
| Keys, TTL | `DEL` `UNLINK` (`prefix*`) `EXISTS` `TYPE` `TOUCH` `RENAME` `RENAMENX` `RANDOMKEY` `KEYS` `SCAN` (`MATCH` `COUNT` `TYPE`) `EXPIRE` `PEXPIRE` `EXPIREAT` `PEXPIREAT` (`NX` `XX` `GT` `LT`) `EXPIRETIME` `PEXPIRETIME` `PERSIST` `TTL` `PTTL` |
| Ordered keys | `KRANGE` `KREVRANGE` |
| Hash | `HSET` `HMSET` `HGET` `HMGET` `HGETALL` `HDEL` `HEXISTS` `HLEN` `HKEYS` `HVALS` `HINCRBY` `HINCRBYFLOAT` `HSETNX` `HSTRLEN` `HRANDFIELD` `HSCAN` (`NOVALUES`) |
| Set | `SADD` `SREM` `SISMEMBER` `SMISMEMBER` `SCARD` `SMEMBERS` `SPOP` `SRANDMEMBER` `SMOVE` `SSCAN` |
| Sorted set | `ZADD` (`NX` `XX` `GT` `LT` `CH` `INCR`) `ZINCRBY` `ZREM` `ZSCORE` `ZMSCORE` `ZCARD` `ZCOUNT` `ZLEXCOUNT` `ZRANGE` (`BYSCORE` `BYLEX` `REV` `LIMIT` `WITHSCORES`) `ZREVRANGE` `ZRANGEBYSCORE` `ZREVRANGEBYSCORE` `ZRANGEBYLEX` `ZREVRANGEBYLEX` `ZRANK` `ZREVRANK` `ZPOPMIN` `ZPOPMAX` `ZREMRANGEBYRANK` `ZREMRANGEBYSCORE` `ZREMRANGEBYLEX` `ZRANDMEMBER` `ZSCAN` `ZUNION` `ZINTER` `ZDIFF` `ZUNIONSTORE` `ZINTERSTORE` `ZDIFFSTORE` `ZINTERCARD` `BZPOPMIN` `BZPOPMAX` |
| List | `LPUSH` `RPUSH` `LPUSHX` `RPUSHX` `LPOP` `RPOP` `LLEN` `LRANGE` `LINDEX` `LSET` `LINSERT` `LREM` `LTRIM` `LPOS` `LMOVE` `RPOPLPUSH` `BLPOP` `BRPOP` `BLMOVE` `BRPOPLPUSH` |
| Bitset | `SETBIT` `GETBIT` `BITCOUNT` (`BYTE` `BIT`) `BITPOS` (`BYTE` `BIT`) `BITOP` (`AND` `OR` `XOR` `NOT`) |
| Pub/Sub | `SUBSCRIBE` `UNSUBSCRIBE` `PSUBSCRIBE` `PUNSUBSCRIBE` `PUBLISH` `PUBSUB` (`CHANNELS` `NUMSUB` `NUMPAT`) |
| Persistence | `SAVE` `BGSAVE` (`RESERVE`) `BGREWRITEAOF` `LASTSAVE` |
| Replication | `REPLICATE` `REPLICAOF NO ONE` `WAIT` `DEBUG DIGEST` |
| Server | `PING` `ECHO` `AUTH` `HELLO` `CLIENT` `COMMAND` `CONFIG` (`maxmemory`, policy, save reserve) `INFO` `DBSIZE` `FLUSHDB` `FLUSHALL` `TIME` `SELECT 0` `SHUTDOWN` `QUIT` |

Every command is atomic: it reads or writes everything in one go, or it is refused (`SCAN` and its
family, made of several calls, are the exception). `KEYS` is refused beyond 1 million keys to examine
(about 25 ms): use a longer prefix or `SCAN`. `UNLINK prefix*`, `FLUSHDB` and large deletions take
effect at once; only the freeing of memory runs in slices. Inline commands (telnet, `nc`) work.

Replies match Redis 7 / Valkey, error messages included. Known differences: on a server full
under `maxmemory`, `RENAME` and setting a TTL on a key that has none can answer `-OOM`, because
they take memory (changing a TTL, or one already past, never does); `INCRBYFLOAT` and
`HINCRBYFLOAT` add in exact decimal where Redis uses an 80-bit `long double`, so
`10.6 + -5000` gives `-4989.4` where Redis shows `-4989.39999999999999991`;
`SRANDMEMBER`, `HRANDFIELD` and `ZRANDMEMBER` refuse a negative count below -2²⁴
(`ERR value is out of range`) instead of building a reply that large.

Under `maxmemory`, the memory of a reply is reserved before the command runs. A single reply too large
for it (many keys in one `MGET`, `SRANDMEMBER` with a count in the millions, `LPOP` of a whole long
list…) is refused with `-ERR reply too large under maxmemory`, and nothing is removed: split the
command. The limit is 1 MiB of copied data at 64 MiB and 16 MiB from 1 GiB; values of 512 bytes or more
are sent without a copy and count only against a quarter of `maxmemory`. The same goes
for `HGETALL`, `SMEMBERS`, `LRANGE`, `ZRANGE` and `KEYS`: past the limit, use `HSCAN`, `SSCAN`, `SCAN` or
a shorter range. `SCAN` pages may be shorter than `COUNT`.

## Persistence

- **Snapshots**: `BGSAVE` writes `RADIXOX_DIR/dump.rxd`, compressed with zstd. The file
  ends with a CRC and a content digest, and a dump that does not reload into exactly the
  saved state is refused at startup. Automatic rules use Valkey's syntax and defaults
  (`RADIXOX_SAVE="3600 1 300 100 60 10000"`), with a save on SIGTERM and `-MISCONF` after
  a failed save.
- **AOF** (`RADIXOX_APPENDONLY=yes`): commands are logged in blocks, one per loop turn,
  each with the clock of its turn, so TTLs replay identically. `RADIXOX_APPENDFSYNC` takes
  `everysec` (default; writes wait once the oldest unsynced one is 3 s old), `always` (replies wait for their fsync, group commit), `no`, or
  `continuous` (back-to-back write and fsync cycles, replies don't wait: a few ms lost on a
  power cut instead of a second). The log is rewritten in the background, and a block cut by
  a crash is truncated at load.

## Replication

The primary pushes: `REPLICATE <host> <port> [AUTH <pass>]` on the primary (or
`RADIXOX_REPLICATE=host:port,…`). The replica is an ordinary RadixOx server that becomes
read-only (`-READONLY`) and replays the AOF's blocks byte for byte. After a short
disconnection it resumes from the backlog (`RADIXOX_REPL_BACKLOG_MB`, 64 MB). Otherwise it
gets a full sync from a snapshot cut at an exact point of the stream. A replica can have
its own AOF and can feed further replicas. Under `maxmemory` only the primary evicts, and a
replica with a smaller limit than its primary is refused. `WAIT n timeout` works as in Valkey. Failover is
manual: `REPLICAOF NO ONE` on the chosen replica, then `REPLICATE` from it.
The other replicas then follow it without a full resync, unless they are ahead of it. Each
promotion raises an epoch, kept in `RADIXOX_DIR/repl-epoch`: replicas refuse the old primary if
it comes back.

## Configuration

Environment variables (`CONFIG SET` for `maxmemory`, `maxmemory-policy` and
`save-reserve`):

| Variable | Default | |
|---|---|---|
| `RADIXOX_BIND` / `RADIXOX_PORT` | `127.0.0.1` / `6379` | listening address |
| `RADIXOX_PASSWORD` | unset | `requirepass` |
| `RADIXOX_DIR` | `.` | dumps, `appendonlydir/`, received full syncs |
| `RADIXOX_CPU_PIN` | unset | CPU of the serving thread |
| `RADIXOX_MAXMEMORY` / `_POLICY` | `0` / `noeviction` | limit of the whole process; `allkeys-` / `volatile-` `random` `lru` `lfu`, `volatile-ttl` |
| `RADIXOX_SAVE` | `3600 1 300 100 60 10000` | automatic `BGSAVE` rules, `""` = off |
| `RADIXOX_SAVE_ZSTD` | `3` | dump compression level, `0` = raw |
| `RADIXOX_SAVE_ZSTD_WINDOW` | unset | zstd window of a save (`16mb`, up to `128mb`); unset = sized to memory, 1 MiB at most |
| `RADIXOX_SAVE_PARALLEL` | `auto` | compress a dump while it is being written (`yes`) or afterwards (`no`). `auto`: during, if the process has 2 CPUs or more (container quota included; level 1 with exactly 2) and `maxmemory` is unset or at least 512 MiB. Doubles the memory of a save, 8 MiB at most |
| `RADIXOX_SAVE_MERGE_NICE` | `0` | `nice` of the save's compression thread; a high value keeps clients' throughput but the save may not finish while the CPU stays busy |
| `RADIXOX_SAVE_RESERVE` | `0` | memory kept free under `maxmemory` for a save's copies |
| `RADIXOX_APPENDONLY` / `RADIXOX_APPENDFSYNC` | `no` / `everysec` | AOF |
| `RADIXOX_AOF_LOAD_TRUNCATED` | `yes` | damaged AOF at startup: `yes` accepts a tail the disk never confirmed (power cut) and refuses proven corruption, `no` refuses both, `force` accepts both. Blocks before the damage are kept; the rest is copied to `*.damaged-*` first |
| `RADIXOX_AUTO_AOF_REWRITE_PERCENTAGE` / `_MIN_SIZE` | `100` / `64mb` | log rewrite trigger |
| `RADIXOX_REPLICATE` / `RADIXOX_REPLICATE_AUTH` | unset | replicas to push to |
| `RADIXOX_REPL_BACKLOG_MB` | `64` | backlog for partial resyncs (unset: at most 1/16 of `maxmemory`, 1/64 on a server without replicas) |
| `RADIXOX_REPL_ALLOW_SMALLER` | `no` | accept a primary whose `maxmemory` is larger than this replica's |
| `RADIXOX_IO_THREADS` / `RADIXOX_IO_CPUS` | `0` / unset | network threads (0 to 16) that receive and send for the data thread; use at least 2, one alone only moves the bottleneck. CPUs: one per thread, e.g. `1,2` (unset: any CPU but the one in `RADIXOX_CPU_PIN`). About 400 KB each, allocated at startup. Not with `RADIXOX_SQPOLL_CPU`, `RADIXOX_SEND_ASYNC` or `RADIXOX_RECV_ASYNC` |
| `RADIXOX_IO_ENGINE` | automatic | `io_uring`: refuse to start without it. `epoll`: no io_uring at all, at least one network thread, files on our own threads. Unset: io_uring if it opens, else `epoll` with a warning |
| `RADIXOX_SEND_ASYNC` | off | sends on kernel io-wq workers: more throughput without pipelining when cores are free |
| `RADIXOX_IOWQ_WORKERS` / `RADIXOX_IOWQ_CPUS` | `1` / unset | how many io-wq workers, and on which CPUs |
| `RADIXOX_FILE_CPUS` | unset | dump and AOF writes on io-wq workers (or on the threads below) pinned there |
| `RADIXOX_FILE_THREADS` | `no` | `yes`: file writes and fsyncs run on our own threads instead of io_uring: dump writes, file creation and removal, and the AOF if enabled |
| `RADIXOX_SQPOLL_CPU` | unset | kernel SQPOLL thread on that CPU (burns it; helps pipelined loads) |
| `RADIXOX_TIMEOUT` | `0` | close idle clients after N seconds |
| `RADIXOX_MAXCLIENTS` | `10000` | connection slots (reserved virtually, resident only once used; capped by `RLIMIT_NOFILE`) |
| `RADIXOX_MAXMEMORY_MIN_CLIENTS` | as many as 10 % of `maxmemory` covers, 1 to 256 | under `maxmemory`, connections always accepted. With `noeviction` their worst-case kernel memory is kept out of the data limit in advance; with an eviction policy only that of open connections plus 8, and a newcomer makes room by evicting (waiting up to 1 s for the GC if needed). Beyond, a connection arriving under memory pressure gets `-OOM` and is closed |
| `RADIXOX_SOCKET_RCVBUF_KB` / `RADIXOX_SOCKET_SNDBUF_KB` | `256` (under `maxmemory`: `maxmemory` / 4096, 16 to 64: 16 at 48 MB, 64 from 256 MB) | kernel buffers of client sockets. Under `maxmemory`, each connection reserves their worst case: 4 KB + 2 × rcvbuf + 2 × sndbuf + 64 KB (one GSO packet past the send queue); bigger buffers mean fewer guaranteed connections. `0` = kernel autotuning, reserved at `tcp_rmem` / `tcp_wmem` max. Measured under `maxmemory 256mb` (loopback): small values run the same from 16 to 256; big values used to collapse below 64 on loopback, fixed by smaller TCP segments (1 MB replies at 16: 1.7 GiB/s), while guaranteed connections go 198 (16), 80 (64), 23 (256) |
| `RADIXOX_CLIENT_OUTPUT_LIMIT_MB` | `1024` | disconnect a client with more pending output |
| `RADIXOX_INPUT_BUDGET_MB` / `RADIXOX_OUTPUT_BUDGET_MB` | `1024` (10 % of `maxmemory` each when set) | global buffer budgets, enforced with backpressure |
| `RADIXOX_GC` | `1` | compaction of the memory pool and node slab |
| `RADIXOX_RECYCLE_CAP` | `4096`, or sized from `maxmemory` | freed value slots kept per size class for reuse without splitting (anti-churn); set it to force a fixed cap, `0` disables |

The remaining tuning knobs (`RADIXOX_AMAC`, `RADIXOX_PREFETCH`, `RADIXOX_BATCH_CMDS`,
`RADIXOX_RING_BUFS`, `RADIXOX_SCAN_*`, `RADIXOX_AOF_*`, `RADIXOX_REPL_*_LAG_MB`, …) are
described in [`RUNTIME_ARCH.md`](RUNTIME_ARCH.md), [`MEMORY_ARCH.md`](MEMORY_ARCH.md) and
[`DURABILITY_DESIGN.md`](DURABILITY_DESIGN.md).

## Deployment

- **Linux 6.12+** with io_uring. Without it (older kernel, `kernel.io_uring_disabled`), the
  server falls back to epoll and says so at startup (`io_engine` in `INFO`).
- **Containers**: the default seccomp profiles of Docker and containerd block io_uring, hence
  epoll. To use io_uring, allow `io_uring_setup`, `io_uring_enter` and `io_uring_register`.
- Listens on `127.0.0.1` by default, and warns if it is exposed without a password. No TLS:
  put a TLS proxy in front.
- `panic = "abort"` in release: client input is bounds-checked so that it can never cause
  a panic.

## Inside

- **OxidArt** (`oxidart/`): the radix tree of keys. 128-byte nodes with inline leaves (a
  key without descendants costs a few bytes in its parent, not a node), rank addressing with
  bitmaps, path compression, a canonical shape after deletions. It is also usable as an
  embedded Rust library (`OxidArt::set`, `krange`, `mget_owned`, snapshots).
- **Values**: strings in reference-counted buffers. Small hashes and sets are one compact
  block, large ones a compact radix tree (`valart/`). Lists are chained blocks. Sorted sets
  are a columnar block, or a hashed trie plus a counted B+tree when large.
- **Memory**: RadixOx's own allocator is the process's global allocator. Its pools are
  compacted while the server is idle, and freed memory goes back to the system. `INFO`
  accounts for every resident byte.
- **Event loop**: io_uring with multishot receives into a shared buffer ring, no async
  runtime, and a core free of I/O, tested against a simulated kernel. The ring itself is
  ours too (`radixox/src/ring.rs`, on `rustix::io_uring`).
- **No libc**: every crate is `#![no_std]` + `alloc`. The server talks to the kernel through
  `rustix`, reads its configuration from `/proc/self/environ`, and handles signals with
  `signalfd`; `radixox-mem` provides `memcpy` & co. in Rust. The glibc binary and the
  libc-free binary (`cargo nostd`) are the same code with a different entry point.
- **Tests**: differential fuzzing against the previous engine, snapshots under mutation,
  model tests against `BTreeMap`, and server integration tests over TCP.

Design documents: [`ARCHITECTURE.md`](ARCHITECTURE.md) (overview and invariants, in French),
[`RUNTIME_ARCH.md`](RUNTIME_ARCH.md), [`SAVE_DESIGN.md`](SAVE_DESIGN.md),
[`DURABILITY_DESIGN.md`](DURABILITY_DESIGN.md), [`MEMORY_ARCH.md`](MEMORY_ARCH.md),
[`SCAN_DESIGN.md`](SCAN_DESIGN.md).

## License

MIT
