//! Versioned atomic persistence with a `.bad` quarantine for corrupt files.

use crate::learner::Affinity;
use crate::model::{Event, UndoCheckpoint};
use crate::state::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub(crate) const FILE_NAME: &str = "recommend.json";
pub(crate) const CURRENT_VERSION: u32 = 2;
/// Hard file size bound from the contract.
pub(crate) const MAX_FILE_BYTES: usize = 5_000_000;
const TEMP_NAME: &str = "recommend.json.tmp";

#[derive(Serialize)]
struct FileRef<'a> {
    version: u32,
    snapshot: &'a State,
    log: &'a [Event],
    checkpoint: Option<&'a UndoCheckpoint>,
}

#[derive(Deserialize)]
struct FileV2 {
    #[allow(dead_code)]
    version: u32,
    snapshot: State,
    #[serde(default)]
    log: Vec<Event>,
    #[serde(default)]
    checkpoint: Option<UndoCheckpoint>,
}

#[derive(Deserialize)]
struct FileV1 {
    #[allow(dead_code)]
    version: u32,
    state: StateV1,
}

#[derive(Deserialize, Default)]
struct StateV1 {
    #[serde(default)]
    artist_scores: BTreeMap<String, f32>,
    #[serde(default)]
    album_scores: BTreeMap<String, f32>,
    #[serde(default)]
    events_seen: u64,
}

pub(crate) struct Loaded {
    pub snapshot: State,
    pub log: Vec<Event>,
    pub checkpoint: Option<UndoCheckpoint>,
}

fn empty(now: u64) -> Loaded {
    Loaded { snapshot: State::new(now), log: Vec::new(), checkpoint: None }
}

fn path_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Keep the unreadable old file as `recommend.json.bad`.
fn quarantine(path: &Path) {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let bad = path.with_file_name(format!("{name}.bad"));
    let _ = fs::remove_file(&bad);
    if fs::rename(path, &bad).is_err() {
        if fs::copy(path, &bad).is_ok() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Load the saved state. Missing file -> empty; corrupt, oversized, unreadable
/// or unsupported -> empty with the old file kept as `.bad`.
pub(crate) fn load(dir: &Path, now: u64) -> Loaded {
    let path = path_in(dir);
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return empty(now),
        Err(_) => {
            quarantine(&path);
            return empty(now);
        }
    };
    if meta.len() > MAX_FILE_BYTES as u64 {
        quarantine(&path);
        return empty(now);
    }
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return empty(now),
        Err(_) => {
            quarantine(&path);
            return empty(now);
        }
    };
    let mut bytes = Vec::new();
    if file.take(MAX_FILE_BYTES as u64 + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() > MAX_FILE_BYTES
    {
        quarantine(&path);
        return empty(now);
    }
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            quarantine(&path);
            return empty(now);
        }
    };
    let version = value.get("version").and_then(|v| v.as_u64()).unwrap_or(0);
    match version {
        2 => match serde_json::from_value::<FileV2>(value) {
            Ok(mut file) => {
                file.snapshot.rebuild_caches();
                if let Some(cp) = file.checkpoint.as_mut() {
                    cp.state.rebuild_caches();
                }
                Loaded { snapshot: file.snapshot, log: file.log, checkpoint: file.checkpoint }
            }
            Err(_) => {
                quarantine(&path);
                empty(now)
            }
        },
        1 => match serde_json::from_value::<FileV1>(value) {
            Ok(file) => {
                let mut state = State::new(now);
                state.events_seen = file.state.events_seen;
                for (key, score) in file.state.artist_scores {
                    state.artists.insert(key, Affinity::new(score, now));
                }
                for (key, score) in file.state.album_scores {
                    state.albums.insert(key, Affinity::new(score, now));
                }
                state.rebuild_caches();
                Loaded { snapshot: state, log: Vec::new(), checkpoint: None }
            }
            Err(_) => {
                quarantine(&path);
                empty(now)
            }
        },
        _ => {
            quarantine(&path);
            empty(now)
        }
    }
}

/// Serialize the current snapshot, log and optional checkpoint.
pub(crate) fn encode(
    snapshot: &State,
    log: &[Event],
    checkpoint: Option<&UndoCheckpoint>,
) -> io::Result<Vec<u8>> {
    let file = FileRef { version: CURRENT_VERSION, snapshot, log, checkpoint };
    serde_json::to_vec(&file).map_err(io::Error::other)
}

/// Atomic write: temp file in the same directory, fsync, rename.
pub(crate) fn write_atomic(dir: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = path_in(dir);
    let tmp = dir.join(TEMP_NAME);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if fs::rename(&tmp, &path).is_err() {
        // Windows does not replace an existing target with rename.
        let _ = fs::remove_file(&path);
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}
