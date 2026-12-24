/// Réplica du milieu promu, puis sa cible rattachée à l'ancienne source (B8, à décider).
/// À coller à la fin de radixox/src/uring/tests/journal_audit.rs.
#[test]
fn target_of_a_promoted_replica_reattached_to_the_old_source() {
    let dir = test_dir("aof-chain-promote");
    let mut net = Net::with_dirs(Config { max_conn: 16, reserved: 1, ..Config::default() }, 3, &dir);
    net.n[0].wall = Some(1_000);
    let (c0, c1) = (net.n[0].connect(), net.n[1].connect());
    Net::cmd(&mut net.n[0], c0, b"SET a 1\r\nREPLICATE 127.0.0.1 7001\r\n");
    Net::cmd(&mut net.n[1], c1, b"REPLICATE 127.0.0.1 7002\r\n");
    for _ in 0..3 {
        net.second();
        net.settle_all();
    }
    net.assert_same("chaîne");
    Net::cmd(&mut net.n[1], c1, b"REPLICAOF NO ONE\r\n");
    Net::cmd(&mut net.n[1], c1, b"SET a promu\r\n");
    net.settle_all();
    Net::cmd(&mut net.n[0], c0, b"SET b source\r\n");
    Net::cmd(&mut net.n[0], c0, b"SET c source\r\n");
    Net::cmd(&mut net.n[1], c1, b"REPLICATE STOP 127.0.0.1 7002\r\n");
    net.settle_all();
    Net::cmd(&mut net.n[0], c0, b"REPLICATE STOP 127.0.0.1 7001\r\nREPLICATE 127.0.0.1 7002\r\n");
    for _ in 0..5 {
        net.second();
        net.settle_all();
    }
    let info = Net::cmd(&mut net.n[0], c0, b"INFO\r\n");
    eprintln!("partielles {:?}, {:?}", info_field(&info, "sync_partial_ok"), info_field(&info, "replica0"));
    let want = state(&mut net.n[0].core.art);
    assert_eq!(state(&mut net.n[2].core.art), want);
    let _ = std::fs::remove_dir_all(&dir);
}
