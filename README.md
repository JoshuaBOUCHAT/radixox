# RadixOx

**An in-memory key-value store that speaks the Redis protocol, with its keys kept in
order.** Rust, an adaptive radix tree instead of a hash table, a hand-written io_uring
loop, one thread per dataset, and a single static binary **without any libc**.

Because the keys are sorted, prefix and range queries are cheap: `SCAN MATCH user:*` only
walks the `user:` subtree, `KRANGE` returns the next N keys of a prefix, and
`UNLINK user:*` drops a whole namespace in one command. `redis-cli` and the usual Redis
client libraries work for the [supported commands](#commands).

**No libc, one file.** `radixox-nostd` is the whole server built `#![no_std]`: its own
`_start`, system calls straight to the kernel (`rustix`), its own io_uring ring, its own
allocator and `memcpy`. No glibc, no musl, no shared library: a 2.3 MB static file you copy
to any Linux ≥ 6.12 x86-64 machine and run, even under `env -i`. It costs nothing (same
throughput as the glibc build, 2.3 MB less resident memory) and passes the whole test
suite. [Download it](https://github.com/JoshuaBOUCHAT/radixox/releases/tag/v0.6.0-nostd)
or [build it](#portable-and-static-builds).

## At a glance

Against Valkey 9.1.2 on the same cores, 1M keys of 100 bytes, loopback, 2026-10-29
([setup](#benchmarks)):

| | RadixOx | Valkey 9.1.2 |
|---|---|---|
| 1 core, no pipeline | 312 k ops/s, p99 0.39 ms | 191 k ops/s, p99 0.54 ms |
| 1 core, pipeline 32 | 3.08 M ops/s, p99 0.90 ms | 2.15 M ops/s, p99 1.66 ms |
| 3 cores, no pipeline | 607 k ops/s, p99 0.18 ms | 421 k ops/s, p99 0.27 ms |
| RSS with 1M keys | 132 MB | 165 MB |
| `SCAN MATCH key:1234*` over 1M keys | 4 ms | 121 ms |
| ZSet of 1M members: mixed ops, pipeline 32 / memory | 1.37 M ops/s / 66 MB | 0.67 M ops/s / 69 MB |
| `BRPOP`: items handed to blocked consumers | 133 k/s, `LPUSH` p99 0.26 ms | 76 k/s, `LPUSH` p99 0.44 ms |
| `BGSAVE` under saturating load: duration / p99.99 | 1.42 s / 1.21 ms (same core) | 2.01 s / 0.88 ms (child on a 2nd core) |
| Restart with 1M keys | 0.17 s | 0.54 s |
| AOF `everysec`, `SET` pipeline 16 | 1.67 M ops/s | 0.66 M ops/s |
| AOF `always`, `SET` without pipeline | 31 k ops/s, p99.9 52 ms | 51 k ops/s, p99.9 6.0 ms |
| `maxmemory 200mb`, once full: keys kept / process RSS | 1.26 M / 160 MB | 1.47 M / 224 MB |
| LRU hit rate, Zipf, same RSS (42 MB) | 71.2 % | 71.9 % |
| Full sync of a replica, 1M keys | 0.25 s | 2.5 s |

Each line has its details and caveats in [Benchmarks](#benchmarks). The weak points
measured here are listed as clearly as the strong ones and are being worked on, starting
with `appendfsync always`.

## Status

Ready for caches, session stores and prefix or pagination indexes. **Not yet for primary
data that must survive anything**:

- no `MULTI`/`EXEC`, no Lua, no cluster, no TLS, no ACLs (one password), RESP2 only;
- replication is asynchronous, the failover is manual;
- Linux ≥ 6.12 only, with io_uring allowed (see [Deployment](#deployment)).

## Quick start

Static binary, nothing to build or install (Linux ≥ 6.12, x86-64 with AVX2):

```bash
curl -L https://github.com/JoshuaBOUCHAT/radixox/releases/download/v0.6.0-nostd/radixox-nostd-x86_64-linux-v3.tar.gz | tar xz
./radixox-nostd-x86_64-linux-v3/radixox          # 127.0.0.1:6379
```

From source:

```bash
git clone https://github.com/JoshuaBOUCHAT/radixox && cd radixox
cargo build --release -p radixox                 # target/release/radixox
./target/release/radixox                         # 127.0.0.1:6379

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
# glibc, any x86-64 with AVX2 (Intel Haswell 2013+, AMD Zen 1+, current cloud VMs)
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p radixox --target-dir target/portable

# static (musl, static-pie, ~2.8 MB, no shared library), same CPU level
rustup target add x86_64-unknown-linux-musl
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build --release -p radixox \
  --target x86_64-unknown-linux-musl --target-dir target/portable
# → target/portable/x86_64-unknown-linux-musl/release/radixox

# static without any libc (no glibc, no musl; non-PIE, ~2.3 MB), same CPU level;
# `cargo nostd` is an alias for the long command (.cargo/config.toml)
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo nostd --target-dir target/portable
# → target/portable/release/radixox-nostd
```

`radixox-nostd` is the same server built `#![no_std]`: its own `_start`, system calls
through `rustix`, its own `io_uring` ring, `memcpy` & co. in Rust (`radixox-mem`), zstd
linked as C on RadixOx's allocator. It passes the whole integration suite
(`RADIXOX_TEST_BIN=…/radixox-nostd cargo test -p radixox`). Differences: replication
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
| `x86-64-v3`, no libc (`radixox-nostd`) | 286 k ops/s | 3.20 M ops/s |

- `x86-64-v3` costs nothing here: the AVX-512 paths do not pay on these workloads.
- musl costs 13 % under pipelining and nothing without: pipelining is where the server's
  own CPU work dominates, while without it the network round trip hides the difference.
  The likely cause is musl's slower `memcpy` / `memcmp` (the allocator is ours in both
  builds); not profiled yet.
- Without any libc, nothing is lost (against `x86-64-v3` glibc measured the same day:
  282 k / 3.25 M, within noise), and the resident memory is 2.3 MB lower (7.4 MB idle
  instead of 9.7 MB).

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
- **Snapshots without `fork`**: a copy-on-write barrier inside the process, with no second
  process and no doubled pages.
- **A strict `maxmemory`**: the limit covers the whole process (network buffers, AOF,
  replication backlog, allocator), and an `-OOM` comes before the memory is used, not after.
- **Binary-safe ordered keys**, compared like `memcmp`.
- **A real bitset type**: `SETBIT` / `GETBIT` / `BITCOUNT` / `BITPOS` with Redis's bit
  numbering and answers, but on a type of its own (`TYPE` says `bitset`, `GET` is a
  `WRONGTYPE`). A sparse bitset is a B+tree of its set offsets, a dense one a plain bit
  array, and it switches between the two in slices, both forms live meanwhile, so a
  `SETBIT key 4294967295 1` costs a few bytes instead of 512 MB. Its length is derived
  from its content (`SETBIT k 100 0` does not grow it, clearing the last bit deletes the
  key).

## Benchmarks

Ryzen 5 7600X (6 cores, 12 threads), 30 GB, Linux 7.2.11, power profile `performance`,
loopback, RadixOx at `e1fff74`, Valkey 9.1.2. **One server at a time**, its main thread on
CPU 0. Valkey's background threads and `BGSAVE` child run on CPU 1, a core of their own.
memtier 2.4.2 on 6 other CPUs, 60 connections, `--distinct-client-seed --randomize`, 100-byte
values, 8 s per point, **one run per point**. These are orders of magnitude: repeated runs
move by a few percent. Dumps and AOF go to a SATA SSD (PNY CS900, ext4) with fsync.
Reproduce with `DIR=<directory on disk> scripts/readme_bench.sh`, which takes about 10 minutes.

### Throughput and latency

1M keys loaded beforehand, uniform random access, 1:4 SET:GET.

| | ops/s | p50 | p99 | p99.9 | p99.99 |
|---|---|---|---|---|---|
| RadixOx, 1 core, no pipeline | **311,910** | **0.22 ms** | **0.39 ms** | **0.46 ms** | **0.54 ms** |
| Valkey, 1 core, no pipeline | 190,864 | 0.27 ms | 0.54 ms | 0.57 ms | 0.69 ms |
| RadixOx, 1 core, pipeline 32 | **3,078,471** | **0.70 ms** | **0.90 ms** | **1.05 ms** | **1.23 ms** |
| Valkey, 1 core, pipeline 32 | 2,145,401 | 0.85 ms | 1.66 ms | 2.00 ms | 2.69 ms |
| RadixOx, 3 cores, no pipeline | **606,656** | **0.11 ms** | **0.18 ms** | **0.25 ms** | **0.94 ms** |
| Valkey, 3 cores (`io-threads 3`), no pipeline | 421,040 | 0.14 ms | 0.27 ms | 0.38 ms | 1.85 ms |

On 3 cores, the data stays on one thread. Its sends are handed to two kernel io_uring
workers pinned to the other two cores (`RADIXOX_SEND_ASYNC=1 RADIXOX_IOWQ_WORKERS=2
RADIXOX_IOWQ_CPUS=1,2`). That is how RadixOx uses more cores without pipelining, with no
locks and no shared state.

The pipelined gain comes from interleaved lookups. Inside a window of 64 commands, the
descents of all keys advance level by level, so their cache misses overlap.

### Data types

Same setup, one core, 60 connections. All four types are loaded first, one after the
other, and "Memory" is the RSS growth during each load. The throughput runs come after
all the loads, since they grow the Set and the ZSet (random members).

| Workload | Memory | ops/s, no pipeline | p99 | ops/s, pipeline 32 | p99 |
|---|---|---|---|---|---|
| **Hash**: 1M keys × 1 field of 100 B, `HSET`:`HGET` 1:4 | | | | | |
| RadixOx | **151 MB** | **238,326** | **0.33 ms** | **2,365,092** | **1.34 ms** |
| Valkey | 312 MB | 190,594 | 0.59 ms | 1,112,789 | 2.48 ms |
| **Set**: one Set of 1M members, `SADD`:`SISMEMBER` 1:4 (half misses) | | | | | |
| RadixOx | **28 MB** | **240,743** | **0.33 ms** | **2,335,964** | **1.42 ms** |
| Valkey | 30 MB | 214,244 | 0.54 ms | 1,479,781 | 1.93 ms |
| **Sorted set**: one ZSet of 1M members, `ZADD` / `ZSCORE` / `ZRANK` / `ZRANGEBYSCORE … LIMIT 0 10`, 1/2/1/1 | | | | | |
| RadixOx | **66 MB** | **226,894** | **0.35 ms** | **1,373,224** | **2.27 ms** |
| Valkey | 69 MB | 163,496 | 0.62 ms | 667,246 | 4.64 ms |
| **List**: 1,000 lists × 1,000 items of 100 B, `LPUSH` / `RPOP` / `LRANGE 0 9`, 2/2/1 | | | | | |
| RadixOx | 112 MB | **237,477** | **0.34 ms** | **1,711,844** | **1.68 ms** |
| Valkey | **107 MB** | 177,937 | 0.57 ms | 1,274,327 | 2.90 ms |

- One-field hashes take half of Valkey's memory.
- A large ZSet costs about the same as in Valkey (66 B against 69 B per member with these
  short numeric members). Ranks and ranges run on a counted B+tree, twice Valkey's
  throughput under pipelining.
- Lists take 5 % more memory than Valkey's quicklists.

**Blocking commands.** 60 connections wait in `BRPOP` on one shared queue, and 20 producer
connections `LPUSH` 100-byte items into it as fast as they can (no pipeline). Every item
pushed was consumed by the end (queue empty for both servers).

| | Items handed over per second | `LPUSH` p50 | p99 | p99.9 |
|---|---|---|---|---|
| RadixOx | **133,397** | **0.14 ms** | **0.26 ms** | 0.93 ms |
| Valkey | 75,549 | 0.23 ms | 0.44 ms | **0.47 ms** |

When a client is waiting, RadixOx's `LPUSH` hands it the item directly, and the item is
never stored in the list.

### Prefix scan

`redis-cli --scan --pattern 'key:1234*' --count 1000` over the same 1M keys, 111 matches,
wall time including the client: **RadixOx 4 ms, Valkey 121 ms**. Valkey scans the whole
keyspace and filters it. RadixOx walks the `key:1234` subtree only, so the gap grows with
the size of the database.

### Snapshots and restart

`BGSAVE` 3 s into a saturating run (1 core, no pipeline, 1:4 SET:GET), raw dump on the SSD.
RadixOx writes its files from an io_uring worker on CPU 1 (`RADIXOX_FILE_CPUS=1`), the same
core Valkey's child uses.

| | ops/s, no save | ops/s, during the save | p99.99, during the save | `BGSAVE` | Restart with 1M keys |
|---|---|---|---|---|---|
| RadixOx | **320,906** | **274,249** | 1.21 ms | **1.42 s** | **170 ms** (100 MB dump) |
| Valkey | 191,771 | 211,883 | **0.88 ms** | 2.01 s | 543 ms (23 MB dump) |

RadixOx saves from its single serving thread, in slices. Under saturation it gets at least
10 % of the thread (`RADIXOX_SAVE_CPU_SHARE`) and every idle moment, so the save costs
throughput (−15 %) and some tail latency. Valkey's forked child works on its own core, and
the CPU and copy-on-write memory it uses are not in the table. During the save, RadixOx's
RSS rose from 132 to 161 MB. Its dump is larger here because this run turned compression
off (`RADIXOX_SAVE_ZSTD=0`; zstd level 3 is the default).

### Append-only file

`SET` only, 100 bytes, AOF on the SSD. The log's writes and fsyncs run on CPU 1 for both
servers.

| | pipeline 1 | p99.9 | pipeline 16 | p99.99 |
|---|---|---|---|---|
| RadixOx, no AOF | 242,209 | 0.40 ms | 1,973,813 | 0.86 ms |
| RadixOx, `everysec` | **247,193** | **0.57 ms** | **1,667,585** | **80 ms** |
| Valkey, `everysec` | 172,685 | 6.72 ms | 663,070 | 193 ms |
| RadixOx, `always` | 31,237 | 52 ms | **355,074** | 72 ms |
| Valkey, `always` | **51,242** | **6.0 ms** | 227,872 | **64 ms** |

- With `everysec`, RadixOx loses nothing without pipelining and keeps 84 % of its pipelined
  throughput, 2.5× Valkey's.
- With `always`, every reply waits for the fsync that covers it (group commit). Without
  pipelining, **Valkey is ahead (+64 %) and has a much lower tail**. RadixOx is ahead from
  pipeline 16 on.
- Both have tail spikes of tens of milliseconds under a pipelined write flood. That is the
  SSD's fsync, not the event loop.

### `maxmemory`

3M keys of 100 bytes written with pipeline 64 into a server limited to `maxmemory 200mb`:

| | Keys kept | Process RSS once full | Next `SET` |
|---|---|---|---|
| RadixOx, `noeviction` | 1,261,227 | **160 MB** | `-OOM` |
| Valkey, `noeviction` | **1,472,451** | 224 MB | `-OOM` |
| RadixOx, `allkeys-lru` | 1,174,302 | **162 MB** | `OK` |
| Valkey, `allkeys-lru` | **1,468,766** | 225 MB | `OK` |

**The two limits do not mean the same thing.** RadixOx's covers the whole process: buffers,
AOF, backlog, allocator and its reserves. It keeps 10 % for input buffers and 10 % for output
buffers, and checks the cost of a write before running it. With 200 MB set, the process
stays at 160 MB. Valkey counts its dataset, and the process ends 12 % above the figure set.
Valkey keeps more keys, and RadixOx stores more keys per MB of RSS (7,900 against 6,600).

### Eviction (LRU / LFU)

A cache under pressure: Zipf 0.99 accesses over 3M keys, 1:4 SET:GET, no pipeline, 6 s of
warm-up and then 8 s of measurement. The limits were chosen so that **both processes end at
the same RSS, about 42 MB** (RadixOx `maxmemory 48mb`, Valkey `24mb`).

| | GET hit rate | ops/s | p99 | Keys held |
|---|---|---|---|---|
| RadixOx `allkeys-random` | 67.1 % | 276,765 | 0.33 ms | 114 k |
| RadixOx `allkeys-lru` (CLOCK) | 71.2 % | **269,528** | **0.34 ms** | 110 k |
| RadixOx `allkeys-lfu` (Morris counter) | 70.3 % | 241,825 | 0.34 ms | 92 k |
| Valkey `allkeys-lru` | **71.9 %** | 246,259 | 0.53 ms | **169 k** |

- LRU and LFU beat random eviction by 3–4 points.
- At the same footprint, the hit rate is within a point of Valkey's, with a lower p99.
- With so small a dataset, RadixOx's fixed reserves (I/O budgets, compaction reserve) make
  it hold fewer keys than Valkey. With 1M keys it is the other way round (see
  [Throughput and latency](#throughput-and-latency)).
- `volatile-*` policies and `volatile-ttl` exist as well. The random and TTL policies are in
  every build, LRU and LFU need `--features eviction`.

### Replication

Primary on CPU 0, replica on CPU 1, 1M keys, then a load on the primary:

| | Full sync of 1M keys | pipeline 1 | pipeline 32 |
|---|---|---|---|
| RadixOx | **248 ms** | **299,813 ops/s** (−4 %) | **2,558,777 ops/s** (−17 %) |
| Valkey | 2,535 ms | 182,713 ops/s (−5 %) | 1,743,568 ops/s (−19 %) |

The percentages compare with the same server without a replica. After the load, the
content digests (`DEBUG DIGEST`) of the primary and the replica were identical for both
servers. Valkey ran with `repl-diskless-sync-delay 0`, so its 2.5 s does not include its
default 5 s wait.

### Caveats

- Loopback only: the clients' TCP stack runs on the same machine. Two-machine figures are
  still to be done.
- One run per point. The numbers are measured, but a few percent between two lines is noise.
- Values from memtier repeat from key to key, which favours compression (Valkey's 23 MB
  dump).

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

`KEYS`, `UNLINK prefix*`, `FLUSHDB` and large deletions run in slices between other
commands, so no command blocks the server. Inline commands (telnet, `nc`) work.

Replies match Redis 7 / Valkey, error messages included. Known differences: TTLs have
a one-second resolution (`PTTL`, `PEXPIRE` are rounded to the second); `INCRBYFLOAT` and
`HINCRBYFLOAT` add in exact decimal where Redis uses an 80-bit `long double`, so
`10.6 + -5000` gives `-4989.4` where Redis shows `-4989.39999999999999991`;
`SRANDMEMBER`, `HRANDFIELD` and `ZRANDMEMBER` refuse a negative count below -2²⁴
(`ERR value is out of range`) instead of building a reply that large.

## Persistence

- **Snapshots**: `BGSAVE` writes `RADIXOX_DIR/dump.rxd`, compressed with zstd. The file
  ends with a CRC and a content digest, and a dump that does not reload into exactly the
  saved state is refused at startup. Automatic rules use Valkey's syntax and defaults
  (`RADIXOX_SAVE="3600 1 300 100 60 10000"`), with a save on SIGTERM and `-MISCONF` after
  a failed save.
- **AOF** (`RADIXOX_APPENDONLY=yes`): commands are logged in blocks, one per loop turn,
  each with the clock of its turn, so TTLs replay identically. `RADIXOX_APPENDFSYNC` takes
  `everysec` (default), `always` (replies wait for their fsync, group commit), `no`, or
  `continuous` (back-to-back write and fsync cycles, replies don't wait: a few ms lost on a
  power cut instead of a second). The log is rewritten in the background, and a block cut by
  a crash is truncated at load.

## Replication

The primary pushes: `REPLICATE <host> <port> [AUTH <pass>]` on the primary (or
`RADIXOX_REPLICATE=host:port,…`). The replica is an ordinary RadixOx server that becomes
read-only (`-READONLY`) and replays the AOF's blocks byte for byte. After a short
disconnection it resumes from the backlog (`RADIXOX_REPL_BACKLOG_MB`, 64 MB). Otherwise it
gets a full sync from a snapshot cut at an exact point of the stream. A replica can have
its own AOF and can feed further replicas. `WAIT n timeout` works as in Valkey. Failover is
manual: `REPLICAOF NO ONE` on the chosen replica, then `REPLICATE` from it.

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
| `RADIXOX_SAVE_RESERVE` | `0` | memory kept free under `maxmemory` for a save's copies |
| `RADIXOX_APPENDONLY` / `RADIXOX_APPENDFSYNC` | `no` / `everysec` | AOF |
| `RADIXOX_AUTO_AOF_REWRITE_PERCENTAGE` / `_MIN_SIZE` | `100` / `64mb` | log rewrite trigger |
| `RADIXOX_REPLICATE` / `RADIXOX_REPLICATE_AUTH` | unset | replicas to push to |
| `RADIXOX_REPL_BACKLOG_MB` | `64` | backlog for partial resyncs |
| `RADIXOX_SEND_ASYNC` | off | sends on kernel io-wq workers: more throughput without pipelining when cores are free |
| `RADIXOX_IOWQ_WORKERS` / `RADIXOX_IOWQ_CPUS` | `1` / unset | how many io-wq workers, and on which CPUs |
| `RADIXOX_FILE_CPUS` | unset | dump and AOF writes on io-wq workers pinned there |
| `RADIXOX_SQPOLL_CPU` | unset | kernel SQPOLL thread on that CPU (burns it; helps pipelined loads) |
| `RADIXOX_TIMEOUT` | `0` | close idle clients after N seconds |
| `RADIXOX_MAXCLIENTS` | `10000` | connection slots (reserved virtually, resident only once used; capped by `RLIMIT_NOFILE`) |
| `RADIXOX_CLIENT_OUTPUT_LIMIT_MB` | `1024` | disconnect a client with more pending output |
| `RADIXOX_INPUT_BUDGET_MB` / `RADIXOX_OUTPUT_BUDGET_MB` | `1024` (10 % of `maxmemory` each when set) | global buffer budgets, enforced with backpressure |
| `RADIXOX_GC` | `1` | compaction of the memory pool and node slab |

The remaining tuning knobs (`RADIXOX_AMAC`, `RADIXOX_PREFETCH`, `RADIXOX_BATCH_CMDS`,
`RADIXOX_RING_BUFS`, `RADIXOX_SCAN_*`, `RADIXOX_AOF_*`, `RADIXOX_REPL_*_LAG_MB`, …) are
described in [`RUNTIME_ARCH.md`](RUNTIME_ARCH.md), [`MEMORY_ARCH.md`](MEMORY_ARCH.md) and
[`DURABILITY_DESIGN.md`](DURABILITY_DESIGN.md).

## Deployment

- **Linux 6.12+** with io_uring. There is no epoll fallback: the server says so at startup
  if io_uring is unavailable. `kernel.io_uring_disabled` must be `0`.
- **Containers**: the default seccomp profiles of Docker and containerd block io_uring.
  Allow `io_uring_setup`, `io_uring_enter` and `io_uring_register`.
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
