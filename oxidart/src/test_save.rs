//! Save progressive : la vue T0 lue par le parcours doit être exactement
//! l'état au `begin_save`, quelles que soient les mutations entrelacées.

#[allow(unused_imports)]
use crate::prelude::*;
#[allow(unused_imports)]
use std::{dbg, eprintln, print, println, thread_local};

use std::time::Duration;

use radixox_lib::shared_byte::SharedByte;

use std::collections::VecDeque;

use crate::save::reference::{decoded, expected, save_all};
use crate::value::Value;
use crate::{OxidArt, parse_dump};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn sb(s: &str) -> SharedByte {
    SharedByte::from_str(s)
}

/// Clés à préfixes communs (splits, recompressions, overflow d'enfants).
fn key(rng: &mut Rng) -> String {
    match rng.below(4) {
        0 => format!("k{}", rng.below(300)),
        1 => format!("user:{}", rng.below(40)),
        2 => format!("user:{}:name", rng.below(40)),
        _ => format!("h{}", rng.below(30)),
    }
}

/// Valeurs > 7 octets de temps en temps (compression heap, SharedByte).
fn val(rng: &mut Rng) -> String {
    if rng.below(3) == 0 {
        format!("valeur-longue-{}", rng.next())
    } else {
        format!("v{}", rng.below(1000))
    }
}

thread_local! {
    /// SPOP tire au hasard (seed valart, disposition) : à couper quand on
    /// compare deux arbres soumis aux mêmes opérations.
    static NO_SPOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn random_op(art: &mut OxidArt, rng: &mut Rng) {
    let k = key(rng);
    match rng.below(23) {
        0..=2 => art.set(sb(&k), Value::String(sb(&val(rng)))),
        3 => art.set_ttl(sb(&k), Duration::from_secs(1 + rng.below(5)), Value::String(sb(&val(rng)))),
        4 => {
            art.del(k.as_bytes());
        }
        5 => {
            art.expire(sb(&k), Duration::from_secs(rng.below(4)));
        }
        6 => {
            art.persist(sb(&k));
        }
        7 => {
            let _ = art.incr(sb(&k));
        }
        8..=9 => {
            let pairs: Vec<_> = (0..1 + rng.below(4))
                .map(|_| (sb(&format!("f{}", rng.below(300))), sb(&val(rng))))
                .collect();
            let _ = art.cmd_hset(k.as_bytes(), &pairs, None);
        }
        10 => {
            let fields: Vec<_> = (0..1 + rng.below(6)).map(|_| sb(&format!("f{}", rng.below(300)))).collect();
            let _ = art.cmd_hdel(k.as_bytes(), &fields);
        }
        11 => {
            let members: Vec<_> = (0..1 + rng.below(4)).map(|_| sb(&format!("m{}", rng.below(300)))).collect();
            let _ = art.cmd_sadd(k.as_bytes(), &members, None);
        }
        12 => {
            let members: Vec<_> = (0..1 + rng.below(6)).map(|_| sb(&format!("m{}", rng.below(300)))).collect();
            let _ = art.cmd_srem(k.as_bytes(), &members);
        }
        13 if !NO_SPOP.with(|c| c.get()) => {
            let _ = art.cmd_spop(k.as_bytes(), Some(b"3"));
        }
        13 => {}
        14 => {
            let prefix = format!("user:{}", rng.below(40));
            art.deln(prefix.as_bytes());
        }
        15 if rng.below(2) == 0 => {
            let pairs: Vec<_> = (0..1 + rng.below(4))
                .map(|_| (rng.below(100) as f64 / 4.0, sb(&format!("z{}", rng.below(50)))))
                .collect();
            let _ = art.cmd_zadd(sb(&format!("z{}", rng.below(20))), &pairs, None);
        }
        15 if rng.below(4) == 0 => {
            let items: VecDeque<_> = (0..rng.below(5)).map(|i| sb(&format!("item-{i}"))).collect();
            art.set(sb(&format!("l{}", rng.below(10))), Value::List(items));
        }
        // List sur plusieurs blocs, mutées et supprimées pendant la save (CoW des blocs et
        // des en-têtes, liste différée, libération par tranches)
        15 => {
            use crate::lcommand::End;
            let lk = format!("l{}", rng.below(10));
            let end = if rng.below(2) == 0 { End::Left } else { End::Right };
            match rng.below(9) {
                0..=2 => {
                    let vals: Vec<_> = (0..1 + rng.below(80)).map(|_| sb(&val(rng))).collect();
                    let _ = art.cmd_lpush(lk.as_bytes(), end, &vals, false);
                }
                3 => {
                    let _ = art.cmd_lpop(lk.as_bytes(), end, rng.below(40));
                }
                4 => {
                    let _ = art.cmd_lrem(lk.as_bytes(), rng.below(5) as i64 - 2, val(rng).as_bytes());
                }
                5 => {
                    let _ = art.cmd_linsert(lk.as_bytes(), rng.below(2) == 0, val(rng).as_bytes(), sb(&val(rng)));
                    let _ = art.cmd_lset(lk.as_bytes(), rng.below(100) as i64 - 50, sb(&val(rng)));
                }
                6 => {
                    let _ = art.cmd_ltrim(lk.as_bytes(), rng.below(20) as i64, -(rng.below(20) as i64) - 1);
                }
                7 => {
                    let _ = art.cmd_lmove(lk.as_bytes(), format!("l{}", rng.below(10)).as_bytes(), end, End::Right);
                }
                _ => {
                    art.del(lk.as_bytes());
                    art.zset_free_step(64);
                }
            }
        }
        // grands ZSet (au-delà de 128 membres : index, B+tree, poignées), mutés et
        // supprimés pendant la save ; libération par tranches entre deux opérations
        16 | 17 => {
            let pairs: Vec<_> = (0..1 + rng.below(30))
                .map(|_| ((rng.below(40) as f64) - 20.0, sb(&format!("member:{}", rng.below(700)))))
                .collect();
            let _ = art.cmd_zadd(sb(&format!("bigz{}", rng.below(3))), &pairs, None);
        }
        18 => {
            let members: Vec<_> = (0..1 + rng.below(20)).map(|_| sb(&format!("member:{}", rng.below(700)))).collect();
            let _ = art.cmd_zrem(format!("bigz{}", rng.below(3)).as_bytes(), &members);
            let _ = art.cmd_zincrby(sb(&format!("bigz{}", rng.below(3))), 0.5, sb(&format!("member:{}", rng.below(700))));
        }
        19 if rng.below(8) == 0 => {
            art.del(format!("bigz{}", rng.below(3)).as_bytes());
            art.zset_free_step(64);
        }
        // bitsets : rafales denses (→ classique), offsets lointains (→ compacte),
        // effacements ; les bascules restent en cours d'une opération à l'autre
        20 | 21 => {
            let bk = format!("bits{}", rng.below(3));
            match rng.below(6) {
                0 | 1 => {
                    for _ in 0..1 + rng.below(150) {
                        let _ = art.cmd_setbit(bk.as_bytes(), rng.below(4000) as u32, true);
                    }
                }
                2 => {
                    let _ = art.cmd_setbit(bk.as_bytes(), rng.next() as u32, true);
                }
                3 => {
                    for _ in 0..1 + rng.below(200) {
                        let _ = art.cmd_setbit(bk.as_bytes(), rng.below(4000) as u32, false);
                    }
                }
                4 => {
                    let op = [crate::bcommand::BitOp::And, crate::bcommand::BitOp::Or, crate::bcommand::BitOp::Xor][rng.below(3) as usize];
                    let (a, b) = (format!("bits{}", rng.below(3)), format!("bits{}", rng.below(3)));
                    let _ = art.cmd_bitop(op, bk.as_bytes(), &[a.as_bytes(), b.as_bytes()]);
                }
                _ => {
                    let _ = art.cmd_bitcount(bk.as_bytes(), None);
                    art.zset_free_step(64);
                }
            }
        }
        22 if rng.below(6) == 0 => {
            art.del(format!("bits{}", rng.below(3)).as_bytes());
        }
        _ => {
            let _ = art.get(k.as_bytes());
            art.set_now(art.now + rng.below(2));
            art.zset_free_step(64);
        }
    }
}

#[test]
fn save_t0_view_matches_snapshot() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for round in 0..60 {
        for _ in 0..400 {
            random_op(&mut art, &mut rng);
        }
        let expect = expected(&art);
        let mut ops = Rng(rng.next() | 1);
        let n_ops = 1 + rng.below(8);
        // Budget 1 : un nœud par tranche, mutations entre chaque nœud.
        let got = save_all(&mut art, || 1, |a| {
            for _ in 0..ops.below(n_ops) {
                random_op(a, &mut ops);
            }
        });
        assert_eq!(got.len(), expect.len(), "round {round}");
        assert_eq!(got, expect, "round {round}");
    }
}

#[test]
fn save_heavy_mutation_before_traversal() {
    // Toutes les mutations avant le premier pas : un maximum d'images.
    let mut rng = Rng(77);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for _ in 0..3_000 {
        random_op(&mut art, &mut rng);
    }
    let expect = expected(&art);
    let mut first = true;
    let got = save_all(&mut art, || 64, |a| {
        if std::mem::take(&mut first) {
            for _ in 0..3_000 {
                random_op(a, &mut rng);
            }
        }
    });
    assert_eq!(got, expect);
    // Après la save, l'arbre vivant est cohérent et les libérations
    // différées ont été faites.
    let _ = expected(&art);
}

#[test]
fn save_flushdb_during_save() {
    let mut art = OxidArt::new();
    for i in 0..500 {
        art.set(sb(&format!("key:{i}")), Value::String(sb(&format!("valeur-{i}-xxxxxxxx"))));
        let _ = art.cmd_hset(format!("hash:{}", i % 10).as_bytes(), &[(sb(&format!("f{i}")), sb("v"))], None);
    }
    let expect = expected(&art);
    let mut first = true;
    let got = save_all(&mut art, || 16, |a| {
        if std::mem::take(&mut first) {
            assert!(a.deln(b"") > 0);
            assert!(expected(a).is_empty());
        }
    });
    assert_eq!(got, expect);
    assert!(expected(&art).is_empty());
}

/// Save complète en tranches de budget aléatoire, mutations aléatoires
/// entre les tranches ; le dump décodé doit être l'état T0, TTL compris.
#[test]
fn dump_roundtrip_with_tranches() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for round in 0..40 {
        for _ in 0..500 {
            random_op(&mut art, &mut rng);
        }
        let expect = expected(&art);
        let t0 = art.now;
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        let mut ops = Rng(rng.next() | 1);
        let mut steps = 0;
        while !art.save_step(&mut cur, &mut out, 1 + ops.below(64) as u32) {
            steps += 1;
            for _ in 0..ops.below(4) {
                random_op(&mut art, &mut ops);
            }
        }
        art.finish_save();
        assert!(steps > 0 || expect.len() < 4, "round {round} : une seule tranche");
        assert_eq!(parse_dump(&out).unwrap().t0, t0);
        let got = decoded(&out);
        assert_eq!(got.len(), expect.len(), "round {round}");
        assert_eq!(got, expect, "round {round}");
    }
}

/// lcp : les clés d'un même sous-arbre ne répètent pas leur préfixe.
#[test]
fn dump_prefix_compression() {
    let mut art = OxidArt::new();
    for i in 0..1_000 {
        art.set(sb(&format!("utilisateur:{i:05}:nom")), Value::String(sb("x")));
    }
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    while !art.save_step(&mut cur, &mut out, 1024) {}
    art.finish_save();
    // Clé complète = 21 octets ; avec lcp, ~7 octets par enregistrement.
    assert!(out.len() < 1_000 * 12, "dump de {} octets", out.len());
    assert_eq!(decoded(&out), expected(&art));
}

#[test]
fn dump_rejects_corruption() {
    let mut art = OxidArt::new();
    art.set(sb("a"), Value::String(sb("1")));
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    while !art.save_step(&mut cur, &mut out, 1024) {}
    art.finish_save();
    assert!(parse_dump(&out).is_ok());
    assert!(parse_dump(&out[..out.len() - 1]).is_err());
    let mut bad = out.clone();
    bad[0] = b'X';
    assert!(parse_dump(&bad).is_err());
    let mut extra = out.clone();
    extra.push(0);
    assert!(parse_dump(&extra).is_err());
}

#[test]
fn file_footer_detects_truncation_and_corruption() {
    use crate::save::format;
    use crate::check_footer;

    let mut art = OxidArt::new();
    art.set_now(1_000);
    for i in 0..500 {
        art.set(sb(&format!("k{i}")), Value::String(sb("v")));
    }
    let mut body = Vec::new();
    let mut cur = art.save_start(&mut body);
    while !art.save_step(&mut cur, &mut body, 64) {}
    let digest = cur.digest().value();
    drop(cur);
    art.finish_save();

    let mut file = body.clone();
    file.extend_from_slice(&format::footer(crc32fast::hash(&body), digest));
    assert_eq!(check_footer(&file).unwrap(), &body[..]);
    assert_eq!(parse_dump(check_footer(&file).unwrap()).unwrap().entries.len(), 500);

    // Tronqué : plus de pied valide.
    for cut in [0, 3, file.len() / 2, file.len() - 1] {
        assert!(check_footer(&file[..cut]).is_err(), "cut {cut}");
    }
    // Un octet modifié dans le corps.
    let mut bad = file.clone();
    bad[body.len() / 2] ^= 0x40;
    assert_eq!(check_footer(&bad), Err(crate::DumpError("crc invalide")));
}

// ─── Reload (SAVE_DESIGN.md §5, étape 8) ─────────────────────────────────────

fn dump_of(art: &mut OxidArt) -> Vec<u8> {
    dump_digest_of(art).0
}

/// Dump brut et son condensé (pied).
fn dump_digest_of(art: &mut OxidArt) -> (Vec<u8>, u32) {
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    while !art.save_step(&mut cur, &mut out, 1024) {}
    let digest = cur.digest().value();
    drop(cur);
    art.finish_save();
    (out, digest)
}

fn reload(buf: &[u8], now: u64) -> (OxidArt, crate::LoadStats) {
    let mut art = OxidArt::new();
    art.set_now(now);
    let stats = art.load_dump(buf).expect("reload");
    (art, stats)
}

/// Aller-retour : état aléatoire → dump → reload ; même contenu, même nombre
/// de nœuds (la construction en masse produit l'arbre canonique), puis les
/// deux arbres réagissent pareil à une même suite de mutations (structure
/// rechargée valide : parent_idx, overflow, compressions).
#[test]
fn reload_roundtrip_random() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for round in 0..30 {
        for _ in 0..500 {
            random_op(&mut art, &mut rng);
        }
        let buf = dump_of(&mut art);
        let (mut back, stats) = reload(&buf, art.now);
        let expect = expected(&art);
        assert_eq!(stats.keys as usize, expect.len(), "round {round}");
        assert_eq!(stats.expired, 0, "round {round}");
        assert_eq!(expected(&back), expect, "round {round}");
        // ≤ : l'original garde des clés expirées pas encore nettoyées.
        assert!(back.node_count() <= art.node_count(), "round {round} : nœuds");

        let seed = rng.next() | 1;
        let (mut r1, mut r2) = (Rng(seed), Rng(seed));
        NO_SPOP.with(|c| c.set(true));
        for op in 0..300 {
            random_op(&mut art, &mut r1);
            random_op(&mut back, &mut r2);
            assert!(expected(&back) == expected(&art), "round {round} : divergence à l'op {op}");
        }
        NO_SPOP.with(|c| c.set(false));
    }
}

/// Branchement découvert après coup (`abcd, abcx, ab_`), clé vide, clé
/// préfixe d'une autre, fan-out > inline (overflow léger et huge).
#[test]
fn reload_shapes() {
    let mut art = OxidArt::new();
    for k in ["abcd", "abcx", "ab_", "ab", "", "a", "abcdef", "z"] {
        art.set(sb(k), Value::String(sb(&format!("v-{k}"))));
    }
    for i in 0..90u8 {
        let c = (b'!' + i) as char;
        art.set(sb(&format!("fan:{c}")), Value::String(sb("x")));
        art.set(sb(&format!("fan:{c}:sub")), Value::Int(i as i64));
    }
    let _ = art.cmd_hset(b"h", &[(sb("f"), sb("v")), (sb("g"), sb("w"))], None);
    let _ = art.cmd_sadd(b"s", &[sb("m1"), sb("m2")], None);
    let buf = dump_of(&mut art);
    let (mut back, _) = reload(&buf, art.now);
    assert_eq!(expected(&back), expected(&art));
    assert_eq!(back.node_count(), art.node_count());
    for i in 0..90u8 {
        let c = (b'!' + i) as char;
        assert!(back.del(format!("fan:{c}").as_bytes()));
    }
    assert_eq!(back.get(b"fan:#:sub").map(|v| v.to_int().unwrap()), Some(2));
}

/// Clés expirées entre la save et le reload : sautées, sans casser le
/// chaînage lcp ; les TTL restants sont recalculés et l'évicteur retrouve
/// les clés à TTL (nœuds tagués, parent_idx corrects).
#[test]
fn reload_skips_expired_and_evicts() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for i in 0..2_000 {
        let k = format!("user:{i}:session");
        match i % 3 {
            0 => art.set(sb(&k), Value::String(sb("permanent"))),
            1 => art.set_ttl(sb(&k), Duration::from_secs(10), Value::String(sb("court"))),
            _ => art.set_ttl(sb(&k), Duration::from_secs(100), Value::String(sb("long"))),
        }
    }
    let buf = dump_of(&mut art);

    // 50 s plus tard : les TTL de 10 s ont expiré.
    art.set_now(1_050);
    let (mut back, stats) = reload(&buf, 1_050);
    let expect: Vec<_> = expected(&art);
    assert_eq!(stats.expired, 667);
    assert_eq!(stats.keys as usize, expect.len());
    assert_eq!(expected(&back), expect);
    assert_eq!(back.get_ttl(sb("user:2:session")), crate::TtlResult::KeyWithTtl(50));

    // Plus tard encore : l'évicteur vide les clés longues.
    back.set_now(1_200);
    while back.evict_expired() > 0 {}
    let rest = expected(&back);
    assert!(rest.iter().all(|(_, v, ttl)| ttl.is_none() && *v == crate::save::reference::DumpVal::Str(b"permanent".to_vec())));
    assert!(rest.len() >= 667, "{}", rest.len());
}

#[test]
fn reload_rejects_non_empty_tree_and_bad_dump() {
    let mut art = OxidArt::new();
    art.set(sb("a"), Value::String(sb("1")));
    let buf = dump_of(&mut art);
    assert!(art.load_dump(&buf).is_err());
    let mut fresh = OxidArt::new();
    assert!(fresh.load_dump(&buf[..buf.len() - 1]).is_err());
}

/// Source qui ne rend que de petits morceaux de taille variable : chaque
/// primitive du lecteur finit par chevaucher une frontière de lecture.
struct Dribble<'a> {
    data: &'a [u8],
    rng: Rng,
    max: u64,
}
impl std::io::Read for Dribble<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = (1 + self.rng.below(self.max) as usize).min(out.len()).min(self.data.len());
        out[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

fn file_of(art: &mut OxidArt) -> Vec<u8> {
    let (mut file, digest) = dump_digest_of(art);
    let crc = crc32fast::hash(&file);
    file.extend_from_slice(&crate::save::format::footer(crc, digest));
    file
}

/// Reload d'un fichier par fragments (lectures de 1 à 13 octets, et une
/// valeur plus grande que la fenêtre de lecture) : même résultat qu'en un
/// bloc, crc du pied vérifié au fil de l'eau.
#[test]
fn reload_file_by_fragments() {
    let mut rng = Rng(0x51_7CC1_B727_220A);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for _ in 0..3_000 {
        random_op(&mut art, &mut rng);
    }
    // 3 MB : plus grand que READ_CHUNK (1 MB), agrandit la fenêtre.
    let big: Vec<u8> = (0..3 << 20).map(|i| (i % 251) as u8).collect();
    art.set(sb("grosse"), Value::String(SharedByte::from_slice(&big)));
    let file = file_of(&mut art);
    let expect = expected(&art);

    for max in [1, 13, 1 << 22] {
        let mut back = OxidArt::new();
        back.set_now(art.now);
        let src = Dribble { data: &file, rng: Rng(max | 1), max };
        let stats = back.load_file(src).expect("reload par fragments");
        assert_eq!(stats.keys as usize, expect.len(), "max {max}");
        assert_eq!(expected(&back), expect, "max {max}");
    }
}

#[test]
fn reload_file_rejects_truncation_corruption_and_trailing_bytes() {
    let mut art = OxidArt::new();
    for i in 0..2_000 {
        art.set(sb(&format!("k{i}")), Value::String(sb(&format!("valeur-{i}"))));
    }
    let file = file_of(&mut art);
    let load = |data: &[u8]| OxidArt::new().load_file(Dribble { data, rng: Rng(7), max: 4096 });
    assert!(load(&file).is_ok());
    for cut in [0, 10, file.len() / 2, file.len() - 8, file.len() - 1] {
        assert!(load(&file[..cut]).is_err(), "cut {cut}");
    }
    // Un octet de valeur modifié : le flux reste lisible, seul le crc le voit.
    let mut bad = file.clone();
    let at = file.windows(10).position(|w| w == b"valeur-100").unwrap() + 7;
    bad[at] ^= 0x01;
    match load(&bad) {
        Err(crate::LoadError::Dump(e)) => assert_eq!(e.0, "crc invalide"),
        other => panic!("{other:?}"),
    }
    let mut extra = file.clone();
    extra.push(0);
    assert!(load(&extra).is_err());
}

/// Fichier compressé en tranches minimales (un bloc par appel), relu par
/// fragments : même état. Le format est une frame zstd standard qui redonne
/// exactement le fichier brut.
#[test]
fn reload_compressed_file() {
    use crate::compress::{ZstdReader, ZstdStream};
    use crate::load::Source;
    use std::time::Duration;

    let mut rng = Rng(0xC0FF_EE00_1234_5678);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for _ in 0..3_000 {
        random_op(&mut art, &mut rng);
    }
    let raw = file_of(&mut art);
    let expect = expected(&art);

    for level in [1, 3, 9, 19] {
        let mut z = ZstdStream::new(level);
        let mut packed = Vec::new();
        let mut pos = 0;
        while pos < raw.len() {
            // Petits morceaux d'entrée et temps nul : au plus un bloc par appel.
            let end = raw.len().min(pos + 1 + rng.below(5000) as usize);
            pos += z.compress(&raw[pos..end], &mut packed, Duration::ZERO);
        }
        while !z.finish(&mut packed, Duration::ZERO) {}
        assert!(packed.len() < raw.len() / 2, "niveau {level} : {} -> {}", raw.len(), packed.len());

        let (mut unpacked, mut rd, mut chunk) = (Vec::new(), ZstdReader::new(&packed[..]), [0u8; 4096]);
        loop {
            match rd.read_some(&mut chunk).unwrap() {
                0 => break,
                n => unpacked.extend_from_slice(&chunk[..n]),
            }
        }
        assert!(unpacked == raw, "niveau {level} : frame ≠ fichier brut");

        let mut back = OxidArt::new();
        back.set_now(art.now);
        let stats = back
            .load_file(Dribble { data: &packed, rng: Rng(level as u64 | 1), max: 97 })
            .expect("reload compressé");
        assert_eq!(stats.keys as usize, expect.len(), "niveau {level}");
        assert_eq!(expected(&back), expect, "niveau {level}");

        // Tronqué, ou suivi d'octets : refusé.
        assert!(OxidArt::new().load_file(&packed[..packed.len() - 3]).is_err());
        let mut extra = packed.clone();
        extra.push(0);
        assert!(OxidArt::new().load_file(&extra[..]).is_err());
    }
}

/// Save sans COW : des clés écrasées avant le passage du parcours ont leur valeur T0
/// écrite dans les correctifs au vidage de leur nœud (aucune image, aucune valeur
/// retenue) ; une grande chaîne est clonée et écrite à la fin ; le dump relu est T0.
#[test]
fn overwritten_before_walk_go_to_patches() {
    let mut art = OxidArt::new();
    for i in 0..2000 {
        art.set(sb(&format!("k:{i:04}")), Value::from_str("v"));
    }
    let big = "x".repeat(crate::save::COW_INLINE_MAX + 1);
    art.set(sb("k:big"), Value::String(sb(&big)));
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    let block = vec![0u8; OxidArt::save_big_block_len()].into_boxed_slice();
    // SAFETY: gardé jusqu'à la fin de la save (`finish_save` l'oublie).
    unsafe { art.save_big_lend(core::ptr::NonNull::new(block.as_ptr().cast_mut()).unwrap()) };
    for i in 0..2000 {
        art.set(sb(&format!("k:{i:04}")), Value::from_str("w"));
    }
    art.set(sb("k:big"), Value::from_str("petit"));
    let st = art.save.stats;
    assert!(st.leaves >= 2000, "clés T0 dans les correctifs : {}", st.leaves);
    assert_eq!(st.heavy, 1, "grande chaîne gardée dans la pile des grosses valeurs");
    assert_eq!(art.save_big_pending(), 1);
    assert_eq!(art.save_big_held(), big.len() as u64);
    assert!(st.captures > 0 && st.captures < 2000, "un vidage par nœud : {}", st.captures);
    while !art.save_step(&mut cur, &mut out, 64) {}
    drop(cur);
    art.finish_save();
    assert_eq!(decoded(&out), expect, "vue T0 intacte");
    assert_eq!(art.get(b"k:0007"), Some(Value::from_str("w")));
    let (back, stats) = reload(&out, 1);
    assert_eq!(stats.keys as usize, expect.len());
    assert_eq!(expected(&back), expect, "rechargé = T0");
}

/// Sans bloc prêté, une grande chaîne écrasée pendant la save est recopiée dans les
/// correctifs comme une petite.
#[test]
fn big_value_without_block_borrows_one_from_the_heap() {
    let mut art = OxidArt::new();
    let big = "y".repeat(crate::save::COW_INLINE_MAX * 3);
    art.set(sb("big"), Value::String(sb(&big)));
    art.set(sb("small"), Value::from_str("s"));
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    art.set(sb("big"), Value::from_str("neuf"));
    let st = &art.save.stats;
    assert_eq!((st.heavy, st.big_inline, st.big_stolen), (1, 0, 1));
    assert_eq!((art.save_big_pending(), art.save_big_stolen()), (1, 1));
    assert!(art.save_cow_len() < big.len(), "valeur gardée, pas recopiée");
    while !art.save_step(&mut cur, &mut out, 64) {}
    assert_eq!(art.save_big_stolen(), 0, "bloc emprunté rendu une fois vide");
    drop(cur);
    art.finish_save();
    assert_eq!(decoded(&out), expect);
}

/// Bloc emprunté au tas remplacé par un bloc prêté (contenu recopié) : rien ne se perd.
#[test]
fn heap_block_replaced_by_a_lent_block() {
    let mut art = OxidArt::new();
    for i in 0..3 {
        art.set(sb(&format!("big{i}")), Value::String(sb(&format!("{i}").repeat(crate::save::COW_INLINE_MAX * 2))));
    }
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    for i in 0..3 {
        art.set(sb(&format!("big{i}")), Value::from_str("neuf"));
    }
    assert_eq!((art.save_big_pending(), art.save_big_stolen()), (3, 1));
    let block = vec![0u8; OxidArt::save_big_block_len()].into_boxed_slice();
    let ptr = core::ptr::NonNull::new(block.as_ptr().cast_mut()).unwrap();
    // SAFETY: gardé jusqu'à la fin de la save.
    assert!(unsafe { art.save_big_replace_stolen(ptr) });
    assert_eq!((art.save_big_pending(), art.save_big_stolen()), (3, 0));
    // SAFETY: idem.
    assert!(!unsafe { art.save_big_replace_stolen(ptr) }, "plus rien à remplacer");
    while !art.save_step(&mut cur, &mut out, 64) {}
    drop(cur);
    art.finish_save();
    drop(block);
    assert_eq!(decoded(&out), expect);
}

/// Entrée plus grande qu'un bloc (clé énorme) : la valeur est recopiée en ligne.
#[test]
fn entry_larger_than_a_block_is_copied_into_patches() {
    let mut art = OxidArt::new();
    let key = "k".repeat(OxidArt::save_big_block_len());
    let big = "y".repeat(crate::save::COW_INLINE_MAX * 3);
    art.set(sb(&key), Value::String(sb(&big)));
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    art.set(sb(&key), Value::from_str("neuf"));
    assert_eq!((art.save.stats.heavy, art.save.stats.big_inline), (0, 1));
    assert_eq!(art.save_big_pending(), 0);
    assert!(art.save_cow_len() > big.len());
    while !art.save_step(&mut cur, &mut out, 64) {}
    drop(cur);
    art.finish_save();
    assert_eq!(decoded(&out), expect);
}

/// Grosses valeurs dépilées par `save_cow_move` (comme le BGSAVE) en petits morceaux,
/// pendant que des correctifs ordinaires arrivent : le flux des correctifs est
/// réinjecté à la fin (`hold_tail`), le dump est T0.
#[test]
fn big_values_drained_by_cow_move_in_pieces() {
    let mut art = OxidArt::new();
    for i in 0..200 {
        art.set(sb(&format!("b:{i:03}")), Value::String(sb(&format!("{i}").repeat(10_000))));
        art.set(sb(&format!("s:{i:03}")), Value::from_str("v"));
    }
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    cur.hold_tail();
    let blocks: Vec<Box<[u8]>> = (0..2).map(|_| vec![0u8; OxidArt::save_big_block_len()].into_boxed_slice()).collect();
    for b in &blocks {
        // SAFETY: gardés jusqu'à la fin de la save.
        unsafe { art.save_big_lend(core::ptr::NonNull::new(b.as_ptr().cast_mut()).unwrap()) };
    }
    let mut cow = Vec::new();
    let mut piece = [0u8; 4096];
    let mut i = 0;
    loop {
        if i < 200 {
            art.set(sb(&format!("b:{i:03}")), Value::from_str("w"));
            art.set(sb(&format!("s:{i:03}")), Value::from_str("w"));
            i += 1;
        }
        let n = art.save_cow_move(&mut piece);
        cow.extend_from_slice(&piece[..n]);
        if n == 0 && i == 200 && art.save_big_pending() == 0 {
            break;
        }
    }
    assert_eq!(art.save.stats.big_inline, 0);
    assert_eq!(art.save_big_held(), 0);
    let mut main = Vec::new();
    while !art.save_step(&mut cur, &mut main, 64) {
        if cur.at_tail() {
            // section principale finie : les correctifs déjà sortis vont derrière
            main.extend_from_slice(&cow);
            cow.clear();
            cur.release_tail();
        }
    }
    drop(cur);
    art.finish_save();
    out.extend_from_slice(&main);
    assert_eq!(decoded(&out), expect, "vue T0");
    drop(blocks);
}

/// Éviction `maxmemory` et évicteur TTL pendant une save : seuls les nœuds déjà réglés par
/// le parcours sont touchés (aucun vidage, donc aucune mémoire en plus), le dump reste la vue
/// T0. Seules les valeurs que la save ne tient pas sont évincées : grandes chaînes et
/// conteneurs restent jusqu'à la fin de la save.
#[test]
fn eviction_during_save_keeps_t0_and_spares_held_values() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for i in 0..3000 {
        art.set(sb(&format!("k:{i:04}")), Value::from_str("v"));
    }
    for i in 0..100 {
        art.set_ttl(sb(&format!("a:{i:03}")), core::time::Duration::from_secs(5), Value::from_str("ttl"));
    }
    let fields: Vec<_> = (0..300).map(|i| (sb(&format!("f{i}")), sb("x"))).collect();
    art.cmd_hset(b"k:hash", &fields, None).unwrap();
    let big = "x".repeat(crate::save::COW_INLINE_MAX + 1);
    art.set(sb("k:big"), Value::String(sb(&big)));
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    art.set_now(10_000);
    assert_eq!(art.evict_expired(), 0, "nœuds intacts sautés");
    let (mut evicted, mut expired) = (0, 0);
    let mut keys = Vec::new();
    while art.save_step(&mut cur, &mut out, 4) == false {
        let st = art.evict_for_memory(false, false, crate::Heat::None, 32, 64, &mut |k: &[u8]| keys.push(k.to_vec()));
        evicted += st.evicted;
        expired += art.evict_expired();
    }
    // les seuls vidages : un parent encore sur le chemin du parcours dont un enfant évincé
    // se vide (`normalize`), une fois par nœud au plus
    let captures = art.save.stats.captures as usize;
    assert!(captures * 10 < evicted, "{captures} vidages pour {evicted} clés évincées");
    drop(cur);
    art.finish_save();
    assert!(evicted > 1000, "éviction pendant la save : {evicted}");
    assert!(expired > 0, "clés expirées retirées derrière le parcours : {expired}");
    assert!(!keys.iter().any(|k| k == b"k:hash" || k == b"k:big"), "valeurs tenues par la save épargnées");
    assert!(art.get(b"k:big").is_some());
    assert_eq!(decoded(&out), expect, "vue T0 intacte");
    let (back, _) = reload(&out, 1_000);
    assert_eq!(expected(&back), expect, "rechargé = T0");
    art.check();
}

/// Sortie bornée par tranche (`save_step_limited`) : une tranche ne dépasse jamais la
/// limite de plus d'un morceau ou d'un enregistrement, une grande chaîne part par morceaux
/// (écrasée pendant sa copie : la copie garde la vue T0), le dump relu est la vue T0.
#[test]
fn limited_slices_split_big_strings() {
    const LIMIT: usize = 4096;
    let mut art = OxidArt::new();
    for i in 0..500 {
        art.set(sb(&format!("k:{i:03}")), Value::from_str("petite"));
    }
    let big: String = (0..(1 << 20)).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    art.set(sb("k:big"), Value::String(sb(&big)));
    art.set(sb("k:bif"), Value::String(sb(&big[..200_000])));
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    let mut slices = 0;
    loop {
        let mut piece = Vec::new();
        let done = art.save_step_limited(&mut cur, &mut piece, 512, LIMIT);
        // au plus la limite, plus un morceau de grande chaîne ou un enregistrement
        assert!(piece.len() <= LIMIT + 64 * 1024 + 256, "tranche de {} octets", piece.len());
        out.extend_from_slice(&piece);
        slices += 1;
        if slices == 3 {
            art.set(sb("k:big"), Value::from_str("écrasée pendant la copie"));
        }
        if done {
            break;
        }
    }
    drop(cur);
    art.finish_save();
    assert!(slices > (1 << 20) / (64 * 1024), "copie par morceaux : {slices} tranches");
    assert_eq!(decoded(&out), expect, "vue T0");
    let (back, _) = reload(&out, 1);
    assert_eq!(expected(&back), expect);
}

// ─── Condensé du contenu (DURABILITY_DESIGN.md §6.4, test 3) ─────────────────

/// Le condensé calculé par le DFS de la save (tranches minimales, mutations
/// entre chaque tranche) est celui de l'état au T0, calculé par le parcours
/// de l'arbre : deux codes différents, même valeur.
#[test]
fn save_digest_is_the_t0_state_under_mutations() {
    let mut rng = Rng(0xD16E_57AA_0001_0001);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for round in 0..40 {
        for _ in 0..400 {
            random_op(&mut art, &mut rng);
        }
        let want = art.content_digest(art.now);
        let t0_state = expected(&art);
        let mut ops = Rng(rng.next() | 1);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, 1 + ops.below(4) as u32) {
            for _ in 0..ops.below(6) {
                random_op(&mut art, &mut ops);
            }
        }
        let got = cur.digest();
        drop(cur);
        art.finish_save();
        assert_eq!(decoded(&out), t0_state, "contenu, round {round}");
        assert_eq!(got, want, "round {round}");
    }
}

/// Reload d'un fichier v2 : condensé vérifié, y compris quand des clés ont
/// expiré entre la save et le reload (leurs termes viennent du décodage).
#[test]
fn reload_checks_digest_even_with_expired_keys() {
    let mut rng = Rng(0xD16E_57AA_0002_0001);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for _ in 0..3_000 {
        random_op(&mut art, &mut rng);
    }
    // Conteneurs valart (> 8 entrées), dont un qui expire.
    let fields: Vec<_> = (0..50).map(|i| (sb(&format!("f{i}")), sb(&format!("v{i}")))).collect();
    let members: Vec<_> = (0..50).map(|i| sb(&format!("m{i}"))).collect();
    art.cmd_hset(b"gros-hash", &fields, None).unwrap();
    art.cmd_sadd(b"gros-set", &members, Some(art.now + 1)).unwrap();
    let file = file_of(&mut art);
    for later in [0, 2, 10] {
        let mut back = OxidArt::new();
        back.set_now(art.now + later);
        let stats = back.load_file(&file[..]).expect("reload");
        assert!(stats.digest_checked);
        assert_eq!(stats.expired > 0, later > 0, "plus tard de {later} s");
    }
}

/// Une valeur altérée dans un dump dont le crc est recalculé : le flux reste
/// lisible, le crc ne voit rien, le condensé refuse.
#[test]
fn reload_refuses_altered_content_with_valid_crc() {
    use crate::save::format;
    let mut art = OxidArt::new();
    for i in 0..2_000 {
        art.set(sb(&format!("k{i}")), Value::String(sb(&format!("valeur-{i}"))));
    }
    let (mut body, digest) = dump_digest_of(&mut art);
    let at = body.windows(10).position(|w| w == b"valeur-100").unwrap() + 7;
    body[at] ^= 0x01;
    let mut file = body.clone();
    file.extend_from_slice(&format::footer(crc32fast::hash(&body), digest));
    match OxidArt::new().load_file(&file[..]) {
        Err(crate::LoadError::Dump(e)) => assert!(e.0.starts_with("condensé"), "{}", e.0),
        other => panic!("{other:?}"),
    }
}

/// Un dump v1 (sans position du journal ni condensé) reste lisible.
#[test]
fn reload_reads_version_1() {
    use crate::save::format;
    let mut rng = Rng(0xD16E_57AA_0003_0001);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for _ in 0..2_000 {
        random_op(&mut art, &mut rng);
    }
    // Les ZSet sont dans leur enregistrement depuis la v3, les List depuis la v4 (avant :
    // dans la section du début) : sans eux, le corps est le même d'une version à l'autre.
    for i in 0..20 {
        art.del(format!("z{i}").as_bytes());
    }
    for i in 0..10 {
        art.del(format!("l{i}").as_bytes());
    }
    for i in 0..3 {
        art.del(format!("bigz{i}").as_bytes());
    }
    // Hash et Set en morceaux depuis la v6, bitsets depuis la v8 (avant : nombre puis
    // entrées)
    let containers: Vec<_> = art
        .getn(SharedByte::from_str(""))
        .into_iter()
        .filter(|(_, v)| matches!(v, Value::Hash(_) | Value::Set(_) | Value::Bitset(_)))
        .map(|(k, _)| k)
        .collect();
    assert!(!containers.is_empty());
    for k in containers {
        art.del(&k);
    }
    let (v2, _) = dump_digest_of(&mut art);
    // En-tête v2 = v1 + 36 octets (seq, replid, offset) après la graine.
    const AFTER_SEED: usize = 4 + 1 + 1 + 8 + 8;
    let mut v1 = v2[..AFTER_SEED].to_vec();
    v1[4] = format::VERSION_1;
    // v5 : section de correctifs (vide ici) et son marqueur de fin, absents avant
    assert_eq!(v2[v2.len() - 2..], [format::T_END, format::T_END]);
    v1.extend_from_slice(&v2[AFTER_SEED + 36..v2.len() - 1]);
    let mut file = v1.clone();
    file.extend_from_slice(&crc32fast::hash(&v1).to_le_bytes());
    file.extend_from_slice(&format::FOOTER_MAGIC);
    let mut back = OxidArt::new();
    back.set_now(art.now);
    let stats = back.load_file(&file[..]).expect("reload v1");
    assert!(!stats.digest_checked);
    assert_eq!(expected(&back), expected(&art));
    assert_eq!(crate::check_footer(&file).unwrap(), &v1[..]);
}

/// La position du journal fait l'aller-retour par l'en-tête.
#[test]
fn journal_position_roundtrip() {
    let mut art = OxidArt::new();
    art.set(sb("a"), Value::String(sb("1")));
    let pos = crate::JournalPos { seq: 42, offset: 9_876_543, replid: [7; 20] };
    let mut out = Vec::new();
    let mut cur = art.save_start_at(&mut out, &pos);
    while !art.save_step(&mut cur, &mut out, 64) {}
    drop(cur);
    art.finish_save();
    assert_eq!(parse_dump(&out).unwrap().pos, pos);
    let mut back = OxidArt::new();
    assert_eq!(back.load_dump(&out).unwrap().pos, pos);
}

// ─── Écrasement sur place (MEMORY_ARCH.md §16.5) ─────────────────────────────

fn str_ptr(art: &mut OxidArt, k: &str) -> (*const u8, Vec<u8>) {
    match art.get(k.as_bytes()) {
        Some(Value::String(s)) => (s.as_ptr(), s.to_vec()),
        v => panic!("{k} : {v:?}"),
    }
}

fn hash_ptr(art: &mut OxidArt, k: &str, f: &str) -> (*const u8, Vec<u8>) {
    let v = art.cmd_hget(k.as_bytes(), f.as_bytes()).unwrap().unwrap();
    (v.as_ptr(), v.to_vec())
}

#[test]
fn overwrite_in_place_strings() {
    let mut art = OxidArt::new();
    // "user:" est la self-val du nœud "user:", "user:1" une feuille dessous.
    for k in ["user:", "user:1", "user:2"] {
        art.set(sb(k), Value::String(sb(&"a".repeat(100))));
    }
    for k in ["user:", "user:1"] {
        let (p, _) = str_ptr(&mut art, k);
        art.set(sb(k), Value::String(sb(&"b".repeat(100))));
        assert_eq!(str_ptr(&mut art, k), (p, b"b".repeat(100)), "{k} : même taille, en place");
        // Plus court, à moins de 2 classes de réemploi : en place, l'emplacement garde sa
        // taille (104 o, MEMORY_ARCH.md §10.8)…
        art.set(sb(k), Value::String(sb(&"c".repeat(90))));
        assert_eq!(str_ptr(&mut art, k), (p, b"c".repeat(90)), "{k} : plus court, en place");
        // … donc la valeur peut y regrandir jusqu'à sa capacité.
        art.set(sb(k), Value::String(sb(&"d".repeat(100))));
        assert_eq!(str_ptr(&mut art, k), (p, b"d".repeat(100)), "{k} : regrandit dans son emplacement");
        // 4 + 101 → 106 o : au-delà de l'emplacement, nouvel objet.
        art.set(sb(k), Value::String(sb(&"d".repeat(101))));
        let (p2, _) = str_ptr(&mut art, k);
        assert_ne!(p2, p, "{k} : un granule de plus");
        let p = p2;
        art.set(sb(k), Value::String(sb(&"d".repeat(101))));
        assert_eq!(str_ptr(&mut art, k).0, p);
        // Beaucoup plus court (plus de 2 classes) : nouvel objet, l'emplacement retourne
        // entier à sa classe au lieu d'être rétrogradé.
        art.set(sb(k), Value::String(sb(&"c".repeat(40))));
        let (q, v) = str_ptr(&mut art, k);
        assert!(q != p && v == b"c".repeat(40), "{k} : beaucoup plus court, nouvel objet");
        let p = q;
        art.set(sb(k), Value::String(sb(&"e".repeat(200))));
        let (q, v) = str_ptr(&mut art, k);
        assert!(q != p && v == b"e".repeat(200), "{k} : plus long, nouvel objet");
        // TTL posé : la feuille change de forme, valeur remplacée normalement.
        art.set_ttl(sb(k), Duration::from_secs(60), Value::String(sb(&"f".repeat(200))));
        assert_eq!(str_ptr(&mut art, k).1, b"f".repeat(200));
        assert!(matches!(art.get_ttl(sb(k)), crate::TtlResult::KeyWithTtl(_)), "{k} : TTL posé");
        // SET sans TTL après : TTL retiré, même si la valeur est écrasée sur place.
        art.set(sb(k), Value::String(sb(&"g".repeat(200))));
        assert_eq!(str_ptr(&mut art, k).1, b"g".repeat(200));
        assert!(matches!(art.get_ttl(sb(k)), crate::TtlResult::KeyWithoutTtl), "{k} : TTL retiré");
    }
    // Partagé (une copie vit ailleurs) : jamais écrasé.
    let held = art.get(b"user:2");
    art.set(sb("user:2"), Value::String(sb(&"z".repeat(100))));
    assert_eq!(held, Some(Value::String(sb(&"a".repeat(100)))));
    assert_eq!(str_ptr(&mut art, "user:2").1, b"z".repeat(100));
}

#[test]
fn overwrite_in_place_hashes() {
    let mut art = OxidArt::new();
    // "small" reste un petit bloc, "big" passe en valart (> SMALL_MAX champs).
    for (k, n) in [("small", 4), ("big", 40)] {
        let fields: Vec<_> = (0..n).map(|i| (sb(&format!("f{i}")), sb(&"a".repeat(100)))).collect();
        art.cmd_hset(k.as_bytes(), &fields, None).unwrap();
        drop(fields); // sinon chaque valeur stockée est partagée (rc == 2) : jamais écrasée
        let (p, _) = hash_ptr(&mut art, k, "f3");
        art.cmd_hset(k.as_bytes(), &[(sb("f3"), sb(&"b".repeat(100)))], None).unwrap();
        assert_eq!(hash_ptr(&mut art, k, "f3"), (p, b"b".repeat(100)), "{k}");
        art.cmd_hset(k.as_bytes(), &[(sb("f3"), sb(&"c".repeat(300)))], None).unwrap();
        let (q, v) = hash_ptr(&mut art, k, "f3");
        assert!(q != p && v == b"c".repeat(300), "{k} : plus long, nouvel objet");
    }
}

/// Écrasements de même taille pendant une save : le dump garde les anciennes valeurs.
#[test]
fn overwrite_during_save_keeps_t0() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for i in 0..300 {
        art.set(sb(&format!("key:{i}")), Value::String(sb(&format!("old-{i:04}-xxxxxxxx"))));
    }
    for (k, n) in [("small", 4), ("big", 40)] {
        let fields: Vec<_> = (0..n).map(|i| (sb(&format!("f{i}")), sb(&format!("old-{i:04}")))).collect();
        art.cmd_hset(k.as_bytes(), &fields, None).unwrap();
    }
    let expect = expected(&art);
    let mut round = 0;
    let got = save_all(&mut art, || 8, |a| {
        round += 1;
        for i in (round % 7..300).step_by(7) {
            a.set(sb(&format!("key:{i}")), Value::String(sb(&format!("new-{i:04}-{round:08}"))));
        }
        for (k, n) in [("small", 4), ("big", 40)] {
            let fields: Vec<_> = (0..n).map(|i| (sb(&format!("f{i}")), sb(&format!("n{round:03}{i:02}")))).collect();
            a.cmd_hset(k.as_bytes(), &fields, None).unwrap();
        }
    });
    assert_eq!(got, expect);
    assert!(round > 1, "mutations entre les tranches");
    // Après la save, plus rien ne retient les valeurs : écrasement sur place à nouveau.
    let (p, _) = str_ptr(&mut art, "key:1");
    art.set(sb("key:1"), Value::String(sb("new-0001-zzzzzzzz")));
    assert_eq!(str_ptr(&mut art, "key:1").0, p);
}

// ─── Énumérateurs du GC (MEMORY_ARCH.md §16.6) ───────────────────────────────

/// Les énumérateurs voient exactement les objets du pool que tient l'arbre : le
/// recensement égale les octets vivants ajoutés par l'arbre (sans pool : 0 et 0).
#[test]
fn gc_census_matches_tree_bytes() {
    let before = radixox_lib::pool::live_bytes();
    let mut art = OxidArt::new();
    for i in 0..200 {
        art.set(sb(&format!("s:{i}")), Value::String(sb(&"x".repeat(i * 7))));
    }
    art.set(sb("s:"), Value::String(sb("self-val"))); // self-val du nœud "s:"
    art.set(sb("big"), Value::String(sb(&"y".repeat(20_000)))); // externe
    for (k, n) in [("h:small", 3), ("h:big", 40)] {
        let fv: Vec<_> = (0..n).map(|i| (sb(&format!("f{i}")), sb(&format!("v{i}")))).collect();
        art.cmd_hset(k.as_bytes(), &fv, None).unwrap();
    }
    for (k, n) in [("set:small", 3), ("set:big", 30)] {
        let ms: Vec<_> = (0..n).map(|i| sb(&format!("m{i}"))).collect();
        art.cmd_sadd(k.as_bytes(), &ms, None).unwrap();
    }
    art.set(sb("l"), Value::List((0..10).map(|i| sb(&format!("e{i}"))).collect::<VecDeque<_>>()));
    assert!(art.gc_audit_unique().is_empty());
    let census = art.gc_census();
    let total = radixox_lib::pool::verify_census(&census).unwrap();
    assert_eq!(total, radixox_lib::pool::live_bytes() - before);
    if cfg!(not(any(radixox_nopool, radixox_sysalloc))) {
        // 201 chaînes + 2 × 40 champs et valeurs du Hash valart + 33 membres + 10 éléments,
        // plus les pages des nœuds, le bloc compact du petit Hash (sans objet par champ), le
        // petit bloc Set et les débordements valart (§17) ; l'égalité stricte porte sur les
        // octets (ci-dessus)
        let mut pages = 0;
        art.map.for_each_occupied(|_, n| pages += (n.page_block() > 0) as usize);
        assert!(census.len() > 201 + 80 + 33 + 10 + pages + 2, "{}", census.len());
    }
    drop(art);
    assert_eq!(radixox_lib::pool::live_bytes(), before);
}

/// Passe de GC forcée hors save : avec le pool, chaque valeur change d'adresse et garde
/// ses octets, y compris celles tenues ailleurs (rc > 1, MEMORY_ARCH.md §8.4) : l'arbre
/// prend une copie à rc == 1, les autres détenteurs gardent l'ancien objet, rendu au
/// dernier `drop`.
#[test]
fn gc_full_pass_moves_values_and_copies_shared() {
    let mut art = OxidArt::new();
    for i in 0..300 {
        art.set(sb(&format!("k:{i}")), Value::String(sb(&format!("valeur-{i}-{}", "z".repeat(i % 50)))));
    }
    // 40 champs : au-delà du bloc compact (32), en valart (un objet par champ et valeur)
    let fv: Vec<_> = (0..40).map(|i| (sb(&format!("f{i}")), sb(&format!("v{i}")))).collect();
    art.cmd_hset(b"h", &fv, None).unwrap();
    drop(fv);
    let before: Vec<_> = (0..300).map(|i| str_ptr(&mut art, &format!("k:{i}"))).collect();
    let (hp, _) = hash_ptr(&mut art, "h", "f7");
    let held = art.get(b"k:5"); // rc == 2 pendant la passe
    // rc == 201 : compte dans la table de débordement (MEMORY_ARCH.md §10.2 ter).
    let held_many: Vec<_> = (0..200).map(|_| art.get(b"k:9")).collect();
    let stats0 = radixox_lib::pool::gc_stats().unwrap_or_default();
    art.gc_full_pass();
    let stats1 = radixox_lib::pool::gc_stats().unwrap_or_default();
    for (i, (p, v)) in before.iter().enumerate() {
        let (q, w) = str_ptr(&mut art, &format!("k:{i}"));
        assert_eq!(&w, v, "k:{i} : octets");
        if cfg!(not(any(radixox_nopool, radixox_sysalloc))) {
            assert_ne!(q, *p, "k:{i} : déplacée, partagée ou non");
        }
    }
    assert_eq!(hash_ptr(&mut art, "h", "f7").1, b"v7");
    let Some(Value::String(old5)) = &held else { panic!() };
    let Some(Value::String(old9)) = &held_many[0] else { panic!() };
    // Les détenteurs gardent l'ancien objet, à son ancienne adresse, octets intacts.
    assert_eq!((old5.as_ptr(), old5.to_vec()), before[5]);
    assert_eq!((old9.as_ptr(), old9.to_vec()), before[9]);
    if cfg!(not(any(radixox_nopool, radixox_sysalloc))) {
        // L'arbre ne partage plus : rc 2 → 1 pour l'ancien k:5, 201 → 200 pour k:9.
        assert_eq!(old5.rc(), 1);
        assert_eq!(old9.rc(), 200);
        assert!(art.gc_audit_unique().is_empty(), "les copies de l'arbre sont à rc == 1");
        assert_ne!(hash_ptr(&mut art, "h", "f7").0, hp, "valart aussi");
        assert!(stats1.evacuated_objects - stats0.evacuated_objects >= 300 + 80);
        assert_eq!(stats1.copied_shared - stats0.copied_shared, 2);
        assert_eq!(stats1.pinned, stats0.pinned);
        assert_eq!(radixox_lib::pool::gc_stats().unwrap().marked_blocks, 0);
    }
    let live = radixox_lib::pool::live_bytes();
    drop(held);
    drop(held_many);
    if cfg!(not(any(radixox_nopool, radixox_sysalloc))) {
        assert!(radixox_lib::pool::live_bytes() < live, "anciens objets rendus au dernier drop");
    }
    assert_eq!(radixox_lib::shared_byte::rc_overflow_stats().0, 0);
    assert!(radixox_lib::pool::verify_census(&art.gc_census()).is_ok());
    for (i, (_, v)) in before.iter().enumerate() {
        assert_eq!(&str_ptr(&mut art, &format!("k:{i}")).1, v, "k:{i} après les drop");
    }
}

/// Pendant une save, une valeur tenue ailleurs reste épinglée : les images tiennent des
/// clones de tout ce qu'elles capturent, recopier doublerait la mémoire des blocs marqués.
#[test]
fn gc_full_pass_pins_shared_during_save() {
    let mut art = OxidArt::new();
    for i in 0..300 {
        art.set(sb(&format!("k:{i}")), Value::String(sb(&format!("valeur-{i}"))));
    }
    let before: Vec<_> = (0..300).map(|i| str_ptr(&mut art, &format!("k:{i}"))).collect();
    let held = art.get(b"k:5");
    art.begin_save();
    let stats0 = radixox_lib::pool::gc_stats().unwrap_or_default();
    art.gc_full_pass();
    let stats1 = radixox_lib::pool::gc_stats().unwrap_or_default();
    for (i, (p, v)) in before.iter().enumerate() {
        let (q, w) = str_ptr(&mut art, &format!("k:{i}"));
        assert_eq!(&w, v, "k:{i} : octets");
        if cfg!(not(any(radixox_nopool, radixox_sysalloc))) {
            assert_eq!(q == *p, i == 5, "k:{i} : déplacée sauf l'épinglée");
        }
    }
    if cfg!(not(any(radixox_nopool, radixox_sysalloc))) {
        assert!(stats1.pinned > stats0.pinned);
        assert_eq!(stats1.copied_shared, stats0.copied_shared);
    }
    art.finish_save();
    drop(held);
    assert!(radixox_lib::pool::verify_census(&art.gc_census()).is_ok());
}

/// Chemins sur le tas (`CompactPath` > 7 octets, MEMORY_ARCH.md §17) : la passe forcée les
/// déplace aussi, l'arbre reste exact et le recensement les compte.
#[test]
fn gc_full_pass_moves_heap_paths() {
    let mut art = OxidArt::new();
    let keys: Vec<String> =
        (0..2_000).map(|i| format!("{:x}-suffixe-assez-long-{i}", i * 7919)).collect();
    for k in &keys {
        art.set(sb(k), Value::String(sb("v")));
    }
    // préfixes communs longs : nœuds intermédiaires à préfixe sur le tas
    for i in 0..500 {
        art.set(sb(&format!("namespace-commun-tres-long:{i}:fin")), Value::String(sb("w")));
    }
    // conteneurs : petits blocs Hash / Set et débordements valart (objets de structure, §17.4)
    for (k, n) in [("hs", 3), ("hb", 60)] {
        let fv: Vec<_> = (0..n).map(|i| (sb(&format!("champ-{i}")), sb(&format!("valeur-{i}")))).collect();
        art.cmd_hset(k.as_bytes(), &fv, None).unwrap();
    }
    for (k, n) in [("ss", 3), ("sb", 60)] {
        let ms: Vec<_> = (0..n).map(|i| sb(&format!("membre-{i}"))).collect();
        art.cmd_sadd(k.as_bytes(), &ms, None).unwrap();
    }
    let census0 = art.gc_census();
    let s0 = radixox_lib::pool::gc_stats().unwrap_or_default();
    art.gc_full_pass();
    let s1 = radixox_lib::pool::gc_stats().unwrap_or_default();
    for k in &keys {
        assert_eq!(art.get(k.as_bytes()), Some(Value::String(sb("v"))), "{k}");
    }
    for i in 0..500 {
        assert_eq!(art.get(format!("namespace-commun-tres-long:{i}:fin").as_bytes()), Some(Value::String(sb("w"))));
    }
    assert_eq!(art.cmd_hlen(b"hb").unwrap(), 60);
    assert_eq!(art.cmd_hget(b"hb", b"champ-42").unwrap().unwrap().as_slice(), b"valeur-42");
    assert_eq!(art.cmd_hget(b"hs", b"champ-2").unwrap().unwrap().as_slice(), b"valeur-2");
    assert_eq!(art.cmd_scard(b"sb").unwrap(), 60);
    assert_eq!(art.cmd_scard(b"ss").unwrap(), 3);
    assert!(radixox_lib::pool::verify_census(&art.gc_census()).is_ok());
    if radixox_lib::pool::ENABLED {
        // chaque emplacement recensé a changé (tout était évacuable), et les chemins comptent
        let census1 = art.gc_census();
        assert_eq!(census0.len(), census1.len());
        assert!(census0.iter().zip(&census1).all(|(a, b)| a.0 != b.0), "tout a bougé");
        let path_bytes: usize = keys.iter().map(|k| (2 + k.len() + 1) & !1).sum::<usize>() / 2;
        assert!((s1.evacuated_bytes - s0.evacuated_bytes) as usize >= path_bytes);
    }
}

// ─── Compactage de la slab des nœuds (MEMORY_ARCH.md §17.2) ──────────────────

/// 200K clés (dont des TTL), 3/4 supprimées au hasard, compactage par petites tranches :
/// l'arbre reste exact (parents, radix, tags TTL : `check`), la fin de la slab est rendue.
#[test]
fn compaction_moves_nodes_and_releases_tail() {
    let mut rng = Rng(0xC0FFEE);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    let keys: Vec<String> = (0..200_000).map(|_| format!("{:016x}{:08x}", rng.next(), rng.next() as u32)).collect();
    for (i, k) in keys.iter().enumerate() {
        let v = Value::String(sb(&format!("v{i}")));
        if i % 7 == 0 {
            art.set_ttl(sb(k), Duration::from_secs(3600), v);
        } else {
            art.set(sb(k), v);
        }
    }
    let kept: Vec<usize> = (0..keys.len()).filter(|&i| rng.below(4) == 0).collect();
    let keep: std::collections::HashSet<usize> = kept.iter().copied().collect();
    for (i, k) in keys.iter().enumerate() {
        if !keep.contains(&i) {
            art.del(k.as_bytes());
        }
    }
    art.check();
    let holes = art.slab_holes_bytes();
    assert!(holes > 3 << 20, "beaucoup de trous : {holes}");
    let mut c = art.compact_want(false).expect("déclenchement");
    let mut slices = 0;
    let report = loop {
        slices += 1;
        if let Some(r) = art.compact_step(&mut c, 512) {
            break r;
        }
    };
    assert!(slices > 10, "par tranches ({slices})");
    assert!(report.moved > 0 && report.released_bytes >= 2 << 20, "{report:?}");
    art.check();
    // Vidé jusqu'à `arrondi(occupés + 2 Mio de libre gardé, page)` : le reste des trous est
    // ce libre, que les prochaines insertions comblent sans faute de page.
    let page = (2u32 << 20) / 128;
    let last = art.map.last_occupied().unwrap();
    assert!(last < (art.map.len() + page).next_multiple_of(page), "fin vidée : dernier {last}");
    assert!(art.slab_holes_bytes() < holes, "trous rebouchés");
    for &i in &kept {
        assert_eq!(art.get(keys[i].as_bytes()), Some(Value::String(sb(&format!("v{i}")))), "{}", keys[i]);
        if i % 7 == 0 {
            assert!(matches!(art.get_ttl(sb(&keys[i])), crate::TtlResult::KeyWithTtl(_)));
        }
    }
    // L'arbre compacté accepte les écritures (les slots rendus refont des fautes de page).
    for k in keys.iter().take(1000) {
        art.set(sb(k), Value::String(sb("w")));
    }
    art.check();
    // Sous le seuil : rien ne se déclenche ; `force` compacte tout.
    assert!(art.compact_want(false).is_none());
}

/// Chaînes profondes créées en dernier, donc en fin de slab : nœuds et parents voisins,
/// déplacés en même temps par le pipeline (MEMORY_ARCH.md §17.2), dans tous les ordres de
/// validation. Tranches minuscules : le pipeline se vide et repart sans cesse.
#[test]
fn compaction_pipeline_moves_parents_and_children_together() {
    let mut art = OxidArt::new();
    // d'abord du remplissage, ensuite supprimé : les trous sont en bas
    let filler: Vec<String> = (0..60_000).map(|i| format!("f{i:05}x")).collect();
    for k in &filler {
        art.set(sb(k), Value::String(sb("f")));
    }
    // puis des chaînes : chaque clé prolonge la précédente d'un caractère
    let mut chain = Vec::new();
    for root in 0..40 {
        let mut k = format!("chain{root}:");
        for d in 0..60 {
            k.push((b'a' + (d % 26) as u8) as char);
            art.set(sb(&k), Value::String(sb(&format!("{root}-{d}"))));
            chain.push((k.clone(), format!("{root}-{d}")));
        }
    }
    for k in &filler {
        art.del(k.as_bytes());
    }
    let mut c = art.compact_want(true).expect("trous");
    let mut slices = 0;
    while art.compact_step(&mut c, 7).is_none() {
        slices += 1;
    }
    assert!(slices > 100 && c.moved > 1000, "{slices} tranches, {} déplacés", c.moved);
    art.check();
    for (k, v) in &chain {
        assert_eq!(art.get(k.as_bytes()), Some(Value::String(sb(v))), "{k}");
    }
    assert_eq!(art.map.last_occupied().unwrap() + 1, art.map.len(), "slab dense");
}

/// Un dump v2 garde ses ZSet dans la section du début, l'enregistrement de la clé ne
/// porte que l'idx : toujours lisible (et rechargé en grande forme au-delà de 128).
#[test]
fn reload_reads_version_2_zset_section() {
    use crate::save::format;
    use radixox_lib::varint::{put_bytes, put_varint};
    let mut out = format::MAGIC.to_vec();
    out.push(format::VERSION_2);
    out.push(format::TTL_UNIT_SECONDS);
    out.extend_from_slice(&1_000u64.to_le_bytes()); // t0
    out.extend_from_slice(&0u64.to_le_bytes()); // graine
    out.extend_from_slice(&[0; 8 + 20 + 8]); // position du journal
    // section ZSet : deux ZSet, idx 7 (3 membres) et 9 (300 membres)
    put_varint(&mut out, 2);
    put_varint(&mut out, 7);
    put_varint(&mut out, 3);
    for (s, m) in [(2.0f64, "b"), (1.0, "a"), (2.0, "a2")] {
        out.extend_from_slice(&s.to_le_bytes());
        put_bytes(&mut out, m.as_bytes());
    }
    put_varint(&mut out, 9);
    put_varint(&mut out, 300);
    for i in 0..300 {
        out.extend_from_slice(&((i % 10) as f64).to_le_bytes());
        put_bytes(&mut out, format!("m{i:03}").as_bytes());
    }
    put_varint(&mut out, 0); // section List
    for (key, idx) in [("k", 7u64), ("l", 9)] {
        out.push(format::T_ZSET);
        put_varint(&mut out, 0);
        put_varint(&mut out, 1);
        out.extend_from_slice(key.as_bytes());
        put_varint(&mut out, idx);
    }
    out.push(format::T_END);
    let mut back = OxidArt::new();
    back.set_now(1_000);
    back.load_dump(&out).expect("reload v2");
    let names = |r: Vec<SharedByte>| r.iter().map(|b| String::from_utf8(b.to_vec()).unwrap()).collect::<Vec<_>>();
    assert_eq!(names(back.cmd_zrange(b"k", 0, -1, false).unwrap()), ["a", "a2", "b"]);
    assert_eq!(back.cmd_zcard(b"l").unwrap(), 300);
    assert_eq!(names(back.cmd_zrange(b"l", 0, 2, false).unwrap()), ["m000", "m010", "m020"]);
    // et la v3 qu'on réécrit se relit pareil
    let (v3, _) = dump_digest_of(&mut back);
    let (again, _) = reload(&v3, 1_000);
    assert_eq!(expected(&again), expected(&back));
}

/// AMAC, GC et save ne se gênent pas : entre deux tranches de la save, des fenêtres AMAC
/// (indices de clés et chaînes ZSet de la phase 1 bis) mutent les ZSet et des passes
/// complètes du GC déplacent leurs membres et leurs petits blocs. Le dump reste la vue T0,
/// et les réponses avec indice sont celles d'un arbre témoin sans indice ni save.
#[test]
fn amac_and_gc_during_save_keep_t0() {
    use crate::ZProbe;
    let mut rng = Rng(0x5EED_A3AC_0000_0001);
    let mut art = OxidArt::new();
    let mut plain = OxidArt::new();
    art.set_now(1_000);
    plain.set_now(1_000);
    let zkey = |rng: &mut Rng| format!("bigz{}", rng.below(4));
    let zmember = |rng: &mut Rng| format!("member:{}", rng.below(600));
    // une commande ZSet : (op, clé, membre, score)
    type Op = (u8, String, String, f64);
    let apply = |a: &mut OxidArt, (op, k, m, s): &Op| -> String {
        match op {
            0 | 1 => format!("{:?}", a.cmd_zadd(sb(k), &[(*s, sb(m))], None)),
            2 => format!("{:?}", a.cmd_zrem(k.as_bytes(), &[sb(m)])),
            3 => format!("{:?}", a.cmd_zincrby(sb(k), 1.0, sb(m))),
            4 => format!("{:?}", a.cmd_zscore(k.as_bytes(), sb(m))),
            _ => format!("{:?}", a.del(k.as_bytes())),
        }
    };
    let draw = |rng: &mut Rng| -> Op {
        let op = match rng.below(40) {
            0 => 5,
            n => (n % 5) as u8,
        };
        (op, zkey(rng), zmember(rng), rng.below(50) as f64 - 25.0)
    };
    for round in 0..12 {
        for _ in 0..3000 {
            let op = draw(&mut rng);
            assert_eq!(apply(&mut art, &op), apply(&mut plain, &op));
        }
        let expect = expected(&art);
        let mut wrng = Rng(rng.next() | 1);
        let got = save_all(&mut art, || 2, |a| {
            // une fenêtre AMAC de 1 à 32 commandes ZSet
            let ops: Vec<Op> = (0..1 + wrng.below(32)).map(|_| draw(&mut wrng)).collect();
            let keys: Vec<&[u8]> = ops.iter().map(|o| o.1.as_bytes()).collect();
            let mut hints = vec![crate::Hint::NONE; ops.len()];
            a.amac_descend(&keys, 8, &mut hints);
            let zp = |o: &Op| match o.0 {
                0 | 1 => ZProbe::Add(o.3),
                2 | 3 => ZProbe::Tree,
                _ => ZProbe::Index,
            };
            let items: Vec<_> = ops.iter().zip(&hints).map(|(o, h)| (*h, o.2.as_bytes(), zp(o))).collect();
            a.amac_fields(&items, 8);
            a.begin_window();
            let got: Vec<String> = ops.iter().zip(&hints).map(|(o, h)| a.with_hint(o.1.as_bytes(), *h, |a| apply(a, o))).collect();
            a.end_window();
            let want: Vec<String> = ops.iter().map(|o| apply(&mut plain, o)).collect();
            assert_eq!(got, want, "round {round}");
            if wrng.below(6) == 0 {
                a.gc_full_pass();
            }
            a.zset_free_step(32);
        });
        assert_eq!(got, expect, "round {round}");
        assert_eq!(expected(&art), expected(&plain), "round {round}");
        radixox_lib::handle::verify().unwrap();
    }
}

/// Grand ZSet relu au fil de la lecture (poignées créées en route, `zset_large`) : un dump
/// tronqué au milieu de l'enregistrement échoue sans laisser de poignée perdue, et le dump
/// entier se relit pareil.
#[test]
fn reload_large_zset_streamed_frees_handles_on_error() {
    let mut art = OxidArt::new();
    let pairs: Vec<(f64, SharedByte)> = (0..400).map(|i| ((i % 37) as f64, sb(&format!("member-{i:05}")))).collect();
    art.cmd_zadd(sb("big"), &pairs, None).unwrap();
    let buf = dump_of(&mut art);
    let live = radixox_lib::handle::stats().0;
    let (back, _) = reload(&buf, art.now);
    assert_eq!(expected(&back), expected(&art));
    assert_eq!(radixox_lib::handle::stats().0, live + 400);
    drop(back);
    assert_eq!(radixox_lib::handle::stats().0, live, "poignées rendues avec l'arbre");
    // coupures dans l'enregistrement du ZSet (après l'en-tête, avant la fin)
    for cut in (60..buf.len() - 20).step_by(97) {
        let mut b = OxidArt::new();
        assert!(b.load_dump(&buf[..cut]).is_err(), "coupure {cut}");
        drop(b);
        assert_eq!(radixox_lib::handle::stats().0, live, "poignées perdues, coupure {cut}");
    }
}

/// Fusions et découpes de nœuds pendant la save, devant le parcours : un nœud absorbé
/// par son parent (dernier frère supprimé) est vidé alors que son ancien parent est déjà
/// libéré ; une découpe déplace des feuilles intactes. Le dump reste T0 et se recharge.
#[test]
fn merges_and_splits_ahead_of_walk_keep_t0() {
    let mut art = OxidArt::new();
    for p in ["pre:aa", "pre:ab", "pre:b", "zz:aa", "zz:ab"] {
        for i in 0..3 {
            art.set(sb(&format!("{p}{i}")), Value::String(sb(&format!("v-{p}{i}"))));
        }
    }
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    // fusion : `pre:a` perd sa branche `b`, absorbe `pre:aa`
    for i in 0..3 {
        art.del(format!("pre:ab{i}").as_bytes());
    }
    // découpe : une clé qui coupe le préfixe de `zz:a`
    art.set(sb("zz:x"), Value::from_str("neuf"));
    art.set(sb("zz:aa1"), Value::from_str("écrasé"));
    while !art.save_step(&mut cur, &mut out, 1) {
        art.del(b"zz:ab0");
        art.set(sb("pre:c"), Value::from_str("neuf"));
    }
    drop(cur);
    art.finish_save();
    assert_eq!(decoded(&out), expect);
    let (back, _) = reload(&out, 1);
    assert_eq!(expected(&back), expect);
    art.check();
}

/// Restructurations aléatoires pendant la save (clés en arbre profond, insertions et
/// suppressions qui découpent et fusionnent des nœuds devant et derrière le parcours,
/// suppressions de préfixes) : dump = T0, rechargé = T0, condensé vérifié.
#[test]
fn random_restructuring_during_save() {
    let mut rng = Rng(0x5EED_0F_C0FFEE);
    let deep = |rng: &mut Rng| {
        let mut k = String::new();
        for _ in 0..1 + rng.below(5) {
            k.push((b'a' + rng.below(3) as u8) as char);
        }
        k
    };
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for round in 0..200 {
        for _ in 0..rng.below(200) {
            let k = deep(&mut rng);
            if rng.below(3) == 0 {
                art.del(k.as_bytes());
            } else {
                art.set(sb(&k), Value::String(sb(&val(&mut rng))));
            }
        }
        let expect = expected(&art);
        let mut ops = Rng(rng.next() | 1);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, 1 + ops.below(3) as u32) {
            for _ in 0..ops.below(4) {
                let k = deep(&mut ops);
                match ops.below(8) {
                    0..=2 => {
                        art.del(k.as_bytes());
                    }
                    3 => {
                        art.deln(k.as_bytes());
                    }
                    _ => art.set(sb(&k), Value::String(sb(&val(&mut ops)))),
                }
            }
        }
        let digest = cur.digest().value();
        drop(cur);
        art.finish_save();
        assert_eq!(decoded(&out), expect, "round {round}");
        let mut file = out.clone();
        file.extend_from_slice(&crate::save::format::footer(crc32fast::hash(&out), digest));
        let mut back = OxidArt::new();
        back.set_now(art.now);
        let stats = back.load_file(&file[..]).expect("reload");
        assert!(stats.digest_checked);
        assert_eq!(expected(&back), expect, "rechargé, round {round}");
        art.check();
    }
}

/// Section principale triée strictement ; `patches` : nombre d'entrées hors de la
/// section principale.
fn assert_main_sorted(out: &[u8]) -> usize {
    let d = crate::parse_dump(out).expect("dump");
    for w in d.entries[..d.main].windows(2) {
        assert!(
            w[0].key < w[1].key,
            "section principale hors d'ordre : {:?} puis {:?}",
            String::from_utf8_lossy(&w[0].key),
            String::from_utf8_lossy(&w[1].key)
        );
    }
    d.entries.len() - d.main
}

/// UNLINK de préfixes pendant le parcours (devant, derrière, à cheval sur `pos`,
/// imbriqués, puis des clés neuves sous le même préfixe) : les sous-arbres détachés
/// sortent à leur place dans la section principale, triée ; dump = T0.
#[test]
fn detached_subtrees_are_saved_in_order() {
    let mut rng = Rng(0xDE7A_C4ED);
    for round in 0..300 {
        let mut art = OxidArt::new();
        for _ in 0..400 {
            let mut k = String::new();
            for _ in 0..1 + rng.below(5) {
                k.push((b'a' + rng.below(4) as u8) as char);
            }
            art.set(sb(&k), Value::String(sb(&k)));
        }
        let expect = expected(&art);
        let mut ops = Rng(rng.next() | 1);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, 1 + ops.below(4) as u32) {
            if ops.below(3) == 0 {
                let mut p = String::new();
                for _ in 0..ops.below(3) + 1 {
                    p.push((b'a' + ops.below(4) as u8) as char);
                }
                art.deln(p.as_bytes());
                if ops.below(2) == 0 {
                    p.push('z');
                    art.set(sb(&p), Value::from_str("neuf"));
                }
            }
        }
        drop(cur);
        art.finish_save();
        // les vidages restants viennent des nœuds vivants modifiés (feuille coupée, fusion)
        assert_main_sorted(&out);
        assert_eq!(decoded(&out), expect, "round {round}");
        art.check();
    }
}

/// Trois préfixes coupés pendant le parcours : un derrière, un à cheval sur `pos`, un
/// devant. Aucun vidage : les détachés sortent dans la section principale, à leur place.
#[test]
fn unlinked_prefixes_stay_in_the_main_section() {
    let mut art = OxidArt::new();
    for p in ["a", "b", "c", "d"] {
        for i in 0..50 {
            art.set(
                sb(&format!("{p}:{i:03}")),
                Value::String(sb(&format!("v{p}{i}"))),
            );
        }
    }
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    while !art.save.started || art.save.pos.as_slice() < b"b:020".as_slice() {
        assert!(!art.save_step(&mut cur, &mut out, 1));
    }
    assert_eq!(art.deln(b"a"), 50);
    assert_eq!(art.deln(b"b"), 50);
    assert_eq!(art.deln(b"c"), 50);
    while !art.save_step(&mut cur, &mut out, 3) {}
    drop(cur);
    art.finish_save();
    assert_eq!(assert_main_sorted(&out), 0, "rien dans les correctifs");
    assert_eq!(decoded(&out), expect);
    art.check();
}

/// Gros Hash/Set écrits pendant leur parcours et avant (HSET, HDEL, SADD, SREM, SPOP,
/// RENAME vers une clé neuve ou un autre conteneur, DEL, EXPIRE) : chaque nœud valart
/// touché écrit ses entrées T0 en morceaux (aucune image) ; dump = T0, et le rechargement
/// (morceaux fusionnés, condensé vérifié) aussi.
#[test]
fn containers_written_during_save_are_t0() {
    for seed in 0..12u64 {
        let mut rng = Rng(0xC0_47A1_4E25 ^ seed.wrapping_mul(0x9E37_79B9));
        let mut art = OxidArt::new();
        art.set_now(1_000);
        let names = ["ha", "hb", "hc", "sa", "sb", "sc", "x"];
        for h in ["ha", "hb", "hc"] {
            for i in 0..1500 {
                let _ = art.cmd_hset(h.as_bytes(), &[(sb(&format!("f{i}")), sb(&format!("v{i}")))], None);
            }
        }
        for s in ["sa", "sb", "sc"] {
            let m: Vec<_> = (0..1500).map(|i| sb(&format!("m{i}"))).collect();
            let _ = art.cmd_sadd(s.as_bytes(), &m, None);
        }
        for i in 0..200 {
            art.set(sb(&format!("k{i:03}")), Value::String(sb("v")));
        }
        let expect = expected(&art);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, 1 + rng.below(40) as u32) {
            for _ in 0..rng.below(8) {
                let k = names[rng.below(names.len() as u64) as usize];
                let f = rng.below(2000);
                match rng.below(12) {
                    0..=2 => drop(art.cmd_hset(k.as_bytes(), &[(sb(&format!("f{f}")), sb("neuf"))], None)),
                    3 => drop(art.cmd_hdel(k.as_bytes(), &[sb(&format!("f{f}"))])),
                    4..=5 => drop(art.cmd_sadd(k.as_bytes(), &[sb(&format!("m{f}"))], None)),
                    6 => drop(art.cmd_srem(k.as_bytes(), &[sb(&format!("m{f}"))])),
                    7 => drop(art.cmd_spop(k.as_bytes(), Some(b"5"))),
                    8 => {
                        let d = names[rng.below(names.len() as u64) as usize];
                        art.rename(k.as_bytes(), d.as_bytes(), false);
                    }
                    9 if rng.below(4) == 0 => {
                        art.del(k.as_bytes());
                    }
                    10 => {
                        art.expire(sb(k), Duration::from_secs(100));
                    }
                    _ => {}
                }
            }
        }
        drop(cur);
        assert!(art.save.binds.is_empty(), "racines encore liées en fin de save");
        art.finish_save();
        assert_eq!(decoded(&out), expect, "graine {seed}");
        assert!(art.save.last_cow.leaves > 0, "aucun vidage");
        let (back, _) = reload(&out, art.now);
        assert_eq!(expected(&back), expect, "graine {seed} : rechargé");
    }
}

/// ZSet grands et petits écrits pendant la save : ZADD sur un ZSet existant (nœud oxidart
/// intouché, liaison par la commande), ZREM, ZINCRBY, ZPOP, ZREMRANGEBYRANK (plages coupées
/// au-delà de `CUT_MIN`), passage petit ↔ grand, RENAME, DEL, EXPIRE. Dump = T0, rechargé
/// (morceaux fusionnés, condensé vérifié).
#[test]
fn zsets_written_during_save_are_t0() {
    use radixox_lib::cmd::ZRangeBy;
    for seed in 0..16u64 {
        let mut rng = Rng(0x25E7_0B1C ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut art = OxidArt::new();
        art.set_now(1_000);
        let names = ["za", "zb", "zc", "zs", "zt", "x"];
        for (z, n) in [("za", 3000), ("zb", 2000), ("zc", 600), ("zs", 100), ("zt", 20)] {
            let pairs: Vec<_> = (0..n).map(|i| ((i % 97) as f64, format!("m{i}"))).collect();
            art.cmd_zadd(sb(z), &pairs, None).unwrap();
        }
        for i in 0..100 {
            art.set(sb(&format!("k{i:03}")), Value::String(sb("v")));
        }
        let expect = expected(&art);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, 1 + rng.below(60) as u32) {
            for _ in 0..rng.below(6) {
                let k = names[rng.below(names.len() as u64) as usize];
                let m = format!("m{}", rng.below(3500));
                match rng.below(14) {
                    0..=3 => drop(art.cmd_zadd(sb(k), &[(rng.below(200) as f64, m)], None)),
                    4..=5 => drop(art.cmd_zrem(k.as_bytes(), &[m])),
                    6 => drop(art.cmd_zincrby(sb(k), 1.5, m)),
                    7 => drop(art.cmd_zpop(k.as_bytes(), rng.below(2) == 0, 1 + rng.below(40))),
                    8 => {
                        let lo = rng.below(400) as i64;
                        drop(art.cmd_zremrange(k.as_bytes(), ZRangeBy::Rank(lo, lo + rng.below(700) as i64)));
                    }
                    9 => {
                        let d = names[rng.below(names.len() as u64) as usize];
                        art.rename(k.as_bytes(), d.as_bytes(), false);
                    }
                    10 if rng.below(4) == 0 => {
                        art.del(k.as_bytes());
                    }
                    11 => {
                        art.expire(sb(k), Duration::from_secs(100));
                    }
                    _ => {}
                }
            }
        }
        drop(cur);
        assert!(art.save.binds.is_empty(), "racines encore liées en fin de save");
        art.finish_save();
        assert_eq!(decoded(&out), expect, "graine {seed}");
        let (back, _) = reload(&out, art.now);
        assert_eq!(expected(&back), expect, "graine {seed} : rechargé");
    }
}

/// Bitsets écrits pendant la save (SETBIT 1 et 0, dernier bit effacé = clé supprimée,
/// RENAME, DEL, EXPIRE), formes classique et compacte, bascules en cours (avancées entre
/// les tranches). Dump = T0, rechargé (morceaux fusionnés, condensé vérifié).
#[test]
fn bitsets_written_during_save_are_t0() {
    for seed in 0..16u64 {
        let mut rng = Rng(0xB175_E7 ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut art = OxidArt::new();
        art.set_now(1_000);
        let names = ["ba", "bb", "bc", "bd", "x"];
        // dense (classique), épars sur 2³² (compact), moyen, petit
        for (k, n, span) in [("ba", 20_000u64, 40_000u64), ("bb", 3_000, 1 << 32), ("bc", 5_000, 200_000), ("bd", 5, 100)] {
            for _ in 0..n {
                art.cmd_setbit(k.as_bytes(), rng.below(span) as u32, true).unwrap();
            }
        }
        while crate::bitset::background_step(1 << 20) {}
        for i in 0..100 {
            art.set(sb(&format!("k{i:03}")), Value::String(sb("v")));
        }
        let expect = expected(&art);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        while !art.save_step(&mut cur, &mut out, 1 + rng.below(80) as u32) {
            for _ in 0..rng.below(8) {
                let k = names[rng.below(names.len() as u64) as usize];
                let span = [40_000u64, 1 << 32, 200_000, 100][rng.below(4) as usize];
                match rng.below(12) {
                    0..=5 => drop(art.cmd_setbit(k.as_bytes(), rng.below(span) as u32, true)),
                    6..=7 => {
                        // un bit à 1 existant, pour vraiment écrire
                        let off = art.get(k.as_bytes()).and_then(|v| match v {
                            Value::Bitset(o) if !o.is_empty() => Some(o[rng.below(o.len() as u64) as usize]),
                            _ => None,
                        });
                        if let Some(off) = off {
                            drop(art.cmd_setbit(k.as_bytes(), off, false));
                        }
                    }
                    8 => {
                        let d = names[rng.below(names.len() as u64) as usize];
                        art.rename(k.as_bytes(), d.as_bytes(), false);
                    }
                    9 if rng.below(4) == 0 => {
                        art.del(k.as_bytes());
                    }
                    10 => {
                        art.expire(sb(k), Duration::from_secs(100));
                    }
                    _ => {
                        crate::bitset::background_step(64);
                    }
                }
            }
        }
        drop(cur);
        assert!(art.save.binds.is_empty(), "racines encore liées en fin de save");
        art.finish_save();
        assert_eq!(decoded(&out), expect, "graine {seed}");
        let (back, _) = reload(&out, art.now);
        assert_eq!(expected(&back), expect, "graine {seed} : rechargé");
    }
}

/// List écrites pendant la save : LPUSH/RPUSH, LPOP/RPOP, LSET, LINSERT (découpe de
/// bloc), LREM (pierres tombales, fusions), LTRIM (plages détachées, au-delà de
/// `LAZY_MIN` gardées), LMOVE, RENAME, DEL, EXPIRE. L'ordre T0 doit être exact : dump =
/// T0, rechargé (trous remplis, condensé vérifié — il compte le rang).
#[test]
fn lists_written_during_save_keep_t0_order() {
    use crate::lcommand::End;
    for seed in 0..16u64 {
        let mut rng = Rng(0x1157 ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut art = OxidArt::new();
        art.set_now(1_000);
        let names = ["la", "lb", "lc", "ld", "x"];
        for (k, n) in [("la", 3000), ("lb", 1200), ("lc", 300), ("ld", 7)] {
            let vals: Vec<_> = (0..n).map(|i| sb(&format!("{k}-{i}"))).collect();
            art.cmd_lpush(k.as_bytes(), End::Right, &vals, false).unwrap();
        }
        for i in 0..100 {
            art.set(sb(&format!("k{i:03}")), Value::String(sb("v")));
        }
        let expect = expected(&art);
        let mut out = Vec::new();
        let mut cur = art.save_start(&mut out);
        let mut n = 0;
        while !art.save_step(&mut cur, &mut out, 1 + rng.below(60) as u32) {
            for _ in 0..rng.below(6) {
                n += 1;
                let k = names[rng.below(names.len() as u64) as usize];
                let end = if rng.below(2) == 0 { End::Left } else { End::Right };
                let v = sb(&format!("w{n}"));
                let i = rng.below(3000) as i64 - 1500;
                match rng.below(16) {
                    0..=2 => drop(art.cmd_lpush(k.as_bytes(), end, &[v], false)),
                    3..=4 => drop(art.cmd_lpop(k.as_bytes(), end, 1 + rng.below(40))),
                    5 => drop(art.cmd_lset(k.as_bytes(), i, v)),
                    6..=7 => {
                        let pivot = format!("{k}-{}", rng.below(3000));
                        drop(art.cmd_linsert(k.as_bytes(), rng.below(2) == 0, pivot.as_bytes(), v));
                    }
                    8 => {
                        let x = format!("{k}-{}", rng.below(3000));
                        drop(art.cmd_lrem(k.as_bytes(), 0, x.as_bytes()));
                    }
                    9 => drop(art.cmd_ltrim(k.as_bytes(), rng.below(600) as i64, -1 - rng.below(600) as i64)),
                    10 => {
                        let d = names[rng.below(names.len() as u64) as usize];
                        drop(art.cmd_lmove(k.as_bytes(), d.as_bytes(), end, End::Left));
                    }
                    11 => {
                        let d = names[rng.below(names.len() as u64) as usize];
                        art.rename(k.as_bytes(), d.as_bytes(), false);
                    }
                    12 if rng.below(4) == 0 => {
                        art.del(k.as_bytes());
                    }
                    13 => {
                        art.expire(sb(k), Duration::from_secs(100));
                    }
                    _ => {}
                }
            }
        }
        drop(cur);
        art.finish_save();
        assert_eq!(decoded(&out), expect, "graine {seed}");
        let (back, _) = reload(&out, art.now);
        assert_eq!(expected(&back), expect, "graine {seed} : rechargé");
    }
}

// ─── Grosses valeurs des conteneurs dans la pile (SAVE_DESIGN.md) ─────────────

/// Valeur au-delà du seuil de la pile (`COW_INLINE_MAX`), reconnaissable.
fn big_bytes(tag: &str, i: usize) -> SharedByte {
    let mut s = format!("{tag}-{i}-");
    while s.len() <= crate::save::COW_INLINE_MAX + 100 {
        s.push_str(&format!("{i:07}"));
    }
    SharedByte::from_slice(s.as_bytes())
}

/// Save où `mutate` tourne avant la première tranche (tout est devant le parcours), puis
/// le fichier complet (crc et condensé du pied) relu : la base rechargée est T0. Rend les
/// stats de vidage de la save.
fn save_mutated_and_reload(art: &mut OxidArt, mutate: impl FnOnce(&mut OxidArt)) -> crate::save::SaveCow {
    let expect = expected(art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    mutate(art);
    art.save_absorb_parts();
    let stats = art.save.stats;
    assert!(art.save_big_pending() > 0, "grosses valeurs dans la pile");
    while !art.save_step(&mut cur, &mut out, 64) {}
    let digest = cur.digest().value();
    drop(cur);
    art.finish_save();
    assert_eq!(decoded(&out), expect);
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crate::save::format::footer(crc, digest));
    let mut back = OxidArt::new();
    back.set_now(art.now);
    let st = back.load_file(&out[..]).expect("reload");
    assert!(st.digest_checked, "condensé vérifié");
    assert_eq!(expected(&back), expect);
    stats
}

#[test]
fn big_hash_values_go_to_the_stack() {
    let mut art = OxidArt::new();
    let fields: Vec<_> = (0..40)
        .map(|i| (sb(&format!("f{i:02}")), if i % 8 == 0 { big_bytes("h", i) } else { sb(&format!("v{i}")) }))
        .collect();
    art.cmd_hset(b"h", &fields, None).unwrap();
    art.cmd_hset(b"h2", &fields, Some(art.now + 1_000)).unwrap();
    let st = save_mutated_and_reload(&mut art, |a| {
        a.cmd_hset(b"h", &[(sb("f00"), sb("neuf")), (sb("f03"), sb("neuf"))], None).unwrap();
        a.cmd_hdel(b"h", &[sb("f08"), sb("f16")]);
        a.del(b"h2");
    });
    assert!(st.heavy >= 5, "{st:?}");
    assert_eq!(st.big_inline, 0);
}

#[test]
fn big_set_members_go_to_the_stack() {
    let mut art = OxidArt::new();
    let members: Vec<_> = (0..40).map(|i| if i % 10 == 0 { big_bytes("s", i) } else { sb(&format!("m{i}")) }).collect();
    art.cmd_sadd(b"s", &members, None).unwrap();
    let st = save_mutated_and_reload(&mut art, |a| {
        a.cmd_srem(b"s", &[big_bytes("s", 0), big_bytes("s", 10), sb("m3")]);
        a.cmd_sadd(b"s", &[sb("nouveau"), big_bytes("n", 1)], None).unwrap();
    });
    assert!(st.heavy >= 2, "{st:?}");
    assert_eq!(st.big_inline, 0);
}

#[test]
fn big_zset_members_go_to_the_stack() {
    let mut art = OxidArt::new();
    let pairs: Vec<_> = (0..300)
        .map(|i| (i as f64 * 0.5, if i % 50 == 0 || i == 3 { big_bytes("z", i) } else { sb(&format!("member:{i}")) }))
        .collect();
    art.cmd_zadd(sb("z"), &pairs, None).unwrap();
    let st = save_mutated_and_reload(&mut art, |a| {
        // deux gros membres de feuilles différentes, vidés dans le désordre
        a.cmd_zrem(b"z", &[big_bytes("z", 250), sb("member:7")]);
        a.cmd_zrem(b"z", &[big_bytes("z", 0)]);
        a.cmd_zadd(sb("z"), &[(-1.0, big_bytes("z", 100)), (3.0, sb("member:250"))], None).unwrap();
        a.del(b"z");
    });
    assert!(st.heavy >= 2, "{st:?}");
    assert_eq!(st.big_inline, 0);
}

#[test]
fn list_blocks_with_a_big_value_go_to_the_stack_whole() {
    use crate::lcommand::End;
    let mut art = OxidArt::new();
    let vals: Vec<_> = (0..200).map(|i| if i % 37 == 0 { big_bytes("l", i) } else { sb(&format!("item-{i}")) }).collect();
    art.cmd_lpush(b"l", End::Right, &vals, false).unwrap();
    let st = save_mutated_and_reload(&mut art, |a| {
        a.cmd_lset(b"l", 0, sb("neuf")).unwrap();
        a.cmd_lset(b"l", 74, sb("neuf")).unwrap();
        a.cmd_lpush(b"l", End::Left, &[big_bytes("n", 0)], false).unwrap();
        a.cmd_lpop(b"l", End::Right, 30);
    });
    assert!(st.heavy >= 2, "{st:?}");
    assert_eq!(st.big_inline, 0);
}

// ─── Conteneurs entiers dans la pile (SAVE_DESIGN.md) ─────────────────────────

/// Un de chaque conteneur (Hash et Set valart, grand ZSet, List sur plusieurs blocs,
/// bitset), assez gros pour ne pas être en ligne, sous `c:{tag}{i}`.
fn fill_containers(art: &mut OxidArt, i: usize) {
    use crate::lcommand::End;
    let f: Vec<_> = (0..40).map(|j| (sb(&format!("f{j}")), sb(&format!("v{i}-{j}")))).collect();
    art.cmd_hset(format!("c:h{i}").as_bytes(), &f, None).unwrap();
    let m: Vec<_> = (0..40).map(|j| sb(&format!("m{i}-{j}"))).collect();
    art.cmd_sadd(format!("c:s{i}").as_bytes(), &m, Some(art.now + 1_000)).unwrap();
    let z: Vec<_> = (0..300).map(|j| (j as f64, sb(&format!("zm{i}-{j}")))).collect();
    art.cmd_zadd(sb(&format!("c:z{i}")), &z, None).unwrap();
    let l: Vec<_> = (0..200).map(|j| sb(&format!("lv{i}-{j}"))).collect();
    art.cmd_lpush(format!("c:l{i}").as_bytes(), End::Right, &l, false).unwrap();
    for j in 0..500u32 {
        art.cmd_setbit(format!("c:b{i}").as_bytes(), j * 3, true).unwrap();
    }
}

/// Conteneurs supprimés pendant la save, après qu'une écriture a vidé un de leurs nœuds :
/// leurs morceaux partent dans le flux des correctifs **avant** eux (le conteneur, gardé
/// dans la pile, est écrit ensuite par `save_cow_move`). Le chargeur garde les morceaux
/// jusqu'à leur clé : dump T0, condensé vérifié.
#[test]
fn containers_in_the_stack_written_after_their_parts() {
    use crate::lcommand::End;
    let mut art = OxidArt::new();
    art.set_now(1_000);
    const N: usize = 12;
    for i in 0..N {
        fill_containers(&mut art, i);
        art.set(sb(&format!("c:x{i}")), Value::from_str("s"));
    }
    let expect = expected(&art);
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    cur.hold_tail();
    let mut cow = Vec::new();
    let mut piece = [0u8; 4096];
    let mut pushed = 0;
    for i in 0..N {
        // un nœud de chaque conteneur vidé (morceaux), puis le conteneur supprimé
        art.cmd_hset(format!("c:h{i}").as_bytes(), &[(sb("f1"), sb("neuf"))], None).unwrap();
        art.cmd_srem(format!("c:s{i}").as_bytes(), &[sb(&format!("m{i}-1"))]).unwrap();
        art.cmd_zadd(sb(&format!("c:z{i}")), &[(-1.0, sb(&format!("zm{i}-5")))], None).unwrap();
        art.cmd_lset(format!("c:l{i}").as_bytes(), 3, sb("neuf")).unwrap();
        art.cmd_setbit(format!("c:b{i}").as_bytes(), 3, false).unwrap();
        art.save_absorb_parts();
        for t in ["h", "s", "z", "l", "b"] {
            art.del(format!("c:{t}{i}").as_bytes());
        }
        pushed = pushed.max(art.save_big_pending());
        // et une nouvelle valeur pour la clé : rien de T0
        art.cmd_lpush(format!("c:l{i}").as_bytes(), End::Left, &[sb("après")], false).unwrap();
        loop {
            let n = art.save_cow_move(&mut piece);
            cow.extend_from_slice(&piece[..n]);
            if n < piece.len() {
                break;
            }
        }
    }
    assert!(pushed >= 5, "conteneurs gardés dans la pile ({pushed})");
    assert_eq!(art.save_big_pending(), 0);
    assert!(art.save.heavy.is_empty(), "plus rien pour la fin du parcours");
    assert_eq!(art.save.stats.big_inline, 0);
    let mut main = Vec::new();
    while !art.save_step(&mut cur, &mut main, 64) {
        if cur.at_tail() {
            main.extend_from_slice(&cow);
            cow.clear();
            cur.release_tail();
        }
    }
    let digest = cur.digest().value();
    drop(cur);
    art.finish_save();
    out.extend_from_slice(&main);
    assert_eq!(decoded(&out), expect, "vue T0");
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crate::save::format::footer(crc, digest));
    let mut back = OxidArt::new();
    back.set_now(art.now);
    let st = back.load_file(&out[..]).expect("reload");
    assert!(st.digest_checked, "condensé vérifié");
    assert_eq!(expected(&back), expect);
}

/// Grande plage coupée d'un ZSet pas encore parcouru (ZREMRANGEBYRANK) : ses feuilles,
/// gros membres compris, sont vidées à la fin de son écriture ; ces gros membres doivent
/// être repris avant que sa liaison à la clé tombe.
#[test]
fn cut_range_big_members_kept_with_their_key() {
    let mut art = OxidArt::new();
    let pairs: Vec<_> = (0..2_000)
        .map(|i| (i as f64, if i % 100 == 7 { big_bytes("cut", i) } else { sb(&format!("member:{i:05}")) }))
        .collect();
    art.cmd_zadd(sb("z"), &pairs, None).unwrap();
    let expect = expected(&art);
    let mut first = true;
    let got = save_all(&mut art, || 64, |a| {
        if first {
            first = false;
            a.cmd_zremrange(b"z", radixox_lib::cmd::ZRangeBy::Rank(10, 1_900)).unwrap();
        }
    });
    assert_eq!(got, expect);
}

/// Save complète pilotée comme le BGSAVE : `WINDOWS` fenêtres de commandes (`mutate(art, n)`)
/// entre deux tranches, chacune suivie de la reprise des correctifs par `save_cow_move`
/// dans leur propre flux (`BgSave::take_cow`). Rend le fichier (pied compris).
fn save_two_streams(art: &mut OxidArt, budget: u32, piece: usize, mut mutate: impl FnMut(&mut OxidArt, u32)) -> Vec<u8> {
    const WINDOWS: usize = 2;
    let mut out = Vec::new();
    let mut cur = art.save_start(&mut out);
    cur.hold_tail();
    let (mut cow, mut buf) = (Vec::new(), vec![0u8; piece]);
    let mut n = 0;
    loop {
        if cur.at_tail() {
            out.append(&mut cow);
            cur.release_tail();
        } else {
            for _ in 0..WINDOWS {
                mutate(art, n);
                n += 1;
                art.save_absorb_parts();
                let k = art.save_cow_move(&mut buf);
                cow.extend_from_slice(&buf[..k]);
            }
        }
        if art.save_step(&mut cur, &mut out, budget) {
            break;
        }
    }
    let digest = cur.digest().value();
    drop(cur);
    art.finish_save();
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crate::save::format::footer(crc, digest));
    out
}

/// Recharge un fichier complet (crc et condensé vérifiés).
fn reload_file(file: &[u8], now: u64) -> OxidArt {
    let mut back = OxidArt::new();
    back.set_now(now);
    let st = back.load_file(file).expect("reload");
    assert!(st.digest_checked, "condensé vérifié");
    back
}

/// List à trous (bloc vidé pendant la save) expirée au rechargement : ses trous ne
/// doivent pas passer à la clé gardée suivante.
#[test]
fn expired_list_with_holes_does_not_leak_into_next_key() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    let vals: Vec<_> = (0..300).map(|i| sb(&format!("item-{i}"))).collect();
    art.cmd_lpush(b"l", crate::lcommand::End::Right, &vals, false).unwrap();
    art.expire(sb("l"), Duration::from_secs(5));
    art.set(sb("m"), Value::from_str("vivante"));
    let file = save_two_streams(&mut art, 8, 4096, |a, n| {
        if n == 0 {
            a.cmd_lset(b"l", 3, sb("neuf")).unwrap();
        }
    });
    let mut back = reload_file(&file, 2_000);
    assert_eq!(back.get(b"m"), Some(Value::from_str("vivante")));
    assert_eq!(back.get(b"l"), None);
}

/// Parcours suspendu au milieu d'un bitset pendant qu'un autre, supprimé, part de la pile
/// des grosses valeurs : les écritures suivantes sur le premier restent vidées avant.
#[test]
fn bitset_walk_paused_while_another_leaves_the_stack() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    for i in 0..20_000u32 {
        art.cmd_setbit(b"a", i * 10, true).unwrap();
        art.cmd_setbit(b"b", i * 10, true).unwrap();
    }
    // `b` pas encore visité quand le parcours s'arrête dans `a`
    for i in 0..200 {
        art.set(sb(&format!("ab{i:03}")), Value::from_str("v"));
    }
    let expect = expected(&art);
    let file = save_two_streams(&mut art, 100, 1 << 20, |a, n| match n {
        2 => {
            a.del(b"b");
            assert_eq!(a.save_big_pending(), 1, "`b` dans la pile");
        }
        3 => {
            // tranche loin devant le parcours de `a`
            a.cmd_setbit(b"a", 199_990, false).unwrap();
            a.cmd_setbit(b"a", 199_991, true).unwrap();
        }
        _ => {}
    });
    let back = reload_file(&file, 1_000);
    assert!(expected(&back) == expect, "bitset postérieur à T0 dans le dump");
}

/// Conteneurs expirés au rechargement dont un nœud a été vidé pendant la save : leurs
/// entrées sont en deux endroits (enregistrement de tête, morceaux), leur cardinal est
/// celui de T0 dans le condensé. Le dump doit rester accepté.
#[test]
fn expired_containers_with_flushed_nodes_keep_the_digest_valid() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    fill_containers(&mut art, 0);
    for t in ["h", "s", "z", "l", "b"] {
        art.expire(sb(&format!("c:{t}0")), Duration::from_secs(5));
    }
    art.set(sb("x"), Value::from_str("vivante"));
    let file = save_two_streams(&mut art, 8, 4096, |a, n| {
        if n == 0 {
            a.cmd_hset(b"c:h0", &[(sb("f1"), sb("neuf"))], None).unwrap();
            a.cmd_srem(b"c:s0", &[sb("m0-1")]).unwrap();
            a.cmd_zadd(sb("c:z0"), &[(-1.0, sb("zm0-5"))], None).unwrap();
            a.cmd_lset(b"c:l0", 3, sb("neuf")).unwrap();
            a.cmd_setbit(b"c:b0", 3, false).unwrap();
        }
    });
    let back = reload_file(&file, 2_000);
    assert_eq!(expected(&back), [(b"x".to_vec(), crate::save::reference::DumpVal::Str(b"vivante".to_vec()), None)]);
}

// ─── Différentiel aléatoire complet ──────────────────────────────────────────

/// Clés partagées par tous les types : un type en remplace un autre (RENAME, SET, DEL).
fn dkey(rng: &mut Rng) -> String {
    match rng.below(8) {
        0 => format!("bigz{}", rng.below(3)),
        1 => format!("bits{}", rng.below(3)),
        2 => format!("l{}", rng.below(10)),
        3 => format!("z{}", rng.below(20)),
        4..=5 => format!("d:{}", rng.below(24)),
        _ => key(rng),
    }
}

/// Valeur de `n` octets reconnaissable, de part et d'autre du seuil de la pile.
fn dbig(rng: &mut Rng) -> SharedByte {
    let n = [3_000, 16_000, 17_000, 40_000, 70_000][rng.below(5) as usize] + rng.below(500) as usize;
    let tag = rng.next();
    SharedByte::from_slice(&(0..n).map(|i| (tag >> (i % 8 * 8)) as u8).collect::<Vec<_>>())
}

/// Opérations que [`random_op`] ne fait pas : grosses valeurs dans chaque type, grands
/// conteneurs, RENAME entre types, plages coupées, STORE, évictions, FLUSHDB, préfixes
/// détachés, GC, horloge qui saute.
fn diff_op(art: &mut OxidArt, rng: &mut Rng, detached: &mut Vec<crate::Detached>) {
    use crate::lcommand::End;
    use radixox_lib::cmd::{ExpireCond, ZAggregate, ZOp, ZRangeBy};
    let k = dkey(rng);
    let kb = k.as_bytes();
    match rng.below(40) {
        0..=13 => random_op(art, rng),
        14 => art.set(sb(&k), Value::String(dbig(rng))),
        15 => drop(art.cmd_hset(kb, &[(sb(&format!("f{}", rng.below(300))), dbig(rng))], None)),
        16 => drop(art.cmd_sadd(kb, &[dbig(rng)], None)),
        17 => drop(art.cmd_zadd(sb(&k), &[(rng.below(40) as f64 - 20.0, dbig(rng))], None)),
        18 => drop(art.cmd_lpush(kb, if rng.below(2) == 0 { End::Left } else { End::Right }, &[dbig(rng), sb("a")], false)),
        19 => {
            let n = 1 + rng.below(400);
            let f: Vec<_> = (0..n).map(|_| (sb(&format!("f{}", rng.below(900))), sb(&val(rng)))).collect();
            drop(art.cmd_hset(kb, &f, None));
        }
        20 => {
            let m: Vec<_> = (0..1 + rng.below(400)).map(|_| sb(&format!("m{}", rng.below(900)))).collect();
            drop(art.cmd_sadd(kb, &m, None));
        }
        21 => {
            let z: Vec<_> = (0..1 + rng.below(500)).map(|_| (rng.below(60) as f64, sb(&format!("member:{}", rng.below(2_000))))).collect();
            drop(art.cmd_zadd(sb(&k), &z, None));
        }
        22 => {
            let f: Vec<_> = (0..1 + rng.below(300)).map(|_| sb(&format!("f{}", rng.below(900)))).collect();
            drop(art.cmd_hdel(kb, &f));
            let m: Vec<_> = (0..1 + rng.below(300)).map(|_| sb(&format!("m{}", rng.below(900)))).collect();
            drop(art.cmd_srem(kb, &m));
        }
        23..=25 => drop(art.rename(kb, dkey(rng).as_bytes(), rng.below(5) == 0)),
        26 => {
            let a = rng.below(300) as i64;
            drop(art.cmd_zremrange(kb, ZRangeBy::Rank(a, a + rng.below(1_500) as i64)));
        }
        27 => {
            drop(art.cmd_zpop(kb, rng.below(2) == 0, 1 + rng.below(100)));
            let z = format!("bigz{}", rng.below(3));
            drop(art.cmd_zremrange(z.as_bytes(), ZRangeBy::Rank(rng.below(20) as i64, -(rng.below(200) as i64) - 1)));
        }
        28 => {
            let (a, b) = (dkey(rng), dkey(rng));
            let op = [ZOp::Union, ZOp::Inter, ZOp::Diff][rng.below(3) as usize];
            drop(art.cmd_zsetop_store(kb, op, &[a.as_bytes(), b.as_bytes()], &[1.0, 2.0], ZAggregate::Sum));
        }
        29 => {
            drop(art.cmd_smove(kb, dkey(rng).as_bytes(), sb(&format!("m{}", rng.below(300)))));
            drop(art.cmd_lmove(kb, dkey(rng).as_bytes(), End::Right, End::Left));
        }
        30 => {
            drop(art.cmd_ltrim(kb, rng.below(100) as i64, -(rng.below(100) as i64) - 1));
            drop(art.cmd_lset(kb, rng.below(60) as i64 - 30, sb("neuf")));
        }
        31..=32 => {
            let at = art.now + rng.below(8);
            art.expire_at(kb, at, false, ExpireCond::Always);
        }
        33 => {
            let heat = crate::Heat::None;
            art.evict_for_memory(rng.below(2) == 0, rng.below(2) == 0, heat, 1 + rng.below(16) as u32, 1 + rng.below(4) as usize, &mut |_| {});
        }
        34 => drop(art.evict_step(1 + rng.below(64) as u32)),
        35 => {
            let p = ["d:1", "user:1", "bigz", "k2", "l", "f"][rng.below(6) as usize];
            detached.push(Default::default());
            art.detach_prefix(p.as_bytes(), detached.last_mut().unwrap());
        }
        36 if rng.below(12) == 0 => {
            detached.push(Default::default());
            art.detach_all(detached.last_mut().unwrap());
        }
        36 => drop(art.del(kb)),
        37 => {
            let budget = 1 + rng.below(200) as usize;
            detached.retain_mut(|d| !art.free_detached(d, budget));
            while rng.below(2) == 0 && !crate::bitset::background_step(256) {}
        }
        38 if rng.below(4) == 0 => art.gc_full_pass(),
        38 => art.set_now(art.now + rng.below(4)),
        _ => {
            // bitset dense puis étalé : bascules de forme pendant la save
            for _ in 0..rng.below(300) {
                let off = if rng.below(8) == 0 { rng.next() as u32 } else { rng.below(200_000) as u32 };
                drop(art.cmd_setbit(kb, off, rng.below(4) != 0));
            }
        }
    }
}

/// Une save pilotée comme `BgSave` (fenêtres de commandes, reprise des correctifs par
/// tampons, blocs prêtés à la pile, parcours suspendu tant qu'il reste des correctifs),
/// mutations entre tranches. `None` si elle est abandonnée en route.
fn diff_save(art: &mut OxidArt, rng: &mut Rng, detached: &mut Vec<crate::Detached>, abort: bool) -> Option<(Vec<u8>, u64)> {
    // blocs prêtés, jamais rendus : ils survivent à l'arbre même si un contrôle panique
    let ptr = |b: &mut &'static mut [u8]| core::ptr::NonNull::new(b.as_mut_ptr()).unwrap();
    let mut pool: Vec<&'static mut [u8]> = (0..rng.below(6)).map(|_| &mut *vec![0u8; OxidArt::save_big_block_len()].leak()).collect();
    let mut lent: Vec<&'static mut [u8]> = Vec::new();
    let mut buf = vec![0u8; [64, 700, 5_000, 64 << 10][rng.below(4) as usize]];
    let (windows, ops) = (1 + rng.below(4), 1 + rng.below(12));
    let budget = [1, 8, 64, 512][rng.below(4) as usize];
    let limit = [1, 4_000, 64 << 10][rng.below(3) as usize];
    // la vraie save attend que les correctifs soient partis avant de reprendre le parcours
    let strict = rng.below(3) != 0;
    let (mut out, mut cow) = (Vec::new(), Vec::new());
    let mut n = 0u64;
    let mut cur = art.save_start(&mut out);
    cur.hold_tail();
    let stop_at = if abort { rng.below(60) } else { u64::MAX };
    for step in 0.. {
        if step == stop_at {
            drop(cur);
            art.finish_save();
            return None;
        }
        if cur.at_tail() {
            out.append(&mut cow);
            cur.release_tail();
        } else {
            for _ in 0..windows {
                // de moins en moins d'écritures : le parcours finit toujours
                if step < 400 {
                    for _ in 0..rng.below(ops) {
                        diff_op(art, rng, detached);
                        n += 1;
                    }
                }
                art.save_absorb_parts();
                while let Some(p) = art.save_big_take_empty() {
                    let i = lent.iter_mut().position(|b| ptr(b) == p).expect("bloc prêté");
                    pool.push(lent.swap_remove(i));
                }
                if let Some(mut b) = pool.pop() {
                    // SAFETY: bloc jamais rendu, hors de la pioche tant qu'il est prêté.
                    unsafe {
                        if art.save_big_stolen() > 0 {
                            assert!(art.save_big_replace_stolen(ptr(&mut b)));
                            lent.push(b);
                        } else if art.save_big_wants_block() {
                            art.save_big_lend(ptr(&mut b));
                            lent.push(b);
                        } else {
                            pool.push(b);
                        }
                    }
                }
                for _ in 0..rng.below(4) {
                    let k = art.save_cow_move(&mut buf);
                    cow.extend_from_slice(&buf[..k]);
                }
            }
            if strict && step < 2_000 && (art.save_cow_len() > 0 || art.save_big_pending() > 0) {
                continue;
            }
        }
        let limit = out.len() + limit;
        if art.save_step_limited(&mut cur, &mut out, budget, limit) {
            break;
        }
    }
    let digest = cur.digest().value();
    drop(cur);
    art.finish_save();
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crate::save::format::footer(crc, digest));
    Some((out, n))
}

/// État avec échéances absolues, clés mortes à `now` ôtées.
fn alive_at(e: &crate::save::reference::Entries, t0: u64, now: u64) -> crate::save::reference::Entries {
    e.iter()
        .filter(|(_, _, ttl)| ttl.is_none_or(|t| t0 + t >= now))
        .map(|(k, v, ttl)| (k.clone(), v.clone(), ttl.map(|t| t0 + t)))
        .collect()
}

/// Modèle figé à T0, mutations de tous les types et changements de forme entre les
/// tranches, abandons, puis rechargement tout de suite et plus tard : la base relue est
/// exactement T0. `SAVE_SEEDS` graines à partir de `SAVE_SEED`.
#[test]
fn random_differential_save_and_reload() {
    let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let (first, seeds) = (env("SAVE_SEED", 1), env("SAVE_SEEDS", 12));
    let (mut muts, mut saves, mut aborts) = (0, 0, 0);
    for seed in first..first + seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut art = OxidArt::new();
        art.set_now(1_000);
        let mut detached = Vec::new();
        for round in 0..4 {
            for _ in 0..200 + rng.below(1_500) {
                diff_op(&mut art, &mut rng, &mut detached);
            }
            let (t0, expect) = (art.now, expected(&art));
            let abort = rng.below(5) == 0;
            let Some((file, n)) = diff_save(&mut art, &mut rng, &mut detached, abort) else {
                aborts += 1;
                detached.retain_mut(|d| !art.free_detached(d, usize::MAX));
                art.check();
                continue;
            };
            muts += n;
            saves += 1;
            let got = decoded(crate::save::check_footer(&file).expect("pied"));
            for (g, e) in got.iter().zip(&expect) {
                assert!(g == e, "graine {seed} tour {round} : {:?} diffère de {:?} (T0)", String::from_utf8_lossy(&g.0), String::from_utf8_lossy(&e.0));
            }
            assert_eq!(got.len(), expect.len(), "graine {seed} tour {round}");
            for now in [t0, t0 + 1 + rng.below(6)] {
                let mut back = OxidArt::new();
                back.set_now(now);
                match back.load_file(&file[..]) {
                    Ok(st) => assert!(st.digest_checked),
                    Err(e) => panic!("graine {seed} tour {round} à {now} : {e}"),
                }
                assert!(alive_at(&expected(&back), now, now) == alive_at(&expect, t0, now), "graine {seed} tour {round} : rechargé à {now}");
                back.check();
            }
            detached.retain_mut(|d| !art.free_detached(d, usize::MAX));
            art.check();
        }
    }
    eprintln!("{saves} saves, {aborts} abandons, {muts} opérations pendant les saves");
}

/// Horloge murale qui recule pendant la save (NTP) : un conteneur déjà expiré à T0 redevient
/// vivant et se fait écrire ; il n'est pas dans la vue T0, le dump reste T0 et relisible.
#[test]
fn clock_going_back_during_save_keeps_t0() {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    fill_containers(&mut art, 0);
    for t in ["h", "s", "z", "l", "b"] {
        art.expire(sb(&format!("c:{t}0")), Duration::from_secs(5));
    }
    for i in 0..100 {
        art.set(sb(&format!("x{i}")), Value::from_str("vivante"));
    }
    art.set_now(1_010);
    let expect = expected(&art);
    assert_eq!(expect.len(), 100);
    for when in [0, 1, 30] {
        let file = save_two_streams(&mut art, 2, 4096, |a, n| {
            if n == when {
                a.set_now(1_003);
                let _ = a.cmd_hset(b"c:h0", &[(sb("f1"), sb(&format!("neuf{n}")))], None);
                let _ = a.cmd_srem(b"c:s0", &[sb(&format!("m0-{n}"))]);
                let _ = a.cmd_zadd(sb("c:z0"), &[(-1.0, sb(&format!("zm0-{}", 200 + n)))], None);
                let _ = a.cmd_lset(b"c:l0", 3, sb("neuf"));
                let _ = a.cmd_setbit(b"c:b0", 3 * (n + 1), false);
                a.set_now(1_010);
            }
        });
        let back = reload_file(&file, 1_010);
        assert!(expected(&back) == expect, "horloge reculée à la fenêtre {when}");
    }
}

/// Fichier de save avec toutes les formes d'enregistrements (morceaux, trous, conteneurs
/// de la pile, échéances), petit.
fn small_file_with_everything() -> Vec<u8> {
    let mut art = OxidArt::new();
    art.set_now(1_000);
    fill_containers(&mut art, 0);
    fill_containers(&mut art, 1);
    for i in 0..60 {
        art.set(sb(&format!("k{}:{i}", i % 7)), Value::from_str("valeur"));
        art.set_ttl(sb(&format!("t{i}")), Duration::from_secs(i), Value::Int(i as i64 - 30));
    }
    art.cmd_hset(b"petit", &[(sb("f"), sb("v"))], None).unwrap();
    art.cmd_sadd(b"petits", &[sb("f"), sb("v")], None).unwrap();
    save_two_streams(&mut art, 16, 4096, |a, n| {
        if n == 0 {
            a.cmd_hset(b"c:h0", &[(sb("f1"), sb("neuf"))], None).unwrap();
            a.cmd_srem(b"c:s0", &[sb("m0-1")]).unwrap();
            a.cmd_zadd(sb("c:z0"), &[(-1.0, sb("zm0-5"))], None).unwrap();
            a.cmd_lset(b"c:l0", 3, sb("neuf")).unwrap();
            a.cmd_setbit(b"c:b0", 3, false).unwrap();
            for t in ["h", "s", "z", "l", "b"] {
                a.del(format!("c:{t}1").as_bytes());
            }
            a.set(sb("k1:1"), Value::from_str("neuf"));
        }
    })
}

/// Une longueur aberrante dans un petit fichier est refusée sans réserver sa taille.
#[test]
fn absurd_length_does_not_allocate() {
    let mut art = OxidArt::new();
    let mut f = Vec::new();
    drop(art.save_start(&mut f));
    art.finish_save();
    f.extend_from_slice(&[crate::save::format::T_STRING, 0, 1, b'k']);
    radixox_lib::varint::put_varint(&mut f, 1 << 30);
    f.extend_from_slice(&[7; 100]);
    let peak = |k: &str| -> u64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        s.lines().find_map(|l| l.strip_prefix(k)).unwrap().trim().trim_end_matches(" kB").parse().unwrap()
    };
    let mut back = OxidArt::new();
    let before = peak("VmHWM:");
    assert!(back.load_file(&f[..]).is_err());
    assert!(peak("VmHWM:") - before < 256 << 10, "mémoire touchée pour une longueur aberrante");
}

/// Dumps abîmés (octets changés, tronqués, morceaux dupliqués ou déplacés), une fois sur
/// deux avec un crc recalculé : refusés sans panique, ou arbre cohérent. `SAVE_FUZZ` tirages.
#[test]
fn damaged_dumps_never_panic() {
    /// Dit le tirage en cours si le chargeur panique.
    struct Tell(u64);
    impl Drop for Tell {
        fn drop(&mut self) {
            if std::thread::panicking() {
                eprintln!("tirage {}", self.0);
            }
        }
    }
    let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let raw = small_file_with_everything();
    let zst = {
        let (mut z, mut out) = (crate::compress::ZstdStream::new(3), Vec::new());
        assert_eq!(z.compress(&raw, &mut out, Duration::MAX), raw.len());
        while !z.finish(&mut out, Duration::MAX) {}
        out
    };
    let (mut ok, n) = (0, env("SAVE_FUZZ", 3_000));
    let first = env("SAVE_SEED", 1);
    for i in first..first + n {
        let mut rng = Rng(i.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        // fichier brut, compressé, ou flux sans pied (ni crc ni condensé : souvent accepté)
        let form = rng.below(4);
        const FOOT: usize = crate::save::format::FOOTER_LEN;
        let good = match form {
            0 => &zst[..],
            1 => &raw[..raw.len() - FOOT],
            _ => &raw[..],
        };
        let mut f = good.to_vec();
        let at = |rng: &mut Rng, f: &Vec<u8>| rng.below(f.len() as u64) as usize;
        for _ in 0..1 + rng.below(3) {
            let (a, b) = (at(&mut rng, &f), at(&mut rng, &f));
            match rng.below(6) {
                0 => f[a] ^= 1 << rng.below(8),
                1 => f[a] = [0, 1, 0x7f, 0x80, 0xfe, 0xff][rng.below(6) as usize],
                2 => f.truncate(a.max(1)),
                3 => {
                    let part = f[a..(a + rng.below(200) as usize).min(f.len())].to_vec();
                    f.splice(b..b, part);
                }
                4 => drop(f.drain(a..(a + rng.below(40) as usize).min(f.len()))),
                _ => f[a] = rng.next() as u8,
            }
            if f.is_empty() {
                f.push(0);
            }
        }
        if form > 1 && rng.below(2) == 0 && f.len() > FOOT {
            let body = f.len() - FOOT;
            f[body + 4..].copy_from_slice(&good[good.len() - FOOT + 4..]);
            let crc = crc32fast::hash(&f[..body]);
            f[body..body + 4].copy_from_slice(&crc.to_le_bytes());
        }
        let _tell = Tell(i);
        let mut back = OxidArt::new();
        back.set_now(1_000 + rng.below(40));
        let loaded = if form == 1 { back.load_dump(&f) } else { back.load_file(&f[..]) };
        if loaded.is_ok() {
            back.check();
            expected(&back);
            // l'arbre accepté sert : écritures, puis save et rechargement
            let mut detached = Vec::new();
            for _ in 0..rng.below(60) {
                let k = sb(["c:h0", "c:s0", "c:z0", "c:l0", "c:b0", "petit", "petits", "k1:1"][rng.below(8) as usize]);
                match rng.below(9) {
                    0 => drop(back.cmd_hset(&k, &[(sb("f1"), sb("w"))], None)),
                    1 => drop(back.cmd_srem(&k, &[sb("m0-2")])),
                    2 => drop(back.cmd_zadd(k, &[(2.0, sb("zm0-9"))], None)),
                    3 => drop(back.cmd_lpop(&k, crate::lcommand::End::Left, 1 + rng.below(40))),
                    4 => drop(back.cmd_setbit(&k, rng.below(2_000) as u32, false)),
                    5 => drop(back.cmd_zpop(&k, false, 1 + rng.below(40))),
                    6 => drop(back.cmd_hdel(&k, &[sb("f"), sb("f3")])),
                    7 => drop(back.cmd_spop(&k, Some(b"3"))),
                    _ => diff_op(&mut back, &mut rng, &mut detached),
                }
            }
            let expect = expected(&back);
            assert!(decoded(&dump_of(&mut back)) == expect);
            detached.retain_mut(|d| !back.free_detached(d, usize::MAX));
            back.check();
            ok += 1;
        }
    }
    eprintln!("{ok} acceptés sur {n}");
}
