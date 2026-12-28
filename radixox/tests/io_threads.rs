//! Workers d'I/O (`RADIXOX_IO_THREADS`) : le serveur entier, réseau délégué. Toute la suite
//! peut tourner ainsi : `RADIXOX_IO_THREADS=2 cargo nextest run -p radixox --test '*'`.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

mod common;
use common::SpawnTied;

static PORT: LazyLock<u16> = LazyLock::new(common::free_port);
static INIT: OnceLock<()> = OnceLock::new();

fn port() -> u16 {
    INIT.get_or_init(|| common::start_server_env(*PORT, &[("RADIXOX_IO_THREADS", "2")]));
    *PORT
}

fn info(c: &mut redis::Connection, field: &str) -> String {
    let s: String = redis::cmd("INFO").query(c).unwrap();
    s.lines().find_map(|l| l.strip_prefix(field)?.strip_prefix(':')).unwrap_or_else(|| panic!("{field} absent")).into()
}

/// Plus de connexions qu'un worker n'en prend avant l'autre, valeurs de 1 octet à 1 Mio en
/// pipeline : chacun relit ce qu'il a écrit, dans l'ordre.
#[test]
fn many_clients_read_back_what_they_wrote() {
    let port = port();
    assert_eq!(info(&mut common::conn(port), "io_threads"), "2");
    let clients: Vec<_> = (0..40u8)
        .map(|id| {
            std::thread::spawn(move || {
                let mut c = common::conn(port);
                for round in 0..5usize {
                    let vals: Vec<Vec<u8>> = (0..=20).map(|shift| vec![b'a' + (id + shift) % 26; (1 << shift) + round]).collect();
                    let mut p = redis::pipe();
                    for (i, v) in vals.iter().enumerate() {
                        p.cmd("SET").arg(format!("io:{id}:{i}")).arg(v).ignore();
                        p.cmd("GET").arg(format!("io:{id}:{i}"));
                    }
                    let got: Vec<Vec<u8>> = p.query(&mut c).unwrap();
                    assert!(got == vals, "client {id}, tour {round}");
                }
            })
        })
        .collect();
    for c in clients {
        c.join().unwrap();
    }
}

/// Connexions courtes en rafale, certaines coupées en pleine réponse : les slots resservent
/// et aucun ne reste ouvert.
#[test]
fn slots_are_reused_after_clean_and_abrupt_closes() {
    let port = port();
    let mut c = common::conn(port);
    let _: () = redis::cmd("SET").arg("io:big").arg(vec![b'z'; 4 << 20]).query(&mut c).unwrap();
    for i in 0..400 {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        if i % 4 == 0 {
            s.write_all(b"GET io:big\r\n").unwrap();
            s.read_exact(&mut [0u8; 10]).unwrap();
            continue; // fermée avec l'envoi en vol
        }
        s.write_all(b"PING\r\n").unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        let mut back = Vec::new();
        s.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"+PONG\r\n", "connexion {i}");
    }
    let v: Vec<u8> = redis::cmd("GET").arg("io:big").query(&mut c).unwrap();
    assert_eq!(v.len(), 4 << 20);
}

/// Deux façons de sortir le réseau du métier : refusé au démarrage, pas ignoré.
#[test]
fn conflicting_or_invalid_settings_are_refused() {
    let dir = std::env::temp_dir().join(format!("radixox-io-conflict-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for env in [[("RADIXOX_IO_THREADS", "2"), ("RADIXOX_SEND_ASYNC", "1")], [("RADIXOX_IO_THREADS", "beaucoup"), ("RADIXOX_SAVE", "")]] {
        let mut child = Command::new(common::server_bin())
            .env("RADIXOX_PORT", common::free_port().to_string())
            .env("RADIXOX_DIR", &dir)
            .envs(env)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn_tied()
            .unwrap();
        let mut err = String::new();
        child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        assert!(!child.wait().unwrap().success());
        assert!(err.contains("RADIXOX_IO_THREADS"), "{err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Workers sous epoll : gros et petits échanges, réponses intactes.
#[test]
fn epoll_engine_serves_like_io_uring() {
    let port = common::free_port();
    common::start_server_env(port, &[("RADIXOX_IO_THREADS", "2"), ("RADIXOX_IO_ENGINE", "epoll")]);
    let mut conns: Vec<_> = (0..40).map(|_| common::conn(port)).collect();
    assert_eq!(info(&mut conns[0], "io_engine"), "epoll");
    for (i, c) in conns.iter_mut().enumerate() {
        let val = vec![b'a' + (i % 26) as u8; 1 << (i % 22)];
        let mut p = redis::pipe();
        p.cmd("SET").arg(i).arg(&val).ignore();
        (0..5).for_each(|_| drop(p.cmd("GET").arg(i)));
        let got: Vec<Vec<u8>> = p.query(c).unwrap();
        assert!(got.len() == 5 && got.iter().all(|g| *g == val), "client {i}");
    }
}

/// Comme le profil seccomp de Docker : les trois appels d'io_uring rendent `EPERM`.
fn forbid_io_uring(c: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    #[repr(C)]
    struct Ins(u16, u8, u8, u32);
    #[repr(C)]
    struct Prog(u16, *const Ins);
    unsafe extern "C" {
        fn prctl(op: i32, a: usize, b: usize, c: usize, d: usize) -> i32;
    }
    const NO_NEW_PRIVS: i32 = 38;
    const SET_SECCOMP: i32 = 22;
    const FILTER: usize = 2;
    // SAFETY: seulement des appels système entre `fork` et `exec`.
    unsafe {
        c.pre_exec(|| {
            let code = [
                Ins(0x20, 0, 0, 0),             // A = numéro de l'appel
                Ins(0x35, 0, 2, 425),           // < io_uring_setup : permis
                Ins(0x25, 1, 0, 427),           // > io_uring_register : permis
                Ins(0x06, 0, 0, 0x0005_0000 | 1), // EPERM
                Ins(0x06, 0, 0, 0x7fff_0000),   // permis
            ];
            let prog = Prog(code.len() as u16, code.as_ptr());
            if prctl(NO_NEW_PRIVS, 1, 0, 0, 0) != 0 || prctl(SET_SECCOMP, FILTER, &raw const prog as usize, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

/// Là où io_uring est interdit : repli tout seul, AOF et save compris, arrêt propre sur signal
/// et reprise. Demandé par son nom, io_uring est une erreur, pas un repli.
#[test]
fn without_io_uring_the_server_falls_back_to_epoll() {
    let dir = std::env::temp_dir().join(format!("radixox-nouring-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = common::free_port();
    let command = |engine: &str| {
        let mut c = Command::new(common::server_bin());
        c.env("RADIXOX_PORT", port.to_string()).env("RADIXOX_DIR", &dir).env("RADIXOX_APPENDONLY", "yes");
        c.env("RADIXOX_APPENDFSYNC", "always").env("RADIXOX_IO_ENGINE", engine).env_remove("RADIXOX_IO_THREADS");
        c.stdout(Stdio::null()).stderr(Stdio::null());
        forbid_io_uring(&mut c);
        c
    };
    for round in 0..2 {
        let mut server = command("").spawn_tied().unwrap();
        let t = std::time::Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(t.elapsed() < Duration::from_secs(5), "ne démarre pas");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut c = common::conn(port);
        assert_eq!((info(&mut c, "io_engine"), info(&mut c, "io_threads")), ("epoll".into(), "1".into()));
        if round == 0 {
            for i in 0..200 {
                let _: () = redis::cmd("SET").arg(i).arg(vec![b'v'; 100 * i]).query(&mut c).unwrap();
            }
            let _: String = redis::cmd("BGSAVE").query(&mut c).unwrap();
            let t = std::time::Instant::now();
            while info(&mut c, "rdb_bgsave_in_progress") != "0" {
                assert!(t.elapsed() < Duration::from_secs(20), "BGSAVE sans fin");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(info(&mut c, "rdb_last_bgsave_status"), "ok");
        }
        for i in 0..200 {
            let n: usize = redis::cmd("STRLEN").arg(i).query(&mut c).unwrap();
            assert_eq!(n, 100 * i, "tour {round}");
        }
        // en plein travail de fichiers : écritures du journal et réécriture en vol
        let _: String = redis::cmd("BGSAVE").query(&mut c).unwrap();
        let mut p = redis::pipe();
        (0..200).for_each(|i| drop(p.cmd("SET").arg(i).arg(vec![b'w'; 100 * i]).ignore()));
        let _: () = p.query(&mut c).unwrap();
        assert!(Command::new("kill").arg(server.id().to_string()).status().unwrap().success());
        let t = std::time::Instant::now();
        let code = loop {
            if let Some(s) = server.try_wait().unwrap() {
                break s.code();
            }
            assert!(t.elapsed() < Duration::from_secs(10), "ne s'arrête pas");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(code, Some(0), "arrêt propre");
    }
    assert!(!command("io_uring").status().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}
