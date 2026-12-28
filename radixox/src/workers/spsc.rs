//! File bornée à un producteur et un consommateur, dans une mémoire fournie par l'appelant.
//!
//! Par lots des deux côtés : [`Producer::push`] n'est visible qu'après [`Producer::publish`],
//! et les cases lues ne sont rendues qu'à [`Consumer::release`]. Une ligne de cache passe
//! ainsi d'un cœur à l'autre une fois par lot, pas une fois par message.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

use super::region::Region;

/// Compteur seul sur sa paire de lignes (le préchargeur matériel les prend par deux).
#[repr(C, align(128))]
struct Padded(AtomicU32);

/// Têtes partagées. Compteurs libres (modulo 2³²), masqués à l'accès.
struct Shared {
    /// Prochaine case à écrire, publiée par le producteur.
    tail: NonNull<Padded>,
    /// Prochaine case à lire, rendue par le consommateur.
    head: NonNull<Padded>,
}

/// La file est pleine : le message n'est pas pris.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full<T>(pub T);

pub struct Producer<T> {
    sh: Shared,
    slots: NonNull<T>,
    mask: u32,
    /// Prochaine case à écrire, pas forcément publiée.
    tail: u32,
    /// Dernière tête lue : relue seulement quand la file semble pleine.
    head: u32,
}

pub struct Consumer<T> {
    sh: Shared,
    slots: NonNull<T>,
    mask: u32,
    /// Prochaine case à lire, pas forcément rendue.
    head: u32,
    /// Dernière queue lue : relue seulement quand la file semble vide.
    tail: u32,
}

// SAFETY: chaque moitié n'écrit que son compteur ; les cases passent de l'une à l'autre par
// Release / Acquire. La vie de la mémoire est le contrat de `new`.
unsafe impl<T: Send> Send for Producer<T> {}
unsafe impl<T: Send> Send for Consumer<T> {}

/// Octets de [`Region`] pour une file de `cap` messages.
pub const fn cost<T>(cap: u32) -> usize {
    2 * (size_of::<Padded>() + align_of::<Padded>()) + Region::cost::<T>(cap as usize)
}

/// File de `cap` messages (puissance de deux) prise dans `region`. `None` : plus de place.
///
/// # Safety
/// `region` vit plus longtemps que les deux moitiés.
pub unsafe fn new<T: Copy + Send>(region: &mut Region, cap: u32) -> Option<(Producer<T>, Consumer<T>)> {
    assert!(cap.is_power_of_two() && cap <= 1 << 31);
    let slots = region.take::<T>(cap as usize)?;
    let (tail, head) = (counter(region)?, counter(region)?);
    let mask = cap - 1;
    Some((
        Producer { sh: Shared { tail, head }, slots, mask, tail: 0, head: 0 },
        Consumer { sh: Shared { tail, head }, slots, mask, head: 0, tail: 0 },
    ))
}

/// Compteur à zéro, aligné dans un morceau pris un peu trop grand.
fn counter(region: &mut Region) -> Option<NonNull<Padded>> {
    let raw = region.take::<u8>(size_of::<Padded>() + align_of::<Padded>())?;
    let pad = raw.align_offset(align_of::<Padded>());
    // SAFETY: `pad < align_of`, et le morceau a cette marge ; mémoire à zéro, valide.
    Some(unsafe { raw.add(pad) }.cast())
}

impl<T: Copy> Producer<T> {
    /// Écrit `v`, sans le montrer avant [`publish`](Self::publish).
    #[inline]
    pub fn push(&mut self, v: T) -> Result<(), Full<T>> {
        if !self.has_room() {
            return Err(Full(v));
        }
        // SAFETY: case rendue par le consommateur (Acquire ci-dessus), dans le tableau.
        unsafe { self.slots.add((self.tail & self.mask) as usize).write(v) };
        self.tail = self.tail.wrapping_add(1);
        Ok(())
    }

    /// Un [`push`](Self::push) réussira.
    #[inline]
    pub fn has_room(&mut self) -> bool {
        if self.tail.wrapping_sub(self.head) > self.mask {
            // SAFETY: compteur vivant (contrat de `new`).
            self.head = unsafe { self.sh.head.as_ref() }.0.load(Ordering::Acquire);
        }
        self.tail.wrapping_sub(self.head) <= self.mask
    }

    /// Montre tout ce qui est écrit. Ensuite seulement, [`Bell::must_ring`](super::bell::Bell::must_ring).
    #[inline]
    pub fn publish(&mut self) {
        // SAFETY: compteur vivant, seul écrivain.
        unsafe { self.sh.tail.as_ref() }.0.store(self.tail, Ordering::Release);
    }
}

impl<T: Copy> Consumer<T> {
    /// Prochain message. La case n'est rendue qu'à [`release`](Self::release).
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        if self.is_empty() {
            return None;
        }
        // SAFETY: case publiée (Acquire dans `is_empty`), pas encore rendue.
        let v = unsafe { self.slots.add((self.head & self.mask) as usize).read() };
        self.head = self.head.wrapping_add(1);
        Some(v)
    }

    /// Rend au producteur les cases lues.
    #[inline]
    pub fn release(&mut self) {
        // SAFETY: compteur vivant, seul écrivain.
        unsafe { self.sh.head.as_ref() }.0.store(self.head, Ordering::Release);
    }

    /// Rien à lire ; relit la queue du producteur si la file semble vide.
    #[inline]
    pub fn is_empty(&mut self) -> bool {
        if self.head == self.tail {
            // SAFETY: compteur vivant.
            self.tail = unsafe { self.sh.tail.as_ref() }.0.load(Ordering::Acquire);
        }
        self.head == self.tail
    }
}
