//! Fuzz de l'arbre contre un modèle, avec tout ce qui déplace ou libère des octets entre
//! deux commandes : passes du GC (complètes, par tranches, éviction par blocs), compactage
//! des cinq slabs, libérations par tranches, saves et leur vidage différé, pages prêtées.
//! `RADIXOX_FUZZ_SEED` / `RADIXOX_FUZZ_OPS` : graine et longueur.

#[allow(unused_imports)]
use crate::prelude::*;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use radixox_lib::cmd::ZRangeBy;
use radixox_lib::pool;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::sys::Instant;

use crate::gc::{EvictMode, GcPass};
use crate::lcommand::End;
use crate::save::reference::{Entries, decoded, expected};
use crate::value::Value;
use crate::{Detached, OxidArt};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }
}

type B = Vec<u8>;

#[derive(Clone, Debug, PartialEq)]
enum M {
    Str(B),
    Hash(BTreeMap<B, B>),
    Set(BTreeSet<B>),
    ZSet(BTreeMap<B, i64>),
    List(VecDeque<B>),
    Bits(BTreeSet<u32>),
}

/// Motif : chaque octet dépend de la valeur entière et de sa place.
fn bytes(rng: &mut Rng) -> B {
    let n = match rng.below(40) {
        0..=9 => rng.below(8),
        10..=27 => 8 + rng.below(120),
        28..=36 => 100 + rng.below(3000),
        37 => 16_300 + rng.below(120),
        38 => 2040 + rng.below(20),
        _ => 1000 + rng.below(70_000),
    } as usize;
    let mut s = Rng(rng.next() | 1);
    (0..n).map(|_| b'a' + (s.next() >> 20) as u8 % 26).collect()
}

fn small(rng: &mut Rng) -> B {
    if rng.below(8) == 0 { bytes(rng) } else { format!("e{:0w$}", rng.below(3000), w = 1 + rng.below(12) as usize).into_bytes() }
}

fn key(rng: &mut Rng) -> B {
    match rng.below(5) {
        0 => format!("k{}", rng.below(3000)),
        1 => format!("user:{}", rng.below(400)),
        2 => format!("user:{}:un-suffixe-long-{}", rng.below(400), rng.below(3)),
        3 => format!("{:x}", rng.below(4000).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
        _ => format!("c{}", rng.below(40)),
    }
    .into_bytes()
}

fn sb(b: &[u8]) -> SharedByte {
    SharedByte::from_slice(b)
}

/// Une passe de compactage en cours.
enum Compact {
    Node(crate::compact::Compaction),
    List(crate::list::compact::ListCompaction),
    Val(valart::ValCompaction),
    ZTree(crate::zset::btree::compact::ZCompaction),
    ZIndex(crate::zset::index::compact::ICompaction),
}

struct Fuzz {
    art: OxidArt,
    model: BTreeMap<B, M>,
    /// Valeurs tenues ailleurs (sorties, clients) : octets attendus.
    held: Vec<(SharedByte, B)>,
    detached: Vec<Detached>,
    gc: Option<GcPass>,
    compact: Option<Compact>,
    save: Option<(crate::save::SaveCursor, Vec<u8>, Entries)>,
    draining: bool,
    lent: Vec<core::ptr::NonNull<u8>>,
    /// Déplacés par slab (nœuds, List, valart, B+tree, index), saves finies.
    moved: [u64; 5],
    saves: u64,
}

const PAGE: usize = 2 << 20;

impl Fuzz {
    fn cont(&self, k: &[u8]) -> Option<&M> {
        self.model.get(k)
    }

    fn hold(&mut self, got: &SharedByte, want: &[u8], n: u64) {
        assert_eq!(got.as_slice(), want);
        for _ in 0..n {
            self.held.push((got.clone(), want.to_vec()));
        }
    }

    /// Fenêtre AMAC comme `Exec::run` : descentes groupées, puis les commandes dans l'ordre
    /// avec leur indice (aucun travail de fond pendant ce temps).
    fn window(&mut self, rng: &mut Rng, spare: &mut OxidArt) {
        let n = 2 + rng.below(30) as usize;
        let few: Vec<B> = (0..1 + rng.below(6)).map(|_| key(rng)).collect();
        let keys: Vec<B> = (0..n).map(|_| if rng.below(2) == 0 { few[rng.below(few.len() as u64) as usize].clone() } else { key(rng) }).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let mut hints = vec![crate::Hint::NONE; n];
        self.art.amac_descend(&refs, 16, &mut hints);
        self.art.begin_window();
        for (k, &h) in keys.iter().zip(&hints) {
            if let Some(M::Str(v)) = self.model.get(k)
                && rng.below(2) == 0
            {
                match self.art.get_hinted(k, h).and_then(|v| v.as_bytes()) {
                    Some(b) => assert_eq!(b.as_slice(), &v[..]),
                    None => panic!("chaîne absente"),
                }
                continue;
            }
            match rng.below(6) {
                0 => {
                    let v = bytes(rng);
                    self.art.set_cond_hinted(k, None, Value::String(sb(&v)), None, h);
                    self.model.insert(k.clone(), M::Str(v));
                }
                1 => assert_eq!(self.art.del_hinted(k, h), self.model.remove(k).is_some()),
                _ => {
                    // la commande travaille sur `self.art` : échangé avec l'arbre emprunté
                    core::mem::swap(&mut self.art, spare);
                    spare.with_hint(k, h, |a| {
                        core::mem::swap(&mut self.art, a);
                        self.command(rng, k.clone(), true);
                        core::mem::swap(&mut self.art, a);
                    });
                    core::mem::swap(&mut self.art, spare);
                }
            }
        }
        self.art.end_window();
    }

    fn command(&mut self, rng: &mut Rng, k: B, in_window: bool) {
        // RENAME, UNLINK et FLUSHDB passent hors fenêtre
        match rng.below(if in_window { 29 } else { 34 }) {
            0..=8 => {
                let v = bytes(rng);
                self.art.set(sb(&k), Value::String(sb(&v)));
                self.model.insert(k, M::Str(v));
            }
            // valeur partagée avec un client ou une autre clé
            9 if !self.held.is_empty() => {
                let i = rng.below(self.held.len() as u64) as usize;
                let (b, v) = (self.held[i].0.clone(), self.held[i].1.clone());
                self.art.set(sb(&k), Value::String(b));
                self.model.insert(k, M::Str(v));
            }
            9..=12 => {
                assert_eq!(self.art.del(&k), self.model.remove(&k).is_some());
            }
            13..=14 => {
                if let Some(M::Str(v)) = self.cont(&k) {
                    let v = v.clone();
                    let Some(Value::String(b)) = self.art.get(&k) else { panic!("absente") };
                    let n = if rng.below(6) == 0 { 126 + rng.below(6) } else { rng.below(3) };
                    self.hold(&b, &v, n);
                } else if !self.model.contains_key(&k) {
                    assert!(self.art.get(&k).is_none());
                }
            }
            15..=17 => {
                let pairs: Vec<(B, B)> = (0..1 + rng.below(20)).map(|_| (small(rng), small(rng))).collect();
                let r = self.art.cmd_hset(&k, &pairs, None);
                match self.model.entry(k).or_insert_with(|| M::Hash(BTreeMap::new())) {
                    M::Hash(h) => {
                        r.unwrap();
                        h.extend(pairs);
                    }
                    _ => assert!(r.is_err()),
                }
            }
            18 => {
                if let Some(M::Hash(h)) = self.model.get_mut(&k) {
                    let gone: Vec<B> = h.keys().filter(|_| rng.below(3) == 0).cloned().collect();
                    if !gone.is_empty() {
                        assert_eq!(self.art.cmd_hdel(&k, &gone).unwrap() as usize, gone.len());
                        gone.iter().for_each(|f| drop(h.remove(f)));
                        if h.is_empty() {
                            self.model.remove(&k);
                        }
                    }
                }
            }
            19 => {
                let ms: Vec<SharedByte> = (0..1 + rng.below(30)).map(|_| sb(&small(rng))).collect();
                let r = self.art.cmd_sadd(&k, &ms, None);
                match self.model.entry(k).or_insert_with(|| M::Set(BTreeSet::new())) {
                    M::Set(s) => {
                        r.unwrap();
                        s.extend(ms.iter().map(|m| m.to_vec()));
                    }
                    _ => assert!(r.is_err()),
                }
            }
            20 => {
                if let Some(M::Set(s)) = self.model.get_mut(&k) {
                    let gone: Vec<B> = s.iter().filter(|_| rng.below(3) == 0).cloned().collect();
                    if !gone.is_empty() {
                        assert_eq!(self.art.cmd_srem(&k, &gone).unwrap() as usize, gone.len());
                        gone.iter().for_each(|f| drop(s.remove(f)));
                        if s.is_empty() {
                            self.model.remove(&k);
                        }
                    }
                }
            }
            21..=22 => {
                let n = if rng.below(4) == 0 { 700 } else { 30 };
                let ms: Vec<(f64, B)> = (0..1 + rng.below(n)).map(|_| (rng.below(500) as f64, small(rng))).collect();
                let r = self.art.cmd_zadd(sb(&k), &ms, None);
                match self.model.entry(k).or_insert_with(|| M::ZSet(BTreeMap::new())) {
                    M::ZSet(z) => {
                        r.unwrap();
                        z.extend(ms.into_iter().map(|(s, m)| (m, s as i64)));
                    }
                    _ => assert!(r.is_err()),
                }
            }
            23 => {
                if let Some(M::ZSet(z)) = self.model.get_mut(&k) {
                    let mut order: Vec<(i64, B)> = z.iter().map(|(m, s)| (*s, m.clone())).collect();
                    order.sort();
                    let lo = rng.below(order.len() as u64) as usize;
                    let hi = lo + 1 + rng.below((order.len() - lo) as u64) as usize;
                    let n = self.art.cmd_zremrange(&k, ZRangeBy::Rank(lo as i64, hi as i64 - 1)).unwrap();
                    assert_eq!(n as usize, hi - lo);
                    order[lo..hi].iter().for_each(|(_, m)| drop(z.remove(m)));
                    if z.is_empty() {
                        self.model.remove(&k);
                    }
                }
            }
            24 => {
                if let Some(M::ZSet(z)) = self.model.get_mut(&k) {
                    let gone: Vec<B> = z.keys().filter(|_| rng.below(4) == 0).cloned().collect();
                    if !gone.is_empty() {
                        assert_eq!(self.art.cmd_zrem(&k, &gone).unwrap() as usize, gone.len());
                        gone.iter().for_each(|f| drop(z.remove(f)));
                        if z.is_empty() {
                            self.model.remove(&k);
                        }
                    }
                }
            }
            25..=26 => {
                let n = if rng.below(4) == 0 { 900 } else { 40 };
                let front = rng.below(2) == 0;
                let vs: Vec<SharedByte> = (0..1 + rng.below(n)).map(|_| sb(&small(rng))).collect();
                let r = self.art.cmd_lpush(&k, if front { End::Left } else { End::Right }, &vs, false);
                match self.model.entry(k).or_insert_with(|| M::List(VecDeque::new())) {
                    M::List(l) => {
                        r.unwrap();
                        for v in &vs {
                            if front { l.push_front(v.to_vec()) } else { l.push_back(v.to_vec()) }
                        }
                    }
                    _ => assert!(r.is_err()),
                }
            }
            27 => {
                if let Some(M::List(l)) = self.model.get_mut(&k) {
                    let n = l.len() as u64;
                    match rng.below(4) {
                        0 => {
                            let (a, b) = (rng.below(n), rng.below(n / 2 + 1));
                            self.art.cmd_ltrim(&k, a as i64, -(b as i64) - 1).unwrap();
                            let end = (n - b) as usize;
                            *l = l.iter().take(end).skip(a as usize).cloned().collect();
                        }
                        1 => {
                            let got = self.art.cmd_lpop(&k, End::Left, 1 + n / 3).unwrap().unwrap();
                            for g in got {
                                assert_eq!(g.as_slice(), &l.pop_front().unwrap()[..]);
                            }
                        }
                        2 => {
                            let v = l[rng.below(n) as usize].clone();
                            self.art.cmd_lrem(&k, 0, &v).unwrap();
                            l.retain(|x| *x != v);
                        }
                        _ => {
                            let (i, v) = (rng.below(n), small(rng));
                            let pivot = l[i as usize].clone();
                            let at = l.iter().position(|x| *x == pivot).unwrap();
                            self.art.cmd_linsert(&k, true, &pivot, sb(&v)).unwrap();
                            l.insert(at + 1, v);
                        }
                    }
                    if l.is_empty() {
                        self.model.remove(&k);
                    }
                }
            }
            28 => {
                for _ in 0..1 + rng.below(200) {
                    let span = if rng.below(2) == 0 { 5000 } else { 1 << 24 };
                    let off = rng.below(span) as u32;
                    let on = rng.below(4) != 0;
                    let r = self.art.cmd_setbit(&k, off, on);
                    match self.model.get_mut(&k) {
                        Some(M::Bits(s)) => {
                            let was = if on { !s.insert(off) } else { s.remove(&off) };
                            assert_eq!(r.unwrap(), was);
                            if s.is_empty() {
                                self.model.remove(&k);
                            }
                        }
                        Some(_) => assert!(r.is_err()),
                        None if on => {
                            assert!(!r.unwrap());
                            self.model.insert(k.clone(), M::Bits(BTreeSet::from([off])));
                        }
                        None => assert!(!r.unwrap()),
                    }
                }
            }
            29..=30 => {
                let d = key(rng);
                let r = self.art.rename(&k, &d, false);
                assert_eq!(r.is_some(), self.model.contains_key(&k));
                if let Some(v) = self.model.remove(&k) {
                    self.model.insert(d, v);
                }
            }
            // UNLINK d'un préfixe
            31 if rng.below(4) == 0 => {
                let p = &k[..k.len().min(2 + rng.below(6) as usize)];
                if rng.below(2) == 0 {
                    // version d'un coup : pendant une save, la libération attend `drain_deferred`
                    self.art.deln(p);
                    self.draining |= self.save.is_some();
                    self.model.retain(|x, _| !x.starts_with(p));
                    return;
                }
                let mut d = Detached::default();
                self.art.detach_prefix(p, &mut d);
                self.detached.push(d);
                self.model.retain(|x, _| !x.starts_with(p));
            }
            32 if rng.below(60) == 0 => {
                let mut d = Detached::default();
                self.art.detach_all(&mut d);
                self.detached.push(d);
                self.model.clear();
            }
            _ => {
                let n = rng.below(40).min(self.held.len() as u64);
                for _ in 0..n {
                    let i = rng.below(self.held.len() as u64) as usize;
                    let (b, v) = self.held.swap_remove(i);
                    assert_eq!(b.as_slice(), &v[..], "valeur tenue");
                }
            }
        }
    }

    /// Ce que la boucle du serveur fait entre deux fenêtres, avec les mêmes exclusions.
    fn background(&mut self, rng: &mut Rng) {
        match rng.below(20) {
            0..=2 => {
                if let Some(g) = self.gc.as_mut() {
                    let art = &mut self.art;
                    let model = &mut self.model;
                    let mut on_key = |k: &[u8]| drop(model.remove(k).expect("évincée inconnue"));
                    if g.step_evict(art, 1 + rng.below(3000) as u32, 1 + rng.below(1 << 20) as usize, core::time::Duration::MAX, &mut on_key) {
                        self.gc = None;
                        pool::gc_end_pass(Instant::now());
                    }
                } else {
                    let mark = match rng.below(6) {
                        0 => pool::Mark::All,
                        1 => pool::Mark::Pages,
                        2 => pool::Mark::Evict(1 + rng.below(20) as u32),
                        _ => pool::Mark::Blocks(0.95),
                    };
                    if pool::gc_begin(mark, Instant::now()) > 0 {
                        self.gc = Some(match mark {
                            pool::Mark::Evict(_) => GcPass::new_evict(EvictMode {
                                volatile: false,
                                heat: crate::Heat::None,
                                keep_budget: 1 << 20,
                                evict_budget: rng.below(1 << 20) as usize,
                            }),
                            _ => GcPass::new(),
                        });
                    }
                }
            }
            3..=8 => self.compact(rng),
            9..=11 => {
                self.art.zset_free_step(1 + rng.below(3000) as u32);
            }
            12..=13 if self.save.is_none() => {
                if let Some(mut d) = self.detached.pop()
                    && !self.art.free_detached(&mut d, 1 + rng.below(500) as usize)
                {
                    self.detached.push(d);
                }
            }
            14..=16 => match self.save.take() {
                None if self.draining => self.draining = !self.art.drain_deferred(1 + rng.below(200) as u32),
                None if rng.below(12) == 0 => {
                    let want = expected(&self.art);
                    let mut out = Vec::new();
                    let cur = self.art.save_start(&mut out);
                    self.save = Some((cur, out, want));
                }
                None => {}
                Some((mut cur, mut out, want)) => {
                    if self.art.save_step(&mut cur, &mut out, 1 + rng.below(3000) as u32) {
                        self.art.end_save();
                        self.draining = true;
                        self.saves += 1;
                        assert!(decoded(&out) == want, "dump != T0");
                    } else {
                        self.save = Some((cur, out, want));
                    }
                }
            },
            17 => {
                if self.lent.len() < 3
                    && let Some(mut p) = pool::lend_page()
                {
                    // un prêt appartient à l'emprunteur : écrit en entier
                    unsafe { core::slice::from_raw_parts_mut(p.as_mut(), PAGE) }.fill(0xA5);
                    self.lent.push(p);
                } else if let Some(p) = self.lent.pop() {
                    assert!(unsafe { core::slice::from_raw_parts(p.as_ptr(), PAGE) }.iter().all(|&b| b == 0xA5), "page prêtée écrite");
                    unsafe { pool::take_back(p) };
                }
            }
            18 => {
                pool::release_now();
                radixox_lib::large::release_now();
            }
            _ => {
                self.art.trim_slabs();
                pool::recycle_sweep();
            }
        }
    }

    fn compact(&mut self, rng: &mut Rng) {
        // `Core::compact_allowed` : ni save, ni libération de sous-arbres en cours
        if self.save.is_some() || !self.detached.is_empty() {
            self.compact = None;
            return;
        }
        let budget = 1 + rng.below(400) as u32;
        let Some(c) = self.compact.as_mut() else {
            self.compact = match rng.below(5) {
                0 => self.art.compact_want(true).map(Compact::Node),
                1 => crate::list::compact::want(true).map(Compact::List),
                2 => {
                    self.art.valart_hint_repair(0, u32::MAX);
                    self.art.valart_compact_want(true).map(Compact::Val)
                }
                3 => crate::zset::btree::compact::want(true).map(Compact::ZTree),
                _ => crate::zset::index::compact::want(true).map(Compact::ZIndex),
            };
            return;
        };
        let done = match c {
            Compact::Node(c) => self.art.compact_step(c, budget).is_some(),
            Compact::List(c) => crate::list::compact::step(c, budget).is_some(),
            Compact::Val(c) => self.art.valart_compact_step(c, budget).is_some(),
            Compact::ZTree(c) => crate::zset::btree::compact::step(c, budget).is_some(),
            Compact::ZIndex(c) => crate::zset::index::compact::step(c, budget).is_some(),
        };
        if done {
            let (i, n) = match c {
                Compact::Node(c) => (0, c.moved),
                Compact::List(c) => (1, c.moved),
                Compact::Val(c) => (2, c.moved),
                Compact::ZTree(c) => (3, c.moved),
                Compact::ZIndex(c) => (4, c.moved),
            };
            self.moved[i] += n;
            self.compact = None;
        }
    }

    fn verify_key(&mut self, k: &[u8]) {
        let m = self.model.get(k).cloned();
        let art = &mut self.art;
        match m {
            None => assert!(art.get(k).is_none(), "clé supprimée présente"),
            Some(M::Str(v)) => assert_eq!(art.get(k).and_then(|v| v.as_bytes()).expect("chaîne").as_slice(), &v[..]),
            Some(M::Hash(h)) => {
                let got = art.cmd_hgetall(k).unwrap();
                let got: BTreeMap<B, B> = got.chunks(2).map(|c| (c[0].to_vec(), c[1].to_vec())).collect();
                assert!(got == h, "hash");
                for f in h.keys().take(5) {
                    assert_eq!(art.cmd_hget(k, f).unwrap().unwrap().as_slice(), &h[f][..]);
                }
            }
            Some(M::Set(s)) => {
                let got: BTreeSet<B> = art.cmd_smembers(k).unwrap().iter().map(|m| m.to_vec()).collect();
                assert!(got == s, "set");
            }
            Some(M::ZSet(z)) => {
                let got: Vec<B> = art.cmd_zrange(k, 0, -1, false).unwrap().iter().map(|m| m.to_vec()).collect();
                let mut want: Vec<(i64, &B)> = z.iter().map(|(m, s)| (*s, m)).collect();
                want.sort();
                assert!(got.iter().eq(want.iter().map(|w| w.1)), "zset");
                for (m, s) in z.iter().take(20) {
                    assert_eq!(art.cmd_zscore(k, m).unwrap(), Some(*s as f64));
                }
            }
            Some(M::List(l)) => {
                let got = art.cmd_lrange(k, 0, -1).unwrap();
                assert!(got.iter().map(|v| v.as_slice()).eq(l.iter().map(|v| &v[..])), "list");
            }
            Some(M::Bits(b)) => {
                let Some(Value::Bitset(got)) = art.get(k) else { panic!("bitset") };
                assert!(got.iter().copied().eq(b.iter().copied()), "bitset");
            }
        }
    }

    fn verify_all(&mut self) {
        for (b, v) in &self.held {
            assert_eq!(b.as_slice(), &v[..], "valeur tenue");
        }
        let keys: Vec<B> = self.model.keys().cloned().collect();
        for k in &keys {
            self.verify_key(k);
        }
        // les clés d'un préfixe détaché comptent jusqu'à leur libération
        if self.detached.is_empty() {
            assert_eq!(self.art.len(), keys.len());
        }
        if self.save.is_none() && self.detached.is_empty() && !self.draining {
            self.art.check();
        }
        let census = self.art.gc_census();
        let mut at: Vec<_> = census.iter().map(|&(a, n)| (a, a + n)).collect();
        // deux détenteurs d'un même objet : même adresse, permis ; recouvrement : jamais
        at.sort();
        at.dedup();
        for w in at.windows(2) {
            assert!(w[0].1 <= w[1].0, "objets qui se recouvrent : {:x?}", w);
        }
        radixox_lib::handle::verify().unwrap();
    }

    fn finish(&mut self) {
        while let Some(mut save) = self.save.take() {
            while !self.art.save_step(&mut save.0, &mut save.1, 5000) {}
            self.art.end_save();
            assert!(decoded(&save.1) == save.2, "dump != T0");
        }
        while !self.art.drain_deferred(5000) {}
        self.draining = false;
        for mut d in core::mem::take(&mut self.detached) {
            while !self.art.free_detached(&mut d, 5000) {}
        }
        while self.art.zset_free_step(1 << 20) {}
        for p in self.lent.drain(..) {
            unsafe { pool::take_back(p) };
        }
        self.verify_all();
        self.held.clear();
        assert_eq!(radixox_lib::shared_byte::rc_overflow_stats().0, 0, "compteurs débordés restants");
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[test]
fn moves_and_frees_between_commands_keep_the_model() {
    let seed = env("RADIXOX_FUZZ_SEED", 1);
    let ops = env("RADIXOX_FUZZ_OPS", 10_000);
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let live0 = pool::live_bytes();
    if seed % 2 == 0 {
        // table de réemploi bornée comme sous `maxmemory`
        pool::set_recycle_budget(256 << 20);
    }
    let mut f = Fuzz {
        art: OxidArt::new(),
        model: BTreeMap::new(),
        held: Vec::new(),
        detached: Vec::new(),
        gc: None,
        compact: None,
        save: None,
        draining: false,
        lent: Vec::new(),
        moved: [0; 5],
        saves: 0,
    };
    f.art.set_now(1_000);
    let mut spare = OxidArt::new();
    spare.set_now(1_000);
    for i in 0..ops {
        if rng.below(8) == 0 {
            f.window(&mut rng, &mut spare);
        } else {
            let k = key(&mut rng);
            f.command(&mut rng, k, false);
        }
        while rng.below(3) == 0 {
            f.background(&mut rng);
        }
        if i % 16 == 0 {
            let k = key(&mut rng);
            f.verify_key(&k);
        }
        if i % 8192 == 0 {
            f.verify_all();
        }
    }
    f.finish();
    std::println!("déplacés {:?}, saves {}, {:?}, {:?}", f.moved, f.saves, pool::gc_stats(), pool::recycle_stats());
    if ops >= 60_000 {
        assert!(f.moved.iter().all(|&n| n > 0) && f.saves > 0, "déplacés {:?}, saves {}", f.moved, f.saves);
    }
    drop(f.art);
    drop(spare);
    while crate::list::lazy::step(1 << 20) | crate::zset::lazy::step(1 << 20) {}
    assert_eq!(pool::live_bytes(), live0, "octets du pool perdus");
}

/// Un sous-arbre détaché par `deln` pendant une save n'est libéré qu'après elle, par
/// tranches, et y est désigné par des idx de nœuds : aucun compactage des nœuds entre-temps.
#[test]
fn no_node_compaction_while_a_save_left_subtrees_to_free() {
    let mut art = OxidArt::new();
    for i in 0..400 {
        art.set(sb(format!("a:{i:03}").as_bytes()), Value::String(sb(b"garde")));
    }
    for i in 0..400 {
        art.set(sb(format!("c:{i:03}").as_bytes()), Value::String(sb(format!("valeur-{i}").as_bytes())));
    }
    // en dernier : en haut de la slab, au-dessus des trous
    for i in 0..400 {
        art.set(sb(format!("b:{i:03}").as_bytes()), Value::String(sb(b"detache")));
    }
    art.begin_save();
    assert_eq!(art.deln(b"b:"), 400);
    art.end_save();
    for i in 0..400 {
        art.del(format!("a:{i:03}").as_bytes());
    }
    if let Some(mut c) = art.compact_want(true) {
        while art.compact_step(&mut c, 64).is_none() {}
    }
    while !art.drain_deferred(16) {}
    art.check();
    for i in 0..400 {
        let v = art.get(format!("c:{i:03}").as_bytes()).and_then(|v| v.as_bytes());
        assert_eq!(v.as_ref().map(|v| v.to_vec()), Some(format!("valeur-{i}").into_bytes()));
    }
}
