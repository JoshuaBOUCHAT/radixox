//! Le découpage du flux sur le fil : commandes inline, noms inconnus, erreurs
//! de protocole (réponse puis fermeture, comme Redis).

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

static PORT: LazyLock<u16> = LazyLock::new(common::free_port);

static INIT: OnceLock<()> = OnceLock::new();

fn conn() -> TcpStream {
    INIT.get_or_init(|| common::start_server(*PORT));
    let s = TcpStream::connect(("127.0.0.1", *PORT)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s
}

/// Envoie `req`, lit jusqu'à la fermeture par le serveur.
fn until_close(req: &[u8]) -> String {
    let mut s = conn();
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).expect("le serveur doit fermer la connexion");
    String::from_utf8_lossy(&out).into()
}

/// Envoie `req`, lit exactement `n` octets de réponse.
fn reply(req: &[u8], n: usize) -> String {
    let mut s = conn();
    s.write_all(req).unwrap();
    let mut out = vec![0; n];
    s.read_exact(&mut out).unwrap();
    String::from_utf8_lossy(&out).into()
}

#[test]
fn inline_commands() {
    let r = "+OK\r\n$3\r\na b\r\n+PONG\r\n";
    assert_eq!(reply(b"SET inline:k \"a b\"\r\nGET inline:k\r\n\r\nping\n", r.len()), r);
}

#[test]
fn unknown_and_bad_arguments_keep_the_connection() {
    let r = "-ERR unknown command 'dump'\r\n-ERR wrong number of arguments for 'get' command\r\n+PONG\r\n";
    assert_eq!(reply(b"DUMP k\r\nGET\r\nPING\r\n", r.len()), r);
}

#[test]
fn protocol_error_replies_then_closes() {
    // Les commandes valides d'avant répondent, puis l'erreur, puis la fermeture.
    let out = until_close(b"PING\r\n*1\r\n$-5\r\n");
    assert_eq!(out, "+PONG\r\n-ERR Protocol error: invalid bulk length\r\n");
    let out = until_close(b"*1\r\n$18446744073709551615\r\nGET\r\n");
    assert_eq!(out, "-ERR Protocol error: invalid bulk length\r\n");
    let out = until_close(b"ECHO \"abc\r\n");
    assert_eq!(out, "-ERR Protocol error: unbalanced quotes in request\r\n");
}

/// Un timeout que ni `Duration` ni l'horloge ne représentent était un panic : serveur arrêté.
#[test]
fn huge_blocking_timeout_is_refused() {
    let r = "-ERR timeout is out of range\r\n";
    for t in ["1e30", "18446744073709551000", "1e300", "9223372036854780"] {
        for cmd in ["BLPOP hostile:l", "BRPOP hostile:l", "BRPOPLPUSH hostile:l hostile:d", "BZPOPMIN hostile:z"] {
            assert_eq!(reply(format!("{cmd} {t}\r\n").as_bytes(), r.len()), r, "{cmd} {t}");
        }
    }
    // Le plus grand accepté, et WAIT, qui compte en millisecondes sur 64 bits : attendent.
    for cmd in ["BLPOP hostile:l 9223372036854775", "WAIT 1 18446744073709551615"] {
        let mut waiting = conn();
        waiting.write_all(format!("{cmd}\r\n").as_bytes()).unwrap();
        assert_eq!(reply(b"PING\r\n", 7), "+PONG\r\n", "{cmd}");
    }
}

/// `-i64::MIN` n'existe pas : la valeur était enroulée et rangée fausse.
#[test]
fn decrby_min_is_refused() {
    let r = "+OK\r\n-ERR decrement would overflow\r\n-ERR decrement would overflow\r\n$1\r\n0\r\n";
    let req = b"SET hostile:n 0\r\nDECRBY hostile:n -9223372036854775808\r\nDECRBY hostile:absent -9223372036854775808\r\nGET hostile:n\r\n";
    assert_eq!(reply(req, r.len()), r);
}

/// Échéance près de `i64::MAX` ms : arrondie à la seconde au-dessus, elle ressortait négative.
#[test]
fn far_expiry_stays_positive() {
    let r = "+OK\r\n:1\r\n:9223372036854775807\r\n";
    let req = b"SET hostile:far x\r\nPEXPIREAT hostile:far 9223372036854775807\r\nPEXPIRETIME hostile:far\r\n";
    assert_eq!(reply(req, r.len()), r);
}

/// `CONFIG GET` avec beaucoup d'étoiles : coût exponentiel, serveur figé.
#[test]
fn config_get_with_many_stars_answers() {
    let r = "*0\r\n+PONG\r\n";
    assert_eq!(reply(format!("CONFIG GET {}!\r\nPING\r\n", "*".repeat(5000)).as_bytes(), r.len()), r);
}

/// Un nom cité dans une erreur ne coupe pas la réponse en deux, et y est tronqué.
#[test]
fn error_replies_do_not_echo_line_breaks() {
    let bad = b"a\r\n+OK\r\n";
    let bulk = |s: &[u8]| [format!("${}\r\n", s.len()).as_bytes(), s, b"\r\n"].concat();
    for (args, r) in [
        (vec![&bad[..]], "-ERR unknown command 'a  +ok  '\r\n"),
        (vec![b"HELLO", b"3", &bad[..]], ""),
        (vec![b"CLIENT", &bad[..]], ""),
        (vec![b"EXPIRE", b"k", b"1", &bad[..]], "-ERR Unsupported option a  +OK  \r\n"),
        (vec![b"PUBSUB", &bad[..]], ""),
        (vec![b"CONFIG", b"SET", &bad[..], &bad[..]], ""),
    ] {
        let mut req = format!("*{}\r\n", args.len()).into_bytes();
        args.iter().for_each(|a| req.extend(bulk(a)));
        req.extend_from_slice(b"QUIT\r\n");
        let out = until_close(&req);
        assert!(out.starts_with(r), "{out:?}");
        assert!(out.starts_with('-') && out.ends_with("\r\n+OK\r\n"), "{out:?}");
        assert_eq!(out.matches("\r\n").count(), 2, "{out:?}");
    }
    let long = vec![0xffu8; 100_000];
    let out = until_close(&[b"*1\r\n", &bulk(&long)[..], b"QUIT\r\n"].concat());
    assert!(out.len() < 1000, "{} octets", out.len());
}

/// Dédoublonner les clés d'un BLPOP en les comparant deux à deux gelait le serveur
/// (100 000 clés : 10 s en release).
#[test]
fn blocking_pop_on_many_keys_answers() {
    let keys: String = (0..100_000).map(|i| format!("$6\r\nm{i:05}\r\n$6\r\nm{i:05}\r\n")).collect();
    let req = format!("*200002\r\n$5\r\nBLPOP\r\n{keys}$4\r\n0.01\r\n");
    assert_eq!(reply(req.as_bytes(), 5), "*-1\r\n");
}

/// Pipeline reçu derrière une commande parquée : consommé frame par frame depuis `rx`,
/// dans l'ordre, sans décaler le reste à chaque frame.
#[test]
fn long_pipeline_behind_a_parked_command_keeps_its_order() {
    const N: usize = 50_000;
    let mut req = String::from("BLPOP parked:none 0.05\r\n");
    let mut want = String::from("*-1\r\n");
    for i in 0..N {
        req += &format!("*2\r\n$4\r\nECHO\r\n$6\r\n{i:06}\r\n");
        want += &format!("$6\r\n{i:06}\r\n");
    }
    let mut s = conn();
    let mut w = s.try_clone().unwrap();
    let t = std::thread::spawn(move || w.write_all(req.as_bytes()).unwrap());
    let mut out = vec![0; want.len()];
    s.read_exact(&mut out).unwrap();
    t.join().unwrap();
    assert!(out == want.as_bytes(), "réponses manquantes ou dans le désordre");
}
