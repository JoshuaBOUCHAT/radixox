import sys
p='radixox/tests/maxmemory.rs'
s=open(p).read()
mark="/// Sous `maxmemory`, HGETALL / HKEYS / HVALS / SMEMBERS / ZRANGE / LRANGE d'une grande"
assert s.count(mark)==1
T1='''/// Le budget d'entrée rempli par des clients bloqués qui continuent d'envoyer (leurs frames
/// complètes attendent) ne ferme pas les autres : avant le 2026-12-24, toute connexion dont
/// une frame tombait à cheval sur deux réceptions recevait `-OOM` et était fermée, fût-ce
/// un `PING`.
#[test]
fn blocked_clients_filling_the_input_budget_do_not_evict_others() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    let dir = test_dir("blockedinput");
    let server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let pings = b"*1\\r\\n$4\\r\\nPING\\r\\n".repeat(300_000);
    let mut blocked = Vec::new();
    for _ in 0..4 {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
        s.write_all(b"*3\\r\\n$5\\r\\nBLPOP\\r\\n$4\\r\\nrien\\r\\n$1\\r\\n0\\r\\n").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        s.set_nonblocking(true).unwrap();
        blocked.push(s);
    }
    for _ in 0..20 {
        for s in &mut blocked {
            let _ = s.write(&pings);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let m = info(&mut common::conn(PORT));
    let budget = 2 * MB; // `io_budget_for(64 Mio)`
    assert!(num(&m, "clients_input_bytes") > budget * 9 / 10, "budget pas rempli : {}", m["clients_input_bytes"]);
    for i in 0..10 {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"*1\\r\\n$4\\r\\nPI").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let _ = s.write_all(b"NG\\r\\n");
        let mut buf = [0u8; 128];
        let n = s.read(&mut buf).unwrap_or(0);
        assert_eq!(String::from_utf8_lossy(&buf[..n]), "+PONG\\r\\n", "client {i}");
    }
    assert!(server.peak_anon() <= 64 * MB, "pic {} o pour 64 Mio", server.peak_anon());
    let _ = std::fs::remove_dir_all(&dir);
}

'''
T2='''/// Une connexion suspendue par le budget d'entrée puis parquée sur un job (KEYS, HGETALL en
/// flux) reprend sa réception : le parquage change son époque, et elle sortait de la liste
/// des suspendues sans être réarmée, muette pour toujours.
#[test]
fn a_throttled_connection_parked_on_a_job_resumes() {
    use std::io::{Read, Write};
    #[allow(non_snake_case)]
    let PORT = common::free_port();
    const PINGS: usize = 250_000;
    let dir = test_dir("throttlejob");
    let _server = spawn(PORT, &dir, &[("RADIXOX_MAXMEMORY", "64mb")]);
    let mut c = common::conn(PORT);
    fill(&mut c, 100, |p, i| {
        p.cmd("SET").arg(format!("k{i}")).arg("v");
    });
    let mut s = std::net::TcpStream::connect(("127.0.0.1", PORT)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(b"*3\\r\\n$5\\r\\nBLPOP\\r\\n$1\\r\\nq\\r\\n$1\\r\\n0\\r\\n").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let mut w = s.try_clone().unwrap();
    let sender = std::thread::spawn(move || {
        let _ = w.write_all(b"*2\\r\\n$4\\r\\nKEYS\\r\\n$1\\r\\n*\\r\\n");
        let _ = w.write_all(&b"*1\\r\\n$4\\r\\nPING\\r\\n".repeat(PINGS));
    });
    let end = Instant::now() + Duration::from_secs(10);
    while num(&info(&mut c), "input_budget_throttled_clients") == 0 {
        assert!(Instant::now() < end, "jamais suspendue");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _: i64 = redis::cmd("RPUSH").arg("q").arg("x").query(&mut c).unwrap();
    // BLPOP, KEYS (100 000 clés), puis un PONG par PING : comptés sur leur fin
    let (mut pongs, mut tail) = (0, Vec::new());
    let mut buf = vec![0u8; 1 << 16];
    while pongs < PINGS {
        let n = s.read(&mut buf).unwrap_or_else(|e| panic!("muette après {pongs} PONG : {e}"));
        assert!(n > 0, "fermée après {pongs} PONG");
        tail.extend_from_slice(&buf[..n]);
        pongs += tail.windows(7).filter(|w| w == b"+PONG\\r\\n").count();
        tail.drain(..tail.len().saturating_sub(6));
    }
    sender.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

'''
which={'1':T1,'2':T2}[sys.argv[1]]
s=s.replace(mark,which+mark); open(p,'w').write(s)
