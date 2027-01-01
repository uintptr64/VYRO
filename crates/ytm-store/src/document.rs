//! Reading and writing the settings document without losing anything the rewrite does
//! not understand.
//!
//! Two properties matter for upgrades from the Electron app:
//!
//! 1. **Unknown keys survive.** The original had at least one key the rewrite does not
//!    model (`__internal__`, written by the `conf` package) and users may have added
//!    their own. A rewrite that dropped them would silently break a downgrade.
//! 2. **Writes are atomic.** The original's `conf` wrote a temporary file and renamed
//!    it; a crash mid-write left the previous file intact. The rewrite does the same,
//!    plus an fsync of the file and of the directory, so an interrupted write can only
//!    ever leave the old content.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::error::StoreError;
use crate::schema;

/// Largest `config.json` accepted from disk. Larger files are preserved as a
/// corrupt backup and defaults are loaded instead of allocating the whole file.
pub const MAX_CONFIG_BYTES: usize = 8 * 1024 * 1024;

/// A settings document: the parsed `config.json` object.
///
/// Preserves unknown keys in their original order and remembers what changed since the
/// last successful write, so a caller can avoid pointless disk writes and can tell
/// subscribers exactly which keys moved.
#[derive(Debug, Clone)]
pub struct Document {
    value: Value,
    committed: Value,
}

impl Document {
    /// Wraps an already parsed document.
    ///
    /// The top level must be a JSON object; anything else is
    /// [`StoreError::NotAnObject`] because the whole store is keyed by section.
    pub fn from_value(value: Value, path: &Path) -> Result<Self, StoreError> {
        if !value.is_object() {
            return Err(StoreError::NotAnObject { path: path.to_path_buf() });
        }
        Ok(Self { committed: value.clone(), value })
    }

    /// Builds a document from the schema defaults.
    pub fn defaults(app_version: &str) -> Self {
        let value = schema::defaults(app_version);
        Self { committed: value.clone(), value }
    }

    /// The whole document.
    pub fn value(&self) -> &Value {
        &self.value
    }

    /// The document as last written (or as loaded).
    pub fn committed(&self) -> &Value {
        &self.committed
    }

    /// Reads one dotted key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        let mut cursor = &self.value;
        for segment in key.split('.') {
            cursor = cursor.get(segment)?;
        }
        Some(cursor)
    }

    /// Reads one dotted key, returning `None` for a missing key *and* for `null`.
    pub fn get_non_null(&self, key: &str) -> Option<&Value> {
        self.get(key).filter(|value| !value.is_null())
    }

    /// Writes one dotted key.
    ///
    /// Rejects keys that are not in the schema ([`StoreError::UnknownKey`]) and values
    /// that fail validation ([`StoreError::InvalidValue`]), so a UI typo cannot invent
    /// a new setting. Unknown keys already present in the file are untouched by this.
    pub fn set(&mut self, key: &str, value: Value) -> Result<(), StoreError> {
        let spec =
            schema::spec(key).ok_or_else(|| StoreError::UnknownKey { key: key.to_string() })?;
        schema::validate(spec, &value)
            .map_err(|message| StoreError::InvalidValue { key: key.to_string(), message })?;
        self.set_unchecked(key, value);
        Ok(())
    }

    /// Sets a raw, validated-by-the-caller value (used by load-time adjustments and
    /// tests, which must be able to write keys directly).
    pub(crate) fn set_unchecked(&mut self, key: &str, value: Value) {
        set_path(&mut self.value, key, value);
    }

    /// Sets a default applied at load time without marking the document dirty:
    /// it forces no write of its own.
    pub(crate) fn set_default(&mut self, key: &str, value: Value) {
        set_path(&mut self.value, key, value.clone());
        set_path(&mut self.committed, key, value);
    }

    /// Removes a dotted key. Returns whether it existed.
    pub fn remove(&mut self, key: &str) -> bool {
        let segments: Vec<&str> = key.split('.').collect();
        let Some((last, parents)) = segments.split_last() else {
            return false;
        };
        let mut cursor = &mut self.value;
        for segment in parents {
            match cursor.get_mut(*segment) {
                Some(next) => cursor = next,
                None => return false,
            }
        }
        cursor.as_object_mut().is_some_and(|map| map.remove(*last).is_some())
    }

    /// Removes a top-level section when it is an empty object.
    pub(crate) fn remove_empty_section(&mut self, section: &str) -> bool {
        let Some(root) = self.value.as_object_mut() else {
            return false;
        };
        let empty = root.get(section).and_then(Value::as_object).is_some_and(Map::is_empty);
        empty && root.remove(section).is_some()
    }

    /// `true` when the in-memory document differs from the last committed one.
    pub fn is_dirty(&self) -> bool {
        self.value != self.committed
    }

    /// Every dotted key that differs from the committed document.
    ///
    /// Scalars compare by value; a changed object counts as one change on the key that
    /// contains it, which is what the settings UI needs to redraw a section.
    pub fn changes(&self) -> Vec<KeyChange> {
        self.diff_against(&self.committed)
    }

    /// Every schema key whose value differs between `previous` and this document.
    ///
    /// Used for external-edit reloads, where the "previous" state is the document that was
    /// in memory before the file was re-read.
    pub fn diff_against(&self, previous: &Value) -> Vec<KeyChange> {
        let lookup = |root: &Value, key: &str| {
            let mut found = Some(root);
            for segment in key.split('.') {
                found = found.and_then(|value| value.get(segment));
            }
            found.cloned()
        };
        let mut changes = Vec::new();
        for key in schema::key_names() {
            let now = self.get(key).cloned();
            let before = lookup(previous, key);
            if now != before {
                changes.push(KeyChange { key: key.to_string(), old: before, new: now });
            }
        }
        changes
    }

    /// Marks the current state as written.
    pub(crate) fn commit(&mut self) {
        self.committed = self.value.clone();
    }

    /// Marks `written` as what is on disk; later edits stay dirty.
    pub(crate) fn commit_written(&mut self, written: Value) {
        self.committed = written;
    }

    /// The document as pretty-printed JSON with a trailing newline, the way `conf` wrote
    /// it (two-space indent, `\n` line endings).
    pub fn to_pretty_json(&self) -> String {
        let mut text = serde_json::to_string_pretty(&self.value).unwrap_or_else(|_| "{}".into());
        text.push('\n');
        text
    }

    /// Overlays the schema defaults for every key the document does not have.
    ///
    /// This is what makes an old `config.json` usable: the original relied on `conf`'s
    /// defaults for missing keys, so a v1 file that predates `shortcuts.volumeMute`
    /// simply had no such key.
    pub fn fill_missing_defaults(&mut self, app_version: &str) {
        let defaults = schema::defaults(app_version);
        for spec in schema::KEYS {
            let (section, leaf) = spec.key.split_once('.').expect("schema keys are dotted");
            if self.value.get(section).and_then(|value| value.get(leaf)).is_some() {
                continue;
            }
            if let Some(default) = defaults.get(section).and_then(|value| value.get(leaf)) {
                self.set_unchecked(spec.key, default.clone());
            }
        }
    }
}

fn set_path(root: &mut Value, key: &str, value: Value) {
    let mut cursor = root;
    let mut segments = key.split('.').peekable();
    while let Some(segment) = segments.next() {
        if !cursor.is_object() {
            *cursor = Value::Object(Map::new());
        }
        if segments.peek().is_none() {
            cursor[segment] = value;
            return;
        }
        let map = cursor.as_object_mut().expect("checked above");
        cursor = map.entry(segment.to_string()).or_insert_with(|| Value::Object(Map::new()));
    }
}

/// One changed key.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyChange {
    /// Dotted key.
    pub key: String,
    /// Value before, `None` if the key did not exist.
    pub old: Option<Value>,
    /// Value now, `None` if the key was removed.
    pub new: Option<Value>,
}

/// What happened when a file was loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// The file did not exist; defaults were used and the file was not created yet.
    Missing,
    /// The file was read and parsed.
    Loaded,
    /// The file existed but was unreadable or invalid. It was copied aside to
    /// `backup`, and defaults were used.
    Corrupt {
        /// Where the unreadable file was copied.
        backup: PathBuf,
        /// What went wrong.
        reason: String,
    },
}

/// The result of [`load_document`].
#[derive(Debug)]
pub struct Loaded {
    /// The parsed (or defaulted) document.
    pub document: Document,
    /// How the load went.
    pub outcome: LoadOutcome,
}

/// Reads `path`, preserving it if it cannot be parsed.
///
/// Never writes to `path`. A corrupt file is copied to `<file>.corrupt-<n>` (first free
/// index) so the user — or a support request — can still find it, and defaults are
/// returned with a [`LoadOutcome::Corrupt`] marker so the caller can log and continue
/// instead of refusing to start.
pub fn load_document(path: &Path, app_version: &str) -> Result<Loaded, StoreError> {
    let document = Document::defaults(app_version);
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded { document, outcome: LoadOutcome::Missing });
        }
        Err(error) => return Err(StoreError::io(path, error)),
    };
    if metadata.len() > MAX_CONFIG_BYTES as u64 {
        return corrupt_loaded(path, document, format!("file exceeds {MAX_CONFIG_BYTES} bytes"));
    }
    let bytes = match read_limited(path, MAX_CONFIG_BYTES) {
        Ok(bytes) => bytes,
        Err(StoreError::Corrupt { message, .. }) => return corrupt_loaded(path, document, message),
        Err(error) => return Err(error),
    };

    if bytes.iter().all(u8::is_ascii_whitespace) {
        // An empty file is what an interrupted `conf` write could leave behind.
        return corrupt_loaded(path, document, "file is empty".into());
    }

    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => match Document::from_value(value, path) {
            Ok(mut parsed) => {
                parsed.fill_missing_defaults(app_version);
                Ok(Loaded { document: parsed, outcome: LoadOutcome::Loaded })
            }
            Err(error) => corrupt_loaded(path, document, error.to_string()),
        },
        Err(error) => corrupt_loaded(path, document, error.to_string()),
    }
}

fn corrupt_loaded(path: &Path, document: Document, reason: String) -> Result<Loaded, StoreError> {
    let backup = backup_path(path);
    crate::atomic::copy_file_atomic(path, &backup)?;
    Ok(Loaded { document, outcome: LoadOutcome::Corrupt { backup, reason } })
}

/// Writes `document` to `path` atomically and marks it committed on success.
///
/// The temporary file lives in the same directory (so the final `rename` is atomic on
/// every platform) and is fsynced before the rename; the directory is fsynced after it.
/// File permissions are preserved when the file already existed.
pub fn save_document(path: &Path, document: &mut Document) -> Result<(), StoreError> {
    let text = document.to_pretty_json();
    crate::atomic::write_atomic(path, text.as_bytes())?;
    document.commit();
    Ok(())
}

/// The readable key/value view of a document, used by the `--check` code path and by
/// callers that prefer not to deal with `serde_json::Value` directly.
pub fn flatten(document: &Document) -> BTreeMap<String, Value> {
    let mut flat = BTreeMap::new();
    for key in schema::key_names() {
        if let Some(value) = document.get(key) {
            flat.insert(key.to_string(), value.clone());
        }
    }
    flat
}

/// Parses a value that a caller wants to write as JSON text (e.g. from a command line).
pub fn parse_value(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

/// `config.json` → `config.json.corrupt-1`, `…-2`, …
fn backup_path(path: &Path) -> PathBuf {
    for index in 1..1000 {
        let candidate = path.with_extension(format!("json.corrupt-{index}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_extension("json.corrupt")
}

/// Reads a file with a strict size ceiling, used for settings.
pub(crate) fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>, StoreError> {
    let file = File::open(path).map_err(|error| StoreError::io(path, error))?;
    let mut buffer = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| StoreError::io(path, error))?;
    if buffer.len() > limit {
        return Err(StoreError::Corrupt {
            path: path.to_path_buf(),
            message: format!("file exceeds {limit} bytes"),
        });
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_dirty_until_committed() {
        let mut document = Document::defaults("2.1.0");
        assert!(!document.is_dirty());
        document.set("appearance.zoom", json!(120)).unwrap();
        assert!(document.is_dirty());
        assert_eq!(
            document.changes(),
            vec![KeyChange {
                key: "appearance.zoom".into(),
                old: Some(json!(100)),
                new: Some(json!(120))
            }]
        );
        document.commit();
        assert!(!document.is_dirty());
        assert!(document.changes().is_empty());
    }

    #[test]
    fn unknown_keys_are_preserved_but_cannot_be_created() {
        let value = json!({
            "__internal__": {"migrations": {"version": "2.1.0"}},
            "customUserKey": 42,
            "appearance": {"zoom": 100}
        });
        let mut document = Document::from_value(value, Path::new("config.json")).unwrap();
        document.set("appearance.zoom", json!(110)).unwrap();
        assert!(matches!(
            document.set("appearance.nope", json!(1)),
            Err(StoreError::UnknownKey { .. })
        ));
        assert_eq!(document.get("__internal__.migrations.version"), Some(&json!("2.1.0")));
        assert_eq!(document.get("customUserKey"), Some(&json!(42)));
        let text = document.to_pretty_json();
        assert!(text.contains("__internal__"), "{text}");
        assert!(text.contains("customUserKey"), "{text}");
    }

    #[test]
    fn rejected_values_do_not_change_the_document() {
        let mut document = Document::defaults("2.1.0");
        let before = document.value().clone();
        let error = document.set("appearance.zoom", json!(900)).unwrap_err();
        assert!(matches!(error, StoreError::InvalidValue { .. }));
        assert_eq!(document.value(), &before);

        let error = document.set("appearance.zoom", json!("big")).unwrap_err();
        assert!(matches!(error, StoreError::InvalidValue { .. }));
        assert_eq!(document.value(), &before);
    }

    #[test]
    fn audio_quality_settings_load_from_older_files() {
        let dir = std::env::temp_dir().join(format!("ytm-quality-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        // A file from before the settings existed, then one holding odd values.
        std::fs::write(&path, r#"{"playback":{"engine":"web"}}"#).unwrap();
        let loaded = load_document(&path, "2.1.0").unwrap();
        assert!(matches!(loaded.outcome, LoadOutcome::Loaded));
        let document = loaded.document;
        assert_eq!(document.get("playback.audioQuality"), Some(&json!("best")));
        assert_eq!(document.get("playback.audioFormat"), Some(&json!("auto")));
        assert_eq!(document.get("playback.premiumQuality"), Some(&json!(true)));
        assert_eq!(document.get("playback.normaliseVolume"), None);
        std::fs::write(&path, r#"{"playback":{"audioQuality":"lossless","audioFormat":7}}"#)
            .unwrap();
        let loaded = load_document(&path, "2.1.0").unwrap();
        assert!(matches!(loaded.outcome, LoadOutcome::Loaded));
        assert_eq!(loaded.document.get("playback.audioQuality"), Some(&json!("lossless")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_defaults_are_filled_without_overwriting() {
        let mut document = Document::from_value(
            json!({"appearance": {"zoom": 130, "trayIconStyle": 2}}),
            Path::new("config.json"),
        )
        .unwrap();
        document.fill_missing_defaults("2.1.0");
        assert_eq!(document.get("appearance.zoom"), Some(&json!(130)));
        assert_eq!(document.get("appearance.trayIconStyle"), Some(&json!(2)));
        assert_eq!(document.get("general.hideToTrayOnClose"), Some(&json!(false)));
        assert_eq!(document.get("metadata.appVersion"), Some(&json!("2.1.0")));
        assert_eq!(document.get("state.lastUrl"), Some(&json!(schema::DEFAULT_URL)));
    }

    #[test]
    fn remove_reports_whether_the_key_existed() {
        let mut document = Document::defaults("2.1.0");
        assert!(document.remove("integrations.companionServerAuthTokens"));
        assert!(!document.remove("integrations.companionServerAuthTokens"));
        assert!(!document.remove("integrations.nope"));
        assert_eq!(document.get("integrations.companionServerAuthTokens"), None);
    }

    #[test]
    fn pretty_json_matches_the_original_layout() {
        let document = Document::defaults("2.1.0");
        let text = document.to_pretty_json();
        assert!(text.starts_with("{\n  \"metadata\": {"), "{text}");
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn flattened_view_contains_every_schema_key() {
        let document = Document::defaults("2.1.0");
        let flat = flatten(&document);
        assert_eq!(flat.len(), schema::KEYS.len());
        assert_eq!(flat.get("appearance.zoom"), Some(&json!(100)));
    }
}
