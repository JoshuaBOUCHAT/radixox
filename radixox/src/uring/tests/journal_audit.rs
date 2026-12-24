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
