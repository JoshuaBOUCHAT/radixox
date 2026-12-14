//! `radixox` : le serveur RESP ([`radixox::server`]) sur la boucle io_uring maison.
//!
//! **Sans `std` ni libc par défaut** (NOSTD_PLAN.md) : `_start` à nous, lié statiquement
//! (`shared/nostd_rt.rs`, build.rs). Processus `std` (glibc) quand `std` est lié dans le
//! build : `--features std`, ou les tests (dev-dependencies). `cfg(radixox_std)` est posé
//! par build.rs d'après `radixox-lib` : un binaire `no_std` qui lierait `std` aurait deux
//! gestionnaires de panic.

#![cfg_attr(not(radixox_std), no_std)]
#![cfg_attr(not(radixox_std), no_main)]

#[cfg(not(target_os = "linux"))]
compile_error!("RadixOx requires Linux to run (io_uring).");

/// Allocateur de RadixOx pour tout le processus (MEMORY_ARCH.md §18.12) ; la libc sous
/// `--cfg radixox_sysalloc` (AddressSanitizer, binaire `std` seulement).
#[cfg(any(not(radixox_std), not(radixox_sysalloc)))]
#[global_allocator]
static HEAP: radixox_lib::raw_alloc::heap::RxAlloc = radixox_lib::raw_alloc::heap::RxAlloc;

#[cfg(any(not(radixox_std), not(radixox_sysalloc)))]
#[path = "shared/c_malloc.rs"]
mod c_malloc;

#[cfg(not(radixox_std))]
#[path = "shared/nostd_rt.rs"]
mod nostd_rt;

#[cfg(radixox_std)]
fn main() {
    if let Err(e) = radixox::server::main() {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
