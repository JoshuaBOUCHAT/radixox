use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Port libre pour un serveur de test : tiré au hasard dans 20000–31999, sous la plage des
/// ports éphémères du noyau (32768–60999 : ceux des connexions sortantes, qui ne peuvent
/// donc pas le prendre), vérifié libre par un bind, jamais donné deux fois ni à deux
/// processus de test à la fois (`flock` sur `$TMPDIR/radixox-test-ports/<port>`, tenu
/// jusqu'à la fin du processus). Chaque processus de test (un par fichier avec `cargo test`, un par test
/// avec `cargo nextest`) a ainsi ses serveurs à lui : les tests tournent en parallèle.
#[allow(dead_code)]
pub fn free_port() -> u16 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::os::fd::AsRawFd;
    // Verrous tenus jusqu'à la fin du processus : un port n'est donné qu'à un seul
    // processus de test à la fois (nextest en lance des dizaines en parallèle ; sans
    // verrou, deux tiraient parfois le même port, et le second test parlait au serveur
    // du premier).
    static GIVEN: Mutex<Vec<(u16, std::fs::File)>> = Mutex::new(Vec::new());
    let dir = std::env::temp_dir().join("radixox-test-ports");
    let _ = std::fs::create_dir_all(&dir);
    let seed = RandomState::new();
    for i in 0u32..10_000 {
        let mut h = seed.build_hasher();
        h.write_u32(i);
        let port = 20_000 + (h.finish() % 12_000) as u16;
        let mut given = GIVEN.lock().unwrap();
        if given.iter().any(|(p, _)| *p == port) {
            continue;
        }
        let Ok(lock) = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(dir.join(port.to_string()))
        else {
            continue;
        };
        // SAFETY: descripteur ouvert juste au-dessus.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue; // un autre processus de test le tient
        }
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            given.push((port, lock));
            return port;
        }
    }
    panic!("aucun port libre dans 20000–31999");
}

/// `spawn` d'un serveur lié à la vie du processus de test : `PR_SET_PDEATHSIG` (SIGKILL)
/// le tue quand son parent meurt, même si le test panique ou est tué. Le signal suit le
/// **thread** qui a lancé l'enfant : le lancement passe donc par un thread dédié qui vit
/// jusqu'à la fin du processus (un test tourne dans un thread qui finit avant les autres
/// tests du fichier, qui partagent son serveur). Remplace l'ancien `fuser -k` des ports
/// fixes, qui tuait les orphelins de l'exécution précédente.
#[allow(dead_code)]
pub trait SpawnTied {
    fn spawn_tied(&mut self) -> std::io::Result<Child>;
}

type Job = (Command, Sender<std::io::Result<Child>>);

impl SpawnTied for Command {
    fn spawn_tied(&mut self) -> std::io::Result<Child> {
        use std::os::unix::process::CommandExt;
        // SAFETY: entre fork et exec, seul l'appel système `prctl` (async-signal-safe).
        unsafe {
            self.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Relance sur le même port (kill -9, SHUTDOWN, redémarrage) : le serveur garde sa
        // socket d'écoute dans les fichiers enregistrés d'io_uring, que le noyau démonte de
        // façon asynchrone après la fin du processus (après `wait`). Tant qu'elle existe,
        // une sonde s'y connecte (`Connection reset` ensuite) et le nouveau serveur ne peut
        // pas prendre le port : on attend qu'il soit vraiment libre.
        let port = self
            .get_envs()
            .find(|(k, _)| *k == "RADIXOX_PORT")
            .and_then(|(_, v)| v?.to_str()?.parse::<u16>().ok());
        if let Some(port) = port {
            wait_port_free(port);
        }
        static SPAWNER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
        let spawner = SPAWNER.get_or_init(|| {
            let (tx, rx) = channel::<Job>();
            std::thread::spawn(move || {
                for (mut cmd, reply) in rx {
                    let _ = reply.send(cmd.spawn());
                }
            });
            Mutex::new(tx)
        });
        let cmd = std::mem::replace(self, Command::new("/bin/false"));
        let (tx, rx) = channel();
        spawner.lock().unwrap().send((cmd, tx)).expect("thread de lancement");
        rx.recv().expect("thread de lancement")
    }
}

/// Attend que plus rien n'écoute sur `port` (bind de test), 5 s au plus.
pub fn wait_port_free(port: u16) {
    for _ in 0..200 {
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("port {port} toujours occupé après 5 s");
}

/// Lance le serveur sur `port` (de [`free_port`]) et attend qu'il accepte des connexions.
#[allow(dead_code)]
pub fn start_server(port: u16) {
    start_server_env(port, &[]);
}

/// [`start_server`] avec des variables d'environnement en plus.
#[allow(dead_code)]
pub fn start_server_env(port: u16, envs: &[(&str, &str)]) {
    let bin = server_bin();
    let child = Command::new(bin)
        .env("RADIXOX_PORT", port.to_string())
        // Pas de save automatique ni de dump dans le dossier courant.
        .env("RADIXOX_SAVE", "")
        .envs(envs.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_tied()
        .unwrap_or_else(|e| panic!("failed to spawn radixox on port {port}: {e}"));
    // Vit jusqu'à la fin du processus de test (PR_SET_PDEATHSIG l'arrête alors).
    std::mem::forget(child);
    wait_for_port(port);
}

/// Binaire du serveur testé : `RADIXOX_TEST_BIN` (le binaire sans libc, NOSTD_PLAN.md §5),
/// sinon celui que cargo vient de construire.
pub fn server_bin() -> &'static str {
    match std::env::var("RADIXOX_TEST_BIN") {
        Ok(p) if !p.is_empty() => Box::leak(p.into_boxed_str()),
        _ => env!("CARGO_BIN_EXE_radixox"),
    }
}

/// Open a fresh synchronous Redis connection to `port`.
pub fn conn(port: u16) -> redis::Connection {
    redis::Client::open(format!("redis://127.0.0.1:{port}"))
        .expect("invalid redis URL")
        .get_connection()
        .unwrap_or_else(|e| panic!("failed to connect to port {port}: {e}"))
}

/// Assert that a RedisError is a WRONGTYPE protocol error.
/// In redis crate 0.27, WRONGTYPE errors are classified as ExtensionError, not TypeError.
#[allow(dead_code)]
pub fn assert_wrongtype(err: &redis::RedisError) {
    assert!(
        err.to_string().contains("WRONGTYPE"),
        "expected WRONGTYPE error, got: {err}"
    );
}

fn wait_for_port(port: u16) {
    for _ in 0..100 {
        if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("radixox-resp did not start on port {port} within 5 s");
}
