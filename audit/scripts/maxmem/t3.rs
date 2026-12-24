/// Une seule commande, si petite que soit sa frame, ne fait pas passer `maxmemory` : son coût
/// compte la valeur qu'elle recopie, étend ou construit. Avant le 2026-12-24, sous 64 Mio :
/// `SETRANGE k 200000000 x` 386 Mio au cgroup, `BITOP NOT` 1 013, `RENAME` 202,
/// `SUBSCRIBE` 183, `APPEND` 104.
#[test]
fn a_small_frame_cannot_allocate_past_the_limit() {
    let val = vec![b'v'; 200];
    let full = |c: &mut redis::Connection| {
        let mut n = 0;
        while num(&info(c), "oom_rejected_commands") == 0 {
            fill(c, 1, |p, i| {
                p.cmd("SET").arg(format!("k{}", n + i)).arg(&val);
            });
            n += 1000;
            assert!(n < 1_000_000, "jamais plein");
        }
    };
    let scenarios: [(&str, &dyn Fn(&mut redis::Connection)); 6] = [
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
        ("rename", &|c| {
            full(c);
            fill(c, 10, |p, i| {
                p.cmd("RENAME").arg(format!("k{i}")).arg(format!("{i}{}", "r".repeat(4000)));
            });
            // pas plus longue : toujours permis sur une base pleine
            let _: () = redis::cmd("RENAME").arg("k1").arg("z1").query(c).unwrap();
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

