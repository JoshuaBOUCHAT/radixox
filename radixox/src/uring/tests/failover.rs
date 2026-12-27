//! Réplication : rattrapage d'un réplica en retard (DURABILITY_DESIGN.md §10.5).

use super::*;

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
    Net::cmd(&mut net.n[1], s, format!("RXHELLO {id}\r\nRXLOAD BEGIN 1000\r\nRXLOAD DATA abc\r\n").as_bytes());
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
