//! Ordre d'exécution d'un pipeline sous `maxmemory` : une écriture qui attend de la place
//! arrête sa connexion ; ce qui la suit ne passe pas devant et ne s'exécute qu'une fois.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;

/// Envoie des commandes en une fois ; rend leurs réponses (d'une ligne chacune).
fn lines(c: &mut BufReader<TcpStream>, cmds: &str) -> Vec<String> {
    let n = cmds.matches("\r\n").count();
    let mut w = c.get_ref().try_clone().unwrap();
    let cmds = cmds.to_string();
    let t = std::thread::spawn(move || w.write_all(cmds.as_bytes()).unwrap());
    let replies = (0..n)
        .map(|_| {
            let mut l = String::new();
            assert!(c.read_line(&mut l).unwrap() > 0, "connexion fermée");
            l.trim_end().to_string()
        })
        .collect();
    t.join().unwrap();
    replies
}

/// Le coût d'un `ZUNIONSTORE` (taille de ses sources) n'est connu qu'à l'admission : la
/// fenêtre a déjà prévu des séries AMAC pour les `INCR` qui le suivent.
#[test]
fn frames_behind_a_write_waiting_for_memory_run_once_and_after_it() {
    let port = common::free_port();
    common::start_server_env(port, &[("RADIXOX_MAXMEMORY", "64mb"), ("RADIXOX_MAXMEMORY_POLICY", "noeviction")]);
    let mut c = BufReader::new(TcpStream::connect(("127.0.0.1", port)).unwrap());
    for i in 0..60 {
        let zadd: String = (i * 1000..(i + 1) * 1000).map(|j| format!("ZADD z {j} m{j}\r\n")).collect();
        lines(&mut c, &zadd);
    }
    let want: Vec<String> = (1..=8).map(|i| format!(":{i}")).collect();
    let mut keys = 0;
    for round in 0..2 {
        // Base pleine, puis quatre clés sur cinq supprimées : des trous que le GC peut
        // rendre, le registre reste près de la limite.
        let val = "v".repeat(100 + 37 * round);
        let mut n = 0;
        while n < 400_000 {
            let sets: String = (n..n + 500).map(|i| format!("SET r{round}:{i} {val}\r\n")).collect();
            n += 500;
            if lines(&mut c, &sets).iter().any(|r| r.starts_with("-OOM")) {
                break;
            }
        }
        for from in (0..n).step_by(1000) {
            let dels: String = (from..from + 1000).filter(|i| i % 5 != 0).map(|i| format!("DEL r{round}:{i}\r\n")).collect();
            lines(&mut c, &dels);
        }
        for _ in 0..40 {
            keys += 1;
            let got = lines(&mut c, &format!("ZUNIONSTORE d 1 z\r\n{}DEL d\r\n", format!("INCR c{keys}\r\n").repeat(8)));
            assert!(got[0] == ":60000" || got[0].starts_with("-OOM"), "ZUNIONSTORE : {got:?}");
            // `-OOM` possible aussi pour un INCR, jamais un saut ni un retour en arrière
            let done: Vec<&String> = got[1..9].iter().filter(|r| !r.starts_with("-OOM")).collect();
            assert!(done.iter().zip(&want).all(|(a, b)| *a == b), "tour {round}, INCR dans le désordre : {got:?}");
        }
    }
}
