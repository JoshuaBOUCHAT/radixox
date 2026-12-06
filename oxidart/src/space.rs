//! Espaces internes (ROOTS_DESIGN.md §3–4) : registres du serveur rangés dans l'arbre, sous
//! les racines réservées `1..ROOTS`, pour qu'ils soient déplaçables (GC, compactage) comme
//! les clés.
//!
//! Chaque espace est un type [`Space`] (racine, COW, comptage) ; les opérations sont
//! génériques et monomorphisées. Un espace sans COW n'est jamais capturé par la save :
//! la barrière oublie ses nœuds (`OxidArt::cow_off`). Un espace non compté ne touche pas
//! `key_count` (`DBSIZE`). Aucune valeur interne n'a d'échéance ; l'éviction les ignore
//! (`Tag::is_internal`). Rien de tout ça dans une fenêtre AMAC.
//!
//! Valeurs : [`Tag::Pos`] (un `u32`) et [`Tag::Subs`] (liste d'entrées `u64` d'un canal ou
//! d'un motif, un bloc contigu du pool, module [`subs`]).

#[allow(unused_imports)]
use crate::prelude::*;

use crate::node::EntryRef;
use crate::value::{RawVal, Tag, ValUnion};
use crate::{KEYS, Loc, OxidArt, PrefixHit};

/// Un espace de noms de l'arbre, sous sa racine réservée.
pub trait Space {
    const ROOT: u32;
    /// Barrière de save (seulement [`Keys`]).
    const COW: bool = false;
    /// Compté dans `key_count` / `DBSIZE` (seulement [`Keys`]).
    const COUNTED: bool = false;
}

/// L'arbre des clés.
pub struct Keys;
impl Space for Keys {
    const ROOT: u32 = KEYS;
    const COW: bool = true;
    const COUNTED: bool = true;
}

macro_rules! internal {
    ($($(#[$m:meta])* $name:ident = $root:expr;)*) => {$(
        $(#[$m])*
        pub struct $name;
        impl Space for $name {
            const ROOT: u32 = $root;
        }
    )*};
}

internal! {
    /// Canaux de SUBSCRIBE : canal → [`Tag::Subs`].
    Channels = 1;
    /// Motifs de PSUBSCRIBE, rangés tels quels : motif → [`Tag::Subs`].
    Patterns = 2;
    /// Index inverse par connexion : `slot · genre · nom` → [`Tag::Pos`].
    ByConn = 3;
    /// Clés attendues par les commandes bloquantes (réservé, ROOTS_DESIGN.md §6).
    Blocked = 4;
    /// Clés de WATCH (réservé, §7).
    Watched = 5;
    /// CLIENT TRACKING (réservé).
    Tracking = 6;
}

const _: () = assert!(Tracking::ROOT < crate::ROOTS);

/// Valeur d'un espace interne, lue.
#[derive(Debug, Clone, Copy)]
pub enum SpaceVal<'a> {
    Pos(u32),
    Subs(&'a [u64]),
}

impl SpaceVal<'_> {
    /// # Safety
    /// `tag` désigne le champ actif de `val`.
    unsafe fn view(tag: Tag, val: &ValUnion) -> SpaceVal<'_> {
        unsafe {
            match tag {
                Tag::Pos => SpaceVal::Pos(val.integer as u32),
                Tag::Subs => SpaceVal::Subs(subs::entries(val.ptr)),
                _ => panic!("valeur de données dans un espace interne"),
            }
        }
    }
}

/// Liste d'entrées `u64` d'un canal ou d'un motif (ROOTS_DESIGN.md §5.2, D9) : un bloc
/// contigu `[len u32 | cap u32 | entrée × cap]` pris au pool des structures (≤ 16 Kio,
/// déplacé par le GC), à l'allocateur global au-delà. Capacités 2, 4, 8, 12, 16 puis
/// ×1,5, recopie à chaque changement ; rétrécie de moitié sous le quart.
pub mod subs {
    use radixox_lib::pool;

    const HEADER: usize = 8;

    #[inline]
    fn bytes_for(cap: u32) -> usize {
        HEADER + cap as usize * 8
    }

    /// Capacité qui suit `cap`.
    fn grow_cap(cap: u32) -> u32 {
        match cap {
            0..2 => 2,
            2..12 if cap < 8 => cap * 2,
            8 => 12,
            12 => 16,
            c => (c + c / 2 + 1) & !1,
        }
    }

    /// Plus petite capacité de la suite qui tient `n` entrées.
    fn cap_for(n: u32) -> u32 {
        let mut c = 2;
        while c < n {
            c = grow_cap(c);
        }
        c
    }

    #[inline]
    unsafe fn len(p: *const u8) -> u32 {
        unsafe { (p as *const u32).read() }
    }

    #[inline]
    unsafe fn cap(p: *const u8) -> u32 {
        unsafe { (p as *const u32).add(1).read() }
    }

    /// Taille du bloc vivant `p`.
    ///
    /// # Safety
    /// `p` est un bloc vivant.
    pub(crate) unsafe fn block_bytes(p: *const u8) -> usize {
        bytes_for(unsafe { cap(p) })
    }

    /// # Safety
    /// `p` est un bloc vivant, dont la durée de lecture ne dépasse pas sa vie.
    pub(crate) unsafe fn entries<'a>(p: *const u8) -> &'a [u64] {
        unsafe { core::slice::from_raw_parts(p.add(HEADER) as *const u64, len(p) as usize) }
    }

    unsafe fn entries_mut<'a>(p: *mut u8) -> &'a mut [u64] {
        unsafe { core::slice::from_raw_parts_mut(p.add(HEADER) as *mut u64, len(p) as usize) }
    }

    pub(crate) fn alloc(cap: u32) -> *mut u8 {
        // SAFETY: taille multiple de 8.
        let p = unsafe { pool::struct_alloc(bytes_for(cap)) };
        assert!(!p.is_null(), "liste d'abonnés : allocation");
        unsafe {
            (p as *mut u32).write(0);
            (p as *mut u32).add(1).write(cap);
        }
        p
    }

    /// # Safety
    /// `p` est un bloc vivant possédé ; plus utilisé après.
    pub(crate) unsafe fn free(p: *mut u8) {
        unsafe { pool::struct_free(p, block_bytes(p)) }
    }

    /// Recopie dans un bloc de capacité `new_cap` (≥ longueur).
    unsafe fn resize(p: &mut *mut u8, new_cap: u32) {
        unsafe {
            let n = len(*p);
            debug_assert!(new_cap >= n);
            let q = alloc(new_cap);
            core::ptr::copy_nonoverlapping((*p).add(HEADER), q.add(HEADER), n as usize * 8);
            (q as *mut u32).write(n);
            free(*p);
            *p = q;
        }
    }

    /// Ajoute `e` en fin ; rend sa position.
    ///
    /// # Safety
    /// `*p` est un bloc vivant possédé.
    pub(crate) unsafe fn push(p: &mut *mut u8, e: u64) -> u32 {
        unsafe {
            let n = len(*p);
            if n == cap(*p) {
                resize(p, grow_cap(n));
            }
            ((*p).add(HEADER) as *mut u64).add(n as usize).write(e);
            (*p as *mut u32).write(n + 1);
            n
        }
    }

    /// Remplace l'entrée `pos`.
    ///
    /// # Safety
    /// Comme [`push`] ; `pos < len`.
    pub(crate) unsafe fn set(p: *mut u8, pos: u32, e: u64) {
        unsafe { entries_mut(p)[pos as usize] = e }
    }

    /// Retire l'entrée `pos` ; la dernière vient à sa place (rendue, si ce n'est pas elle).
    /// Rend aussi « la liste est vide ».
    ///
    /// # Safety
    /// Comme [`push`] ; `pos < len`.
    pub(crate) unsafe fn swap_remove(p: &mut *mut u8, pos: u32) -> (Option<u64>, bool) {
        unsafe {
            let n = len(*p);
            assert!(pos < n, "position {pos} hors de la liste ({n})");
            let es = entries_mut(*p);
            let last = n - 1;
            let moved = (pos != last).then(|| {
                es[pos as usize] = es[last as usize];
                es[pos as usize]
            });
            (*p as *mut u32).write(last);
            let c = cap(*p);
            if last > 0 && c > 2 && last < c / 4 {
                let target = cap_for(c / 2).max(cap_for(last));
                if target < c {
                    resize(p, target);
                }
            }
            (moved, last == 0)
        }
    }

    #[cfg(test)]
    pub(crate) fn caps() -> alloc::vec::Vec<u32> {
        let mut v = alloc::vec![2];
        while *v.last().unwrap() < 100 {
            let c = grow_cap(*v.last().unwrap());
            v.push(c);
        }
        v
    }
}

impl OxidArt {
    /// Exécute `f` dans l'espace `S` : barrière en mode « oubli » si `S` n'a pas de COW,
    /// `key_count` remis en place si `S` n'est pas compté.
    #[inline]
    fn in_space<S: Space, R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        if S::COW && S::COUNTED {
            return f(self);
        }
        debug_assert!(!self.window.is_open(), "espace interne dans une fenêtre AMAC");
        let count = self.key_count;
        if !S::COUNTED {
            // les chemins d'écriture comptent toujours : loin de 0, aucun débordement (vérifié
            // en debug) avant la remise en place
            self.key_count = usize::MAX / 2;
        }
        self.cow_off = !S::COW;
        let r = f(self);
        self.cow_off = false;
        if !S::COUNTED {
            self.key_count = count;
        }
        r
    }

    /// Aucune valeur sous la racine de `S` (un test, avant toute recherche).
    #[inline]
    pub fn space_is_empty<S: Space>(&self) -> bool {
        let n = self.node(S::ROOT);
        n.len() == 0 && !n.has_val()
    }

    fn space_loc<S: Space>(&self, key: &[u8]) -> Option<Loc> {
        self.locate_from(S::ROOT, key)
    }

    /// Valeur de `key` dans `S`.
    pub fn space_get<S: Space>(&self, key: &[u8]) -> Option<SpaceVal<'_>> {
        let (tag, val, _) = self.loc_value(self.space_loc::<S>(key)?);
        // SAFETY: valeur de l'arbre, tag cohérent.
        Some(unsafe { SpaceVal::view(tag, val) })
    }

    /// Position rangée à `key` dans `S`.
    pub fn pos_get<S: Space>(&self, key: &[u8]) -> Option<u32> {
        match self.space_get::<S>(key)? {
            SpaceVal::Pos(p) => Some(p),
            SpaceVal::Subs(_) => panic!("pos_get : liste à {}", key.escape_ascii()),
        }
    }

    /// Range la position `pos` à `key` dans `S` (créée ou remplacée).
    pub fn pos_set<S: Space>(&mut self, key: &[u8], pos: u32) {
        self.in_space::<S, _>(|a| match a.space_loc::<S>(key) {
            Some(loc) => {
                let v = a.val_mut_at(loc);
                assert!(*v.tag == Tag::Pos, "pos_set : pas une position");
                *v.val = ValUnion { integer: pos as i64 };
            }
            None => {
                a.set_raw_from(key, S::ROOT, 0, RawVal::new(Tag::Pos, ValUnion { integer: pos as i64 }), None, None);
            }
        })
    }

    /// Retire `key` de `S` (sa valeur est libérée) ; `false` si absente.
    pub fn space_del<S: Space>(&mut self, key: &[u8]) -> bool {
        self.in_space::<S, _>(|a| match a.space_loc::<S>(key) {
            Some(loc) => {
                drop(a.remove_loc(loc));
                true
            }
            None => false,
        })
    }

    /// Chaque valeur de `S` dont la clé commence par `prefix`, dans l'ordre des octets.
    /// Lecture seule : collecter puis modifier.
    pub fn space_walk<S: Space>(&self, prefix: &[u8], mut f: impl FnMut(&[u8], SpaceVal<'_>)) {
        let mut path = Vec::new();
        // SAFETY (×2) : valeurs de l'arbre, tags cohérents.
        let mut each = |k: &[u8], tag: Tag, val: &ValUnion, _: Option<u64>| f(k, unsafe { SpaceVal::view(tag, val) });
        match self.find_prefix_from(S::ROOT, prefix, &mut path) {
            PrefixHit::None => {}
            PrefixHit::Node(idx) => self.walk(idx, &mut path, each),
            PrefixHit::Leaf { node, radix } => {
                if let Some(EntryRef::Leaf { tag, val, ttl, .. }) = self.node(node).get(radix) {
                    each(&path, tag, val, ttl);
                }
            }
        }
    }

    /// Valeurs de `S` dont la clé vérifie le glob Redis `glob` (DFA, élagage par préfixe).
    #[cfg(feature = "regex")]
    pub fn space_glob<S: Space>(
        &self,
        glob: &[u8],
        mut f: impl FnMut(&[u8], SpaceVal<'_>),
    ) -> Result<(), crate::regex::RegexError> {
        // SAFETY: valeurs de l'arbre, tags cohérents.
        self.glob_walk_from(S::ROOT, glob, &mut |k, tag, val| f(k, unsafe { SpaceVal::view(tag, val) }))
    }

    /// Entrées de la liste `key` de `S` (vide si absente).
    pub fn subs_get<S: Space>(&self, key: &[u8]) -> &[u64] {
        match self.space_get::<S>(key) {
            Some(SpaceVal::Subs(s)) => s,
            Some(SpaceVal::Pos(_)) => panic!("subs_get : position à {}", key.escape_ascii()),
            None => &[],
        }
    }

    /// Ajoute `e` en fin de la liste `key` de `S` (créée au besoin) ; rend sa position.
    pub fn subs_push<S: Space>(&mut self, key: &[u8], e: u64) -> u32 {
        self.in_space::<S, _>(|a| match a.space_loc::<S>(key) {
            Some(loc) => {
                let v = a.val_mut_at(loc);
                assert!(*v.tag == Tag::Subs, "subs_push : pas une liste");
                // SAFETY: bloc vivant tenu par le nœud.
                unsafe { subs::push(&mut v.val.ptr, e) }
            }
            None => {
                let mut p = subs::alloc(2);
                // SAFETY: bloc neuf.
                let pos = unsafe { subs::push(&mut p, e) };
                a.set_raw_from(key, S::ROOT, 0, RawVal::new(Tag::Subs, ValUnion { ptr: p }), None, None);
                pos
            }
        })
    }

    /// Remplace l'entrée `pos` de la liste `key` de `S`.
    pub fn subs_set<S: Space>(&mut self, key: &[u8], pos: u32, e: u64) {
        self.in_space::<S, _>(|a| {
            let loc = a.space_loc::<S>(key).expect("subs_set : liste absente");
            let v = a.val_mut_at(loc);
            assert!(*v.tag == Tag::Subs, "subs_set : pas une liste");
            // SAFETY: bloc vivant tenu par le nœud.
            unsafe { subs::set(v.val.ptr, pos, e) }
        })
    }

    /// Retire l'entrée `pos` de la liste `key` de `S` : la dernière prend sa place et est
    /// rendue (sa position a changé : à réécrire chez son propriétaire). Liste vide : la
    /// clé disparaît.
    pub fn subs_swap_remove<S: Space>(&mut self, key: &[u8], pos: u32) -> Option<u64> {
        self.in_space::<S, _>(|a| {
            let loc = a.space_loc::<S>(key).expect("subs_swap_remove : liste absente");
            let v = a.val_mut_at(loc);
            assert!(*v.tag == Tag::Subs, "subs_swap_remove : pas une liste");
            // SAFETY: bloc vivant tenu par le nœud.
            let (moved, empty) = unsafe { subs::swap_remove(&mut v.val.ptr, pos) };
            if empty {
                drop(a.remove_loc(loc));
            }
            moved
        })
    }

    /// Motifs de [`Patterns`] qui vérifient `channel` (ROOTS_DESIGN.md §5.4), chacun une
    /// fois avec sa liste d'abonnés. Descente de `channel` depuis la racine en comparant
    /// chaque octet de l'arbre (chemins compressés, radix, suffixes) : littéral égal →
    /// on continue, différent → branche coupée ; un octet spécial (`*` `?` `[` `\`) rend
    /// candidat tout ce qui est en dessous, vérifié par `glob_match` (sauf « préfixe +
    /// `*` », déjà vérifié par la descente). Un spécial n'est jamais suivi comme un
    /// littéral, même si `channel` contient le même octet. Coût : O(longueur du canal)
    /// plus un `glob_match` par candidat.
    #[cfg(feature = "regex")]
    pub fn patterns_matching(&self, channel: &[u8], mut f: impl FnMut(&[u8], &[u64])) {
        const SPECIAL: [u8; 4] = [b'*', b'?', b'[', b'\\'];
        let special = |b: u8| SPECIAL.contains(&b);
        // candidat : `lit` octets du motif déjà vérifiés littéralement
        let mut cand = |k: &[u8], lit: usize, tag: Tag, val: &ValUnion| {
            let fast = k.len() == lit + 1 && k[lit] == b'*';
            if fast || crate::regex::glob_match(k, channel) {
                // SAFETY: valeur de l'arbre, tag cohérent.
                if let SpaceVal::Subs(l) = unsafe { SpaceVal::view(tag, val) } {
                    f(k, l);
                }
            }
        };
        let mut path: Vec<u8> = Vec::new();
        // (nœud, octets du canal consommés après son radix, longueur de `path` avant son
        // radix, radix vers le nœud)
        let mut stack: Vec<(u32, usize, usize, Option<u8>)> = vec![(Patterns::ROOT, 0, 0, None)];
        'node: while let Some((idx, mut cur, plen, radix)) = stack.pop() {
            path.truncate(plen);
            path.extend(radix);
            let node = self.node(idx);
            let start = path.len();
            for (i, &b) in node.prefix.iter().enumerate() {
                if special(b) {
                    path.extend_from_slice(&node.prefix);
                    self.walk(idx, &mut path, |k, tag, val, _| cand(k, start + i, tag, val));
                    continue 'node;
                }
                if channel.get(cur) != Some(&b) {
                    continue 'node;
                }
                cur += 1;
            }
            path.extend_from_slice(&node.prefix);
            let base = path.len();
            if cur == channel.len() && node.has_val() {
                // motif sans spécial, égal au canal
                cand(&path, base, node.tag, &node.val);
            }
            // entrées spéciales : tout ce qui est dessous est candidat
            for sp in SPECIAL {
                match node.get(sp) {
                    None => {}
                    Some(EntryRef::Leaf { tag, val, sfx, .. }) => {
                        path.truncate(base);
                        path.push(sp);
                        path.extend_from_slice(sfx.map_or(&[][..], |p| p));
                        cand(&path, base, tag, val);
                    }
                    Some(EntryRef::Child(c)) => {
                        path.truncate(base);
                        path.push(sp);
                        path.extend_from_slice(&self.node(c).prefix);
                        self.walk(c, &mut path, |k, tag, val, _| cand(k, base, tag, val));
                    }
                }
            }
            path.truncate(base);
            // l'entrée littérale du prochain octet du canal
            let Some(&r) = channel.get(cur) else { continue };
            if special(r) {
                continue;
            }
            match node.get(r) {
                None => {}
                Some(EntryRef::Child(c)) => stack.push((c, cur + 1, base, Some(r))),
                Some(EntryRef::Leaf { tag, val, sfx, .. }) => {
                    let sfx: &[u8] = sfx.map_or(&[], |p| p);
                    path.push(r);
                    path.extend_from_slice(sfx);
                    let mut c = cur + 1;
                    let mut matched = true;
                    for (i, &b) in sfx.iter().enumerate() {
                        if special(b) {
                            cand(&path, base + 1 + i, tag, val);
                            matched = false;
                            break;
                        }
                        if channel.get(c) != Some(&b) {
                            matched = false;
                            break;
                        }
                        c += 1;
                    }
                    if matched && c == channel.len() {
                        cand(&path, path.len(), tag, val);
                    }
                }
            }
        }
    }
}
