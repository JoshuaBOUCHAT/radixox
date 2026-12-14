//! Petit Hash compact (`Tag::HashSmall`) : tout le Hash dans un seul bloc du pool, sans
//! objet par champ ni par valeur. Au-delà des seuils, le Hash passe en valart.
//!
//! ```text
//! [n u8][cap u8][data u16][size u16][pad 2]   en-tête, 8 o
//! [empreinte u8 × cap][flen u8 × cap][vlen u8 × cap]
//! [f0 v0 f1 v1 …]                              data octets, ordre d'insertion
//! ```
//!
//! Recherche : les empreintes (un octet de hash du champ) des `n` entrées sont comparées
//! huit par huit (SWAR) ; un candidat est vérifié par sa longueur puis `memcmp`. Le
//! décalage d'une entrée est la somme des longueurs qui la précèdent (n ≤ [`MAX_ENTRIES`]).
//!
//! Les tableaux ont `cap` places (paliers 4, 8, 16, 32) pour qu'un ajout ne les déplace
//! pas ; changer de palier ou manquer de place recopie le bloc. Écraser une valeur de même
//! longueur se fait en place ; sinon la fin des données glisse (`memmove`).
//!
//! Le bloc appartient à la valeur du nœud oxidart : le modifier, c'est modifier le nœud
//! (`value_mut` → barrière de save, qui en garde une copie : [`deep_clone`]). Objet de
//! structure du pool : le GC le déplace d'un bloc, il ne contient aucun pointeur.

#[allow(unused_imports)]
use crate::prelude::*;
use core::ptr;

use radixox_lib::pool;

/// Entrées au plus : au-delà, valart.
pub(crate) const MAX_ENTRIES: usize = 32;
/// Longueur maximale d'un champ ou d'une valeur (`u8`) : au-delà, valart.
pub(crate) const MAX_LEN: usize = 255;
/// Données au plus (champs et valeurs) : au-delà, valart.
pub(crate) const MAX_DATA: usize = 4096;
const HEADER: usize = 8;

/// Une paire peut-elle vivre dans un bloc ?
#[inline]
pub(crate) fn fits(field: &[u8], value: &[u8]) -> bool {
    field.len() <= MAX_LEN && value.len() <= MAX_LEN
}

/// Empreinte d'un champ : un octet de hash (longueur et premiers / derniers octets).
#[inline]
fn fingerprint(f: &[u8]) -> u8 {
    let n = f.len();
    let (a, b) = if n >= 8 {
        (
            u64::from_le_bytes(f[..8].try_into().unwrap()),
            u64::from_le_bytes(f[n - 8..].try_into().unwrap()),
        )
    } else {
        let mut a = 0u64;
        for (i, &x) in f.iter().enumerate() {
            a |= (x as u64) << (8 * i);
        }
        (a, 0)
    };
    let h = (a ^ b.rotate_left(29) ^ (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    (h >> 56) as u8
}

#[inline]
unsafe fn n(p: *const u8) -> usize {
    unsafe { *p as usize }
}
#[inline]
unsafe fn cap(p: *const u8) -> usize {
    unsafe { *p.add(1) as usize }
}
#[inline]
unsafe fn data_len(p: *const u8) -> usize {
    unsafe { (p.add(2) as *const u16).read() as usize }
}
#[inline]
unsafe fn set_data_len(p: *mut u8, d: usize) {
    unsafe { (p.add(2) as *mut u16).write(d as u16) }
}
#[inline]
unsafe fn fps(p: *const u8) -> *mut u8 {
    unsafe { p.add(HEADER) as *mut u8 }
}
#[inline]
unsafe fn flens(p: *const u8) -> *mut u8 {
    unsafe { p.add(HEADER + cap(p)) as *mut u8 }
}
#[inline]
unsafe fn vlens(p: *const u8) -> *mut u8 {
    unsafe { p.add(HEADER + 2 * cap(p)) as *mut u8 }
}
#[inline]
unsafe fn data(p: *const u8) -> *mut u8 {
    unsafe { p.add(HEADER + 3 * cap(p)) as *mut u8 }
}

/// Nombre de champs.
#[inline]
pub(crate) unsafe fn len(p: *const u8) -> usize {
    unsafe { n(p) }
}

/// Taille du bloc vivant `p` (multiple de 8).
#[inline]
pub(crate) unsafe fn block_bytes(p: *const u8) -> usize {
    unsafe { (p.add(4) as *const u16).read() as usize }
}

/// Palier de capacité des tableaux pour `k` entrées.
#[inline]
fn cap_for(k: usize) -> usize {
    k.max(4).next_power_of_two()
}

/// Bloc vide aux tableaux de `cap` places et `room` octets de données.
fn alloc(cap: usize, room: usize) -> *mut u8 {
    debug_assert!(cap <= MAX_ENTRIES);
    let size = (HEADER + 3 * cap + room + 7) & !7;
    unsafe {
        // Pool des structures, aligné sur 8 (MEMORY_ARCH.md §17.4) ; taille multiple de 8.
        let p = pool::struct_alloc(size);
        assert!(!p.is_null(), "petit Hash : allocation");
        *p = 0;
        *p.add(1) = cap as u8;
        set_data_len(p, 0);
        (p.add(4) as *mut u16).write(size as u16);
        p
    }
}

/// Place libre pour des données.
#[inline]
unsafe fn room(p: *const u8) -> usize {
    unsafe { block_bytes(p) - HEADER - 3 * cap(p) - data_len(p) }
}

/// Bloc vide.
pub(crate) fn empty() -> *mut u8 {
    alloc(4, 0)
}

/// Libère le bloc.
///
/// # Safety
/// `p` est un bloc vivant, possédé ; il ne doit plus être utilisé.
pub(crate) unsafe fn free(p: *mut u8) {
    unsafe { pool::struct_free(p, block_bytes(p)) }
}

/// Copie profonde (le bloc ne contient aucun pointeur), pour une image de save.
///
/// # Safety
/// `p` est un bloc vivant.
pub(crate) unsafe fn deep_clone(p: *const u8) -> *mut u8 {
    unsafe {
        let size = block_bytes(p);
        let q = pool::struct_alloc(size);
        assert!(!q.is_null(), "petit Hash : allocation");
        ptr::copy_nonoverlapping(p, q, size);
        q
    }
}

/// Entrée `i` : (champ, valeur), empruntés au bloc.
///
/// # Safety
/// `p` est un bloc vivant, `i < len(p)` ; invalidés par toute modification.
pub(crate) unsafe fn entry<'a>(p: *const u8, i: usize) -> (&'a [u8], &'a [u8]) {
    unsafe {
        let (fl, vl) = (flens(p), vlens(p));
        let mut off = 0;
        for j in 0..i {
            off += *fl.add(j) as usize + *vl.add(j) as usize;
        }
        let (f, v) = (*fl.add(i) as usize, *vl.add(i) as usize);
        let d = data(p).add(off);
        (core::slice::from_raw_parts(d, f), core::slice::from_raw_parts(d.add(f), v))
    }
}

/// Itère les entrées dans l'ordre d'insertion.
///
/// # Safety
/// `p` est un bloc vivant, non modifié pendant l'itération.
pub(crate) unsafe fn iter<'a>(p: *const u8) -> Iter<'a> {
    Iter { p, i: 0, off: 0, _l: core::marker::PhantomData }
}

pub(crate) struct Iter<'a> {
    p: *const u8,
    i: usize,
    off: usize,
    _l: core::marker::PhantomData<&'a [u8]>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a [u8], &'a [u8]);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        unsafe {
            if self.i >= n(self.p) {
                return None;
            }
            let (f, v) = (*flens(self.p).add(self.i) as usize, *vlens(self.p).add(self.i) as usize);
            let d = data(self.p).add(self.off);
            self.i += 1;
            self.off += f + v;
            Some((core::slice::from_raw_parts(d, f), core::slice::from_raw_parts(d.add(f), v)))
        }
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let r = unsafe { n(self.p) } - self.i;
        (r, Some(r))
    }
}

impl ExactSizeIterator for Iter<'_> {}

/// Position et décalage des données de `field`.
///
/// # Safety
/// `p` est un bloc vivant.
#[inline]
unsafe fn find(p: *const u8, field: &[u8]) -> Option<(usize, usize)> {
    unsafe {
        let k = n(p);
        if k == 0 || field.len() > MAX_LEN {
            return None;
        }
        let fp = fingerprint(field) as u64 * 0x0101_0101_0101_0101;
        let (fs, fl, vl) = (fps(p), flens(p), vlens(p));
        // candidats : octets de l'empreinte égaux, huit par huit. Le tableau a `cap` ≥ 4
        // places suivies de 2 × cap octets de longueurs : la lecture de 8 octets reste
        // dans le bloc ; les octets au-delà de `k` sont masqués.
        let (mut off, mut j) = (0usize, 0usize);
        let mut base = 0;
        while base < k {
            let w = (fs.add(base) as *const u64).read_unaligned() ^ fp;
            let mut hit = (w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080) as u64;
            if k - base < 8 {
                hit &= (1u64 << (8 * (k - base))) - 1;
            }
            while hit != 0 {
                let i = base + (hit.trailing_zeros() / 8) as usize;
                hit &= hit - 1;
                // décalage de l'entrée i (candidats croissants)
                while j < i {
                    off += *fl.add(j) as usize + *vl.add(j) as usize;
                    j += 1;
                }
                if *fl.add(i) as usize == field.len()
                    && core::slice::from_raw_parts(data(p).add(off), field.len()) == field
                {
                    return Some((i, off));
                }
            }
            base += 8;
        }
        None
    }
}

/// Valeur de `field`.
///
/// # Safety
/// `p` est un bloc vivant ; la tranche est invalidée par toute modification.
#[inline]
pub(crate) unsafe fn get<'a>(p: *const u8, field: &[u8]) -> Option<&'a [u8]> {
    unsafe {
        find(p, field).map(|(i, off)| {
            core::slice::from_raw_parts(data(p).add(off + field.len()), *vlens(p).add(i) as usize)
        })
    }
}

/// Recopie le bloc avec des tableaux de `new_cap` places et au moins `room` octets libres.
unsafe fn regrow(p: &mut *mut u8, new_cap: usize, room: usize) {
    unsafe {
        let old = *p;
        let (k, d) = (n(old), data_len(old));
        let q = alloc(new_cap, d + room);
        ptr::copy_nonoverlapping(fps(old), fps(q), k);
        ptr::copy_nonoverlapping(flens(old), flens(q), k);
        ptr::copy_nonoverlapping(vlens(old), vlens(q), k);
        ptr::copy_nonoverlapping(data(old), data(q), d);
        *q = k as u8;
        set_data_len(q, d);
        free(old);
        *p = q;
    }
}

/// Résultat d'un [`set`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Set {
    Added,
    Updated,
    /// Hors des seuils : rien n'a changé, à l'appelant de passer en valart.
    TooBig,
}

/// Pose `field` = `value`.
///
/// # Safety
/// `*p` est un bloc vivant, possédé ; il peut être réalloué.
pub(crate) unsafe fn set(p: &mut *mut u8, field: &[u8], value: &[u8]) -> Set {
    unsafe {
        if !fits(field, value) {
            return Set::TooBig;
        }
        if let Some((i, off)) = find(*p, field) {
            let old = *vlens(*p).add(i) as usize;
            let new = value.len();
            if new != old {
                let d = data_len(*p);
                if d - old + new > MAX_DATA {
                    return Set::TooBig;
                }
                if new > old && room(*p) < new - old {
                    let k = n(*p);
                    regrow(p, cap(*p), (new - old) + (d + new - old) / 8);
                    debug_assert_eq!(n(*p), k);
                }
                // la fin glisse derrière la nouvelle valeur
                let at = off + field.len();
                let tail = data(*p).add(at + old);
                ptr::copy(tail, data(*p).add(at + new), d - at - old);
                set_data_len(*p, d - old + new);
                *vlens(*p).add(i) = new as u8;
            }
            ptr::copy_nonoverlapping(value.as_ptr(), data(*p).add(off + field.len()), new);
            return Set::Updated;
        }
        let (k, d) = (n(*p), data_len(*p));
        let add = field.len() + value.len();
        if k == MAX_ENTRIES || d + add > MAX_DATA {
            return Set::TooBig;
        }
        if k == cap(*p) || room(*p) < add {
            // un huitième de marge : les ajouts successifs ne recopient pas à chaque fois
            regrow(p, cap_for(k + 1), add + (d + add) / 8);
        }
        let q = *p;
        *fps(q).add(k) = fingerprint(field);
        *flens(q).add(k) = field.len() as u8;
        *vlens(q).add(k) = value.len() as u8;
        ptr::copy_nonoverlapping(field.as_ptr(), data(q).add(d), field.len());
        ptr::copy_nonoverlapping(value.as_ptr(), data(q).add(d + field.len()), value.len());
        *q = (k + 1) as u8;
        set_data_len(q, d + add);
        Set::Added
    }
}

/// Retire `field` ; l'ordre des suivants est gardé.
///
/// # Safety
/// `p` est un bloc vivant, possédé.
pub(crate) unsafe fn remove(p: *mut u8, field: &[u8]) -> bool {
    unsafe {
        let Some((i, off)) = find(p, field) else {
            return false;
        };
        let (k, d) = (n(p), data_len(p));
        let gone = *flens(p).add(i) as usize + *vlens(p).add(i) as usize;
        ptr::copy(data(p).add(off + gone), data(p).add(off), d - off - gone);
        for a in [fps(p), flens(p), vlens(p)] {
            ptr::copy(a.add(i + 1), a.add(i), k - i - 1);
        }
        *p = (k - 1) as u8;
        set_data_len(p, d - gone);
        true
    }
}

/// Bloc rempli avec `pairs` (champs distincts) ; `None` hors des seuils.
pub(crate) fn from_pairs<F: AsRef<[u8]>, V: AsRef<[u8]>>(pairs: &[(F, V)]) -> Option<*mut u8> {
    if pairs.len() > MAX_ENTRIES {
        return None;
    }
    let mut d = 0;
    for (f, v) in pairs {
        let (f, v) = (f.as_ref(), v.as_ref());
        if !fits(f, v) {
            return None;
        }
        d += f.len() + v.len();
    }
    if d > MAX_DATA {
        return None;
    }
    let mut p = alloc(cap_for(pairs.len()), d);
    for (f, v) in pairs {
        // doublons possibles (HSET k f a f b) : le dernier gagne
        if unsafe { set(&mut p, f.as_ref(), v.as_ref()) } == Set::TooBig {
            unsafe { free(p) };
            return None;
        }
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    #[allow(unused_imports)]
    use std::{dbg, eprintln, print, println, thread_local};
    use super::*;
    use std::collections::BTreeMap;

    fn check(p: *const u8, model: &[(Vec<u8>, Vec<u8>)]) {
        unsafe {
            assert_eq!(len(p), model.len());
            let got: Vec<(Vec<u8>, Vec<u8>)> = iter(p).map(|(f, v)| (f.to_vec(), v.to_vec())).collect();
            assert_eq!(got, model);
            for (i, (f, v)) in model.iter().enumerate() {
                assert_eq!(get(p, f), Some(&v[..]));
                let (ef, ev) = entry(p, i);
                assert_eq!((ef, ev), (&f[..], &v[..]));
            }
            assert_eq!(get(p, b"absent-field"), None);
            assert!(HEADER + 3 * cap(p) + data_len(p) <= block_bytes(p));
        }
    }

    /// Modèle : ordre d'insertion, comme le bloc (un Vec), contre un tirage d'opérations.
    #[test]
    fn model_random_ops() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..200 {
            let mut p = empty();
            let mut model: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            let fields = 1 + (round % 40) as u64;
            for _ in 0..400 {
                let f = format!("f{}", rnd() % fields).into_bytes();
                let f = if rnd() % 7 == 0 { [f.clone(), vec![b'x'; (rnd() % 30) as usize]].concat() } else { f };
                match rnd() % 3 {
                    0 | 1 => {
                        let v = vec![b'a' + (rnd() % 26) as u8; (rnd() % 120) as usize];
                        let r = unsafe { set(&mut p, &f, &v) };
                        let pos = model.iter().position(|(mf, _)| *mf == f);
                        match r {
                            Set::Added => {
                                assert!(pos.is_none());
                                model.push((f, v));
                            }
                            Set::Updated => model[pos.unwrap()].1 = v,
                            Set::TooBig => {
                                let d: usize = model.iter().map(|(a, b)| a.len() + b.len()).sum();
                                assert!(model.len() == MAX_ENTRIES || d + f.len() + v.len() > MAX_DATA);
                            }
                        }
                    }
                    _ => {
                        let removed = unsafe { remove(p, &f) };
                        let pos = model.iter().position(|(mf, _)| *mf == f);
                        assert_eq!(removed, pos.is_some());
                        if let Some(i) = pos {
                            model.remove(i);
                        }
                    }
                }
                check(p, &model);
            }
            let c = unsafe { deep_clone(p) };
            check(c, &model);
            unsafe {
                free(p);
                free(c);
            }
        }
    }

    #[test]
    fn from_pairs_dedup_and_limits() {
        let p = from_pairs(&[(&b"a"[..], &b"1"[..]), (b"b", b"2"), (b"a", b"3")]).unwrap();
        check(p, &[(b"a".to_vec(), b"3".to_vec()), (b"b".to_vec(), b"2".to_vec())]);
        unsafe { free(p) };
        assert!(from_pairs(&[(&b"a"[..], &[0u8; 256][..])]).is_none());
        let many: Vec<(Vec<u8>, Vec<u8>)> = (0..33).map(|i| (format!("{i}").into_bytes(), vec![])).collect();
        assert!(from_pairs(&many).is_none());
        let _ = BTreeMap::<u8, u8>::new();
    }

    #[test]
    fn long_fields_fingerprint() {
        let mut p = empty();
        let fields: Vec<Vec<u8>> = (0..32).map(|i| format!("{:0>40}", i).into_bytes()).collect();
        for f in &fields {
            assert_eq!(unsafe { set(&mut p, f, f) }, Set::Added);
        }
        for f in &fields {
            assert_eq!(unsafe { get(p, f) }, Some(&f[..]));
        }
        unsafe { free(p) };
    }
}
