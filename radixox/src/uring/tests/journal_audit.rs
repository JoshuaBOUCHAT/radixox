//! Flux de commandes (AOF, réplication) contre l'état servi : cas trouvés par l'audit de
//! décembre 2026. Le flux rejoué sur un arbre neuf doit redonner l'état du serveur.

use super::*;

/// Serveur avec le flux gardé en mémoire (sans AOF).
fn journaling() -> Fake {
    Fake::new(Config { max_conn: 8, reserved: 0, journal: true, ..Config::default() })
}

/// Le flux fermé, rejoué sur un arbre neuf, redonne l'état servi.
fn assert_replay_matches(f: &mut Fake, what: &str) {
    let blocks: Vec<u8> = f.core.journal_mut().unwrap().closed.iter().flat_map(|b| b.iter()).copied().collect();
    let mut back = replay(&blocks);
    back.set_now(f.core.art.now);
    assert_eq!(state(&mut back), state(&mut f.core.art), "{what}");
}

/// `SPOP k` d'un grand membre : la valeur part de l'arbre, hors du tampon de réponse
/// (`exec::BIG_REPLY`) ; le `SREM` doit quand même être journalisé, sinon le membre revit.
#[test]
fn spop_of_a_big_member_is_journaled() {
    let big = "m".repeat(crate::exec::BIG_REPLY);
    let args = |a: &[&str]| resp(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    // seul (chemin normal), puis dans une série de même type (chemin AMAC)
    for pipeline in [1, 4] {
        let mut f = journaling();
        let c = f.connect();
        for i in 0..pipeline {
            f.send(c, &args(&["SADD", &format!("s{i}"), &big]));
        }
        f.settle();
        f.take(c);
        let pops: Vec<u8> = (0..pipeline).flat_map(|i| args(&["SPOP", &format!("s{i}")])).collect();
        f.send(c, &pops);
        f.settle();
        assert_eq!(f.take(c).len(), pipeline * (big.len() + "$1048576\r\n\r\n".len()));
        assert_eq!(f.core.art.len(), 0);
        assert_replay_matches(&mut f, "SPOP d'un grand membre");
    }
}

/// Flux laissé par une commande de réponse `reply`, relu bloc par bloc et rejoué.
fn finish_and_replay(raw: &[u8], reply: &[u8], art: &mut OxidArt) -> usize {
    use crate::exec::journal::{self, Cursor, Stream, apply, read_block};
    use radixox_lib::cmd::{Cmd, Parse};
    let Parse::Done(cmd, _) = Cmd::parse(raw) else { panic!("commande de test") };
    let mut s = Stream::default();
    journal::finish(journal::plan(&cmd), reply, None, raw, 1, &mut s);
    s.end_turn();
    let mut cur = Cursor::default();
    for b in &s.closed {
        let (_, payload) = read_block(b, &mut cur).expect("bloc lisible");
        apply(art, payload).expect("charge rejouable");
    }
    s.closed.len()
}

/// `SPOP k n` au-delà de ce qu'une commande peut porter d'arguments : un seul `SREM` serait
/// refusé au rejeu (`invalid multibulk length`), le serveur ne redémarrerait plus.
#[test]
fn huge_spop_count_is_replayable() {
    let n = radixox_lib::cmd::MAX_MULTIBULK_LEN + 5;
    let mut reply = format!("*{n}\r\n").into_bytes();
    for i in 0..n {
        let m = i.to_string();
        reply.extend_from_slice(format!("${}\r\n{m}\r\n", m.len()).as_bytes());
    }
    let mut art = OxidArt::new();
    // les derniers tirés, et un membre qui reste
    let last = [(n - 1).to_string(), "reste".into()];
    for m in ["0", &last[0], &last[1]] {
        let mut out = Vec::new();
        let mut client = Client::accept();
        client.authed = true;
        let raw = resp(&["SADD".into(), "s".into(), m.into()]);
        let radixox_lib::cmd::Parse::Done(cmd, _) = radixox_lib::cmd::Cmd::parse(&raw) else { panic!() };
        execute_into(cmd, &mut art, &mut client, &mut out);
    }
    finish_and_replay(format!("SPOP s {n}\r\n").as_bytes(), &reply, &mut art);
    assert_eq!(state(&mut art), [r#"s set ["reste"] KeyWithoutTtl"#]);
}

/// Une frame d'un gibioctet derrière une petite commande du même tour : le bloc dépasse
/// `MAX_FRAME`. Illisible à la reprise, il passait pour une fin de fichier coupée et tout ce
/// qui suivait était jeté. 2 Gio de mémoire : à la demande (`--ignored`).
#[test]
#[ignore = "2 Gio de mémoire"]
fn block_with_the_biggest_frame_is_readable() {
    use crate::exec::journal::{Cursor, MAX_FRAME, read_block};
    let mut s = Stream::default();
    s.push(1, b"SET a 1\r\n");
    s.push(1, &vec![b'x'; MAX_FRAME]);
    s.end_turn();
    let b = s.closed.pop_front().unwrap();
    let (_, payload) = read_block(&b, &mut Cursor::default()).expect("bloc lisible");
    assert_eq!(payload.len(), MAX_FRAME + 9);
}

// ── Écrivain de l'AOF : erreurs (DURABILITY_DESIGN.md §7.7, §8) ─────────────

use crate::exec::aof::{self, AofOp, AofWriter, Fsync};
use crate::exec::journal::Stream;

/// Un écrivain sur un AOF neuf, conduit à la main.
struct Bench {
    dir: std::path::PathBuf,
    w: AofWriter,
    s: Stream,
    now: Instant,
}

impl Bench {
    fn new(name: &str) -> Self {
        let dir = test_dir(name);
        let res = aof::create(&mut OxidArt::new(), p(&dir)).unwrap();
        let w = AofWriter::open(p(&dir), &res, Fsync::EverySec).unwrap();
        Self { dir, w, s: Stream::new(res.cursor), now: Instant::now() }
    }

    fn push(&mut self, cmd: &str) {
        self.s.push(1, format!("{cmd}\r\n").as_bytes());
        self.s.end_turn();
    }

    /// Exécute tout ce que l'écrivain demande ; les fsync rendent `sync`.
    fn drive(&mut self, sync: i32) {
        loop {
            let mut idle = true;
            while let Some(op) = self.w.next_op(&mut self.s, self.now) {
                idle = false;
                match op {
                    AofOp::Write { fd, off, .. } => {
                        let n = kpwrite(fd, self.w.writing(), off);
                        self.w.write_done(n, self.now);
                    }
                    AofOp::Sync { .. } => self.w.sync_done(sync),
                }
            }
            if let Some(mut t) = self.w.next_fs(self.now) {
                idle = false;
                t.run_blocking();
                self.w.fs_done(t, self.now);
            }
            if idle {
                return;
            }
        }
    }

    fn second(&mut self) {
        self.now += Duration::from_secs(1);
        self.w.tick();
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Un fsync raté sur le segment d'après la coupure : la base publiée ensuite ne contient pas
/// ces blocs, l'erreur reste jusqu'à une base qui les contient.
#[test]
fn published_base_only_clears_the_fsync_errors_it_covers() {
    const EIO: i32 = -5;
    let mut b = Bench::new("aof-fsync-err");
    b.push("SET a 1");
    let first = b.w.begin_rewrite(&mut b.s);
    b.drive(0);
    // rotation finie, la base se fabrique encore ; le fsync du nouveau segment échoue
    b.push("SET a 2");
    b.second();
    b.drive(EIO);
    assert!(b.w.error().is_some());
    b.w.rewrite_done(&first, true);
    b.drive(0);
    assert!(b.w.error().is_some(), "SET a 2 n'est ni fsyncé, ni dans la base");
    // la réécriture suivante le contient
    let second = b.w.begin_rewrite(&mut b.s);
    b.drive(0);
    b.w.rewrite_done(&second, true);
    b.drive(0);
    assert_eq!(b.w.error(), None);
}

/// Rotation ratée une fois (disque plein…) sans rien d'autre à écrire : une fois refaite,
/// les écritures sont de nouveau acceptées.
#[test]
fn rotation_that_succeeds_on_retry_accepts_writes_again() {
    let mut b = Bench::new("aof-rot-retry");
    b.push("SET a 1");
    let obstacle = b.dir.join(aof::segment_name(2));
    std::fs::create_dir_all(obstacle.join("x")).unwrap();
    let t = b.w.begin_rewrite(&mut b.s);
    b.drive(0);
    assert!(b.w.error().is_some());
    std::fs::remove_dir_all(&obstacle).unwrap();
    b.second();
    b.second();
    b.drive(0);
    b.w.rewrite_done(&t, true);
    b.drive(0);
    assert_eq!(manifest_of(&b.dir).incrs, [aof::segment_name(2)]);
    assert_eq!(b.w.error(), None, "plus rien ne lève l'erreur : aucune écriture n'est acceptée");
}

// ── Promotion, WAIT (§10) ───────────────────────────────────────────────────

/// Deux nœuds reliés et synchronisés, le second avec un AOF dans `dir/aof`.
fn synced_pair(dir: &std::path::Path) -> (Net, Slot) {
    let cfg = Config { max_conn: 16, reserved: 1, ..Config::default() };
    let mut net = Net::with_dirs(cfg.clone(), 2, dir);
    net.n[1] = fake_with_aof(&dir.join("aof"), Config { dir: Some(p(&dir.join("n1")).into()), ..cfg });
    net.n[0].wall = Some(1_000);
    let c = net.n[0].connect();
    Net::cmd(&mut net.n[0], c, b"SET a 1\r\n");
    Net::cmd(&mut net.n[0], c, b"REPLICATE 127.0.0.1 7001\r\n");
    net.settle_all();
    net.assert_same("synchronisé");
    (net, c)
}

/// Promotion d'un réplica avec AOF : tant que son manifeste le dit réplica, aucune écriture
/// locale n'est dans ses fichiers. Sinon, relancé à ce moment, il se dirait à jour de
/// l'ancienne source à un `seq` qui n'est pas le sien : reprise partielle sur un autre état.
#[test]
fn promoted_replica_writes_nothing_local_before_its_manifest_says_so() {
    let dir = test_dir("aof-promote");
    let (mut net, c) = synced_pair(&dir);
    let aof_dir = dir.join("aof");
    let seq = |f: &mut Fake, c: Slot| info_field(&Net::cmd(f, c, b"INFO\r\n"), "repl_seq").unwrap();
    let r = net.n[1].connect();
    let source_seq: u64 = seq(&mut net.n[0], c).parse().unwrap();
    // disque lent pour les manifestes ; le segment, lui, s'écrit
    net.n[1].fs_stalled = true;
    assert_eq!(Net::cmd(&mut net.n[1], r, b"REPLICAOF NO ONE\r\nSET a local\r\nSET b local\r\n"), "+OK\r\n+OK\r\n+OK\r\n");
    net.settle();
    assert!(manifest_of(&aof_dir).follow.is_some());
    let mut art = OxidArt::new();
    let res = aof::recover(&mut art, p(&aof_dir), crate::exec::aof::Damaged::Unsynced).unwrap().unwrap();
    assert_eq!(res.cursor.seq, source_seq, "blocs locaux sous l'histoire de la source");
    // le manifeste passe : tout part
    net.n[1].fs_stalled = false;
    net.settle();
    assert_eq!(manifest_of(&aof_dir).follow, None);
    assert_eq!(net.n[1].core.aof_pending(), 0);
    let (got, _) = recover_state(&aof_dir, 1_000, false).unwrap();
    assert_eq!(got, ["a str local KeyWithoutTtl", "b str local KeyWithoutTtl"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `WAIT` : une cible à qui le dump est parti mais qui ne l'a pas chargé n'a rien.
#[test]
fn wait_does_not_count_a_replica_still_loading_its_dump() {
    let dir = test_dir("aof-wait-load");
    let mut net = Net::with_dirs(Config { max_conn: 16, reserved: 1, ..Config::default() }, 2, &dir);
    net.n[0].wall = Some(1_000);
    let c = net.n[0].connect();
    Net::cmd(&mut net.n[0], c, b"SET a 1\r\n");
    let admin = net.n[0].connect();
    net.n[0].send(admin, b"REPLICATE 127.0.0.1 7001\r\n");
    while !net.n[0].core.bgsave_running() {
        net.step();
    }
    // la suite reste sur le fil
    net.hold = true;
    net.settle_all();
    let info = Net::cmd(&mut net.n[0], admin, b"INFO\r\n");
    assert!(info_field(&info, "replica0").unwrap().contains("state=online"), "{info}");
    net.n[0].send(c, b"WAIT 1 0\r\n");
    net.settle();
    assert_eq!(net.n[0].take(c), "", "le réplica n'a pas encore `a`");
    net.hold = false;
    net.settle();
    assert_eq!(net.n[0].take(c), ":1\r\n");
    net.assert_same("chargé");
    let _ = std::fs::remove_dir_all(&dir);
}


// ── Convergence, toutes les commandes d'écriture ────────────────────────────

/// Modèles des commandes d'écriture (et quelques lectures) : `{k}` clé quelconque, `{s}`
/// `{l}` `{z}` `{h}` `{b}` clés surtout d'un type, `{m}` membre, `{v}` valeur, `{G}` au-dessus
/// du seuil des grandes valeurs, `{n}` petit
/// entier signé, `{f}` flottant, `{t}` durée courte, `{T}` date absolue proche, `{o}` bit.
const TEMPLATES: &[&str] = &[
    "SET {k} {v}", "SET {k} {v} EX {t}", "SET {k} {v} PX {t}500", "SET {k} {v} NX", "SET {k} {v} XX", "SET {k} {v} NX EX {t}",
    "SET {k} {v} PX {t}000 XX", "SETNX {k} {v}", "SETEX {k} {t} {v}", "PSETEX {k} {t}700 {v}", "MSET {k} {v} {k} {v}",
    "MSETNX {k} {v} {k} {v}", "APPEND {k} {v}", "APPEND {b} {v}", "SETRANGE {k} {o} {v}", "GETSET {k} {v}", "GETDEL {k}",
    "GETEX {k}", "GETEX {k} EX {t}", "GETEX {k} PX {t}100", "GETEX {k} EXAT {T}", "GETEX {k} PXAT {T}000", "GETEX {k} PERSIST",
    "INCR {k}", "DECR {k}", "INCRBY {k} {n}", "DECRBY {k} {n}", "INCRBYFLOAT {k} {f}", "INCRBY {k} 9223372036854775807",
    "DEL {k} {k}", "DEL {z}", "UNLINK {k}", "UNLINK {l} {h}", "UNLINK {k}*", "EXPIRE {k} {t}", "EXPIRE {l} {t}", "EXPIRE {h} {n}",
    "PEXPIRE {z} {t}000", "EXPIRE {k} {t} NX", "EXPIRE {k} {t} XX", "EXPIRE {k} {t} GT", "EXPIRE {k} {t} LT", "EXPIREAT {k} {T}",
    "PEXPIREAT {s} {T}000", "EXPIREAT {k} 1", "PERSIST {k}", "RENAME {k} {k}", "RENAMENX {k} {k}", "RENAME {l} {l}", "RENAME {z} {k}",
    "HSET {h} {m} {v}", "HSET {h} {m} {v} {m} {v}", "HMSET {k} {m} {v}", "HSETNX {h} {m} {v}", "HDEL {h} {m} {m}", "HINCRBY {h} {m} {n}",
    "HINCRBYFLOAT {h} {m} {f}", "HINCRBY {h} {m} 9223372036854775807",
    "SADD {s} {m} {m} {m}", "SADD {s} {v}", "SADD {s} {G}", "SADD {s} {G}", "SREM {s} {v}", "SPOP {s} 1", "SPOP {s}", "SADD {k} {m}", "SREM {s} {m} {m}", "SPOP {s}", "SPOP {s} {t}", "SPOP {k}", "SPOP {s} 100", "SMOVE {s} {s} {m}",
    "SMOVE {s} {k} {m}",
    "ZADD {z} {f} {m} {n} {m}", "ZADD {k} {n} {m}", "ZADD {z} NX {f} {m}", "ZADD {z} XX CH {f} {m}", "ZADD {z} GT {n} {m}",
    "ZADD {z} LT {n} {m}", "ZADD {z} INCR {f} {m}", "ZADD {z} INCR NX {f} {m}", "ZADD {z} inf {m}", "ZINCRBY {z} -inf {m}",
    "ZADD {z} -inf {m} {n} {m}", "ZINCRBY {z} {f} {m}", "ZREM {z} {m} {m}", "ZPOPMIN {z}", "ZPOPMAX {z} {t}",
    "ZREMRANGEBYRANK {z} {n} {n}", "ZREMRANGEBYSCORE {z} {n} {n}", "ZREMRANGEBYLEX {z} [{m} [{m}", "ZUNIONSTORE {z} 2 {z} {s} WEIGHTS {f} 2",
    "ZINTERSTORE {z} 2 {z} {z} AGGREGATE MIN", "ZDIFFSTORE {z} 2 {z} {s}", "ZUNIONSTORE {k} 2 {z} {z} AGGREGATE MAX",
    "LPUSH {l} {v} {v}", "RPUSH {l} {v} {v} {v}", "LPUSH {k} {v}", "LPUSHX {l} {v}", "RPUSHX {l} {v} {v}", "LPOP {l}", "RPOP {l} {t}", "LPOP {l} 0",
    "LSET {l} {n} {v}", "LINSERT {l} BEFORE {v} {v}", "LINSERT {l} AFTER {v} {v}", "LREM {l} {n} {v}", "LTRIM {l} {n} {n}", "LTRIM {l} 1 -1",
    "LMOVE {l} {l} LEFT RIGHT", "LMOVE {l} {k} RIGHT LEFT", "RPOPLPUSH {l} {l}",
    "SETBIT {b} {o} 1", "SETBIT {b} {o}00 1", "SETBIT {k} {o} 0", "BITOP AND {b} {b} {b}", "BITOP OR {k} {b} {k}", "BITOP XOR {b} {b} {b}", "BITOP NOT {b} {b}",
    "GET {k}", "TTL {k}", "TYPE {k}", "LRANGE {l} 0 -1", "SMEMBERS {s}", "ZRANGE {z} 0 -1", "GETBIT {b} {o}", "EXISTS {k}", "HGETALL {h}",
];

/// Bloquantes : une connexion à part (elle peut rester en attente).
const BLOCKING: &[&str] = &[
    "BLPOP {l} {l} 1", "BRPOP {l} 1", "BLMOVE {l} {l} RIGHT LEFT 1", "BLMOVE {l} {k} LEFT LEFT 1", "BRPOPLPUSH {l} {l} 1", "BZPOPMIN {z} {z} 1", "BZPOPMAX {z} 1",
];

fn fill(rng: &mut Rng, template: &str, wall: u64) -> Vec<String> {
    let mut out = String::new();
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '{' {
            out.push(c);
            continue;
        }
        let kind = chars.next().unwrap();
        chars.next();
        // clés préfixes les unes des autres : valeurs portées par des nœuds internes
        let keys = ["s", "s1", "s12", "l", "l1", "l2", "z", "z1", "z12", "h", "h1", "b", "b1", "k", "k1", "k12", "k13"];
        let among = |rng: &mut Rng, from: usize, n: u64| keys[from + rng.below(n) as usize].to_string();
        out += &match kind {
            'k' => among(rng, 0, 17),
            's' => among(rng, 0, 3),
            'l' => among(rng, 3, 3),
            'z' => among(rng, 6, 3),
            'h' => among(rng, 9, 2),
            'b' => among(rng, 11, 2),
            'm' => format!("m{}", rng.below(12)),
            'v' => match rng.below(6) {
                0 => rng.below(1000).to_string(),
                1 => "x".repeat(rng.below(300) as usize + 1),
                2 if rng.below(2) == 0 => "y".repeat(20_000),
                _ => format!("v{}", rng.below(8)),
            },
            'G' => "g".repeat(20_000 + rng.below(3) as usize),
            'n' => (rng.below(9) as i64 - 3).to_string(),
            'f' => ["0.1", "-2.5", "1e10", "3", "0.30000000000000004", "-0"][rng.below(6) as usize].into(),
            't' => (1 + rng.below(4)).to_string(),
            'T' => (wall + rng.below(6)).saturating_sub(1).to_string(),
            'o' => rng.below(70).to_string(),
            c => panic!("modèle {c}"),
        };
    }
    out.split(' ').map(str::to_string).collect()
}

fn any_write(rng: &mut Rng, wall: u64) -> Vec<String> {
    let t = TEMPLATES[rng.below(TEMPLATES.len() as u64) as usize];
    if rng.below(2_000) == 0 { vec!["FLUSHALL".into()] } else { fill(rng, t, wall) }
}

/// Exécute `cmd` sur `art`, hors serveur, et rend sa réponse.
fn ask(art: &mut OxidArt, cmd: &[&str]) -> String {
    let raw = resp(&cmd.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let radixox_lib::cmd::Parse::Done(cmd, _) = radixox_lib::cmd::Cmd::parse(&raw) else { panic!("commande") };
    let (mut client, mut out) = (Client::accept(), Vec::new());
    client.authed = true;
    assert!(matches!(execute_into(cmd, art, &mut client, &mut out), Executed::Done));
    String::from_utf8_lossy(&out).into()
}

/// [`state`], avec le contenu des listes.
fn full_state(art: &mut OxidArt) -> Vec<String> {
    let mut st = state(art);
    for line in &mut st {
        let mut words = line.split(' ');
        let (key, kind) = (words.next().unwrap().to_string(), words.next().unwrap());
        if kind == "list" {
            *line += &ask(art, &["LRANGE", &key, "0", "-1"]);
        }
        assert!(line.len() < 1 << 24);
    }
    st
}

fn first_difference(a: &[String], b: &[String]) -> Option<String> {
    let only = |x: &[String], y: &[String]| x.iter().find(|l| !y.contains(l)).map(|l| l.chars().take(400).collect::<String>());
    (a != b).then(|| format!("\n  maître : {:?}\n  copie  : {:?}", only(a, b), only(b, a)))
}

fn seeds(default: u64) -> std::ops::RangeInclusive<u64> {
    let var = |k: &str| std::env::var(k).ok().and_then(|v| v.parse().ok());
    var("URING_SEED_FROM").unwrap_or(1)..=var("URING_SEEDS").unwrap_or(default)
}

/// Maître, réplica, et chacun relu depuis ses fichiers : même contenu après un trafic de
/// toutes les commandes d'écriture, bloquantes comprises, avec réécritures, coupures du lien
/// (reprise partielle ou dump), écritures disque partielles et horloges décalées.
#[test]
fn every_write_command_converges_on_replica_and_disk() {
    for seed in seeds(12) {
        let dir = test_dir("aof-converge");
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let cfg = Config {
            max_conn: 16,
            reserved: 1,
            repl_backlog: if seed % 3 == 0 { 2_000 } else { 64 << 20 },
            batch_cmds: 1 + rng.below(40) as usize,
            prefetch: 1 + rng.below(16) as usize,
            job_budget: 1 + rng.below(6) as usize,
            ..Config::default()
        };
        let mut net = Net::with_dirs(cfg.clone(), 2, &dir);
        for i in 0..2 {
            let ncfg = Config { dir: Some(p(&dir.join(format!("n{i}"))).into()), ..cfg.clone() };
            net.n[i] = fake_with_aof(&dir.join(format!("aof{i}")), ncfg);
            net.n[i].journal_write_max = (rng.below(2) == 0).then(|| 1 + rng.below(3_000) as usize);
        }
        // Le seuil des grandes valeurs de `maxmemory`, sans limite, une graine sur deux.
        crate::exec::set_strict(seed % 2 == 0);
        let mut wall = 1_000_000u64;
        net.n[0].wall = Some(wall);
        net.n[1].wall = Some(if seed % 2 == 0 { wall + 3600 } else { wall - 900 });
        let conns: Vec<Slot> = (0..3).map(|_| net.n[0].connect()).collect();
        let blocked: Vec<Slot> = (0..2).map(|_| net.n[0].connect()).collect();
        let admin = net.n[0].connect();
        for round in 0..60 {
            if round == 3 {
                net.n[0].send(admin, b"REPLICATE 127.0.0.1 7001\r\n");
            }
            for &c in &conns {
                for _ in 0..rng.below(14) {
                    let cmd = any_write(&mut rng, wall);
                    net.n[0].send(c, &resp(&cmd));
                }
            }
            for &c in &blocked {
                if rng.below(3) == 0 {
                    let t = BLOCKING[rng.below(BLOCKING.len() as u64) as usize];
                    let cmd = fill(&mut rng, t, wall);
                    net.n[0].send(c, &resp(&cmd));
                }
            }
            match rng.below(24) {
                0 => net.n[0].send(admin, b"BGREWRITEAOF\r\n"),
                1 | 2 => net.cut(),
                3..=6 => net.second(),
                7 => drop(net.n[0].core.art.evict_expired()),
                8 => drop(net.n[1].core.art.evict_expired()),
                _ => {}
            }
            for _ in 0..1 + rng.below(4) {
                net.step();
            }
            wall += rng.below(3) / 2;
            net.n[0].wall = Some(wall);
            // En chemin aussi : une suppression plus tard cacherait l'écart.
            if round % 5 == 4 {
                net.second();
                net.settle_all();
                net.second();
                net.settle_all();
                let now = net.n[0].core.art.now;
                net.n[1].core.art.set_now(now);
                let (a, b) = (full_state(&mut net.n[0].core.art), full_state(&mut net.n[1].core.art));
                if let Some(d) = first_difference(&a, &b) {
                    panic!("graine {seed}, tour {round}, réplica :{d}");
                }
            }
        }
        for _ in 0..4 {
            net.second();
            net.settle_all();
        }
        let info = Net::cmd(&mut net.n[0], admin, b"INFO\r\n");
        assert_eq!(info_field(&info, "connected_replicas").as_deref(), Some("1"), "graine {seed} : {info}");
        let now = net.n[0].core.art.now;
        let want = full_state(&mut net.n[0].core.art);
        net.n[1].core.art.set_now(now);
        let replica = full_state(&mut net.n[1].core.art);
        if let Some(d) = first_difference(&want, &replica) {
            panic!("graine {seed}, réplica :{d}");
        }
        for i in 0..2 {
            assert_eq!(net.n[i].core.aof_pending(), 0);
            let mut back = OxidArt::new();
            aof::recover(&mut back, p(&dir.join(format!("aof{i}"))), crate::exec::aof::Damaged::Refuse).unwrap().unwrap();
            back.set_now(now);
            if let Some(d) = first_difference(&want, &full_state(&mut back)) {
                panic!("graine {seed}, fichiers du nœud {i} :{d}");
            }
        }
        drop(net);
        let _ = std::fs::remove_dir_all(&dir);
    }
    crate::exec::set_strict(false);
}

/// DET2 pour toutes les commandes : une clé expirée est une clé absente, que l'évicteur soit
/// passé ou non. Même réponse, même état.
#[test]
fn expired_keys_are_absent_for_every_command() {
    use crate::exec::jobs::{FlushJob, Step, UnlinkJob};
    use radixox_lib::cmd::{Cmd, Parse};
    fn run(art: &mut OxidArt, raw: &[u8]) -> String {
        let (mut client, mut out) = (Client::accept(), Vec::new());
        client.authed = true;
        let Parse::Done(cmd, _) = Cmd::parse(raw) else { panic!("commande de test") };
        match execute_into(cmd, art, &mut client, &mut out) {
            Executed::Done => {}
            Executed::Runtime(Cmd::Unlink(keys)) => {
                let mut job = UnlinkJob::start(art, &keys);
                while job.step(art, usize::MAX) == Step::More {}
                out = format!(":{}\r\n", job.count()).into_bytes();
            }
            Executed::Runtime(Cmd::FlushDb) => {
                let mut job = FlushJob::start(art);
                while job.step(art, usize::MAX) == Step::More {}
            }
            Executed::Runtime(_) => panic!("commande inattendue"),
        }
        String::from_utf8_lossy(&out).into()
    }
    for seed in seeds(60) {
        let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
        let (mut a, mut b) = (OxidArt::new(), OxidArt::new());
        let mut now = 1_000_000;
        for i in 0..600 {
            now += rng.below(5) / 3;
            a.set_now(now);
            b.set_now(now);
            for _ in 0..6 {
                a.evict_expired();
            }
            let cmd = any_write(&mut rng, now);
            // tirage au hasard : l'ordre interne des membres peut différer
            if cmd[0] == "SPOP" {
                continue;
            }
            let raw = resp(&cmd);
            let (ra, rb) = (run(&mut a, &raw), run(&mut b, &raw));
            if !matches!(cmd[0].as_str(), "SMEMBERS" | "HGETALL") {
                assert_eq!(ra, rb, "graine {seed}, commande {i} : {cmd:?}");
            }
        }
        if let Some(d) = first_difference(&full_state(&mut a), &full_state(&mut b)) {
            panic!("graine {seed} :{d}");
        }
    }
}

// ── Journal abîmé : coupure ou corruption (bug 21, DURABILITY_DESIGN.md §9) ──

use crate::exec::aof::{Damaged, Manifest};
use crate::exec::journal::Cursor;

const SEG: &str = "journal.1.rxj";

/// Écrit `n` blocs `SET k<i> <i>` ; chacun est durable avant le suivant si `synced`.
fn numbered(b: &mut Bench, n: usize, synced: bool) -> Vec<(u64, u64)> {
    let mut at = Vec::new();
    for i in 0..n {
        let start = b.s.cursor().offset;
        b.push(&format!("SET k{i} {i}"));
        at.push((start, b.s.cursor().offset));
        if synced {
            b.w.tick();
        }
        b.drive(0);
    }
    at
}

fn keys(art: &mut OxidArt) -> usize {
    state(art).len()
}

fn reload(dir: &std::path::Path, damaged: Damaged) -> Result<(usize, aof::Resume), String> {
    let mut art = OxidArt::new();
    let res = aof::recover(&mut art, p(dir), damaged).map_err(|e| e.to_string())?.expect("manifeste");
    Ok((keys(&mut art), res))
}

fn flip(path: &std::path::Path, at: u64) {
    let f = std::fs::File::options().read(true).write(true).open(path).unwrap();
    let mut b = [0];
    crate::fs::pread_full(&f, &mut b, at).unwrap();
    crate::fs::pwrite_all(&f, &[b[0] ^ 1], at).unwrap();
}

/// Les `n` premiers octets du segment, sans sa préallocation.
fn head_of(path: &std::path::Path, n: usize) -> Vec<u8> {
    let mut d = vec![0; n];
    let got = crate::fs::pread_full(std::fs::File::open(path).unwrap(), &mut d, 0).unwrap();
    d.truncate(got);
    d
}

/// Segment dont le début est `d`, suivi d'une préallocation vide (un trou).
fn put_segment(path: &std::path::Path, d: &[u8]) {
    std::fs::write(path, d).unwrap();
    std::fs::File::options().write(true).open(path).unwrap().set_len(d.len() as u64 + aof::PREALLOC).unwrap();
}

/// Un octet abîmé dans ce que le disque avait confirmé : refus par défaut, sans rien toucher ;
/// `force` rend l'état d'avant, la fin est gardée à part et le serveur suivant repart propre.
#[test]
fn damage_in_the_durable_part_refuses_to_start() {
    let mut b = Bench::new("aof-corrupt");
    let at = numbered(&mut b, 6, true);
    let seg = b.dir.join(SEG);
    flip(&seg, at[2].0 + 50);
    let end = at[5].1 as usize;
    let (before, len) = (head_of(&seg, end), std::fs::metadata(&seg).unwrap().len());
    for d in [Damaged::Refuse, Damaged::Unsynced] {
        let e = reload(&b.dir, d).unwrap_err();
        assert!(e.contains("corruption"), "{e}");
        assert!(head_of(&seg, end) == before && std::fs::metadata(&seg).unwrap().len() == len, "fichier intact");
    }
    let (n, res) = reload(&b.dir, Damaged::Force).unwrap();
    assert_eq!((n, res.tail_end), (2, at[2].0));
    let copy = b.dir.join(format!("{SEG}.damaged-{}", at[2].0));
    assert!(std::fs::read(&copy).unwrap() == before[at[2].0 as usize..]);
    aof::remove_unlisted(p(&b.dir), &res.manifest).unwrap();
    assert!(copy.exists(), "la copie n'est pas à supprimer");
    assert_eq!(reload(&b.dir, Damaged::Refuse).unwrap().0, 2);
    let _ = std::fs::remove_dir_all(&b.dir);
}

/// Les mêmes dégâts sans fsync depuis : la coupure normale d'`everysec` (un bloc perdu, les
/// suivants arrivés), même quand le bloc perdu n'est que des zéros.
#[test]
fn damage_after_the_last_fsync_is_a_normal_cut() {
    for zeros in [false, true] {
        let mut b = Bench::new("aof-unsynced");
        let at = numbered(&mut b, 6, false);
        let seg = b.dir.join(SEG);
        if zeros {
            let mut d = head_of(&seg, at[5].1 as usize);
            d[at[2].0 as usize..at[2].1 as usize].fill(0);
            put_segment(&seg, &d);
        } else {
            flip(&seg, at[2].0 + 50);
        }
        assert!(reload(&b.dir, Damaged::Refuse).is_err());
        let (n, res) = reload(&b.dir, Damaged::Unsynced).unwrap();
        assert_eq!((n, res.tail_end), (2, at[2].0));
        assert!(b.dir.join(format!("{SEG}.damaged-{}", at[2].0)).exists());
        let _ = std::fs::remove_dir_all(&b.dir);
    }
}

/// Réplica : ses blocs sont ceux de la source, « durable » y parle du disque de la source.
/// Promu, seuls ceux qu'il a écrits depuis comptent.
#[test]
fn blocks_of_the_source_prove_nothing_about_this_disk() {
    let mut b = Bench::new("aof-follow-cut");
    let at = numbered(&mut b, 6, true);
    let m = Manifest::read(p(&b.dir)).unwrap().unwrap();
    flip(&b.dir.join(SEG), at[2].0 + 50);
    let image = head_of(&b.dir.join(SEG), at[5].1 as usize);
    for (follow, local_from, accepted) in
        [(Some([7; 20]), 0, true), (None, at[5].1, true), (None, at[5].0, false), (None, 0, false)]
    {
        put_segment(&b.dir.join(SEG), &image);
        Manifest { follow, local_from, ..m.clone() }.write(p(&b.dir)).unwrap();
        let got = reload(&b.dir, Damaged::Unsynced);
        assert_eq!(got.is_ok(), accepted, "follow {follow:?}, local {local_from}");
    }
    // La promotion pose la marque.
    let end = b.s.cursor().offset;
    b.w.set_follow(None, end);
    b.drive(0);
    assert_eq!(Manifest::read(p(&b.dir)).unwrap().unwrap().local_from, end);
    let _ = std::fs::remove_dir_all(&b.dir);
}

/// Un client range l'image d'un bloc « durable jusqu'au bout » dans une valeur : pas une preuve.
#[test]
fn block_image_inside_a_value_is_not_a_proof() {
    let mut fake = Stream::new(Cursor { seq: 90, offset: 5_000, now: 1 });
    fake.durable = 1 << 40;
    fake.push(1, b"SET x 1\r\n");
    fake.end_turn();
    let image = fake.closed.pop_front().unwrap();
    let mut b = Bench::new("aof-image");
    numbered(&mut b, 2, false);
    let cut = b.s.cursor().offset;
    let mut set = format!("*3\r\n$3\r\nSET\r\n$1\r\nv\r\n${}\r\n", image.len()).into_bytes();
    set.extend_from_slice(&image);
    set.extend_from_slice(b"\r\n");
    b.s.push(1, &set);
    b.s.end_turn();
    b.drive(0);
    // Le bloc de la valeur lui-même : son contenu est alors fouillé.
    flip(&b.dir.join(SEG), cut + 50);
    assert_eq!(reload(&b.dir, Damaged::Unsynced).unwrap().0, 2);
    let _ = std::fs::remove_dir_all(&b.dir);
}

/// Un segment qui n'est pas le dernier était durable en entier : refus, et `force` garde les
/// suivants sous un autre nom.
#[test]
fn force_keeps_the_segments_it_drops() {
    let mut b = Bench::new("aof-force-middle");
    let at = numbered(&mut b, 4, true);
    let next = "journal.2.rxj";
    let mut m = Manifest::read(p(&b.dir)).unwrap().unwrap();
    b.push("SET later 1");
    b.drive(0);
    let (cut, end) = (at[3].1 as usize, b.s.cursor().offset as usize);
    let all = head_of(&b.dir.join(SEG), end);
    std::fs::write(b.dir.join(SEG), &all[..cut]).unwrap();
    std::fs::write(b.dir.join(next), &all[cut..end]).unwrap();
    m.incrs.push(next.into());
    m.write(p(&b.dir)).unwrap();
    flip(&b.dir.join(SEG), at[1].0 + 50);
    assert!(reload(&b.dir, Damaged::Unsynced).unwrap_err().contains("corruption"));
    let (n, res) = reload(&b.dir, Damaged::Force).unwrap();
    assert_eq!((n, res.manifest.incrs.as_slice()), (1, &[SEG.to_string()][..]));
    aof::remove_unlisted(p(&b.dir), &res.manifest).unwrap();
    assert!(!b.dir.join(next).exists());
    assert!(std::fs::read(b.dir.join(format!("{next}.damaged-0"))).unwrap() == all[cut..end]);
    assert_eq!(reload(&b.dir, Damaged::Refuse).unwrap().0, 1);
    let _ = std::fs::remove_dir_all(&b.dir);
}

/// Coupure de courant au hasard : ce qui était fsyncé reste, chaque page d'après garde ou non son
/// contenu. Jamais prise pour une corruption, rien de durable ne manque, et l'état est un préfixe.
/// L'inverse : un octet changé dans ce qu'un bloc suivant dit durable est toujours refusé.
#[test]
fn power_cuts_are_never_taken_for_corruption() {
    const PAGE: usize = 4096;
    let (mut holes, mut refused) = (0, 0);
    for seed in 1..=150u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut b = Bench::new("aof-power");
        let mut ends = vec![0];
        let mut claims = Vec::new();
        let mut on_disk = Vec::new();
        for i in 0..5 + rng.below(20) {
            claims.push((b.s.cursor().offset, b.s.durable));
            let v = "x".repeat(rng.below(3 * PAGE as u64) as usize + 1);
            b.push(&format!("SET k{i} {v}"));
            ends.push(b.s.cursor().offset);
            let synced = b.w.durable;
            if rng.below(3) == 0 {
                b.w.tick();
            }
            b.drive(0);
            if b.w.durable > synced {
                on_disk = head_of(&b.dir.join(SEG), b.w.durable as usize);
            }
        }
        let durable = b.w.durable as usize;
        let end = b.s.cursor().offset as usize;
        let written = head_of(&b.dir.join(SEG), end);
        let mut image = vec![0; written.len()];
        image[..on_disk.len()].copy_from_slice(&on_disk);
        for page in (0..end).step_by(PAGE) {
            if rng.below(3) > 0 {
                let to = (page + PAGE).min(end);
                image[page..to].copy_from_slice(&written[page..to]);
            }
        }
        put_segment(&b.dir.join(SEG), &image);
        let (n, res) = reload(&b.dir, Damaged::Unsynced).unwrap_or_else(|e| panic!("graine {seed} : {e}"));
        assert!(res.cursor.offset as usize >= durable, "graine {seed} : du durable manque");
        assert_eq!(ends[n], res.cursor.offset, "graine {seed} : préfixe exact");
        holes += usize::from((res.cursor.offset as usize) < end);
        // Corruption.
        let proven = claims.iter().map(|c| c.1).max().unwrap();
        if proven > 0 {
            put_segment(&b.dir.join(SEG), &written);
            flip(&b.dir.join(SEG), rng.below(proven));
            let e = reload(&b.dir, Damaged::Unsynced).expect_err("corruption acceptée");
            assert!(e.contains("corruption"), "graine {seed} : {e}");
            refused += 1;
        }
        let _ = std::fs::remove_dir_all(&b.dir);
    }
    assert!(holes > 30 && refused > 30, "{holes} coupures avec perte, {refused} corruptions : le test ne prouve rien");
}

