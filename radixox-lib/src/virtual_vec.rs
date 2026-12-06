//! Tableau sur une réservation virtuelle à lui (MEMORY_ARCH.md §20.3).
//!
//! La capacité est réservée d'un coup (`MAP_NORESERVE`, `MADV_NOHUGEPAGE`) : rien n'est
//! résident avant d'être écrit, les éléments ne bougent jamais (pas de réallocation, une
//! adresse prise reste valable tant que l'élément vit), et les pages au-delà de la longueur
//! se rendent au système ([`VirtualVec::release`]). Pages de 4 Kio : la première écriture ne
//! prend jamais 2 Mio sous THP `always`. La promotion des zones de 2 Mio pleines (§20.3)
//! viendra avec `Region`.
//!
//! Chaque page touchée est comptée au registre des pages ([`crate::pages`]) avant d'être
//! écrite, rendue au registre quand elle est rendue au système.

use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

use crate::pages::{PAGE, Tranches};
use crate::sys::{self, Advice};

pub struct VirtualVec<T> {
    ptr: NonNull<T>,
    cap: usize,
    len: usize,
    /// Octets peut-être résidents depuis le début (plus haute longueur depuis le dernier
    /// rendu).
    touched: usize,
    pages: Tranches,
    _own: PhantomData<T>,
}

impl<T> VirtualVec<T> {
    /// Réserve `cap` éléments, sans rien rendre résident. `None` si le noyau refuse la
    /// réservation.
    pub fn new(cap: usize) -> Option<Self> {
        assert!(size_of::<T>() != 0, "VirtualVec : type de taille nulle");
        assert!(align_of::<T>() <= PAGE);
        let bytes = Self::bytes_for(cap);
        let p = sys::map_anon(bytes, true).ok()?;
        // Avant toute écriture : sous THP `always`, la première faute prendrait 2 Mio.
        // SAFETY: plage qu'on vient de mapper.
        unsafe { sys::advise(p, bytes, Advice::LinuxNoHugepage) };
        Some(Self {
            ptr: NonNull::new(p.cast()).expect("mmap non nul"),
            cap,
            len: 0,
            touched: 0,
            pages: Tranches::new(p as usize, PAGE),
            _own: PhantomData,
        })
    }

    fn bytes_for(cap: usize) -> usize {
        cap.checked_mul(size_of::<T>()).expect("VirtualVec : réservation trop grande").max(1).next_multiple_of(PAGE)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Éléments réservés (jamais plus).
    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Ajoute `v` à la fin ; `Err(v)` si la réservation est pleine.
    #[inline]
    pub fn try_push(&mut self, v: T) -> Result<(), T> {
        if self.len == self.cap {
            return Err(v);
        }
        let end = (self.len + 1) * size_of::<T>();
        if end > self.touched {
            self.touched = end;
            self.pages.ensure(end);
        }
        // SAFETY: `len < cap`, dans la réservation ; case non initialisée.
        unsafe { self.ptr.as_ptr().add(self.len).write(v) };
        self.len += 1;
        Ok(())
    }

    /// Ajoute `v` à la fin ; panique si la réservation est pleine.
    #[inline]
    pub fn push(&mut self, v: T) {
        if self.try_push(v).is_err() {
            panic!("VirtualVec plein ({} éléments)", self.cap);
        }
    }

    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        (self.len > 0).then(|| {
            self.len -= 1;
            // SAFETY: case initialisée, sortie de la longueur avant d'être lue.
            unsafe { self.ptr.as_ptr().add(self.len).read() }
        })
    }

    /// Détruit les éléments à partir de `len` ; les pages restent (voir [`Self::release`]).
    pub fn truncate(&mut self, len: usize) {
        while self.len > len {
            drop(self.pop());
        }
    }

    pub fn clear(&mut self) {
        self.truncate(0);
    }

    /// Octets de pages entières au-delà de la longueur, peut-être résidents : ce que
    /// [`Self::release`] rendrait.
    pub fn releasable(&self) -> usize {
        let from = (self.len * size_of::<T>()).next_multiple_of(PAGE);
        self.touched.next_multiple_of(PAGE).saturating_sub(from)
    }

    /// Rend au système les pages entières au-delà de la longueur (`MADV_DONTNEED`).
    /// Coût en proportion des pages tenues : à l'appelant de choisir quand (hystérésis).
    pub fn release(&mut self) {
        let from = (self.len * size_of::<T>()).next_multiple_of(PAGE);
        let to = self.touched.next_multiple_of(PAGE);
        if to > from {
            // SAFETY: pages de la réservation sans élément vivant.
            unsafe { sys::advise((self.ptr.as_ptr() as *mut u8).add(from), to - from, Advice::LinuxDontNeed) };
            self.pages.shrink(from);
        }
        self.touched = self.touched.min(from);
    }

    /// Octets comptés au registre des pages pour ce tableau.
    pub fn charged(&self) -> usize {
        self.pages.bytes()
    }

    /// Octets résidents mesurés (`mincore`).
    pub fn resident(&self) -> u64 {
        crate::resident::region(self.ptr.as_ptr() as usize, self.touched, Self::bytes_for(self.cap))
    }
}

impl<T> Deref for VirtualVec<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        // SAFETY: `len` éléments initialisés à partir de `ptr`.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T> DerefMut for VirtualVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: idem, accès exclusif.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl<T> Drop for VirtualVec<T> {
    fn drop(&mut self) {
        self.clear();
        // SAFETY: réservation à nous, plus aucun élément vivant ; `pages` rend son compte.
        unsafe { sys::unmap(self.ptr.as_ptr().cast(), Self::bytes_for(self.cap)) };
    }
}

// SAFETY: possède ses éléments comme un `Vec<T>`.
unsafe impl<T: Send> Send for VirtualVec<T> {}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    use super::*;
    use crate::pages::charged;
    use alloc::rc::Rc;

    #[test]
    fn grows_without_moving_and_counts_pages() {
        let c0 = charged();
        let mut v: VirtualVec<[u64; 4]> = VirtualVec::new(1 << 20).unwrap();
        assert_eq!(charged(), c0, "rien de compté avant la première écriture");
        assert_eq!(v.resident(), 0);
        v.push([1; 4]);
        let first = &v[0] as *const _;
        assert_eq!(v.charged(), PAGE);
        // 32 o par élément : 128 par page.
        for i in 1..1000u64 {
            v.push([i; 4]);
        }
        assert_eq!(&v[0] as *const _, first, "jamais déplacé");
        assert_eq!(v.charged(), (1000 * 32usize).next_multiple_of(PAGE));
        assert_eq!(charged() - c0, v.charged() as u64);
        assert!(v.resident() >= v.charged() as u64);
        assert_eq!(v[999], [999; 4]);
        drop(v);
        assert_eq!(charged(), c0);
    }

    #[test]
    fn release_gives_back_whole_pages_only() {
        let c0 = charged();
        let mut v: VirtualVec<u64> = VirtualVec::new(1 << 16).unwrap();
        for i in 0..4096u64 {
            v.push(i);
        }
        // 4096 × 8 o = 8 pages.
        assert_eq!(v.charged(), 8 * PAGE);
        v.truncate(1000); // 8000 o : la page 1 est entamée, gardée.
        assert_eq!(v.releasable(), 6 * PAGE);
        v.release();
        assert_eq!(v.charged(), 2 * PAGE);
        assert_eq!(v.releasable(), 0);
        assert_eq!(v[999], 999);
        // La place rendue se réécrit et se recompte.
        for i in 1000..2000u64 {
            v.push(i);
        }
        assert_eq!(v.charged(), 4 * PAGE);
        assert!((0..2000).all(|i| v[i] == i as u64));
        v.clear();
        v.release();
        assert_eq!(v.charged(), 0);
        drop(v);
        assert_eq!(charged(), c0);
    }

    #[test]
    fn full_reservation_and_drops() {
        let mut v: VirtualVec<Rc<u32>> = VirtualVec::new(3).unwrap();
        let r = Rc::new(7);
        for _ in 0..3 {
            v.push(r.clone());
        }
        assert!(v.try_push(r.clone()).is_err());
        assert_eq!(Rc::strong_count(&r), 4);
        v.truncate(1);
        assert_eq!(Rc::strong_count(&r), 2);
        drop(v);
        assert_eq!(Rc::strong_count(&r), 1);
    }
}
