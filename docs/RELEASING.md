# Publishing VYRO updates (public GitHub Releases)

VYRO's built-in update source is the **public** GitHub repository
`uintptr64/VYRO`. Packaged Windows builds check its Releases API on startup
(after the first frame, in the background) and from **Settings > About**, then
automatically download, verify, stage, install and restart when a newer release
is available.

## What the owner must set up

**Nothing for updating.** The app uses the public repository without a token,
without an `Authorization` header and without any Settings field. There is no
GitHub token to create, paste or store; a legacy stored token is ignored and
removed from the secret store on open. The only requirement is that
`uintptr64/VYRO` stays public and releases are published there normally.

Optional: an Ed25519 signing key (below). Publishing still uses the `gh` CLI's
own logged-in account or token; that auth is only for the release script.

## Publishing a release

Build the Windows artifacts first (see `docs/BUILDING.md`), then run the release
helper. It writes `SHA256SUMS` and, when `--key` is supplied, the signed
`update-manifest.json`, and calls `gh release create` for the tag `vX.Y.Z` in
`uintptr64/VYRO`:

```bash
# gh must be logged in with permission to publish releases in uintptr64/VYRO.
scripts/github-release.py \
  --artifacts dist \
  --version 0.8.4 \
  --notes "VYRO 0.8.4" \
  --key update-key.pem
```

`--dry-run` writes the generated files and prints the `gh` command without
uploading. The release must be a normal published release (not a draft and not a
prerelease); VYRO skips drafts/prereleases and compares the tag as a semantic
version (`vX.Y.Z`) against the running version. The tag **must** be `v<version>`
(e.g. `v0.8.4`) matching the `Cargo.toml` workspace version.

The helper uploads:

* `VYRO-<version>-windows-x64-setup.exe` (manual installer)
* `VYRO-<version>-windows-x64-portable.zip` (the in-app update archive)
* `SHA256SUMS` (SHA-256 of both Windows files)
* `update-manifest.json` (only with `--key`)

## Signing key (recommended, not required)

Without a key VYRO verifies the portable ZIP's SHA-256 from GitHub's asset
`digest` (`sha256:...`) or the release's `SHA256SUMS` asset, plus its size.
GitHub's own release metadata is the trust anchor in that mode.

For a stronger, offline-verifiable anchor, configure an Ed25519 public key:
generate a key pair once (e.g. `openssl genpkey -algorithm ED25519 -out
update-key.pem`; keep the private key off the repo), pass `--key update-key.pem`
to the release script, and set the 64-hex-character public key where the app
runs:

```bash
YTMD_UPDATE_PUBLIC_KEY=<64 hex characters>
```

When a public key is configured the app **requires** the signed
`update-manifest.json` asset in the release and verifies its Ed25519 signature
over `vyro-update-v1`, product, version, SHA-256 and URL. A missing, wrong-key
or tampered manifest is rejected; the app does not fall back to an unsigned
asset in that mode. The release manifest's `url` points at the portable ZIP's
GitHub download URL, while the app downloads the asset through the public API
endpoint without authentication.

The existing custom signed-feed path (`YTMD_UPDATE_FEED_URL` +
`YTMD_UPDATE_PUBLIC_KEY` with `scripts/publish-local.py`) still works and is
covered by the tests. A signed feed takes precedence over the built-in GitHub
source.

## How the in-app update works

1. On startup after the first frame (and from **Settings > About > Check for
   updates**), the app polls
   `https://api.github.com/repos/uintptr64/VYRO/releases?per_page=30` without
   authentication, filters out drafts/prereleases, and picks the highest
   semantic version.
2. If it is newer than the running `PRODUCT_VERSION`, the app builds a manifest
   from the release asset, verifies the Ed25519 manifest or the SHA-256/size,
   downloads the portable ZIP through the public GitHub asset endpoint, and
   extracts it through the existing safe ZIP staging code.
3. The download runs on a worker thread and shows nothing. An interrupted download
   continues from where it stopped (`download-<version>.part`). Settings > About shows
   the progress; nothing is installed while the app is in use.
4. The update is applied when the app is next closed (and it is not started again), or
   at once with **Restart now**. On Windows a helper copy of `vyro.exe`
   (`--ytm-apply-update <staging> <install> [--restart]`) waits for the app to exit,
   replaces the files and writes each step to the normal log. Elsewhere the files are
   replaced in place.
5. Before anything is replaced, `attempt.json` records the version. Old files are backed
   up and listed in `apply-journal.json`; any failure puts them back, and a new version
   that exits with an error at its first start is rolled back. The new version confirms
   success when it starts. If the old version starts again instead, that version is
   never applied automatically again: About offers **Try again** and **Download from
   GitHub**. A newer release is tried normally.

## The portable ZIP must stay flat

`vyro.exe` and the other files sit at the **root** of the ZIP. The updaters in 0.8.1 and
0.8.2 copy the archive as it is over the install folder; with a wrapping `VYRO/` folder
(every release up to 0.8.2) they installed into `<folder>\VYRO`, restarted the old
version and did it again. Those installs still exist, so never bring the folder back.
`scripts/tests/windows_package_test.py` checks it.

`YTMD_DISABLE_UPDATES=1` still disables the updater, updates remain Windows-only,
and unpackaged builds report `updates not configured`. Settings > About no
longer has a GitHub token field or token error messages.

## What has and has not been verified

Verified on Linux with local fake GitHub and signed-feed servers: unauthenticated
default requests (no `Authorization` header even when legacy token environment
variables are set), draft/prerelease skipping, semver selection, asset selection,
redirects without auth headers, SHA-256/digest and Ed25519 manifest rejection,
download and resume, apply on quit and on Restart now, a failure or power cut
at every apply step, no retry loop, failed download/install keeping the app running, legacy token secret retirement,
staging/install, startup check state and Settings UI without token controls.
**Not verified against the real public GitHub API or on a real Windows PC**
(including the post-exit helper and NSIS setup path).
