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
        let mut client = Client::new();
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
    let res = aof::recover(&mut art, p(&aof_dir), true).unwrap().unwrap();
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
