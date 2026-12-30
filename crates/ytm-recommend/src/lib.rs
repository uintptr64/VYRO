//! `ytm-recommend` — local, deterministic recommendation engine for VYRO.
//!
//! Pure library: no egui, no network, no async and no clock access. Time is passed in
//! as Unix seconds. State is a snapshot plus a feedback event log that is replayed;
//! `undo` reverts the latest Approve/Disregard exactly, and log compaction never loses
//! that ability. Everything is bounded (5,000 candidates, bounded maps and log,
//! 5 MB file, under 10 MB memory) and persisted atomically.
//!
//! # Example
//!
//! ```
//! use std::collections::HashSet;
//! use ytm_recommend::{Engine, Feedback, SongRef, Source};
//!
//! let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
//! let dir = home.join("tmp-ytm/v2-recommend/doc-test");
//! # let _ = std::fs::remove_dir_all(&dir);
//! let mut engine = Engine::open(&dir, 1_700_000_000);
//! let a = SongRef::new("a", "Song A", "Artist A");
//! let b = SongRef::new("b", "Song B", "Artist B");
//! engine.observe_candidates(
//!     vec![
//!         (a.clone(), Source::Chart { list: "top".into(), rank: 1 }),
//!         (b.clone(), Source::Chart { list: "top".into(), rank: 5 }),
//!     ],
//!     1_700_000_000,
//! );
//! engine.feedback(&a, Feedback::Approve, 1_700_000_100);
//! let picks = engine.recommend(5, &HashSet::new(), 1_700_000_200);
//! assert!(!picks.is_empty());
//! assert!(engine.undo().is_some());
//! # let _ = std::fs::remove_dir_all(&dir);
//! ```

#![allow(clippy::collapsible_if)]

mod cooccur;
mod engine;
mod features;
mod learner;
mod model;
mod rank;
mod rng;
mod state;
mod store;
mod trend;

pub use engine::Engine;
pub use model::{EventId, Feedback, ListenEnd, Reason, Recommendation, SongRef, Source, Stats};
