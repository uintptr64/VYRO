"""Product names the E2E scripts expect; change them here after a rename."""
from __future__ import annotations

# Binary built by `cargo build -p ytm-app` and run by the drivers.
APP_BINARY = "vyro"
# Prefix of `--version` output (the product's command name).
APP_VERSION_NAME = "vyro"
# Window titles (main window and the mini player).
WINDOW_TITLE = "VYRO"
MINIPLAYER_TITLE = "Miniplayer"
SETTINGS_TITLE = "Settings"
# Per-user config/cache folder and the v1 legacy settings folder.
CONFIG_DIR = "vyro"
CACHE_DIR = "vyro"
LEGACY_V1_DIR = "youtube-music-desktop-app"
# MPRIS service and Identity string.
MPRIS_BUS = "org.mpris.MediaPlayer2.vyro"
MPRIS_IDENTITY = "VYRO"
