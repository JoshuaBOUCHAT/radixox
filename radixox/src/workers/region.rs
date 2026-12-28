//! Mémoire d'un worker : une seule région, de taille connue d'avance, découpée au lancement.

use core::ptr::NonNull;

use radixox_lib::pages;
use rustix::io::Errno;

use crate::thread::{GUARD, Mapping};

/// Alignement minimal d'un morceau : deux morceaux ne partagent jamais une ligne de cache.
const LINE: usize = 64;

/// Région découpée par le début. Toutes ses pages sont écrites et comptées au registre à la
/// création : la mémoire d'un worker ne bouge plus ensuite.
pub struct Region {
    map: Mapping,
    used: usize,
}

impl Region {
    /// `len` : somme des [`Region::cost`] des morceaux à prendre.
    pub fn new(len: usize) -> Result<Self, Errno> {
        let map = Mapping::new(len)?;
        pages::charge(map.len());
        let r = Self { map, used: 0 };
        for off in (0..r.map.len()).step_by(pages::PAGE) {
            // SAFETY: dans la région, à nous seuls.
            unsafe { r.map.ptr().add(off).write_volatile(0) };
        }
        Ok(r)
    }

    /// Octets que prend au plus un morceau de `n` `T`.
    pub const fn cost<T>(n: usize) -> usize {
        assert!(align_of::<T>() <= LINE);
        (n * size_of::<T>()).next_multiple_of(LINE)
    }

    /// Octets que prend au plus une pile de `len` octets, page de garde et alignement compris.
    pub const fn stack_cost(len: usize) -> usize {
        len.next_multiple_of(GUARD) + 2 * GUARD
    }

    /// `n` `T` à zéro, alignés sur une ligne de cache. `None` : la région est trop petite.
    pub fn take<T>(&mut self, n: usize) -> Option<NonNull<T>> {
        self.carve(Self::cost::<T>(n), LINE).map(NonNull::cast)
    }

    /// Pile d'au moins `len` octets au-dessus d'une page de garde ; rend son sommet.
    pub fn take_stack(&mut self, len: usize) -> Result<NonNull<u8>, Errno> {
        let len = len.next_multiple_of(GUARD);
        let base = self.carve(GUARD + len, GUARD).ok_or(Errno::NOMEM)?;
        self.map.guard(base.as_ptr() as usize - self.map.ptr().as_ptr() as usize, GUARD)?;
        // SAFETY: fin du morceau qu'on vient de prendre.
        Ok(unsafe { base.add(GUARD + len) })
    }

    fn carve(&mut self, len: usize, align: usize) -> Option<NonNull<u8>> {
        // `map` est alignée sur la page : aligner le décalage aligne l'adresse.
        let at = self.used.next_multiple_of(align);
        let end = at.checked_add(len)?;
        if end > self.map.len() {
            return None;
        }
        self.used = end;
        // SAFETY: `at <= end <= len` de la région.
        Some(unsafe { self.map.ptr().add(at) })
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        pages::credit(self.map.len());
    }
}
