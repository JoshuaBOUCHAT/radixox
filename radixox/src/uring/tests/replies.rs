//! Grosses réponses sous `maxmemory` : tranches, réserve de sortie, refus
//! (DURABILITY_DESIGN.md §17.7).

use super::*;
use crate::exec::slices::{REF_MIN, TOO_BIG};

/// Budget de sortie de 64 Mio de `maxmemory` ; la limite elle-même est haute, ces tests ne
/// regardent que la sortie.
fn bounded() -> Config {
    Config {
        max_conn: 16,
        maxmemory: 1 << 30,
        input_budget: 16 << 20,
        output_budget: 2 << 20,
        out_backpressure: 64 << 10,
        ..Config::default()
    }
}

fn cmd(args: &[&str]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", args.len());
    for a in args {
        v += &format!("${}\r\n{a}\r\n", a.len());
    }
    v.into_bytes()
}

fn bulk(v: Option<&String>) -> String {
    v.map_or("$-1\r\n".into(), |v| format!("${}\r\n{v}\r\n", v.len()))
}

fn array(vals: &[Option<&String>]) -> String {
    vals.iter().fold(format!("*{}\r\n", vals.len()), |s, v| s + &bulk(*v))
}

fn run(f: &mut Fake, c: Slot, args: &[&str]) -> String {
    f.send(c, &cmd(args));
    f.settle();
    f.take(c)
}

fn many<'a>(cmd: &[&'a str], k: &'a str, n: usize) -> Vec<&'a str> {
    cmd.iter().copied().chain(std::iter::repeat_n(k, n)).collect()
}

/// Client qui ne lisait pas : repart, et reçoit tout.
fn unstall(f: &mut Fake, c: Slot) {
    let p = f.peers.get_mut(&c).unwrap();
    p.stalled = false;
    if std::mem::take(&mut p.send_pending) {
        let bytes = pending_bytes(&f.core, c);
        f.peers.get_mut(&c).unwrap().received.extend_from_slice(&bytes);
        f.completions.push(Completion::Send { slot: c, res: bytes.len() as i32 });
    }
}

/// En-tête, valeur et fin d'une grosse valeur : un seul envoi.
#[test]
fn a_big_value_leaves_in_one_send() {
    for (cfg, len) in [(bounded(), 20 << 10), (Config { max_conn: 8, ..Config::default() }, 2 << 20)] {
        let mut f = Fake::new(cfg);
        let c = f.connect();
        let v = "x".repeat(len);
        run(&mut f, c, &["SET", "k", &v]);
        for (args, want) in [(vec!["GET", "k"], v.clone()), (vec!["GETRANGE", "k", "1", "-2"], v[2..].to_string())] {
            f.sent_ops = 0;
            assert!(run(&mut f, c, &args) == bulk(Some(&want)), "{args:?}");
            assert_eq!(f.sent_ops, 1, "{args:?} de {len} o");
        }
    }
}

/// Workers d'I/O : les grandes valeurs d'une réponse à plusieurs partent de l'arbre, sans
/// borne (la réponse dépasse le tampon ordinaire), et une commande normale suit.
#[test]
fn io_workers_send_many_values_from_the_tree() {
    let cfg = Config { max_conn: 8, io_workers: 1, bufs: crate::uring::min_bufs(1), ..Config::default() };
    let mut f = Fake::new(cfg);
    let c = f.connect();
    let (big, small) = ("b".repeat(4 << 10), "s".repeat(1000));
    for i in 0..100 {
        run(&mut f, c, &["RPUSH", "l", if i % 2 == 0 { &big } else { &small }]);
        run(&mut f, c, &["HSET", "h", &format!("f{i}"), &big]);
    }
    f.peers.get_mut(&c).unwrap().stalled = true;
    f.send(c, &[cmd(&["LRANGE", "l", "0", "-1"]), cmd(&["PING"])].concat());
    f.settle();
    let vals: Vec<Option<&String>> = (0..100).map(|i| Some(if i % 2 == 0 { &big } else { &small })).collect();
    let copied = f.core.copied_out_of(c);
    assert!(copied < 100, "{copied} o hors des tranches");
    let real = f.core.real_out_of(c);
    assert!((50 * 1000..80 * 1000).contains(&real), "{real} o recopiés, 50 petites valeurs");
    unstall(&mut f, c);
    f.settle();
    assert!(f.take(c) == array(&vals) + "+PONG\r\n");
    assert_eq!(run(&mut f, c, &["HGETALL", "h"]).len(), 5 + 1 + 100 * bulk(Some(&big)).len() + (0..100).map(|i| bulk(Some(&format!("f{i}"))).len()).sum::<usize>());
}

/// MGET, HMGET (petit Hash et grand), GETRANGE de toutes tailles, en pipeline avec d'autres
/// commandes : mêmes octets que la réponse recopiée, envois entiers ou coupés en deux ; à la
/// fin, toute la place de sortie est rendue.
#[test]
fn sliced_replies_match_the_model() {
    let io = |cfg| Config { io_workers: 1, bufs: crate::uring::min_bufs(1), ..cfg };
    for seed in 1..=24u64 {
        let mut rng = Rng(seed * 0x9e37_79b9);
        // avec des workers d'I/O : tranches dès 1 Kio, bornées ou non
        let mut f = Fake::new(match seed % 3 {
            0 => bounded(),
            1 => io(bounded()),
            _ => io(Config { max_conn: 16, out_backpressure: 64 << 10, ..Config::default() }),
        });
        f.sends = if seed % 2 == 0 { Sends::Half } else { Sends::Full };
        let c = f.connect();
        let sizes = [0, 5, 100, REF_MIN as u64 - 1, REF_MIN as u64, 1023, 1024, 3000, 5000, 20_000];
        let mut model: Vec<(String, Option<String>)> = Vec::new();
        for i in 0..60 {
            let v = (i % 10 != 9).then(|| {
                if i % 10 == 8 {
                    return format!("{}", rng.below(100_000));
                }
                let n = sizes[rng.below(sizes.len() as u64) as usize];
                char::from(b'a' + (i % 26) as u8).to_string().repeat(n as usize)
            });
            if let Some(v) = &v {
                run(&mut f, c, &["SET", &format!("k{i}"), v]);
                run(&mut f, c, &["HSET", "big", &format!("k{i}"), v]);
                if i < 4 {
                    run(&mut f, c, &["HSET", "small", &format!("k{i}"), v]);
                }
            }
            model.push((format!("k{i}"), v));
        }
        for _ in 0..40 {
            let (mut sent, mut want) = (Vec::new(), String::new());
            for _ in 0..1 + rng.below(4) {
                let n = 1 + rng.below(80) as usize;
                let small = rng.below(4) == 0;
                let picked: Vec<&(String, Option<String>)> =
                    (0..n).map(|_| &model[rng.below(if small { 4 } else { 60 }) as usize]).collect();
                let vals: Vec<Option<&String>> = picked.iter().map(|(_, v)| v.as_ref()).collect();
                let keys = picked.iter().map(|(k, _)| k.as_str());
                match rng.below(4) {
                    0 => {
                        sent.extend(cmd(&["MGET"].into_iter().chain(keys).collect::<Vec<_>>()));
                        want += &array(&vals);
                    }
                    1 => {
                        let h = if small { "small" } else { "big" };
                        sent.extend(cmd(&["HMGET", h].into_iter().chain(keys).collect::<Vec<_>>()));
                        want += &array(&vals);
                    }
                    2 => {
                        let v = vals[0].cloned().unwrap_or_default();
                        let (a, b) = (rng.below(v.len() as u64 + 2) as usize, rng.below(v.len() as u64 + 2) as usize);
                        sent.extend(cmd(&["GETRANGE", &picked[0].0, &a.to_string(), &b.to_string()]));
                        let part = v.get(a..(b + 1).min(v.len())).unwrap_or_default().to_string();
                        want += &bulk(Some(&part));
                    }
                    _ => {
                        sent.extend(cmd(&["PING"]));
                        want += "+PONG\r\n";
                    }
                }
            }
            f.send(c, &sent);
            for _ in 0..200 {
                advance(&mut f, 2);
                if f.peers[&c].received.len() >= want.len() {
                    break;
                }
            }
            f.settle();
            let got = f.take(c);
            assert!(got == want, "graine {seed} : {} o reçus, {} attendus", got.len(), want.len());
        }
        assert_eq!(f.core.out_reserved_for_test(), 0, "graine {seed}");
    }
}

/// Valeurs juste sous le seuil : le tampon déborde ; juste au-dessus : la même demande passe.
/// Trop d'octets référencés : refusée aussi. La connexion continue.
#[test]
fn a_reply_that_does_not_fit_is_refused_whole() {
    let mut f = Fake::new(bounded());
    let c = f.connect();
    for (k, n) in [("under", REF_MIN - 1), ("over", REF_MIN), ("huge", 10 << 20)] {
        assert_eq!(run(&mut f, c, &["SET", k, &"x".repeat(n)]), "+OK\r\n", "{k}");
        assert_eq!(run(&mut f, c, &["HSET", "h", k, &"x".repeat(n)]), ":1\r\n", "{k}");
    }
    for i in 0..200 {
        // un grand Hash : valeurs hors du bloc compact
        run(&mut f, c, &["HSET", "h", &format!("f{i}"), "v"]);
    }
    let refused = std::str::from_utf8(TOO_BIG).unwrap();
    for head in [&["MGET"][..], &["HMGET", "h"][..]] {
        let got = run(&mut f, c, &many(head, "under", 4000));
        assert!(got == refused, "{} o : {:.60}", got.len(), got);
        let got = run(&mut f, c, &many(head, "over", 4000));
        assert!(got == array(&vec![Some(&"x".repeat(REF_MIN)); 4000]), "{} o", got.len());
        let got = run(&mut f, c, &many(head, "huge", 26));
        assert!(got == refused, "260 Mio référencés pour 1024 / 4 : {} o", got.len());
    }
    assert_eq!(run(&mut f, c, &["PING"]), "+PONG\r\n");
    assert_eq!(f.core.out_reserved_for_test(), 0);
}

/// Plus de clients que de place : chacun attend son tour, tous sont servis, le budget n'est
/// jamais dépassé.
#[test]
fn big_replies_take_turns() {
    let mut f = Fake::new(bounded());
    let conns: Vec<Slot> = (0..12).map(|_| f.connect()).collect();
    let v = "x".repeat(600);
    run(&mut f, conns[0], &["SET", "k", &v]);
    let get = cmd(&["MGET"].into_iter().chain(std::iter::repeat_n("k", 3000)).collect::<Vec<_>>());
    let want = array(&vec![Some(&v); 3000]);
    for &c in &conns {
        f.peers.get_mut(&c).unwrap().stalled = true;
        f.send(c, &get);
        f.send(c, b"PING\r\n");
    }
    let mut waited = false;
    for i in 0..400 {
        advance(&mut f, 1);
        assert!(f.core.out_reserved_for_test() <= 2 << 20);
        waited |= conns.iter().any(|&c| f.core.pending_out_of(c) == 0 && f.peers[&c].received.is_empty());
        if i % 4 == 3 {
            conns.iter().for_each(|&c| {
                unstall(&mut f, c);
                f.peers.get_mut(&c).unwrap().stalled = i < 60;
            });
        }
    }
    f.settle();
    assert!(waited, "personne n'a attendu : le test ne teste rien");
    for &c in &conns {
        let got = f.take(c);
        assert!(got == format!("{want}+PONG\r\n"), "connexion {c} : {} o", got.len());
    }
    assert_eq!(f.core.out_reserved_for_test(), 0);
}

/// Client qui ne lit pas : les valeurs supprimées entre-temps lui arrivent quand même, et
/// rien n'est recopié.
#[test]
fn a_slow_reader_gets_deleted_values() {
    let mut f = Fake::new(bounded());
    let (c, d) = (f.connect(), f.connect());
    let v = "y".repeat(5000);
    for k in ["a", "b", "c"] {
        run(&mut f, d, &["SET", k, &v]);
    }
    f.peers.get_mut(&c).unwrap().stalled = true;
    let keys: Vec<&str> = ["a", "b", "c"].into_iter().cycle().take(90).collect();
    f.send(c, &cmd(&["MGET"].into_iter().chain(keys).collect::<Vec<_>>()));
    f.settle();
    assert!(f.core.real_out_of(c) < 20 << 10, "{} o tenus par la sortie", f.core.real_out_of(c));
    assert_eq!(run(&mut f, d, &["DEL", "a", "b", "c"]), ":3\r\n");
    for i in 0..50 {
        run(&mut f, d, &["SET", &format!("n{i}"), &"z".repeat(5000)]);
    }
    unstall(&mut f, c);
    f.settle();
    let got = f.take(c);
    assert!(got == array(&vec![Some(&v); 90]), "{} o", got.len());
}

/// Bulk strings d'une réponse, à plat (entiers et tableaux imbriqués ignorés).
fn bulks(mut r: &str) -> Vec<String> {
    let mut v = Vec::new();
    while !r.is_empty() {
        let (head, rest) = r.split_once("\r\n").expect("ligne");
        r = rest;
        if let Some(n) = head.strip_prefix('$').and_then(|n| n.parse::<usize>().ok()) {
            v.push(r[..n].to_string());
            r = &r[n + 2..];
        }
    }
    v
}

/// Remplit `h`, `s`, `z`, `l` et des clés `key…` de `n` éléments, certains gros.
fn fill_all(f: &mut Fake, c: Slot, n: usize) {
    let v = |i: usize| if i % 50 == 7 { format!("{i}{}", "v".repeat(3000)) } else { format!("v{i}") };
    for lot in (0..n).collect::<Vec<_>>().chunks(200) {
        let args = |head: &[&str], item: &dyn Fn(usize) -> Vec<String>| {
            let mut a: Vec<String> = head.iter().map(|s| s.to_string()).collect();
            lot.iter().for_each(|&i| a.extend(item(i)));
            a
        };
        for a in [
            args(&["HSET", "h"], &|i| vec![format!("f{i}"), v(i)]),
            args(&["SADD", "s"], &|i| vec![v(i)]),
            args(&["ZADD", "z"], &|i| vec![format!("{i}.5"), v(i)]),
            args(&["ZADD", "z2"], &|i| vec![format!("{i}"), v(2 * i)]),
            args(&["RPUSH", "l"], &|i| vec![v(i)]),
            args(&["RPUSH", "same"], &|_| vec!["x".into()]),
            args(&["MSET"], &|i| vec![format!("key{i:05}"), v(i)]),
        ] {
            let got = run(f, c, &a.iter().map(String::as_str).collect::<Vec<_>>());
            assert!(!got.starts_with('-'), "{got}");
        }
    }
}

type Members = std::collections::BTreeSet<String>;

fn members(r: &str) -> Members {
    bulks(r).into_iter().collect()
}

/// Un scan complet à COUNT énorme : éléments par `per`, triés, et nombre de pages.
fn scan_all(f: &mut Fake, c: Slot, head: &[&str], per: usize) -> (Vec<Vec<String>>, usize) {
    let (mut cur, mut got, mut pages) = ("0".to_string(), Vec::new(), 0);
    loop {
        let args: Vec<&str> = head.iter().copied().chain([cur.as_str(), "COUNT", "100000000"]).collect();
        let mut page = bulks(&run(f, c, &args));
        cur = page.remove(0);
        pages += 1;
        assert_eq!(page.len() % per, 0);
        got.extend(page.chunks(per).map(<[String]>::to_vec));
        if cur == "0" {
            got.sort();
            return (got, pages);
        }
    }
}

const N: usize = 1500;

/// Réponses exactes des commandes déterministes, et scans.
fn transcript(f: &mut Fake) -> (Vec<(String, String)>, Vec<Vec<Vec<String>>>, usize) {
    let c = f.connect();
    fill_all(f, c, N);
    let mut pages = 0;
    let scans = [(&["SCAN"][..], 1), (&["HSCAN", "h"], 2), (&["SSCAN", "s"], 1), (&["ZSCAN", "z2"], 2)]
        .into_iter()
        .map(|(head, per)| {
            let (all, n) = scan_all(f, c, head, per);
            pages += n;
            all
        })
        .collect();
    let many = |head: &[&str], n: usize| -> String {
        head.iter().map(|s| s.to_string()).chain((0..n).map(|i| format!("v{}", i * 3))).collect::<Vec<_>>().join(" ")
    };
    let replies = [
        &many(&["SMISMEMBER", "s"], 6000),
        &many(&["ZMSCORE", "z"], 6000),
        "LPOS same x COUNT 0",
        "LPOS same x COUNT 1400 RANK -3",
        "LPOS none x COUNT 0",
        "KRANGE key  1400",
        "ZUNION 2 z z2 WITHSCORES",
        "ZINTER 2 z z2",
        "ZDIFF 2 z z2",
        "SRANDMEMBER none 5",
        "SRANDMEMBER l 5",
        "SMISMEMBER l 5",
        "LPOP l 700",
        "RPOP l 1",
        "LPOP none 700",
        "LPOP z 700",
        "ZPOPMIN z 600",
        "ZPOPMAX z 5000",
        "ZPOPMAX z 2",
        "SPOP l 2",
        "SPOP none 2",
        "LLEN l",
        "ZCARD z",
    ]
    .into_iter()
    .map(|line| (format!("{line:.30}"), run(f, c, &line.split(' ').collect::<Vec<_>>())))
    .collect();
    (replies, scans, pages)
}

/// Mêmes réponses avec et sans `maxmemory` ; pages de scan plus petites, mais tout sort, une
/// fois.
#[test]
fn bounded_replies_match_unbounded_ones() {
    // l'un après l'autre : le mode strict est global
    let free = transcript(&mut Fake::new(Config { max_conn: 8, ..Config::default() }));
    let mut f = Fake::new(bounded());
    let strict = transcript(&mut f);
    for ((name, x), (_, y)) in strict.0.iter().zip(&free.0) {
        assert!(x == y, "{name} : {} o contre {} o, {x:.80} / {y:.80}", x.len(), y.len());
        assert!(!x.is_empty() && !x.starts_with("-ERR"), "{name} : {x:.80}");
    }
    assert!(strict.1 == free.1, "scans : {:?}", strict.1.iter().map(Vec::len).collect::<Vec<_>>());
    assert!(strict.1.iter().all(|s| s.len() >= N && s.windows(2).all(|w| w[0] != w[1])));
    assert!(strict.2 > free.2, "pages pas bornées : {} contre {}", strict.2, free.2);
    assert_eq!(f.core.out_reserved_for_test(), 0);
}

#[test]
fn random_picks_and_pops_under_maxmemory() {
    let mut f = Fake::new(bounded());
    let c = f.connect();
    fill_all(&mut f, c, N);
    let all = members(&run(&mut f, c, &["SMEMBERS", "s"]));
    for (n, len) in [("10", 10), ("400", 400), ("1000", 1000), ("9999", N)] {
        let got = run(&mut f, c, &["SRANDMEMBER", "s", n]);
        assert_eq!((bulks(&got).len(), members(&got).len()), (len, len));
        assert!(members(&got).is_subset(&all));
        let pairs = bulks(&run(&mut f, c, &["HRANDFIELD", "h", n, "WITHVALUES"]));
        assert_eq!(pairs.len(), 2 * len);
        assert!(pairs.chunks(2).all(|p| p[1].trim_start_matches('v').starts_with(&p[0][1..])));
        let pairs = bulks(&run(&mut f, c, &["ZRANDMEMBER", "z", n, "WITHSCORES"]));
        assert_eq!(pairs.len(), 2 * len);
        assert!(pairs.chunks(2).all(|p| p[0].trim_start_matches('v').starts_with(p[1].trim_end_matches(".5"))));
    }
    assert_eq!(bulks(&run(&mut f, c, &["SRANDMEMBER", "s", "-5000"])).len(), 5000);
    let popped = members(&run(&mut f, c, &["SPOP", "s", "900"]));
    let rest = members(&run(&mut f, c, &["SMEMBERS", "s"]));
    assert_eq!((popped.len(), rest.len()), (900, N - 900));
    assert!(popped.union(&rest).eq(all.iter()));
    assert_eq!(f.core.out_reserved_for_test(), 0);
}

/// Retraits trop gros : refusés, rien n'a bougé, ni les éléments ni le TTL.
#[test]
fn refused_pops_remove_nothing() {
    let mut f = Fake::new(bounded());
    let c = f.connect();
    let member = |i: usize| format!("{i:08}{}", "m".repeat(400));
    for lot in 0..15 {
        let m: Vec<String> = (lot * 200..lot * 200 + 200).map(member).collect();
        let refs = m.iter().map(String::as_str);
        run(&mut f, c, &["SADD", "s"].into_iter().chain(refs.clone()).collect::<Vec<_>>());
        run(&mut f, c, &["RPUSH", "l"].into_iter().chain(refs.clone()).collect::<Vec<_>>());
        run(&mut f, c, &["ZADD", "z"].into_iter().chain(refs.flat_map(|m| ["1", m])).collect::<Vec<_>>());
    }
    run(&mut f, c, &["EXPIRE", "s", "1000"]);
    // l'ensemble entier ne tient pas dans une réponse : vérifié par lots
    let all_there = |f: &mut Fake| {
        (0..15).all(|lot| {
            let m: Vec<String> = (lot * 200..lot * 200 + 200).map(member).collect();
            let got = run(f, c, &["SMISMEMBER", "s"].into_iter().chain(m.iter().map(String::as_str)).collect::<Vec<_>>());
            got == format!("*200\r\n{}", ":1\r\n".repeat(200))
        }) && run(f, c, &["SCARD", "s"]) == ":3000\r\n"
    };
    assert!(all_there(&mut f));
    assert_eq!(run(&mut f, c, &["SMEMBERS", "s"]), std::str::from_utf8(TOO_BIG).unwrap());
    let refused = std::str::from_utf8(TOO_BIG).unwrap();
    for cmd in [["SPOP", "s"], ["LPOP", "l"], ["RPOP", "l"], ["ZPOPMIN", "z"], ["ZPOPMAX", "z"]] {
        for n in ["2900", "99999"] {
            let got = run(&mut f, c, &[cmd[0], cmd[1], n]);
            assert!(got == refused, "{cmd:?} {n} : {} o", got.len());
        }
    }
    assert!(all_there(&mut f));
    assert_ne!(run(&mut f, c, &["TTL", "s"]), ":-1\r\n");
    assert_eq!(run(&mut f, c, &["LLEN", "l"]), ":3000\r\n");
    assert_eq!(run(&mut f, c, &["ZCARD", "z"]), ":3000\r\n");
    assert_eq!(bulks(&run(&mut f, c, &["SPOP", "s", "500"])).len(), 500);
    assert_eq!(f.core.out_reserved_for_test(), 0);
}

/// Réserve demandée plus grande que le budget : ramenée à ce qu'il peut donner, la commande
/// répond et les autres clients ne sont pas bloqués.
#[test]
fn an_oversized_reservation_never_waits_forever() {
    let mut f = Fake::new(Config { output_budget: 300 << 10, ..bounded() });
    let (c, d) = (f.connect(), f.connect());
    run(&mut f, d, &["ZADD", "z", "1.5", "m"]);
    for head in ["ZMSCORE", "SMISMEMBER"] {
        let got = run(&mut f, c, &many(&[head, "z"], "m", 60_000));
        assert!(!got.is_empty(), "{head} attend encore");
        assert_eq!(run(&mut f, d, &["GET", "none"]), "$-1\r\n");
    }
    assert!(run(&mut f, c, &["SCAN", "0"]).starts_with("*2\r\n"));
    assert_eq!(f.core.out_reserved_for_test(), 0);
}

/// Un flot de petites réponses qui occupe tout le budget ne fait pas attendre une grosse
/// réponse sans fin.
#[test]
fn small_replies_do_not_starve_a_big_one() {
    let mut f = Fake::new(Config { max_conn: 40, ..bounded() });
    let big = f.connect();
    let small: Vec<Slot> = (0..30).map(|_| f.connect()).collect();
    let v = "x".repeat(600);
    run(&mut f, big, &["SET", "k", &v]);
    let mut served = 0;
    let mut sent = false;
    for i in 0..600 {
        // clients un peu lents : chacun tient sa réserve quelques tours
        for (j, &s) in small.iter().enumerate() {
            let stalled = (i + j) % 6 != 0;
            if stalled {
                f.peers.get_mut(&s).unwrap().stalled = true;
            } else {
                unstall(&mut f, s);
            }
            if f.peers[&s].received.len() >= 607 || i == 0 {
                f.peers.get_mut(&s).unwrap().received.clear();
                f.send(s, b"GET k\r\n");
            }
        }
        if i == 20 {
            f.send(big, &cmd(&["MGET"].into_iter().chain(std::iter::repeat_n("k", 3000)).collect::<Vec<_>>()));
            sent = true;
        }
        advance(&mut f, 1);
        if sent && f.peers[&big].received.len() == array(&vec![Some(&v); 3000]).len() {
            served = i;
            break;
        }
    }
    assert!(served > 0, "la grosse réponse attend encore : {} o réservés", f.core.out_reserved_for_test());
}

/// Collections aux éléments de toutes tailles, avec et sans place à réserver : réponses entières
/// et exactes, envois entiers ou coupés, et toute la place rendue.
#[test]
fn collections_with_big_elements_are_whole() {
    for (n, sends) in [(12, Sends::Full), (12, Sends::Half), (200, Sends::Half), (700, Sends::Full), (700, Sends::Half)] {
        let mut f = Fake::new(bounded());
        f.sends = sends;
        let c = f.connect();
        let sizes = [3, 100, REF_MIN - 1, REF_MIN, 4095, 4096, 20_000];
        let val = |i: usize| format!("{i:05}{}", "x".repeat(sizes[i % sizes.len()]));
        // membres de ZSet recopiés : plus petits, mais plus que le tampon à eux tous
        let zval = |i: usize| format!("{i:05}{}", "z".repeat(sizes[i % 4]));
        for i in 0..n {
            let (v, z, i) = (val(i), zval(i), i.to_string());
            run(&mut f, c, &["RPUSH", "l", &v]);
            run(&mut f, c, &["SADD", "s", &v]);
            run(&mut f, c, &["HSET", "h", &i, &v]);
            run(&mut f, c, &["ZADD", "z", &i, &z]);
        }
        let all = |f: &mut Fake, args: &[&str]| {
            f.peers.get_mut(&c).unwrap().received.clear();
            let mut sent = cmd(args);
            sent.extend(cmd(&["ECHO", "fin"]));
            f.send(c, &sent);
            for _ in 0..20_000 {
                advance(f, 2);
                if f.peers[&c].received.ends_with(b"$3\r\nfin\r\n") {
                    break;
                }
            }
            let got = String::from_utf8(core::mem::take(&mut f.peers.get_mut(&c).unwrap().received)).unwrap();
            let got = got.strip_suffix("$3\r\nfin\r\n").unwrap_or_else(|| panic!("{args:?} : réponse coupée"));
            bulks(got)
        };
        let vals: Vec<String> = (0..n).map(val).collect();
        assert!(all(&mut f, &["LRANGE", "l", "0", "-1"]) == vals, "LRANGE de {n}");
        assert!(all(&mut f, &["LRANGE", "l", "3", "-3"]) == vals[3..n - 2], "LRANGE partiel de {n}");
        let zvals: Vec<String> = (0..n).map(zval).collect();
        assert!(all(&mut f, &["ZRANGE", "z", "0", "-1"]) == zvals, "ZRANGE de {n}");
        let rev: Vec<String> = (0..n).rev().flat_map(|i| [zval(i), i.to_string()]).collect();
        assert!(all(&mut f, &["ZREVRANGE", "z", "0", "-1", "WITHSCORES"]) == rev, "ZREVRANGE de {n}");
        let mut got = all(&mut f, &["SMEMBERS", "s"]);
        got.sort();
        assert!(got == vals, "SMEMBERS de {n}");
        let mut got = all(&mut f, &["HVALS", "h"]);
        got.sort();
        assert!(got == vals, "HVALS de {n}");
        let got = all(&mut f, &["HGETALL", "h"]);
        let mut pairs: Vec<(usize, &String)> = got.chunks(2).map(|p| (p[0].parse().unwrap(), &p[1])).collect();
        pairs.sort();
        assert!(pairs.len() == n && pairs.iter().enumerate().all(|(i, (k, v))| *k == i && **v == vals[i]), "HGETALL de {n}");
        advance(&mut f, 50);
        assert_eq!(f.core.out_reserved_for_test(), 0, "réserve de sortie pas rendue ({n})");
    }
}

/// Atomicité : la réponse est celle de l'instant où la commande s'exécute, quoi qu'il arrive
/// à la collection pendant qu'un client lent la reçoit.
#[test]
fn a_slow_reader_gets_the_collection_of_one_instant() {
    const N: usize = 3000;
    for strict in [true, false] {
        let mut f = Fake::new(if strict { bounded() } else { Config { max_conn: 8, ..Config::default() } });
        let (c, slow) = (f.connect(), f.connect());
        for i in 0..N {
            let (n, v) = (format!("{i:05}"), format!("{i:05}{}", "x".repeat(if i % 100 == 0 { 5000 } else { 40 })));
            f.send(c, &[cmd(&["RPUSH", "l", &v]), cmd(&["SADD", "s", &v]), cmd(&["HSET", "h", &n, &v]), cmd(&["ZADD", "z", &n, &n]), cmd(&["SET", &format!("key{n}"), "v"])].concat());
            f.settle();
        }
        f.take(c);
        for args in [&["LRANGE", "l", "0", "-1"][..], &["SMEMBERS", "s"], &["HGETALL", "h"], &["ZRANGE", "z", "0", "-1", "WITHSCORES"], &["KEYS", "key*"]] {
            let want = run(&mut f, c, args);
            assert!(want.starts_with('*'), "{args:?} : {}", &want[..want.len().min(80)]);
            f.sends = Sends::Half;
            f.peers.get_mut(&slow).unwrap().stalled = true;
            f.send(slow, &cmd(args));
            f.settle();
            // pendant ce temps, tout change
            run(&mut f, c, &["LSET", "l", "1500", "autre"]);
            run(&mut f, c, &["SREM", "s", &format!("01500{}", "x".repeat(5000))]);
            run(&mut f, c, &["HSET", "h", "01500", "autre"]);
            run(&mut f, c, &["ZADD", "z", "-1", "01500"]);
            run(&mut f, c, &["DEL", "key01500"]);
            unstall(&mut f, slow);
            advance(&mut f, 50);
            f.settle();
            assert!(f.take(slow) == want, "{args:?} (maxmemory : {strict})");
            // remis comme avant
            let v = format!("01500{}", "x".repeat(5000));
            for back in [&["LSET", "l", "1500", &v][..], &["SADD", "s", &v], &["HSET", "h", "01500", &v], &["ZADD", "z", "1500", "01500"], &["SET", "key01500", "v"]] {
                run(&mut f, c, back);
            }
            f.sends = Sends::Full;
        }
    }
}
