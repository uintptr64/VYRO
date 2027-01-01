//! Where the settings file lives, per platform.
//!
//! The rewrite uses its own identity directory (`vyro`) so it never shares
//! `config.json` with another installation.

use std::path::{Path, PathBuf};

use crate::error::StoreError;

/// The rewrite's own per-user directory name, defined once in `ytm-core::identity`.
pub const PRODUCT_DIR: &str = ytm_core::identity::PRODUCT_DIR;

/// The settings file name (`conf`'s `name: "config"` → `config.json`).
pub const CONFIG_FILE: &str = "config.json";

/// Folder of the old Electron v1 app, a sibling of ours in the same parent.
pub const V1_PRODUCT_DIR: &str = "youtube-music-desktop-app";

/// Marker in our data folder recording that the old-app import was already offered.
pub const V1_MARKER_FILE: &str = ".first-run";

/// Environment variable that overrides the whole user-data directory.
///
/// Useful for tests, for portable installs and for running two builds side by side. Not
/// part of the original's contract.
pub const USER_DATA_ENV: &str = "YTMD_USER_DATA";

/// Resolved locations for the settings store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePaths {
    user_data: PathBuf,
}

impl StorePaths {
    /// Builds paths from an explicit user-data directory.
    pub fn from_user_data(user_data: impl Into<PathBuf>) -> Self {
        Self { user_data: user_data.into() }
    }

    /// Discovers the paths for this user.
    ///
    /// `override_dir` wins over [`USER_DATA_ENV`], which wins over the platform default.
    pub fn discover(override_dir: Option<&Path>) -> Result<Self, StoreError> {
        if let Some(dir) = override_dir {
            return Ok(Self::from_user_data(dir));
        }
        if let Some(dir) = std::env::var_os(USER_DATA_ENV).filter(|value| !value.is_empty()) {
            return Ok(Self::from_user_data(PathBuf::from(dir)));
        }
        Ok(Self::from_user_data(default_user_data_dir()?))
    }

    /// `<userData>`.
    pub fn user_data(&self) -> &Path {
        &self.user_data
    }

    /// `<userData>/config.json` — the settings file.
    pub fn config_file(&self) -> PathBuf {
        self.user_data.join(CONFIG_FILE)
    }

    /// The old Electron v1 app's folder next to ours (read-only for the import).
    pub fn v1_dir(&self) -> PathBuf {
        self.user_data
            .parent()
            .map(|parent| parent.join(V1_PRODUCT_DIR))
            .unwrap_or_else(|| self.user_data.join(V1_PRODUCT_DIR))
    }

    /// The old Electron v1 app's `config.json` (read-only).
    pub fn v1_config_file(&self) -> PathBuf {
        self.v1_dir().join(CONFIG_FILE)
    }

    /// The old Electron v1 app's custom stylesheet (read-only).
    pub fn v1_custom_css_file(&self) -> PathBuf {
        self.v1_dir().join("custom").join("css").join("page.css")
    }

    /// Marker in our data folder for the one-time old-app import question.
    pub fn v1_marker_file(&self) -> PathBuf {
        self.user_data.join(V1_MARKER_FILE)
    }

    /// The one-time backup taken before the rewrite writes to an existing
    /// Electron-produced `config.json` for the first time.
    ///
    /// A distinct name per writer means we can never overwrite an earlier backup, and
    /// never touch the file it copies.
    pub fn pre_rewrite_backup(&self) -> PathBuf {
        self.user_data.join("config.json.pre-rewrite.bak")
    }

    /// Directory for secret fallback files when the OS keyring is unavailable.
    pub fn secrets_file(&self) -> PathBuf {
        self.user_data.join("secrets.json")
    }
}

/// The platform's per-user data directory for this product.
///
/// The binary resolves this itself (not only through the packaged launcher), so a direct
/// run writes to the rewrite's own directory instead of the Electron original's.
fn default_user_data_dir() -> Result<PathBuf, StoreError> {
    ytm_core::identity::config_dir().ok_or(StoreError::NoConfigDir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_product_named_and_inside_one_directory() {
        let paths = StorePaths::from_user_data("/tmp/vyro-test");
        assert_eq!(paths.user_data(), Path::new("/tmp/vyro-test"));
        assert_eq!(paths.config_file(), Path::new("/tmp/vyro-test/config.json"));
        assert_eq!(paths.secrets_file(), Path::new("/tmp/vyro-test/secrets.json"));
        assert_eq!(
            paths.pre_rewrite_backup(),
            Path::new("/tmp/vyro-test/config.json.pre-rewrite.bak")
        );
        assert_eq!(paths.v1_marker_file(), Path::new("/tmp/vyro-test/.first-run"));
    }

    #[test]
    fn the_old_app_folder_is_a_sibling_with_its_own_name() {
        let paths = StorePaths::from_user_data("/home/u/.config/vyro");
        assert_eq!(paths.v1_dir(), Path::new("/home/u/.config/youtube-music-desktop-app"));
        assert_eq!(
            paths.v1_config_file(),
            Path::new("/home/u/.config/youtube-music-desktop-app/config.json")
        );
        assert_eq!(
            paths.v1_custom_css_file(),
            Path::new("/home/u/.config/youtube-music-desktop-app/custom/css/page.css")
        );
    }

    #[test]
    #[allow(unsafe_code)] // documented in `testing::env_lock`
    fn explicit_override_wins_over_the_environment() {
        // SAFETY: tests in this crate that touch the environment are serialised by
        // `crate::testing::env_lock`.
        let _guard = crate::testing::env_lock();
        // SAFETY: no other thread reads this variable concurrently.
        unsafe { std::env::set_var(USER_DATA_ENV, "/tmp/from-env") };
        let discovered = StorePaths::discover(Some(Path::new("/tmp/explicit"))).unwrap();
        assert_eq!(discovered.user_data(), Path::new("/tmp/explicit"));
        let from_env = StorePaths::discover(None).unwrap();
        assert_eq!(from_env.user_data(), Path::new("/tmp/from-env"));
        // SAFETY: as above.
        unsafe { std::env::remove_var(USER_DATA_ENV) };
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[allow(unsafe_code)] // documented in `testing::env_lock`
    fn linux_default_follows_xdg_config_home() {
        let _guard = crate::testing::env_lock();
        // SAFETY: no other thread reads this variable concurrently.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "/tmp/xdg") };
        let paths = StorePaths::discover(None).unwrap();
        assert_eq!(paths.user_data(), Path::new("/tmp/xdg/vyro"));
        // SAFETY: as above.
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }
}
