# Signed-out first try of the native audio engine (probe).
# Plays ONE track, prints a JSON result (never URLs or cookies), then stops and
# asks before trying the next track. Stops for good at any bot check or account
# warning by writing the STOP marker in the app data folder.
#
# The signed-in first try runs inside the app:
#   Settings -> Playback -> engine -> confirm warning -> Test this engine.
param(
  [string]$VideoId = "fRyhqobl0sk",
  [string]$Probe = ".\ytm-native-audio-probe.exe",
  [switch]$AskMore
)
if ($AskMore) {
  & $Probe first-try $VideoId --ask-more
} else {
  & $Probe first-try $VideoId
}
exit $LASTEXITCODE
