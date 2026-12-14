//! Binaire `radixox` (NOSTD_PLAN.md, étape 3).
//!
//! - `std` lié dans ce build (`DEP_RADIXOX_LIB_STD`, annoncé par radixox-lib) :
//!   `cfg(radixox_std)`, le binaire est un programme `std` ordinaire (glibc).
//! - Sinon : sans les fichiers de démarrage ni les bibliothèques du C (`_start` est le
//!   nôtre, aucune libc), statique, non PIE (aucune relocation à appliquer au démarrage).
//!   Par `rustc-link-arg-bin` et non par `RUSTFLAGS`, qui s'appliqueraient aussi aux
//!   scripts de build.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=DEP_RADIXOX_LIB_STD");
    println!("cargo::rustc-check-cfg=cfg(radixox_std)");
    if std::env::var("DEP_RADIXOX_LIB_STD").as_deref() == Ok("1") {
        println!("cargo::rustc-cfg=radixox_std");
    } else if std::env::var_os("CARGO_FEATURE_BIN").is_some() {
        for arg in ["-nostartfiles", "-nostdlib", "-static", "-no-pie"] {
            println!("cargo::rustc-link-arg-bin=radixox={arg}");
        }
    }
}
