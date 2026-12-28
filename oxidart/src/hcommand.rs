#[allow(unused_imports)]
use crate::prelude::*;
use radixox_lib::shared_byte::SharedByte;

use crate::{
    OxidArt,
    error::TypeError,
    packed,
    value::{RawVal, RedisType, Tag, ValUnion, hash_into_raw, valart},
};

/// Champ ou valeur prêtés.
#[derive(Clone, Copy)]
pub enum FieldVal<'a> {
    /// Dans le bloc d'un petit Hash : à recopier.
    Packed(&'a [u8]),
    /// Dans valart : un clone la tient en place.
    Shared(&'a SharedByte),
}

/// Hash vivant, en lecture : bloc compact ([`packed`]) ou arbre valart. Les champs et
/// valeurs sont prêtés (`&[u8]`) : une réponse s'écrit directement depuis le Hash, sans
/// `SharedByte` ; les méthodes `*_owned` en fabriquent quand il en faut un.
#[derive(Clone, Copy)]
pub enum HashRef<'a> {
    Small(*const u8, core::marker::PhantomData<&'a [u8]>),
    /// Racine, cardinal.
    Tree(u32, u32),
}

impl<'a> FieldVal<'a> {
    pub fn bytes(&self) -> &'a [u8] {
        match *self {
            FieldVal::Packed(b) => b,
            FieldVal::Shared(b) => b.as_slice(),
        }
    }
}

impl<'a> HashRef<'a> {
    pub fn get(&self, field: &[u8]) -> Option<&'a [u8]> {
        match *self {
            // SAFETY: le bloc vit autant que l'emprunt de l'arbre qui a donné la vue.
            HashRef::Small(p, _) => unsafe { packed::get(p, field) },
            HashRef::Tree(root, _) => valart().hash_get(root, field).map(|v| v.as_slice()),
        }
    }

    /// Comme [`get`](Self::get), en disant si la valeur peut être tenue par clone.
    #[inline]
    pub fn get_val(&self, field: &[u8]) -> Option<FieldVal<'a>> {
        match *self {
            // SAFETY: comme `get`.
            HashRef::Small(p, _) => unsafe { packed::get(p, field) }.map(FieldVal::Packed),
            HashRef::Tree(root, _) => valart().hash_get(root, field).map(FieldVal::Shared),
        }
    }

    /// Valeur possédée : copiée du bloc, clonée (rc + 1) dans valart.
    pub fn get_owned(&self, field: &[u8]) -> Option<SharedByte> {
        match *self {
            HashRef::Small(..) => self.get(field).map(SharedByte::from_slice),
            HashRef::Tree(root, _) => valart().hash_get(root, field).cloned(),
        }
    }

    pub fn len(&self) -> u32 {
        match *self {
            HashRef::Small(p, _) => unsafe { packed::len(p) as u32 },
            HashRef::Tree(_, card) => card,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn for_each(&self, mut f: impl FnMut(&'a [u8], &'a [u8])) {
        match *self {
            HashRef::Small(p, _) => unsafe { packed::iter(p) }.for_each(|(k, v)| f(k, v)),
            // SAFETY: les SharedByte de valart vivent autant que la vue.
            HashRef::Tree(root, _) => valart().hash_for_each(root, |k, v| unsafe {
                f(&*(k.as_slice() as *const [u8]), &*(v.as_slice() as *const [u8]))
            }),
        }
    }

    /// Comme [`for_each`](Self::for_each), en disant ce qui peut être tenu par clone.
    pub fn for_each_val(&self, mut f: impl FnMut(FieldVal<'a>, FieldVal<'a>)) {
        match *self {
            HashRef::Small(p, _) => {
                unsafe { packed::iter(p) }.for_each(|(k, v)| f(FieldVal::Packed(k), FieldVal::Packed(v)))
            }
            // SAFETY: comme `for_each`.
            HashRef::Tree(root, _) => valart().hash_for_each(root, |k, v| unsafe {
                f(FieldVal::Shared(&*(k as *const SharedByte)), FieldVal::Shared(&*(v as *const SharedByte)))
            }),
        }
    }

    /// Paires possédées (copiées du bloc, clonées dans valart).
    pub fn for_each_owned(&self, mut f: impl FnMut(SharedByte, SharedByte)) {
        match *self {
            HashRef::Small(p, _) => unsafe { packed::iter(p) }
                .for_each(|(k, v)| f(SharedByte::from_slice(k), SharedByte::from_slice(v))),
            HashRef::Tree(root, _) => valart().hash_for_each(root, |k, v| f(k.clone(), v.clone())),
        }
    }

    /// Une paire tirée par `rnd` (Hash non vide).
    fn random(&self, rnd: u64) -> (FieldVal<'a>, FieldVal<'a>) {
        match *self {
            HashRef::Small(p, _) => {
                let (k, v) = unsafe { packed::entry(p, (rnd % packed::len(p) as u64) as usize) };
                (FieldVal::Packed(k), FieldVal::Packed(v))
            }
            HashRef::Tree(root, _) => {
                let (k, v) = valart().hash_random(root, rnd).expect("Hash non vide");
                // SAFETY: comme `for_each`.
                unsafe { (FieldVal::Shared(&*(k as *const SharedByte)), FieldVal::Shared(&*(v as *const SharedByte))) }
            }
        }
    }
}

/// Octets posés dans un Hash : prêtés au bloc compact, ou `SharedByte` pour valart
/// (déplacée ou clonée sans copie quand l'appelant en a une).
pub trait HashBytes: AsRef<[u8]> {
    fn into_shared(self) -> SharedByte;
}
impl HashBytes for SharedByte {
    fn into_shared(self) -> SharedByte {
        self
    }
}
impl HashBytes for &SharedByte {
    fn into_shared(self) -> SharedByte {
        self.clone()
    }
}
impl HashBytes for &[u8] {
    fn into_shared(self) -> SharedByte {
        SharedByte::from_slice(self)
    }
}

/// Hash vivant, en écriture (obtenu par `value_mut` : le nœud est passé par
/// la barrière de save). Le bloc compact passe en valart au-delà de ses seuils.
struct HashMut<'a> {
    tag: &'a mut Tag,
    val: &'a mut ValUnion,
    /// Nœud oxidart qui tient la valeur : indice de la racine valart (compactage).
    node: u32,
}

impl HashMut<'_> {
    /// `true` si le champ est nouveau.
    fn set(&mut self, field: impl HashBytes, value: impl HashBytes) -> bool {
        unsafe {
            if *self.tag == Tag::HashSmall {
                match packed::set(&mut self.val.ptr, field.as_ref(), value.as_ref()) {
                    packed::Set::Added => return true,
                    packed::Set::Updated => return false,
                    packed::Set::TooBig => self.promote(),
                }
            }
            self.tree_set(field.into_shared(), value.into_shared())
        }
    }

    fn remove(&mut self, field: &[u8]) -> bool {
        unsafe {
            match *self.tag {
                Tag::Hash => {
                    let removed = valart().hash_remove(self.val.idx, field);
                    self.val.cont.card -= removed as u32;
                    removed
                }
                Tag::HashSmall => packed::remove(self.val.ptr, field),
                _ => unreachable!("HashMut sur un autre type"),
            }
        }
    }

    fn len(&self) -> u32 {
        unsafe {
            match *self.tag {
                Tag::Hash => self.val.cont.card,
                _ => packed::len(self.val.ptr) as u32,
            }
        }
    }

    fn get(&self, field: &[u8]) -> Option<&[u8]> {
        unsafe {
            match *self.tag {
                Tag::Hash => valart().hash_get(self.val.idx, field).map(|v| v.as_slice()),
                _ => packed::get(self.val.ptr, field),
            }
        }
    }

    /// Champ posé dans l'arbre : cardinal et indice de la racine à jour.
    fn tree_set(&mut self, field: SharedByte, value: SharedByte) -> bool {
        unsafe {
            let added = valart().hash_set(self.val.idx, field, value);
            self.val.cont.card += added as u32;
            valart().set_hash_root_hint(self.val.idx, self.node);
            added
        }
    }

    /// Bloc compact → arbre valart (sans retour).
    fn promote(&mut self) {
        let root = valart().hash_create();
        let mut card = 0;
        unsafe {
            let p = self.val.ptr;
            for (f, v) in packed::iter(p) {
                card += valart().hash_set(root, SharedByte::from_slice(f), SharedByte::from_slice(v)) as u32;
            }
            packed::free(p);
        }
        valart().set_hash_root_hint(root, self.node);
        *self.tag = Tag::Hash;
        self.val.cont = crate::value::Cont { idx: root, card };
    }
}

impl OxidArt {
    /// Hash vivant à `key`, `None` si la clé n'existe pas.
    fn hash_view(&mut self, key: &[u8]) -> Result<Option<HashRef<'_>>, RedisType> {
        let Some(v) = self.get_ref(key) else {
            return Ok(None);
        };
        // SAFETY: le tag indique le champ actif de l'union.
        unsafe {
            match v.tag {
                Tag::Hash => Ok(Some(HashRef::Tree(v.val.idx, v.val.cont.card))),
                Tag::HashSmall => Ok(Some(HashRef::Small(v.val.ptr, core::marker::PhantomData))),
                t => Err(t.redis_type()),
            }
        }
    }

    /// Hash vivant à `key` en écriture ; créé vide (avec `ttl`) s'il n'existe
    /// pas.
    fn hash_mut(&mut self, key: &[u8], ttl: Option<u64>) -> Result<HashMut<'_>, TypeError> {
        match self.get_ref(key).map(|v| v.tag) {
            Some(Tag::Hash | Tag::HashSmall) => {}
            Some(_) => return Err(TypeError::ValueNotSet),
            None => {
                let empty = RawVal::new(Tag::HashSmall, ValUnion { ptr: packed::empty() });
                self.set_raw(key, empty, ttl, None);
            }
        }
        let v = self.value_mut(key).expect("Hash vivant");
        Ok(HashMut { tag: v.tag, val: v.val, node: v.node })
    }

    /// HSET - set one or more field-value pairs in a hash.
    /// Returns the number of fields that were added (not updated).
    pub fn cmd_hset<F: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        key: &[u8],
        field_values: &[(F, V)],
        ttl: Option<u64>,
    ) -> Result<u32, TypeError> {
        debug_assert!(!field_values.is_empty());
        match self.get_ref(key).map(|v| v.tag) {
            Some(Tag::Hash | Tag::HashSmall) => {}
            Some(_) => return Err(TypeError::ValueNotSet),
            None => {
                // Hash neuf construit d'un coup : une seule descente d'écriture
                let (tag, val) = match packed::from_pairs(field_values) {
                    Some(p) => (Tag::HashSmall, ValUnion { ptr: p }),
                    None => hash_into_raw(
                        field_values
                            .iter()
                            .map(|(f, v)| (SharedByte::from_slice(f.as_ref()), SharedByte::from_slice(v.as_ref())))
                            .collect(),
                    ),
                };
                let added = match tag {
                    Tag::HashSmall => unsafe { packed::len(val.ptr) as u32 },
                    _ => unsafe { val.cont.card },
                };
                let root = match tag {
                    Tag::Hash => Some(unsafe { val.idx }),
                    _ => None,
                };
                self.set_raw(key, RawVal::new(tag, val), ttl, None);
                if let Some(root) = root
                    && let Some(loc) = self.live_loc(key)
                {
                    valart().set_hash_root_hint(root, loc.node);
                }
                return Ok(added);
            }
        }
        let v = self.value_mut(key).expect("Hash vivant");
        let mut h = HashMut { tag: v.tag, val: v.val, node: v.node };
        Ok(field_values
            .iter()
            .filter(|(f, v)| h.set(f.as_ref(), v.as_ref()))
            .count() as u32)
    }

    /// HGET - get the value of a hash field.
    pub fn cmd_hget(&mut self, key: &[u8], field: &[u8]) -> Result<Option<SharedByte>, RedisType> {
        Ok(self.hash_view(key)?.and_then(|h| h.get_owned(field)))
    }

    /// Hash vivant à `key`, prêté (`None` : absent) : pour écrire une réponse sans copie.
    pub fn hash_ref(&mut self, key: &[u8]) -> Result<Option<HashRef<'_>>, RedisType> {
        self.hash_view(key)
    }

    /// HGETALL - get all field-value pairs in a hash.
    /// Returns a flat vector: [field1, value1, field2, value2, ...]
    pub fn cmd_hgetall(&mut self, key: &[u8]) -> Result<Vec<SharedByte>, RedisType> {
        let Some(h) = self.hash_view(key)? else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(2 * h.len() as usize);
        h.for_each_owned(|k, v| {
            result.push(k);
            result.push(v);
        });
        Ok(result)
    }

    /// HDEL - delete one or more hash fields.
    /// Returns the number of fields that were removed.
    /// Auto-deletes the key if the hash becomes empty.
    pub fn cmd_hdel<F: AsRef<[u8]>>(&mut self, key: &[u8], fields: &[F]) -> Result<u32, RedisType> {
        debug_assert!(!fields.is_empty());
        match self.get_ref(key).map(|v| v.tag) {
            None => return Ok(0),
            Some(Tag::Hash | Tag::HashSmall) => {}
            Some(t) => return Err(t.redis_type()),
        }
        let v = self.value_mut(key).expect("Hash vivant");
        let mut h = HashMut { tag: v.tag, val: v.val, node: v.node };
        let deleted = fields.iter().filter(|f| h.remove(f.as_ref())).count() as u32;
        if h.len() == 0 {
            self.del(key);
        }
        Ok(deleted)
    }

    /// HEXISTS - check if a field exists in a hash.
    pub fn cmd_hexists(&mut self, key: &[u8], field: &[u8]) -> Result<bool, RedisType> {
        Ok(self.hash_view(key)?.is_some_and(|h| h.get(field).is_some()))
    }

    /// HLEN - get the number of fields in a hash.
    pub fn cmd_hlen(&mut self, key: &[u8]) -> Result<u32, RedisType> {
        Ok(self.hash_view(key)?.map_or(0, |h| h.len()))
    }

    /// HKEYS - get all field names in a hash.
    pub fn cmd_hkeys(&mut self, key: &[u8]) -> Result<Vec<SharedByte>, RedisType> {
        let Some(h) = self.hash_view(key)? else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(h.len() as usize);
        h.for_each(|k, _| result.push(SharedByte::from_slice(k)));
        Ok(result)
    }

    /// HVALS - get all values in a hash.
    pub fn cmd_hvals(&mut self, key: &[u8]) -> Result<Vec<SharedByte>, RedisType> {
        let Some(h) = self.hash_view(key)? else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(h.len() as usize);
        h.for_each(|_, v| result.push(SharedByte::from_slice(v)));
        Ok(result)
    }

    /// HMGET - get the values of multiple hash fields.
    /// Returns a vector with the same length as fields, with None for missing fields.
    pub fn cmd_hmget<F: AsRef<[u8]>>(
        &mut self,
        key: &[u8],
        fields: &[F],
    ) -> Result<Vec<Option<SharedByte>>, RedisType> {
        let Some(h) = self.hash_view(key)? else {
            return Ok(vec![None; fields.len()]);
        };
        Ok(fields.iter().map(|f| h.get_owned(f.as_ref())).collect())
    }

    /// HINCRBY - increment a hash field by an integer value.
    /// If the field doesn't exist, it's set to 0 before the operation.
    /// Returns the new value after increment.
    pub fn cmd_hincrby(
        &mut self,
        key: &[u8],
        field: impl AsRef<[u8]>,
        increment: i64,
    ) -> Result<i64, TypeError> {
        let field = field.as_ref();
        let mut h = self.hash_mut(key, None)?;
        let current = match h.get(field) {
            Some(bytes) => {
                let s = core::str::from_utf8(bytes).map_err(|_| TypeError::NotAInt)?;
                s.parse::<i64>().map_err(|_| TypeError::NotAInt)?
            }
            None => 0,
        };
        let new_val = current.checked_add(increment).ok_or(TypeError::NotAInt)?;
        let mut buf = itoa_buf(new_val);
        h.set(field, buf.as_slice());
        Ok(new_val)
    }
}

impl OxidArt {
    /// HSETNX : pose le champ s'il n'existe pas. `Ok(true)` : posé.
    pub fn cmd_hsetnx(&mut self, key: &[u8], field: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<bool, TypeError> {
        let (field, value) = (field.as_ref(), value.as_ref());
        if self.hash_view(key).map_err(|_| TypeError::ValueNotSet)?.is_some_and(|h| h.get(field).is_some()) {
            return Ok(false);
        }
        self.cmd_hset(key, &[(field, value)], None).map(|_| true)
    }

    /// HSTRLEN : longueur de la valeur du champ (0 si absent).
    pub fn cmd_hstrlen(&mut self, key: &[u8], field: &[u8]) -> Result<usize, RedisType> {
        Ok(self.hash_view(key)?.and_then(|h| h.get(field).map(|v| v.len())).unwrap_or(0))
    }

    /// HRANDFIELD : `count` comme Redis (négatif : avec répétitions) ; paires (champ, valeur)
    /// données une à une à `emit`, jusqu'à `false`.
    pub fn hrandfield(
        &mut self,
        key: &[u8],
        count: i64,
        mut emit: impl FnMut(FieldVal<'_>, FieldVal<'_>) -> bool,
    ) -> Result<(), RedisType> {
        let Some(h) = self.hash_view(key)? else { return Ok(()) };
        crate::kcommand::sample(
            h.len() as usize,
            count,
            |rnd| h.random(rnd),
            |f| h.for_each_val(|k, v| f((k, v))),
            |(k, _)| k.bytes(),
            &mut |(k, v)| emit(k, v),
        );
        Ok(())
    }
}

impl OxidArt {
    /// HSCAN : comme [`OxidArt::sscan_page`], paires (champ, valeur).
    pub fn hscan_page(
        &mut self,
        key: &[u8],
        from: Option<(u64, &[u8])>,
        count: usize,
        budget: usize,
        bytes: usize,
        mut keep: impl FnMut(&[u8]) -> bool,
    ) -> Result<crate::scommand::ScanOut<(SharedByte, SharedByte)>, RedisType> {
        let Some(h) = self.hash_view(key)? else {
            return Ok((Vec::new(), None));
        };
        let after = |m: &[u8]| from.is_none_or(|(fk, fm)| (valart().scan_order_key(m), m) > (fk, fm));
        match h {
            HashRef::Small(p, _) => Ok((
                unsafe { packed::iter(p) }
                    .filter(|(f, _)| after(f) && keep(f))
                    .map(|(f, v)| (SharedByte::from_slice(f), SharedByte::from_slice(v)))
                    .collect(),
                None,
            )),
            HashRef::Tree(root, _) => {
                let (mut out, mut seen, mut last, mut used) = (Vec::new(), 0usize, None, 0usize);
                let (count, budget) = (count.max(1), budget.max(1));
                valart().hash_scan(root, from, |f, v| {
                    seen += 1;
                    if keep(f) {
                        out.push((f.clone(), v.clone()));
                        used += crate::scommand::page_cost(f) + crate::scommand::page_cost(v);
                    }
                    let go = out.len() < count && seen < budget && used < bytes;
                    if !go {
                        last = Some((valart().scan_order_key(f), f.as_slice().to_vec()));
                    }
                    go
                });
                Ok((out, last))
            }
        }
    }
}

/// Chiffres de `v` en décimal, sans allocation.
struct ItoaBuf {
    buf: [u8; 20],
    start: usize,
}
impl ItoaBuf {
    fn as_slice(&mut self) -> &[u8] {
        &self.buf[self.start..]
    }
}
fn itoa_buf(v: i64) -> ItoaBuf {
    let mut b = ItoaBuf { buf: [0; 20], start: 20 };
    let mut u = v.unsigned_abs();
    loop {
        b.start -= 1;
        b.buf[b.start] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if v < 0 {
        b.start -= 1;
        b.buf[b.start] = b'-';
    }
    b
}
