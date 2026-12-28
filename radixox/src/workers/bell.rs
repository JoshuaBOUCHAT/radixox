//! Sommeil et réveil d'un thread qui dort dans son propre anneau : il attend ainsi le réseau
//! et l'autre thread au même endroit.
//!
//! Pas de réveil perdu : le dormeur écrit [`ASLEEP`] **puis** relit sa file ; l'autre publie
//! **puis** lit le mot. Avec une barrière complète entre les deux de chaque côté, l'un des
//! deux au moins voit l'autre.

use core::sync::atomic::{AtomicU32, Ordering, fence};
use core::time::Duration;

use rustix::time::Timespec;

use crate::ring::{self, Ring, Sqe, flags};

const AWAKE: u32 = 0;
const ASLEEP: u32 = 1;

/// Mot de sommeil d'un thread, seul sur sa ligne. À zéro : réveillé.
#[repr(C, align(64))]
#[derive(Default)]
pub struct Bell(AtomicU32);

impl Bell {
    pub const fn new() -> Self {
        Self(AtomicU32::new(AWAKE))
    }

    /// Le thread dort et c'est à nous de le réveiller, par [`ring_sqe`](Self::ring_sqe) ou
    /// [`ring_now`](Self::ring_now). Vrai une seule fois par sommeil. À appeler après avoir
    /// publié ; s'il est réveillé, ne coûte qu'une barrière et une lecture.
    #[inline]
    pub fn must_ring(&self) -> bool {
        fence(Ordering::SeqCst);
        self.0.load(Ordering::Relaxed) == ASLEEP && self.0.swap(AWAKE, Ordering::Relaxed) == ASLEEP
    }

    /// Réveil à joindre à un `enter` qu'on fait de toute façon ; sans CQE s'il réussit.
    pub fn ring_sqe(&self) -> Sqe {
        Sqe::futex_wake(self.0.as_ptr(), 1).flags(flags::SKIP_SUCCESS)
    }

    /// Sommeil annoncé par un thread qui ne dort pas dans un anneau : relire ensuite sa file,
    /// dormir si elle est vide, puis [`awake`](Self::awake).
    pub fn announce(&self) {
        self.0.store(ASLEEP, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    /// Dort sur le mot jusqu'à un réveil, après [`announce`](Self::announce) ; peut revenir
    /// sans raison, ou après `timeout`.
    pub fn wait(&self, timeout: Option<Duration>) {
        let timeout = timeout.and_then(|t| Timespec::try_from(t).ok());
        let _ = rustix::thread::futex::wait(&self.0, rustix::thread::futex::Flags::PRIVATE, ASLEEP, timeout.as_ref());
    }

    pub fn awake(&self) {
        self.0.store(AWAKE, Ordering::Relaxed);
    }

    /// Réveil sans condition, même si un autre était déjà dû ([`must_ring`](Self::must_ring)
    /// l'a rendu, mais son SQE n'est jamais parti). Le mot d'abord : un dormeur qui n'a pas
    /// encore armé son attente la voit alors refusée (`EAGAIN`) au lieu de rater le réveil.
    pub fn ring_always(&self) {
        fence(Ordering::SeqCst);
        self.0.store(AWAKE, Ordering::Relaxed);
        self.ring_now();
    }

    /// Réveil immédiat (un appel système, qui ne bloque pas), après [`must_ring`](Self::must_ring).
    pub fn ring_now(&self) {
        let _ = rustix::thread::futex::wake(&self.0, rustix::thread::futex::Flags::PRIVATE, 1);
    }
}

/// Côté dormeur : l'attente futex reste armée d'un sommeil à l'autre quand c'est l'anneau
/// qui l'a réveillé.
pub struct Sleeper<'a> {
    bell: &'a Bell,
    user_data: u64,
    armed: bool,
}

impl<'a> Sleeper<'a> {
    /// `user_data` : celui de l'attente futex, à passer à [`rang`](Self::rang) à son CQE.
    pub fn new(bell: &'a Bell, user_data: u64) -> Self {
        Self { bell, user_data, armed: false }
    }

    /// Soumet la SQ et, si `idle` le confirme une fois le sommeil annoncé, dort par `wait`
    /// jusqu'à une complétion. `wait` fait l'`enter` : il choisit son délai.
    pub fn sleep(&mut self, ring: &mut Ring, idle: impl FnOnce() -> bool, wait: impl FnOnce(&Ring) -> ring::Result<usize>) -> ring::Result<()> {
        if !self.armed {
            let sqe = Sqe::futex_wait_private(self.bell.0.as_ptr(), ASLEEP).user_data(self.user_data);
            // SAFETY: le mot vit autant que l'anneau (`'a`, contrat du worker).
            if unsafe { ring.push(&sqe) }.is_err() {
                // SQ pleine : elle part sans dormir, le tour suivant armera.
                return ring.submit().map(drop);
            }
            self.armed = true;
        }
        self.bell.0.store(ASLEEP, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        // Du travail est arrivé entre-temps : pas de sommeil. L'attente, si elle part avec
        // une soumission suivante, finit alors en `EAGAIN` ou reste armée : les deux vont.
        let r = if idle() { wait(ring).map(drop) } else { Ok(()) };
        self.bell.0.store(AWAKE, Ordering::Relaxed);
        r
    }

    /// CQE de l'attente futex (réveil, ou `EAGAIN` : déjà réveillé) : à armer de nouveau.
    pub fn rang(&mut self) {
        self.armed = false;
    }
}
