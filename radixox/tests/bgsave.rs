//! BGSAVE de bout en bout : le serveur écrit `dump.rxd` dans `RADIXOX_DIR`,
//! le fichier se relit avec `check_footer` + `parse_dump`.

use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use oxidart::{Value, check_footer, parse_dump};

mod common;
use common::SpawnTied;
use std::sync::LazyLock;

static PORT: LazyLock<u16> = LazyLock::new(common::free_port);
static PORT_ERR: LazyLock<u16> = LazyLock::new(common::free_port);

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Dump brut (le test relit le format avec `check_footer` + `parse_dump`).
fn start(dir: &PathBuf) -> Server {
    start_with(*PORT, dir, &[("RADIXOX_SAVE_ZSTD", "0")])
}

fn start_on(port: u16, dir: &PathBuf) -> Server {
    start_with(port, dir, &[])
}

fn start_with(port: u16, dir: &PathBuf, env: &[(&str, &str)]) -> Server {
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
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Server(child);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("radixox n'a pas démarré sur {port}");
}

#[test]
fn bgsave_writes_a_readable_dump() {
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _server = start(&dir);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT))
        .unwrap()
        .get_connection()
        .unwrap();

    // > 2 Mo de valeurs : plusieurs écritures.
    const N: usize = 30_000;
    let val = "x".repeat(100);
    let mut pipe = redis::pipe();
    for i in 0..N {
        pipe.cmd("SET").arg(format!("k:{i}")).arg(&val).ignore();
    }
    pipe.cmd("INCRBY").arg("n").arg(42).ignore();
    pipe.cmd("HSET").arg("h").arg("f1").arg("a").arg("f2").arg("b").ignore();
    pipe.cmd("SADD").arg("s").arg("m1").arg("m2").arg("m3").ignore();
    pipe.cmd("SET").arg("t").arg("ttl").arg("EX").arg(1000).ignore();
    pipe.query::<()>(&mut c).unwrap();

    let reply: String = redis::cmd("BGSAVE").query(&mut c).unwrap();
    assert_eq!(reply, "Background saving started");

    let path = dir.join("dump.rxd");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "dump.rxd absent après 10 s");
        std::thread::sleep(Duration::from_millis(20));
    }
    // `dump.rxd` n'apparaît qu'au rename, après le fsync du fichier : il est
    // complet dès qu'il existe.
    let file = std::fs::read(&path).unwrap();
    assert!(!dir.join("dump.rxd.tmp").exists());

    let dump = parse_dump(check_footer(&file).expect("pied valide")).expect("dump lisible");
    assert_eq!(dump.entries.len(), N + 4);
    let get = |k: &str| dump.entries.iter().find(|e| e.key == k.as_bytes()).unwrap();
    assert!(matches!(&get("k:123").value, Value::String(v) if v.as_ref() == val.as_bytes()));
    assert!(matches!(get("n").value, Value::Int(42)));
    match &get("h").value {
        Value::Hash(p) => assert_eq!(p.len(), 2),
        v => panic!("h : {v:?}"),
    }
    match &get("s").value {
        Value::Set(m) => assert_eq!(m.len(), 3),
        v => panic!("s : {v:?}"),
    }
    let t = get("t");
    assert!(matches!(t.ttl, Some(ms) if ms > 990_000 && ms <= 1_000_000), "ttl {:?}", t.ttl);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bgsave_failure_releases_the_save_slot() {
    // Dossier inexistant : la création du fichier échoue.
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-absent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _server = start_on(*PORT_ERR, &dir);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_ERR))
        .unwrap()
        .get_connection()
        .unwrap();
    redis::cmd("SET").arg("a").arg("b").query::<()>(&mut c).unwrap();

    // Le fichier est ouvert tout de suite : l'échec est répondu directement.
    match redis::cmd("BGSAVE").query::<String>(&mut c) {
        Ok(r) => assert_eq!(r, "Background saving started"),
        Err(e) => assert!(e.to_string().contains("No such file"), "{e}"),
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match redis::cmd("BGSAVE").query::<String>(&mut c) {
            Ok(r) => {
                assert_eq!(r, "Background saving started");
                break;
            }
            Err(e) if e.to_string().contains("No such file") => break,
            Err(e) => assert!(e.to_string().contains("in progress"), "{e}"),
        }
        assert!(Instant::now() < deadline, "save jamais libérée après l'échec");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!dir.exists());
}

static PORT_RELOAD: LazyLock<u16> = LazyLock::new(common::free_port);

/// Étape 8 : BGSAVE, arrêt, redémarrage sur le même `RADIXOX_DIR` ; tout est
/// relu (String, Int, Hash, Set, TTL).
#[test]
fn restart_reloads_the_dump() {
    let dir = std::env::temp_dir().join(format!("radixox-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("redis://127.0.0.1:{}", *PORT_RELOAD);
    const N: usize = 20_000;
    {
        let _server = start_on(*PORT_RELOAD, &dir);
        let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
        let mut pipe = redis::pipe();
        for i in 0..N {
            pipe.cmd("SET").arg(format!("user:{i}")).arg(format!("valeur-{i}")).ignore();
        }
        pipe.cmd("INCRBY").arg("n").arg(-7).ignore();
        pipe.cmd("HSET").arg("h").arg("f1").arg("a").arg("f2").arg("b").ignore();
        pipe.cmd("SADD").arg("s").arg("m1").arg("m2").ignore();
        pipe.cmd("SET").arg("t").arg("ttl").arg("EX").arg(1000).ignore();
        // bitsets : un classique (dense en bas), un compact (offsets lointains)
        for i in 0..500u32 {
            pipe.cmd("SETBIT").arg("bits:dense").arg(i * 3).arg(1).ignore();
            pipe.cmd("SETBIT").arg("bits:sparse").arg(i.wrapping_mul(2_654_435_761)).arg(1).ignore();
        }
        pipe.query::<()>(&mut c).unwrap();
        let _: String = redis::cmd("BGSAVE").query(&mut c).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("dump.rxd").exists() {
            assert!(Instant::now() < deadline, "dump.rxd absent après 10 s");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let _server = start_on(*PORT_RELOAD, &dir);
    let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
    let size: usize = redis::cmd("DBSIZE").query(&mut c).unwrap();
    assert_eq!(size, N + 6);
    let n: i64 = redis::cmd("BITCOUNT").arg("bits:dense").query(&mut c).unwrap();
    assert_eq!(n, 500);
    let n: i64 = redis::cmd("BITCOUNT").arg("bits:sparse").query(&mut c).unwrap();
    assert_eq!(n, 500);
    let b: i64 = redis::cmd("GETBIT").arg("bits:sparse").arg(7u32.wrapping_mul(2_654_435_761)).query(&mut c).unwrap();
    assert_eq!(b, 1);
    let p: i64 = redis::cmd("BITPOS").arg("bits:dense").arg(0).query(&mut c).unwrap();
    assert_eq!(p, 1);
    for i in [0, 1, 10, 123, N - 1] {
        let v: String = redis::cmd("GET").arg(format!("user:{i}")).query(&mut c).unwrap();
        assert_eq!(v, format!("valeur-{i}"));
    }
    let n: i64 = redis::cmd("INCR").arg("n").query(&mut c).unwrap();
    assert_eq!(n, -6);
    let h: Vec<String> = redis::cmd("HMGET").arg("h").arg("f1").arg("f2").query(&mut c).unwrap();
    assert_eq!(h, ["a", "b"]);
    let s: usize = redis::cmd("SCARD").arg("s").query(&mut c).unwrap();
    assert_eq!(s, 2);
    let ttl: i64 = redis::cmd("TTL").arg("t").query(&mut c).unwrap();
    assert!(ttl > 990 && ttl <= 1000, "ttl {ttl}");
    // L'arbre rechargé accepte les écritures (splits sur des nœuds rechargés).
    redis::cmd("SET").arg("user:1x").arg("y").query::<()>(&mut c).unwrap();
    let v: String = redis::cmd("GET").arg("user:1").query(&mut c).unwrap();
    assert_eq!(v, "valeur-1");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Dump corrompu : le serveur refuse de démarrer (et ne l'écrase pas).
#[test]
fn corrupted_dump_prevents_startup() {
    let dir = std::env::temp_dir().join(format!("radixox-corrupt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("dump.rxd"), b"RXDB pas un dump").unwrap();
    let mut child = Command::new(common::server_bin())
        .env("RADIXOX_PORT", common::free_port().to_string())
        .env("RADIXOX_DIR", &dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_tied()
        .expect("spawn radixox");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("le serveur a démarré malgré un dump corrompu");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    assert_eq!(std::fs::read(dir.join("dump.rxd")).unwrap(), b"RXDB pas un dump");
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_ZSTD: LazyLock<u16> = LazyLock::new(common::free_port);

/// BGSAVE compressé (zstd 3, petit tampon : le DFS attend le compresseur),
/// puis redémarrage en mode brut : le format est reconnu au magic.
#[test]
fn compressed_bgsave_reloads() {
    let dir = std::env::temp_dir().join(format!("radixox-zstd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("redis://127.0.0.1:{}", *PORT_ZSTD);
    const N: usize = 50_000;
    {
        let env = [("RADIXOX_SAVE_ZSTD", "3")];
        let _server = start_with(*PORT_ZSTD, &dir, &env);
        let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
        let mut pipe = redis::pipe();
        for i in 0..N {
            pipe.cmd("SET").arg(format!("user:{i}")).arg(format!("{{\"id\":{i},\"nom\":\"user{i}\"}}")).ignore();
        }
        pipe.cmd("HSET").arg("h").arg("f1").arg("a").ignore();
        pipe.query::<()>(&mut c).unwrap();
        let _: String = redis::cmd("BGSAVE").query(&mut c).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("dump.rxd").exists() {
            assert!(Instant::now() < deadline, "dump.rxd absent après 10 s");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let file = std::fs::read(dir.join("dump.rxd")).unwrap();
    assert_eq!(&file[..4], &[0x28, 0xB5, 0x2F, 0xFD], "pas une frame zstd");

    let _server = start_with(*PORT_ZSTD, &dir, &[("RADIXOX_SAVE_ZSTD", "0")]);
    let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
    let size: usize = redis::cmd("DBSIZE").query(&mut c).unwrap();
    assert_eq!(size, N + 1);
    let v: String = redis::cmd("GET").arg("user:4242").query(&mut c).unwrap();
    assert_eq!(v, "{\"id\":4242,\"nom\":\"user4242\"}");
    let h: String = redis::cmd("HGET").arg("h").arg("f1").query(&mut c).unwrap();
    assert_eq!(h, "a");
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_SAVE: LazyLock<u16> = LazyLock::new(common::free_port);

/// SAVE bloquante : le fichier est en place quand la réponse arrive.
#[test]
fn save_is_synchronous_and_reloads() {
    let dir = std::env::temp_dir().join(format!("radixox-save-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("redis://127.0.0.1:{}", *PORT_SAVE);
    {
        let _server = start_on(*PORT_SAVE, &dir);
        let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
        let mut pipe = redis::pipe();
        for i in 0..20_000 {
            pipe.cmd("SET").arg(format!("k:{i}")).arg(i).ignore();
        }
        pipe.query::<()>(&mut c).unwrap();
        let reply: String = redis::cmd("SAVE").query(&mut c).unwrap();
        assert_eq!(reply, "OK");
        assert!(dir.join("dump.rxd").exists(), "dump absent après SAVE");
        assert!(!dir.join("dump.rxd.tmp").exists());
    }
    let _server = start_on(*PORT_SAVE, &dir);
    let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
    let size: usize = redis::cmd("DBSIZE").query(&mut c).unwrap();
    assert_eq!(size, 20_000);
    let v: String = redis::cmd("GET").arg("k:777").query(&mut c).unwrap();
    assert_eq!(v, "777");
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_SIG: LazyLock<u16> = LazyLock::new(common::free_port);

/// SIGTERM avec `RADIXOX_SAVE_ON_EXIT=1` : save, sortie propre, reload.
#[test]
fn sigterm_saves_before_exit() {
    let dir = std::env::temp_dir().join(format!("radixox-sigterm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("redis://127.0.0.1:{}", *PORT_SIG);
    let mut server = start_with(*PORT_SIG, &dir, &[("RADIXOX_SAVE_ON_EXIT", "1")]);
    {
        let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
        redis::cmd("SET").arg("a").arg("1").query::<()>(&mut c).unwrap();
        redis::cmd("HSET").arg("h").arg("f").arg("v").query::<()>(&mut c).unwrap();
    }
    let pid = server.0.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = server.0.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < deadline, "le serveur ne s'est pas arrêté");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status:?}");
    assert!(dir.join("dump.rxd").exists());

    let _server = start_on(*PORT_SIG, &dir);
    let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
    let v: String = redis::cmd("GET").arg("a").query(&mut c).unwrap();
    assert_eq!(v, "1");
    let f: String = redis::cmd("HGET").arg("h").arg("f").query(&mut c).unwrap();
    assert_eq!(f, "v");
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_AUTO: LazyLock<u16> = LazyLock::new(common::free_port);
static PORT_MISCONF: LazyLock<u16> = LazyLock::new(common::free_port);

fn info_field(c: &mut redis::Connection, name: &str) -> String {
    let info: String = redis::cmd("INFO").query(c).unwrap();
    info.lines()
        .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(':')))
        .unwrap_or_else(|| panic!("{name} absent d'INFO"))
        .trim()
        .to_string()
}

/// `RADIXOX_SAVE="1 2"` : deux écritures et plus d'une seconde depuis le
/// démarrage déclenchent un BGSAVE ; INFO persistence et LASTSAVE suivent.
#[test]
fn autosave_rule_triggers_bgsave() {
    let dir = std::env::temp_dir().join(format!("radixox-autosave-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _server = start_with(*PORT_AUTO, &dir, &[("RADIXOX_SAVE", "1 2")]);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_AUTO)).unwrap().get_connection().unwrap();
    let boot: i64 = redis::cmd("LASTSAVE").query(&mut c).unwrap();
    redis::cmd("SET").arg("a").arg("1").query::<()>(&mut c).unwrap();
    assert_eq!(info_field(&mut c, "rdb_changes_since_last_save"), "1");
    std::thread::sleep(Duration::from_millis(1300));
    assert_eq!(info_field(&mut c, "rdb_saves"), "0", "une seule écriture : la règle en demande deux");
    redis::cmd("MSET").arg("b").arg("2").arg("c").arg("3").query::<()>(&mut c).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while info_field(&mut c, "rdb_saves") != "1" {
        assert!(Instant::now() < deadline, "pas de save automatique");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(info_field(&mut c, "rdb_last_bgsave_status"), "ok");
    assert_eq!(info_field(&mut c, "rdb_changes_since_last_save"), "0");
    assert_eq!(info_field(&mut c, "rdb_bgsave_in_progress"), "0");
    let last: i64 = redis::cmd("LASTSAVE").query(&mut c).unwrap();
    assert!(last >= boot);
    assert!(dir.join("dump.rxd").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Dossier sans droit d'écriture : le BGSAVE échoue, les écritures sont
/// refusées (`stop-writes-on-bgsave-error`), les lectures passent.
#[test]
fn failed_bgsave_refuses_writes() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("radixox-misconf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _server = start_with(*PORT_MISCONF, &dir, &[("RADIXOX_SAVE", "3600 1")]);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_MISCONF)).unwrap().get_connection().unwrap();
    redis::cmd("SET").arg("a").arg("1").query::<()>(&mut c).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Le fichier est créé hors de la boucle : comme chez Valkey (enfant
    // forké), BGSAVE répond qu'elle démarre, puis échoue.
    let r: String = redis::cmd("BGSAVE").query(&mut c).unwrap();
    assert_eq!(r, "Background saving started");
    let deadline = Instant::now() + Duration::from_secs(3);
    while info_field(&mut c, "rdb_last_bgsave_status") != "err" {
        assert!(Instant::now() < deadline, "BGSAVE dans un dossier en lecture seule");
        std::thread::sleep(Duration::from_millis(20));
    }
    let w: redis::RedisResult<()> = redis::cmd("SET").arg("b").arg("2").query(&mut c);
    assert!(w.unwrap_err().to_string().contains("MISCONF"));
    let v: String = redis::cmd("GET").arg("a").query(&mut c).unwrap();
    assert_eq!(v, "1");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_SPILL: LazyLock<u16> = LazyLock::new(common::free_port);

/// Save sans COW sous `maxmemory` (écritures de fichiers en `O_DIRECT`) : tout est réécrit
/// juste après le BGSAVE, les clés T0 partent dans les correctifs, vidés sur disque
/// (`<tmp>.cow`) puis relus à la fin du dump. Le dump est la vue T0, les temporaires
/// disparaissent.
#[test]
fn bgsave_under_writes_spills_patches_and_dumps_t0() {
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-spill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _server = start_with(*PORT_SPILL, &dir, &[("RADIXOX_SAVE_ZSTD", "0"), ("RADIXOX_MAXMEMORY", "512mb")]);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_SPILL))
        .unwrap()
        .get_connection()
        .unwrap();
    const N: usize = 200_000;
    let val = |i: usize, tag: &str| format!("{tag}-{i:08}-{}", "y".repeat(40));
    // envoi brut (un pipeline du client redis de 200 000 commandes prend ~30 s en debug),
    // écrit par un thread pendant qu'on lit les réponses (sinon le budget de sortie du
    // serveur sous `maxmemory` l'arrête de lire)
    let raw = TcpStream::connect(("127.0.0.1", *PORT_SPILL)).unwrap();
    let send = |head: &str, tag: &str| {
        use std::io::{Read, Write};
        let mut buf = String::from(head);
        for i in 0..N {
            buf.push_str(&format!("SET s:{i:06} {}\r\n", val(i, tag)));
        }
        let mut w = raw.try_clone().unwrap();
        let writer = std::thread::spawn(move || w.write_all(buf.as_bytes()).unwrap());
        let want = N * "+OK\r\n".len() + if head.is_empty() { 0 } else { "+Background saving started\r\n".len() };
        let mut got = vec![0; want];
        (&raw).read_exact(&mut got).unwrap();
        writer.join().unwrap();
        String::from_utf8(got).unwrap()
    };
    send("", "t0");
    // BGSAVE et la réécriture dans le même envoi : elle arrive devant le parcours
    assert!(send("BGSAVE\r\n", "new").starts_with("+Background saving started\r\n"));

    let path = dir.join("dump.rxd");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() || info_field(&mut c, "rdb_bgsave_in_progress") != "0" {
        assert!(Instant::now() < deadline, "save pas finie après 30 s");
        std::thread::sleep(Duration::from_millis(20));
    }
    let spilled: u64 = info_field(&mut c, "rdb_last_bgsave_cow_spilled").parse().unwrap();
    assert!(spilled > 0, "correctifs vidés sur disque");
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["dump.rxd"], "temporaires supprimés");
    let file = std::fs::read(&path).unwrap();
    let dump = parse_dump(check_footer(&file).expect("pied valide")).expect("dump lisible");
    assert_eq!(dump.entries.len(), N);
    for e in &dump.entries {
        let i: usize = std::str::from_utf8(&e.key[2..]).unwrap().parse().unwrap();
        assert!(matches!(&e.value, Value::String(v) if v.as_ref() == val(i, "t0").as_bytes()), "vue T0 pour {i}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_DIRECT: LazyLock<u16> = LazyLock::new(common::free_port);

/// Le descripteur `fd` du processus `proc` (`/proc/<pid>`) est en `O_DIRECT` ; `None` : fermé
/// entre-temps.
fn is_direct(proc: &std::path::Path, fd: &std::ffi::OsStr) -> Option<bool> {
    let info = std::fs::read_to_string(proc.join("fdinfo").join(fd)).ok()?;
    let flags = info.lines().find_map(|l| l.strip_prefix("flags:")).expect("drapeaux");
    let flags = u32::from_str_radix(flags.trim(), 8).unwrap();
    Some(flags & rustix::fs::OFlags::DIRECT.bits() != 0)
}

static PORT_AOF_DIRECT: LazyLock<u16> = LazyLock::new(common::free_port);

/// L'AOF aussi s'écrit en `O_DIRECT` sans `maxmemory`, et se relit après un `kill -9`.
#[test]
fn aof_skips_the_page_cache_without_maxmemory() {
    let dir = std::env::temp_dir().join(format!("radixox-aof-nocache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let env = [("RADIXOX_APPENDONLY", "yes"), ("RADIXOX_APPENDFSYNC", "always")];
    let server = start_with(*PORT_AOF_DIRECT, &dir, &env);
    let mut c = common::conn(*PORT_AOF_DIRECT);
    // une écriture à la fois : tailles et débuts de bloc quelconques
    for i in 0..200 {
        let _: () = redis::cmd("SET").arg(format!("k{i}")).arg("v".repeat(i * 7)).query(&mut c).unwrap();
    }
    let proc = PathBuf::from(format!("/proc/{}", server.0.id()));
    let segments: Vec<bool> = std::fs::read_dir(proc.join("fd"))
        .unwrap()
        .flatten()
        .filter(|fd| std::fs::read_link(fd.path()).is_ok_and(|f| f.starts_with(&dir) && f.is_file()))
        .filter_map(|fd| is_direct(&proc, &fd.file_name()))
        .collect();
    assert_eq!(segments, [true], "le segment, en O_DIRECT");
    drop(server);

    let _server = start_with(*PORT_AOF_DIRECT, &dir, &env);
    let mut c = common::conn(*PORT_AOF_DIRECT);
    for i in 0..200 {
        let v: String = redis::cmd("GET").arg(format!("k{i}")).query(&mut c).unwrap();
        assert_eq!(v, "v".repeat(i * 7));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sans `maxmemory` aussi, les fichiers d'une save s'écrivent en `O_DIRECT` : par le cache de
/// pages, le disque recevait des centaines de Mio d'un coup et les `fsync` de l'AOF
/// attendaient derrière. Regardé dans `/proc` pendant la save : aucun fichier temporaire
/// n'a d'octets sans le drapeau.
#[test]
fn save_files_skip_the_page_cache_without_maxmemory() {
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-direct-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let server = start_with(*PORT_DIRECT, &dir, &[("RADIXOX_SAVE_ZSTD", "0")]);
    let proc = PathBuf::from(format!("/proc/{}", server.0.id()));
    let mut c = common::conn(*PORT_DIRECT);
    const N: usize = 2_000;
    let mut p = redis::pipe();
    for i in 0..N {
        p.cmd("SET").arg(format!("k:{i:05}")).arg(vec![b'v'; 16 << 10]).ignore();
    }
    p.query::<()>(&mut c).unwrap();
    let _: String = redis::cmd("BGSAVE").query(&mut c).unwrap();

    let path = dir.join("dump.rxd");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen = 0;
    while !path.exists() {
        assert!(Instant::now() < deadline, "save pas finie après 30 s");
        for fd in std::fs::read_dir(proc.join("fd")).unwrap().flatten() {
            let Ok(file) = std::fs::read_link(fd.path()) else { continue };
            // drapeaux lus après la taille : posés avant la première écriture
            let written = std::fs::metadata(fd.path()).map_or(0, |m| m.len());
            if !file.starts_with(&dir) || written == 0 {
                continue;
            }
            let Some(direct) = is_direct(&proc, &fd.file_name()) else { continue };
            assert!(direct, "{} : {written} octets sans O_DIRECT", file.display());
            seen += 1;
        }
    }
    assert!(seen > 0, "aucun fichier vu pendant la save");
    let file = std::fs::read(&path).unwrap();
    assert_eq!(parse_dump(check_footer(&file).expect("pied valide")).expect("dump lisible").entries.len(), N);
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_BIG: LazyLock<u16> = LazyLock::new(common::free_port);

/// Grandes chaînes écrasées pendant un BGSAVE sous `maxmemory` : gardées par un clone dans
/// la pile des grosses valeurs (tampon prêté par la pioche), dépilées vers les correctifs
/// en priorité ; le dump est la vue T0, aucune recopie.
#[test]
fn bgsave_keeps_big_values_overwritten_during_the_save() {
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-big-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _server = start_with(*PORT_BIG, &dir, &[("RADIXOX_SAVE_ZSTD", "0"), ("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_BIG)).unwrap().get_connection().unwrap();
    const N: usize = 300;
    let val = |i: usize, tag: &str| format!("{tag}-{i:04}-{}", "z".repeat(40_000));
    let raw = TcpStream::connect(("127.0.0.1", *PORT_BIG)).unwrap();
    let send = |head: &str, tag: &str| {
        use std::io::{Read, Write};
        let mut buf = String::from(head);
        // de la fin vers le début : la save parcourt les clés dans l'ordre, des écrasements
        // dans le même ordre peuvent rester derrière elle et ne rien lui prendre
        for i in (0..N).rev() {
            buf.push_str(&format!("SET b:{i:04} {}\r\n", val(i, tag)));
        }
        let mut w = raw.try_clone().unwrap();
        let writer = std::thread::spawn(move || w.write_all(buf.as_bytes()).unwrap());
        let want = N * "+OK\r\n".len() + if head.is_empty() { 0 } else { "+Background saving started\r\n".len() };
        let mut got = vec![0; want];
        (&raw).read_exact(&mut got).unwrap();
        writer.join().unwrap();
        String::from_utf8(got).unwrap()
    };
    send("", "t0");
    assert!(send("BGSAVE\r\n", "new").starts_with("+Background saving started\r\n"));
    let path = dir.join("dump.rxd");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() || info_field(&mut c, "rdb_bgsave_in_progress") != "0" {
        assert!(Instant::now() < deadline, "save pas finie après 30 s");
        std::thread::sleep(Duration::from_millis(20));
    }
    let heavy: u64 = info_field(&mut c, "save_cow_heavy").parse().unwrap();
    assert!(heavy > 0, "grandes chaînes gardées par la pile");
    assert_eq!(info_field(&mut c, "save_cow_big_inline"), "0", "aucune recopie");
    let file = std::fs::read(&path).unwrap();
    let dump = parse_dump(check_footer(&file).expect("pied valide")).expect("dump lisible");
    assert_eq!(dump.entries.len(), N);
    for e in &dump.entries {
        let i: usize = std::str::from_utf8(&e.key[2..]).unwrap().parse().unwrap();
        assert!(matches!(&e.value, Value::String(v) if v.as_ref() == val(i, "t0").as_bytes()), "vue T0 pour {i}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_BIGC: LazyLock<u16> = LazyLock::new(common::free_port);
static PORT_BIGC_RELOAD: LazyLock<u16> = LazyLock::new(common::free_port);

/// Conteneurs à grosses valeurs (Hash, Set, ZSet, List) écrasés dans le même envoi que le
/// BGSAVE, sous `maxmemory` : les grosses valeurs vidées vont dans la pile (aucune
/// recopie), le dump rechargé est T0.
#[test]
fn bgsave_keeps_big_container_values_overwritten_during_the_save() {
    use std::collections::BTreeMap;
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-bigc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let big = |tag: &str, i: usize| format!("{tag}-{i:04}-{}", "q".repeat(20_000));
    let small = |tag: &str, i: usize| format!("{tag}-{i}");
    // vue T0 attendue, par type
    let mut hashes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut sets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut zsets: BTreeMap<String, Vec<(String, f64)>> = BTreeMap::new();
    let mut lists: BTreeMap<String, Vec<String>> = BTreeMap::new();
    {
        let _server = start_with(*PORT_BIGC, &dir, &[("RADIXOX_SAVE_ZSTD", "0"), ("RADIXOX_MAXMEMORY", "64mb")]);
        let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_BIGC)).unwrap().get_connection().unwrap();
        let mut pipe = redis::pipe();
        for k in 0..30 {
            let key = format!("h:{k}");
            let f: BTreeMap<_, _> = (0..20).map(|i| (format!("f{i:02}"), if i % 10 == 0 { big("hv", i) } else { small("hv", i) })).collect();
            let cmd = pipe.cmd("HSET").arg(&key);
            for (a, b) in &f {
                cmd.arg(a).arg(b);
            }
            cmd.ignore();
            hashes.insert(key, f);
            let key = format!("s:{k}");
            let m: Vec<_> = (0..20).map(|i| if i % 10 == 0 { big("sm", i) } else { small("sm", i) }).collect();
            pipe.cmd("SADD").arg(&key).arg(&m).ignore();
            sets.insert(key, m);
        }
        for k in 0..4 {
            let key = format!("z:{k}");
            let m: Vec<_> = (0..200).map(|i| (if i % 40 == 0 { big("zm", i) } else { small("zm", i) }, i as f64)).collect();
            let cmd = pipe.cmd("ZADD").arg(&key);
            for (mm, s) in &m {
                cmd.arg(*s).arg(mm);
            }
            cmd.ignore();
            zsets.insert(key, m);
        }
        for k in 0..10 {
            let key = format!("l:{k}");
            let v: Vec<_> = (0..120).map(|i| if i % 30 == 0 { big("lv", i) } else { small("lv", i) }).collect();
            pipe.cmd("RPUSH").arg(&key).arg(&v).ignore();
            lists.insert(key, v);
        }
        pipe.query::<()>(&mut c).unwrap();
        // BGSAVE et les écrasements dans le même envoi
        let mut pipe = redis::pipe();
        pipe.cmd("BGSAVE").ignore();
        for k in 0..30 {
            pipe.cmd("HSET").arg(format!("h:{k}")).arg("f00").arg("neuf").ignore();
            pipe.cmd("HDEL").arg(format!("h:{k}")).arg("f10").arg("f05").ignore();
            pipe.cmd("SREM").arg(format!("s:{k}")).arg(big("sm", 0)).ignore();
            pipe.cmd("SADD").arg(format!("s:{k}")).arg("neuf").ignore();
        }
        for k in 0..4 {
            pipe.cmd("ZREM").arg(format!("z:{k}")).arg(big("zm", 40)).ignore();
            pipe.cmd("ZADD").arg(format!("z:{k}")).arg(-5).arg(small("zm", 3)).ignore();
        }
        for k in 0..10 {
            pipe.cmd("LSET").arg(format!("l:{k}")).arg(0).arg("neuf").ignore();
            pipe.cmd("LSET").arg(format!("l:{k}")).arg(60).arg("neuf").ignore();
            pipe.cmd("RPOP").arg(format!("l:{k}")).arg(10).ignore();
        }
        pipe.query::<()>(&mut c).unwrap();
        let path = dir.join("dump.rxd");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.exists() || info_field(&mut c, "rdb_bgsave_in_progress") != "0" {
            assert!(Instant::now() < deadline, "save pas finie après 30 s");
            std::thread::sleep(Duration::from_millis(20));
        }
        let heavy: u64 = info_field(&mut c, "save_cow_heavy").parse().unwrap();
        assert!(heavy > 0, "grosses valeurs gardées par la pile");
        assert_eq!(info_field(&mut c, "save_cow_big_inline"), "0", "aucune recopie");
    }
    let _server = start_with(*PORT_BIGC_RELOAD, &dir, &[]);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_BIGC_RELOAD)).unwrap().get_connection().unwrap();
    for (k, want) in &hashes {
        let got: BTreeMap<String, String> = redis::cmd("HGETALL").arg(k).query(&mut c).unwrap();
        assert!(&got == want, "{k} : vue T0");
    }
    for (k, want) in &sets {
        let mut got: Vec<String> = redis::cmd("SMEMBERS").arg(k).query(&mut c).unwrap();
        let mut want = want.clone();
        got.sort();
        want.sort();
        assert!(got == want, "{k} : vue T0");
    }
    for (k, want) in &zsets {
        let got: Vec<(String, f64)> = redis::cmd("ZRANGE").arg(k).arg(0).arg(-1).arg("WITHSCORES").query(&mut c).unwrap();
        assert!(&got == want, "{k} : vue T0");
    }
    for (k, want) in &lists {
        let got: Vec<String> = redis::cmd("LRANGE").arg(k).arg(0).arg(-1).query(&mut c).unwrap();
        assert!(&got == want, "{k} : vue T0");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_CONT: LazyLock<u16> = LazyLock::new(common::free_port);
static PORT_CONT_RELOAD: LazyLock<u16> = LazyLock::new(common::free_port);

/// Conteneurs modifiés puis supprimés dans le même envoi que le BGSAVE, sous `maxmemory` :
/// gardés dans la pile et écrits dans le flux des correctifs après leurs morceaux ; le
/// dump rechargé est T0.
#[test]
fn bgsave_keeps_containers_deleted_during_the_save() {
    use std::collections::BTreeMap;
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-cont-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    const N: usize = 5_000;
    let mut hashes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    {
        let _server = start_with(*PORT_CONT, &dir, &[("RADIXOX_SAVE_ZSTD", "0"), ("RADIXOX_MAXMEMORY", "64mb")]);
        let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_CONT)).unwrap().get_connection().unwrap();
        let mut pipe = redis::pipe();
        for k in 0..N {
            let key = format!("h:{k:05}");
            let f: BTreeMap<_, _> = (0..40).map(|i| (format!("f{i:02}"), format!("v{k}-{i}"))).collect();
            let cmd = pipe.cmd("HSET").arg(&key);
            for (a, b) in &f {
                cmd.arg(a).arg(b);
            }
            cmd.ignore();
            hashes.insert(key, f);
        }
        pipe.query::<()>(&mut c).unwrap();
        let mut pipe = redis::pipe();
        pipe.cmd("BGSAVE").ignore();
        for k in (0..N).rev() {
            let key = format!("h:{k:05}");
            pipe.cmd("HSET").arg(&key).arg("f03").arg("neuf").ignore();
            pipe.cmd("DEL").arg(&key).ignore();
            pipe.cmd("SET").arg(&key).arg("après").ignore();
        }
        pipe.query::<()>(&mut c).unwrap();
        let path = dir.join("dump.rxd");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.exists() || info_field(&mut c, "rdb_bgsave_in_progress") != "0" {
            assert!(Instant::now() < deadline, "save pas finie après 30 s");
            std::thread::sleep(Duration::from_millis(20));
        }
        let heavy: u64 = info_field(&mut c, "save_cow_heavy").parse().unwrap();
        assert!(heavy > 0, "conteneurs gardés par la pile");
        assert_eq!(info_field(&mut c, "save_cow_big_inline"), "0", "aucun conteneur hors de la pile");
    }
    let _server = start_with(*PORT_CONT_RELOAD, &dir, &[]);
    let mut c = redis::Client::open(format!("redis://127.0.0.1:{}", *PORT_CONT_RELOAD)).unwrap().get_connection().unwrap();
    let size: usize = redis::cmd("DBSIZE").query(&mut c).unwrap();
    assert_eq!(size, N);
    for (k, want) in &hashes {
        let got: BTreeMap<String, String> = redis::cmd("HGETALL").arg(k).query(&mut c).unwrap();
        assert!(&got == want, "{k} : vue T0");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

static PORT_SESSIONS: LazyLock<u16> = LazyLock::new(common::free_port);

/// Sessions (Hash, Set, List avec TTL) écrites pendant le BGSAVE, expirées quand le serveur
/// redémarre : il démarre, garde les clés vivantes et n'a plus les sessions. Les vidages de
/// la save sont comptés : sans écriture devant le parcours, le test n'exerce rien.
#[test]
fn restart_after_sessions_written_during_the_save_expired() {
    const N: usize = 3_000;
    let dir = std::env::temp_dir().join(format!("radixox-bgsave-sessions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("redis://127.0.0.1:{}", *PORT_SESSIONS);
    {
        let _server = start_on(*PORT_SESSIONS, &dir);
        let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
        let mut pipe = redis::pipe();
        for k in 0..N {
            let (h, s, l) = (format!("h:{k:05}"), format!("s:{k:05}"), format!("l:{k:05}"));
            let hs = pipe.cmd("HSET").arg(&h);
            for i in 0..40 {
                hs.arg(format!("f{i}")).arg(format!("v{i}"));
            }
            hs.ignore();
            pipe.cmd("SADD").arg(&s).arg((0..40).map(|i| format!("m{i}")).collect::<Vec<_>>()).ignore();
            pipe.cmd("RPUSH").arg(&l).arg((0..80).map(|i| format!("i{i}")).collect::<Vec<_>>()).ignore();
            for key in [&h, &s, &l] {
                pipe.cmd("EXPIRE").arg(key).arg(4).ignore();
            }
            pipe.cmd("SET").arg(format!("m:{k:05}")).arg(k).ignore();
        }
        pipe.query::<()>(&mut c).unwrap();
        let mut pipe = redis::pipe();
        pipe.cmd("BGSAVE").ignore();
        // à rebours : loin devant le parcours
        for k in (0..N).rev() {
            pipe.cmd("SREM").arg(format!("s:{k:05}")).arg("m3").ignore();
            pipe.cmd("LSET").arg(format!("l:{k:05}")).arg(3).arg("neuf").ignore();
            pipe.cmd("HSET").arg(format!("h:{k:05}")).arg("f3").arg("neuf").ignore();
        }
        pipe.query::<()>(&mut c).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while info_field(&mut c, "rdb_bgsave_in_progress") != "0" {
            assert!(Instant::now() < deadline, "save pas finie après 30 s");
            std::thread::sleep(Duration::from_millis(20));
        }
        let spilled: u64 = info_field(&mut c, "rdb_last_bgsave_cow_spilled").parse().unwrap();
        eprintln!("{spilled} octets de correctifs");
        assert!(spilled > 100_000, "trop peu d'écritures devant le parcours : {spilled} octets de correctifs");
    }
    std::thread::sleep(Duration::from_secs(6));
    let _server = start_on(*PORT_SESSIONS, &dir);
    let mut c = redis::Client::open(url.as_str()).unwrap().get_connection().unwrap();
    let size: usize = redis::cmd("DBSIZE").query(&mut c).unwrap();
    assert_eq!(size, N, "clés sans TTL seulement");
    let v: usize = redis::cmd("GET").arg("m:00042").query(&mut c).unwrap();
    assert_eq!(v, 42);
    let _ = std::fs::remove_dir_all(&dir);
}
