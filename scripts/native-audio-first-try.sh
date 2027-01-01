#!/usr/bin/env bash
# Signed-out first try of the native audio engine (probe).
#
# Plays ONE track, prints a JSON result (never URLs or cookies), then stops and
# asks before trying the next track. Stops for good at any bot check or account
# warning by writing the STOP marker in the app data folder.
#
# The signed-in first try runs inside the app (Settings -> Playback -> Test this
# engine); the probe never accepts credentials.
set -euo pipefail
PROBE="${YTM_NATIVE_PROBE:-target/release/ytm-native-audio-probe}"
exec "$PROBE" first-try "$@"
