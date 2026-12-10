//! Recensement des formes de nœud (diagnostic : benchs, `uuid_core`). Parcourt
//! tout l'arbre des clés : à n'appeler que hors service.

#[allow(unused_imports)]
use crate::prelude::*;

use crate::node::{EntryRef, Kind};
use crate::{KEYS, OxidArt};

/// Façon dont une descente lit une entrée (`Node::probe`).
pub const ACCESS: [&str; 4] = ["petite, en ligne", "petite, page", "Large", "VeryLarge"];
pub const FORMS: [&str; 4] = ["Inline", "Overflow", "Large", "VeryLarge"];

#[derive(Debug, Default, Clone)]
pub struct Census {
    /// Nœuds par étage (racine = 0) et par forme (`FORMS`).
    pub nodes: Vec<[u64; 4]>,
    /// Entrées par étage et par accès (`ACCESS`).
    pub entries: Vec<[u64; 4]>,
    /// Clés (feuilles et self-vals).
    pub keys: u64,
    /// Somme sur les clés des entrées lues par chaque accès le long de leur chemin
    /// (divisée par `keys` : ce que coûte un GET uniforme).
    pub per_key: [u64; 4],
    /// Somme des profondeurs (nœuds visités) des clés.
    pub depth_sum: u64,
}

impl OxidArt {
    pub fn form_census(&self) -> Census {
        let mut c = Census::default();
        // (nœud, étage, accès cumulés depuis la racine)
        let mut stack: Vec<(u32, usize, [u64; 4])> = vec![(KEYS, 0, [0; 4])];
        while let Some((idx, d, path)) = stack.pop() {
            let node = self.node(idx);
            if c.nodes.len() <= d {
                c.nodes.resize(d + 1, [0; 4]);
                c.entries.resize(d + 1, [0; 4]);
            }
            let kind = node.kind();
            c.nodes[d][kind as usize] += 1;
            if node.has_val() {
                c.keys += 1;
                c.depth_sum += d as u64 + 1;
                (0..4).for_each(|a| c.per_key[a] += path[a]);
            }
            for (e, (_, entry)) in node.iter().enumerate() {
                let a = match kind {
                    Kind::Inline | Kind::Overflow if e < node.n_in() => 0,
                    Kind::Inline | Kind::Overflow => 1,
                    Kind::Large => 2,
                    Kind::VeryLarge => 3,
                };
                c.entries[d][a] += 1;
                let mut p = path;
                p[a] += 1;
                match entry {
                    EntryRef::Child(child) => stack.push((child, d + 1, p)),
                    EntryRef::Leaf { .. } => {
                        c.keys += 1;
                        c.depth_sum += d as u64 + 1;
                        (0..4).for_each(|a| c.per_key[a] += p[a]);
                    }
                }
            }
        }
        c
    }
}
