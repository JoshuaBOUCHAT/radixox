//! Primitives des commandes de clés et de strings du lot 1 (COMMANDS_PLAN.md §3) :
//! valeur string avec son échéance, écriture qui garde le TTL, échéance absolue sous
//! condition (EXPIRE NX|XX|GT|LT, EXPIREAT), RENAME qui déplace la valeur (la poignée
//! d'un Hash, d'un Set, d'un ZSet ou d'une List passe telle quelle : rien n'est copié),
//! RANDOMKEY. Toutes les mutations passent par `set_raw` / `remove_loc` /
//! `set_loc_exp` (barrière de save).

#[allow(unused_imports)]
use crate::prelude::*;
use radixox_lib::shared_byte::SharedByte;

use crate::node::EntryRef;
use crate::value::{RawVal, RedisType, Tag, Value};
use crate::{OxidArt, expired};

pub use radixox_lib::cmd::ExpireCond;

/// La clé n'existe pas (ou plus : expirée).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoSuchKey;

impl OxidArt {
    /// Valeur string vivante de `key` (entier rendu en décimal) et son échéance.
    /// `Err` : la clé tient un autre type.
    pub fn get_str_exp(&mut self, key: &[u8]) -> Result<Option<(SharedByte, Option<u64>)>, RedisType> {
        let Some(loc) = self.live_loc(key) else {
            return Ok(None);
        };
        let (tag, val, exp) = self.loc_value(loc);
        // SAFETY: le tag indique le champ actif de l'union.
        let s = unsafe {
            match tag {
                Tag::Bytes => (*val.bytes).clone(),
                Tag::Int => SharedByte::from_slice(val.integer.to_string().as_bytes()),
                t => return Err(t.redis_type()),
            }
        };
        Ok(Some((s, exp)))
    }

    /// Type de la valeur vivante de `key` (`RedisType::None` : absente), sans la copier.
    pub fn type_of(&mut self, key: &[u8]) -> RedisType {
        self.get_ref(key).map_or(RedisType::None, |v| v.tag.redis_type())
    }

    /// Pose `val` à `key`, échéance absolue `exp` (secondes Unix, `None` : sans TTL).
    pub fn set_at(&mut self, key: &[u8], val: Value, exp: Option<u64>) {
        self.set_raw(key, RawVal::from_value(val), exp, None);
    }

    /// Échéance absolue de `key` : `Ok(None)` sans TTL.
    pub fn expire_time(&mut self, key: &[u8]) -> Result<Option<u64>, NoSuchKey> {
        let loc = self.live_loc(key).ok_or(NoSuchKey)?;
        Ok(self.loc_value(loc).2)
    }

    /// Nouvelle échéance `at` (secondes Unix) sous condition. `passed` : l'échéance est
    /// déjà passée, la clé est supprimée (si la condition tient). Rend `true` si la clé
    /// existe et que la condition tient (réponse 1 de Redis).
    pub fn expire_at(&mut self, key: &[u8], at: u64, passed: bool, cond: ExpireCond) -> bool {
        let Some(loc) = self.live_loc(key) else {
            return false;
        };
        let cur = self.loc_value(loc).2;
        let ok = match (cond, cur) {
            (ExpireCond::Always, _) => true,
            (ExpireCond::Nx, c) => c.is_none(),
            (ExpireCond::Xx, c) => c.is_some(),
            // sans TTL = infini : jamais dépassé, toujours plus proche
            (ExpireCond::Gt, None) => false,
            (ExpireCond::Gt, Some(c)) => at > c,
            (ExpireCond::Lt, None) => true,
            (ExpireCond::XxLt, None) => false,
            (ExpireCond::Lt | ExpireCond::XxLt, Some(c)) => at < c,
        };
        if !ok {
            return false;
        }
        if passed {
            if self.window.is_open() {
                self.remove_in_window(loc);
                self.touch(key);
            } else {
                drop(self.remove_loc(loc));
            }
        } else {
            self.set_loc_exp(loc, Some(at));
        }
        true
    }

    /// TOUCH : la clé existe-t-elle (vivante) ? Compte l'accès (LRU / LFU).
    pub fn touch_key(&mut self, key: &[u8]) -> bool {
        let Some(_v) = self.get_ref(key) else {
            return false;
        };
        #[cfg(feature = "eviction")]
        crate::value::touch_raw(_v.tag, _v.val);
        true
    }

    /// RENAME (`nx` : RENAMENX). `None` : `src` absente. `Some(false)` : RENAMENX et
    /// `dst` existe. La valeur et son échéance passent de `src` à `dst` sans copie ;
    /// l'ancienne valeur de `dst` (tout type) est libérée.
    pub fn rename(&mut self, src: &[u8], dst: &[u8], nx: bool) -> Option<bool> {
        let loc = self.live_loc(src)?;
        if src == dst {
            return Some(!nx);
        }
        if nx && self.get_ref(dst).is_some() {
            return Some(false);
        }
        // `src` cherchée à nouveau : `get_ref(dst)` a pu retirer une `dst` expirée et
        // changer la forme de l'arbre.
        let loc = if nx { self.live_loc(src).expect("src vivante") } else { loc };
        // Jamais dans une fenêtre AMAC (RENAME n'a pas de chemin à indice) : la
        // suppression peut changer la forme.
        debug_assert!(!self.window.is_open());
        let exp = self.loc_value(loc).2;
        let raw = self.remove_loc(loc);
        self.set_raw(dst, raw, exp, None);
        Some(true)
    }

    /// RANDOMKEY : une clé vivante au hasard (descente aléatoire : pas uniforme, comme
    /// l'échantillonnage de Redis n'est pas exact non plus). `None` si la base est vide
    /// ou si les tirages ne tombent que sur des clés expirées.
    pub fn random_key(&mut self) -> Option<Vec<u8>> {
        use radixox_lib::rng;
        if self.key_count == 0 {
            return None;
        }
        let now = self.now;
        let mut path = Vec::new();
        for _ in 0..64 {
            path.clear();
            let mut idx = crate::KEYS;
            let found = loop {
                let node = self.node(idx);
                let own = node.has_val() as usize;
                let n = own + node.len();
                if n == 0 {
                    break None;
                }
                let k = rng::below(n as u64) as usize;
                if k < own {
                    break (!expired(node.exp_and_radix.exp(), now)).then_some(());
                }
                let e = k - own;
                let r = node.radix_at(e);
                match node.entry_ref(e) {
                    EntryRef::Leaf { ttl, sfx, .. } => {
                        path.push(r);
                        if let Some(sfx) = sfx {
                            path.extend_from_slice(sfx);
                        }
                        break (!expired(ttl, now)).then_some(());
                    }
                    EntryRef::Child(c) => {
                        path.push(r);
                        path.extend_from_slice(&self.node(c).prefix);
                        idx = c;
                    }
                }
            };
            if found.is_some() {
                return Some(path);
            }
        }
        None
    }
}

/// Tirage de SRANDMEMBER / HRANDFIELD / ZRANDMEMBER parmi `len` éléments, comme Redis :
/// `count` négatif, avec répétitions ; positif, distincts, au plus `len`. `one` tire un
/// élément au hasard (descente aléatoire, pas forcément uniforme), `all` les énumère, `id`
/// désigne un élément (sa place en mémoire suffit). Chacun est donné à `emit` aussitôt tiré,
/// jusqu'à ce qu'il réponde `false` : rien n'est gardé, à part un octet par élément distinct
/// demandé.
pub(crate) fn sample<'a, T: Copy>(
    len: usize,
    count: i64,
    one: impl Fn(u64) -> T,
    all: impl Fn(&mut dyn FnMut(T)),
    id: impl Fn(&T) -> &'a [u8],
    emit: &mut dyn FnMut(T) -> bool,
) {
    use radixox_lib::rng;
    if len == 0 || count == 0 {
        return;
    }
    if count < 0 {
        for _ in 0..count.unsigned_abs() {
            if !emit(one(rng::u64())) {
                return;
            }
        }
        return;
    }
    let mut need = (count as u64).min(len as u64) as usize;
    // Énumération : chaque élément retenu avec la probabilité `need / left` (tirage
    // séquentiel, uniforme, sans mémoire), `left` éléments restant à voir hors `skip`.
    let pick = |mut left: usize, mut need: usize, skip: &dyn Fn(&T) -> bool, emit: &mut dyn FnMut(T) -> bool| {
        all(&mut |x| {
            if need == 0 || skip(&x) {
                return;
            }
            if (rng::below(left.max(1) as u64) as usize) < need {
                need = if emit(x) { need - 1 } else { 0 };
            }
            left = left.saturating_sub(1);
        })
    };
    if need * 3 >= len {
        return pick(len, need, &|_| false, emit);
    }
    // Peu d'éléments parmi beaucoup : tirages sans doublon. Filtre de 8 bits par élément
    // plutôt qu'un ensemble : au pire un élément sur huit passe pour déjà tiré ; graine
    // aléatoire à chaque appel, donc aucun n'est défavorisé.
    let seed = rng::u64() | 1;
    let bits = need * 8;
    let mut seen = alloc::vec![0u8; need];
    let bit = |x: &T| {
        let b = id(x);
        let h = (b.as_ptr() as u64 ^ (b.len() as u64) << 48).wrapping_add(seed) as u128 * 0x9e37_79b9_7f4a_7c15;
        let h = ((h >> 64) as u64 ^ h as u64).wrapping_mul(seed);
        let i = ((h as u128 * bits as u128) >> 64) as usize;
        (i / 8, 1u8 << (i % 8))
    };
    for _ in 0..need.saturating_mul(16).saturating_add(64) {
        let x = one(rng::u64());
        let (i, m) = bit(&x);
        if seen[i] & m == 0 {
            seen[i] |= m;
            need -= 1;
            if !emit(x) || need == 0 {
                return;
            }
        }
    }
    // la descente tombe trop souvent sur les mêmes : le reste par énumération
    let skip = |x: &T| {
        let (i, m) = bit(x);
        seen[i] & m != 0
    };
    let mut left = 0;
    all(&mut |x| left += !skip(&x) as usize);
    pick(left, need, &skip, emit);
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use alloc::{vec, vec::Vec};

    use super::sample;

    /// Tirages de `count` parmi `n` ; `one` : `rnd` → élément.
    fn draw(items: &[Vec<u8>], count: i64, one: impl Fn(u64) -> usize, stop: usize) -> Vec<usize> {
        let mut got = Vec::new();
        sample(
            items.len(),
            count,
            |r| (one(r), items[one(r)].as_slice()),
            |f| items.iter().enumerate().for_each(|(i, m)| f((i, m.as_slice()))),
            |x| x.1,
            &mut |x: (usize, &[u8])| {
                got.push(x.0);
                got.len() < stop
            },
        );
        got
    }

    fn distinct(mut v: Vec<usize>) -> usize {
        v.sort_unstable();
        v.dedup();
        v.len()
    }

    #[test]
    fn sample_is_distinct_uniform_and_stops() {
        let items: Vec<Vec<u8>> = (0..100u32).map(|i| i.to_be_bytes().to_vec()).collect();
        let any = |r: u64| (r % 100) as usize;
        // 5 et 30 : filtre ; 50 et 99 : énumération
        for count in [5, 30, 50, 99] {
            let mut seen = vec![0u32; 100];
            let rounds = 4000;
            for _ in 0..rounds {
                let got = draw(&items, count, any, usize::MAX);
                assert_eq!((got.len(), distinct(got.clone())), (count as usize, count as usize));
                got.iter().for_each(|&i| seen[i] += 1);
            }
            let want = rounds as f64 * count as f64 / 100.0;
            // écart-type au plus √want : 6 de large
            assert!(seen.iter().all(|&n| (n as f64 - want).abs() < 6.0 * want.sqrt()), "{count} : {seen:?}");
        }
        assert_eq!(draw(&items, 1000, any, usize::MAX), (0..100).collect::<Vec<_>>());
        assert_eq!(draw(&items, -1000, any, usize::MAX).len(), 1000);
        assert_eq!(draw(&items, 0, any, usize::MAX), []);
        assert_eq!(draw(&[], 5, any, usize::MAX), []);
        for count in [-50, 20, 50, 100] {
            assert_eq!(draw(&items, count, any, 7).len(), 7, "arrêté : {count}");
        }
        // descente qui tombe toujours sur les mêmes : le reste par énumération, sans doublon
        for _ in 0..200 {
            let got = draw(&items, 30, |r| (r % 3) as usize, usize::MAX);
            assert_eq!((got.len(), distinct(got)), (30, 30));
        }
    }
}
