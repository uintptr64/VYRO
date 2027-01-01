//! First start of VYRO on a PC that ran an earlier build: copy its data folder
//! (settings, history, recommendations, sign-in profile) and its stored sign-in
//! to the new names.
//!
//! Two earlier identities are handled:
//! * the previous app, Magpi 0.7.x (`magpi` / `%APPDATA%\Magpi`), and
//! * the build before that, `ytmdesktop-rs`.
//!
//! The old folders and the old secret entries are only read. They stay as a backup
//! (the old folder is kept, never moved or deleted); signing out removes the old
//! sign-in. Everything is copied to a staging folder, compared, and renamed into
//! place, so a crash at any point leaves either nothing or a complete copy. Nothing
//! here logs a stored value.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use ytm_store::KeyringBackend;
use ytm_store::secrets::OsKeyring;

/// Written into the new folder: what has been copied and checked.
const MARKER: &str = "migration.json";
/// Left in the new folder when a copy failed, so the next start tries again.
const PENDING: &str = "migration.pending";
/// The stored sign-in: a header `<slot>:<pieces>` and the pieces it names.
const SESSION: &str = "youtube.session";
const OTHER_SECRETS: [&str; 1] = ["integrations.companionServerAuthTokens"];
/// Top-level folders that are rebuilt on demand.
const SKIP_TOP: [&str; 4] = ["signin-tmp", "logs", "player-script", "updates"];
/// Browser caches and locks inside the sign-in profile.
const SKIP_ANY: [&str; 5] = ["Cache", "Code Cache", "GPUCache", "lockfile", "LOCK"];

/// What the first start did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No earlier data, or it was copied before.
    NothingToDo,
    /// Data and stored sign-in are in the new place.
    Migrated,
    /// The data is copied; the secret store did not take the sign-in yet.
    SignInPending,
    /// The copy failed; the old data is as it was and the next start retries.
    Failed(String),
}

/// Copies what the earlier build left in `old` to `new`, with `old_service` as the
/// old keyring service name (and `new_service` the current one).
pub fn migrate_from(
    old: &Path,
    new: &Path,
    old_service: &str,
    new_service: &str,
    keyring: &dyn KeyringBackend,
) -> Outcome {
    if old == new || !old.is_dir() {
        return Outcome::NothingToDo;
    }
    let mut marker = read_marker(new);
    let mut copied = false;
    if marker.is_none() {
        // A folder with settings of its own is never replaced.
        if new.join("config.json").exists() && !new.join(PENDING).exists() {
            return Outcome::NothingToDo;
        }
        if let Err(error) = copy_folder(old, new) {
            if fs::create_dir_all(new).is_ok() {
                let _ = fs::write(new.join(PENDING), b"");
            }
            return Outcome::Failed(error.to_string());
        }
        marker = Some(false);
        copied = true;
    }
    if marker == Some(true) {
        return Outcome::NothingToDo;
    }
    // Without a system keyring the app keeps its secrets in a file in the data
    // folder, so they have already moved with it.
    let in_file = !keyring.probe() && new.join(SECRETS_FILE).is_file();
    if (!in_file && copy_secrets_from(keyring, old_service, new_service).is_err())
        || write_marker(new, true).is_err()
    {
        return Outcome::SignInPending;
    }
    if copied { Outcome::Migrated } else { Outcome::NothingToDo }
}

/// Copies what the earlier build left in `old` to `new`, using the current identity's
/// keyring service and the `ytmdesktop-rs` service as the old one.
pub fn migrate(old: &Path, new: &Path, keyring: &dyn KeyringBackend) -> Outcome {
    migrate_from(
        old,
        new,
        ytm_core::identity::OLD_APP_ID,
        ytm_core::identity::KEYRING_SERVICE,
        keyring,
    )
}

/// The store's fallback file for secrets.
const SECRETS_FILE: &str = "secrets.json";

/// `Some(true)` once the secrets are copied too.
fn read_marker(dir: &Path) -> Option<bool> {
    let text = fs::read_to_string(dir.join(MARKER)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("signIn")?.as_bool()
}

fn write_marker(dir: &Path, sign_in: bool) -> io::Result<()> {
    let text = serde_json::json!({ "dataVerified": true, "signIn": sign_in }).to_string();
    let part = dir.join("migration.json.part");
    fs::write(&part, text)?;
    fs::rename(part, dir.join(MARKER))
}

fn sibling(dir: &Path, suffix: &str) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    dir.with_file_name(name)
}

fn copy_folder(old: &Path, new: &Path) -> io::Result<()> {
    let staging = sibling(new, ".migrating");
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    let result = copy_tree(old, &staging, true)
        .and_then(|()| repoint_settings(&staging, old, new))
        .and_then(|()| write_marker(&staging, false))
        .and_then(|()| move_into_place(&staging, new));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn copy_tree(from: &Path, to: &Path, top: bool) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let skipped = |list: &[&str]| list.iter().any(|skip| name.as_os_str() == *skip);
        if skipped(&SKIP_ANY) || (top && skipped(&SKIP_TOP)) {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(&name);
        // Links are not followed: only what is really in the folder moves.
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, false)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
            if digest(&entry.path())? != digest(&target)? {
                return Err(io::Error::other("a copied file does not match its source"));
            }
        }
    }
    Ok(())
}

fn digest(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buffer[..read]);
    }
}

/// Settings that name a file inside the old folder follow the copy.
fn repoint_settings(staging: &Path, old: &Path, new: &Path) -> io::Result<()> {
    fn walk(value: &mut serde_json::Value, old: &str, new: &str) -> bool {
        match value {
            serde_json::Value::String(text) => match text.strip_prefix(old) {
                Some(rest) if rest.starts_with(['/', '\\']) => {
                    *text = format!("{new}{rest}");
                    true
                }
                _ => false,
            },
            serde_json::Value::Array(items) => {
                items.iter_mut().fold(false, |hit, item| walk(item, old, new) | hit)
            }
            serde_json::Value::Object(map) => {
                map.values_mut().fold(false, |hit, item| walk(item, old, new) | hit)
            }
            _ => false,
        }
    }
    let file = staging.join("config.json");
    let Ok(text) = fs::read_to_string(&file) else { return Ok(()) };
    // A damaged file is the settings store's business; it is copied as it is.
    let Ok(mut value) = serde_json::from_str(&text) else { return Ok(()) };
    if walk(&mut value, &old.to_string_lossy(), &new.to_string_lossy()) {
        fs::write(file, serde_json::to_vec_pretty(&value).map_err(io::Error::other)?)?;
    }
    Ok(())
}

/// Renames the checked copy to `new`. A folder already there (from a start
/// whose copy failed) is set aside, never deleted.
fn move_into_place(staging: &Path, new: &Path) -> io::Result<()> {
    let mut aside = None;
    if new.exists() && fs::remove_dir(new).is_err() {
        let free = (0..100)
            .map(|n| sibling(new, &format!(".before-migration-{n}")))
            .find(|path| !path.exists())
            .ok_or_else(|| io::Error::other("too many set-aside folders"))?;
        fs::rename(new, &free)?;
        aside = Some(free);
    }
    let result = fs::rename(staging, new);
    if result.is_err()
        && let Some(aside) = aside
    {
        let _ = fs::rename(aside, new);
    }
    result
}

fn layout(header: &str) -> Option<(char, usize)> {
    let (slot, count) = header.split_once(':')?;
    let slot = slot.chars().next().filter(|slot| matches!(slot, 'a' | 'b'))?;
    Some((slot, count.parse().ok().filter(|count| *count <= 64)?))
}

fn put(keyring: &dyn KeyringBackend, key: &str, value: &str) -> Result<(), String> {
    let new = ytm_core::identity::KEYRING_SERVICE;
    keyring.set(new, key, value)?;
    if keyring.get(new, key)?.as_deref() == Some(value) {
        Ok(())
    } else {
        Err("the secret store did not return what was written".into())
    }
}

/// Copies each secret the new service does not have yet.
fn copy_secrets_from(keyring: &dyn KeyringBackend, old: &str, new: &str) -> Result<(), String> {
    for key in OTHER_SECRETS {
        if keyring.get(new, key)?.is_none()
            && let Some(value) = keyring.get(old, key)?
        {
            put(keyring, key, &value)?;
        }
    }
    if keyring.get(new, SESSION)?.is_some() {
        return Ok(());
    }
    let Some(header) = keyring.get(old, SESSION)? else { return Ok(()) };
    if let Some((slot, count)) = layout(&header) {
        for index in 0..count {
            let key = format!("{SESSION}.{slot}.{index}");
            let value = keyring.get(old, &key)?.ok_or("a part of the stored sign-in is missing")?;
            put(keyring, &key, &value)?;
        }
    }
    // The header last: without it the new service holds no sign-in.
    put(keyring, SESSION, &header)
}

/// Earlier folders found on this start, with the keyring service they used, so a
/// sign-out can remove the old sign-in copies too.
static OLD_DIRS: OnceLock<Vec<(PathBuf, &'static str)>> = OnceLock::new();

/// The identities an existing user may come from, newest first: the previous app
/// (Magpi) and the build before it (`ytmdesktop-rs`).
const LEGACY_IDENTITIES: [(&str, &str); 2] = [
    (ytm_core::identity::LEGACY_PRODUCT_DIR, ytm_core::identity::LEGACY_APP_ID),
    (ytm_core::identity::OLD_APP_ID, ytm_core::identity::OLD_APP_ID),
];

/// The real first start. Call with the single-instance locks held and before
/// anything opens the data folder.
pub fn first_start() -> Outcome {
    if std::env::var_os("YTMD_USER_DATA").is_some_and(|value| !value.is_empty()) {
        return Outcome::NothingToDo;
    }
    let Some(new) = ytm_core::identity::config_dir() else { return Outcome::NothingToDo };
    let mut found: Vec<(PathBuf, &'static str)> = Vec::new();
    for (dir_name, service) in LEGACY_IDENTITIES {
        let old = new.with_file_name(dir_name);
        if old.is_dir() {
            found.push((old, service));
        }
    }
    if !found.is_empty() {
        let _ = OLD_DIRS.set(found.clone());
    }
    let new_service = ytm_core::identity::KEYRING_SERVICE;
    let mut outcome = Outcome::NothingToDo;
    for (old, service) in found {
        let result = migrate_from(&old, &new, service, new_service, &OsKeyring);
        if outcome == Outcome::NothingToDo
            || matches!(result, Outcome::Failed(_) | Outcome::SignInPending)
        {
            outcome = result;
        }
    }
    outcome
}

/// A sign-out also removes the copies of the sign-in the earlier builds left.
/// Does nothing unless [`first_start`] found one of those folders.
pub(crate) fn forget_old_sign_in() {
    if let Some(dirs) = OLD_DIRS.get() {
        for (dir, service) in dirs {
            forget_from(dir, service, &OsKeyring);
        }
    }
}

#[cfg(test)]
fn forget(old_dir: &Path, keyring: &dyn KeyringBackend) {
    forget_from(old_dir, ytm_core::identity::OLD_APP_ID, keyring);
}

fn forget_from(old_dir: &Path, old: &str, keyring: &dyn KeyringBackend) {
    for slot in ['a', 'b'] {
        for index in 0..64 {
            let key = format!("{SESSION}.{slot}.{index}");
            if !matches!(keyring.get(old, &key), Ok(Some(_))) {
                break;
            }
            let _ = keyring.delete(old, &key);
        }
    }
    let _ = keyring.delete(old, SESSION);
    let _ = fs::remove_file(old_dir.join(SECRETS_FILE));
    let _ = ytm_signin::profile::finish_removal(old_dir);
    ytm_signin::profile::sign_out(old_dir);
}

#[cfg(test)]
#[path = "migrate_tests.rs"]
mod tests;
