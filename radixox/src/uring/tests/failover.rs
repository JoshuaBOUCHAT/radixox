//! Réplication : rattrapage d'un réplica en retard (DURABILITY_DESIGN.md §10.5).

use super::*;
use crate::exec::merge::Parallel;

/// Le pair ne lit plus : les envois restent en vol.
fn stall(f: &mut Fake, slot: Slot) {
    f.peers.get_mut(&slot).unwrap().stalled = true;
}

/// Il relit : l'envoi en vol passe en entier.
fn unstall(f: &mut Fake, slot: Slot) {
    let p = f.peers.get_mut(&slot).unwrap();
    p.stalled = false;
    if std::mem::take(&mut p.send_pending) {
        let bytes = pending_bytes(&f.core, slot);
        f.peers.get_mut(&slot).unwrap().received.extend_from_slice(&bytes);
        f.completions.push(Completion::Send { slot, res: bytes.len() as i32 });
    }
}

const ONLINE_LAG: u64 = 64 << 10;

fn lag_net(name: &str) -> (Net, Slot, std::path::PathBuf) {
    let dir = test_dir(name);
    let cfg = Config { max_conn: 16, reserved: 1, repl_online_lag: ONLINE_LAG, ..Config::default() };
    let mut net = Net::with_dirs(cfg, 2, &dir);
    net.n[0].wall = Some(1_000);
    let c = net.n[0].connect();
    Net::cmd(&mut net.n[0], c, b"SET a 1\r\n");
    (net, c, dir)
}

/// Trois fois la limite d'un réplica en ligne, par petits blocs.
fn write_past_online_lag(net: &mut Net, c: Slot, tag: &str) {
    let val = "v".repeat(1000);
    for i in 0..3 * ONLINE_LAG / 1000 {
        net.n[0].send(c, format!("SET {tag}{i} {val}\r\n").as_bytes());
        net.step();
    }
}

fn syncs(net: &mut Net, i: usize) -> (String, String) {
    let c = net.n[i].connect();
    let info = Net::cmd(&mut net.n[i], c, b"INFO\r\n");
    (info_field(&info, "sync_full").unwrap(), info_field(&info, "sync_partial_ok").unwrap())
}

/// Les écritures faites pendant une synchronisation complète partent d'un coup avec la fin du
/// dump : ce retard-là ne coupe pas le lien, sinon la synchronisation recommence sans fin.
#[test]
fn writes_made_during_a_full_sync_do_not_cut_the_link() {
    let (mut net, c, dir) = lag_net("repl-sync-lag");
    net.n[0].send(c, b"REPLICATE 127.0.0.1 7001\r\n");
    while !net.n[0].core.bgsave_running() {
        net.step();
    }
    let link = net.wires[0].link;
    stall(&mut net.n[0], link);
    write_past_online_lag(&mut net, c, "k");
    net.settle_all();
    // le dump est parti, le réplica ne l'a pas chargé ; le primaire continue d'écrire
    write_past_online_lag(&mut net, c, "l");
    unstall(&mut net.n[0], link);
    net.settle_all();
    net.second();
    net.settle_all();
    assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()), "une seule synchronisation");
    net.assert_same("après la synchronisation");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Pareil pour une reprise dans le backlog plus longue que la limite d'un réplica en ligne ;
/// une fois rattrapé, la limite s'applique de nouveau.
#[test]
fn a_long_partial_resume_does_not_cut_the_link() {
    let (mut net, c, dir) = lag_net("repl-partial-lag");
    Net::cmd(&mut net.n[0], c, b"REPLICATE 127.0.0.1 7001\r\n");
    net.settle_all();
    net.cut();
    net.down = true;
    net.settle();
    write_past_online_lag(&mut net, c, "k");
    net.settle();
    net.down = false;
    net.second();
    // la réponse à RXHELLO est arrivée, pas encore lue
    loop {
        net.step();
        if let Some(w) = net.wires.first()
            && net.n[0].peers.get(&w.link).is_some_and(|p| !p.inbound.is_empty())
        {
            break;
        }
    }
    let link = net.wires[0].link;
    stall(&mut net.n[0], link);
    net.settle();
    write_past_online_lag(&mut net, c, "l");
    unstall(&mut net.n[0], link);
    net.settle_all();
    assert_eq!(syncs(&mut net, 0), ("1".into(), "1".into()), "une seule reprise");
    net.assert_same("après la reprise");
    // rattrapé : trop lent de nouveau, coupé
    net.n[0].send(c, b"SET x 1\r\n");
    net.settle();
    stall(&mut net.n[0], link);
    write_past_online_lag(&mut net, c, "m");
    net.settle();
    let info = Net::cmd(&mut net.n[0], c, b"INFO\r\n");
    assert_eq!(info_field(&info, "connected_replicas").as_deref(), Some("0"), "{info}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Dump coupé en route, puis reprise dans le backlog (la source a compris entre-temps que le
/// réplica avait encore son histoire) : ce dump abandonné ne fait pas refuser les blocs.
#[test]
fn an_interrupted_dump_does_not_refuse_the_next_blocks() {
    let (mut net, c, dir) = lag_net("repl-cut-dump");
    Net::cmd(&mut net.n[0], c, b"REPLICATE 127.0.0.1 7001\r\n");
    net.settle_all();
    let id = {
        let info = Net::cmd(&mut net.n[0], c, b"INFO\r\n");
        info_field(&info, "replid").unwrap()
    };
    net.cut();
    net.down = true;
    net.settle();
    // même source, autre connexion : dump commencé, jamais fini
    let s = net.n[1].connect();
    Net::cmd(&mut net.n[1], s, format!("RXHELLO {id}\r\nRXLOAD BEGIN 5 1000\r\nRXLOAD DATA abc\r\n").as_bytes());
    let info = Net::cmd(&mut net.n[1], s, b"INFO\r\n");
    assert_eq!(info_field(&info, "master_sync_in_progress").as_deref(), Some("1"), "{info}");
    net.n[1].peers.get_mut(&s).unwrap().eof = true;
    net.settle();
    Net::cmd(&mut net.n[0], c, b"SET b 2\r\n");
    net.down = false;
    for _ in 0..3 {
        net.second();
        net.settle_all();
    }
    assert_eq!(syncs(&mut net, 0), ("1".into(), "1".into()));
    net.assert_same("après la reprise");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Promotion (§17.3) ───────────────────────────────────────────────────────

fn ask(net: &mut Net, i: usize, cmd: &str) -> String {
    let c = net.n[i].connect();
    let r = Net::cmd(&mut net.n[i], c, format!("{cmd}\r\n").as_bytes());
    net.n[i].peers.get_mut(&c).unwrap().eof = true;
    net.n[i].settle();
    // Les fils voient les connexions fermées avant que leur slot resserve.
    net.pump();
    r
}

fn info(net: &mut Net, i: usize, name: &str) -> String {
    let all = ask(net, i, "INFO");
    info_field(&all, name).unwrap_or_else(|| panic!("{name} absent :\n{all}"))
}

fn seconds(net: &mut Net, n: usize) {
    for _ in 0..n {
        net.second();
        net.settle_all();
    }
}

fn replicate(net: &mut Net, from: usize, to: usize) {
    assert_eq!(ask(net, from, &format!("REPLICATE 127.0.0.1 {}", 7000 + to)), "+OK\r\n");
    net.settle_all();
}

fn stop(net: &mut Net, from: usize, to: usize) {
    assert_eq!(ask(net, from, &format!("REPLICATE STOP 127.0.0.1 {}", 7000 + to)), "+OK\r\n");
    net.settle();
}

/// `n` nœuds à la même heure, `a` posée sur le nœud 0.
fn cluster(name: &str, n: usize, cfg: Config) -> (Net, std::path::PathBuf) {
    let dir = test_dir(name);
    let mut net = Net::with_dirs(cfg, n, &dir);
    for f in &mut net.n {
        f.wall = Some(1_000);
    }
    ask(&mut net, 0, "SET a 1");
    (net, dir)
}

fn small() -> Config {
    Config { max_conn: 16, reserved: 1, ..Config::default() }
}

/// Configuration du nœud `i` d'un [`cluster`], pour le relancer.
fn node_cfg(base: &Config, dir: &std::path::Path, i: usize) -> Config {
    Config { dir: Some(p(&dir.join(format!("n{i}"))).into()), ..base.clone() }
}

/// États des nœuds `ids` égaux à celui du premier.
fn assert_equal(net: &mut Net, ids: &[usize], what: &str) {
    let now = ids.iter().map(|&i| net.n[i].core.art.now).max().unwrap();
    let states: Vec<_> = ids
        .iter()
        .map(|&i| {
            net.n[i].core.art.set_now(now);
            state(&mut net.n[i].core.art)
        })
        .collect();
    for (k, s) in states.iter().enumerate() {
        assert_eq!(s, &states[0], "{what}, nœud {}", ids[k]);
    }
}

/// Réplica du milieu d'une chaîne promu (bug 22) : sa cible passe à la nouvelle histoire sans
/// dump, et l'ancienne source ne peut plus lui faire prendre ses blocs pour la suite.
#[test]
fn target_of_a_promoted_middle_replica_changes_history() {
    let (mut net, dir) = cluster("fo-chain", 3, small());
    replicate(&mut net, 0, 1);
    replicate(&mut net, 1, 2);
    seconds(&mut net, 2);
    net.assert_same("chaîne");
    ask(&mut net, 1, "REPLICAOF NO ONE");
    ask(&mut net, 1, "SET a promu");
    ask(&mut net, 0, "SET b source");
    seconds(&mut net, 3);
    assert_equal(&mut net, &[1, 2], "après la promotion");
    assert_eq!(syncs(&mut net, 1), ("1".into(), "1".into()), "repris sans dump");
    assert_eq!(info(&mut net, 2, "master_replid"), info(&mut net, 1, "replid"));
    // l'ancienne source essaie de reprendre la cible
    stop(&mut net, 1, 2);
    stop(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    seconds(&mut net, 3);
    assert_eq!(info(&mut net, 0, "connected_replicas"), "0");
    assert_equal(&mut net, &[1, 2], "ancienne source refusée");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un primaire, deux réplicas : l'un est promu, l'autre le suit par un simple patch, même si
/// l'ancien primaire vit encore et le pousse.
#[test]
fn sibling_replica_is_patched_after_a_promotion() {
    let (mut net, dir) = cluster("fo-star", 3, small());
    replicate(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    // le nœud 2 reste en arrière du nœud 1
    stop(&mut net, 0, 2);
    for i in 0..5 {
        ask(&mut net, 0, &format!("SET k{i} {i}"));
    }
    seconds(&mut net, 1);
    ask(&mut net, 1, "REPLICAOF NO ONE");
    ask(&mut net, 1, "SET z 1");
    replicate(&mut net, 1, 2);
    seconds(&mut net, 2);
    assert_equal(&mut net, &[1, 2], "patch");
    assert_eq!(syncs(&mut net, 1), ("0".into(), "1".into()));
    assert_eq!((info(&mut net, 1, "repl_epoch"), info(&mut net, 2, "repl_epoch")), ("1".into(), "1".into()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// L'ancien primaire tient encore le réplica : la source d'une époque plus récente le prend.
#[test]
fn newer_epoch_takes_over_a_live_link() {
    let (mut net, dir) = cluster("fo-takeover", 3, small());
    replicate(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    seconds(&mut net, 1);
    ask(&mut net, 1, "REPLICAOF NO ONE");
    replicate(&mut net, 1, 2);
    ask(&mut net, 1, "SET z 1");
    ask(&mut net, 0, "SET old 1");
    seconds(&mut net, 3);
    assert_equal(&mut net, &[1, 2], "repris au primaire vivant");
    assert_eq!(info(&mut net, 0, "connected_replicas"), "0");
    assert_eq!(syncs(&mut net, 1), ("0".into(), "1".into()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Réplica en avance sur le promu : ses blocs de trop n'existent plus, il recharge tout.
#[test]
fn replica_ahead_of_the_promoted_one_reloads() {
    let (mut net, dir) = cluster("fo-ahead", 3, small());
    replicate(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    stop(&mut net, 0, 1);
    ask(&mut net, 0, "SET trop 1");
    net.settle();
    stop(&mut net, 0, 2);
    ask(&mut net, 1, "REPLICAOF NO ONE");
    ask(&mut net, 1, "SET z 1");
    ask(&mut net, 1, "SET y 1");
    replicate(&mut net, 1, 2);
    seconds(&mut net, 2);
    assert_eq!(syncs(&mut net, 1), ("1".into(), "0".into()));
    assert_equal(&mut net, &[1, 2], "rechargé");
    assert_eq!(ask(&mut net, 2, "GET trop"), "$-1\r\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un `RXTICK` de l'ancien primaire a fait expirer une clé sur un réplica ; le promu, dont
/// l'horloge retarde, la prolonge. Un patch la perdrait : rechargement.
#[test]
fn replica_whose_clock_is_ahead_reloads() {
    let (mut net, dir) = cluster("fo-clock", 3, small());
    ask(&mut net, 0, "SET k v PX 5000");
    replicate(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    stop(&mut net, 0, 1);
    net.n[0].wall = Some(1_009);
    net.settle();
    net.n[0].step();
    seconds(&mut net, 2);
    assert!(net.n[2].core.art.now >= 1_009_000, "l'heure est passée au réplica");
    assert_eq!(ask(&mut net, 2, "GET k"), "$-1\r\n");
    stop(&mut net, 0, 2);
    net.n[1].wall = Some(1_002);
    ask(&mut net, 1, "REPLICAOF NO ONE");
    ask(&mut net, 1, "PERSIST k");
    replicate(&mut net, 1, 2);
    seconds(&mut net, 2);
    assert_eq!(ask(&mut net, 2, "GET k"), "$1\r\nv\r\n");
    assert_eq!(syncs(&mut net, 1), ("1".into(), "0".into()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// L'époque survit au redémarrage, avec le rôle : l'ancien primaire reste refusé, un promu
/// relancé reste primaire, un réplica relancé accepte toujours son primaire.
#[test]
fn epoch_survives_a_restart() {
    let base = small();
    let (mut net, dir) = cluster("fo-epoch", 3, base.clone());
    replicate(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    ask(&mut net, 1, "REPLICAOF NO ONE");
    replicate(&mut net, 1, 2);
    seconds(&mut net, 2);
    // réplica et promu relancés à vide, comme sans AOF ni dump
    net.cut();
    for i in [1, 2] {
        let mut f = Fake::new(node_cfg(&base, &dir, i));
        f.core.load_epoch().unwrap();
        f.wall = Some(1_000);
        net.n[i] = f;
    }
    seconds(&mut net, 3);
    assert_eq!(info(&mut net, 0, "connected_replicas"), "0", "ancien primaire refusé");
    assert_eq!(info(&mut net, 1, "role"), "master");
    assert_eq!(info(&mut net, 2, "role"), "master");
    ask(&mut net, 1, "SET neuf 1");
    replicate(&mut net, 1, 2);
    seconds(&mut net, 2);
    assert_equal(&mut net, &[1, 2], "réplica relancé");
    // une époque illisible n'est pas prise pour zéro
    std::fs::write(dir.join("n1").join("repl-epoch"), "??").unwrap();
    assert!(Fake::new(node_cfg(&base, &dir, 1)).core.load_epoch().is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Réplica avec AOF qui change d'histoire : aucun bloc de la nouvelle n'est écrit sous
/// l'ancienne marque, même promu avant que le manifeste soit passé.
#[test]
fn no_block_is_written_under_the_wrong_history() {
    use crate::exec::aof::{self, Damaged, Manifest};
    let base = small();
    let (mut net, dir) = cluster("fo-aof", 3, base.clone());
    let aof_dir = dir.join("aof2");
    let cfg = node_cfg(&base, &dir, 2);
    net.n[2] = fake_with_aof(&aof_dir, cfg);
    replicate(&mut net, 0, 1);
    replicate(&mut net, 0, 2);
    stop(&mut net, 0, 2);
    ask(&mut net, 1, "REPLICAOF NO ONE");
    let old = Manifest::read(p(&aof_dir)).unwrap().unwrap().follow.unwrap();
    let common: u64 = info(&mut net, 2, "repl_seq").parse().unwrap();
    let on_disk = |aof_dir: &std::path::Path| {
        let mut art = OxidArt::new();
        let r = aof::recover(&mut art, p(aof_dir), Damaged::Unsynced).unwrap().unwrap();
        (r.manifest.follow, r.cursor.seq, state(&mut art))
    };
    // manifestes lents ; le segment, lui, s'écrit
    net.n[2].fs_stalled = true;
    replicate(&mut net, 1, 2);
    ask(&mut net, 1, "SET z 1");
    net.settle();
    assert_eq!(ask(&mut net, 2, "GET z"), "$1\r\n1\r\n", "servi en mémoire");
    let (follow, seq, _) = on_disk(&aof_dir);
    assert_eq!((follow, seq), (Some(old), common));
    // promu à son tour, l'ancienne marque toujours sur disque
    ask(&mut net, 2, "REPLICAOF NO ONE");
    ask(&mut net, 2, "SET local 1");
    net.settle();
    assert_eq!(on_disk(&aof_dir).1, common, "rien sous l'ancienne marque");
    net.n[2].fs_stalled = false;
    net.settle_all();
    let (follow, _, got) = on_disk(&aof_dir);
    assert_eq!(follow, None);
    assert_eq!(got, state(&mut net.n[2].core.art));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Pannes au hasard, trois nœuds avec ou sans AOF : trafic, coupures, promotion d'un réplica
/// (à jour ou non), l'ancien primaire encore vivant et poussant, réplicas relancés sur leurs
/// fichiers, puis l'ancien primaire repris par le nouveau. Tous finissent identiques.
#[test]
fn random_failovers_converge() {
    let seeds: u64 = std::env::var("URING_SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(25);
    let from: u64 = std::env::var("URING_SEED_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let (mut full, mut partial) = (0u64, 0u64);
    for seed in from..=seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let backlog = if seed % 4 == 0 { 600 } else { 64 << 20 };
        // une source sur deux compresse pendant le parcours
        let save_parallel = if seed % 2 == 0 { Parallel::Yes } else { Parallel::No };
        let base = Config { repl_backlog: backlog, save_parallel, ..small() };
        let (mut net, dir) = cluster("fo-rand", 3, base.clone());
        let with_aof = rng.below(2) == 0;
        if with_aof {
            for i in 1..3 {
                let cfg = node_cfg(&base, &dir, i);
                net.n[i] = fake_with_aof(&dir.join(format!("aof{i}")), cfg);
            }
        }
        let mut primary = 0;
        for i in 1..3 {
            replicate(&mut net, 0, i);
        }
        for round in 0..4 {
            traffic(&mut net, &mut rng, primary, 15);
            // un réplica relancé sur ses fichiers
            if with_aof && rng.below(2) == 0 {
                let i = (primary + 1 + rng.below(2) as usize) % 3;
                if i != 0 && info(&mut net, i, "role") == "replica" {
                    net.settle_all();
                    let wires: Vec<_> = net.wires.iter().filter(|w| w.from == i).map(|w| w.to).collect();
                    assert!(wires.is_empty());
                    net.cut_to(Some(i));
                    let cfg = node_cfg(&base, &dir, i);
                    let mut f = fake_recover(&dir.join(format!("aof{i}")), cfg);
                    f.core.load_epoch().unwrap();
                    net.n[i] = f;
                }
            }
            if rng.below(2) == 0 {
                net.cut();
            }
            for _ in 0..rng.below(4) {
                net.step();
            }
            // promotion ; l'ancien primaire ne le sait pas et continue
            let next = (primary + 1 + rng.below(2) as usize) % 3;
            if info(&mut net, next, "role") != "replica" {
                seconds(&mut net, 2);
            }
            ask(&mut net, next, "REPLICAOF NO ONE");
            traffic(&mut net, &mut rng, primary, 3);
            traffic(&mut net, &mut rng, next, 3);
            for i in (0..3).filter(|&i| i != next) {
                replicate(&mut net, next, i);
            }
            traffic(&mut net, &mut rng, next, 6);
            seconds(&mut net, 4);
            for i in (0..3).filter(|&i| i != primary) {
                stop(&mut net, primary, i);
            }
            seconds(&mut net, 2);
            primary = next;
            assert_eq!(info(&mut net, primary, "connected_replicas"), "2", "graine {seed}, tour {round}");
            assert_eq!(info(&mut net, primary, "repl_epoch"), (round + 1).to_string(), "graine {seed}");
            assert_equal(&mut net, &[primary, (primary + 1) % 3, (primary + 2) % 3], &format!("graine {seed}, tour {round}"));
        }
        for i in 0..3 {
            let all = ask(&mut net, i, "INFO");
            full += info_field(&all, "sync_full").map_or(0, |v| v.parse::<u64>().unwrap());
            partial += info_field(&all, "sync_partial_ok").map_or(0, |v| v.parse::<u64>().unwrap());
        }
        drop(net);
        let _ = std::fs::remove_dir_all(&dir);
    }
    eprintln!("synchronisations : {full} complètes, {partial} partielles");
    assert!(full > 0 && partial > 0, "les deux chemins sont pris : {full}, {partial}");
}

/// Écritures au hasard sur le nœud `at`, temps qui passe, coupures.
fn traffic(net: &mut Net, rng: &mut Rng, at: usize, rounds: usize) {
    let c = net.n[at].connect();
    for _ in 0..rounds {
        for _ in 0..rng.below(8) {
            net.n[at].send(c, &resp(&random_write(rng, true)));
        }
        for _ in 0..1 + rng.below(3) {
            net.step();
        }
        // horloges un peu différentes
        let step = rng.below(3);
        for f in &mut net.n {
            f.wall = Some(f.wall.unwrap_or(1_000) + step + rng.below(2));
        }
        match rng.below(12) {
            0 => net.cut(),
            1 | 2 => net.second(),
            _ => {}
        }
    }
    net.settle();
    net.n[at].peers.get_mut(&c).unwrap().eof = true;
    net.settle();
}

// ── Synchronisation complète (§17.4) ────────────────────────────────────────

/// De quoi charger en beaucoup de tranches (`LOAD_SLICE` de 4 Kio dans les tests).
fn fill(net: &mut Net, i: usize, keys: usize) {
    let c = net.n[i].connect();
    for k in 0..keys {
        net.n[i].send(c, format!("SET plein:{k} {k}{}\r\n", "x".repeat(100)).as_bytes());
    }
    net.n[i].settle();
    net.n[i].peers.get_mut(&c).unwrap().eof = true;
    net.n[i].settle();
    net.pump();
}

/// Avance jusqu'à ce que le nœud `i` charge son dump, sans aller au bout.
fn until_loading(net: &mut Net, i: usize) {
    for _ in 0..100_000 {
        if net.n[i].core.sync_loading() {
            return;
        }
        net.step();
    }
    panic!("le nœud {i} ne charge rien");
}

/// Écritures pendant toute la synchronisation (save, envoi, chargement, rejeu) : les blocs
/// partent avec le dump, la source ne garde rien, le réplica finit identique. Avec l'AOF, le
/// dump et ces blocs sont ses fichiers : relancé dessus, il a le même état.
#[test]
fn blocks_travel_with_the_dump() {
    for with_aof in [false, true] {
        let base = small();
        let (mut net, dir) = cluster("fs-blocks", 2, base.clone());
        let aof_dir = dir.join("aof1");
        if with_aof {
            net.n[1] = fake_with_aof(&aof_dir, node_cfg(&base, &dir, 1));
        }
        fill(&mut net, 0, 2_000);
        let c = net.n[0].connect();
        net.n[0].send(c, b"REPLICATE 127.0.0.1 7001\r\n");
        let (mut n, mut during, mut loading) = (0, 0, 0);
        let mut quiet = 0;
        // deux cents tours après la fin du chargement
        while quiet < 200 {
            net.n[0].send(c, format!("SET n{n} {}\r\nINCR total\r\n", "y".repeat(50)).as_bytes());
            n += 1;
            net.step();
            during += u32::from(net.n[0].core.bgsave_running());
            loading += u32::from(net.n[1].core.sync_loading());
            quiet = if loading > 0 && !net.n[1].core.sync_loading() { quiet + 1 } else { 0 };
            assert!(n < 100_000, "synchronisation sans fin");
        }
        assert!(during > 5 && loading > 20, "save {during} tours, chargement {loading} tours");
        net.settle_all();
        seconds(&mut net, 2);
        assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()));
        assert_eq!(ask(&mut net, 1, "GET total"), format!("${}\r\n{n}\r\n", n.to_string().len()));
        net.assert_same("après la synchronisation");
        let seq = info(&mut net, 0, "repl_seq");
        assert!(info(&mut net, 0, "replica0").contains(&format!("seq={seq},lag_bytes=0")), "tout est acquitté");
        for name in ["replica-sync.rxdb.tmp", "replica-sync.rxj.tmp"] {
            assert!(!dir.join("n1").join(name).exists(), "{name} oublié");
        }
        if with_aof {
            let want = state(&mut net.n[1].core.art);
            net.cut();
            net.n[1] = fake_recover(&aof_dir, node_cfg(&base, &dir, 1));
            assert_eq!(info(&mut net, 1, "repl_seq"), seq);
            assert_eq!(state(&mut net.n[1].core.art), want, "relancé sur ses fichiers");
            seconds(&mut net, 3);
            assert_eq!(syncs(&mut net, 0), ("1".into(), "1".into()), "repris sans dump");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Pendant le chargement : les clés ne sont pas lisibles, le reste répond, pas de promotion
/// ni de save ; `WAIT` ne compte pas ce réplica.
#[test]
fn a_loading_replica_answers_loading() {
    let (mut net, dir) = cluster("fs-loading", 2, small());
    fill(&mut net, 0, 2_000);
    let c = net.n[0].connect();
    let r = net.n[1].connect();
    net.n[0].send(c, b"REPLICATE 127.0.0.1 7001\r\n");
    until_loading(&mut net, 1);
    net.n[0].take(c);
    net.n[0].send(c, b"SET b 2\r\nWAIT 1 0\r\n");
    let cmds = ["GET a", "DBSIZE", "SAVE", "BGSAVE", "DEBUG DIGEST", "REPLICAOF NO ONE", "FLUSHALL"];
    net.n[1].send(r, format!("PING\r\n{}\r\nECHO x\r\n", cmds.join("\r\n")).as_bytes());
    let mut got = String::new();
    while got.matches("\r\n").count() < cmds.len() + 3 {
        net.step();
        got += &net.n[1].take(r);
        assert!(net.n[1].core.sync_loading(), "chargement trop court pour le test : {got}");
    }
    assert!(got.starts_with("+PONG\r\n-LOADING ") && got.ends_with("$1\r\nx\r\n"), "{got}");
    assert_eq!(got.matches("-LOADING ").count(), cmds.len(), "{got}");
    assert_eq!(net.n[0].take(c), "+OK\r\n", "WAIT attend");
    net.settle_all();
    assert_eq!(net.n[0].take(c), ":1\r\n");
    assert_eq!(ask(&mut net, 1, "GET b"), "$1\r\n2\r\n");
    net.assert_same("chargé");
    let _ = std::fs::remove_dir_all(&dir);
}

/// La source disparaît en plein chargement : le réplica le finit, puis reprend par un patch,
/// ou se laisse promouvoir.
#[test]
fn a_full_dump_is_loaded_even_if_the_source_leaves() {
    for promoted in [false, true] {
        let (mut net, dir) = cluster("fs-leave", 2, small());
        fill(&mut net, 0, 2_000);
        let c = net.n[0].connect();
        net.n[0].send(c, b"REPLICATE 127.0.0.1 7001\r\n");
        until_loading(&mut net, 1);
        net.cut();
        net.down = true;
        // la source revient avant la fin du chargement : refusée, elle réessaiera
        net.n[0].send(c, b"SET apres 1\r\n");
        net.settle_all();
        assert_eq!(info(&mut net, 1, "loading"), "0");
        assert_eq!(info(&mut net, 1, "role"), "replica");
        assert!(ask(&mut net, 1, "GET plein:1999").contains("1999x"));
        if promoted {
            assert_eq!(ask(&mut net, 1, "REPLICAOF NO ONE"), "+OK\r\n");
            assert_eq!(ask(&mut net, 1, "SET a promu"), "+OK\r\n");
        } else {
            net.down = false;
            seconds(&mut net, 3);
            assert_eq!(syncs(&mut net, 0), ("1".into(), "1".into()));
            net.assert_same("repris");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Save de la source en échec après l'envoi des premiers blocs : la cible jette tout au dump
/// suivant.
#[test]
fn a_failed_save_restarts_the_sync() {
    let (mut net, dir) = cluster("fs-fail", 2, small());
    fill(&mut net, 0, 2_000);
    let c = net.n[0].connect();
    net.n[0].send(c, b"REPLICATE 127.0.0.1 7001\r\n");
    while !net.n[0].core.bgsave_running() {
        net.step();
    }
    for i in 0..5 {
        net.n[0].send(c, format!("SET pendant{i} 1\r\n").as_bytes());
        net.step();
    }
    assert!(net.n[0].core.bgsave_running());
    net.n[0].save_fails = true;
    net.settle_all();
    assert!(!net.n[0].save_fails, "aucune écriture n'a échoué");
    seconds(&mut net, 3);
    assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()), "même connexion");
    assert_eq!(info(&mut net, 0, "connected_replicas"), "1");
    net.assert_same("second dump");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Dump illisible (un octet changé en route) : tout est vidé, la source l'apprend, et le
/// serveur attend un autre dump. Le même, intact, se charge.
#[test]
fn a_corrupt_dump_is_thrown_away() {
    let (mut net, dir) = cluster("fs-corrupt", 2, small());
    fill(&mut net, 0, 2_000);
    assert_eq!(ask(&mut net, 0, "SAVE"), "+OK\r\n");
    let good = std::fs::read(dir.join("n0").join("dump.rxd")).unwrap();
    let push = |net: &mut Net, dump: &[u8], id: char| {
        let s = net.n[1].connect();
        let hello = format!("RXHELLO {}\r\nRXLOAD BEGIN 0 0\r\n", id.to_string().repeat(40));
        net.n[1].send(s, hello.as_bytes());
        net.n[1].send(s, format!("*3\r\n$6\r\nRXLOAD\r\n$4\r\nDATA\r\n${}\r\n", dump.len()).as_bytes());
        net.n[1].send(s, dump);
        net.n[1].send(s, format!("\r\nRXLOAD END {}\r\nRXTICK 5\r\n", dump.len()).as_bytes());
        net.n[1].settle();
        let closed = !net.n[1].peers.contains_key(&s);
        let got = if closed { net.n[1].closed.pop().unwrap().1 } else { net.n[1].take(s).into_bytes() };
        if !closed {
            net.n[1].peers.get_mut(&s).unwrap().eof = true;
            net.settle();
        }
        (closed, String::from_utf8(got).unwrap())
    };
    ask(&mut net, 1, "SET vieux 1");
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 3] ^= 1;
    let (closed, got) = push(&mut net, &bad, 'a');
    assert!(closed && got.starts_with(":-1\r\n+OK\r\n+OK\r\n-ERR RXLOAD") && got.matches("\r\n").count() == 4, "{got}");
    assert_eq!(ask(&mut net, 1, "DBSIZE"), ":0\r\n");
    assert_eq!(info(&mut net, 1, "master_replid"), "0".repeat(40));
    let (closed, got) = push(&mut net, &good, 'b');
    assert_eq!((closed, got.as_str()), (false, ":-1\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n"));
    assert_eq!(ask(&mut net, 1, "DBSIZE"), ask(&mut net, 0, "DBSIZE"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Dump envoyé pendant sa création (§17.4) ─────────────────────────────────

/// Clés et octets par valeur de [`fill_random`] : assez, incompressibles, pour que la fusion
/// sorte plusieurs de ses tampons (512 Kio) avant la fin de la save.
const RANDOM_KEYS: usize = 1_500;
const RANDOM_LEN: usize = 4_000;

fn fill_random(net: &mut Net, i: usize) {
    let mut rng = Rng(0x5EED);
    let c = net.n[i].connect();
    for k in 0..RANDOM_KEYS {
        let v: String = (0..RANDOM_LEN).map(|_| (b'!' + rng.below(90) as u8) as char).collect();
        net.n[i].send(c, format!("*3\r\n$3\r\nSET\r\n${}\r\nhasard:{k}\r\n${RANDOM_LEN}\r\n{v}\r\n", format!("hasard:{k}").len()).as_bytes());
    }
    net.n[i].settle();
    net.n[i].peers.get_mut(&c).unwrap().eof = true;
    net.n[i].settle();
    net.pump();
}

fn parallel_cluster(name: &str) -> (Net, Slot, std::path::PathBuf) {
    let base = Config { save_parallel: Parallel::Yes, ..small() };
    let (mut net, dir) = cluster(name, 2, base);
    fill_random(&mut net, 0);
    // la compression suit l'écriture de près
    net.n[0].save_write_takes = Duration::from_millis(1);
    let c = net.n[0].connect();
    net.n[0].send(c, b"REPLICATE 127.0.0.1 7001\r\n");
    (net, c, dir)
}

/// Avance jusqu'à ce que la cible ait reçu un morceau du dump, la save de la source en cours.
fn until_fed(net: &mut Net, dir: &std::path::Path) {
    let part = dir.join("n1").join("replica-sync.rxdb.tmp");
    for _ in 0..1_000_000 {
        if std::fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
            assert!(net.n[0].core.bgsave_running(), "dump reçu seulement une fois fini");
            return;
        }
        net.step();
    }
    panic!("rien reçu");
}

/// Le réplica reçoit le dump pendant que la source l'écrit, avec les écritures d'après.
#[test]
fn the_dump_is_sent_while_it_is_written() {
    let (mut net, c, dir) = parallel_cluster("fs-grow");
    until_fed(&mut net, &dir);
    for i in 0..50 {
        net.n[0].send(c, format!("SET apres{i} 1\r\nDEL hasard:{i}\r\n").as_bytes());
        net.step();
    }
    net.settle_all();
    seconds(&mut net, 2);
    assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()));
    assert_eq!(ask(&mut net, 1, "DBSIZE"), ask(&mut net, 0, "DBSIZE"));
    net.assert_same("dump suivi pendant sa création");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Save en échec alors qu'une partie du dump est déjà chez la cible : elle la jette au
/// `BEGIN` suivant, sur la même connexion.
#[test]
fn a_save_failing_after_the_first_pieces_restarts_the_sync() {
    let (mut net, _, dir) = parallel_cluster("fs-grow-fail");
    until_fed(&mut net, &dir);
    net.n[0].save_fails = true;
    net.settle_all();
    assert!(!net.n[0].save_fails, "aucune écriture n'a échoué");
    seconds(&mut net, 3);
    assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()), "même connexion");
    net.assert_same("second dump");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Lien coupé au milieu : la save de la source va au bout, la cible repart d'un autre dump.
#[test]
fn a_cut_while_the_dump_grows_restarts_the_sync() {
    let (mut net, _, dir) = parallel_cluster("fs-grow-cut");
    until_fed(&mut net, &dir);
    net.cut();
    net.settle_all();
    assert!(!net.n[0].core.bgsave_running());
    assert!(dir.join("n0").join("dump.rxd").exists(), "la save n'a pas souffert de la coupure");
    seconds(&mut net, 3);
    assert_eq!(syncs(&mut net, 0), ("2".into(), "0".into()));
    net.assert_same("après la coupure");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un réplica qui ne lit plus ne retient pas la save : elle finit, il reçoit la suite après.
#[test]
fn a_stalled_replica_does_not_hold_the_save() {
    let (mut net, _, dir) = parallel_cluster("fs-grow-stall");
    until_fed(&mut net, &dir);
    let link = net.wires[0].link;
    stall(&mut net.n[0], link);
    for _ in 0..1_000_000 {
        if !net.n[0].core.bgsave_running() {
            break;
        }
        net.step();
    }
    assert!(!net.n[0].core.bgsave_running(), "save retenue par le réplica");
    assert!(!net.n[1].core.sync_loading());
    unstall(&mut net.n[0], link);
    net.settle_all();
    seconds(&mut net, 2);
    assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()));
    net.assert_same("réplica lent");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── `maxmemory` et réplicas (§17.6) ─────────────────────────────────────────

/// Une commande du flux qui échoue chez le réplica : son état n'est plus celui de la source, il
/// repart d'un dump au lieu de diverger en silence. En ligne, puis dans les blocs reçus avec un
/// dump.
#[test]
fn a_command_failing_on_the_replica_resyncs() {
    let (mut net, dir) = cluster("mm-diverge", 2, small());
    replicate(&mut net, 0, 1);
    ask(&mut net, 0, "SADD s 1");
    net.settle_all();
    assert_eq!(syncs(&mut net, 0), ("1".into(), "0".into()));
    // divergence fabriquée : une chaîne à la place de l'ensemble
    let core = &mut net.n[1].core;
    let mut client = crate::exec::client::Client::accept();
    client.authed = true;
    for raw in [&b"DEL s\r\n"[..], b"SET s x\r\n"] {
        let radixox_lib::cmd::Parse::Done(cmd, _) = radixox_lib::cmd::Cmd::parse(raw) else { panic!() };
        crate::exec::execute_into(cmd, &mut core.art, &mut client, &mut Vec::new());
    }
    ask(&mut net, 0, "SADD s 2");
    net.settle_all();
    seconds(&mut net, 3);
    assert_eq!(syncs(&mut net, 0), ("2".into(), "0".into()), "un autre dump");
    assert_eq!(ask(&mut net, 1, "SCARD s"), ":2\r\n");
    net.assert_same("resynchronisé");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Réplica à `maxmemory` plus petit que celui de la source (0 : sans limite) : refusé, sauf
/// option ; la source dit pourquoi dans `INFO`.
#[test]
fn a_smaller_replica_is_refused() {
    const GIB: u64 = 1 << 30;
    let id = "a".repeat(40);
    for (ours, theirs, allow, ok) in
        [(GIB, 2 * GIB, false, false), (GIB, 0, false, false), (GIB, 0, true, true), (GIB, GIB, false, true), (0, GIB, false, true)]
    {
        let mut f = Fake::new(Config { maxmemory: ours, repl_allow_smaller: allow, ..small() });
        let c = f.connect();
        let got = Net::cmd(&mut f, c, format!("RXHELLO {id} 0 0 {theirs}\r\n").as_bytes());
        assert_eq!(got == ":-1\r\n", ok, "{ours} / {theirs} : {got}");
        assert_eq!(got.contains("RADIXOX_REPL_ALLOW_SMALLER"), !ok, "{got}");
    }
    let (mut net, dir) = cluster("mm-small", 2, small());
    net.n[1] = Fake::new(Config { maxmemory: GIB, ..node_cfg(&small(), &dir, 1) });
    let c = net.n[0].connect();
    Net::cmd(&mut net.n[0], c, b"REPLICATE 127.0.0.1 7001\r\n");
    net.settle_all();
    assert_eq!(info(&mut net, 0, "connected_replicas"), "0");
    assert_eq!(syncs(&mut net, 0), ("0".into(), "0".into()), "pas de dump pour rien");
    let _ = std::fs::remove_dir_all(&dir);
}
