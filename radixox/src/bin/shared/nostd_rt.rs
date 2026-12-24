//! Exécution sans `std` ni libc (NOSTD_PLAN.md) : point d'entrée `_start` à nous, `panic`
//! = message puis abort, fonctions mémoire de `radixox-mem`. Lié statiquement, non PIE
//! (build.rs) : pas de relocations à traiter au démarrage, pas d'ASLR du binaire. Pas de
//! TLS pour Rust ; `%fs` pointe sur un petit bloc qui porte le canari de la protection de
//! pile du C lié ([`init_tls`]).

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("radixox sans libc : Linux x86_64 seulement (`_start` en assembleur).");

// memcpy, memmove, memset, memcmp, bcmp sous leurs noms C.
extern crate radixox_mem;

// Le noyau saute ici avec `rsp` sur `argc` (puis `argv`, `envp`, auxv), aligné sur 16.
// Cette adresse est passée à `start`, qui y prend l'environnement.
// `rbp` à zéro (fin de la chaîne des cadres), pile réalignée, appel de `start`, qui ne
// rend pas la main.
core::arch::global_asm!(
    ".globl _start",
    ".type _start, @function",
    "_start:",
    "xor ebp, ebp",
    "mov rdi, rsp",
    "and rsp, -16",
    "call {start}",
    "ud2",
    start = sym start,
);

/// Bloc de contrôle de thread minimal : `%fs` pointe dessus. Rien en Rust ne lit `%fs`,
/// mais le C lié (zstd) peut être compilé avec la protection de pile (défaut de gcc sur
/// beaucoup de distributions ; `cargo install` n'applique pas le `-fno-stack-protector`
/// de `.cargo/config.toml`) : il lit le canari à `%fs:0x28` et appelle
/// [`__stack_chk_fail`] s'il a changé. Mot 0 : le bloc lui-même (ABI TLS x86-64).
#[repr(C, align(64))]
struct Tcb([u64; 8]);

static mut TCB: Tcb = Tcb([0; 8]);

const ARCH_SET_FS: usize = 0x1002;

/// Pose `%fs` sur [`TCB`], canari tiré du compteur de cycles. Avant tout code C.
fn init_tls() {
    unsafe {
        let tcb = &raw mut TCB;
        (*tcb).0[0] = tcb as u64;
        // octet bas à zéro, comme la glibc : une copie de chaîne s'arrête sur le canari
        (*tcb).0[5] = core::arch::x86_64::_rdtsc().wrapping_mul(0x9E37_79B9_7F4A_7C15) & !0xFF;
        let r = sc::syscall!(ARCH_PRCTL, ARCH_SET_FS, tcb as usize) as isize;
        if r != 0 {
            radixox_lib::rx_eprintln!("radixox: arch_prctl(ARCH_SET_FS) refusé ({r})");
            radixox_lib::sys::abort();
        }
    }
}

/// Canari écrasé dans une fonction C protégée : la pile est corrompue, on s'arrête.
#[unsafe(no_mangle)]
extern "C" fn __stack_chk_fail() -> ! {
    radixox_lib::rx_eprintln!("radixox: stack smashing detected");
    radixox_lib::sys::abort()
}

extern "C" fn start(sp: *const usize) -> ! {
    // SAFETY: pile initiale, donnée par `_start` ; personne n'y réécrit.
    unsafe { radixox_lib::sys::init_env_from_stack(sp) };
    init_tls();
    match radixox::server::main() {
        Ok(()) => radixox_lib::sys::exit(0),
        Err(e) => {
            radixox_lib::rx_eprintln!("Error: {e}");
            radixox_lib::sys::exit(1)
        }
    }
}

// `alloc` et `core` sont précompilés avec unwind : leurs pads de nettoyage citent ces deux
// symboles. Avec `panic = "abort"`, aucun unwind n'a lieu, ils ne sont jamais appelés.
#[unsafe(no_mangle)]
extern "C" fn _Unwind_Resume() -> ! {
    radixox_lib::sys::abort()
}

#[unsafe(no_mangle)]
extern "C" fn rust_eh_personality() {}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    radixox_lib::rx_eprintln!("{info}");
    radixox_lib::sys::abort()
}
