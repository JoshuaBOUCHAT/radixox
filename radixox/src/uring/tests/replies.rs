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

/// MGET, HMGET (petit Hash et grand), GETRANGE de toutes tailles, en pipeline avec d'autres
/// commandes : mêmes octets que la réponse recopiée, envois entiers ou coupés en deux ; à la
/// fin, toute la place de sortie est rendue.
#[test]
fn sliced_replies_match_the_model() {
    for seed in 1..=12u64 {
        let mut rng = Rng(seed * 0x9e37_79b9);
        let mut f = Fake::new(bounded());
        f.sends = if seed % 2 == 0 { Sends::Half } else { Sends::Full };
        let c = f.connect();
        let sizes = [0, 5, 100, REF_MIN as u64 - 1, REF_MIN as u64, 3000, 5000, 20_000];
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
    let many = |cmd: &[&'static str], k: &'static str, n: usize| -> Vec<&'static str> {
        cmd.iter().copied().chain(std::iter::repeat_n(k, n)).collect()
    };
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
