//! Annonce aux crates qui dépendent de radixox-lib si `std` est lié dans ce build
//! (`DEP_RADIXOX_LIB_STD` = 1 ou 0) : toutes les fonctionnalités `std` du workspace
//! activent `radixox-lib/std`. Le binaire `radixox` s'en sert pour être `no_std` ou non.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let std = std::env::var_os("CARGO_FEATURE_STD").is_some();
    println!("cargo::metadata=std={}", u8::from(std));
}
