//! Boucle io_uring maison, sans runtime (RUNTIME_ARCH.md). Ce module contient
//! le cœur **sans I/O** : machines à états des connexions, files de frames,
//! tirage par tours, envoi et fermeture. Il reçoit des [`Completion`] et émet
//! des [`Op`] ; la couche io_uring du binaire `radixox` les traduit en
//! CQE / SQE, et les tests les fabriquent (faux noyau, `tests.rs`).

#[allow(unused_imports)]
use crate::prelude::*;

pub mod bufs;
pub mod conn;
mod core;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fuzz;
#[cfg(test)]
mod bench;

pub use bufs::{Bid, min_count as min_bufs};
pub use conn::Mode;
pub use core::{Completion, Config, Core, ECANCELED, ENOBUFS, LISTEN_BACKLOG, MAXMEM_BACKLOG, Op, Slot, io_budget_for};
