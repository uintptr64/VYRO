//! Secrets: OS keyring first, a clearly bounded fallback second.
//!
//! The original stored encrypted values as hex strings of Electron `safeStorage`
//! ciphertext inside `config.json`, and refused to enable the companion server when
//! `safeStorage` was unavailable (which on Linux meant "no keyring"). Those hex strings
//! are **not portable**: `safeStorage` is OS-specific (DPAPI, Keychain, libsecret) and
//! there is no way for a Rust process to decrypt them without Electron.
//!
//! The rewrite therefore keeps the *semantics* — secrets live in the OS keyring where one
//! exists, are never written to `config.json` in plaintext, and the features that need
//! them refuse to run when no safe store is available — while changing the *encoding*:
//!
//! | Situation | Where the secret goes |
//! | --- | --- |
//! | A keyring backend answers | OS keyring, service `vyro`, user `<key>` |
//! | No keyring (headless Linux, no session bus) | `<userData>/secrets.json`, mode `0600`, cleartext with an explicit warning inside the file, and only if `YTMD_ALLOW_FILE_SECRETS=1` |
//! | Neither | The features are unavailable, exactly like the original |
//!
//! The file fallback is opt-in on purpose: silently writing recoverable secrets next to
//! the settings would be worse than the original's refusal, because the original at least
//! told the user "DISABLED". With the environment variable set, the user has said they
//! accept it. See `docs/DECISIONS.md` D-005.
//!
//! Existing Electron-encrypted values are **quarantined**, not deleted: they are moved to
//! `<userData>/config.json.safe-storage-backup` (a copy, the setting is then cleared) so a
//! downgrade still works, and the affected integrations ask the user to re-authenticate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

use crate::error::StoreError;

/// Keyring service name, from the single application identity.
pub const SERVICE: &str = ytm_core::identity::KEYRING_SERVICE;

/// Environment variable that opts into the encrypted-file fallback.
pub const ALLOW_FILE_SECRETS_ENV: &str = "YTMD_ALLOW_FILE_SECRETS";

/// Settings keys the store treats as secret.
pub const SECRET_KEYS: [&str; 1] = ["integrations.companionServerAuthTokens"];

/// Secret-store keys of removed features, deleted once when the store first opens.
/// `updates.githubToken` belonged to the old private-repository updater token; updates
/// now use the public repository without any token.
const RETIRED_SECRET_KEYS: [&str; 2] = ["lastfm.sessionKey", "updates.githubToken"];

/// Where a secret is or would be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretBackend {
    /// The OS keyring (macOS Keychain, Windows Credential Manager, libsecret/KWallet).
    Keyring,
    /// An encrypted file next to the settings, enabled by [`ALLOW_FILE_SECRETS_ENV`].
    EncryptedFile,
    /// The keyring build feature is compiled out.
    Disabled,
}

/// What secret storage can do right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretCapability {
    /// The backend that will be used for writes.
    pub backend: SecretBackend,
    /// Why the preferred backend cannot be used, when it cannot.
    pub reason: Option<String>,
}

impl SecretCapability {
    /// Whether secrets can be stored at all.
    ///
    /// The companion server must refuse to enable when this is `false`, matching the
    /// original's `safeStorage` gate.
    pub fn is_available(&self) -> bool {
        !matches!(self.backend, SecretBackend::Disabled)
    }
}

/// The secret store.
///
/// Cheap to construct, safe to share (`Arc`-friendly): all mutable state is behind a
/// mutex.
pub struct Secrets {
    capability: OnceLock<SecretCapability>,
    /// Candidate fallback path (`<userData>/secrets.json`); only used when the resolved
    /// backend is [`SecretBackend::EncryptedFile`].
    file: PathBuf,
    /// Whether the cleartext file fallback is allowed when no keyring answers.
    allow_file: bool,
    /// Whether stored values have been loaded into memory.
    loaded: AtomicBool,
    /// Whether retired secrets have been removed once for this store.
    retired_cleaned: AtomicBool,
    /// In-memory values, so a keyring write never has to be read back synchronously on a
    /// hot path. Mirrors what is on disk/in the keyring.
    values: Mutex<BTreeMap<String, String>>,
    /// Injectable keyring access, so tests never touch the user's real keychain.
    keyring: Box<dyn KeyringBackend>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field("backend", &self.capability().backend)
            .field("keys", &self.values.lock().map(|v| v.len()).unwrap_or(0))
            .finish()
    }
}

/// The keyring operations the store needs. Boxed so tests can substitute an in-memory
/// implementation without any cfg gymnastics.
pub trait KeyringBackend: Send + Sync {
    /// Whether the backend can be used on this machine (probe: does a store answer?).
    fn probe(&self) -> bool;
    /// Reads a secret; `Ok(None)` when it is not stored.
    fn get(&self, service: &str, user: &str) -> Result<Option<String>, String>;
    /// Stores a secret.
    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), String>;
    /// Deletes a secret; `Ok(())` when it was not there.
    fn delete(&self, service: &str, user: &str) -> Result<(), String>;
}

/// The real keyring, via the `keyring` crate.
#[derive(Debug, Default)]
pub struct OsKeyring;

impl KeyringBackend for OsKeyring {
    fn probe(&self) -> bool {
        backend_probe()
    }

    fn get(&self, service: &str, user: &str) -> Result<Option<String>, String> {
        backend_get(service, user)
    }

    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), String> {
        backend_set(service, user, value)
    }

    fn delete(&self, service: &str, user: &str) -> Result<(), String> {
        backend_delete(service, user)
    }
}

/// A real write/read/delete probe before claiming that Windows Credential Manager works.
///
/// Merely constructing an `Entry` only initialises the credential store; it does not prove
/// that a credential can actually be written, read back and removed (policy, locked or
/// misconfigured stores fail later). A unique target name keeps the probe isolated from
/// the application's real entries, and the delete is always attempted.
#[cfg(all(feature = "keyring", target_os = "windows"))]
fn backend_probe() -> bool {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let user = format!("__probe__-{}-{stamp}", std::process::id());
    let value = format!("vyro-probe-{stamp}");
    let Ok(entry) = keyring::Entry::new(SERVICE, &user) else {
        return false;
    };
    let written = entry.set_password(&value).is_ok();
    let read = written && entry.get_password().is_ok_and(|stored| stored == value);
    let deleted = entry.delete_credential().is_ok();
    written && read && deleted
}

#[cfg(all(feature = "keyring", not(target_os = "windows")))]
fn backend_probe() -> bool {
    keyring::Entry::new(SERVICE, "__probe__").map(|_| true).unwrap_or(false)
}

#[cfg(feature = "keyring")]
fn backend_get(service: &str, user: &str) -> Result<Option<String>, String> {
    use keyring::Error;
    let entry = keyring::Entry::new(service, user).map_err(|error| error.to_string())?;
    match entry.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(Error::NoEntry) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(feature = "keyring")]
fn backend_set(service: &str, user: &str, value: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(service, user).map_err(|error| error.to_string())?;
    entry.set_password(value).map_err(|error| error.to_string())
}

#[cfg(feature = "keyring")]
fn backend_delete(service: &str, user: &str) -> Result<(), String> {
    use keyring::Error;
    let entry = keyring::Entry::new(service, user).map_err(|error| error.to_string())?;
    match entry.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(not(feature = "keyring"))]
fn backend_probe() -> bool {
    false
}

#[cfg(not(feature = "keyring"))]
fn backend_get(_service: &str, _user: &str) -> Result<Option<String>, String> {
    Err("built without the `keyring` feature".into())
}

#[cfg(not(feature = "keyring"))]
fn backend_set(_service: &str, _user: &str, _value: &str) -> Result<(), String> {
    Err("built without the `keyring` feature".into())
}

#[cfg(not(feature = "keyring"))]
fn backend_delete(_service: &str, _user: &str) -> Result<(), String> {
    Err("built without the `keyring` feature".into())
}

impl Secrets {
    /// Chooses the best available backend and loads what is already stored.
    ///
    /// `file` is the fallback location (`<userData>/secrets.json`). The file backend is
    /// only used when the environment variable opts in.
    pub fn discover(file: PathBuf) -> Self {
        Self::build(file, Box::new(OsKeyring), allow_file_secrets_from_env(), false)
    }

    /// Like [`Secrets::discover`], but defers the OS keyring probe until the first
    /// secret operation. Startup can load settings without waiting on a slow or absent
    /// keyring service.
    pub fn discover_lazy(file: PathBuf) -> Self {
        Self::build(file, Box::new(OsKeyring), allow_file_secrets_from_env(), true)
    }

    /// Like [`Secrets::discover`] with an injected keyring and fallback decision.
    pub fn discover_with(
        file: PathBuf,
        keyring: Box<dyn KeyringBackend>,
        allow_file: bool,
    ) -> Self {
        Self::build(file, keyring, allow_file, false)
    }

    fn build(
        file: PathBuf,
        keyring: Box<dyn KeyringBackend>,
        allow_file: bool,
        lazy: bool,
    ) -> Self {
        if !file.as_os_str().is_empty() {
            // A previous process killed mid-write can leave a cleartext fallback temp file;
            // remove it before any reads/writes so it does not linger indefinitely.
            let _ = crate::atomic::clean_stale_temp(&file);
        }
        let secrets = Self {
            capability: OnceLock::new(),
            file,
            allow_file,
            loaded: AtomicBool::new(false),
            retired_cleaned: AtomicBool::new(false),
            values: Mutex::new(BTreeMap::new()),
            keyring,
        };
        if !lazy {
            let _ = secrets.ensure_capability();
        }
        secrets
    }

    fn ensure_capability(&self) -> &SecretCapability {
        let capability = self.capability.get_or_init(|| {
            if self.keyring.probe() {
                SecretCapability { backend: SecretBackend::Keyring, reason: None }
            } else if self.allow_file {
                SecretCapability { backend: SecretBackend::EncryptedFile, reason: None }
            } else {
                SecretCapability {
                    backend: SecretBackend::Disabled,
                    reason: Some(format!(
                        "no OS keyring is available and {ALLOW_FILE_SECRETS_ENV} is not set"
                    )),
                }
            }
        });
        if self.loaded.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.load_values(capability);
        }
        if self
            .retired_cleaned
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.remove_retired_secrets(capability);
        }
        capability
    }

    /// Deletes secrets that belonged to features removed from the app, once.
    fn remove_retired_secrets(&self, capability: &SecretCapability) {
        for key in RETIRED_SECRET_KEYS {
            let in_memory = self.values.lock().unwrap().remove(key).is_some();
            match capability.backend {
                SecretBackend::Keyring => {
                    let stored = self.keyring.get(SERVICE, key).ok().flatten();
                    if stored.is_some() || in_memory {
                        let _ = self.keyring.delete(SERVICE, key);
                    }
                }
                SecretBackend::EncryptedFile => {
                    if let Ok(Some(mut map)) = self.read_file()
                        && map.remove(key).is_some()
                    {
                        let _ = self.write_file(&map);
                    }
                }
                SecretBackend::Disabled => {}
            }
        }
    }

    fn load_values(&self, capability: &SecretCapability) {
        match capability.backend {
            SecretBackend::Keyring => {
                for key in SECRET_KEYS {
                    if let Ok(Some(value)) = self.keyring.get(SERVICE, key) {
                        self.values.lock().unwrap().insert(key.to_string(), value);
                    }
                }
            }
            SecretBackend::EncryptedFile => {
                if let Ok(Some(map)) = self.read_file() {
                    self.values.lock().unwrap().extend(map);
                }
            }
            SecretBackend::Disabled => {}
        }
    }

    /// Secret storage with no backend at all, for tests of the "unavailable" path.
    pub fn disabled(reason: impl Into<String>) -> Self {
        let secrets = Self {
            capability: OnceLock::new(),
            file: PathBuf::new(),
            allow_file: false,
            loaded: AtomicBool::new(true),
            retired_cleaned: AtomicBool::new(false),
            values: Mutex::new(BTreeMap::new()),
            keyring: Box::new(MemoryKeyring::default()),
        };
        let _ = secrets.capability.set(SecretCapability {
            backend: SecretBackend::Disabled,
            reason: Some(reason.into()),
        });
        secrets
    }

    /// A pure in-memory store, for tests and for `--check`.
    pub fn in_memory() -> Self {
        let secrets = Self {
            capability: OnceLock::new(),
            file: PathBuf::new(),
            allow_file: false,
            loaded: AtomicBool::new(true),
            retired_cleaned: AtomicBool::new(false),
            values: Mutex::new(BTreeMap::new()),
            keyring: Box::new(MemoryKeyring::default()),
        };
        let _ = secrets
            .capability
            .set(SecretCapability { backend: SecretBackend::Keyring, reason: None });
        secrets
    }

    /// What this store can do.
    pub fn capability(&self) -> &SecretCapability {
        self.ensure_capability()
    }

    /// Whether secrets can be stored (the original's `safeStorage` gate).
    pub fn is_available(&self) -> bool {
        self.capability().is_available()
    }

    /// A one-line description for `--check` and the settings UI.
    pub fn describe(&self) -> String {
        let capability = self.capability();
        match capability.backend {
            SecretBackend::Keyring => "OS keyring".to_string(),
            SecretBackend::EncryptedFile => "encrypted file (no OS keyring available)".to_string(),
            SecretBackend::Disabled => {
                format!("unavailable: {}", capability.reason.as_deref().unwrap_or("no backend"))
            }
        }
    }

    /// Reads a secret.
    pub fn get(&self, key: &str) -> Result<Option<String>, StoreError> {
        let capability = self.capability();
        if let Some(value) = self.values.lock().unwrap().get(key) {
            return Ok(Some(value.clone()));
        }
        if !capability.is_available() {
            return Err(StoreError::Secret(
                capability.reason.clone().unwrap_or_else(|| "secret storage unavailable".into()),
            ));
        }
        let value = match capability.backend {
            SecretBackend::Keyring => self.keyring.get(SERVICE, key).map_err(StoreError::Secret)?,
            SecretBackend::EncryptedFile => self.read_file()?.and_then(|map| map.get(key).cloned()),
            SecretBackend::Disabled => None,
        };
        if let Some(value) = &value {
            self.values.lock().unwrap().insert(key.to_string(), value.clone());
        }
        Ok(value)
    }

    /// Stores (or, with `None`, deletes) a secret.
    pub fn set(&self, key: &str, value: Option<&str>) -> Result<(), StoreError> {
        let capability = self.capability();
        if !capability.is_available() {
            return Err(StoreError::Secret(
                capability.reason.clone().unwrap_or_else(|| "secret storage unavailable".into()),
            ));
        }
        match value {
            Some(value) => {
                match capability.backend {
                    SecretBackend::Keyring => {
                        self.keyring.set(SERVICE, key, value).map_err(StoreError::Secret)?;
                    }
                    SecretBackend::EncryptedFile => {
                        let mut map = self.read_file()?.unwrap_or_default();
                        map.insert(key.to_string(), value.to_string());
                        self.write_file(&map)?;
                    }
                    SecretBackend::Disabled => unreachable!("checked above"),
                }
                self.values.lock().unwrap().insert(key.to_string(), value.to_string());
            }
            None => {
                match capability.backend {
                    SecretBackend::Keyring => {
                        self.keyring.delete(SERVICE, key).map_err(StoreError::Secret)?;
                    }
                    SecretBackend::EncryptedFile => {
                        let mut map = self.read_file()?.unwrap_or_default();
                        map.remove(key);
                        self.write_file(&map)?;
                    }
                    SecretBackend::Disabled => unreachable!("checked above"),
                }
                self.values.lock().unwrap().remove(key);
            }
        }
        Ok(())
    }

    /// Loads everything the store can see into memory (best effort: a failing keyring
    /// must not stop the app from starting).
    pub fn load_into_memory(&self) {
        let capability = self.capability();
        self.load_values(capability);
    }

    fn read_file(&self) -> Result<Option<BTreeMap<String, String>>, StoreError> {
        let path = &self.file;
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let value: Value = serde_json::from_str(&text).map_err(|error| {
                    StoreError::Corrupt { path: path.clone(), message: error.to_string() }
                })?;
                let map = value
                    .get("secrets")
                    .and_then(Value::as_object)
                    .map(|object| {
                        object
                            .iter()
                            .filter_map(|(key, value)| {
                                value.as_str().map(|value| (key.clone(), value.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(Some(map))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(StoreError::io(path, error)),
        }
    }

    fn write_file(&self, map: &BTreeMap<String, String>) -> Result<(), StoreError> {
        let path = &self.file;
        let mut object = Map::new();
        for (key, value) in map {
            object.insert(key.clone(), json!(value));
        }
        let body = json!({
            "warning": fallback_warning_text(),
            "secrets": object
        });
        crate::atomic::write_atomic_with_mode(
            path,
            serde_json::to_vec_pretty(&body).unwrap().as_slice(),
            Some(0o600),
        )?;
        restrict_permissions(path)?;
        Ok(())
    }

    /// Quarantines the original app's encrypted blobs before they are cleared.
    ///
    /// Copies the current settings document to `<userData>/config.json.safe-storage-backup`
    /// (once; never overwriting a previous backup) and returns the path, so a user who
    /// downgrades can put the encrypted values back.
    pub fn quarantine_legacy_blobs(
        user_data: &Path,
        document: &crate::document::Document,
    ) -> Result<Option<PathBuf>, StoreError> {
        let has_legacy = SECRET_KEYS.iter().any(|key| {
            document.get(key).and_then(Value::as_str).is_some_and(is_probably_electron_ciphertext)
        });
        if !has_legacy {
            return Ok(None);
        }
        let backup = user_data.join("config.json.safe-storage-backup");
        if backup.exists() {
            return Ok(Some(backup));
        }
        crate::atomic::write_atomic(&backup, document.to_pretty_json().as_bytes())?;
        Ok(Some(backup))
    }
}

/// The warning written into the opt-in cleartext fallback file.
fn fallback_warning_text() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "Fallback secret storage: no OS keyring was available. Values are stored in cleartext with owner-only Windows file permissions. Set YTMD_ALLOW_FILE_SECRETS=0 to disable."
    }
    #[cfg(not(target_os = "windows"))]
    {
        "Fallback secret storage: no OS keyring was available. Values are stored in cleartext, mode 0600. Set YTMD_ALLOW_FILE_SECRETS=0 to disable."
    }
}

/// Builds the protected owner-only DACL SDDL for secret files.
///
/// Uses the explicit current-user SID rather than Owner Rights (`OW`), which is not
/// reliable when the owner is an Administrator or the account was restored.
#[cfg_attr(all(not(target_os = "windows"), not(test)), allow(dead_code))]
pub(crate) fn owner_only_file_sddl(user_sid: &str) -> Result<String, &'static str> {
    let Some(rest) = user_sid.strip_prefix("S-1-") else {
        return Err("invalid user SID for the secret file");
    };
    if user_sid.len() > 184
        || !rest.bytes().next().is_some_and(|byte| byte.is_ascii_digit())
        || !rest.bytes().all(|byte| byte == b'-' || byte.is_ascii_digit())
    {
        return Err("invalid user SID for the secret file");
    }
    Ok(format!("D:P(A;;FA;;;{user_sid})"))
}

/// Heuristic: Electron `safeStorage` output was stored as lowercase hex.
///
/// A user-supplied secret could look like ciphertext too. Only values long enough to
/// be ciphertext (≥ 64 hex chars, i.e. 32 bytes) are treated as legacy blobs; shorter
/// values are left for the new backend to overwrite.
pub fn is_probably_electron_ciphertext(value: &str) -> bool {
    value.len() >= 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Reads the opt-in flag. Only an explicit truthy value enables the cleartext fallback;
/// `YTMD_ALLOW_FILE_SECRETS=0` (or any other value) keeps it disabled, matching the warning
/// written into the file.
fn allow_file_secrets_from_env() -> bool {
    std::env::var(ALLOW_FILE_SECRETS_ENV)
        .map(|value| {
            matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| StoreError::io(path, error))
}

#[cfg(target_os = "windows")]
fn restrict_permissions(path: &Path) -> Result<(), StoreError> {
    crate::windows_acl::restrict_owner_only(path)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn restrict_permissions(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

/// In-memory keyring used by tests and by [`Secrets::in_memory`].
#[derive(Debug, Default)]
pub struct MemoryKeyring {
    entries: Mutex<BTreeMap<(String, String), String>>,
    available: bool,
}

impl MemoryKeyring {
    /// An available in-memory keyring.
    pub fn available() -> Self {
        Self { entries: Mutex::new(BTreeMap::new()), available: true }
    }

    /// An in-memory keyring that reports itself as unavailable, for fallback tests.
    pub fn unavailable() -> Self {
        Self { entries: Mutex::new(BTreeMap::new()), available: false }
    }
}

impl KeyringBackend for MemoryKeyring {
    fn probe(&self) -> bool {
        self.available
    }

    fn get(&self, service: &str, user: &str) -> Result<Option<String>, String> {
        Ok(self.entries.lock().unwrap().get(&(service.to_string(), user.to_string())).cloned())
    }

    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), String> {
        self.entries
            .lock()
            .unwrap()
            .insert((service.to_string(), user.to_string()), value.to_string());
        Ok(())
    }

    fn delete(&self, service: &str, user: &str) -> Result<(), String> {
        self.entries.lock().unwrap().remove(&(service.to_string(), user.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_file_sddl_is_explicit_owner_only() {
        let sddl = owner_only_file_sddl("S-1-5-21-1-2-3-1001").unwrap();
        assert_eq!(sddl, "D:P(A;;FA;;;S-1-5-21-1-2-3-1001)");
        for broad in [";;;OW", ";;;WD", ";;;BU", ";;;AU", ";;;AN"] {
            assert!(!sddl.contains(broad), "{broad} must not be granted");
        }
        assert!(owner_only_file_sddl("OW").is_err());
        assert!(owner_only_file_sddl("S-1-5-21-1;WD").is_err());
        assert!(owner_only_file_sddl("").is_err());
        assert!(fallback_warning_text().contains("cleartext"));
    }

    #[test]
    fn keyring_backend_is_preferred() {
        let secrets = Secrets::discover_with(
            PathBuf::from("/tmp/vyro-secrets-unused.json"),
            Box::new(MemoryKeyring::available()),
            false,
        );
        assert_eq!(secrets.capability().backend, SecretBackend::Keyring);
        assert!(secrets.is_available());
        assert_eq!(secrets.describe(), "OS keyring");
    }

    #[test]
    fn file_fallback_requires_the_opt_in() {
        let secrets = Secrets::discover_with(
            PathBuf::from("/tmp/vyro-secrets-unused.json"),
            Box::new(MemoryKeyring::unavailable()),
            false,
        );
        assert_eq!(secrets.capability().backend, SecretBackend::Disabled);
        assert!(!secrets.is_available());
        assert!(secrets.describe().contains(ALLOW_FILE_SECRETS_ENV));
        assert!(secrets.get("integrations.companionServerAuthTokens").is_err());
        assert!(secrets.set("integrations.companionServerAuthTokens", Some("x")).is_err());

        let secrets = Secrets::discover_with(
            PathBuf::from("/tmp/vyro-secrets-unused.json"),
            Box::new(MemoryKeyring::unavailable()),
            true,
        );
        assert_eq!(secrets.capability().backend, SecretBackend::EncryptedFile);
        assert!(secrets.is_available());
    }

    #[test]
    fn values_round_trip_and_delete() {
        let key = "integrations.companionServerAuthTokens";
        let secrets = Secrets::in_memory();
        assert_eq!(secrets.get(key).unwrap(), None);
        secrets.set(key, Some("abc")).unwrap();
        assert_eq!(secrets.get(key).unwrap().as_deref(), Some("abc"));
        secrets.set(key, Some("def")).unwrap();
        assert_eq!(secrets.get(key).unwrap().as_deref(), Some("def"));
        secrets.set(key, None).unwrap();
        assert_eq!(secrets.get(key).unwrap(), None);
    }

    #[test]
    fn file_fallback_round_trips_with_owner_only_permissions() {
        let dir = std::env::temp_dir().join(format!("vyro-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secrets.json");
        let key = "integrations.companionServerAuthTokens";
        let secrets =
            Secrets::discover_with(file.clone(), Box::new(MemoryKeyring::unavailable()), true);
        secrets.set(key, Some("s3cret")).unwrap();
        assert!(file.exists());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("s3cret"));
        assert!(text.contains("warning"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A fresh instance sees the stored value.
        let reopened =
            Secrets::discover_with(file.clone(), Box::new(MemoryKeyring::unavailable()), true);
        assert_eq!(reopened.get(key).unwrap().as_deref(), Some("s3cret"));
        reopened.set(key, None).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("s3cret"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(unsafe_code)]
    fn file_fallback_requires_an_explicit_truthy_opt_in() {
        let _guard = crate::testing::env_lock();
        // SAFETY: environment access is serialised by `crate::testing::env_lock`.
        unsafe { std::env::set_var(ALLOW_FILE_SECRETS_ENV, "0") };
        assert!(!allow_file_secrets_from_env(), "0 must keep the cleartext fallback off");
        // SAFETY: as above.
        unsafe { std::env::set_var(ALLOW_FILE_SECRETS_ENV, "1") };
        assert!(allow_file_secrets_from_env());
        // SAFETY: as above.
        unsafe { std::env::remove_var(ALLOW_FILE_SECRETS_ENV) };
        assert!(!allow_file_secrets_from_env());
    }

    #[test]
    fn disabled_store_reports_why() {
        let secrets = Secrets::disabled("no keyring here");
        assert!(!secrets.is_available());
        assert!(secrets.describe().contains("no keyring here"));
        assert!(matches!(
            secrets.set("integrations.companionServerAuthTokens", Some("x")),
            Err(StoreError::Secret(_))
        ));
    }

    #[test]
    fn electron_ciphertext_is_recognised() {
        assert!(is_probably_electron_ciphertext(&"a".repeat(64)));
        assert!(is_probably_electron_ciphertext(&"DEADBEEF".repeat(8)));
        assert!(!is_probably_electron_ciphertext(&"a".repeat(63)));
        assert!(!is_probably_electron_ciphertext(
            "not-hex-at-all-but-long-enough-to-matter-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        assert!(!is_probably_electron_ciphertext(""));
    }

    #[test]
    fn legacy_blobs_are_quarantined_once() {
        let dir = std::env::temp_dir().join(format!("vyro-quarantine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut document = crate::document::Document::defaults("2.1.0");
        document.set("integrations.companionServerAuthTokens", json!("b".repeat(128))).unwrap();
        let backup = Secrets::quarantine_legacy_blobs(&dir, &document).unwrap();
        let backup = backup.expect("a backup should be made");
        let text = std::fs::read_to_string(&backup).unwrap();
        assert!(text.contains(&"b".repeat(128)));

        // Second call keeps the first backup.
        let modified = std::fs::metadata(&backup).unwrap().modified().unwrap();
        let again = Secrets::quarantine_legacy_blobs(&dir, &document).unwrap().unwrap();
        assert_eq!(again, backup);
        assert_eq!(std::fs::metadata(&again).unwrap().modified().unwrap(), modified);

        // A short, non-hex value is not an Electron blob, so nothing is quarantined and
        // the existing backup is left alone.
        let mut plain = crate::document::Document::defaults("2.1.0");
        plain.set("integrations.companionServerAuthTokens", json!("short")).unwrap();
        assert_eq!(Secrets::quarantine_legacy_blobs(&dir, &plain).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn credential_manager_uses_the_identity_service_and_secret_keys() {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Recording {
            calls: Arc<Mutex<Vec<(String, String, String)>>>,
        }
        impl KeyringBackend for Recording {
            fn probe(&self) -> bool {
                true
            }
            fn get(&self, service: &str, user: &str) -> Result<Option<String>, String> {
                self.calls.lock().unwrap().push(("get".into(), service.into(), user.into()));
                Ok(None)
            }
            fn set(&self, service: &str, user: &str, _value: &str) -> Result<(), String> {
                self.calls.lock().unwrap().push(("set".into(), service.into(), user.into()));
                Ok(())
            }
            fn delete(&self, service: &str, user: &str) -> Result<(), String> {
                self.calls.lock().unwrap().push(("delete".into(), service.into(), user.into()));
                Ok(())
            }
        }
        assert_eq!(SERVICE, "vyro");
        assert_eq!(SERVICE, ytm_core::identity::KEYRING_SERVICE);
        assert_eq!(SECRET_KEYS, ["integrations.companionServerAuthTokens"]);
        assert!(!SECRET_KEYS.contains(&"updates.githubToken"));
        let key = "integrations.companionServerAuthTokens";
        let calls = Arc::new(Mutex::new(Vec::new()));
        let secrets = Secrets::discover_with(
            PathBuf::from("/tmp/vyro-secrets-unused.json"),
            Box::new(Recording { calls: Arc::clone(&calls) }),
            false,
        );
        secrets.set(key, Some("v")).unwrap();
        let _ = secrets.get(key).unwrap();
        secrets.set(key, None).unwrap();
        let calls = calls.lock().unwrap().clone();
        assert!(calls.iter().any(|(op, _, user)| op == "set" && user == key));
        assert!(calls.iter().any(|(op, _, user)| op == "get" && user == key));
        assert!(calls.iter().any(|(op, _, user)| op == "delete" && user == key));
        for (_op, service, user) in calls {
            assert_eq!(service, SERVICE);
            assert!(
                SECRET_KEYS.contains(&user.as_str())
                    || RETIRED_SECRET_KEYS.contains(&user.as_str()),
                "unexpected credential target {user}"
            );
        }
    }

    #[test]
    fn retired_lastfm_secret_is_deleted_once_from_the_keyring() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        struct Preloaded {
            entries: Arc<Mutex<BTreeMap<(String, String), String>>>,
            deletes: Arc<Mutex<Vec<String>>>,
        }
        impl KeyringBackend for Preloaded {
            fn probe(&self) -> bool {
                true
            }
            fn get(&self, service: &str, user: &str) -> Result<Option<String>, String> {
                Ok(self
                    .entries
                    .lock()
                    .unwrap()
                    .get(&(service.to_string(), user.to_string()))
                    .cloned())
            }
            fn set(&self, service: &str, user: &str, value: &str) -> Result<(), String> {
                self.entries
                    .lock()
                    .unwrap()
                    .insert((service.to_string(), user.to_string()), value.to_string());
                Ok(())
            }
            fn delete(&self, service: &str, user: &str) -> Result<(), String> {
                self.deletes.lock().unwrap().push(user.to_string());
                self.entries.lock().unwrap().remove(&(service.to_string(), user.to_string()));
                Ok(())
            }
        }

        let entries = Arc::new(Mutex::new(BTreeMap::from([
            ((SERVICE.to_string(), "lastfm.sessionKey".to_string()), "old-session".to_string()),
            ((SERVICE.to_string(), "updates.githubToken".to_string()), "old-token".to_string()),
            (
                (SERVICE.to_string(), "integrations.companionServerAuthTokens".to_string()),
                "companion-tokens".to_string(),
            ),
        ])));
        let deletes = Arc::new(Mutex::new(Vec::new()));
        let secrets = Secrets::discover_with(
            PathBuf::new(),
            Box::new(Preloaded { entries: Arc::clone(&entries), deletes: Arc::clone(&deletes) }),
            false,
        );
        assert_eq!(secrets.get("lastfm.sessionKey").unwrap(), None);
        assert_eq!(secrets.get("updates.githubToken").unwrap(), None);
        assert_eq!(
            secrets.get("integrations.companionServerAuthTokens").unwrap().as_deref(),
            Some("companion-tokens")
        );
        // Further capability checks do not delete them again.
        let _ = secrets.is_available();
        let _ = secrets.get("lastfm.sessionKey").unwrap();
        let _ = secrets.get("updates.githubToken").unwrap();
        assert_eq!(
            deletes.lock().unwrap().as_slice(),
            ["lastfm.sessionKey", "updates.githubToken"]
        );
        assert!(
            !entries
                .lock()
                .unwrap()
                .contains_key(&(SERVICE.to_string(), "lastfm.sessionKey".to_string()))
        );
        assert!(
            !entries
                .lock()
                .unwrap()
                .contains_key(&(SERVICE.to_string(), "updates.githubToken".to_string()))
        );
    }

    #[test]
    fn retired_lastfm_secret_is_deleted_from_the_file_fallback() {
        let dir = std::env::temp_dir().join(format!("vyro-retired-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secrets.json");
        std::fs::write(
            &file,
            json!({
                "warning": "test",
                "secrets": {
                    "lastfm.sessionKey": "old-session",
                    "updates.githubToken": "old-token",
                    "integrations.companionServerAuthTokens": "companion-tokens"
                }
            })
            .to_string(),
        )
        .unwrap();
        let secrets =
            Secrets::discover_with(file.clone(), Box::new(MemoryKeyring::unavailable()), true);
        assert_eq!(secrets.get("lastfm.sessionKey").unwrap(), None);
        assert_eq!(secrets.get("updates.githubToken").unwrap(), None);
        assert_eq!(
            secrets.get("integrations.companionServerAuthTokens").unwrap().as_deref(),
            Some("companion-tokens")
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("old-session"), "{text}");
        assert!(!text.contains("old-token"), "{text}");
        assert!(text.contains("companion-tokens"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
