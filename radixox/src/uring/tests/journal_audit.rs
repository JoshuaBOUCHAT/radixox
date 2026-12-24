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
