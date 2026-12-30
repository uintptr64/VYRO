# Decisions

Every decision below was forced by the spec: either the original had a bug, a dead setting,
an `[UNCLEAR]`, or a behaviour that cannot survive a change of platform. Each entry says what
the original did, what this rewrite does instead, and why.

The rule for bugs: **do not copy them**. The rule for dead settings: **keep the key** (a user's
file must still load and round-trip), but do not give it behaviour it never had. The rule for
`[UNCLEAR]`: make the safe choice and write it down here.

---

## D-001 — Every write is atomic, fsynced, and preceded by a one-time backup

**Original.** `conf` wrote a temporary file and renamed it. Crash-safety was incidental: no
`fsync`, and no backup of the file before the app upgraded it.

**Rewrite.** `ytm-store::atomic::write_atomic` writes `<file>.vyro-tmp` in the destination
directory, `fsync`s it, renames it over the target and `fsync`s the directory. Before the first
write to an existing `config.json`, the file is copied to `config.json.pre-rewrite.bak` (once;
never overwritten). A leftover temp file from a killed process is removed at startup.

**Why.** A half-written settings file is unrecoverable for the user; a backup is the only way
to answer "the new version ate my settings". Cost: one extra copy per upgrade.

Tests: `store_integration.rs::an_interrupted_write_leaves_the_old_content_and_recovers`,
`a_write_that_cannot_rename_keeps_the_previous_file`,
`a_pre_rewrite_backup_is_taken_once_and_never_overwritten`,
`atomic.rs::tests::a_failed_write_leaves_the_previous_content_and_no_temp_file`.

## D-002 — A corrupt `config.json` is preserved, not fatal

**Original.** `conf` threw on unparseable JSON and the app did not start (the error surfaced
through the crash handler).

**Rewrite.** The unreadable file is copied to `config.json.corrupt-<n>` (first free index), the
app continues on schema defaults, and `LoadOutcome::Corrupt` / `StoreEvent::Corrupt` are reported
so the UI can say what happened. The original file is left where it is — it is never silently
replaced.

**Why.** Starting with defaults is recoverable; not starting is not. Leaving the original in
place means the user (or a support engineer) still has the bytes.

Tests: `store_integration.rs::a_corrupt_file_is_backed_up_and_defaults_are_used`,
`an_empty_file_is_treated_as_corrupt_not_as_defaults`,
`a_non_object_document_is_treated_as_corrupt`.

## D-003 — A failed migration leaves the file untouched

**Original.** `conf` ran migrations in place; a throwing migration could leave a partially
transformed file.

**Rewrite.** `migrations::migrate` works on a clone and only replaces the document when every
pending step succeeded. The version marker (`__internal__.migrations.version`) is advanced only
after the step that it names has been applied.

**Why.** Half-migrated settings are worse than unmigrated ones: the next run cannot tell what
happened.

## D-004 — Migrations are keyed by the `conf` version marker, and only run forward

**Original.** `conf` keyed migrations by semver `>=` against `__internal__.migrations.version`;
a missing marker meant "run everything".

**Rewrite.** Same key, same comparison, same "missing means run everything". Versions compare
numerically (`2.0.10 > 2.0.7`), which a string comparison would get wrong.

**Why.** The marker lives in `conf`'s namespace, so preserving it is what makes a downgrade to
the Electron app still work. `metadata.version` (the app's own schema field, always `1`) is
deliberately never touched, matching F063.

## D-005 — Secrets: OS keyring, else an opt-in cleartext file, else unavailable

**Original.** Two values (`integrations.companionServerAuthTokens`, `lastfm.sessionKey`) were
stored in `config.json` as hex of Electron `safeStorage` ciphertext. On Linux without a keyring
`safeStorage` was unavailable, the values could not be written, and the companion server and
Last.fm showed "DISABLED".

**Rewrite.** Secrets go to the OS keyring (`keyring` crate; Keychain / Credential Manager /
libsecret or KWallet). If no keyring answers:

* with `YTMD_ALLOW_FILE_SECRETS=1`, they go to `<userData>/secrets.json`, mode `0600` on Unix or
  a protected owner-only Windows DACL (explicit current-user SID), with a warning inside the
  file;
* otherwise secret storage reports **unavailable** and the dependent features refuse to enable,
  exactly as before.

Existing Electron ciphertext cannot be decrypted outside Electron. Values that look like
ciphertext (≥ 64 hex characters) are therefore **quarantined**: a copy of the settings file is
written to `config.json.safe-storage-backup`, the setting is cleared, and the integration asks
the user to re-authenticate. Nothing is lost for a downgrade.

**Why.** Silently writing recoverable secrets next to the settings would be worse than the
original's refusal — at least the original told the user. Making the file fallback opt-in keeps
that honesty while still allowing a headless Linux user to use the app.

On Windows the keyring probe performs a real write/read/delete of a uniquely named Credential
Manager entry before reporting the keyring available; a failed probe does not fall back to
plaintext unless the opt-in above is set.

Tests: `secrets.rs::tests::file_fallback_requires_the_opt_in`,
`secret_file_sddl_is_explicit_owner_only`,
`file_fallback_round_trips_with_owner_only_permissions`,
`legacy_blobs_are_quarantined_once`,
`electron_ciphertext_is_recognised`.

## D-006 — Volume step clamps the *result*, not the old value

**Original bug** (spec §11.4, F186). `volumeUp`: `if (v > 100) v = 100; else v += 10;` — the test
uses the volume *before* the increment, so pressing volume-up at 100 produced **110**, and
volume-down at 0 produced **-10**.

**Rewrite.** `Command::step_volume(current, up)` saturates the result: `+10` capped at 100,
`-10` floored at 0.

**Why.** The original's values are out of the volume range the same app validates elsewhere
(`setVolume` rejects > 100). Reproducing it would mean two contradictory rules for the same
quantity. The API surface is unchanged.

Test: `ytm-core/src/command.rs::tests::volume_steps_saturate_instead_of_overflowing`.

## D-007 — `general.startMinimized` is kept but inert

**Original.** The key existed, the settings UI block that edited it was commented out, the v1
import wrote it, and **no code read it** (F069).

**Rewrite.** The key stays in the schema with its default and is still written by the v1
import, so an existing file round-trips. Nothing reads it, and the new UI must not show it
unless someone deliberately implements "start minimised" (which would be a new feature, not
parity).

**Why.** Dropping the key would be a visible change to the file; giving it behaviour would be
a new feature smuggled in as a fix. Neither is acceptable without a decision, and this is it.

## D-008 — Dead IPC channels are not implemented

**Original.** `configStore:reset`, `app:restartApplicationForUpdate`, `app:checkForUpdates`,
`ytmView:switchFocus`, `ytmView:recreate`, `autoUpdater:*` (settings direction) and
`companionWindow:minimize|maximize|restore|stateChanged` were sent by a renderer and had **no
main-process handler** (F121, F128, F129, F141, F142, F132, F151).

**Rewrite.** The underlying actions are exposed as real functions in the crates that own them
(e.g. `SettingsStore` reset semantics are a normal write of defaults; the updater exposes
`check` and the restart path). No channel that silently does nothing is carried over.

**Why.** A renderer that can call something the main process ignores is a bug that looks like a
feature. If the new main screen needs "reset settings", the app will call the store; nobody needs
the dead name.

## D-009 — The `isMainWindow`-as-function quirk is not reproduced

**Original.** `preload` exposed `isMainWindow` as a **function** while the title bar read it as a
**boolean**; a function is truthy, so it always behaved like the main window (spec §9.8).

**Rewrite.** Window role is a property of the window, not of an argv flag read through a
truthiness accident. The title bar gets the correct answer for the window it is in.

**Why.** It happened to be harmless because the title bar is only used for the main window, but
any second use would have been wrong in a way that is hard to see.

## D-010 — State writes: debounce and the crash-panic stay, the clobber does not

**Original.** `StateManager` merged state, debounced writes by 30 s, forced a write every 512
updates, and after a crash `panic()` permanently blocked every further state write (spec §8,
F115–F117).

**Rewrite decision.** The 30 s debounce and the 512-update threshold are kept (they are
observable in how often the file is touched). The "never write again after a crash" rule becomes
an explicit store-level flag the app sets after a crash, rather than an un-nameable latch: a
crash-recovery path must be able to *read* the last good state and must not silently overwrite
it.

**Why.** The original's intent (do not clobber good state with post-crash garbage) is right; its
implementation made the store permanently mute, which is indistinguishable from a bug when the
crash was unrelated.

## D-011 — The `panic = "abort"` release profile is rejected

**Original reference projects** used `panic = "abort"` for size (references.md §2.3).

**Rewrite.** The release profile uses `opt-level = "s"`, `lto = "thin"`, `codegen-units = 1`,
`strip = "symbols"`, but **`panic = "unwind"`**. Two contracts catch panics instead of dying:
`EventBus::publish` isolates a panicking subscriber, and the app catches panics around
`Integration::enable` so one broken integration produces the "Integration Error" dialog (F023)
instead of killing the process.

**Why.** With `abort`, either of those becomes "the app exits when Discord's code panics". The
unwinding tables cost a few hundred KiB; a music player that disappears is worth more than that.

## D-012 — The changelog trigger sets `metadata.appVersion` to the *previous* version

**Original.** The `>=2.1.0` migration set `metadata.appVersion = "2.0.10"` **if absent**, and the
changelog window is created when `metadata.appVersion !== app.getVersion()` (F017, F110).

**Rewrite.** Reproduced exactly: the migration sets `"2.0.10"` when the key is missing, so an
upgraded user sees the changelog once. A freshly installed rewrite writes its own version, so it
does not show a changelog for a release it never ran.

**Why.** This is compatibility behaviour, not a bug: it makes "what changed since my last
version" work for the upgrade path. It stays deliberate and documented so nobody "fixes" it.

## D-013 — Media keys and volume keys stay unbindable from the settings UI

**Original.** The keybind recorder refused `MediaPlayPause`, `MediaTrackNext/Previous`,
`AudioVolume*` and friends as final keys, even though `globalShortcut` would have accepted them
(F-KEYS, spec §22).

**Rewrite decision.** The restriction is kept for now, because removing it changes what users can
do and the accelerator grammar is shared with existing stored strings. `key_is_bindable` names
the list in one place so a future decision can lift it without hunting.

**Why.** This is a product decision, not a technical one; keeping it is the conservative choice
for a rewrite that must be behaviour-compatible first.

## D-014 — `configStore:reset` becomes an explicit operation, not a channel

See D-008. Recorded separately because the settings UI *did* draw a reset control that did
nothing; the new UI must either implement reset against `SettingsStore` or not show it.

## D-015 — Unknown keys in `config.json` are preserved; unknown keys cannot be *written*

**Original.** `conf` merged an in-memory schema over the file, so keys it did not know about
survived by accident.

**Rewrite.** `Document` keeps unknown keys and `__internal__` intact across every write, and
rejects `set()` for any key not in the schema.

**Why.** Preserving unknown keys keeps a downgrade working (and protects `conf`'s own
bookkeeping). Rejecting writes stops a UI typo from inventing a setting that nothing reads.

Test: `document.rs::tests::unknown_keys_are_preserved_but_cannot_be_created`.

## D-016 — "Import an existing Electron config" is read-only by construction

**Original.** The v1 import read `../youtube-music-desktop-app/config.json`, copied the CSS file,
and never wrote the v1 file. The migration was triggered by a `.first-run` marker in the v2
directory.

**Rewrite.** `LegacyImport` opens the v1 file read-only, copies the CSS, and writes only into the
v2 directory. The `.first-run` marker is created by `claim_first_run`, so the question is asked
once. Tests assert the v1 file's bytes and mtime are unchanged.

**Why.** A user who downgrades must find their v1 app exactly as they left it.

Tests: `legacy.rs::tests::a_v1_file_is_never_modified`,
`the_first_run_marker_is_created_once`.

## D-017 — `youtube.com/premium` redirect handling and the navigation allow-list are data, not logic

Not needed by this task, but recorded because the pending implementation must not invent it:
the original's ~190-entry Google account-domain list and its four allowed YouTube paths
(`/signin`, `/premium`, `/musicpremium`, `/signin_prompt`) are compatibility data (F220–F224).
They belong in `ytm-os` as a table with the original's strings, not as a hand-rolled URL parser.

## Platform truth for D-018 to D-028

Every decision below separates **tested at runtime** from **compile-checked only**. Only Linux
has been run: the Linux backends are exercised against a private D-Bus session
(`crates/ytm-os/tests/linux_*.rs`). The Windows and macOS backends are written against the
documented APIs and compile for their targets, but no Windows or macOS machine was available to
this workstream, so their runtime behaviour is unverified. D-018 states this; `docs/PARITY.md`
marks the affected rows accordingly rather than claiming parity nobody observed.

## D-018 — Windows and macOS backends are written and compile-checked, not run

**Original.** Electron used `xosms` for SMTC/MPRIS, Electron's `Tray`, `Notification`,
`globalShortcut`, `setLoginItemSettings`, `requestSingleInstanceLock` and
`setAsDefaultProtocolClient` — all cross-platform, all exercised only on the maintainers'
machines.

**Rewrite.** The Linux backends are complete and tested against a private D-Bus session
(`crates/ytm-os/tests/linux_*.rs`). The Windows (Win32/WinRT/WinHTTP/registry/named
pipe/mutex) and macOS (AppKit/MediaPlayer/UserNotifications/LaunchAgent) backends are
written against the documented APIs and compile cleanly for
`x86_64-pc-windows-gnu`, `x86_64-pc-windows-msvc` and `aarch64-apple-darwin`, but have
**not been executed**. Their pure logic (button models, metadata dictionaries, XML/plist
escaping, key-code tables, wire formats) is unit-tested on Linux.

**Why.** The build box is Linux; no Windows or macOS machine is available to this
workstream. Saying so plainly is better than claiming parity that has not been observed.

## D-019 — Wayland says "cannot register" instead of pretending

**Original.** `globalShortcut.register` returns `false` when the desktop refuses a key.

**Rewrite.** On Linux the session is detected (`XDG_SESSION_TYPE`, then `WAYLAND_DISPLAY`
then `DISPLAY`). On X11 the key is grabbed with `XGrabKey` and a conflicting grab is
reported as `ShortcutFailure::Taken`. On Wayland (and an undetectable session) every bound
shortcut is reported as `ShortcutFailure::Unsupported` with a sentence the settings UI can
show, and nothing is queued. The `org.freedesktop.portal.GlobalShortcuts` portal is not used
yet: it needs interactive user confirmation the front end does not have a flow for. macOS
reports `Unsupported` for the same reason (a global key needs Accessibility permission).

## D-020 — macOS Now Playing runs although the settings UI still hides the media service

**Original.** The enhanced-media integration was Windows/Linux only; macOS showed "This
integration is not available on your platform" (§19).

**Rewrite.** `Platform::supports_enhanced_media` still returns `false` for macOS so the
settings UI matches the original, but the macOS Now Playing backend is implemented and
installed by `OsLayer`, so the media keys work. Nothing in the UI should offer the toggle
on macOS until that decision is revisited.

## D-021 — MPRIS volume is always 0.0..=1.0; no ×100 quirk

**Original.** `xosms` used a 0–1 volume on Linux, so the original multiplied by 100 on the
way out and divided on the way in (§19).

**Rewrite.** `MediaSnapshot::volume_ratio` is `0.0..=1.0` on every platform and the Linux
backend sends it straight to MPRIS and converts a reported 0–1 volume back to 0–100 for
`Command::SetVolume`. The ×100 existed only because of `xosms`' own unit.

## D-022 — The 5 s notification lifetime is a hint, not a timer

**Original.** `setTimeout(() => notification.close(), 5000)`.

**Rewrite.** `expire_timeout = 5000` is passed in the `org.freedesktop.Notifications`
`Notify` call (and `timeout_ms` is carried in `Notification` for the other platforms). No
timer is spawned to send a redundant `CloseNotification`: notification daemons honour the
timeout, and a timer in the OS layer would be another thread the front end did not ask for.

## D-023 — Deep-link ids are validated, and only the last `ytmd://` argument is used

**Original.** `url.split("://")[1]` and whatever `paths[1]`/`paths[2]` contained went
straight into `navigate`. The second-instance handler took the last argv element "whatever it
is" (§4.5).

**Rewrite.** `DeepLink::parse` accepts only `[A-Za-z0-9_.+-]` in the video and playlist ids
(which is what YouTube ids are) and refuses `.`/`..` and everything containing a percent
escape, a slash, a space, a control character or a shell metacharacter, with
`DeepLinkError::InvalidArgument`. `OsLayer::handle_command_line` picks the last argument
that starts with `ytmd://` rather than the last argument full stop, so a stray path cannot
become a navigation.

## D-024 — macOS notifications refuse with a reason outside an `.app` bundle

**Original.** Electron's `Notification` went through `NSUserNotificationCenter`.

**Rewrite.** `UNUserNotificationCenter` is used; the user-notification framework only
delivers to a signed `.app` bundle, so a plain binary (dev build, tests) gets
`CoreError::Unavailable("macOS notifications (the app must run from a signed .app bundle)")`
instead of a silently dropped toast. `silent: true` is the absence of a sound; `urgency` has
no macOS equivalent and is ignored.

## D-025 — One HTTPS client per platform for the notification artwork

**Original.** `https.get(url)` in Node, base64 to a data URL.

**Rewrite.** `ureq` (rustls) on Linux, WinHTTP on Windows and `/usr/bin/curl` on macOS.
The reason is cross-compilation: `rustls`' C crypto backends need a C toolchain for the
target, which would make `cargo check` for Windows/macOS on a Linux box impossible. All
three paths enforce the same limits: `https` only (the original's rule), a 4 s timeout, 2
redirects and a 512 KiB ceiling, before base64-encoding the bytes.

## D-026 — `ytm-app` must pass the window handle on Windows

**Original.** Electron handed `BrowserWindow.getNativeWindowHandle()` to `xosms` and to
`setThumbarButtons`.

**Rewrite.** `OsLayerConfig::window: Option<NativeWindow>` carries an `HWND` for the two
window-bound Windows services (SMTC, taskbar buttons/progress). Without it those two report
`CoreError::Unavailable("the main window handle (OsLayerConfig::window)")`; the shortcut,
login-item, single-instance, notification and MPRIS-equivalent services do not need it. On
macOS AppKit calls must come from the main thread — `OsLayer::enable` there is expected to
be called from the front end's main thread and returns `Unavailable` otherwise.

## D-027 — Single-instance hand-off is JSON over a socket/pipe, not a second argv

**Original.** Electron forwarded the whole argv to the running instance's
`second-instance` event.

**Rewrite.** The second launch sends `{"args": [...]}` as one newline-terminated JSON
document to the primary's socket (`$XDG_RUNTIME_DIR/youtube-music-desktop-app.sock`,
mode 0600) or named pipe (`\\.\pipe\youtube-music-desktop-app`, mutex
`Local\youtube-music-desktop-app`), capped at 64 KiB, and only exits once the write
succeeded. The primary turns the message into `OsRequest::SecondInstance(Launch)` followed
by the parsed deep link (or a rejection). Electron's "exit 0 before the message is
delivered" race (which occasionally lost a deep link on a slow machine) is gone.

## D-028 — Protocol registration is idempotent, reversible, and Linux writes a desktop file

**Original.** `setAsDefaultProtocolClient` was called only when
`isDefaultProtocolClient("ytmd")` was false, dev builds included, and there was no way to
undo it: uninstalling the app left a broken handler behind.

**Rewrite.** `ProtocolHandler` has `state`, `register` and `unregister`. Linux writes
`~/.local/share/applications/youtube-music-desktop-app.desktop` (with
`MimeType=x-scheme-handler/ytmd;` and `Exec="<exe>" %u`) and then runs `xdg-mime default`,
because the file alone is not a default association on most desktops; missing `xdg-mime` is
reported, not ignored. Windows writes the per-user `HKCU\Software\Classes\ytmd` key that
Electron also uses, and `unregister` deletes it. macOS reads the scheme from the bundle's
`Info.plist`, which a bare binary cannot edit, so it reports `Unavailable` with that reason.

**Why.** A protocol handler is a persistence mechanism the user did not necessarily ask
for; being able to inspect and remove it from the app is the minimum.

## D-029 — One HTTPS stack: `ureq` over `rustls` with an explicit `ring` provider

**Original.** Electron shipped its own HTTPS stack (Chromium's), so Node's `https`/`fetch` was
always available and there was no build-time choice to make.

**Rewrite.** The workspace pins `ureq` once with `default-features = false, features =
["rustls-no-provider", "rustls-webpki-roots"]`, and every agent installs the crypto provider
by hand through `TlsConfig::unversioned_rustls_crypto_provider(Arc::new(
rustls::crypto::ring::default_provider()))`.

Two things fall out of that and are deliberate:

* **`ring`, not aws-lc-rs.** ureq's default `rustls` feature selects aws-lc-rs, whose build
  needs cmake and nasm on Windows. `ring` needs a C compiler only, which is what the installer
  build machines and the cross-`cargo check` used here already have.
* **No default provider at all.** With `rustls-no-provider`, ureq resolves the provider as
  "agent's `TlsConfig`, else the process-wide default, else aws-lc-rs *if that feature is on*,
  else `panic!`". Three call sites built agents without either of the first two (`ytm-os`'s
  Linux artwork fetch, and originally the lyrics and updater clients), so any real `https`
  request panicked with `No CryptoProvider for Rustls`. All three now name the provider;
  the lyrics and updater HTTP tests are the regression coverage (they fail with that exact
  panic if the provider is removed).

**Why.** Consolidating was right — three different `ureq` feature sets in one workspace is how
the app ends up with two TLS stacks and two certificate stores. The cost is that the provider
must be set explicitly everywhere, which is why it is written down here rather than left to be
rediscovered by whoever adds the fifth `https` call.

## D-030 — `ytm-companion`: one worker, bounded queues, and the deviations the typed contract forces

**Original.** The companion server's API handlers shared a Node event loop and fired
`playerStore` calls without awaiting them.

**Rewrite.** The wire format, routes, status codes, error bodies and Socket.IO namespace are
unchanged (F257–F275). Three things differ, all recorded here rather than in the crate so the
app author sees them in one place:

* **The state JSON is typed.** `video.album` is the album's text (not the object),
  `albumId` falls back to the album object's id, `queue.items[].duration` is the formatted
  length text (`"3:45"`, `"1:00:00"`, `"0:00"`) because the original carried YTM's raw
  `lengthText` and `ytm_core` normalises to whole seconds, and `videoProgress` uses JavaScript
  number formatting so `0.0` serialises as `0`. The original's queue arrays could contain
  `null` entries when a renderer failed to parse; `ytm_core::Queue` has no null item, so every
  entry is an object.
* **Authorization codes draw each digit from `0`–`9`.** The original used
  `crypto.randomInt(0, 9)`, whose upper bound is exclusive, so it only ever produced `0`–`8`;
  the spec describes the codes as `0000`–`9999`. This is D-006's principle (do not reproduce an
  off-by-one) applied to a code generator.
* **Rate limits are per token and per route** with the original's limits, and requests are
  served by one bounded worker rather than unbounded per-event dispatch.

**Why.** A companion server is remote input arriving on an always-on socket; an unbounded queue
there is a memory leak with extra steps. The typed state JSON is a consequence of the
`ytm-core` contract, not a preference.

Tests: `crates/ytm-companion/tests/{http_api,ipc_socket,realtime_socket,lifecycle,state_json}.rs`,
and the golden documents `tests/golden/state-{empty,full}.json`.

## D-031 — `ytm-discord`: frames are bounded and framed, presence is forgotten on disable

**Original.** The Discord IPC client assumed one `data` event was one frame and trusted the
length field.

**Rewrite.** A frame's declared length is bounded at 1 MiB, incoming bytes are reassembled as a
stream, a write to a closed socket reconnects through the retry policy instead of silently
dropping frames, clearing the presence cancels a pending debounced push *and* forgets the old
track (so it cannot be resurrected a second later), disabling forgets the cached track so
re-enabling republishes it, and presence strings are truncated by Unicode scalar values rather
than UTF-16 code units so a surrogate pair cannot be split.

**Why.** Discord's socket is remote input from another process and the length field is
attacker-adjacent: a 4 GiB length in a length-prefixed protocol is an allocation request. The
rest are observable bugs the original had around enable/disable.

Tests: `crates/ytm-discord/tests/discord_ipc.rs`.

## D-033 — `ytm-lyrics` sends no cookies; the endpoint is asked anonymously

**Original.** The fetch ran from the YTM page's own origin, so it carried the user's
`music.youtube.com` cookies — an "anonymous" call made from a logged-in session.

**Rewrite.** No cookies are sent at all. The request body and headers are otherwise the
original's, and the endpoint is the one the Android Music client uses, which does not want a
session.

**Why.** A native client has no page session to borrow, and sending a user's Google cookies from
a background HTTP client is a credential-leak risk that buys nothing: public lyrics work
without it. The behaviour difference is invisible unless a track's lyrics are account-only.

Tests: `crates/ytm-lyrics/tests/lyrics_fetch.rs` (local fake server, per-generation cancellation).

## D-034 — `ytm-update` verifies and stages; it never installs from Electron's feed

**Original.** Electron's `autoUpdater` checked
`https://update.electronjs.org/<owner>/<repo>/<platform>-<arch>/<version>` and handed the
result to Squirrel, which installed it.

**Rewrite.** The user-visible contract is kept: the same five states, the same
`isDisabled()` rules in the same order (no feed, unpackaged, `YTMD_DISABLE_UPDATES`, non-Windows
— F333), the same mirror flags (F335), and the same URL shapes (F334) *including* the F338
changelog quirk. What changed is where the bytes come from and what is checked before they are
used:

* **The feed is configuration and is unset by default**, so an unconfigured build reports
  `updates not configured`. It must never install from Electron's feed: that feed publishes
  Electron/Squirrel builds of the app being replaced, so installing from it would overwrite this
  binary with the original.
* **Redirects are refused for the manifest, archive and changelog.** The local publisher
  writes asset URLs directly under the configured base URL (`{base}/{asset}`), and no
  GitHub-release asset hosting is documented or wired (F402 is local-only). Serve the
  published directory at that base URL without HTTP redirects; a future GitHub-release
  host would need an explicit HTTPS host allowlist rather than unrestricted redirects.
  Signature, SHA-256 and size checks remain mandatory for every accepted archive.
* **An update is accepted only when** it is for this product, signed with the configured
  Ed25519 key, newer than the running version, and its archive matches the signed SHA-256 and
  size.
* **It stages rather than installs**: extraction rejects path traversal, symlinks and bombs, and
  writes into a staging directory with a `pending.json` marker that the restart path reads.
* **The startup gate and file swap live in the crate (F012, F337)**: `startup_gate()` returns
  `Continue` without any network request when updates are disabled (the default, with no
  owner-provided feed/key), and `QuitAndInstall(staged)` only when an enabled check reached
  `Downloaded`. `install_staged_update()`/`quit_and_install()` re-verifies the marker, copies the
  staged files into the owner-configured `UpdateConfig::install_root` (atomic rename per file),
  clears `pending.json` and returns to `Idle`. Without a feed/key/install root it does nothing.
  The app still has to call the gate before the main window and relaunch after installing (on
  Windows from a helper/after exit, since a running exe cannot be replaced).

**Why.** Squirrel did signature and integrity checking that a from-scratch updater has to
reimplement; skipping it would turn a self-updater into a remote code execution path. The feed
change is not optional at all.

Tests: `crates/ytm-update/tests/update_flow.rs` (including `f012_startup_gate_does_nothing_without_a_feed_and_stages_when_configured`,
`f337_quit_and_install_replaces_files_and_clears_the_staging_marker`),
`crates/ytm-update/src/archive.rs::tests`.

## D-035 — `ytm-state` has no timer thread and a clearable crash latch

**Original.** `StateManager` owned a 30 s debounce timer, forced a write every 512 updates, and
after a crash `panic()` permanently blocked every further write. Saved window bounds were
passed to the window unchecked.

**Rewrite.** The debounce deadline and the 512-update threshold are kept, but the store exposes
`flush_if_due()` and the app calls it from whatever loop it already runs — no timer thread, so
`config.json` keeps exactly one writer (which is what D-001's atomic write wants). The crash
latch is `block_writes`/`clear_blocked` rather than an un-nameable `panic()` (D-010), so a
recovery path can read the last good state and then write again. Updates are idempotent: saving
bounds the window already has changes nothing and does not restart the debounce. Bounds that
land on no monitor are corrected instead of being passed through.

**Why.** The original's timer was a detached thread mutating the same document the config store
writes; the bounds correction is the one behaviour it was missing and is strictly better than
restoring a window off-screen.

Tests: `crates/ytm-state/tests/state_persistence.rs`, `src/bounds.rs::tests`.

## D-036 — `ytm-log`: UTC timestamps, redaction that actually runs, size-based rotation

**Original.** `electron-log` with one file transport; the redaction hook only ran for the file
transport and only for boxed strings, which never matched, so it redacted nothing (F340 is
marked `[UNCLEAR]` for that reason).

**Rewrite.** The console and file formats are the original's character for character (F339),
including `Electron event <source>#<name> observed`. Three things differ:

* **Timestamps are UTC.** A correct local-time conversion needs a timezone database; the format
  is otherwise identical, and the UI converts if it ever displays log times.
* **Redaction runs on every sink** and covers URL paths, `Cookie`/`Authorization` headers,
  `Bearer` tokens, credential-shaped `name=value` pairs and JWT-shaped strings, plus dropping
  lines containing `Third-party cookie will be blocked.` It adds the credential shapes because
  the companion server writes bearer tokens into the same process.
* **Rotation is size-based and inline** (`main.<n>.log`), so it needs no background thread, and
  `verbose`/`silly` fold into `debug`/`trace` while `Level::parse` still accepts the old
  spellings.

**Why.** A logger that writes secrets into a file the user is asked to attach to a bug report is
the worst possible place for a leak, and the original's redaction was dead code.

Tests: `crates/ytm-log/tests/logging.rs`, `tests/global.rs`, `src/redact.rs::tests`.

## D-037 — Security review of the merged crates: what was found and fixed

The four merged crates were reviewed against the failure modes a desktop app with a
local network server actually faces. Findings, in the order they matter.

**Fixed: a panic on every real HTTPS request (D-029).** `ytm-os`'s Linux artwork fetch
built a `ureq` agent without a crypto provider. Because the workspace pins `ureq` with
`rustls-no-provider`, ureq's fallback is a `panic!`, so every notification thumbnail
would have panicked the process on first use. The agent now installs the `ring` provider
explicitly, and the HTTP tests cover the provider setup.

**Fixed: a duplicate `ureq` key in `Cargo.toml`** produced by the fourth merge. This is
not a runtime bug — the manifest did not parse, so nothing built.

**Checked and found sound, with the evidence:**

* **Secrets in logs or errors.** `Secrets`' `Debug` prints the backend and a key count,
  never a value. Secret-bearing clients' `Debug` redacts `api_key`, `api_secret` and
  `session_key`. Companion `AuthToken` stores only the SHA-256 digest, and
  `approval_creates_and_stores_a_hashed_token` asserts the plaintext is absent from the
  stored secret. The logger redacts on every sink (D-036) including `Cookie`,
  `Authorization`, `Bearer` and JWT shapes, which matters because the companion server
  writes bearer tokens into the same process.
* **Blocking calls on shared threads.** The only `block_on` is the companion's own
  dedicated runtime thread; there is no `blocking_send` anywhere. Each client runs its
  requests on one named worker thread and `disable` joins it. Discord's worker is joined
  by `shutdown`. `OsLayer::pump` is explicitly non-blocking and documented as such.
* **Unbounded queues.** The companion has three `unbounded_channel`s. They are bounded
  in practice from both ends: the broadcast side is fed only from the event bus (which
  the app controls) and is drained by a `select!` arm; the command channel is
  user-triggered actions. This is a residual risk, not a defect (see below).
* **Panics on remote input.** Every entry point validates before it indexes: the HTTP
  body is capped at 1 MiB (and the cap is checked against `Content-Length` *before*
  reading); the IPC frame reader caps its buffer at `IPC_MAX_BUFFER` and rejects any
  `SELECT_VERSION` length outside `0..=255`; the command union validates against the
  schema before mapping. `hostile_deep_links_are_refused_without_panicking` covers the
  protocol-handler surface with 19 hostile inputs.
* **Authentication gaps in the companion server.** Every non-`/metadata` route requires
  the token, and `unauthorized_requests_use_the_exact_body` asserts the 401 body for
  all three authenticated routes. Auth failures are deliberately *not* counted by the
  route limiter (matching the original), so the global limiter is the backstop. Token
  comparison is constant-time over all entries with no early exit.
* **Deep-link and external-URL injection.** `DeepLink::parse` accepts only
  `[A-Za-z0-9_.+-]` and refuses percent escapes, slashes, spaces, control characters
  and `.`/`..`. External URLs are parsed by hand so the host decision cannot be
  influenced by userinfo, and only `http`/`https` reach the opener; the opener passes
  the URL as a single `argv` element with no shell involved.

**Open, reported rather than fixed (each would be a redesign, not a bug fix):**

1. **The companion server's default bind is `0.0.0.0`.** This matches the original and
   therefore parity, and it is required for the phone-remote use case, but it also means
   the server is reachable from the LAN by default once enabled. Authentication is
   sound, yet a user who enables the feature may not expect LAN exposure. Worth
   surfacing in the settings UI rather than changing the default (which would break
   parity).
2. **`CompanionServer::enable` waits up to 20 s for its runtime to report startup**,
   on the caller's thread. If the app enables it on its event-loop thread, a wedged
   bind freezes the UI for up to 20 s. — *fixed in D-039* (non-blocking enable, status
   via `CompanionServer::status()`).
3. **The mDNS advertisement is best-effort and silent on failure.** Discovery simply
   does not work if the multicast socket cannot be bound; only a log line records it.
   — *fixed in D-039* (`MdnsStatus::Failed` in the running status).
4. **`fetch_artwork` on Linux has no test against a real TLS endpoint.** The limits
   (https-only, 512 KiB, 4 s, no redirects) are unit-tested and the provider is now set,
   but the end-to-end TLS path is only exercised indirectly by the HTTP regression
   test.
5. **The single-instance socket path is fixed** at
   `$XDG_RUNTIME_DIR/youtube-music-desktop-app.sock` with no per-user suffix beyond the
   fixed name; two builds of the app for the same user would collide. The original had
   the same fixed-name problem, so this is not a regression.

## D-039 — Companion startup is non-blocking and reports status, including mDNS

**Original.** `CompanionServer::enable` waited on a synchronous channel for
startup with a 20 s timeout on the calling thread. On the app's event loop a slow
bind froze the UI for up to 20 s. mDNS bind failure was swallowed by a spawned task
(only a log line, and in practice we had no log line), so discovery silently did
not work. The bind address `0.0.0.0:9863` was already parity-correct and stays
unchanged.

**Rewrite.** `enable` performs the synchronous cheap checks (secret storage), marks
the server `Starting`, spawns the runtime thread and returns immediately. Startup
outcome — `Running { http_addr, mdns }` or `Failed { error }` — is observable via
`CompanionServer::status()` (and `http_addr()`/`status.error()` helpers).
`MdnsStatus` is `Disabled`, `Running`, or `Failed { error }`; an mDNS bind failure
leaves HTTP/IPC running and is surfaced in `Running`'s status rather than silently
dropped. `enable` is a no-op while `Starting`/`Running`; `disable` cancels a
startup in progress, joins the thread before returning, sets `Disabled`, clears
the IPC socket/port and authorization flag, and is a no-op when already disabled.
A failed attempt can be retried with another `enable`. Tests cover a taken port
(enable returns promptly, status is `Failed`, then retry succeeds), disable during
startup, rapid toggling/enable-disable idempotence, and mDNS status reporting.

**Why.** The app event loop must never wait on socket binds/runtime startup, and a
user who enables discovery needs to see why it is unavailable rather than wonder
why their phone cannot find the desktop.

Tests: `crates/ytm-companion/tests/lifecycle.rs` (`enable_releases_everything_when_the_port_is_taken`,
`disable_during_startup_cancels_and_releases_the_port`,
`rapid_toggling_settles_disabled_and_leaks_nothing`,
`running_status_exposes_mdns_state`), `crates/ytm-companion/src/mdns.rs::tests::bind_failure_is_reported_instead_of_silently_ignored`.

## D-041 — One application identity (`vyro`) and packaging coexistence

**Before.** Packaging and runtime code had drifted: the desktop file, MPRIS name,
single-instance lock and config directory used different names, and some of them still
used the original Electron app's names (`YouTube Music Desktop App`), so the app could
collide with an installed original or write into its folders.

**Rewrite.** `crates/ytm-core/src/identity.rs` is the single definition. Every displayed
or persisted identity name derives from it: desktop file (`vyro.desktop`), MPRIS bus
name/object path and display name (`org.mpris.MediaPlayer2.vyro`, `VYRO`), Linux
autostart entry and protocol file, single-instance Unix socket and Windows mutex/pipe,
Windows Run value and AUMID, macOS bundle id and LaunchAgent label, keyring service,
config directory (`vyro` under the OS's config root), log directory and update staging
cache directory. The `.deb` `postinst` only refreshes the desktop database; the desktop
entry declares `x-scheme-handler/ytmd` support, and the default handler changes only
when the user registers it in the app.

**Wire-compatibility exception (reported choice, not changed).** The companion protocol
names stay exactly as existing clients expect: mDNS type `_ytmdesktop._tcp.local`, framed
IPC socket name `ytmdesktop-ipc`, port 9863, routes/status/error bodies and the `ytmd`
scheme. Changing them would break existing companion clients, so they are protocol
constants rather than app-identity names. The owner can decide later whether a protocol
v2 should rename the companion IPC socket.

**Legacy migration identifiers.** The first-start copy, the old single-instance lock and
the installer recognise the previous build's folder and identifiers (`ytmdesktop-rs` and
the original app's `youtube-music-desktop-app` folder) read-only, so existing data and
sign-in carry over without touching the old folders.

## D-042 — Security and reliability hardening of the finished crates

Each finding below has a regression test in the crate named.

* **Companion IPC socket was world-connectable** (high). `bind_unix` created the socket
  with the process umask (`0755` under the usual `022`), letting any local user connect
  without authentication. It is now `0600`; test
  `ytm-companion/tests/ipc_socket.rs::the_unix_ipc_socket_is_owner_only`.
* **Companion IPC had unbounded connections and per-client queues** (high). A slow reader
  could accumulate state frames in an unbounded channel, and connections/tasks were
  uncapped. The hub now caps simultaneous clients (32), each client has a bounded queue
  (32 frames) and a slow writer is disconnected after 2 s; finished tasks are reaped while
  the server is idle; Unix IPC is `0600`. Tests:
  `ipc_socket.rs::the_ipc_connection_count_is_limited`,
  `ticks_are_disconnected`/bounded-queue unit paths; existing malformed/heartbeat tests.
* **Companion HTTP slow clients / concurrency / DNS rebinding / cross-site auth** (high).
  Body/route handling had no request deadline or concurrency cap, accepted any `Host`
  (DNS rebinding), wildcard CORS exposed the unauthenticated auth routes to any web page,
  and `POST /api/v1/auth/request` could be brute-forced by rotating loopback source
  addresses past the per-IP limiter. Added `request_timeout` (default 60 s),
  `max_concurrent_requests` (64), `max_connections` (128; excess connections closed
  immediately), strict `Host` validation (IP literal, `localhost`, single-label LAN name
  or `*.local`), same-origin `Origin` checks on auth and Socket.IO endpoints, and a
  global wrong-code budget (10 per 60 s across all IPs, in addition to the compatible
  per-IP 5/60 s limiter and the 5-window cap). Tests:
  `http_api.rs::{slow_request_bodies_are_timed_out, concurrent_requests_are_capped,
  open_http_connections_are_capped, dns_rebinding_host_headers_are_refused,
  cross_site_browser_auth_requests_are_refused,
  wrong_auth_codes_are_limited_globally_across_source_ips}`. `CORS wildcard` default,
  bind `0.0.0.0`, and command-validation-before-auth remain parity choices, left to the
  owner because changing them would break existing companion clients/parity rows.
* **External-link allow-list bypass via backslash authority** (high).
  `https://evil.test\@youtube.com/` was parsed by our hand parser as host `youtube.com`,
  while browsers treat `\` as `/` and open `evil.test`. `ParsedUrl::parse` now refuses
  backslashes, control characters and `%` in the authority. Test:
  `ytm-os/src/external.rs::backslash_and_control_character_authority_smuggling_is_denied`.
* **Artwork URL SSRF / private-network fetch** (high). Artwork fetching checked only the
  `https://` prefix, so a thumbnail URL could fetch loopback/LAN/cloud-metadata targets.
  `validate_artwork_url` now strictly parses host/port (no userinfo/backslash/control),
  rejects `localhost`/`.local`/`.internal`, non-public IP literals (loopback, private,
  CGNAT, link-local, multicast, documentation, ULA/link-local IPv6 and IPv4-mapped
  forms) and hostnames resolving to non-public addresses. Test:
  `ytm-os/src/notifications.rs::private_and_local_artwork_urls_are_refused`.
* **Single-instance socket stealing and shutdown hang** (medium). `open_primary`
  unconditionally unlinked an existing socket and bound over it, so a second process could
  steal a live primary's channel (and the first primary's `release` then connected to the
  wrong socket and joined its accept thread forever). It now probes an existing socket:
  a live listener returns `another instance is already running`, and only a refused/stale
  socket is replaced. The Unix accept loop is non-blocking with a bounded poll so shutdown
  always joins promptly, and a slow local client has a 2 s total read deadline. Test:
  `ytm-os/src/single_instance.rs::tests::claiming_twice_is_idempotent` (second live claim
  must fail) plus the two-process `linux_single_instance` test.
* **Secrets fallback flag parsing and secret/log file permissions** (medium).
  `YTMD_ALLOW_FILE_SECRETS=0` enabled the cleartext file fallback because the code used
  `is_some()`; only explicit truthy values now enable it. Secrets are written through a
  temp file forced to `0600` before any bytes are written (no rename-then-chmod window),
  and log directories/files are created `0700`/`0600`. Tests:
  `ytm-store/src/secrets.rs::file_fallback_requires_an_explicit_truthy_opt_in`,
  `file_fallback_round_trips_with_owner_only_permissions`,
  `ytm-log/tests/logging.rs::file_logging_end_to_end` (owner-only check).
* **Updater staging marker trust and version directory names** (medium).
  `quit_and_install_target` re-verified the signed manifest but trusted the unsigned
  `directory` path in `pending.json`, did not re-check the downgrade rule, and version
  pruning/parse accepted path separators (`2.2.0-a/b`) that became nested staging paths.
  The marker directory must now equal the expected staging directory and canonicalize
  inside the staging root, the offered version must still be newer than the running one,
  and `Version::parse` enforces SemVer identifier characters (`[A-Za-z0-9-]`, no leading
  zeros) plus no whitespace/control characters in manifest URLs. Tests:
  `ytm-update/tests/update_flow.rs::a_pending_marker_pointing_outside_the_staging_root_is_rejected`,
  `a_version_with_path_or_control_characters_is_rejected`,
  `ytm-update/src/manifest.rs::a_bad_version_or_url_is_rejected`. Archive traversal,
  symlink and CRC tests were already present and remain green.
* **Host/Origin narrowing after integration review.** The first hardening pass refused
  cross-origin `Origin` headers on auth and Socket.IO even when the original's
  `companionServerCORSWildcardEnabled` setting was on, and refused a multi-label machine
  hostname in `Host`. That would break two legitimate original uses: a native client using
  the machine's hostname/FQDN and a browser-based companion app that the original's CORS
  wildcard (`*`) explicitly allows. The same-origin check now applies only when the CORS
  wildcard is disabled (strict mode); `Host` validation still blocks DNS rebinding in both
  modes and also accepts the machine's own hostname (short or fully qualified) plus
  `<hostname>.local`. Tests:
  `http_api.rs::{native_clients_using_lan_ip_or_machine_hostname_are_accepted,
  cross_site_browser_auth_requests_are_refused_only_with_strict_cors}` and
  `realtime_socket.rs::socketio_without_origin_and_browser_origin_with_wildcard_cors_connect`.
  Accepted residual: with the default CORS wildcard, a cross-origin web page can still
  reach the unauthenticated auth routes (original parity); the user can turn the wildcard
  off for strict same-origin behaviour.
* **Identity applied to the API client and caches.** The sign-in profile directory
  defaults to `identity::config_dir()/signin-profile` and the home snapshot cache defaults
  to `identity::cache_dir()/home-cache.json` (account key material also includes
  `APP_ID`), instead of an ad-hoc path. Test:
  `ytm-api/src/cache.rs::tests::default_cache_path_uses_the_application_identity`.
* **Checked and found sound.** Companion token storage keeps only SHA-256 hashes in the
  secret store and compares in constant time; `Debug` impls for `Secrets` and
  secret-bearing clients redact credentials; logger redaction runs on both sinks and long hex/JWT
  values; companion request bodies are capped at 1 MiB and IPC frames at 1 KiB; mDNS query
  parsing is length-bounded; the existing companion lifecycle tests still pass with the
  new limits. Manifest signature verification happens before download/staging; archive
  traversal, absolute paths, Windows drive/backslash paths, symlinks, special files, CRC
  and bomb limits already had tests and remain green.
* **Dependencies and licences.** `cargo-audit` scanned all 465 locked crates: **no
  vulnerabilities**; three `unmaintained` warnings for `zbus_names 4.3.5`,
  `zvariant 5.15.1` and `zvariant_derive 5.15.1` (`RUSTSEC-2026-0370/0371/0372`, no fixed
  upgrade available; pulled in by `zbus 5.19.0` for Linux D-Bus/MPRIS/notifications).
  `cargo metadata --locked` licenses for all 465 packages were checked against the
  GPL-3.0-only distribution: all are permissive or dual-licensed with a permissive option
  (MIT/Apache-2.0/BSD/ISC/Zlib/Unicode/BSL/OFL/CDLA); the only copyleft mentions are
  alternatives (`self_cell` Apache-2.0 OR GPL-2.0-only -> Apache-2.0; `r-efi`
  MIT OR Apache-2.0 OR LGPL-2.1-or-later -> MIT/Apache-2.0) and the font licence bundle
  `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`; no GPL-only or AGPL dependency is
  redistributed.

**Residual choices.** Companion defaults `127.0.0.1:9863` and the CORS wildcard remain
(the `Host`/`Origin` checks block browser rebinding and cross-site auth abuse without
changing the CORS switch); the per-client IPC queue is bounded, and a client that stops
reading is dropped; Windows/macOS backends remain compile-checked only; AppImage
packaging in `scripts/package.sh` still depends on cached/downloaded `appimagetool` and
may be skipped when offline.

## D-043 — The two Chromium-only settings are stored and explained, not emulated

**Original.** `general.disableHardwareAcceleration` called Electron's
`app.disableHardwareAcceleration()` before `ready`; `playback.enableSpeakerFill` appended
Chromium's `--try-supported-channel-layouts` command-line switch. Both were marked
restart-required and both acted on Chromium's own GPU/audio pipeline.

**Rewrite.** VYRO has a native egui UI with its own audio engine (Direct3D 11 or
OpenGL on Windows, glow on Linux) and no Chromium GPU process or browser audio pipeline,
so neither key can act on a renderer or audio device. Both keys remain in the schema with
their original defaults and restart-required flag so a user's file round-trips and the
settings UI matches the original. Changing either one is persisted and raises the
restart-required banner, and the app logs the policy once when the setting is written; it
does not pretend to change the renderer or audio pipeline. Both are accepted no-ops
rather than silent emulation.

**Why.** Inventing a software-renderer fallback or an audio downmix would either make
performance worse without the user asking for Chromium's specific behaviour or produce a
different sound, and neither can be verified on a headless build host. Storing the
user's choice, flagging it honestly as restart-required, and documenting the no-op is
better than ignoring the key or lying about it.

Tests: `ytm-app/tests/windows_actions.rs::every_settings_control_reaches_the_store_and_has_its_live_effect`
asserts both keys reach the store and raise the restart banner; `ytm-app/src/driver.rs`
contains the explicit policy log lines.

## D-044 — Signal quit, pre-ready crash reporting and a non-blocking splash

**Original.** `powerMonitor` `shutdown` force-wrote state and quit (F019); a crash
before `ready` showed an error box with the crash heading and details and exited 1
(F343); the splash showed three
status strings and faded out over 0.25 s before the YTM view was revealed
(F352/F355/F356).

**Rewrite.** On Unix a small Tokio signal listener catches SIGTERM/SIGINT (on
Windows: Ctrl+C/close/logoff/shutdown notifications) and asks the runtime to
quit through the normal close path, so `main` runs the bounded `Runtime::shutdown`
flush instead of dying mid-write. The quit path bypasses close-to-tray so a tray
quit/signal always exits. Panics before the window exists are caught at the top of
`main`, logged and printed with the original heading, optionally shown through
`zenity`/`osascript` (headless runs fall back to stderr) and end with exit code 1.
The splash is an overlay that only appears while the app is loading,
maps `ViewStatus` to the three original strings, shows the 5 s slow warning and
fades for 250 ms once ready; it never runs before the first frame and never
delays it. The unresponsive state paints the original 50 % grey overlay with a
wait cursor. The miniplayer window uses saved `state.miniplayerWindowBounds`
(or is centred on the main window), is always-on-top by default, hides the main
window on open, focuses the existing instance on a second open, restores the main
window on close/second-instance/tray toggle, and locks resizes to 16:9 for
`MusicVideo` or 1:1 for `MusicAudio`. About uses a small build-info seam reading
`YTMD_GIT_BRANCH`/`YTMD_GIT_COMMIT_HASH` until the shared `ytm-core` build-info
module lands. The Windows `HWND` is obtained from `eframe::Frame` via
`raw-window-handle` and passed to `OsLayerConfig::window` (D-026).

**Why.** The native shell has no webview in its main window, so showing a splash
at launch would delay useful content for no reason; showing it only while the app
starts is where it communicates real work. Signal shutdown through
the normal quit path reuses the already-tested bounded flush instead of adding a
second teardown path. The splash/overlay and miniplayer changes are app-side;
the ytm-ui miniplayer renderer still lacks the real-thumbnail backdrop, 16 s
marquee and drag-lock seek (F378–F380).

## D-052 — Native resolution: real solver, per-track failures, diagnostic

* **Solver.** The regex heuristics for the signature and `n` functions are gone.
  The vendored yt-dlp-ejs 0.9.0 scripts (Unlicense; meriyah ISC, astring MIT, all
  GPL-3.0-only compatible) run YouTube's player script inside QuickJS with no host
  APIs and memory, stack and time limits. The player script is the only code
  downloaded at run time; it is cached by version under `<data>/player-script`
  (24 MB cap).
* **Version discovery.** `iframe_api` (escaped URLs included), then the YouTube
  Music page; the `tv` player build, then `main`. Its `signatureTimestamp` is sent
  with `/player` for the signed-in clients.
* **Failures.** An ordinary failure tries the next configured client once and
  fails only that track. Restrictions, sign-in answers and stops never try another
  client. Three consecutive network/server errors start a 30 s back-off (cap 5
  min). Only a bot check, account warning, attestation demand or HTTP 403/429 on
  the API or script stops the engine; `LOGIN_REQUIRED` for one item no longer does.
* **Not sent:** `contentCheckOk`/`racyCheckOk` (they acknowledge content warnings).
* **Diagnostic.** `--native-check [video id]`: signed out, one client, no retries,
  15 s of audio, redacted report in the log folder.

## D-053 — Volume: no normalisation, nothing dynamic, one loudness taper

* Loudness normalisation is removed (engine, setting, saved value). Loud songs
  now play at their own level, so they are louder than before.
* A single song is output as input x volume gain: no limiter and no clamp. At
  100 % the samples are bit-identical apart from the start/stop fades. Decoded
  peaks slightly over 1.0 reach an f32 device unchanged; integer conversion
  saturates. What Windows' shared-mode engine does with them is outside the app.
  Microsoft Learn pages on audio processing do not say; a 2011 blog post by
  Matthew van Eerde reports a limiter (`CAudioLimiter`) acting on peaks near full
  scale. No headroom is taken for it.
* Crossfades are the only place our processing can add up past full scale. The
  two stretches are compared before the overlap starts, and only if needed the
  equal-power curves are pulled towards equal gain by one fixed amount.
* Slider: gain = p^(5/3), so the number follows how loud it sounds (50 % is
  -10 dB, 25 % -20 dB, 10 % -33 dB), 0 is silence, 100 is unity (a plain
  decibel taper over 60 dB was tried and put normal listening at the very top); changes slide over 15 ms. A volume saved earlier is converted once to
  the same gain (from the linear or, with "Ratio volume", the cubic scale).
  Steps: wheel 2 %, keys, media keys and companion 5 %.

## D-054 — Auto-update from public GitHub Releases (`uintptr64/VYRO`)

The built-in update source for packaged Windows builds is GitHub Releases of the
**public** repository `uintptr64/VYRO` (polling
`https://api.github.com/repos/uintptr64/VYRO/releases?per_page=30`, skipping
drafts/prereleases and comparing `vX.Y.Z` tags as semantic versions). The older
signed-feed URL (`YTMD_UPDATE_FEED_URL` + `YTMD_UPDATE_PUBLIC_KEY`) still works
and takes precedence when configured.

**No authentication / no token.** Public repository releases are read and
downloaded with no token and no `Authorization` header. There is no Settings
token field, no token status/error text, no `VYRO_GITHUB_TOKEN`/`GH_TOKEN`/
`GITHUB_TOKEN` handling in the updater, and `updates.githubToken` is retired from
the secret store on open (never read or sent again). Settings > About shows the
update state, check/restart controls and errors without any token requirement.
`scripts/github-release.py` still defaults to `uintptr64/VYRO`; `gh` uses its
own login to publish, which is not app setup.

**Automatic install and restart.** After the first frame (and from the manual
Check for updates action) a worker thread polls the Releases API, builds the
manifest, downloads the portable ZIP, verifies it and stages it without blocking
startup or the UI. When staging succeeds the app immediately installs and
restarts without a user click or confirmation. On Windows the existing helper
copy of `vyro.exe` (`--ytm-apply-update`) waits for exit, applies the staged
files to the install directory, clears `pending.json` and relaunches the new
build; elsewhere the staged files are applied in place (clearing the marker)
and the normal restart path relaunches the new build. Only a newer version is
accepted, the marker is cleared before relaunch, and a failed install shows a
toast/error in Settings > About, discards the marker (so the next start is not a
loop) and keeps the app running. A failed check or download leaves the app
running with the error visible.

**Integrity.** When an Ed25519 public key is configured the release must carry a
signed `update-manifest.json` asset (verified over the existing
`vyro-update-v1` payload); missing/wrong-key manifests are rejected rather than
falling back. Without a key, the app verifies the portable ZIP's SHA-256 from
the GitHub asset `digest` (or a `SHA256SUMS` asset) and its size, plus product,
newer-version and archive-safety checks before staging through the existing
`extract_zip`/`pending.json` path.

Tests: `crates/ytm-update/tests/github_release.rs`,
`crates/ytm-update/tests/update_flow.rs`, `crates/ytm-app/tests/update_github.rs`,
`crates/ytm-store/src/secrets.rs`, and
`crates/ytm-ui/src/windows/settings.rs::tests::about_tab_shows_update_states_without_a_token_field`.
Verified on Linux with local fake servers, including no Authorization header,
automatic download/stage/install/restart, same-version no-loop, failed
download/install keeping the app running, and legacy token retirement; the real
public GitHub API and Windows runtime (including the post-exit helper/NSIS)
were not run.

## D-055 — Loudness normalization: boost-only, no compression

Owner request: add loudness normalization to -14 LUFS, on by default, with a
setting to turn it off and adjust the target, applied to every playback path,
while **not compressing dynamics and not attenuating louder songs** ("Don't
compress only normalize softer songs").

* Measurement is EBU R128 / ITU-R BS.1770: rate-designed K-weighting (high shelf
  + RLB high-pass), 400 ms blocks with 75 % overlap, -70 LUFS absolute gate and
  -10 LU relative gate, stereo channel weights 1.0 each. Tracks shorter than
  400 ms use one partial block; silence is left at unity.
* Gain is boost-only: `max(0, target - measured)`, capped at +24 dB and by peak
  headroom so a boosted peak stays <= ~-0.01 dBFS. There is no limiter or
  compressor; a track at or above target gets exactly unity gain.
* Settings: `playback.loudnessNormalization` (bool, default true) and
  `playback.loudnessTargetLufs` (number, default -14, range -20..=-10).
  Settings > Playback shows the toggle, target and current measured loudness /
  boost. This supersedes the loudness-normalisation removal in D-053; volume
  remains the listening level.
* Paths: normal songs and podcasts, speed changes (gain before time-stretch),
  gapless/crossfade with per-deck gain before mixing, seeks/retries/quality
  changes reusing the cached measurement, Premium upgrades keeping the track
  gain, live streams with rolling blocks, and the playback-check paths. A
  bounded decoded prefix (up to 12 s, 250 ms budget) is measured into the
  playback head before first sound; long tracks keep measuring decoded blocks
  ahead. Tested with generated Opus on Linux only; not verified on real Windows
  or audio devices.

