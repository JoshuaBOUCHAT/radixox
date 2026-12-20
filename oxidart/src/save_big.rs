//! Pile des grosses valeurs d'une save (SAVE_DESIGN.md, « Pile des grosses valeurs ») :
//! une valeur trop grosse pour être recopiée dans les correctifs au vidage de son nœud
//! (chaîne au-delà de `COW_INLINE_MAX`) y est gardée par un clone (rc + 1, aucune copie)
//! avec sa clé, puis la save la dépile en priorité dans le flux des correctifs.
//!
//! **Mémoire** : des blocs de [`BLOCK`] octets **prêtés par l'appelant** (tampons de la
//! pioche de la save, côté serveur). Faute de bloc prêté libre, la pile en **emprunte**
//! un au tas (compté dans les données, comme tout le tas) : 64 Kio pour un millier de
//! valeurs, au lieu de recopier chaque valeur. Un bloc emprunté est rendu au tas dès
//! qu'il est vide, ou remplacé par un tampon prêté dès qu'il s'en libère un
//! ([`replace_stolen`](BigStack::replace_stolen)) ; tant qu'il y en a, le serveur gare
//! les écrivains (SAVE_DESIGN.md, « Budget fixe, rien de plus »).
//!
//! **Entrée**, dans un bloc, empilée vers le haut, son en-tête au sommet :
//!
//! ```text
//! [clé][valeur]…[valeur][en-tête]
//! valeur   = [len u32 de la clé secondaire][charge 8 o][clé secondaire]
//! charge   = SharedByte (clone)  |  poignée u32 + longueur u32 (membre de ZSet)
//! en-tête  = Head { klen, body, skip, count, ty, flags, exp }
//! ```
//!
//! Le format ne dépend pas du type : la clé secondaire (champ d'un Hash, score d'un
//! membre de ZSet, vide sinon) reste en ligne. Une entrée = les valeurs d'une clé, écrites
//! en **un** enregistrement : l'émetteur la **réserve** ([`BigStack::claim`]), lit ses
//! valeurs dans l'ordre d'empilement ([`BigStack::next`]) pendant que d'autres entrées
//! arrivent par-dessus, puis la marque écrite ([`BigStack::release`]) ; sa place revient
//! quand elle arrive au sommet. Une entrée tient dans un bloc ; une entrée trop grande
//! (clé énorme) n'est pas empilée.

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::alloc::{alloc, dealloc, Layout};
use core::mem::size_of;
use core::ptr::{self, NonNull};

use radixox_lib::shared_byte::SharedByte;

/// Taille d'un bloc prêté.
pub const BLOCK: usize = 64 << 10;

/// En-tête d'une entrée, au sommet de son entrée.
#[derive(Clone, Copy)]
#[repr(C, packed)]
struct Head {
    /// Longueur de la clé.
    klen: u32,
    /// Octets des valeurs (entre la clé et l'en-tête).
    body: u32,
    /// Octets des valeurs déjà parties (depuis le début du corps : une entrée réservée se
    /// lit dans l'ordre d'empilement).
    skip: u32,
    /// Valeurs restantes.
    count: u32,
    /// Type d'enregistrement (`format::T_*`).
    ty: u8,
    flags: u8,
    exp: u64,
}

/// L'entrée a une échéance.
const F_EXP: u8 = 1;
/// Ses valeurs sont des poignées (membres de ZSet, gardés par la save) : rien à rendre.
const F_HANDLES: u8 = 2;
/// Sa valeur est un conteneur (idx, cardinal ; gardé par sa propre barrière) : rien à
/// rendre.
const F_CONT: u8 = 16;
/// Réservée par un émetteur ([`Claim`]) : plus rien ne s'y ajoute.
const F_CLAIMED: u8 = 4;
/// Écrite : sa place revient quand elle arrive au sommet.
const F_DEAD: u8 = 8;

const HEAD: usize = size_of::<Head>();
/// Début fixe d'une valeur : longueur de la clé secondaire, puis la charge (pointeur ou
/// poignée). La clé secondaire suit.
const SLOT_HEAD: usize = size_of::<u32>() + PAYLOAD;
/// Charge d'une valeur : un `SharedByte`, ou une poignée et sa longueur.
const PAYLOAD: usize = size_of::<SharedByte>();
const _: () = assert!(PAYLOAD == 2 * size_of::<u32>());

/// Octets d'une valeur de clé secondaire `sec` dans un bloc.
pub(crate) const fn slot_len(sec: usize) -> usize {
    SLOT_HEAD + sec
}

/// Une valeur gardée.
pub(crate) enum Val {
    /// Clone possédé (rc + 1).
    Bytes(SharedByte),
    /// Poignée d'un membre de ZSet (libération différée jusqu'à la fin de la save) et la
    /// longueur de ses octets utiles.
    Handle { h: u32, len: u32 },
    /// Conteneur T0 (racine ou en-tête, cardinal T0 des Hash/Set) : sa vue T0 est gardée
    /// par sa propre barrière, sa libération différée jusqu'à la fin de la save.
    Cont { idx: u32, card: u32 },
}

impl Val {
    pub(crate) fn len(&self) -> usize {
        match self {
            Val::Bytes(b) => b.len(),
            Val::Handle { len, .. } => *len as usize,
            // ses octets restent comptés par son type : rien de plus tenu par la pile
            Val::Cont { .. } => 0,
        }
    }
}

/// Alignement d'un bloc emprunté au tas (une ligne de cache).
const STOLEN_ALIGN: usize = 64;

fn stolen_layout() -> Layout {
    Layout::from_size_align(BLOCK, STOLEN_ALIGN).expect("taille de bloc")
}

/// Un bloc et ses octets occupés (depuis le début) : prêté par l'appelant, ou emprunté
/// au tas (`stolen`, libéré ici).
struct Block {
    ptr: NonNull<u8>,
    used: usize,
    stolen: bool,
}

/// Entrée réservée par un émetteur : son bloc et la fin de son en-tête (stables : une
/// entrée ne bouge pas, un bloc remplacé garde sa place).
pub(crate) struct Claim {
    block: usize,
    end: usize,
    pub(crate) ty: u8,
    pub(crate) exp: Option<u64>,
    /// Valeurs à écrire (au moment de la réservation).
    pub(crate) count: u32,
}

#[derive(Default)]
pub(crate) struct BigStack {
    /// Blocs ; `0..=top` contiennent des entrées (le sommet dans `top`), ceux au-delà
    /// sont vides (prêts d'avance).
    blocks: Vec<Block>,
    top: usize,
    /// Valeurs gardées, et leurs octets (ce que la pile tient en vie).
    count: usize,
    held: u64,
    /// Blocs empruntés au tas en service.
    stolen: usize,
    /// Emprunts au tas depuis le début de la save.
    steals: u64,
}

impl BigStack {
    /// Prête un bloc de [`BLOCK`] octets.
    ///
    /// # Safety
    /// `ptr` vaut pour [`BLOCK`] octets, à la pile seule jusqu'à ce qu'elle le rende
    /// ([`take_empty`](Self::take_empty), ou l'oubli à [`clear`](Self::clear)).
    pub(crate) unsafe fn lend(&mut self, ptr: NonNull<u8>) {
        self.blocks.push(Block { ptr, used: 0, stolen: false });
    }

    /// Emprunte un bloc au tas : `false` si l'allocation échoue.
    fn steal(&mut self) -> bool {
        // SAFETY: taille non nulle.
        let Some(ptr) = NonNull::new(unsafe { alloc(stolen_layout()) }) else { return false };
        self.blocks.push(Block { ptr, used: 0, stolen: true });
        self.stolen += 1;
        self.steals += 1;
        true
    }

    /// Rend au tas le bloc emprunté `i` (vide, ou son contenu recopié ailleurs).
    fn free_stolen(&mut self, i: usize) {
        let b = self.blocks.remove(i);
        debug_assert!(b.stolen);
        // SAFETY: alloué par `steal` avec ce layout ; les valeurs qu'il portait sont
        // parties (écrites ou recopiées bit à bit ailleurs).
        unsafe { dealloc(b.ptr.as_ptr(), stolen_layout()) };
        self.stolen -= 1;
    }

    /// Blocs empruntés vides (au-delà du sommet, ou le sommet vide) rendus au tas tout de
    /// suite.
    fn free_stolen_empties(&mut self) {
        for i in (0..self.blocks.len()).rev() {
            let b = &self.blocks[i];
            if b.stolen && b.used == 0 && i >= self.top {
                self.free_stolen(i);
            }
        }
        if self.top >= self.blocks.len() {
            self.top = self.blocks.len().saturating_sub(1);
        }
    }

    /// Remplace un bloc emprunté par le bloc prêté `ptr` (contenu recopié, emprunt rendu
    /// au tas) : `false` s'il n'y en a pas, `ptr` reste alors à l'appelant.
    ///
    /// # Safety
    /// Comme [`lend`](Self::lend).
    pub(crate) unsafe fn replace_stolen(&mut self, ptr: NonNull<u8>) -> bool {
        let Some(i) = self.blocks.iter().position(|b| b.stolen) else { return false };
        let (old, used) = (self.blocks[i].ptr, self.blocks[i].used);
        // SAFETY: deux blocs distincts de `BLOCK` octets ; les valeurs sont déplacées bit
        // à bit, l'ancien bloc est libéré sans les rendre.
        unsafe {
            ptr::copy_nonoverlapping(old.as_ptr(), ptr.as_ptr(), used);
            dealloc(old.as_ptr(), stolen_layout());
        }
        self.blocks[i] = Block { ptr, used, stolen: false };
        self.stolen -= 1;
        true
    }

    /// Blocs empruntés au tas en service.
    pub(crate) fn stolen(&self) -> usize {
        self.stolen
    }

    /// Emprunts au tas depuis le début de la save.
    pub(crate) fn steals(&self) -> u64 {
        self.steals
    }

    /// Un bloc de plus serait utile : aucun, ou pas de bloc vide d'avance et le sommet à
    /// moitié plein.
    pub(crate) fn wants_block(&self) -> bool {
        match self.blocks.last() {
            None => true,
            Some(last) => self.top + 1 == self.blocks.len() && last.used >= BLOCK / 2,
        }
    }

    /// Rend un bloc prêté vide en trop (on en garde un) : à rendre à la pioche.
    pub(crate) fn take_empty(&mut self) -> Option<NonNull<u8>> {
        self.free_stolen_empties();
        let spare = self.blocks.len() > self.top + 1 && self.blocks[self.top].used < BLOCK / 2;
        let all_empty = self.blocks.len() > 1 && self.blocks.iter().all(|b| b.used == 0);
        if !(spare || all_empty) {
            return None;
        }
        let b = self.blocks.pop()?;
        debug_assert!(!b.stolen, "emprunts vides déjà rendus");
        if self.top >= self.blocks.len() {
            self.top = self.blocks.len().saturating_sub(1);
        }
        Some(b.ptr)
    }

    /// Valeurs gardées.
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    /// Octets des valeurs gardées en vie.
    pub(crate) fn held(&self) -> u64 {
        self.held
    }

    /// Blocs prêtés ou empruntés (vides ou non).
    pub(crate) fn blocks(&self) -> usize {
        self.blocks.len()
    }

    fn at(&self, b: usize, off: usize) -> *mut u8 {
        // SAFETY: `off ≤ BLOCK`, dans le bloc (contrat de `lend`, ou `steal`).
        unsafe { self.blocks[b].ptr.as_ptr().add(off) }
    }

    /// En-tête de l'entrée qui finit à `end` dans le bloc `b`.
    fn head_at(&self, b: usize, end: usize) -> Head {
        // SAFETY: une entrée finit par son en-tête, écrit par `push`.
        unsafe { ptr::read_unaligned(self.at(b, end - HEAD).cast::<Head>()) }
    }

    fn put_head_at(&mut self, b: usize, end: usize, h: Head) {
        // SAFETY: en-tête d'une entrée écrite par `push`, dans le bloc.
        unsafe { ptr::write_unaligned(self.at(b, end - HEAD).cast::<Head>(), h) };
    }

    /// Début de l'entrée d'en-tête `h` qui finit à `end`.
    fn start_of(h: &Head, end: usize) -> usize {
        end - HEAD - h.body as usize - h.klen as usize
    }

    /// En-tête de l'entrée du sommet.
    fn head(&self) -> Option<Head> {
        let b = self.blocks.get(self.top)?;
        (b.used > 0).then(|| self.head_at(self.top, b.used))
    }

    /// Écrit `bytes` au sommet du bloc `top`, qui a la place.
    fn put(&mut self, bytes: &[u8]) {
        let used = self.blocks[self.top].used;
        debug_assert!(used + bytes.len() <= BLOCK);
        // SAFETY: place vérifiée par l'appelant ; source hors des blocs.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.at(self.top, used), bytes.len()) };
        self.blocks[self.top].used += bytes.len();
    }

    fn put_slot(&mut self, sec: &[u8], val: Val) {
        self.put(&(sec.len() as u32).to_le_bytes());
        let used = self.blocks[self.top].used;
        let p = self.at(self.top, used);
        // SAFETY: place vérifiée ; la valeur est déplacée dans le bloc (rendue à l'écriture
        // ou par `clear`).
        unsafe {
            match val {
                Val::Bytes(b) => ptr::write_unaligned(p.cast::<SharedByte>(), b),
                Val::Handle { h: a, len: b } | Val::Cont { idx: a, card: b } => {
                    ptr::write_unaligned(p.cast::<u32>(), a);
                    ptr::write_unaligned(p.add(4).cast::<u32>(), b);
                }
            }
        }
        self.blocks[self.top].used += PAYLOAD;
        self.put(sec);
    }

    /// Le sommet a la place d'une entrée de `need` octets, au besoin dans le bloc suivant
    /// (vide, ou emprunté au tas) : `false` sinon.
    fn room_for(&mut self, need: usize) -> bool {
        if need > BLOCK {
            return false;
        }
        if self.blocks.get(self.top).is_some_and(|b| b.used + need <= BLOCK) {
            return true;
        }
        let next = if self.blocks.get(self.top).is_none_or(|b| b.used == 0) { self.top } else { self.top + 1 };
        if next >= self.blocks.len() && !self.steal() {
            return false;
        }
        self.top = next.min(self.blocks.len() - 1);
        true
    }


    /// Empile la valeur `val` de `key` (clé secondaire `sec`) : ajoutée à l'entrée du
    /// sommet si elle a la même clé, le même type et la même échéance (et n'est pas
    /// réservée), sinon dans une entrée neuve. Pas de place (entrée plus grande qu'un
    /// bloc, tas épuisé) : la valeur est rendue, à recopier par l'appelant.
    pub(crate) fn push(&mut self, key: &[u8], ty: u8, exp: Option<u64>, sec: &[u8], val: Val) -> Result<(), Val> {
        let slot = slot_len(sec.len());
        let len = val.len() as u64;
        let flags = Self::flags(exp, &val);
        if let Some(mut h) = self.head()
            && h.ty == ty
            && h.flags == flags
            && { h.exp } == exp.unwrap_or(0)
            && self.blocks[self.top].used + slot <= BLOCK
            && self.top_key(&h) == key
        {
            // la valeur prend la place de l'en-tête, qui remonte
            self.blocks[self.top].used -= HEAD;
            self.put_slot(sec, val);
            self.blocks[self.top].used += HEAD;
            h.body += slot as u32;
            h.count += 1;
            let end = self.blocks[self.top].used;
            self.put_head_at(self.top, end, h);
        } else {
            if !self.room_for(key.len() + slot + HEAD) {
                return Err(val);
            }
            self.new_entry(key, ty, flags, exp);
            self.add_to_entry(sec, val, slot);
        }
        self.count += 1;
        self.held += len;
        Ok(())
    }

    /// Empile toutes les valeurs `vals` de `key` dans **une seule** entrée neuve (un seul
    /// enregistrement à l'écriture : morceau d'un bloc de List). `body` : octets des
    /// valeurs (somme des [`slot_len`]). Pas de place : rien n'est pris, `false`.
    pub(crate) fn push_entry(&mut self, key: &[u8], ty: u8, exp: Option<u64>, body: usize, vals: impl Iterator<Item = (Vec<u8>, Val)>) -> bool {
        if !self.room_for(key.len() + body + HEAD) {
            return false;
        }
        let mut first = true;
        for (sec, val) in vals {
            if first {
                self.new_entry(key, ty, Self::flags(exp, &val), exp);
                first = false;
            }
            let len = val.len() as u64;
            let slot = slot_len(sec.len());
            self.add_to_entry(&sec, val, slot);
            self.count += 1;
            self.held += len;
        }
        true
    }

    fn flags(exp: Option<u64>, val: &Val) -> u8 {
        (if exp.is_some() { F_EXP } else { 0 })
            | match val {
                Val::Bytes(_) => 0,
                Val::Handle { .. } => F_HANDLES,
                Val::Cont { .. } => F_CONT,
            }
    }

    /// Entrée vide de `key` au sommet (la place est vérifiée).
    fn new_entry(&mut self, key: &[u8], ty: u8, flags: u8, exp: Option<u64>) {
        self.put(key);
        self.blocks[self.top].used += HEAD;
        let end = self.blocks[self.top].used;
        let h = Head { klen: key.len() as u32, body: 0, skip: 0, count: 0, ty, flags, exp: exp.unwrap_or(0) };
        self.put_head_at(self.top, end, h);
    }

    /// Une valeur de plus à l'entrée du sommet (place vérifiée).
    fn add_to_entry(&mut self, sec: &[u8], val: Val, slot: usize) {
        let end = self.blocks[self.top].used;
        let mut h = self.head_at(self.top, end);
        self.blocks[self.top].used -= HEAD;
        self.put_slot(sec, val);
        self.blocks[self.top].used += HEAD;
        h.body += slot as u32;
        h.count += 1;
        let end = self.blocks[self.top].used;
        self.put_head_at(self.top, end, h);
    }

    /// Clé de l'entrée du sommet d'en-tête `h`.
    fn top_key(&self, h: &Head) -> &[u8] {
        self.key_at(self.top, self.blocks[self.top].used, h)
    }

    fn key_at(&self, b: usize, end: usize, h: &Head) -> &[u8] {
        let start = Self::start_of(h, end);
        // SAFETY: entrée écrite par `push` : clé à `start`, `klen` octets.
        unsafe { core::slice::from_raw_parts(self.at(b, start), h.klen as usize) }
    }

    /// Réserve l'entrée vivante la plus haute (ni réservée, ni écrite) : sa clé dans
    /// `key`. Ses valeurs se lisent ensuite dans l'ordre d'empilement
    /// ([`next`](Self::next)), même si d'autres entrées arrivent par-dessus.
    pub(crate) fn claim(&mut self, key: &mut Vec<u8>) -> Option<Claim> {
        for b in (0..=self.top.min(self.blocks.len().checked_sub(1)?)).rev() {
            let mut end = self.blocks[b].used;
            while end > 0 {
                let mut h = self.head_at(b, end);
                if h.flags & (F_CLAIMED | F_DEAD) == 0 && h.count > 0 {
                    key.clear();
                    key.extend_from_slice(self.key_at(b, end, &h));
                    h.flags |= F_CLAIMED;
                    self.put_head_at(b, end, h);
                    let exp = (h.flags & F_EXP != 0).then_some(h.exp);
                    return Some(Claim { block: b, end, ty: h.ty, exp, count: h.count });
                }
                end = Self::start_of(&h, end);
            }
        }
        None
    }

    /// Valeur suivante de l'entrée réservée `c` (clé secondaire dans `sec`), sortie de la
    /// pile : `None` quand elles sont toutes parties.
    pub(crate) fn next(&mut self, c: &Claim, sec: &mut Vec<u8>) -> Option<Val> {
        let mut h = self.head_at(c.block, c.end);
        if h.count == 0 {
            return None;
        }
        let at = Self::start_of(&h, c.end) + h.klen as usize + h.skip as usize;
        let p = self.at(c.block, at);
        // SAFETY: valeur écrite par `put_slot` à `at` ; sa charge est déplacée hors du
        // bloc (le compte de l'en-tête dit qu'elle n'y est plus).
        let (val, slen) = unsafe {
            let slen = ptr::read_unaligned(p.cast::<u32>()) as usize;
            let q = p.add(4);
            let (a, b) = (ptr::read_unaligned(q.cast::<u32>()), ptr::read_unaligned(q.add(4).cast::<u32>()));
            let val = if h.flags & F_HANDLES != 0 {
                Val::Handle { h: a, len: b }
            } else if h.flags & F_CONT != 0 {
                Val::Cont { idx: a, card: b }
            } else {
                Val::Bytes(ptr::read_unaligned(q.cast::<SharedByte>()))
            };
            sec.clear();
            sec.extend_from_slice(core::slice::from_raw_parts(p.add(SLOT_HEAD), slen));
            (val, slen)
        };
        h.skip += slot_len(slen) as u32;
        h.count -= 1;
        self.put_head_at(c.block, c.end, h);
        self.count -= 1;
        self.held -= val.len() as u64;
        Some(val)
    }

    /// L'entrée réservée `c` est écrite : sa place revient dès qu'elle est au sommet.
    pub(crate) fn release(&mut self, c: Claim) {
        let mut h = self.head_at(c.block, c.end);
        debug_assert_eq!({ h.count }, 0, "entrée écrite en entier");
        h.flags |= F_DEAD;
        self.put_head_at(c.block, c.end, h);
        self.reclaim();
    }

    /// Entrées écrites du sommet retirées, blocs vidés (emprunts rendus au tas).
    fn reclaim(&mut self) {
        while let Some(h) = self.head() {
            if h.flags & F_DEAD == 0 {
                break;
            }
            let end = self.blocks[self.top].used;
            self.blocks[self.top].used = Self::start_of(&h, end);
            while self.top > 0 && self.blocks[self.top].used == 0 {
                self.top -= 1;
            }
        }
        self.free_stolen_empties();
    }

    /// Fin de save : valeurs rendues (clones), blocs oubliés (l'appelant reprend les
    /// siens), emprunts rendus au tas.
    pub(crate) fn clear(&mut self) {
        for b in 0..self.blocks.len() {
            let mut end = self.blocks[b].used;
            while end > 0 {
                let h = self.head_at(b, end);
                if h.flags & (F_HANDLES | F_CONT) == 0 {
                    let mut at = Self::start_of(&h, end) + h.klen as usize + h.skip as usize;
                    for _ in 0..h.count {
                        let p = self.at(b, at);
                        // SAFETY: valeur pas encore partie, écrite par `put_slot`.
                        unsafe {
                            let slen = ptr::read_unaligned(p.cast::<u32>()) as usize;
                            drop(ptr::read_unaligned(p.add(4).cast::<SharedByte>()));
                            at += slot_len(slen);
                        }
                    }
                }
                end = Self::start_of(&h, end);
            }
            self.blocks[b].used = 0;
        }
        for i in (0..self.blocks.len()).rev() {
            if self.blocks[i].stolen {
                self.free_stolen(i);
            }
        }
        self.blocks.clear();
        self.top = 0;
        self.count = 0;
        self.held = 0;
        self.steals = 0;
    }
}

impl Drop for BigStack {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(n: usize) -> (Vec<Box<[u8]>>, BigStack) {
        let mem: Vec<Box<[u8]>> = (0..n).map(|_| vec![0u8; BLOCK].into_boxed_slice()).collect();
        let mut s = BigStack::default();
        for m in &mem {
            // SAFETY: boîtes gardées pendant le test, à la pile seule.
            unsafe { s.lend(NonNull::new(m.as_ptr().cast_mut()).unwrap()) };
        }
        (mem, s)
    }

    fn big(i: usize) -> Val {
        Val::Bytes(SharedByte::from_slice(&vec![(i % 251) as u8; 20_000 + i]))
    }

    fn bytes(v: Val) -> SharedByte {
        match v {
            Val::Bytes(b) => b,
            _ => panic!("pas une chaîne"),
        }
    }

    /// Toute l'entrée du sommet : clé, puis `(clé secondaire, valeur)` dans l'ordre.
    fn take(s: &mut BigStack) -> Option<(Vec<u8>, u8, Option<u64>, Vec<(Vec<u8>, SharedByte)>)> {
        let mut key = Vec::new();
        let c = s.claim(&mut key)?;
        let (ty, exp) = (c.ty, c.exp);
        let mut vals = Vec::new();
        let mut sec = Vec::new();
        while let Some(v) = s.next(&c, &mut sec) {
            vals.push((sec.clone(), bytes(v)));
        }
        s.release(c);
        Some((key, ty, exp, vals))
    }

    #[test]
    fn entries_with_secondary_keys_and_expiry() {
        let (_mem, mut s) = blocks(1);
        s.push(b"a", 1, None, b"", big(0)).ok().unwrap();
        s.push(b"b", 1, Some(7), b"f1", big(1)).ok().unwrap();
        s.push(b"b", 1, Some(7), b"f2", big(2)).ok().unwrap(); // même entrée
        assert_eq!(s.len(), 3);
        assert_eq!(s.held(), (60_000 + 3) as u64);
        let (k, _, exp, vals) = take(&mut s).unwrap();
        assert_eq!((&k[..], exp, vals.len()), (&b"b"[..], Some(7), 2));
        assert_eq!((&vals[0].0[..], vals[0].1.len()), (&b"f1"[..], 20_001), "ordre d'empilement");
        assert_eq!((&vals[1].0[..], vals[1].1.len()), (&b"f2"[..], 20_002));
        let (k, _, exp, vals) = take(&mut s).unwrap();
        assert_eq!((&k[..], exp, vals[0].1[0]), (&b"a"[..], None, 0));
        assert!(take(&mut s).is_none());
        assert_eq!((s.len(), s.held()), (0, 0));
    }

    #[test]
    fn claimed_entry_survives_pushes_on_top() {
        let (_mem, mut s) = blocks(1);
        s.push(b"a", 1, None, b"", big(0)).ok().unwrap();
        s.push(b"a", 1, None, b"", big(1)).ok().unwrap();
        let mut key = Vec::new();
        let c = s.claim(&mut key).unwrap();
        let mut sec = Vec::new();
        assert_eq!(bytes(s.next(&c, &mut sec).unwrap()).len(), 20_000);
        // arrivées pendant l'écriture : entrée neuve (la réservée ne grossit plus)
        s.push(b"a", 1, None, b"", big(2)).ok().unwrap();
        s.push(b"z", 1, None, b"", big(3)).ok().unwrap();
        assert_eq!(bytes(s.next(&c, &mut sec).unwrap()).len(), 20_001);
        assert!(s.next(&c, &mut sec).is_none());
        s.release(c);
        assert_eq!(s.len(), 2);
        let (k, ..) = take(&mut s).unwrap();
        assert_eq!(k, b"z");
        let (k, _, _, vals) = take(&mut s).unwrap();
        assert_eq!((&k[..], vals[0].1.len()), (&b"a"[..], 20_002));
        assert!(take(&mut s).is_none());
        assert_eq!(s.blocks[0].used, 0, "places rendues, entrée morte comprise");
    }

    #[test]
    fn full_block_borrows_from_heap_then_frees_it() {
        let (_mem, mut s) = blocks(1);
        let mut n = 0;
        while s.stolen() == 0 {
            s.push(format!("key{n:0>1000}").as_bytes(), 1, None, b"", big(n)).ok().unwrap();
            n += 1;
        }
        assert!(n > 30, "{n} entrées de 1 Kio dans 64 Kio");
        assert_eq!((s.blocks(), s.steals()), (2, 1));
        let (k, ..) = take(&mut s).unwrap();
        assert_eq!(k, format!("key{:0>1000}", n - 1).as_bytes());
        assert_eq!(s.stolen(), 0, "emprunt rendu dès qu'il est vide");
        for i in (0..n - 1).rev() {
            let (k, _, _, vals) = take(&mut s).unwrap();
            assert_eq!(k, format!("key{i:0>1000}").as_bytes());
            assert_eq!(vals[0].1.len(), 20_000 + i);
        }
        assert!(take(&mut s).is_none());
        assert_eq!(s.blocks(), 1, "le bloc prêté reste");
        assert!(s.take_empty().is_none(), "un bloc gardé");
    }

    #[test]
    fn push_entry_keeps_one_entry_or_nothing() {
        let (_mem, mut s) = blocks(1);
        let vals: Vec<SharedByte> = (0..10).map(|i| SharedByte::from_slice(&[i as u8; 3])).collect();
        let body = vals.len() * slot_len(0);
        assert!(s.push_entry(&7u32.to_le_bytes(), 9, None, body, vals.iter().map(|v| (Vec::new(), Val::Bytes(v.clone())))));
        let (k, ty, _, got) = take(&mut s).unwrap();
        assert_eq!((&k[..], ty, got.len()), (&7u32.to_le_bytes()[..], 9, 10));
        assert!(got.iter().enumerate().all(|(i, (_, v))| v[0] == i as u8), "dans l'ordre");
        assert!(!s.push_entry(b"k", 9, None, BLOCK, core::iter::empty()), "trop grande : refusée");
    }

    #[test]
    fn handles_are_not_dropped() {
        let mut s = BigStack::default();
        s.push(b"z", 1, None, &[1; 8], Val::Handle { h: 42, len: 30_000 }).ok().unwrap();
        assert_eq!((s.held(), s.stolen()), (30_000, 1));
        let mut key = Vec::new();
        let c = s.claim(&mut key).unwrap();
        let mut sec = Vec::new();
        match s.next(&c, &mut sec) {
            Some(Val::Handle { h, len }) => assert_eq!((h, len, &sec[..]), (42, 30_000, &[1u8; 8][..])),
            _ => panic!("poignée attendue"),
        }
        s.release(c);
        assert_eq!(s.stolen(), 0);
    }

    #[test]
    fn clear_drops_values_left_in_a_claimed_entry() {
        let mut s = BigStack::default();
        let v = SharedByte::from_slice(&[5u8; 20_000]);
        s.push(b"a", 1, None, b"", Val::Bytes(v.clone())).ok().unwrap();
        s.push(b"a", 1, None, b"", Val::Bytes(v.clone())).ok().unwrap();
        let mut key = Vec::new();
        let c = s.claim(&mut key).unwrap();
        let mut sec = Vec::new();
        drop(s.next(&c, &mut sec));
        s.clear();
        assert_eq!((s.stolen(), s.blocks(), s.len()), (0, 0, 0));
        assert_eq!(v.rc(), 1, "clones rendus");
    }

    #[test]
    fn entry_larger_than_a_block_is_refused() {
        let (_mem, mut s) = blocks(1);
        assert!(s.push(&vec![0u8; BLOCK], 1, None, b"", big(0)).is_err());
        assert!(s.push(b"k", 1, None, b"", big(0)).is_ok());
    }
}
