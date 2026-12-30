VYRO for Windows x64
=====================

This is a preview build. Nothing here was tried on a real Windows PC for this
build, and YouTube playback has only been tested against a local fake server,
never against YouTube itself. The app plays music with its own player; there is
no web player, and only the sign-in page uses WebView2.

The page tabs are across the top; the sidebar holds only your library (Liked
songs and your playlists, with a filter and a play button). With Premium
quality on and signed in, songs play from the Premium stream only and pause
with a plain message if it cannot be fetched. The taskbar buttons run on their
own thread (not yet tried on real Windows); the keyboard-language switch
(Win+Space) and lock/unlock are patched but not yet tried on real Windows.
Start with --no-taskbar, --no-media-controls, --no-tray or --no-notifications to
leave one part out when hunting a freeze. Run
`vyro.exe --diagnose` for about a minute without touching the mouse
to write ytm-diagnose-report.txt beside the exe or in %APPDATA%\VYRO.
The log is %APPDATA%\VYRO\logs\main.log.

Requirements
- Windows 10 (1809+) or Windows 11, x64.
- The installer neither installs nor requires the Microsoft Edge WebView2 Runtime.
  Only signing in uses it (Windows 11 and most Windows 10 PCs already have it); without
  it the app says so and links Microsoft's download page. No other runtime (no VC++
  redistributable, no llvm-mingw runtime DLLs) is needed: the app ships the x64
  WebView2Loader.dll (with WEBVIEW2-LICENSE.txt and WEBVIEW2-NOTICE.txt) and uses the
  Windows UCRT that is part of Windows 10/11.

Installer (recommended)
- Per-user install under %LOCALAPPDATA%\Programs\VYRO; no administrator rights.
- Replaces the earlier build of this app: the installer closes it (or asks you to
  quit it first), removes its program files and shortcuts, moves the
  start-at-sign-in entry and the ytmd:// registration, and keeps the old data.
  The old Electron app and its folder are never touched.
- First start copies settings, history, recommendations, resume state, cache and
  sign-in from the previous %APPDATA%\Magpi folder (and the older
  %APPDATA%\ytmdesktop-rs) to %APPDATA%\VYRO, checks the copy, and keeps the old
  folders as backups. If the copy fails the old data is untouched and VYRO retries
  on the next start.
  Sign-in should carry over; check the account picture afterwards.
- Data is under %APPDATA%\VYRO and the log is %APPDATA%\VYRO\logs\main.log.
- The Start Menu entry is VYRO, with the VYRO.Desktop AppUserModelID used by
  notifications and the taskbar.
- "Register ytmd:// protocol handler" is an optional component and is OFF by default.
- Uninstall removes the app, shortcuts, its HKCU uninstall/identity keys, the login-item
  Run value, and the ytmd:// key only when it still points at this install (restoring a
  previously remembered handler); it asks before deleting the VYRO config/cache
  directories and leaves them when you choose No. The old ytmdesktop-rs folder is
  left alone, as are the old %APPDATA%\Magpi and %APPDATA%\ytmdesktop-rs folders.

Portable zip
- Extract VYRO-0.8.0-windows-x64-portable.zip; it contains the VYRO folder. Run
  vyro.exe directly. There is no `.cmd` launcher; the app's own default data
  directory is %APPDATA%\VYRO, and the first start copies old data from
  %APPDATA%\Magpi and %APPDATA%\ytmdesktop-rs as above.
- Notifications need a Start-menu shortcut carrying the app identity VYRO.Desktop.
  The installer creates it automatically; for the portable copy use
  Settings -> About -> Create Start menu shortcut (and Remove there to clean up).
- ytmd:// is NOT registered by the portable copy unless you turn it on explicitly:
  run `vyro.exe --register-protocol` (it refuses to replace another app's
  handler unless you add `--force-protocol`). `--unregister-protocol` removes only
  our own entry; uninstall restores a previously remembered handler.

Unsigned build warning
- These builds are not code-signed, so Windows SmartScreen may show "Windows protected
  your PC" the first time you open Setup or the app, and antivirus tools may scan or
  warn about a new unsigned file. If you downloaded it from the build you expected,
  choose "More info" -> "Run anyway"; if you are unsure where it came from, close it and
  get a fresh copy instead of turning off security protection. Public releases should be
  signed with a trusted Authenticode certificate.
