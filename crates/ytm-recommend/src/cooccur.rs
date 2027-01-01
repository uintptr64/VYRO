//! Item-item co-occurrence from radio and related lists, with cosine similarity.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// Total directed edges kept (both directions of each pair).
pub(crate) const MAX_COOCCUR_EDGES: usize = 5_500;
/// Neighbours kept per item.
pub(crate) const MAX_NEIGHBORS_PER_ITEM: usize = 16;
/// Items with list occurrence counts.
pub(crate) const MAX_COOCCUR_ITEMS: usize = 5_000;

/// Symmetric neighbour lists plus per-item list counts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub(crate) struct Cooccurrence {
    /// item id -> sorted (neighbour id, co-occurrence count).
    pub neighbors: BTreeMap<String, Vec<(String, f32)>>,
    /// item id -> number of lists the item appeared in.
    pub counts: BTreeMap<String, u32>,
    /// Rotation cursor for deterministic edge eviction.
    pub evict_cursor: String,
    #[serde(skip)]
    pub edge_count: usize,
}

impl Cooccurrence {
    /// Rebuild the skipped edge counter after loading or deserializing.
    pub(crate) fn rebuild_edge_count(&mut self) {
        self.edge_count = self.neighbors.values().map(Vec::len).sum();
    }

    /// Record one radio or related list. Duplicate ids in the list are ignored.
    pub(crate) fn observe_list(&mut self, ids: &[String]) {
        let mut seen = BTreeSet::new();
        let mut unique: Vec<&str> = Vec::with_capacity(ids.len());
        for id in ids {
            if seen.insert(id.as_str()) {
                unique.push(id.as_str());
            }
        }
        // Every item counts as a list occurrence, even a list with one item.
        for &id in &unique {
            self.bump_count(id);
        }
        if unique.len() < 2 {
            return;
        }
        for (i, &a) in unique.iter().enumerate() {
            for &b in &unique[i + 1..] {
                self.bump_edge(a, b);
                self.bump_edge(b, a);
            }
        }
    }

    fn bump_count(&mut self, id: &str) {
        if let Some(c) = self.counts.get_mut(id) {
            *c = c.saturating_add(1);
            return;
        }
        if self.counts.len() >= MAX_COOCCUR_ITEMS {
            let Some(oldest) = self.counts.keys().next().cloned() else {
                return;
            };
            self.counts.remove(&oldest);
            if let Some(vec) = self.neighbors.remove(&oldest) {
                self.edge_count = self.edge_count.saturating_sub(vec.len());
            }
        }
        self.counts.insert(id.to_string(), 1);
    }

    fn has_edge(&self, a: &str, b: &str) -> bool {
        self.neighbors
            .get(a)
            .is_some_and(|vec| vec.binary_search_by(|(id, _)| id.as_str().cmp(b)).is_ok())
    }

    fn bump_edge(&mut self, a: &str, b: &str) {
        if !self.has_edge(a, b) && self.edge_count >= MAX_COOCCUR_EDGES {
            self.evict_one_edge();
        }
        let neighbors = self.neighbors.entry(a.to_string()).or_default();
        match neighbors.binary_search_by(|(id, _)| id.as_str().cmp(b)) {
            Ok(pos) => neighbors[pos].1 += 1.0,
            Err(mut pos) => {
                if neighbors.len() >= MAX_NEIGHBORS_PER_ITEM
                    && let Some(idx) = weakest_index(neighbors.as_slice())
                {
                    neighbors.remove(idx);
                    self.edge_count = self.edge_count.saturating_sub(1);
                    pos = match neighbors.binary_search_by(|(id, _)| id.as_str().cmp(b)) {
                        Ok(p) | Err(p) => p,
                    };
                }
                neighbors.insert(pos, (b.to_string(), 1.0));
                self.edge_count += 1;
            }
        }
    }

    fn evict_one_edge(&mut self) {
        let key = self
            .neighbors
            .range(self.evict_cursor.clone()..)
            .find(|(_, v)| !v.is_empty())
            .map(|(k, _)| k.clone())
            .or_else(|| self.neighbors.iter().find(|(_, v)| !v.is_empty()).map(|(k, _)| k.clone()));
        let Some(key) = key else {
            return;
        };
        self.evict_cursor = key.clone();
        let mut empty = false;
        if let Some(vec) = self.neighbors.get_mut(&key) {
            if let Some(idx) = weakest_index(vec.as_slice()) {
                vec.remove(idx);
                self.edge_count = self.edge_count.saturating_sub(1);
            }
            empty = vec.is_empty();
        }
        if empty {
            self.neighbors.remove(&key);
        }
    }

    /// Drop up to `drop` directed edges (deterministic) for the save-size guard.
    pub(crate) fn trim_edges(&mut self, drop: usize) {
        for _ in 0..drop {
            if self.edge_count == 0 {
                break;
            }
            self.evict_one_edge();
        }
    }

    /// Cosine similarity between two items, 0 when they never co-occurred.
    pub(crate) fn cosine(&self, a: &str, b: &str) -> f32 {
        let Some(vec) = self.neighbors.get(a) else {
            return 0.0;
        };
        let Ok(pos) = vec.binary_search_by(|(id, _)| id.as_str().cmp(b)) else {
            return 0.0;
        };
        let weight = vec[pos].1;
        let ca = self.counts.get(a).copied().unwrap_or(0) as f32;
        let cb = self.counts.get(b).copied().unwrap_or(0) as f32;
        if weight <= 0.0 || ca <= 0.0 || cb <= 0.0 {
            0.0
        } else {
            (weight / (ca * cb).sqrt()).clamp(0.0, 1.0)
        }
    }
}

/// Index of the neighbour with the smallest weight, ties broken by position.
fn weakest_index(vec: &[(String, f32)]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, (_, weight)) in vec.iter().enumerate() {
        match best {
            None => best = Some(i),
            Some(b) => {
                let ord = weight.total_cmp(&vec[b].1);
                if ord == Ordering::Less || (ord == Ordering::Equal && i < b) {
                    best = Some(i);
                }
            }
        }
    }
    best
}
