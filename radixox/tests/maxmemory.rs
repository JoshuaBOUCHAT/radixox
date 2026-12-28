//! `maxmemory` (MEMORY_ARCH.md §10.5) : borne du total, `-OOM` sur les écritures qui
//! grossissent, lectures et suppressions toujours servies, refus de démarrer sur des
//! données trop grosses ; éviction (politiques, collections, `CONFIG SET` à chaud), vue de
//! l'AOF et des réplicas.

mod common;
use common::SpawnTied;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MB: u64 = 1 << 20;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    /// Pic de mémoire anonyme du processus : `VmHWM` moins le résident fichier et partagé
    /// (le binaire, à peu près constant). Voit un dépassement passager, pas seulement l'état
    /// final.
    fn peak_anon(&self) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.0.id())).unwrap();
        let kb = |name: &str| -> u64 {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
                .unwrap()
        };
        (kb("VmHWM:") - kb("RssFile:") - kb("RssShmem:")) * 1024
    }
}

/// Serveur dans son propre dossier (pas de dump du dossier courant chargé par hasard).
fn spawn(port: u16, dir: &Path, env: &[(&str, &str)]) -> Server {
    std::thread::sleep(Duration::from_millis(150));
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
    let d = std::env::temp_dir().join(format!("radixox-maxmem-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn info(c: &mut redis::Connection) -> HashMap<String, String> {
    let s: String = redis::cmd("INFO").query(c).unwrap();
    s.lines().filter_map(|l| l.split_once(':')).map(|(k, v)| (k.to_string(), v.trim().to_string())).collect()
}

fn num(m: &HashMap<String, String>, k: &str) -> u64 {
    m[k].parse().unwrap()
}

/// L'éviction de fond a fini : deux relevés à 300 ms d'écart, mêmes évictions et même
/// estimation.
fn settle(c: &mut redis::Connection) -> HashMap<String, String> {
    let end = Instant::now() + Duration::from_secs(10);
    let mut prev = info(c);
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let m = info(c);
        if m["evicted_keys"] == prev["evicted_keys"] && m["mem_live_estimate"] == prev["mem_live_estimate"] {
            return m;
        }
        assert!(Instant::now() < end, "l'éviction ne s'arrête pas");
        prev = m;
    }
}

/// Bloc du pool (64 Kio) : grain de l'estimation des vivants sous `maxmemory` strict.
const POOL_BLOCK: u64 = 64 << 10;

/// Cible de l'éviction de fond : limite des données − 2 %.
fn target(m: &HashMap<String, String>) -> u64 {
    let limit = num(m, "maxmemory_data_limit");
    limit - limit / 50
}

/// L'éviction s'arrête à la cible, pas loin en dessous : elle voit ce qu'elle rend.
fn assert_not_over_evicted(m: &HashMap<String, String>) {
    let (live, target) = (num(m, "mem_live_estimate"), target(m));
    assert!(live * 10 >= target * 9, "sur-éviction : {live} o vivants pour une cible de {target} o");
}

/// `n` lots de 1 000 écritures pipelinées ; les `-OOM` sont comptés par `INFO`.
fn fill(c: &mut redis::Connection, batches: usize, mut write: impl FnMut(&mut redis::Pipeline, usize)) {
    for b in 0..batches {
        let mut p = redis::pipe();
        for i in 0..1000 {
            write(&mut p, b * 1000 + i);
        }
        // une réponse -OOM fait échouer le pipeline côté client
        let _ = p.query::<()>(c);
    }
}

#[test]
fn growth_is_refused_at_the_limit_reads_and_deletes_are_not() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("growth");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb")]);
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 1000];
    let (mut ok, mut oom) = (0, None);
    'fill: for batch in 0..200 {
        let mut p = redis::pipe();
        for i in 0..1000 {
            p.cmd("SET").arg(format!("k{}", batch * 1000 + i)).arg(&val);
        }
        let replies: Vec<redis::RedisResult<redis::Value>> = p
            .query::<Vec<redis::Value>>(&mut c)
            .map(|v| v.into_iter().map(Ok).collect())
            .unwrap_or_else(|e| vec![Err(e)]);
        for r in replies {
            match r {
                Ok(redis::Value::Okay) => ok += 1,
                Ok(redis::Value::ServerError(e)) => {
                    oom = Some(format!("{e:?}"));
                    break 'fill;
                }
                other => {
                    oom = Some(format!("{other:?}"));
                    break 'fill;
                }
            }
        }
    }
    let oom = oom.expect("la limite doit être atteinte avant 200 000 SET de 1 Ko");
    assert!(oom.contains("OOM"), "{oom}");
    assert!(ok > 10_000, "{ok} SET acceptés avant la limite");
    let m = info(&mut c);
    let used = num(&m, "used_memory");
    let rss = num(&m, "mem_rss_anon_bytes");
    assert!(used <= 48 * MB && rss <= 48 * MB, "registre {used} o, RSS {rss} o pour 48 Mo");
    assert!(server.peak_anon() <= 48 * MB, "pic {} o pour 48 Mo", server.peak_anon());
    assert!(num(&m, "oom_rejected_commands") >= 1);
    // Lectures et suppressions passent toujours.
    let v: Vec<u8> = redis::cmd("GET").arg("k1").query(&mut c).unwrap();
    assert_eq!(v, val);
    // Tout supprimer rend la place : un nouveau remplissage passe (le registre ne descend
    // qu'au rendu des pages, l'usage compte le réutilisable).
    for batch in 0..(ok / 1000 + 1) {
        let mut p = redis::pipe();
        for i in 0..1000 {
            p.cmd("DEL").arg(format!("k{}", batch * 1000 + i)).ignore();
        }
        p.query::<()>(&mut c).unwrap();
    }
    let mut again = 0;
    for i in 0..ok / 2 {
        match redis::cmd("SET").arg(format!("n{i}")).arg(&val).query::<()>(&mut c) {
            Ok(()) => again += 1,
            Err(_) => break,
        }
    }
    assert_eq!(again, ok / 2, "après suppression, la moitié du premier remplissage doit repasser");
    // CONFIG GET / SET.
    let got: Vec<String> = redis::cmd("CONFIG").arg("GET").arg("maxmemory").query(&mut c).unwrap();
    assert_eq!(got, vec!["maxmemory".to_string(), (48 * MB).to_string()]);
    let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg("0").query(&mut c).unwrap();
    let _: () = redis::cmd("SET").arg("after").arg(&val).query(&mut c).unwrap();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn startup_is_refused_when_the_data_does_not_fit() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("startup");
    let d = dir.to_str().unwrap();
    common::start_server_env(PORT, &[("RADIXOX_DIR", d)]);
    let mut c = common::conn(PORT);
    let val = vec![b'x'; 4096];
    for batch in 0..10 {
        let mut p = redis::pipe();
        for i in 0..1000 {
            p.cmd("SET").arg(format!("k{}", batch * 1000 + i)).arg(&val).ignore();
        }
        p.query::<()>(&mut c).unwrap();
    }
    let _ = redis::cmd("SHUTDOWN").arg("SAVE").query::<()>(&mut c);
    std::thread::sleep(Duration::from_millis(300));
    // ~40 Mo de données, limite de 24 Mo : le serveur refuse de démarrer.
    let mut child = Command::new(common::server_bin())
        .env("RADIXOX_PORT", common::free_port().to_string())
        .env("RADIXOX_SAVE", "")
        .env("RADIXOX_DIR", d)
        .env("RADIXOX_MAXMEMORY", "24mb")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn_tied()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "le serveur a démarré malgré des données trop grosses");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    let mut err = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut err).unwrap();
    assert!(err.contains("maxmemory"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `allkeys-random` : au-delà de la limite, des clés sont évincées au lieu de refuser ; la
/// mémoire reste sous `maxmemory`, et l'éviction s'arrête à sa cible au lieu de vider la
/// base. `volatile-ttl` sans aucune clé avec TTL : rien d'évinçable, `-OOM`.
#[test]
fn eviction_keeps_writes_going_under_the_limit() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("evict");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb"), ("RADIXOX_MAXMEMORY_POLICY", "allkeys-random")]);
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 1000];
    fill(&mut c, 150, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg(&val).ignore();
    });
    // après la fin de l'éviction de fond : sinon DBSIZE et INFO ne voient pas le même état
    let m = settle(&mut c);
    let oom = num(&m, "oom_rejected_commands");
    let ok = 150_000 - oom;
    let evicted = num(&m, "evicted_keys");
    assert!(evicted > 50_000, "{evicted} clés évincées");
    assert!(ok > 140_000, "{ok} acceptés, {oom} refusés");
    assert!(server.peak_anon() <= 48 * MB, "pic {} o pour 48 Mo", server.peak_anon());
    assert_not_over_evicted(&m);
    let dbsize: u64 = redis::cmd("DBSIZE").query(&mut c).unwrap();
    assert_eq!(dbsize, ok - evicted, "clés présentes = acceptées − évincées");
    // volatile-ttl : aucune clé n'a de TTL, rien n'est évinçable
    let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory-policy").arg("volatile-ttl").query(&mut c).unwrap();
    let mut refused = false;
    for i in 0..50_000 {
        if redis::cmd("SET").arg(format!("z{i}")).arg(&val).query::<()>(&mut c).is_err() {
            refused = true;
            break;
        }
    }
    assert!(refused, "volatile-ttl sans TTL : -OOM attendu");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Chaque type de collection passe par l'admission (`-OOM` à la limite, pic sous la limite,
/// lectures servies), `ZUNIONSTORE` compris (coût estimé par les cardinalités), puis par
/// l'éviction : une collection entière part, les écritures continuent.
#[test]
fn collections_are_bounded_and_evicted() {
    for ty in ["hash", "set", "zset", "list"] {
        let port = common::free_port();
        let dir = test_dir(ty);
        let server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "48mb")]);
        let mut c = common::conn(port);
        // 500 éléments de 200 o par clé
        let write = |p: &mut redis::Pipeline, prefix: &str, i: usize| {
            let (key, member) = (format!("{prefix}{}", i / 500), format!("{i:0>200}"));
            match ty {
                "hash" => p.cmd("HSET").arg(key).arg(member).arg("v"),
                "set" => p.cmd("SADD").arg(key).arg(member),
                "zset" => p.cmd("ZADD").arg(key).arg(i).arg(member),
                _ => p.cmd("LPUSH").arg(key).arg(member),
            }
            .ignore();
        };
        let mut written = 0;
        while num(&info(&mut c), "oom_rejected_commands") == 0 {
            assert!(written < 400_000, "{ty} : pas de -OOM après 80 Mo d'éléments");
            fill(&mut c, 1, |p, i| write(p, "c", written + i));
            written += 1000;
        }
        assert!(written > 20_000, "{ty} : -OOM dès {written} éléments");
        assert!(server.peak_anon() <= 48 * MB, "{ty} : pic {} o pour 48 Mo", server.peak_anon());
        let len_cmd = match ty {
            "hash" => "HLEN",
            "set" => "SCARD",
            "zset" => "ZCARD",
            _ => "LLEN",
        };
        let len: u64 = redis::cmd(len_cmd).arg("c0").query(&mut c).unwrap();
        assert_eq!(len, 500, "{ty} : lecture à la limite");
        if ty == "zset" {
            let mut cmd = redis::cmd("ZUNIONSTORE");
            let keys = written / 500;
            cmd.arg("dst").arg(keys);
            for k in 0..keys {
                cmd.arg(format!("c{k}"));
            }
            let err = cmd.query::<u64>(&mut c).expect_err("ZUNIONSTORE de toute la base à la limite");
            assert!(err.to_string().contains("OOM"), "{err}");
            let exists: u64 = redis::cmd("EXISTS").arg("dst").query(&mut c).unwrap();
            assert_eq!(exists, 0, "refus sans exécution partielle");
        }
        // allkeys-random : de nouvelles collections passent, des anciennes partent entières
        let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory-policy").arg("allkeys-random").query(&mut c).unwrap();
        let oom0 = num(&info(&mut c), "oom_rejected_commands");
        fill(&mut c, 100, |p, i| write(p, "d", i));
        let m = settle(&mut c);
        let refused = num(&m, "oom_rejected_commands") - oom0;
        assert!(num(&m, "evicted_keys") > 0, "{ty} : rien d'évincé");
        assert!(refused < 5_000, "{ty} : {refused} refus sur 100 000 avec éviction");
        assert!(server.peak_anon() <= 48 * MB, "{ty} : pic {} o pour 48 Mo", server.peak_anon());
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// `SET` d'une valeur de `mb` Mo sur une connexion neuve, réponse lue pendant l'envoi
/// (un client qui n'écrit qu'après ne verrait pas le refus, envoyé pendant qu'il écrit
/// encore). `Err` : connexion fermée sans réponse lisible.
fn set_big(port: u16, mb: usize) -> Result<Vec<u8>, String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut w = s.try_clone().unwrap();
    let size = mb << 20;
    let sender = std::thread::spawn(move || {
        let _ = w.write_all(format!("*3\r\n$3\r\nSET\r\n$3\r\nbig\r\n${size}\r\n").as_bytes());
        let _ = w.write_all(&vec![b'x'; size]);
        let _ = w.write_all(b"\r\n");
    });
    let mut reply = vec![0u8; 256];
    let r = s.read(&mut reply).map_err(|e| e.to_string());
    drop(s);
    sender.join().unwrap();
    let n = r?;
    reply.truncate(n);
    Ok(reply)
}

/// Frame plus grosse que le budget d'entrée (10 % de `maxmemory`) : best effort. Admise si
/// elle tient (2 × sa taille plus le budget d'entrée, sous la limite), sinon `-OOM` et
/// fermeture ; jamais suspendue sans fin (avant : un `SET` de 20 Mo sous 48 Mo restait sans
/// réponse).
#[test]
fn frames_larger_than_the_input_budget() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("bigframe");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb")]);
    // 6 Mo > 4,8 Mo de budget : admise
    assert_eq!(set_big(PORT, 6).unwrap(), b"+OK\r\n");
    let mut c = common::conn(PORT);
    let v: Vec<u8> = redis::cmd("GET").arg("big").query(&mut c).unwrap();
    assert_eq!(v.len(), 6 << 20);
    let _: u64 = redis::cmd("DEL").arg("big").query(&mut c).unwrap();
    // 30 Mo : ne tient pas, refus rapide (ou fermeture avant que la réponse soit lue)
    let t = Instant::now();
    match set_big(PORT, 30) {
        Ok(reply) => assert!(String::from_utf8_lossy(&reply).starts_with("-OOM"), "{reply:?}"),
        Err(e) => assert!(!e.contains("timed out") && !e.contains("temporarily"), "pas de réponse : {e}"),
    }
    assert!(t.elapsed() < Duration::from_secs(5), "refus en {:?}", t.elapsed());
    let _: String = redis::cmd("PING").query(&mut c).unwrap();
    let m = info(&mut c);
    assert!(
        num(&m, "oom_rejected_commands") >= 1,
        "aucun -OOM compté : rejected_connections_oom {}, total_connections_received {}",
        m["rejected_connections_oom"],
        m.get("total_connections_received").map_or("?", |s| s.as_str())
    );
    assert!(server.peak_anon() <= 48 * MB, "pic {} o pour 48 Mo", server.peak_anon());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Millisecondes, l'unité de `DEBUG DIGEST <at>`.
fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

fn digest(port: u16, at: u64) -> String {
    redis::cmd("DEBUG").arg("DIGEST").arg(at).query(&mut common::conn(port)).unwrap()
}

/// Le réplica a appliqué le dernier bloc du primaire (voir `tests/replication.rs`).
fn wait_caught_up(primary: u16, replica: u16) {
    let end = Instant::now() + Duration::from_secs(20);
    let (mut p, mut r) = (common::conn(primary), common::conn(replica));
    loop {
        let (pi, ri) = (info(&mut p), info(&mut r));
        if pi.get("connected_replicas").map(String::as_str) == Some("1")
            && ri.get("master_link_status").map(String::as_str) == Some("up")
            && pi.get("repl_seq").is_some()
            && pi.get("repl_seq") == ri.get("repl_seq")
        {
            return;
        }
        assert!(Instant::now() < end, "réplica pas à jour");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// L'éviction n'est pas déterministe : chaque clé évincée part en `DEL` dans le journal.
/// Le réplica (sans limite) finit avec le même contenu que le primaire et n'évince rien
/// lui-même ; le primaire relancé depuis son AOF aussi.
#[test]
fn evictions_reach_the_aof_and_the_replica() {
    #[allow(non_snake_case)]
    let PRIMARY = common::free_port();
    #[allow(non_snake_case)]
    let REPLICA = common::free_port();
    let (pdir, rdir) = (test_dir("evict-p"), test_dir("evict-r"));
    let replica = spawn(REPLICA, &rdir, &[]);
    let target = format!("127.0.0.1:{REPLICA}");
    let aof = [("RADIXOX_APPENDONLY", "yes"), ("RADIXOX_APPENDFSYNC", "always")];
    // AOF, réplica et trois types : backlog, tampons et une tranche de slab par structure
    // touchée (2 Mio chacune) sont comptés au plafond strict ; à 48 Mo il ne restait rien
    // aux données
    let mut env = vec![
        ("RADIXOX_MAXMEMORY", "64mb"),
        ("RADIXOX_MAXMEMORY_POLICY", "allkeys-random"),
        ("RADIXOX_REPLICATE", target.as_str()),
        // le backlog par défaut (64 Mo) prendrait à lui seul toute la limite
        ("RADIXOX_REPL_BACKLOG_MB", "4"),
        ("RADIXOX_REPL_ONLINE_LAG_MB", "2"),
    ];
    env.extend(aof);
    let primary = spawn(PRIMARY, &pdir, &env);
    let mut c = common::conn(PRIMARY);
    let val = vec![b'v'; 1000];
    fill(&mut c, 120, |p, i| {
        match i % 10 {
            0 => p.cmd("HSET").arg(format!("h{}", i / 1000)).arg(i).arg(&val[..200]),
            1 => p.cmd("ZADD").arg(format!("z{}", i / 1000)).arg(i).arg(format!("{i:0>200}")),
            _ => p.cmd("SET").arg(format!("k{i}")).arg(&val),
        }
        .ignore();
    });
    let m = settle(&mut c);
    assert!(num(&m, "evicted_keys") > 10_000, "{} évictions", m["evicted_keys"]);
    wait_caught_up(PRIMARY, REPLICA);
    let at = unix_now();
    let want = digest(PRIMARY, at);
    assert_eq!(digest(REPLICA, at), want, "réplica différent du primaire après éviction");
    assert_eq!(num(&info(&mut common::conn(REPLICA)), "evicted_keys"), 0, "le réplica n'évince pas");
    // le primaire repart de son AOF (fsync always : tout l'acquitté y est)
    drop(primary);
    let _primary = spawn(PRIMARY, &pdir, &aof);
    assert_eq!(digest(PRIMARY, at), want, "AOF rejoué différent du primaire");
    drop(replica);
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
}

/// `CONFIG SET maxmemory` sous l'usage courant : `noeviction` refuse les écritures et sert
/// le reste ; une politique d'éviction redescend seule à la cible, sans écriture ; rien
/// d'évinçable : le serveur reste réactif (pas de tranche en boucle).
#[test]
fn lowering_maxmemory_at_runtime() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("lower");
    // tampons noyau et file d'accept se règlent au démarrage : sans `maxmemory`, ceux par
    // défaut (256 Kio, 128) réserveraient plus que 32 Mo une fois la limite posée
    let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "1gb")]);
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 1000];
    fill(&mut c, 30, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg(&val).ignore();
    });
    let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg("40mb").query(&mut c).unwrap();
    let err = redis::cmd("SET").arg("new").arg(&val).query::<()>(&mut c).unwrap_err();
    assert!(err.to_string().contains("OOM"), "{err}");
    let v: Vec<u8> = redis::cmd("GET").arg("k1").query(&mut c).unwrap();
    assert_eq!(v, val);
    let n: u64 = redis::cmd("DEL").arg("k1").query(&mut c).unwrap();
    assert_eq!(n, 1);
    // éviction de fond, déclenchée par le minuteur seul
    let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory-policy").arg("allkeys-random").query(&mut c).unwrap();
    let m = settle(&mut c);
    assert!(num(&m, "evicted_keys") > 0);
    // l'éviction s'arrête à la cible ; la réponse à `INFO` peut prendre un bloc du pool de plus
    let live = num(&m, "mem_live_estimate");
    assert!(live <= target(&m) + POOL_BLOCK, "pas redescendu sous la cible : {live} > {}", target(&m));
    assert_not_over_evicted(&m);
    let _: () = redis::cmd("SET").arg("new").arg(&val).query(&mut c).unwrap();
    // rien d'évinçable (aucune clé avec TTL) sous une limite plus basse
    let _: () = redis::cmd("CONFIG")
        .arg("SET")
        .arg("maxmemory-policy")
        .arg("volatile-random")
        .arg("maxmemory")
        .arg("32mb")
        .query(&mut c)
        .unwrap();
    let evicted = num(&info(&mut c), "evicted_keys");
    std::thread::sleep(Duration::from_millis(500));
    for _ in 0..20 {
        let t = Instant::now();
        let _: String = redis::cmd("PING").query(&mut c).unwrap();
        assert!(t.elapsed() < Duration::from_millis(50), "PING en {:?}", t.elapsed());
    }
    assert_eq!(num(&info(&mut c), "evicted_keys"), evicted);
    assert!(redis::cmd("SET").arg("more").arg(&val).query::<()>(&mut c).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `volatile-random` ne touche jamais une clé sans TTL ; `volatile-ttl` prend surtout les
/// échéances proches.
#[test]
fn volatile_policies_take_only_keys_with_a_ttl() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let val = vec![b'v'; 1000];
    let dir = test_dir("volatile-random");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb"), ("RADIXOX_MAXMEMORY_POLICY", "volatile-random")]);
    let mut c = common::conn(PORT);
    fill(&mut c, 10, |p, i| {
        p.cmd("SET").arg(format!("plain{i}")).arg(&val).ignore();
    });
    fill(&mut c, 100, |p, i| {
        p.cmd("SET").arg(format!("t{i}")).arg(&val).arg("EX").arg(3600).ignore();
    });
    let m = settle(&mut c);
    assert!(num(&m, "evicted_keys") > 20_000, "{} évictions", m["evicted_keys"]);
    assert_not_over_evicted(&m);
    let mut p = redis::pipe();
    for i in 0..10_000 {
        p.cmd("EXISTS").arg(format!("plain{i}"));
    }
    let alive: Vec<u64> = p.query(&mut c).unwrap();
    assert_eq!(alive.iter().sum::<u64>(), 10_000, "clé sans TTL évincée");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);

    let dir = test_dir("volatile-ttl");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb"), ("RADIXOX_MAXMEMORY_POLICY", "volatile-ttl")]);
    let mut c = common::conn(PORT);
    // échéances mélangées : l'ordre d'insertion ne dit rien de l'échéance
    let ttl = |i: usize| 1000 + (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) % 100_000;
    fill(&mut c, 80, |p, i| {
        p.cmd("SET").arg(format!("t{i}")).arg(&val).arg("EX").arg(ttl(i)).ignore();
    });
    settle(&mut c);
    let mut p = redis::pipe();
    for i in 0..80_000 {
        p.cmd("EXISTS").arg(format!("t{i}"));
    }
    let alive: Vec<u64> = p.query(&mut c).unwrap();
    let mean = |keep: u64| {
        let v: Vec<u64> = (0..80_000).filter(|&i| alive[i] == keep).map(ttl).collect();
        assert!(!v.is_empty());
        v.iter().sum::<u64>() / v.len() as u64
    };
    let (gone, kept) = (mean(0), mean(1));
    assert!(gone * 10 < kept * 8, "échéance moyenne : évincées {gone} s, restantes {kept} s");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Feature `eviction`, `allkeys-lru` puis `volatile-lru` : des clés relues pendant le
/// remplissage survivent presque toutes, les autres partent.
#[cfg(feature = "eviction")]
#[test]
fn lru_keeps_hot_keys() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    for policy in ["allkeys-lru", "volatile-lru"] {
        let dir = test_dir(policy);
        let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb"), ("RADIXOX_MAXMEMORY_POLICY", policy)]);
        let mut c = common::conn(PORT);
        let val = vec![b'v'; 1000];
        let set = |p: &mut redis::Pipeline, key: String| {
            p.cmd("SET").arg(key).arg(&val).arg("EX").arg(3600).ignore();
        };
        let mut p = redis::pipe();
        for i in 0..1000 {
            set(&mut p, format!("hot{i}"));
        }
        p.query::<()>(&mut c).unwrap();
        fill(&mut c, 150, |p, i| {
            set(p, format!("k{i}"));
            if i % 2 == 0 {
                p.cmd("GET").arg(format!("hot{}", (i / 2) % 1000)).ignore();
            }
        });
        let mut alive = 0;
        for i in 0..1000 {
            alive += redis::cmd("EXISTS").arg(format!("hot{i}")).query::<i64>(&mut c).unwrap();
        }
        let evicted = num(&info(&mut c), "evicted_keys");
        assert!(evicted > 50_000, "{policy} : {evicted}");
        assert!(alive > 900, "{policy} : {alive} clés chaudes sur 1000 survivent");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Réponse à un `PING` sur une connexion neuve : `+PONG`, ou le `-OOM` d'un accept refusé.
fn ping_raw(port: u16) -> (std::net::TcpStream, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let _ = s.write_all(b"PING\r\n");
    let mut buf = [0u8; 128];
    let n = s.read(&mut buf).unwrap_or(0);
    (s, String::from_utf8_lossy(&buf[..n]).into_owned())
}

#[test]
fn min_clients_are_always_accepted_then_oom() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("minclients");
    let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb"), ("RADIXOX_MAXMEMORY_MIN_CLIENTS", "8")]);
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 1000];
    fill(&mut c, 200, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg(&val);
    });
    assert!(num(&info(&mut c), "oom_rejected_commands") >= 1, "le serveur doit être plein");
    // `c` est la 1re des 8 : 7 de plus passent, les suivantes reçoivent -OOM et sont fermées
    let mut held = Vec::new();
    let (mut pong, mut oom) = (0, 0);
    for _ in 0..12 {
        let (s, r) = ping_raw(PORT);
        if r.starts_with("+PONG") {
            pong += 1;
            held.push(s);
        } else {
            assert!(r.starts_with("-OOM"), "{r:?}");
            oom += 1;
        }
    }
    assert_eq!((pong, oom), (7, 5));
    let m = info(&mut c);
    assert_eq!(num(&m, "rejected_connections_oom"), 5);
    assert_eq!(num(&m, "maxmemory_min_clients"), 8);
    // de nouveau sous le minimum : accepté, même plein
    held.pop();
    std::thread::sleep(Duration::from_millis(100));
    assert!(ping_raw(PORT).1.starts_with("+PONG"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Avec éviction, la place des `min_clients` n'est plus gardée d'avance : seulement celle des
/// connexions ouvertes plus une petite marge. Une connexion qui arrive sur un serveur plein,
/// sous le minimum, fait évincer (au besoin après le GC) puis est servie ; le plafond n'est
/// jamais dépassé.
#[test]
fn min_clients_make_room_by_evicting() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("minclients_evict");
    let _server = spawn(
        PORT,
        &dir,
        &[
            ("RADIXOX_MAXMEMORY", "48mb"),
            ("RADIXOX_MAXMEMORY_POLICY", "allkeys-random"),
            ("RADIXOX_MAXMEMORY_MIN_CLIENTS", "40"),
            // connexions chères (~330 Kio de pire cas noyau) : une tranche d'éviction
            // synchrone ne suffit pas, il faut attendre le GC
            ("RADIXOX_SOCKET_RCVBUF_KB", "64"),
            ("RADIXOX_SOCKET_SNDBUF_KB", "64"),
        ],
    );
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 1000];
    fill(&mut c, 120, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg(&val);
    });
    let m = info(&mut c);
    let (evicted, reserve) = (num(&m, "evicted_keys"), num(&m, "conn_reserve"));
    assert!(evicted > 0, "le serveur doit être plein");
    // `c` est la 1re des 40 : les 39 suivantes, arrivées ensemble (plus que la marge et
    // l'attente : l'accept s'arrête, les autres patientent dans la file du noyau), passent
    let burst: Vec<_> = (0..39).map(|_| std::thread::spawn(move || ping_raw(PORT))).collect();
    let mut held = Vec::new();
    for (i, t) in burst.into_iter().enumerate() {
        let (s, r) = t.join().unwrap();
        assert!(r.starts_with("+PONG"), "connexion {i} : {r:?}");
        held.push(s);
    }
    let m = info(&mut c);
    assert!(num(&m, "evicted_keys") > evicted, "la place des connexions vient de l'éviction");
    assert!(num(&m, "conn_reserve") > reserve, "la réserve suit les connexions ouvertes");
    assert!(num(&m, "accepted_after_wait") > 0, "aucune n'a attendu sa place : marge trop large pour le test");
    assert_eq!(num(&m, "rejected_connections_oom"), 0);
    assert_eq!(num(&m, "maxmemory_cap_violations"), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Beaucoup de connexions qui tiennent chacune une frame coupée sous le seuil d'une grosse
/// frame : avant le 2026-12-17, seules celles à ≥ 64 Kio étaient suspendues,
/// 2 000 connexions à 60 Ko tenaient 120 Mo sous un budget de 4,8 Mo.
#[test]
fn many_small_cut_frames_stay_within_the_input_budget() {
    use std::io::Write;
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("cutframes");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb")]);
    let mut c = common::conn(PORT);
    let budget = (48 * MB / 10) as usize;
    // frame de 200 Ko annoncée (sous 90 % du budget : pas une grosse frame), 60 Ko envoyés
    let mut part = b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$200000\r\n".to_vec();
    part.resize(part.len() + 60_000, b'x');
    let conns: Vec<std::net::TcpStream> = (0..300)
        .map(|_| {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
            s.set_nonblocking(true).unwrap();
            let _ = s.write_all(&part); // le reste attend côté client si le serveur ne lit plus
            s
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    // la connexion de contrôle ne tient jamais de frame coupée : jamais suspendue
    let _: () = redis::cmd("SET").arg("ctl").arg("1").query(&mut c).unwrap();
    let m = info(&mut c);
    let input = num(&m, "clients_input_bytes") as usize;
    // budget + ce que l'anneau (64 × 32 Kio) a livré avant les annulations
    assert!(input <= budget / 2 * 3 + (1 << 20), "entrée tenue {input} o pour un budget de {budget} o");
    assert!(num(&m, "input_budget_throttle_events") >= 1);
    assert!(server.peak_anon() <= 48 * MB + (3 << 20), "pic {} o pour 48 Mo", server.peak_anon());
    drop(conns);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Le budget d'entrée rempli par des clients bloqués qui continuent d'envoyer (leurs frames
/// complètes attendent) ne ferme pas les autres : avant le 2026-12-24, toute connexion dont
/// une frame tombait à cheval sur deux réceptions recevait `-OOM` et était fermée, fût-ce
/// un `PING`.
#[test]
fn blocked_clients_filling_the_input_budget_do_not_evict_others() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("blockedinput");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let pings = b"*1\r\n$4\r\nPING\r\n".repeat(300_000);
    let mut blocked = Vec::new();
    for _ in 0..4 {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
        s.write_all(b"*3\r\n$5\r\nBLPOP\r\n$4\r\nrien\r\n$1\r\n0\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        s.set_nonblocking(true).unwrap();
        blocked.push(s);
    }
    for _ in 0..20 {
        for s in &mut blocked {
            let _ = s.write(&pings);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let m = info(&mut common::conn(PORT));
    let budget = 2 * MB; // `io_budget_for(64 Mio)`
    assert!(num(&m, "clients_input_bytes") > budget * 9 / 10, "budget pas rempli : {}", m["clients_input_bytes"]);
    for i in 0..10 {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"*1\r\n$4\r\nPI").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let _ = s.write_all(b"NG\r\n");
        let mut buf = [0u8; 128];
        let n = s.read(&mut buf).unwrap_or(0);
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "+PONG\r\n", "client {i}");
    }
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mio", server.peak_anon());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Une connexion suspendue par le budget d'entrée puis parquée sur un job (KEYS, HGETALL en
/// flux) reprend sa réception : le parquage change son époque, et elle sortait de la liste
/// des suspendues sans être réarmée, muette pour toujours.
#[test]
fn a_throttled_connection_parked_on_a_job_resumes() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    const PINGS: usize = 250_000;
    let dir = test_dir("throttlejob");
    let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(PORT);
    fill(&mut c, 100, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg("v");
    });
    let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(b"*3\r\n$5\r\nBLPOP\r\n$1\r\nq\r\n$1\r\n0\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let mut w = s.try_clone().unwrap();
    let sender = std::thread::spawn(move || {
        let _ = w.write_all(b"*2\r\n$4\r\nKEYS\r\n$1\r\n*\r\n");
        let _ = w.write_all(&b"*1\r\n$4\r\nPING\r\n".repeat(PINGS));
    });
    let end = Instant::now() + Duration::from_secs(10);
    while num(&info(&mut c), "input_budget_throttled_clients") == 0 {
        assert!(Instant::now() < end, "jamais suspendue");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _: i64 = redis::cmd("RPUSH").arg("q").arg("x").query(&mut c).unwrap();
    // BLPOP, KEYS (100 000 clés), puis un PONG par PING : comptés sur leur fin
    let (mut pongs, mut tail) = (0, Vec::new());
    let mut buf = vec![0u8; 1 << 16];
    while pongs < PINGS {
        let n = s.read(&mut buf).unwrap_or_else(|e| panic!("muette après {pongs} PONG : {e}"));
        assert!(n > 0, "fermée après {pongs} PONG");
        tail.extend_from_slice(&buf[..n]);
        pongs += tail.windows(7).filter(|w| w == b"+PONG\r\n").count();
        tail.drain(..tail.len().saturating_sub(6));
    }
    sender.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Une seule commande, si petite que soit sa frame, ne fait pas passer `maxmemory` : son coût
/// compte la valeur qu'elle recopie, étend ou construit. Avant le 2026-12-24, sous 64 Mio :
/// `SETRANGE k 200000000 x` 386 Mio au cgroup, `BITOP NOT` 1 013,
/// `SUBSCRIBE` 183, `APPEND` 104.
#[test]
fn a_small_frame_cannot_allocate_past_the_limit() {
    let scenarios: [(&str, &dyn Fn(&mut redis::Connection)); 5] = [
        ("setrange", &|c| {
            let r = redis::cmd("SETRANGE").arg("k").arg(200_000_000).arg("x").query::<i64>(c);
            assert!(r.is_err_and(|e| e.to_string().contains("OOM")));
            assert_eq!(redis::cmd("EXISTS").arg("k").query::<i64>(c).unwrap(), 0, "rien d'exécuté");
        }),
        ("append", &|c| {
            let part = vec![b'x'; 1 << 20];
            let ok = (0..60).filter(|_| redis::cmd("APPEND").arg("a").arg(&part).query::<i64>(c).is_ok()).count();
            assert!((10..40).contains(&ok), "{ok} APPEND de 1 Mio acceptés");
            assert_eq!(redis::cmd("STRLEN").arg("a").query::<usize>(c).unwrap(), ok << 20);
        }),
        ("bitop", &|c| {
            let _: i64 = redis::cmd("SETBIT").arg("b").arg(4_000_000_000u32).arg(1).query(c).unwrap();
            assert!(redis::cmd("BITOP").arg("NOT").arg("d").arg("b").query::<i64>(c).is_err());
            // creux : le résultat aussi, accepté
            let _: i64 = redis::cmd("BITOP").arg("OR").arg("d").arg("b").arg("b").query(c).unwrap();
            assert_eq!(redis::cmd("BITCOUNT").arg("d").query::<i64>(c).unwrap(), 1);
        }),
        ("setbit", &|c| {
            // un bit sur 150 : tableau dense qui double, puis bascule vers l'arbre
            fill(c, 1300, |p, i| {
                p.cmd("SETBIT").arg("b").arg(i * 150).arg(1);
            });
        }),
        ("zunionstore", &|c| {
            // les octets des membres comptent, pas seulement leur nombre ; un Set aussi
            for i in 0..150 {
                let mut cmd = redis::cmd("SADD");
                cmd.arg("s");
                (0..100).for_each(|j| {
                    cmd.arg(format!("{:0>1500}", i * 100 + j));
                });
                cmd.query::<i64>(c).unwrap();
            }
            for i in 0..3 {
                let _ = redis::cmd("ZUNIONSTORE").arg(format!("d{i}")).arg(1).arg("s").query::<i64>(c);
            }
        }),
    ];
    for (name, run) in scenarios {
        let port = common::free_port();
        let dir = test_dir(name);
        let server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
        let mut c = common::conn(port);
        run(&mut c);
        let m = info(&mut c);
        assert_eq!(num(&m, "maxmemory_cap_violations"), 0, "{name} : dépassement de {} o", m["maxmemory_cap_over_max"]);
        assert!(server.peak_anon() <= 64 * MB, "{name} : pic {} o pour 64 Mio", server.peak_anon());
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Commandes en RESP, préparées d'avance (un client `redis` en debug n'atteint pas le débit
/// voulu), envoyées à la suite ; réponses lues et jetées, puis `PING` pour attendre la fin.
fn blast(port: u16, count: usize, mut args: impl FnMut(usize) -> Vec<String>) {
    use std::io::{Read, Write};
    const LOT: usize = 1000;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut r = s.try_clone().unwrap();
    let reader = std::thread::spawn(move || {
        let (mut buf, mut end) = (vec![0u8; 1 << 16], Vec::new());
        while !end.ends_with(b"+PONG\r\n") {
            let n = r.read(&mut buf).unwrap();
            assert!(n > 0, "connexion fermée");
            end.extend_from_slice(&buf[..n]);
            let cut = end.len().saturating_sub(7);
            end.drain(..cut);
        }
    });
    for lot in 0..count.div_ceil(LOT) {
        let mut out = Vec::new();
        for i in lot * LOT..((lot + 1) * LOT).min(count) {
            let a = args(i);
            out.extend_from_slice(format!("*{}\r\n", a.len()).as_bytes());
            for x in a {
                out.extend_from_slice(format!("${}\r\n{x}\r\n", x.len()).as_bytes());
            }
        }
        s.write_all(&out).unwrap();
    }
    s.write_all(b"PING\r\n").unwrap();
    reader.join().unwrap();
}

/// 2 M de petites clés sous `maxmemory 64mb`, puis `count` commandes : jamais au-delà.
fn full_then(name: &str, policy: &str, count: usize, args: impl FnMut(usize) -> Vec<String>) {
    let port = common::free_port();
    let dir = test_dir(name);
    let server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "64mb"), ("RADIXOX_MAXMEMORY_POLICY", policy)]);
    blast(port, ALL_KEYS, |i| vec!["SET".into(), format!("k{i}"), "v".into()]);
    blast(port, count, args);
    let m = info(&mut common::conn(port));
    assert_eq!(num(&m, "maxmemory_cap_violations"), 0, "dépassement de {} o", m["maxmemory_cap_over_max"]);
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mio", server.peak_anon());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Grosses réponses (bugs 31 et 34, DURABILITY_DESIGN.md §17.7) ─────────────

fn frame(args: &[&str]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        v.extend_from_slice(format!("${}\r\n{a}\r\n", a.len()).as_bytes());
    }
    v
}

/// `args`, puis `arg` répété `n` fois.
fn repeat<'a>(args: &[&'a str], arg: &'a str, n: usize) -> Vec<&'a str> {
    args.iter().copied().chain(std::iter::repeat_n(arg, n)).collect()
}

/// Lit une réponse suivie de celle de `PING` ; sa taille, 0 si elle est refusée.
fn reply_size(s: &mut std::net::TcpStream) -> usize {
    use std::io::Read;
    let (mut buf, mut n, mut head, mut end) = (vec![0u8; 1 << 16], 0, Vec::new(), Vec::new());
    while !end.ends_with(b"+PONG\r\n") {
        let k = s.read(&mut buf).unwrap();
        assert!(k > 0, "connexion fermée après {n} o");
        if n == 0 {
            head = buf[..k.min(80)].to_vec();
        }
        n += k;
        end.extend_from_slice(&buf[..k]);
        let cut = end.len().saturating_sub(7);
        end.drain(..cut);
    }
    if head.starts_with(b"-") {
        assert!(head.starts_with(b"-ERR reply too large"), "{}", String::from_utf8_lossy(&head));
        return 0;
    }
    n - 7
}

/// Base chargée par `setup` sous `maxmemory 64mb`, puis `clients` connexions qui envoient
/// `cmd` en même temps et lisent tout : jamais au-delà de la limite. Rend la taille de chaque
/// réponse ; une réponse refusée compte 0.
fn read_big(name: &str, setup: &[Vec<&str>], cmd: &[&str], clients: usize) -> Vec<usize> {
    use std::io::Write;
    let port = common::free_port();
    let dir = test_dir(name);
    let server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(port);
    for args in setup {
        let _: redis::Value = redis::cmd(args[0]).arg(&args[1..]).query(&mut c).unwrap();
    }
    let mut req = frame(cmd);
    req.extend_from_slice(b"PING\r\n");
    let mut conns: Vec<_> = (0..clients)
        .map(|_| {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            s.write_all(&req).unwrap();
            s
        })
        .collect();
    // tous les clients en attente de lecture à la fois
    std::thread::sleep(Duration::from_millis(100));
    // en même temps : un client qui ne lit pas pendant que d'autres attendent est fermé
    let sizes = std::thread::scope(|t| {
        let readers: Vec<_> = conns.iter_mut().map(|s| t.spawn(|| reply_size(s))).collect();
        readers.into_iter().map(|r| r.join().unwrap()).collect()
    });
    let m = info(&mut c);
    assert_eq!(num(&m, "maxmemory_cap_violations"), 0, "dépassement de {} o", m["maxmemory_cap_over_max"]);
    // celle d'INFO lui-même
    assert_eq!(num(&m, "output_reserved"), num(&m, "output_reserve_unit"));
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mio", server.peak_anon());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    sizes
}

/// Grosses valeurs répétées : refusées au-delà du quart de `maxmemory`, servies en dessous.
#[test]
fn mget_and_hmget_replies_stay_under_the_limit() {
    let v = "x".repeat(15_000);
    let mut hash = vec!["HSET", "h", "f", &v];
    let fields: Vec<String> = (0..300).map(|i| format!("g{i}")).collect();
    fields.iter().for_each(|f| hash.extend([f.as_str(), "v"]));
    let setup = [vec!["SET", "k", &v], hash];
    let served = "*1000\r\n".len() + 1000 * ("$15000\r\n\r\n".len() + v.len());
    assert_eq!(read_big("mget", &setup, &repeat(&["MGET"], "k", 16_000), 1), [0]);
    assert_eq!(read_big("mget_ok", &setup, &repeat(&["MGET"], "k", 1000), 12), [served; 12]);
    assert_eq!(read_big("hmget", &setup, &repeat(&["HMGET", "h"], "f", 16_000), 1), [0]);
    assert_eq!(read_big("hmget_ok", &setup, &repeat(&["HMGET", "h"], "f", 1000), 12), [served; 12]);
}

/// Collections aux gros éléments, peu nombreux (réponse d'un bloc) ou nombreux (flux) :
/// tenus par clone, pas recopiés pour chaque client.
#[test]
fn collections_of_big_elements_are_not_copied() {
    const CLIENTS: usize = 12;
    let (huge, mid) = ("h".repeat(3 << 20), "m".repeat(12 << 10));
    let few = vec![vec!["RPUSH", "l", &huge], vec!["SADD", "s", &huge], vec!["HSET", "h", "f", &huge]];
    let fields: Vec<String> = (0..400).map(|i| i.to_string()).collect();
    let many: Vec<Vec<&str>> = fields
        .iter()
        .flat_map(|i| [vec!["RPUSH", "l", mid.as_str()], vec!["HSET", "h", i.as_str(), mid.as_str()]])
        .collect();
    std::thread::scope(|t| {
        let few = &few;
        let many = &many;
        for (i, cmd) in [&["LRANGE", "l", "0", "-1"][..], &["SMEMBERS", "s"], &["HGETALL", "h"], &["HVALS", "h"]].into_iter().enumerate() {
            t.spawn(move || {
                let sizes = read_big(&format!("coll_few{i}"), few, cmd, CLIENTS);
                assert!(sizes.iter().all(|&n| n > 3 << 20), "{cmd:?} : {sizes:?}");
            });
        }
        for (i, cmd) in [&["LRANGE", "l", "0", "-1"][..], &["HGETALL", "h"]].into_iter().enumerate() {
            t.spawn(move || {
                let sizes = read_big(&format!("coll_many{i}"), many, cmd, CLIENTS);
                assert!(sizes.iter().all(|&n| n > 400 * (12 << 10)), "{cmd:?} : {sizes:?}");
            });
        }
    });
}

/// Chaque client avait sa copie de la tranche (112 Mio pour 64).
#[test]
fn getrange_replies_are_not_copied() {
    let v = "x".repeat(8 << 20);
    let sizes = read_big("getrange", &[vec!["SET", "k", &v]], &["GETRANGE", "k", "1", "-1"], 12);
    assert_eq!(sizes, [v.len() - 1 + "$8388607\r\n\r\n".len(); 12]);
}

/// Les tampons de socket de 16 Kio (`maxmemory` 64 Mio) ne freinent pas l'envoi : avec les
/// segments de 64 Kio de la boucle locale, le client retardait chaque accusé (2 Mio/s).
#[test]
fn small_socket_buffers_do_not_slow_replies() {
    const VALUE: usize = 1 << 20;
    const TIMES: usize = 20;
    let port = common::free_port();
    let dir = test_dir("sndbuf");
    let _server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(port);
    let _: () = redis::cmd("SET").arg("k").arg(vec![b'x'; VALUE]).query(&mut c).unwrap();
    let start = Instant::now();
    for _ in 0..TIMES {
        let v: Vec<u8> = redis::cmd("GET").arg("k").query(&mut c).unwrap();
        assert_eq!(v.len(), VALUE);
    }
    // 10 s avant, quelques centièmes depuis
    assert!(start.elapsed() < Duration::from_secs(3), "{:?} pour {TIMES} Mio", start.elapsed());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Base pleine (`noeviction`), collections de 100 000 éléments : chaque commande à grosse
/// réponse est servie, bornée ou refusée, sans jamais dépasser la limite.
#[test]
fn large_replies_on_a_full_server_stay_under_the_limit() {
    use std::io::Write;
    const N: usize = 100_000;
    let port = common::free_port();
    let dir = test_dir("large_replies");
    let server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let own = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    blast(port, 5 * N, |i| {
        let n = (i / 5).to_string();
        match i % 5 {
            0 => own(&["SADD", "s", &n]),
            1 => own(&["HSET", "h", &n, "v"]),
            2 => own(&["ZADD", "z", &n, &n]),
            3 => own(&["RPUSH", "l", "a"]),
            _ => own(&["SET", &format!("key{n}"), "v"]),
        }
    });
    let v = "x".repeat(900);
    blast(port, 60_000, |i| own(&["SET", &format!("fill{i}"), &v]));
    let (mut c, mut admin) = (common::conn(port), common::conn(port));
    assert!(num(&info(&mut admin), "oom_rejected_commands") > 0, "la base n'est pas pleine");
    let mut cards = || [("SCARD", "s"), ("LLEN", "l"), ("ZCARD", "z")].map(|(cmd, key)| redis::cmd(cmd).arg(key).query::<usize>(&mut c).unwrap());
    let before = cards();
    // (commande, refusée)
    let ones = repeat(&["ZMSCORE", "z"], "1", 100_000);
    let flags = repeat(&["SMISMEMBER", "s"], "1", 100_000);
    let cases: Vec<(Vec<&str>, bool)> = vec![
        (vec!["SRANDMEMBER", "s", "-2000000"], true),
        (vec!["SRANDMEMBER", "s", "50000"], false),
        (vec!["HRANDFIELD", "h", "-1000000", "WITHVALUES"], true),
        (vec!["ZRANDMEMBER", "z", "-1000000", "WITHSCORES"], true),
        (ones, false),
        (flags, false),
        (vec!["LPOS", "l", "a", "COUNT", "0"], true),
        (vec!["KRANGE", "key", "", "100000"], true),
        (vec!["KRANGE", "key", "", "5000"], false),
        (vec!["SCAN", "0", "COUNT", "100000000"], false),
        (vec!["HSCAN", "h", "0", "COUNT", "100000000"], false),
        (vec!["SSCAN", "s", "0", "COUNT", "100000000"], false),
        (vec!["ZSCAN", "z", "0", "COUNT", "100000000"], false),
        (vec!["ZUNION", "2", "z", "z", "WITHSCORES"], true),
        (vec!["ZPOPMIN", "z", "100000"], true),
        (vec!["LPOP", "l", "100000"], true),
        (vec!["SPOP", "s", "100000"], true),
        (vec!["HGETALL", "h"], false),
        (vec!["ZRANGE", "z", "0", "-1"], false),
        (vec!["KEYS", "*"], false),
    ];
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    for (cmd, refused) in &cases {
        s.write_all(&frame(cmd)).unwrap();
        s.write_all(b"PING\r\n").unwrap();
        assert_eq!(reply_size(&mut s) == 0, *refused, "{:?}", &cmd[..2]);
        let m = info(&mut admin);
        assert_eq!(num(&m, "maxmemory_cap_violations"), 0, "{:?} : {} o au-delà", &cmd[..2], m["maxmemory_cap_over_max"]);
    }
    // les retraits refusés n'ont rien retiré
    assert_eq!(cards(), before);
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mio", server.peak_anon());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

// `EXPIRE` sur des clés sans TTL et `RENAME` vers des noms plus longs prennent de la place :
// ils passent par l'admission (bugs 32 et 33 : 74 et 202 Mio pour 64).

const ALL_KEYS: usize = 2_000_000;
/// Renommages vers des noms de 4 Kio : 160 Mio de noms pour 64.
const RENAMES: usize = 40_000;

fn expire_args(i: usize) -> Vec<String> {
    vec!["EXPIRE".into(), format!("k{i}"), "1000".into()]
}

fn rename_args(i: usize) -> Vec<String> {
    vec!["RENAME".into(), format!("k{i}"), format!("{i}{}", "n".repeat(4096))]
}

#[test]
fn expire_stays_under_the_limit() {
    full_then("expire", "noeviction", ALL_KEYS, expire_args);
}

#[test]
fn expire_with_options_stays_under_the_limit() {
    full_then("expire_nx", "noeviction", ALL_KEYS, |i| vec!["PEXPIRE".into(), format!("k{i}"), "1000000".into(), "NX".into()]);
}

#[test]
fn getex_stays_under_the_limit() {
    full_then("getex", "noeviction", ALL_KEYS, |i| vec!["GETEX".into(), format!("k{i}"), "EX".into(), "1000".into()]);
}

#[test]
fn rename_stays_under_the_limit() {
    full_then("rename", "noeviction", RENAMES, rename_args);
}

#[test]
fn expire_evicts_under_the_limit() {
    full_then("expire_evict", "allkeys-random", ALL_KEYS, expire_args);
}

#[test]
fn rename_evicts_under_the_limit() {
    full_then("rename_evict", "allkeys-random", RENAMES, rename_args);
}

/// Base pleine : ce qui ne prend pas de place n'est jamais refusé (TTL déjà posé, échéance
/// passée, condition fausse, clé absente).
#[test]
fn expire_that_takes_no_room_is_never_refused() {
    let port = common::free_port();
    let dir = test_dir("expire_free");
    let _server = spawn(port, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(port);
    for k in ["ttl", "gone", "gone2", "plain", "same"] {
        let _: () = redis::cmd("SET").arg(k).arg("v").query(&mut c).unwrap();
    }
    let _: i64 = redis::cmd("EXPIRE").arg("ttl").arg(1000).query(&mut c).unwrap();
    let big = vec![b'x'; 1000];
    fill(&mut c, 100, |p, i| {
        p.cmd("SET").arg(format!("f{i}")).arg(&big);
    });
    fill(&mut c, 20, |p, i| {
        p.cmd("SET").arg(format!("s{i}")).arg("v");
    });
    let mut ask = |args: &[&str]| redis::cmd(args[0]).arg(&args[1..]).query::<redis::Value>(&mut c);
    assert!(ask(&["EXPIRE", "plain", "1000"]).is_err_and(|e| e.to_string().contains("OOM")), "la base n'est pas pleine");
    assert!(ask(&["RENAME", "plain", "other"]).is_err_and(|e| e.to_string().contains("OOM")));
    let int = |n| Ok(redis::Value::Int(n));
    assert_eq!(ask(&["EXPIRE", "ttl", "2000"]), int(1));
    assert_eq!(ask(&["GETEX", "ttl", "EX", "3000"]).unwrap(), redis::Value::BulkString(b"v".to_vec()));
    assert_eq!(ask(&["EXPIRE", "gone", "-1"]), int(1));
    assert_eq!(ask(&["EXPIREAT", "gone2", "1"]), int(1));
    assert_eq!(ask(&["EXPIRE", "plain", "1000", "XX"]), int(0));
    assert_eq!(ask(&["EXPIRE", "absent", "1000"]), int(0));
    assert_eq!(ask(&["RENAME", "same", "same"]).unwrap(), redis::Value::Okay);
    assert!(ask(&["RENAME", "absent", "other"]).is_err_and(|e| e.to_string().contains("no such key")));
    assert_eq!(ask(&["TTL", "plain"]), int(-1), "rien d'exécuté après -OOM");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ce qu'une connexion fait garder au serveur (abonnements) passe aussi par l'admission ; un
/// petit nombre reste toujours permis, comme une attente `BLPOP` sur une base pleine.
#[test]
fn subscriptions_are_bounded_on_a_full_server() {
    use std::io::{BufRead, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("subsfull");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 200];
    while num(&info(&mut c), "oom_rejected_commands") == 0 {
        let n: usize = redis::cmd("DBSIZE").query(&mut c).unwrap();
        fill(&mut c, 1, |p, i| {
            p.cmd("SET").arg(format!("k{}", n + i)).arg(&val);
        });
    }
    let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut r = std::io::BufReader::new(s.try_clone().unwrap());
    let (mut ok, mut refused) = (0, 0);
    for i in 0..2000 {
        s.write_all(format!("*2\r\n$9\r\nSUBSCRIBE\r\n$900\r\n{i:0>900}\r\n").as_bytes()).unwrap();
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        if line.starts_with("-OOM") {
            refused += 1;
            continue;
        }
        // *3, $9, subscribe, $900, nom, :n
        (0..5).for_each(|_| assert!(r.read_line(&mut line).unwrap() > 0));
        ok += 1;
    }
    assert!(ok >= 16 && refused > 0, "{ok} abonnements, {refused} refus");
    let popped: Option<(String, String)> = redis::cmd("BLPOP").arg("vide").arg(0.05).query(&mut c).unwrap();
    assert!(popped.is_none());
    let m = info(&mut c);
    assert_eq!(num(&m, "maxmemory_cap_violations"), 0);
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mio", server.peak_anon());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sous `maxmemory`, HGETALL / HKEYS / HVALS / SMEMBERS / ZRANGE / LRANGE d'une grande
/// collection partent en flux (MEMORY_ARCH.md §10.6) : réponses complètes et exactes, dans
/// l'ordre du pipeline, et sortie tenue sous la réserve de la connexion.
#[test]
fn big_collections_are_streamed_whole() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("streamwhole");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(PORT);
    let n = 20_000usize;
    let val = |i: usize| format!("{i:08}{}", "v".repeat(40));
    fill(&mut c, n / 1000, |p, i| {
        p.cmd("HSET").arg("h").arg(format!("f{i:07}")).arg(val(i));
        p.cmd("SADD").arg("s").arg(format!("m{i:07}"));
        p.cmd("ZADD").arg("z").arg(i).arg(format!("m{i:07}"));
        p.cmd("RPUSH").arg("l").arg(val(i));
    });
    let mut p = redis::pipe();
    p.cmd("HGETALL").arg("h").cmd("HKEYS").arg("h").cmd("HVALS").arg("h").cmd("SMEMBERS").arg("s");
    p.cmd("ZRANGE").arg("z").arg(0).arg(-1).arg("WITHSCORES").cmd("LRANGE").arg("l").arg(0).arg(-1).cmd("PING");
    #[allow(clippy::type_complexity)]
    let (all, keys, vals, members, z, l, pong): (
        HashMap<String, String>,
        Vec<String>,
        Vec<String>,
        Vec<String>,
        Vec<(String, f64)>,
        Vec<String>,
        String,
    ) = p.query(&mut c).unwrap();
    assert_eq!(all.len(), n);
    assert!((0..n).all(|i| all[&format!("f{i:07}")] == val(i)));
    let mut keys = keys;
    keys.sort();
    assert_eq!(keys, (0..n).map(|i| format!("f{i:07}")).collect::<Vec<_>>());
    let mut vals = vals;
    vals.sort();
    assert_eq!(vals, (0..n).map(val).collect::<Vec<_>>());
    let mut members = members;
    members.sort();
    assert_eq!(members, (0..n).map(|i| format!("m{i:07}")).collect::<Vec<_>>());
    assert!(z.iter().enumerate().all(|(i, (m, s))| *m == format!("m{i:07}") && *s == i as f64));
    assert_eq!(l, (0..n).map(val).collect::<Vec<_>>());
    assert_eq!(pong, "PONG");
    let m = info(&mut c);
    assert!(num(&m, "output_reserved") <= num(&m, "output_reserve_unit"));
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Flux arrêté (le client ne lit pas) pendant que la collection est supprimée : l'en-tête
/// est parti, le reste est complété par des nil.
#[test]
fn a_stream_cut_short_is_padded_with_nils() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("streampad");
    let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(PORT);
    let n = 20_000usize;
    let val = "v".repeat(100);
    fill(&mut c, n / 1000, |p, i| {
        p.cmd("HSET").arg("h").arg(format!("f{i:07}")).arg(&val);
    });
    let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
    s.write_all(b"*2\r\n$7\r\nHGETALL\r\n$1\r\nh\r\n").unwrap();
    // ~2,5 Mo de réponse : le flux s'arrête sur le plafond de sortie (64 Kio) et les
    // tampons noyau, la clé disparaît entre-temps
    std::thread::sleep(Duration::from_millis(200));
    let _: i64 = redis::cmd("DEL").arg("h").query(&mut c).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut got = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    let tail = "$-1\r\n";
    loop {
        let k = s.read(&mut buf).unwrap();
        assert!(k > 0, "fermée avant la fin");
        got.extend_from_slice(&buf[..k]);
        // fin : 2n éléments lus
        let text = String::from_utf8_lossy(&got);
        let elems = text.matches("\r\n$").count() + text.starts_with('$') as usize;
        if text.starts_with(&format!("*{}\r\n", 2 * n)) && elems >= 2 * n && got.ends_with(b"\r\n") {
            let nils = text.matches(tail).count();
            let full = text.matches(val.as_str()).count();
            assert!(nils > 0, "la suppression doit couper le flux");
            assert!(full > 0, "le début doit être parti");
            assert_eq!(nils + 2 * full, 2 * n, "{nils} nil, {full} paires");
            break;
        }
    }
    // la connexion reste utilisable
    s.write_all(b"PING\r\n").unwrap();
    let k = s.read(&mut buf).unwrap();
    assert_eq!(&buf[..k], b"+PONG\r\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sous `maxmemory`, KEYS part en flux (une passe compte, la suivante émet) : réponse
/// exacte, motif et préfixe, dans l'ordre du pipeline.
#[test]
fn keys_is_streamed_whole() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("keysstream");
    let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(PORT);
    let n = 30_000usize;
    fill(&mut c, n / 1000, |p, i| {
        p.cmd("SET").arg(format!("user:{i:06}")).arg("x");
        if i % 3 == 0 {
            p.cmd("SET").arg(format!("other:{i:06}")).arg("y");
        }
    });
    let (all, users, fives, pong): (Vec<String>, Vec<String>, Vec<String>, String) = redis::pipe()
        .cmd("KEYS")
        .arg("*")
        .cmd("KEYS")
        .arg("user:*")
        .cmd("KEYS")
        .arg("*5")
        .cmd("PING")
        .query(&mut c)
        .unwrap();
    assert_eq!(all.len(), n + n / 3);
    let mut users = users;
    users.sort();
    assert_eq!(users, (0..n).map(|i| format!("user:{i:06}")).collect::<Vec<_>>());
    let expect = all.iter().filter(|k| k.ends_with('5')).count();
    assert_eq!(fives.len(), expect);
    assert!(fives.iter().all(|k| k.ends_with('5')));
    assert_eq!(pong, "PONG");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sous `maxmemory`, un abonné qui ne lit pas est fermé dès qu'il tient un seizième du
/// budget de sortie (32 Mo sans `maxmemory`) ; l'éditeur continue.
#[test]
fn a_slow_subscriber_is_closed_early_under_maxmemory() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("slowsub");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "48mb")]);
    let mut sub = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
    sub.write_all(b"*2\r\n$9\r\nSUBSCRIBE\r\n$2\r\nch\r\n").unwrap();
    let mut buf = [0u8; 256];
    let _ = sub.read(&mut buf).unwrap();
    let mut c = common::conn(PORT);
    let msg = vec![b'm'; 16 << 10];
    // 8 Mo publiés, l'abonné ne lit plus
    for _ in 0..512 {
        let _: i64 = redis::cmd("PUBLISH").arg("ch").arg(&msg).query(&mut c).unwrap();
    }
    let subs: i64 = redis::cmd("PUBLISH").arg("ch").arg("fin").query(&mut c).unwrap();
    assert_eq!(subs, 0, "l'abonné lent doit être fermé");
    assert!(server.peak_anon() <= 48 * MB, "pic {} o pour 48 Mo", server.peak_anon());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Save sous `maxmemory` plein (MEMORY_ARCH.md §10.5, SAVE_DESIGN.md « Save sans COW ») :
/// pendant le BGSAVE, les écritures continuent par l'éviction des nœuds déjà réglés par le
/// parcours, ou attendent qu'il en règle d'autres, au lieu de recevoir `-OOM` ; jamais
/// au-dessus du plafond (évincer dans des nœuds intacts les vidait dans les correctifs :
/// 12,7 Mio au-dessus de 64 Mio) ; le dump est la vue T0.
///
/// En release une save dure ~80 ms et la base au repos (cible de l'éviction de fond :
/// limite − 2 %, dépassée d'une tranche) absorbe ~8 000 écritures avant la première
/// éviction : une seule save n'exerçait presque rien. La marge est donc consommée juste
/// avant chaque T0, et les saves se suivent jusqu'à `enough` écritures (une suffit en debug).
fn save_under_eviction(name: &str, max_mb: u64, share: &str, enough: u64) {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    const MAX_ROUNDS: usize = 16;
    let dir = test_dir(name);
    let max = format!("{max_mb}mb");
    let server = spawn(
        PORT,
        &dir,
        &[
            ("RADIXOX_MAXMEMORY", max.as_str()),
            ("RADIXOX_MAXMEMORY_POLICY", "allkeys-random"),
            ("RADIXOX_SAVE_ZSTD", "0"),
            ("RADIXOX_SAVE_CPU_SHARE", share),
        ],
    );
    let mut c = common::conn(PORT);
    let val = vec![b'v'; 200];
    // ~2,5 fois les clés qui tiennent
    fill(&mut c, 400 * max_mb as usize / 64, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg(&val).ignore();
    });
    assert!(num(&settle(&mut c), "evicted_keys") > 0, "base pleine avant la save");
    // écritures et évictions pendant les saves, écritures qui ont consommé les marges
    let (mut during, mut oom, mut evicted, mut slack) = (0, 0, 0, 0);
    for round in 0..MAX_ROUNDS {
        if during >= enough {
            break;
        }
        // La marge laissée par l'éviction de fond est consommée : la base est à sa limite.
        let ev = num(&info(&mut c), "evicted_keys");
        for b in 0u64.. {
            let mut p = redis::pipe();
            for i in 0..100 {
                p.cmd("SET").arg(format!("k{round}:{b}:{i}")).arg(&val).ignore();
            }
            p.query::<()>(&mut c).unwrap();
            slack += 100;
            if num(&info(&mut c), "evicted_keys") > ev {
                break;
            }
            assert!(b < 400 * max_mb, "la base ne se remplit pas");
        }
        let m0 = info(&mut c);
        // même fenêtre d'exécution : aucune éviction de fond entre le compte et T0
        let (t0_keys, reply): (u64, String) = redis::pipe().cmd("DBSIZE").cmd("BGSAVE").query(&mut c).unwrap();
        assert_eq!(reply, "Background saving started");
        // Deux connexions écrivent à plein débit, leurs réponses jetées par un autre thread.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: Vec<_> = (0..2)
            .map(|w| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
                    let mut r = s.try_clone().unwrap();
                    let drain = std::thread::spawn(move || {
                        let mut buf = vec![0u8; 1 << 16];
                        while matches!(r.read(&mut buf), Ok(n) if n > 0) {}
                    });
                    let val = "v".repeat(200);
                    let mut i = 0;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let mut chunk = String::new();
                        for _ in 0..500 {
                            let key = format!("n{round}:{w}:{i:08}");
                            chunk.push_str(&format!("*3\r\n$3\r\nSET\r\n${}\r\n{key}\r\n$200\r\n{val}\r\n", key.len()));
                            i += 1;
                        }
                        s.write_all(chunk.as_bytes()).unwrap();
                    }
                    s.shutdown(std::net::Shutdown::Write).unwrap();
                    drain.join().unwrap();
                })
            })
            .collect();
        let end = Instant::now() + Duration::from_secs(60);
        let m = loop {
            let m = info(&mut c);
            if m["rdb_bgsave_in_progress"] == "0" {
                break m;
            }
            assert!(Instant::now() < end, "save trop longue");
            std::thread::sleep(Duration::from_millis(2));
        };
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for w in writers {
            w.join().unwrap();
        }
        assert_eq!(m["rdb_last_bgsave_status"], "ok");
        let delta = |k: &str| num(&m, k) - num(&m0, k);
        let (w, o, e) = (delta("total_commands_processed"), delta("oom_rejected_commands"), delta("evicted_keys"));
        eprintln!("save {round} : {w} écritures, {e} évictions, {o} -OOM");
        assert!(e > 0, "éviction pendant la save");
        (during, oom, evicted) = (during + w, oom + o, evicted + e);
        let file = std::fs::read(dir.join("dump.rxd")).unwrap();
        let dump = oxidart::parse_dump(oxidart::check_footer(&file).expect("pied valide")).expect("dump lisible");
        assert_eq!(dump.entries.len() as u64, t0_keys, "dump = vue T0");
        let after = format!("n{round}:");
        assert!(!dump.entries.iter().any(|e| e.key.starts_with(after.as_bytes())), "rien d'écrit après T0");
    }
    assert!(during >= enough, "{during} écritures seulement pendant les saves : le test n'exerce rien");
    assert!(evicted * 2 >= during, "{evicted} évictions pour {during} écritures : la base n'était pas pleine");
    // tampons de la save prêtés par la réserve du GC : rien n'est pris sur les données, une
    // clé évincée par clé écrite (mesuré 2026-12-17 : 0 à 2 -OOM sur 3 000 à 9 000, avant
    // le prêt 0 à 42 % et ~27 clés évincées par écriture)
    assert!(oom * 100 <= during, "{oom} -OOM sur {during} écritures pendant la save");
    // l'éviction de fond, elle, reconstitue à chaque save la marge consommée avant T0
    assert!(evicted <= 2 * (during + slack), "sur-éviction : {evicted} clés pour {during} écritures et {slack} avant T0");
    assert_eq!(num(&info(&mut c), "maxmemory_cap_violations"), 0);
    let peak = server.peak_anon();
    eprintln!("total : {during} écritures, {slack} avant T0, {evicted} évictions, {oom} -OOM, pic {} Kio", peak >> 10);
    assert!(peak <= max_mb * MB, "pic {peak} o pour {max_mb} Mio");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writes_keep_evicting_during_a_save() {
    save_under_eviction("save-evict", 64, "0.1", 30_000);
}

/// Save bridée : quand les écritures suivent, le parcours dure plus longtemps.
#[test]
fn writes_keep_evicting_during_a_throttled_save() {
    save_under_eviction("save-evict-slow", 64, "0.02", 30_000);
}

/// Grosse base : la save dure sans bride (~300 Mio écrits par save).
#[test]
#[ignore = "stress : gros et long, à lancer à la main sur le binaire release"]
fn writes_keep_evicting_during_a_big_save() {
    save_under_eviction("save-evict-big", 512, "0.1", 100_000);
}

/// BGSAVE sur une base pleine pendant que les écritures évincent : la mémoire de la save
/// est retirée de la limite des données en permanence (`save_mem`, `save_reserve`), le
/// registre oscille autour de cette limite, BGSAVE démarre donc toujours. Avant le
/// 2026-12-21, il exigeait le registre sous la limite des données (réserve comptée deux
/// fois) et répondait au hasard « not enough free memory for the save reserve ».
#[test]
fn bgsave_starts_on_a_full_base_under_writes() {
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("save-full");
    let server = spawn(
        PORT,
        &dir,
        &[("RADIXOX_MAXMEMORY", "64mb"), ("RADIXOX_MAXMEMORY_POLICY", "allkeys-random"), ("RADIXOX_SAVE_ZSTD", "0")],
    );
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut c = common::conn(PORT);
                let val = vec![b'v'; 200];
                let mut b = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut p = redis::pipe();
                    for i in 0..1000 {
                        p.cmd("SET").arg(format!("w{w}:{}", (b * 1000 + i) % 2_000_000)).arg(&val).ignore();
                    }
                    let _ = p.query::<()>(&mut c);
                    b += 1;
                }
            })
        })
        .collect();
    let mut c = common::conn(PORT);
    while num(&info(&mut c), "evicted_keys") == 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    for round in 0..8 {
        let reply: redis::RedisResult<String> = redis::cmd("BGSAVE").query(&mut c);
        assert_eq!(reply.as_deref(), Ok("Background saving started"), "BGSAVE n° {round} sur base pleine");
        while info(&mut c)["rdb_bgsave_in_progress"] != "0" {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(info(&mut c)["rdb_last_bgsave_status"], "ok");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    // une réserve qui ne tient pas sous la limite reste refusée
    let reply: redis::RedisResult<String> = redis::cmd("BGSAVE").arg("RESERVE").arg(32 * MB).query(&mut c);
    assert!(reply.is_err_and(|e| e.to_string().contains("not enough free memory")), "réserve de 32 Mo sur base pleine");
    assert_eq!(num(&info(&mut c), "maxmemory_cap_violations"), 0);
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mo", server.peak_anon());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tailles de valeur mélangées sous éviction (95 % de 8 o à 1 Kio, 5 % de 1 à 16 Kio),
/// clients pipelinés à plein débit, accès biaisé vers des clés chaudes : le registre ne
/// passe jamais `maxmemory`. Avant le 2026-12-21, l'admission comptait toute la table de
/// réemploi comme réutilisable, alors qu'une entrée ne sert que sa classe : jusqu'à
/// 2 000 charges en infraction par passage à 64 Mio sous `allkeys-lru` (MEMORY_ARCH.md
/// §10.8).
#[cfg(feature = "eviction")]
#[test]
fn mixed_value_sizes_never_cross_the_cap() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("mixed_sizes");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb"), ("RADIXOX_MAXMEMORY_POLICY", "allkeys-lru")]);
    // ~4 × les clés qui tiennent (valeur moyenne ~920 o)
    const SPACE: u64 = 300_000;
    // Frames RESP préparées d'avance (un client `redis` en debug n'atteint pas le débit
    // qui déclenchait le dépassement) : `fill` = SET seuls, sinon moitié SET moitié GET.
    let frames = |seed: u64, fill: bool| {
        let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ seed.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mut out = Vec::new();
        for _ in 0..4096 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let size = if x % 100 < 95 { 8 + (x >> 8) % 1017 } else { 1100 + (x >> 8) % 15_000 };
            // biais vers les petites clés (u², comme un accès Zipf grossier)
            let u = (x >> 32) as f64 / u32::MAX as f64;
            let key = format!("key:{}", (u * u * SPACE as f64) as u64);
            if fill || x % 2 == 0 {
                out.extend_from_slice(format!("*3\r\n$3\r\nSET\r\n${}\r\n{key}\r\n${size}\r\n", key.len()).as_bytes());
                out.resize(out.len() + size as usize, b'v');
                out.extend_from_slice(b"\r\n");
            } else {
                out.extend_from_slice(format!("*2\r\n$3\r\nGET\r\n${}\r\n{key}\r\n", key.len()).as_bytes());
            }
        }
        out
    };
    let clients: Vec<_> = (0..16u64)
        .map(|t| {
            let (fill, mixed) = (frames(2 * t + 1, true), frames(2 * t + 2, false));
            std::thread::spawn(move || {
                let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
                let mut r = s.try_clone().unwrap();
                // les réponses sont jetées : seul compte ce que le serveur tient
                let drain = std::thread::spawn(move || {
                    let mut buf = vec![0u8; 1 << 16];
                    while matches!(r.read(&mut buf), Ok(n) if n > 0) {}
                });
                // remplissage, puis bascule : le moment où la table de réemploi est la
                // plus pleine
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(6) {
                    let chunk = if start.elapsed() < Duration::from_secs(2) { &fill } else { &mixed };
                    if s.write_all(chunk).is_err() {
                        break;
                    }
                }
                let _ = s.shutdown(std::net::Shutdown::Write);
                let _ = drain.join();
            })
        })
        .collect();
    for t in clients {
        t.join().unwrap();
    }
    let mut c = common::conn(PORT);
    let m = info(&mut c);
    assert!(num(&m, "evicted_keys") > 10_000, "le serveur doit évincer");
    assert_eq!(num(&m, "maxmemory_cap_violations"), 0, "plus grand dépassement : {} o", num(&m, "maxmemory_cap_over_max"));
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mo", server.peak_anon());
    let _ = std::fs::remove_dir_all(&dir);
}
