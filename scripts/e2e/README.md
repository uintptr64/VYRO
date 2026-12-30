# End-to-end run (`real_app.py`)

Drives the real VYRO debug app against local fakes: browsing API, player
endpoint and audio stream (generated with ffmpeg), Discord, tray and
notifications.
It needs no network beyond loopback and never contacts YouTube.

```bash
scripts/e2e/run_farm.sh                        # all steps
scripts/e2e/run_farm.sh e2e-launch,e2e-play
```

Needs `Xvfb`, `dbus-daemon`, `gdbus`, `ffmpeg` and `xtool`. Each step has a time
limit (`--step-timeout`, 150 s) and so does the whole run (`--timeout`, 840 s).
Dialogs are drawn inside the main window; the driver sees one by the dimmed
backdrop and clicks its buttons by position, so a moved button fails the step.

Results are written to `--out-dir` (`result.json`), screenshots to `--shots-dir`.
It exits 0 only when every step passes. Signing in itself is Windows only, so the
signed-in steps start from a seeded stored session.

## Signed-in Premium proof (`premium_app.py`)

```bash
scripts/e2e/run_premium.sh                      # all six steps, about 6 minutes
scripts/e2e/run_premium.sh premium-long,premium-seek
```

Needs `bwrap` as well: the run has loopback and no network. The fake refuses the
signed-out route's media past the first MiB and serves the signed-in Premium
formats whole; every step fails on a single signed-out player or media request.
