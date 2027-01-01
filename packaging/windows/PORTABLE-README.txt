VYRO - first try

This build plays music with its own engine; there is no web player.
Nothing here was tried on a real Windows PC for this build. YouTube playback
has only been tested against a local fake server, never against YouTube itself.
It starts signed out unless it copies an earlier sign-in (see below).

1. Extract VYRO-0.8.3-windows-x64-portable.zip into a folder of its own
   and run vyro.exe from it (or use the installer). If the previous app's %APPDATA%\Magpi or
   the older %APPDATA%\ytmdesktop-rs folder exists, the first start copies settings,
   history, recommendations, resume state, cache and sign-in to %APPDATA%\VYRO,
   checks the copy, and keeps the old folders as backups; if the copy fails the old
   data is untouched and it retries on the next start.
   Sign-in should carry over; check the account picture.
   The page tabs are across the top; the sidebar holds your library playlists.
2. Press play on a song. Using the app is against YouTube's terms, Premium or not,
   and can put your account or IP address at risk.
3. Sign in to use Premium quality (signed in only, on by default; Settings >
   Playback > Audio quality), uploaded songs, and YouTube history (Settings >
   Playback > Add plays to my YouTube history, on by default while signed in).
   With Premium on, songs play from the Premium stream only and pause with a
   plain message if it cannot be fetched ("Preparing Premium..." shows while it
   is fetched). Premium and history use your real account through an unofficial
   app; YouTube can limit the account.
4. For the Start-menu shortcut with the app identity in the portable copy use
   Settings -> About -> Create Start menu shortcut (the installer does this
   automatically).
5. If YouTube shows a bot check, verification request or account warning, stop
   testing. Playback and reporting stop and stay stopped, also after a restart
   (%APPDATA%\VYRO\native-audio-STOP). Only reset it with "Reset" in
   Settings -> Playback after you have read why, and do not retry.
6. If the window hangs, start with one part left out: --no-taskbar,
   --no-media-controls or --no-tray. To measure scrolling
   run vyro.exe --diagnose (about a minute, do not touch the
   mouse; it writes ytm-diagnose-report.txt beside the exe or in
   %APPDATA%\VYRO). The log is
   %APPDATA%\VYRO\logs\main.log.
