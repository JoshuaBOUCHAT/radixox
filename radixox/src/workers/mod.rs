//! Workers d'I/O : des threads qui ne font que `recv` / `send` pour le thread métier, sans
//! rien savoir de Redis. Le métier leur prête des tampons par une file, comme il le fait à
//! io_uring par la SQ ; ils rendent des complétions par une autre.
//!
//! Description et mesures : RUNTIME_ARCH.md §6.6. Règles :
//! - **mémoire fixe** : tout ([`region::Region`] : pile, files, tampons ; et l'anneau) est
//!   réservé, écrit et compté par le métier avant le lancement. Un worker n'alloue pas et ne
//!   fait ni `mmap` ni `brk` ;
//! - **pas de vol de travail** : une connexion appartient à un worker, un anneau à un thread
//!   (`SINGLE_ISSUER`), une file a un producteur et un consommateur ;
//! - **réveil** ([`bell`]) : seulement si l'autre dort, une fois par lot, de préférence par un
//!   SQE dans l'`enter` que le métier fait déjà ;
//! - celles de [`crate::thread`] : ni panique, ni état du métier.

pub mod bell;
mod epoll;
pub mod files;
pub mod net;
pub mod region;
mod slots;
pub mod spsc;

#[cfg(all(test, target_arch = "x86_64"))]
mod tests;
#[cfg(all(test, target_arch = "x86_64"))]
mod net_tests;
