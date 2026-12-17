//! Espaces internes (ROOTS_DESIGN.md §3–4, étape 4) : listes et positions contre un oracle,
//! invisibles de `DBSIZE`, de l'éviction et de la save ; déplacés par le GC et le
//! compactage.

#[allow(unused_imports)]
use crate::prelude::*;
#[allow(unused_imports)]
use std::{dbg, eprintln, println};

use std::collections::BTreeMap;

use radixox_lib::shared_byte::SharedByte;

use crate::save::reference::{expected, save_all};
use crate::space::{ByConn, Channels, Patterns, SpaceVal, subs};
use crate::value::Value;
use crate::{Heat, OxidArt};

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
    SharedByte::from_slice(s)
}

/// Oracle : canal → entrées (ordre du bloc), et position de chaque (canal, entrée) dans
/// `ByConn` (clé `entrée BE · canal`).
#[derive(Default)]
struct Oracle {
    lists: BTreeMap<Vec<u8>, Vec<u64>>,
}

fn by_key(e: u64, ch: &[u8]) -> Vec<u8> {
    let mut k = e.to_be_bytes().to_vec();
    k.extend_from_slice(ch);
    k
}

fn subscribe(art: &mut OxidArt, o: &mut Oracle, ch: &[u8], e: u64) {
    if art.pos_get::<ByConn>(&by_key(e, ch)).is_some() {
        return;
    }
    let pos = art.subs_push::<Channels>(ch, e);
    art.pos_set::<ByConn>(&by_key(e, ch), pos);
    let l = o.lists.entry(ch.to_vec()).or_default();
    assert_eq!(pos as usize, l.len());
    l.push(e);
}

fn unsubscribe(art: &mut OxidArt, o: &mut Oracle, ch: &[u8], e: u64) {
    let k = by_key(e, ch);
    let Some(pos) = art.pos_get::<ByConn>(&k) else { return };
    if let Some(moved) = art.subs_swap_remove::<Channels>(ch, pos) {
        art.pos_set::<ByConn>(&by_key(moved, ch), pos);
    }
    assert!(art.space_del::<ByConn>(&k));
    let l = o.lists.get_mut(ch).unwrap();
    l.swap_remove(pos as usize);
    if l.is_empty() {
        o.lists.remove(ch);
    }
}

fn verify(art: &OxidArt, o: &Oracle) {
    let mut seen = BTreeMap::new();
    art.space_walk::<Channels>(b"", |k, v| {
        let SpaceVal::Subs(s) = v else { panic!("pas une liste") };
        seen.insert(k.to_vec(), s.to_vec());
    });
    assert_eq!(seen, o.lists);
    for (ch, l) in &o.lists {
        assert_eq!(art.subs_get::<Channels>(ch), &l[..]);
        for (i, &e) in l.iter().enumerate() {
            assert_eq!(art.pos_get::<ByConn>(&by_key(e, ch)), Some(i as u32), "position de {e} dans {}", ch.escape_ascii());
        }
    }
    let n_pos: usize = o.lists.values().map(|l| l.len()).sum();
    let mut n = 0;
    art.space_walk::<ByConn>(b"", |_, _| n += 1);
    assert_eq!(n, n_pos);
}

#[test]
fn subs_caps_follow_classes() {
    assert_eq!(&subs::caps()[..8], &[2, 4, 8, 12, 16, 24, 36, 54]);
}

#[test]
fn internal_spaces_match_oracle_and_stay_out_of_keys() {
    let mut rng = Rng(0xC0FF_EE11_D00D_F00D);
    let mut art = OxidArt::new();
    for i in 0..300 {
        art.set(sb(&format!("key:{i}")), Value::String(sb("v")));
    }
    let n_keys = art.len();
    let mut o = Oracle::default();
    let channels: Vec<Vec<u8>> = (0..40)
        .map(|i| match i % 4 {
            0 => format!("news:{i}").into_bytes(),
            1 => format!("news:{i}:sport").into_bytes(),
            2 => format!("n{i}").into_bytes(),
            _ => vec![b'x'; 1 + i as usize],
        })
        .collect();
    for step in 0..20_000 {
        let ch = &channels[rng.below(channels.len() as u64) as usize];
        // peu d'entrées par canal au début, beaucoup ensuite : petite et grande forme
        let e = rng.below(if step < 10_000 { 8 } else { 3000 });
        if rng.below(3) < 2 {
            subscribe(&mut art, &mut o, ch, e);
        } else {
            unsubscribe(&mut art, &mut o, ch, e);
        }
        if step % 2000 == 1999 {
            verify(&art, &o);
            art.check();
        }
    }
    verify(&art, &o);
    assert_eq!(art.len(), n_keys, "DBSIZE ne voit pas les espaces internes");
    assert!(art.get(b"news:1").is_none(), "un canal n'est pas une clé");
    // GC complet et compactage : listes et nœuds internes déplacés, contenu identique
    art.gc_full_pass();
    radixox_lib::pool::verify_census(&art.gc_census()).expect("recensement du pool");
    for ch in channels.iter().step_by(2) {
        let l = o.lists.get(ch).cloned().unwrap_or_default();
        for e in l {
            unsubscribe(&mut art, &mut o, ch, e);
        }
    }
    if let Some(mut c) = art.compact_want(true) {
        while art.compact_step(&mut c, 64).is_none() {}
    }
    art.check();
    verify(&art, &o);
    // tout retirer : les racines internes redeviennent vides
    for (ch, l) in o.lists.clone() {
        for e in l {
            unsubscribe(&mut art, &mut o, &ch, e);
        }
    }
    assert!(art.space_is_empty::<Channels>() && art.space_is_empty::<ByConn>());
    assert!(!art.space_is_empty::<crate::space::Keys>());
    art.check();
}

#[test]
fn space_walk_prefix_and_glob() {
    let mut art = OxidArt::new();
    for k in ["a", "ab", "abc", "b", "news:1", "news:2", "news:10"] {
        art.pos_set::<Patterns>(k.as_bytes(), k.len() as u32);
    }
    let mut got = Vec::new();
    art.space_walk::<Patterns>(b"ab", |k, _| got.push(k.to_vec()));
    assert_eq!(got, [b"ab".to_vec(), b"abc".to_vec()]);
    got.clear();
    art.space_walk::<Patterns>(b"abc", |k, v| {
        assert!(matches!(v, SpaceVal::Pos(3)));
        got.push(k.to_vec());
    });
    assert_eq!(got, [b"abc".to_vec()]);
    got.clear();
    art.space_glob::<Patterns>(b"news:?", |k, _| got.push(k.to_vec())).unwrap();
    got.sort();
    assert_eq!(got, [b"news:1".to_vec(), b"news:2".to_vec()]);
    assert!(art.getn_glob(b"*").unwrap().is_empty(), "KEYS * ne voit pas les espaces internes");
}

#[test]
fn eviction_never_touches_internal_spaces() {
    let mut art = OxidArt::new();
    for i in 0..200u64 {
        art.subs_push::<Channels>(format!("ch:{i}").as_bytes(), i);
        art.pos_set::<ByConn>(format!("c:{i}").as_bytes(), i as u32);
    }
    let mut evicted = Vec::new();
    for _ in 0..10 {
        let st = art.evict_for_memory(false, false, Heat::None, 10_000, usize::MAX, &mut |k| evicted.push(k.to_vec()));
        assert_eq!(st.evicted, 0);
    }
    assert!(evicted.is_empty());
    art.set(sb("k"), Value::String(sb("v")));
    let st = art.evict_for_memory(false, false, Heat::None, 10_000, usize::MAX, &mut |k| evicted.push(k.to_vec()));
    assert_eq!(st.evicted, 1);
    assert_eq!(evicted, [b"k".to_vec()]);
    assert_eq!(art.subs_get::<Channels>(b"ch:7"), &[7]);
    art.check();
}

/// Mutations des espaces internes pendant une save : le dump ne contient que les clés de
/// T0, aucune image n'est capturée pour un nœud interne, et un slot interne libéré puis
/// repris par une clé ne fausse pas la vue T0.
#[test]
fn save_ignores_internal_spaces() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut art = OxidArt::new();
    art.set_now(1_000);
    let mut o = Oracle::default();
    for i in 0..2000u64 {
        subscribe(&mut art, &mut o, format!("chan:{}", i % 97).as_bytes(), i);
        art.set(sb(&format!("key:{i}")), Value::String(sb("valeur")));
    }
    let expect = expected(&art);
    let mut i = 0u64;
    let got = save_all(&mut art, || 8, |a| {
        for _ in 0..20 {
            i += 1;
            let ch = format!("chan:{}", rng.below(97));
            let e = rng.below(2000);
            if rng.below(2) == 0 {
                subscribe(a, &mut o, ch.as_bytes(), e);
            } else {
                unsubscribe(a, &mut o, ch.as_bytes(), e);
            }
            // des clés neuves reprennent les slots libérés par l'espace interne
            a.set(sb(&format!("new:{i}")), Value::String(sb("x")));
            // seule la racine des clés (pas finie par le parcours) peut être vidée
            assert!(a.save.stats.captures <= 1, "nœud interne vidé");
        }
    });
    assert_eq!(got, expect);
    verify(&art, &o);
    art.check();
}

/// Descente de motifs (ROOTS_DESIGN.md §5.4) contre `glob_match` sur tous les motifs :
/// motifs aléatoires sur un petit alphabet (chemins compressés partagés, spéciaux au milieu
/// des chemins, en radix et en suffixe), canaux aléatoires (y compris des spéciaux).
#[test]
fn pattern_descent_matches_glob_on_all_patterns() {
    use crate::regex::glob_match;
    let alpha = b"ab:*?[]\\-c";
    let mut rng = Rng(0xA5A5_5A5A_1234_4321);
    for round in 0..40 {
        let mut art = OxidArt::new();
        let mut pats: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        for i in 0..(20 + rng.below(200)) {
            let len = rng.below(9) as usize;
            let mut p: Vec<u8> = (0..len).map(|_| alpha[rng.below(alpha.len() as u64) as usize]).collect();
            // des préfixes communs littéraux, et des « préfixe + * »
            if rng.below(3) == 0 {
                p.splice(0..0, b"user:".iter().copied());
            }
            if rng.below(4) == 0 {
                p.push(b'*');
            }
            if !pats.contains_key(&p) {
                art.subs_push::<Patterns>(&p, i);
                pats.insert(p, i);
            }
        }
        art.check();
        for _ in 0..300 {
            let len = rng.below(12) as usize;
            let mut ch: Vec<u8> = (0..len).map(|_| alpha[rng.below(alpha.len() as u64) as usize]).collect();
            if rng.below(2) == 0 {
                ch.splice(0..0, b"user:".iter().copied());
            }
            let mut got = Vec::new();
            art.patterns_matching(&ch, |p, l| {
                assert_eq!(l, &[pats[p]]);
                got.push(p.to_vec());
            });
            got.sort();
            let n = got.len();
            got.dedup();
            assert_eq!(n, got.len(), "motif livré deux fois");
            let want: Vec<Vec<u8>> = pats.keys().filter(|p| glob_match(p, &ch)).cloned().collect();
            assert_eq!(got, want, "round {round}, canal {}", ch.escape_ascii());
        }
    }
}

#[test]
fn pattern_special_is_never_a_literal() {
    let mut art = OxidArt::new();
    for p in ["a[b]", "news.*", "user:*", "user:?", "user:1", "h\\*llo", "*"] {
        art.subs_push::<Patterns>(p.as_bytes(), 0);
    }
    let matching = |art: &OxidArt, ch: &str| {
        let mut v = Vec::new();
        art.patterns_matching(ch.as_bytes(), |p, _| v.push(String::from_utf8(p.to_vec()).unwrap()));
        v.sort();
        v
    };
    assert_eq!(matching(&art, "a[b]"), ["*"]);
    assert_eq!(matching(&art, "ab"), ["*", "a[b]"]);
    assert_eq!(matching(&art, "user:1"), ["*", "user:*", "user:1", "user:?"]);
    assert_eq!(matching(&art, "user:12"), ["*", "user:*"]);
    assert_eq!(matching(&art, "h*llo"), ["*", "h\\*llo"]);
    assert_eq!(matching(&art, "hello"), ["*"]);
    assert_eq!(matching(&art, ""), ["*"]);
}
