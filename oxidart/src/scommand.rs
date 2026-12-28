#[allow(unused_imports)]
use crate::prelude::*;
use radixox_lib::shared_byte::SharedByte;

use crate::{
    OxidArt,
    error::TypeError,
    small,
    value::{RawVal, RedisType, Tag, ValUnion, set_into_raw, valart},
};

pub enum SPOPResult {
    Single(Option<SharedByte>),
    Multiple(Vec<SharedByte>),
}

/// Set vivant, en lecture : petit bloc ou arbre valart.
enum SetView<'a> {
    Small(&'a [small::Member]),
    /// Racine, cardinal.
    Tree(u32, u32),
}

impl SetView<'_> {
    fn contains(&self, member: &[u8]) -> bool {
        match *self {
            SetView::Small(e) => e.iter().any(|[m]| m.as_slice() == member),
            SetView::Tree(root, _) => valart().set_contains(root, member),
        }
    }

    fn len(&self) -> u32 {
        match *self {
            SetView::Small(e) => e.len() as u32,
            SetView::Tree(_, card) => card,
        }
    }

    fn for_each(&self, mut f: impl FnMut(&SharedByte)) {
        match *self {
            SetView::Small(e) => e.iter().for_each(|[m]| f(m)),
            SetView::Tree(root, _) => valart().set_for_each(root, f),
        }
    }
}

/// Set vivant, en écriture (obtenu par `value_mut` : le nœud est passé par
/// la barrière de save). Le petit bloc passe en valart au-delà de
/// `SMALL_MAX` membres.
struct SetMut<'a> {
    tag: &'a mut Tag,
    val: &'a mut ValUnion,
    /// Nœud oxidart qui tient la valeur : indice de la racine valart (compactage).
    node: u32,
}

impl SetMut<'_> {
    /// `true` si le membre est nouveau.
    fn add(&mut self, member: SharedByte) -> bool {
        unsafe {
            match *self.tag {
                Tag::Set => self.tree_add(member),
                Tag::SetSmall => {
                    if small::find::<1>(self.val.ptr, &member).is_some() {
                        return false;
                    }
                    if let Err([member]) = small::push::<1>(&mut self.val.ptr, [member]) {
                        self.promote();
                        return self.tree_add(member);
                    }
                    true
                }
                _ => unreachable!("SetMut sur un autre type"),
            }
        }
    }

    fn remove(&mut self, member: &[u8]) -> bool {
        unsafe {
            match *self.tag {
                Tag::Set => {
                    let removed = valart().set_remove(self.val.idx, member);
                    self.val.cont.card -= removed as u32;
                    removed
                }
                Tag::SetSmall => match small::find::<1>(self.val.ptr, member) {
                    Some(i) => {
                        drop(small::remove_at::<1>(self.val.ptr, i));
                        true
                    }
                    None => false,
                },
                _ => unreachable!("SetMut sur un autre type"),
            }
        }
    }

    /// Retire et rend un membre au hasard.
    fn pop(&mut self, rnd: u64) -> Option<SharedByte> {
        unsafe {
            match *self.tag {
                Tag::Set => {
                    let m = valart().set_pop(self.val.idx, rnd);
                    self.val.cont.card -= m.is_some() as u32;
                    m
                }
                Tag::SetSmall => {
                    let n = small::len(self.val.ptr);
                    (n > 0).then(|| {
                        let [m] = small::remove_at::<1>(self.val.ptr, (rnd % n as u64) as usize);
                        m
                    })
                }
                _ => unreachable!("SetMut sur un autre type"),
            }
        }
    }

    fn len(&self) -> u32 {
        unsafe {
            match *self.tag {
                Tag::Set => self.val.cont.card,
                _ => small::len(self.val.ptr) as u32,
            }
        }
    }

    /// Membre posé dans l'arbre : cardinal et indice de la racine à jour.
    fn tree_add(&mut self, member: SharedByte) -> bool {
        unsafe {
            let added = valart().set_add(self.val.idx, member);
            self.val.cont.card += added as u32;
            valart().set_set_root_hint(self.val.idx, self.node);
            added
        }
    }

    /// Petit bloc → arbre valart (sans retour).
    fn promote(&mut self) {
        let root = valart().set_create();
        let mut card = 0;
        for [m] in unsafe { small::into_entries::<1>(self.val.ptr) } {
            card += valart().set_add(root, m) as u32;
        }
        valart().set_set_root_hint(root, self.node);
        *self.tag = Tag::Set;
        self.val.cont = crate::value::Cont { idx: root, card };
    }
}

impl OxidArt {
    /// Set vivant à `key`, `None` si la clé n'existe pas.
    fn set_view(&mut self, key: &[u8]) -> Result<Option<SetView<'_>>, RedisType> {
        let Some(v) = self.get_ref(key) else {
            return Ok(None);
        };
        // SAFETY: le tag indique le champ actif de l'union.
        unsafe {
            match v.tag {
                Tag::Set => Ok(Some(SetView::Tree(v.val.idx, v.val.cont.card))),
                Tag::SetSmall => Ok(Some(SetView::Small(small::entries::<1>(v.val.ptr)))),
                t => Err(t.redis_type()),
            }
        }
    }

    /// Set vivant à `key` en écriture, `None` si la clé n'existe pas.
    fn set_mut(&mut self, key: &[u8]) -> Result<Option<SetMut<'_>>, RedisType> {
        match self.get_ref(key).map(|v| v.tag) {
            None => return Ok(None),
            Some(Tag::Set | Tag::SetSmall) => {}
            Some(t) => return Err(t.redis_type()),
        }
        let v = self.value_mut(key).expect("Set vivant");
        Ok(Some(SetMut { tag: v.tag, val: v.val, node: v.node }))
    }

    /// SPOP - remove and return one or more random members from a set.
    ///
    /// `count` parameter:
    /// - `None` => pop 1 element (returns Single)
    /// - `Some(bytes)` => parse as u32, pop that many elements (always Multiple, comme Redis :
    ///   la forme de la réponse suit la présence de `count`, pas sa valeur ; 0 : vide)
    ///
    /// Returns error if count is not a valid u32.
    pub fn cmd_spop(&mut self, key: &[u8], count: Option<&[u8]>) -> Result<SPOPResult, TypeError> {
        let count = count.map(|b| parse_u32(b).ok_or(TypeError::NotAInt)).transpose()?;

        let Some(mut set) = self.set_mut(key).map_err(|_| TypeError::ValueNotSet)? else {
            return Ok(match count {
                None => SPOPResult::Single(None),
                Some(_) => SPOPResult::Multiple(Vec::new()),
            });
        };
        let Some(count) = count else {
            // un élément, sans `Vec` (un `Vec` d'un élément créait et détruisait un slab)
            let v = set.pop(radixox_lib::rng::u64());
            if set.len() == 0 {
                self.del(key);
            }
            return Ok(SPOPResult::Single(v));
        };
        let popped: Vec<SharedByte> = (0..count).map_while(|_| set.pop(radixox_lib::rng::u64())).collect();
        if set.len() == 0 {
            self.del(key);
        }
        Ok(SPOPResult::Multiple(popped))
    }

    /// SPOP `count`, si les membres retirés tiennent dans `bytes` octets (en-têtes et liste
    /// compris) ; sinon ils sont remis et le résultat est `None`.
    pub fn cmd_spop_max(&mut self, key: &[u8], count: u64, bytes: usize) -> Result<Option<Vec<SharedByte>>, RedisType> {
        if self.set_view(key)?.is_none() {
            return Ok(Some(Vec::new()));
        }
        let Ok(Some(mut set)) = self.set_mut(key) else { return Ok(Some(Vec::new())) };
        let (mut out, mut used) = (Vec::new(), 0);
        while (out.len() as u64) < count
            && let Some(m) = set.pop(radixox_lib::rng::u64())
        {
            used += m.len() + PAGE_ITEM;
            out.push(m);
            if used > bytes {
                // le Set existe encore, même vidé : son TTL reste
                let _ = self.cmd_sadd(key, &out, None);
                return Ok(None);
            }
        }
        if set.len() == 0 {
            self.del(key);
        }
        Ok(Some(out))
    }

    pub fn cmd_sadd(
        &mut self,
        key: &[u8],
        members: &[SharedByte],
        ttl: Option<u64>,
    ) -> Result<u32, TypeError> {
        debug_assert!(!members.is_empty());
        match self.get_ref(key).map(|v| v.tag) {
            Some(Tag::Set | Tag::SetSmall) => {}
            Some(_) => return Err(TypeError::ValueNotSet),
            None => {
                // Set neuf construit d'un coup : une seule descente d'écriture
                let (tag, val) = set_into_raw(members.to_vec());
                let added = match tag {
                    Tag::SetSmall => unsafe { small::len(val.ptr) as u32 },
                    _ => unsafe { val.cont.card },
                };
                let root = match tag {
                    Tag::Set => Some(unsafe { val.idx }),
                    _ => None,
                };
                self.set_raw(key, RawVal::new(tag, val), ttl, None);
                if let Some(root) = root
                    && let Some(loc) = self.live_loc(key)
                {
                    valart().set_set_root_hint(root, loc.node);
                }
                return Ok(added);
            }
        }
        let v = self.value_mut(key).expect("Set vivant");
        let mut set = SetMut { tag: v.tag, val: v.val, node: v.node };
        Ok(members.iter().filter(|m| set.add((*m).clone())).count() as u32)
    }

    pub fn cmd_srem<M: AsRef<[u8]>>(&mut self, key: &[u8], members: &[M]) -> Result<u32, RedisType> {
        debug_assert!(!members.is_empty());
        let Some(mut set) = self.set_mut(key)? else {
            return Ok(0);
        };
        let count = members.iter().filter(|m| set.remove(m.as_ref())).count() as u32;
        if set.len() == 0 {
            self.del(key);
        }
        Ok(count)
    }

    pub fn cmd_smembers(&mut self, key: &[u8]) -> Result<Vec<SharedByte>, RedisType> {
        let Some(set) = self.set_view(key)? else {
            return Ok(Vec::new());
        };
        let mut res = Vec::with_capacity(set.len() as usize);
        set.for_each(|m| res.push(m.clone()));
        Ok(res)
    }

    /// SMEMBERS, membres prêtés à `f`.
    pub fn smembers_with(&mut self, key: &[u8], f: impl FnMut(&SharedByte)) -> Result<(), RedisType> {
        if let Some(set) = self.set_view(key)? {
            set.for_each(f);
        }
        Ok(())
    }

    pub fn cmd_sismember(&mut self, key: &[u8], member: impl AsRef<[u8]>) -> Result<bool, RedisType> {
        Ok(self.set_view(key)?.is_some_and(|s| s.contains(member.as_ref())))
    }

    pub fn cmd_scard(&mut self, key: &[u8]) -> Result<u32, RedisType> {
        Ok(self.set_view(key)?.map_or(0, |s| s.len()))
    }
}

/// Parse u32 from byte slice (ASCII digits only).
fn parse_u32(data: &[u8]) -> Option<u32> {
    if data.is_empty() {
        return None;
    }
    let mut res = 0u64;
    for &b in data {
        match b {
            n @ b'0'..=b'9' => {
                res = res.checked_mul(10)?;
                res = res.checked_add((n - b'0') as u64)?;
                if res > u32::MAX as u64 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(res as u32)
}

impl OxidArt {
    /// SMISMEMBER : appartenance de chaque membre, dans l'ordre, donnée à `f`.
    pub fn smismember(&mut self, key: &[u8], members: &[&[u8]], mut f: impl FnMut(bool)) -> Result<(), RedisType> {
        let s = self.set_view(key)?;
        members.iter().for_each(|m| f(s.as_ref().is_some_and(|s| s.contains(m))));
        Ok(())
    }

    /// SRANDMEMBER : `count` comme Redis (négatif : avec répétitions) ; membres donnés un à un
    /// à `emit`, jusqu'à `false`.
    pub fn srandmember(&mut self, key: &[u8], count: i64, mut emit: impl FnMut(&SharedByte) -> bool) -> Result<(), RedisType> {
        let Some(s) = self.set_view(key)? else { return Ok(()) };
        crate::kcommand::sample(
            s.len() as usize,
            count,
            |rnd| match s {
                SetView::Small(e) => &e[(rnd % e.len() as u64) as usize][0],
                SetView::Tree(root, _) => valart().set_random(root, rnd).expect("Set non vide"),
            },
            // SAFETY: les membres vivent autant que la vue ; rien n'est modifié ici.
            |f| s.for_each(|m| f(unsafe { &*(m as *const SharedByte) })),
            |m| m.as_slice(),
            &mut |m| emit(m),
        );
        Ok(())
    }

    /// SMOVE : `Err` si `src` ou `dst` tient un autre type ; `Ok(true)` si le membre a
    /// été déplacé (ou s'il est dans `src` quand `src == dst`).
    pub fn cmd_smove(&mut self, src: &[u8], dst: &[u8], member: SharedByte) -> Result<bool, RedisType> {
        let in_src = match self.set_view(src)? {
            None => return Ok(false),
            Some(s) => s.contains(&member),
        };
        // dst vérifiée même quand le membre manque (comme Redis)
        self.set_view(dst)?;
        if !in_src {
            return Ok(false);
        }
        if src == dst {
            return Ok(true);
        }
        self.cmd_srem(src, core::slice::from_ref(&member))?;
        self.cmd_sadd(dst, &[member], None).map_err(|_| RedisType::None)?;
        Ok(true)
    }
}

/// Place d'une entrée dans une page, hors de ses octets.
pub(crate) const PAGE_ITEM: usize = 32;

/// Coût d'un membre ou d'une valeur dans une page bornée en octets (`bytes`) : une grosse
/// valeur part sans copie, elle ne compte que pour un seizième.
pub(crate) fn page_cost(v: &[u8]) -> usize {
    PAGE_ITEM + if v.len() < 512 { v.len() } else { 32 + v.len() / 16 }
}

/// Page de SSCAN / HSCAN : entrées retenues, et position de reprise (clé d'ordre,
/// membre), `None` à la fin.
pub type ScanOut<T> = (Vec<T>, Option<(u64, Vec<u8>)>);

impl OxidArt {
    /// SSCAN : membres après `from` dans l'ordre de valart (`valart::ValTrees::set_scan`),
    /// au plus `count` retenus par `keep` ou `budget` examinés. Petit Set : en entier.
    pub fn sscan_page(
        &mut self,
        key: &[u8],
        from: Option<(u64, &[u8])>,
        count: usize,
        budget: usize,
        bytes: usize,
        mut keep: impl FnMut(&[u8]) -> bool,
    ) -> Result<ScanOut<SharedByte>, RedisType> {
        let Some(s) = self.set_view(key)? else {
            return Ok((Vec::new(), None));
        };
        let after = |m: &[u8]| from.is_none_or(|(fk, fm)| (valart().scan_order_key(m), m) > (fk, fm));
        match s {
            SetView::Small(e) => Ok((
                e.iter().map(|[m]| m).filter(|m| after(m) && keep(m)).cloned().collect(),
                None,
            )),
            SetView::Tree(root, _) => {
                let (mut out, mut seen, mut last, mut used) = (Vec::new(), 0usize, None, 0usize);
                let (count, budget) = (count.max(1), budget.max(1));
                valart().set_scan(root, from, |m| {
                    seen += 1;
                    if keep(m) {
                        out.push(m.clone());
                        used += page_cost(m);
                    }
                    let go = out.len() < count && seen < budget && used < bytes;
                    if !go {
                        last = Some((valart().scan_order_key(m), m.as_slice().to_vec()));
                    }
                    go
                });
                Ok((out, last))
            }
        }
    }
}
