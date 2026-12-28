//! Threads sans libc ni `std` (SAVE_DESIGN.md, « Save brute + thread de fusion ») :
//! `clone(2)` direct, pile et données dans une [`Mapping`] à nous, fin attendue sur le mot
//! `tid` (`CLONE_CHILD_CLEARTID` : le noyau le remet à 0 et réveille le futex à la sortie
//! du thread, pile comprise).
//!
//! Règles pour le code d'un tel thread : il ne touche à rien du métier (allocateur global
//! mono-thread sans atomiques, slabs, statiques), n'alloue pas, ne panique pas, et ne fait
//! que des appels système directs. Il partage `%fs` avec le thread principal (pas de
//! `CLONE_SETTLS`) : le C lié n'y lit que le canari de la protection de pile, identique.
//! Masque de signaux hérité : les signaux bloqués du serveur (signalfd) le restent.
//!
//! Hors x86_64, [`spawn`] exécute la fonction sur place (repli bloquant).

#[allow(unused_imports)]
use crate::prelude::*;

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};

use rustix::io::Errno;
use rustix::mm::{MapFlags, MprotectFlags, ProtFlags};

/// Page de garde sous la pile : un débordement fait un SIGSEGV au lieu d'écraser la voisine.
pub const GUARD: usize = 4096;

/// Région anonyme privée (`MAP_NORESERVE`) : rien n'est résident avant d'être touché.
/// Démappée au drop.
pub struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    pub fn new(len: usize) -> Result<Self, Errno> {
        let len = len.next_multiple_of(GUARD);
        // SAFETY: nouvelle région anonyme, aucune adresse imposée.
        let p = unsafe {
            rustix::mm::mmap_anonymous(core::ptr::null_mut(), len, ProtFlags::READ | ProtFlags::WRITE, MapFlags::PRIVATE | MapFlags::NORESERVE)?
        };
        Ok(Self { ptr: NonNull::new(p.cast()).ok_or(Errno::NOMEM)?, len })
    }

    pub fn ptr(&self) -> NonNull<u8> {
        self.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Rend `[off, off + len)` inaccessible (page de garde).
    pub fn guard(&self, off: usize, len: usize) -> Result<(), Errno> {
        debug_assert!(off.is_multiple_of(GUARD) && off + len <= self.len);
        // SAFETY: dans la région, alignée sur la page.
        unsafe { rustix::mm::mprotect(self.ptr.as_ptr().add(off).cast(), len, MprotectFlags::empty()) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: région à nous ; plus aucun thread ne s'en sert (contrat de `spawn`).
        let _ = unsafe { rustix::mm::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

// SAFETY: la région n'est qu'une plage d'adresses ; qui y lit ou écrit est réglé par
// l'appelant.
unsafe impl Send for Mapping {}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".globl radixox_clone_thread",
    ".type radixox_clone_thread, @function",
    // rdi flags, rsi haut de pile (aligné sur 16), rdx ptid, rcx ctid, r8 fonction, r9 argument
    "radixox_clone_thread:",
    "sub rsi, 16",
    "mov qword ptr [rsi], r8",
    "mov qword ptr [rsi + 8], r9",
    "mov r10, rcx",
    "xor r8d, r8d",
    "mov eax, 56", // SYS_clone : flags, newsp, parent_tid, child_tid, tls
    "syscall",
    "test rax, rax",
    "jz 2f",
    "ret",
    // fils : sa pile porte la fonction et l'argument ; rsp revient au haut aligné, `call`
    // pose l'adresse de retour comme l'ABI l'attend
    "2:",
    "xor ebp, ebp",
    "pop rax",
    "pop rdi",
    "call rax",
    "mov eax, 60", // SYS_exit (ce thread seul)
    "xor edi, edi",
    "syscall",
    "ud2",
);

#[cfg(target_arch = "x86_64")]
unsafe extern "C" {
    fn radixox_clone_thread(flags: u64, stack: *mut u8, ptid: *mut u32, ctid: *mut u32, f: extern "C" fn(*mut u8), arg: *mut u8) -> isize;
}

const CLONE_VM: u64 = 0x100;
const CLONE_FS: u64 = 0x200;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_THREAD: u64 = 0x1_0000;
const CLONE_SYSVSEM: u64 = 0x4_0000;
const CLONE_PARENT_SETTID: u64 = 0x10_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x20_0000;

/// Lance `f(arg)` dans un nouveau thread sur la pile `[stack_top - …, stack_top)`.
/// `tid` reçoit son numéro avant le retour, puis 0 quand il est sorti ([`exited`], [`join`]).
///
/// # Safety
/// `stack_top` aligné sur 16, au-dessus d'une pile assez grande pour `f` ; la pile, `tid`
/// et tout ce que `arg` désigne restent valides et à l'adresse jusqu'à ce que `tid` soit
/// à 0. `f` suit les règles du module (ni allocation, ni panique, ni état du métier).
pub unsafe fn spawn(stack_top: NonNull<u8>, tid: &AtomicU32, f: extern "C" fn(*mut u8), arg: *mut u8) -> Result<(), Errno> {
    debug_assert!((stack_top.as_ptr() as usize).is_multiple_of(16));
    #[cfg(target_arch = "x86_64")]
    {
        let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
        let w = tid.as_ptr();
        // SAFETY: contrat de la fonction ; le fils ne revient jamais ici (SYS_exit).
        let r = unsafe { radixox_clone_thread(flags, stack_top.as_ptr(), w, w, f, arg) };
        if r < 0 {
            return Err(Errno::from_raw_os_error(-r as i32));
        }
        Ok(())
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (stack_top, CLONE_VM, CLONE_FS, CLONE_FILES, CLONE_SIGHAND, CLONE_THREAD, CLONE_SYSVSEM, CLONE_PARENT_SETTID, CLONE_CHILD_CLEARTID);
        f(arg);
        tid.store(0, Ordering::Release);
        Ok(())
    }
}

/// Le thread est sorti : sa pile et ses données peuvent être rendues.
pub fn exited(tid: &AtomicU32) -> bool {
    tid.load(Ordering::Acquire) == 0
}

/// Attend la sortie du thread (bloquant : arrêt, abandon, faux noyau des tests).
pub fn join(tid: &AtomicU32) {
    use rustix::thread::futex;
    loop {
        let t = tid.load(Ordering::Acquire);
        if t == 0 {
            return;
        }
        // Réveil par le noyau (`CLONE_CHILD_CLEARTID`, futex partagé) : pas de PRIVATE.
        let _ = futex::wait(tid, futex::Flags::empty(), t, None);
    }
}
