//! Réplication de bout en bout (DURABILITY_DESIGN.md §12, test 7) : deux
//! processus, le primaire pousse vers le réplica. Comparaison par
//! `DEBUG DIGEST <at>` (condensé du contenu à une même date) une fois que le
//! réplica a appliqué le dernier bloc du primaire.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod common;
use common::SpawnTied;
use std::sync::LazyLock;

static PRIMARY: LazyLock<u16> = LazyLock::new(common::free_port);
static REPLICA: LazyLock<u16> = LazyLock::new(common::free_port);
static PRIMARY_AOF: LazyLock<u16> = LazyLock::new(common::free_port);
static REPLICA_2: LazyLock<u16> = LazyLock::new(common::free_port);

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(port: u16, dir: &Path, env: &[(&str, &str)]) -> Server {
    let child = Command::new(common::server_bin())
        .env("RADIXOX_PORT", port.to_string())
        .env("RADIXOX_DIR", dir)
        .env("RADIXOX_SAVE", "")
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_tied()
        .expect("spawn radixox");
    for _ in 0..1200 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Server(child);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("radixox n'a pas démarré sur {port}");
}

fn test_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("radixox-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn info(con: &mut redis::Connection) -> String {
    redis::cmd("INFO").query(con).unwrap()
}

fn field(info: &str, name: &str) -> Option<String> {
    info.lines().find_map(|l| l.strip_prefix(&format!("{name}:")).map(|v| v.trim().to_string()))
}

/// Millisecondes, l'unité de `DEBUG DIGEST <at>`.
fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

fn digest(port: u16, at: u64) -> String {
    let mut con = common::conn(port);
    redis::cmd("DEBUG").arg("DIGEST").arg(at).query(&mut con).unwrap()
}

/// Attend que le réplica ait appliqué le dernier bloc du primaire et que le
/// lien soit en ligne ; rend ce `seq`.
fn wait_caught_up(primary: u16, replica: u16, within: Duration) -> u64 {
    let end = Instant::now() + within;
    let (mut p, mut r) = (common::conn(primary), common::conn(replica));
    loop {
        let (pi, ri) = (info(&mut p), info(&mut r));
        let pseq = field(&pi, "repl_seq");
        if field(&pi, "connected_replicas").as_deref() == Some("1")
            && field(&ri, "master_link_status").as_deref() == Some("up")
            && pseq.is_some()
            && pseq == field(&ri, "repl_seq")
        {
            return pseq.unwrap().parse().unwrap();
        }
        assert!(Instant::now() < end, "réplica pas à jour :\n{pi}\n---\n{ri}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Écrivain : SET, INCR, HSET, SADD, DEL, EXPIRE sur un jeu de clés partagé,
/// en pipelines, jusqu'à `stop`.
fn writer(port: u16, t: u64, stop: Arc<AtomicBool>) -> u64 {
    let mut con = common::conn(port);
    let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ t;
    let mut n = 0;
    while !stop.load(Ordering::Relaxed) {
        let mut pipe = redis::pipe();
        for _ in 0..50 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let k = format!("k{}", rng % 2000);
            match rng % 7 {
                0 | 1 => pipe.cmd("SET").arg(&k).arg(rng % 1000).ignore(),
                2 => pipe.cmd("INCR").arg(format!("ctr{}", rng % 10)).ignore(),
                3 => pipe.cmd("HSET").arg(format!("h{}", rng % 50)).arg(&k).arg(rng % 7).ignore(),
                4 => pipe.cmd("SADD").arg(format!("s{}", rng % 50)).arg(&k).ignore(),
                5 => pipe.cmd("DEL").arg(&k).ignore(),
                _ => pipe.cmd("SET").arg(&k).arg("ttl").arg("EX").arg(1 + rng % 3).ignore(),
            };
        }
        if pipe.query::<()>(&mut con).is_err() {
            break;
        }
        n += 50;
    }
    n
}

fn load_keys(port: u16, n: u64) {
    let mut con = common::conn(port);
    for chunk in (0..n).collect::<Vec<_>>().chunks(5000) {
        let mut pipe = redis::pipe();
        for i in chunk {
            pipe.cmd("SET").arg(format!("big:{i}")).arg(format!("{i:0>64}")).ignore();
        }
        pipe.query::<()>(&mut con).unwrap();
    }
}

/// Primaire sous charge, réplica tué (`kill -9`) et relancé plusieurs fois :
/// il repart d'une synchronisation complète (dump de plusieurs Mo, envoyé en
/// morceaux) et rattrape ; à la fin, même condensé que le primaire.
#[test]
fn replica_survives_kill9_and_converges() {
    let (pdir, rdir) = (test_dir("repl-p"), test_dir("repl-r"));
    let mut replica = start(*REPLICA, &rdir, &[]);
    let target = format!("127.0.0.1:{}", *REPLICA);
    let _primary = start(*PRIMARY, &pdir, &[("RADIXOX_REPLICATE", &target)]);
    // ~13 Mo de dump : plusieurs RXLOAD DATA.
    load_keys(*PRIMARY, 150_000);
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..3)
        .map(|t| {
            let stop = stop.clone();
            std::thread::spawn(move || writer(*PRIMARY, t, stop))
        })
        .collect();
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..3 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        std::thread::sleep(Duration::from_millis(300 + rng % 700));
        // SAFETY: pid de notre enfant.
        unsafe { libc::kill(replica.0.id() as i32, libc::SIGKILL) };
        let _ = replica.0.wait();
        drop(replica);
        replica = start(*REPLICA, &rdir, &[]);
    }
    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);
    let written: u64 = writers.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(written > 0);
    wait_caught_up(*PRIMARY, *REPLICA, Duration::from_secs(20));
    let at = unix_now();
    assert_eq!(digest(*PRIMARY, at), digest(*REPLICA, at));
    // WAIT : la dernière écriture de la connexion est acquittée par le réplica.
    let mut p = common::conn(*PRIMARY);
    redis::cmd("SET").arg("waited").arg(1).query::<()>(&mut p).unwrap();
    let n: u64 = redis::cmd("WAIT").arg(1).arg(2000).query(&mut p).unwrap();
    assert_eq!(n, 1);
    // Le réplica refuse les écritures, sert les lectures.
    let mut r = common::conn(*REPLICA);
    let err = redis::cmd("SET").arg("x").arg(1).query::<()>(&mut r).unwrap_err();
    assert!(err.to_string().contains("read only replica"), "{err}");
    let v: String = redis::cmd("GET").arg("big:42").query(&mut r).unwrap();
    assert_eq!(v, format!("{:0>64}", 42));
    let pi = info(&mut common::conn(*PRIMARY));
    // Une synchronisation au départ, au moins une après les coupures (un
    // réplica tué avant que le lien ne revienne n'en demande pas).
    assert!(field(&pi, "sync_full").unwrap().parse::<u64>().unwrap() >= 2, "{pi}");
    assert_eq!(field(&pi, "replica0").map(|l| l.ends_with("lag_bytes=0")), Some(true), "{pi}");
    drop(replica);
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// Coupure courte du lien (le réplica reste vivant) : reprise partielle dans
/// le backlog, pas de nouveau dump.
#[test]
fn link_cut_resumes_from_backlog() {
    let (pdir, rdir) = (test_dir("repl-cut-p"), test_dir("repl-cut-r"));
    let _replica = start(*REPLICA_2, &rdir, &[]);
    let primary = start(*PRIMARY, &pdir, &[]);
    let mut p = common::conn(*PRIMARY);
    redis::cmd("SET").arg("a").arg(1).query::<()>(&mut p).unwrap();
    redis::cmd("REPLICATE").arg("127.0.0.1").arg(*REPLICA_2).query::<()>(&mut p).unwrap();
    wait_caught_up(*PRIMARY, *REPLICA_2, Duration::from_secs(10));
    // Lien coupé (la cible retirée puis remise), écritures entre-temps.
    redis::cmd("REPLICATE").arg("STOP").arg("127.0.0.1").arg(*REPLICA_2).query::<()>(&mut p).unwrap();
    for i in 0..100 {
        redis::cmd("SET").arg(format!("k{i}")).arg(i).query::<()>(&mut p).unwrap();
    }
    redis::cmd("REPLICATE").arg("127.0.0.1").arg(*REPLICA_2).query::<()>(&mut p).unwrap();
    wait_caught_up(*PRIMARY, *REPLICA_2, Duration::from_secs(10));
    let pi = info(&mut p);
    assert_eq!(field(&pi, "sync_full").as_deref(), Some("1"), "{pi}");
    assert_eq!(field(&pi, "sync_partial_ok").as_deref(), Some("1"), "{pi}");
    let at = unix_now();
    assert_eq!(digest(*PRIMARY, at), digest(*REPLICA_2, at));
    drop(primary);
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// Primaire avec AOF tué et relancé : nouvelle histoire, le réplica est
/// resynchronisé sur l'état relu des fichiers. Puis promotion du réplica :
/// écritures acceptées, l'ancien primaire est refusé.
#[test]
fn primary_restart_then_promotion() {
    let (pdir, rdir) = (test_dir("repl-aof-p"), test_dir("repl-aof-r"));
    let _replica = start(*REPLICA, &rdir, &[]);
    let target = format!("127.0.0.1:{}", *REPLICA);
    let env = [("RADIXOX_APPENDONLY", "yes"), ("RADIXOX_REPLICATE", target.as_str())];
    let mut primary = start(*PRIMARY_AOF, &pdir, &env);
    load_keys(*PRIMARY_AOF, 20_000);
    let mut p = common::conn(*PRIMARY_AOF);
    redis::cmd("SET").arg("px:avant").arg(1).arg("PX").arg(600_123).query::<()>(&mut p).unwrap();
    let px_before: i64 = redis::cmd("PEXPIRETIME").arg("px:avant").query(&mut p).unwrap();
    wait_caught_up(*PRIMARY_AOF, *REPLICA, Duration::from_secs(10));
    let before = field(&info(&mut common::conn(*REPLICA)), "master_replid").unwrap();
    // SAFETY: pid de notre enfant.
    unsafe { libc::kill(primary.0.id() as i32, libc::SIGKILL) };
    let _ = primary.0.wait();
    drop(primary);
    let _primary = start(*PRIMARY_AOF, &pdir, &env);
    let mut p = common::conn(*PRIMARY_AOF);
    redis::cmd("SET").arg("after").arg("restart").query::<()>(&mut p).unwrap();
    wait_caught_up(*PRIMARY_AOF, *REPLICA, Duration::from_secs(10));
    let mut r = common::conn(*REPLICA);
    assert_ne!(field(&info(&mut r), "master_replid").unwrap(), before, "nouvelle histoire après redémarrage");
    let at = unix_now();
    assert_eq!(digest(*PRIMARY_AOF, at), digest(*REPLICA, at));
    // Échéances en millisecondes : les mêmes par le journal rejoué, le dump et le flux.
    redis::cmd("SET").arg("px:flux").arg(1).arg("PX").arg(600_321).query::<()>(&mut p).unwrap();
    wait_caught_up(*PRIMARY_AOF, *REPLICA, Duration::from_secs(10));
    let expiry = |c: &mut redis::Connection, k: &str| -> i64 { redis::cmd("PEXPIRETIME").arg(k).query(c).unwrap() };
    assert_eq!(expiry(&mut p, "px:avant"), px_before);
    for k in ["px:avant", "px:flux"] {
        assert_eq!(expiry(&mut r, k), expiry(&mut p, k), "{k}");
    }
    // Promotion.
    redis::cmd("REPLICAOF").arg("NO").arg("ONE").query::<()>(&mut r).unwrap();
    redis::cmd("SET").arg("promoted").arg(1).query::<()>(&mut r).unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    let pi = info(&mut p);
    assert_eq!(field(&pi, "connected_replicas").as_deref(), Some("0"), "{pi}");
    let v: String = redis::cmd("GET").arg("promoted").query(&mut r).unwrap();
    assert_eq!(v, "1", "le promu n'a pas été écrasé par l'ancien primaire");
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// Réplica avec AOF tué (`kill -9`) sous charge : relancé sur ses fichiers,
/// il revient en réplica (lecture seule tout de suite) et reprend dans le
/// backlog du primaire, sans nouveau dump.
#[test]
fn replica_with_aof_resumes_after_kill9() {
    let (pdir, rdir) = (test_dir("repl-raof-p"), test_dir("repl-raof-r"));
    let renv = [("RADIXOX_APPENDONLY", "yes")];
    let mut replica = start(*REPLICA, &rdir, &renv);
    let target = format!("127.0.0.1:{}", *REPLICA);
    let _primary = start(*PRIMARY, &pdir, &[("RADIXOX_REPLICATE", &target)]);
    load_keys(*PRIMARY, 20_000);
    wait_caught_up(*PRIMARY, *REPLICA, Duration::from_secs(10));
    let stop = Arc::new(AtomicBool::new(false));
    let w = {
        let stop = stop.clone();
        std::thread::spawn(move || writer(*PRIMARY, 7, stop))
    };
    std::thread::sleep(Duration::from_millis(400));
    // SAFETY: pid de notre enfant.
    unsafe { libc::kill(replica.0.id() as i32, libc::SIGKILL) };
    let _ = replica.0.wait();
    drop(replica);
    let replica = start(*REPLICA, &rdir, &renv);
    let mut r = common::conn(*REPLICA);
    assert_eq!(field(&info(&mut r), "role").as_deref(), Some("replica"));
    let err = redis::cmd("SET").arg("x").arg(1).query::<()>(&mut r).unwrap_err();
    assert!(err.to_string().contains("read only replica"), "{err}");
    std::thread::sleep(Duration::from_millis(400));
    stop.store(true, Ordering::Relaxed);
    w.join().unwrap();
    wait_caught_up(*PRIMARY, *REPLICA, Duration::from_secs(10));
    let at = unix_now();
    assert_eq!(digest(*PRIMARY, at), digest(*REPLICA, at));
    let pi = info(&mut common::conn(*PRIMARY));
    assert_eq!(field(&pi, "sync_full").as_deref(), Some("1"), "{pi}");
    assert_eq!(field(&pi, "sync_partial_ok").as_deref(), Some("1"), "{pi}");
    drop(replica);
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// Chaîne de trois processus : primaire → réplica (avec AOF) → réplica.
#[test]
fn chain_of_three_converges() {
    let (pdir, mdir, rdir) = (test_dir("repl-c-p"), test_dir("repl-c-m"), test_dir("repl-c-r"));
    let _leaf = start(*REPLICA_2, &rdir, &[]);
    let leaf_target = format!("127.0.0.1:{}", *REPLICA_2);
    let _middle = start(*REPLICA, &mdir, &[("RADIXOX_APPENDONLY", "yes"), ("RADIXOX_REPLICATE", &leaf_target)]);
    let target = format!("127.0.0.1:{}", *REPLICA);
    let _primary = start(*PRIMARY, &pdir, &[("RADIXOX_REPLICATE", &target)]);
    load_keys(*PRIMARY, 20_000);
    let stop = Arc::new(AtomicBool::new(false));
    let w = {
        let stop = stop.clone();
        std::thread::spawn(move || writer(*PRIMARY, 9, stop))
    };
    std::thread::sleep(Duration::from_millis(800));
    stop.store(true, Ordering::Relaxed);
    w.join().unwrap();
    wait_caught_up(*PRIMARY, *REPLICA, Duration::from_secs(10));
    wait_caught_up(*REPLICA, *REPLICA_2, Duration::from_secs(10));
    let at = unix_now();
    let d = digest(*PRIMARY, at);
    assert_eq!(digest(*REPLICA, at), d);
    assert_eq!(digest(*REPLICA_2, at), d);
    let mut leaf = common::conn(*REPLICA_2);
    let p = field(&info(&mut common::conn(*PRIMARY)), "replid");
    assert_eq!(field(&info(&mut leaf), "master_replid"), p, "le bout suit l'histoire du primaire");
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&mdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// Bascule de bout en bout : primaire tué, un réplica promu, l'autre le suit sans dump ;
/// l'ancien primaire relancé, toujours configuré, est refusé par les deux, puis repris comme
/// réplica par le nouveau. Un réplica relancé (sans AOF) se souvient de l'époque.
#[test]
fn failover_patches_the_other_replica_and_fences_the_old_primary() {
    let ports: Vec<u16> = (0..3).map(|_| common::free_port()).collect();
    let dirs: Vec<PathBuf> = (0..3).map(|i| test_dir(&format!("repl-fo{i}"))).collect();
    let (old, new, other) = (ports[0], ports[1], ports[2]);
    let targets = format!("127.0.0.1:{new},127.0.0.1:{other}");
    let env = [("RADIXOX_REPLICATE", targets.as_str())];
    let _new = start(new, &dirs[1], &[]);
    let replica = start(other, &dirs[2], &[]);
    let primary = start(old, &dirs[0], &env);
    load_keys(old, 20_000);
    let until = |what: &str, ok: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(15);
        while !ok() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let get = |port: u16, name: &str| field(&info(&mut common::conn(port)), name);
    until("synchronisés", &mut || {
        let seq = get(old, "repl_seq");
        [new, other].iter().all(|&p| get(p, "role").as_deref() == Some("replica") && get(p, "repl_seq") == seq)
    });
    drop(primary);
    let mut n = common::conn(new);
    redis::cmd("REPLICAOF").arg("NO").arg("ONE").query::<()>(&mut n).unwrap();
    redis::cmd("SET").arg("promu").arg(1).query::<()>(&mut n).unwrap();
    redis::cmd("REPLICATE").arg("127.0.0.1").arg(other).query::<()>(&mut n).unwrap();
    wait_caught_up(new, other, Duration::from_secs(10));
    assert_eq!(get(new, "sync_full").as_deref(), Some("0"), "sans dump");
    assert_eq!(get(new, "sync_partial_ok").as_deref(), Some("1"));
    let at = unix_now();
    assert_eq!(digest(new, at), digest(other, at));
    // l'ancien primaire revient ; le réplica aussi est relancé, à vide
    drop(replica);
    let _replica = start(other, &dirs[2], &[]);
    let _old = start(old, &dirs[0], &env);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(get(old, "connected_replicas").as_deref(), Some("0"), "ancien primaire refusé");
    let v: i64 = redis::cmd("GET").arg("promu").query(&mut n).unwrap();
    assert_eq!(v, 1);
    redis::cmd("REPLICATE").arg("127.0.0.1").arg(old).query::<()>(&mut n).unwrap();
    until("ancien primaire repris", &mut || {
        let seq = get(new, "repl_seq");
        [old, other].iter().all(|&p| get(p, "role").as_deref() == Some("replica") && get(p, "repl_seq") == seq)
    });
    let at = unix_now();
    for p in [old, other] {
        assert_eq!(digest(p, at), digest(new, at));
    }
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Dump envoyé pendant que le primaire l'écrit, sous écritures : compressé en parallèle, brut,
/// et sous `maxmemory` (fichiers en `O_DIRECT`). Le journal du primaire dit que l'envoi a
/// commencé avant la fin de la save ; les deux serveurs finissent identiques.
#[test]
fn dump_is_sent_while_it_is_written() {
    let variants: [(&str, &[(&str, &str)]); 3] = [
        ("zstd", &[("RADIXOX_SAVE_PARALLEL", "yes")]),
        ("brut", &[("RADIXOX_SAVE_ZSTD", "0")]),
        ("direct", &[("RADIXOX_SAVE_PARALLEL", "yes"), ("RADIXOX_MAXMEMORY", "1gb")]),
    ];
    std::thread::scope(|s| {
        for (name, env) in variants {
            s.spawn(move || grow_variant(name, env));
        }
    });
}

fn grow_variant(name: &str, env: &[(&str, &str)]) {
    const KEYS: u64 = 30_000;
    const VALUE_WORDS: usize = 128;
    let (pport, rport) = (common::free_port(), common::free_port());
    let (pdir, rdir) = (test_dir(&format!("repl-grow-p-{name}")), test_dir(&format!("repl-grow-r-{name}")));
    let _replica = start(rport, &rdir, &[]);
    let log = pdir.join("stderr.log");
    let mut cmd = Command::new(common::server_bin());
    cmd.env("RADIXOX_PORT", pport.to_string()).env("RADIXOX_DIR", &pdir).env("RADIXOX_SAVE", "").envs(env.iter().copied());
    let child = cmd.stdout(Stdio::null()).stderr(std::fs::File::create(&log).unwrap()).spawn_tied().expect("spawn radixox");
    let _primary = Server(child);
    while std::net::TcpStream::connect(("127.0.0.1", pport)).is_err() {
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut p = common::conn(pport);
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    for from in (0..KEYS).step_by(1000) {
        let mut pipe = redis::pipe();
        for k in from..from + 1000 {
            let v: Vec<u8> = (0..VALUE_WORDS)
                .flat_map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x.to_le_bytes()
                })
                .collect();
            pipe.cmd("SET").arg(format!("big:{k}")).arg(v).ignore();
        }
        pipe.query::<()>(&mut p).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let w = {
        let stop = stop.clone();
        std::thread::spawn(move || writer(pport, 7, stop))
    };
    redis::cmd("REPLICATE").arg("127.0.0.1").arg(rport).query::<()>(&mut p).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    stop.store(true, Ordering::Relaxed);
    assert!(w.join().unwrap() > 0);
    wait_caught_up(pport, rport, Duration::from_secs(30));
    let at = unix_now();
    assert_eq!(digest(pport, at), digest(rport, at), "{name}");
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.contains("envoi du dump pendant sa création"), "{name} :\n{log}");
    assert_eq!(field(&info(&mut p), "sync_full").as_deref(), Some("1"), "{name} :\n{log}");
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// Primaire plein qui évince, réplica de même limite et de même politique : il n'évince rien
/// de lui-même, suit les `DEL` du primaire et finit identique. Sa mémoire reste sous la limite.
#[test]
fn only_the_primary_evicts() {
    std::thread::scope(|s| {
        for policy in ["allkeys-random", "volatile-ttl"] {
            s.spawn(move || evict_with_replica(policy));
        }
    });
}

fn evict_with_replica(policy: &str) {
    use redis::ConnectionLike;
    const LIMIT: u64 = 64 << 20;
    const KEYS: u64 = 150_000;
    let env = [("RADIXOX_MAXMEMORY", "64mb"), ("RADIXOX_MAXMEMORY_POLICY", policy)];
    let (pport, rport) = (common::free_port(), common::free_port());
    let (pdir, rdir) = (test_dir(&format!("repl-evict-p-{policy}")), test_dir(&format!("repl-evict-r-{policy}")));
    let _replica = start(rport, &rdir, &env);
    let _primary = start(pport, &pdir, &env);
    let (mut p, mut r) = (common::conn(pport), common::conn(rport));
    redis::cmd("REPLICATE").arg("127.0.0.1").arg(rport).query::<()>(&mut p).unwrap();
    let (mut peak, mut refused) = (0, 0);
    for from in (0..KEYS).step_by(500) {
        let mut pipe = redis::pipe();
        for k in from..from + 500 {
            pipe.cmd("SET").arg(format!("k{k}")).arg("v".repeat(100 + (k % 300) as usize)).arg("EX").arg(10_000 + k % 1000);
        }
        // un `-OOM` isolé est permis (éviction clé par clé de `volatile-ttl`)
        let got = p.req_packed_commands(&pipe.get_packed_pipeline(), 0, 500).unwrap();
        refused += got.iter().filter(|v| matches!(v, redis::Value::ServerError(_))).count();
        if from % 20_000 == 0 {
            peak = peak.max(field(&info(&mut r), "used_memory").unwrap().parse::<u64>().unwrap());
        }
    }
    // Le primaire évince encore un moment en fond : comparés sans bloc entre les deux condensés.
    let end = Instant::now() + Duration::from_secs(30);
    let same = loop {
        let seq = wait_caught_up(pport, rport, Duration::from_secs(30));
        let at = unix_now();
        let same = digest(pport, at) == digest(rport, at);
        if wait_caught_up(pport, rport, Duration::from_secs(30)) == seq {
            break same;
        }
        assert!(Instant::now() < end, "{policy} : le primaire évince sans fin");
    };
    let (pi, ri) = (info(&mut p), info(&mut r));
    assert!(same, "{policy}\n{pi}\n---\n{ri}");
    assert!(refused < KEYS as usize / 1000, "{policy} : {refused} écritures refusées");
    let evicted = |i: &str| field(i, "evicted_keys").unwrap().parse::<u64>().unwrap();
    assert!(evicted(&pi) > KEYS / 4, "{policy} : {pi}");
    assert_eq!(evicted(&ri), 0, "{policy} : {ri}");
    eprintln!("{policy} : pic du réplica {} Kio, primaire {:?}", peak >> 10, field(&pi, "used_memory"));
    assert!(peak <= LIMIT, "{policy} : {peak} octets sur le réplica");
    assert_eq!(field(&pi, "sync_full").as_deref(), Some("1"), "{pi}");
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}
