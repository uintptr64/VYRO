#requires -Version 5.1
<#
.SYNOPSIS
Automated tests for the shared redaction rules and the Windows log collector,
using only synthetic secrets and fake files. No real account, log or network is
touched.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Import-Module (Join-Path $scriptDir 'VyroRedaction.psm1') -Force

$script:Passed = 0
$script:Failed = 0

function Pass-Test {
    param([string]$Name)
    $script:Passed++
    Write-Output ('PASS  ' + $Name)
}

function Fail-Test {
    param([string]$Name, [string]$Detail)
    $script:Failed++
    Write-Output ('FAIL  ' + $Name + ': ' + $Detail)
}

function Assert-True {
    param([string]$Name, [bool]$Condition, [string]$Detail = 'expected true')
    if ($Condition) { Pass-Test $Name } else { Fail-Test $Name $Detail }
}

function Assert-Equal {
    param([string]$Name, $Expected, $Actual)
    if ($Expected -ceq $Actual) {
        Pass-Test $Name
    } else {
        Fail-Test $Name ("expected [$Expected], got [$Actual]")
    }
}

function Assert-Contains {
    param([string]$Name, [string]$Haystack, [string]$Needle)
    if ($Haystack.IndexOf($Needle, [System.StringComparison]::Ordinal) -ge 0) {
        Pass-Test $Name
    } else {
        Fail-Test $Name ("missing [$Needle]")
    }
}

function Assert-NotContains {
    param([string]$Name, [string]$Haystack, [string]$Needle)
    if ($Haystack.IndexOf($Needle, [System.StringComparison]::Ordinal) -lt 0) {
        Pass-Test $Name
    } else {
        Fail-Test $Name ("unexpected [$Needle] remained")
    }
}

function New-TempDir {
    param([string]$Label)
    $path = Join-Path ([System.IO.Path]::GetTempPath()) ('vyro-test-' + $Label + '-' + [System.Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $path -Force | Out-Null
    return $path
}

# --- shared redaction rules with synthetic secrets --------------------------
$syntheticSecrets = @(
    'SYNTH-COOKIE-SID-12345',
    'SYNTH-HSID-23456',
    'SYNTH-SECURE-3PSID-34567',
    'SYNTH-SAPISID-45678',
    'SYNTH-APISID-56789',
    'SYNTH-3PAPISID-67890',
    'SYNTH-SAPISIDHASH-78901/abc+def==',
    'SYNTH-BEARER-TOKEN-89012',
    'SYNTH-JSON-TOKEN-90123',
    'SYNTH-SESSION-KEY-01234',
    'SYNTH-SECRET-VALUE-12345',
    'SYNTH-SIGNED-QUERY-SIG',
    'SYNTH-LSIG-77777',
    'a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4',
    'owner.synthetic@example.test',
    'SyntheticOwner',
    'OtherUser',
    'SYNTH-3PSIDTS-111',
    'SYNTH-1PSIDTS-222',
    'SYNTH-PREF-333',
    'SYNTH-ENCODED-COOKIE-444',
    'SYNTH-ENCODED-SIG-555',
    'SYNTH-JSON-PSIDTS-666',
    'SYNTH-SPLIT-COOKIE-777',
    'John Doe'
)

$sample = @"
[main][info] Authorization: SAPISIDHASH 1799999999_SYNTH-SAPISIDHASH-78901/abc+def==
[main][info] Cookie: SID=SYNTH-COOKIE-SID-12345; HSID=SYNTH-HSID-23456; __Secure-3PSID=SYNTH-SECURE-3PSID-34567
[main][debug] SAPISID=SYNTH-SAPISID-45678; APISID=SYNTH-APISID-56789; __Secure-3PAPISID=SYNTH-3PAPISID-67890
[main][debug] {"cookie":"SID=SYNTH-COOKIE-SID-12345","authorization":"Bearer SYNTH-BEARER-TOKEN-89012","token":"SYNTH-JSON-TOKEN-90123","sessionKey":"SYNTH-SESSION-KEY-01234","secret":"SYNTH-SECRET-VALUE-12345"}
[main][debug] media https://rr3---sn-synthetic.googlevideo.com/videoplayback?id=1&expire=9999999999&sig=SYNTH-SIGNED-QUERY-SIG&lsig=SYNTH-LSIG-77777
[main][debug] jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJTeW50aGV0aWNTZWNyZXQifQ.c3ludGhldGljU2lnbmluZw token hex a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4
[main][info] account owner.synthetic@example.test at C:\Users\SyntheticOwner\AppData\Roaming\vyro\config.json and C:\Users\OtherUser\Documents\theme.css
[main][info] user SyntheticOwner opened C:\Program Files\VYRO\vyro.cmd
[main][debug] __Secure-3PSIDTS=SYNTH-3PSIDTS-111; __Secure-1PSIDTS=SYNTH-1PSIDTS-222; PREF=SYNTH-PREF-333
[main][debug] Cookie: SID=FIRST-LINE;
__Secure-3PSIDTS=SYNTH-SPLIT-COOKIE-777
[main][debug] {"__Secure-3PSIDTS":"SYNTH-JSON-PSIDTS-666"}
[main][debug] Cookie%3A%20SID%3DSYNTH-ENCODED-COOKIE-444
[main][debug] https://example.test/a?signature%3DSYNTH-ENCODED-SIG-555
[main][info] C:/Users/OtherUser/AppData/Roaming and C:\Users\John Doe\AppData
[main][info] benign videoId=dQw4w9WgXcQ url=https://music.youtube.com/[REDACTED]
"@

$redacted = Protect-VyroText -Text $sample -UserName 'SyntheticOwner'
foreach ($secret in $syntheticSecrets) {
    Assert-NotContains ('redacts ' + $secret) $redacted $secret
}
Assert-Contains 'keeps header labels with redacted value' $redacted 'Authorization: [REDACTED]'
Assert-Contains 'keeps cookie label with redacted value' $redacted 'Cookie: [REDACTED]'
Assert-Contains 'replaces signed media URL' $redacted '[REDACTED-SIGNED-MEDIA-URL]'
Assert-NotContains 'removes signed URL host' $redacted 'googlevideo.com'
Assert-Contains 'replaces email with marker' $redacted '[REDACTED-EMAIL]'
Assert-Contains 'replaces user profile path' $redacted 'C:\Users\[REDACTED-USER]\AppData'
Assert-Contains 'replaces another user profile path' $redacted 'C:\Users\[REDACTED-USER]\Documents'
Assert-Contains 'replaces standalone user name' $redacted 'user [REDACTED-USER] opened'
Assert-Contains 'keeps benign log content' $redacted 'videoId=dQw4w9WgXcQ'
Assert-Contains 'keeps benign URL form' $redacted 'https://music.youtube.com/[REDACTED]'
Assert-Contains 'keeps normal program path' $redacted 'C:\Program Files\VYRO\vyro.cmd'

Assert-NotContains 'forward-slash other user path redacted' $redacted 'OtherUser'
Assert-NotContains 'spaced user path redacted' $redacted 'John Doe'
Assert-NotContains 'encoded cookie header redacted' (Protect-VyroText -Text 'Cookie%3A%20SID%3DSYNTH-ENCODED-COOKIE-444' -UserName 'SyntheticOwner') 'SYNTH-ENCODED-COOKIE-444'
Assert-NotContains 'encoded signature query redacted' (Protect-VyroText -Text 'https://example.test/a?signature%3DSYNTH-ENCODED-SIG-555' -UserName 'SyntheticOwner') 'SYNTH-ENCODED-SIG-555'
Assert-NotContains 'split cookie continuation line redacted' (Protect-VyroText -Text "Cookie: SID=FIRST-LINE;`n__Secure-3PSIDTS=SYNTH-SPLIT-COOKIE-777" -UserName 'SyntheticOwner') 'SYNTH-SPLIT-COOKIE-777'
Assert-NotContains 'folded cookie continuation value redacted' (Protect-VyroText -Text "Cookie: SID=SYNTH-PART-ONE`nSYNTH-PART-TWO" -UserName 'SyntheticOwner') 'SYNTH-PART-TWO'

Assert-NotContains 'JSON cookie object value redacted' (Protect-VyroText -Text '{"cookies":[{"name":"SAPISID","value":"SYNTH-JSON-OBJECT-VALUE"}]}' -UserName 'SyntheticOwner') 'SYNTH-JSON-OBJECT-VALUE'

$once = $redacted
$twice = Protect-VyroText -Text $once -UserName 'SyntheticOwner'
Assert-Equal 'redaction is idempotent' $once $twice

Assert-Equal 'empty text stays empty' '' (Protect-VyroText -Text '' -UserName 'SyntheticOwner')

$jsonOnly = '{"SAPISID":"SYNTH-SAPISID-45678","cookie":"SYNTH-COOKIE-SID-12345"}'
$jsonRedacted = Protect-VyroText -Text $jsonOnly -UserName 'SyntheticOwner'
Assert-NotContains 'JSON SAPISID value removed' $jsonRedacted 'SYNTH-SAPISID-45678'
Assert-NotContains 'JSON cookie value removed' $jsonRedacted 'SYNTH-COOKIE-SID-12345'

$sapisidHashOnly = 'authorization: SAPISIDHASH 1799999999_abcdefghijklmnop/xyz'
$sapisidRedacted = Protect-VyroText -Text $sapisidHashOnly -UserName 'SyntheticOwner'
Assert-NotContains 'SAPISIDHASH value removed' $sapisidRedacted '1799999999_abcdefghijklmnop/xyz'
Assert-NotContains 'bare SAPISIDHASH value removed' (Protect-VyroText -Text '1799999999_SYNTHETICBAREHASH/abc' -UserName 'SyntheticOwner') 'SYNTHETICBAREHASH'

$youtubeSigned = 'https://www.youtube.com/videoplayback?expire=1&sig=SYNTH-SIGNED-QUERY-SIG&x=1'
$youtubeRedacted = Protect-VyroText -Text $youtubeSigned -UserName 'SyntheticOwner'
Assert-NotContains 'youtube videoplayback URL redacted' $youtubeRedacted 'SYNTH-SIGNED-QUERY-SIG'
Assert-Contains 'youtube videoplayback marker present' $youtubeRedacted '[REDACTED-SIGNED-MEDIA-URL]'

# --- file selection and exclusion rules -------------------------------------
Assert-True 'main.log allowed' (Test-VyroLogFileName 'main.log')
Assert-True 'rotated main.1.log allowed' (Test-VyroLogFileName 'main.1.log')
Assert-True 'rotated main.12.log allowed' (Test-VyroLogFileName 'main.12.log')
Assert-True 'config.json rejected' (-not (Test-VyroLogFileName 'config.json'))
Assert-True 'Cookies rejected' (-not (Test-VyroLogFileName 'Cookies'))
Assert-True 'webview log rejected' (-not (Test-VyroLogFileName 'webview.log'))
Assert-True 'main.log.bak rejected' (-not (Test-VyroLogFileName 'main.log.bak'))

Assert-True 'webview profile path excluded' (Test-VyroExcludedPath 'C:\Users\A\AppData\Roaming\vyro\webview\Cookies')
Assert-True 'cookie file excluded' (Test-VyroExcludedPath 'C:\Users\A\AppData\Roaming\vyro\Cookies')
Assert-True 'secrets.json excluded' (Test-VyroExcludedPath 'C:\Users\A\AppData\Roaming\vyro\secrets.json')
Assert-True 'config.json excluded' (Test-VyroExcludedPath 'C:\Users\A\AppData\Roaming\vyro\config.json')
Assert-True 'network persistent state excluded' (Test-VyroExcludedPath 'C:\Users\A\AppData\Roaming\vyro\webview\Network Persistent State')
Assert-True 'normal log path allowed' (-not (Test-VyroExcludedPath 'C:\Users\A\AppData\Roaming\vyro\logs\main.log'))

# --- end-to-end collector against synthetic files ---------------------------
$tempRoot = New-TempDir 'collector'
$fakeAppData = Join-Path $tempRoot 'vyro'
$fakeLogs = Join-Path $fakeAppData 'logs'
$fakeWebview = Join-Path $fakeAppData 'webview'
New-Item -ItemType Directory -Path $fakeLogs -Force | Out-Null
New-Item -ItemType Directory -Path $fakeWebview -Force | Out-Null

$logContent = @"
[2026-01-02 03:04:05.000][main][info] Authorization: Bearer SYNTH-BEARER-TOKEN-89012
[2026-01-02 03:04:05.001][main][info] Cookie: SAPISID=SYNTH-SAPISID-45678; __Secure-3PSID=SYNTH-SECURE-3PSID-34567
[2026-01-02 03:04:05.002][main][info] user SyntheticOwner at C:\Users\SyntheticOwner\AppData\Roaming\vyro
[2026-01-02 03:04:05.003][main][info] mail owner.synthetic@example.test media https://rr1---sn-x.googlevideo.com/videoplayback?sig=SYNTH-SIGNED-QUERY-SIG&lsig=SYNTH-LSIG-77777
[2026-01-02 03:04:05.004][main][info] token hex a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4
[2026-01-02 03:04:05.005][main][info] player ready videoId=dQw4w9WgXcQ
"@
$otherLog = "[2026-01-02 03:04:06.000][main][warn] token=SYNTH-JSON-TOKEN-90123`r`n"
[System.IO.File]::WriteAllText((Join-Path $fakeLogs 'main.log'), $logContent)
[System.IO.File]::WriteAllText((Join-Path $fakeLogs 'main.1.log'), $otherLog)
# Files that must never be collected or leak into the zip.
[System.IO.File]::WriteAllText((Join-Path $fakeLogs 'config.json'), '{"cookie":"SYNTH-COOKIE-SID-12345"}')
[System.IO.File]::WriteAllText((Join-Path $fakeAppData 'config.json'), '{"cookie":"SYNTH-COOKIE-SID-12345"}')
[System.IO.File]::WriteAllText((Join-Path $fakeAppData 'secrets.json'), '{"token":"SYNTH-SECRET-VALUE-12345"}')
[System.IO.File]::WriteAllText((Join-Path $fakeAppData 'Cookies'), 'SYNTH-WEBVIEW-COOKIE-SECRET')
[System.IO.File]::WriteAllText((Join-Path $fakeWebview 'Cookies'), 'SYNTH-WEBVIEW-COOKIE-SECRET')
[System.IO.File]::WriteAllText((Join-Path $fakeWebview 'Network Persistent State'), 'SYNTH-WEBVIEW-STATE-SECRET')

$fakeApp = $null
$isUnix = $false
try { $isUnix = [System.Runtime.InteropServices.RuntimeInformation]::IsOSPlatform([System.Runtime.InteropServices.OSPlatform]::Linux) -or [System.Runtime.InteropServices.RuntimeInformation]::IsOSPlatform([System.Runtime.InteropServices.OSPlatform]::OSX) } catch { }
if ($isUnix) {
    $fakeApp = Join-Path $tempRoot 'fake-vyro-app'
    $fakeScript = @"
#!/bin/sh
if [ "`$1" = "--version" ]; then
  echo "vyro 0.1.0-synthetic owner.synthetic@example.test C:\Users\SyntheticOwner\AppData"
  exit 0
fi
if [ "`$1" = "--check" ]; then
  echo "settings: C:\Users\SyntheticOwner\AppData\Roaming\vyro\config.json"
  echo "schema version: 2"
  echo "secrets: file fallback token=SYNTH-JSON-TOKEN-90123"
  exit 0
fi
exit 2
"@
    [System.IO.File]::WriteAllText($fakeApp, $fakeScript)
    & chmod +x $fakeApp
}

# UTF-16 (no BOM) main.2.log must still be decoded and redacted.
$utf16Text = "[2026-01-02 03:04:07.000][main][info] Cookie: SID=SYNTH-UTF16-COOKIE-SECRET`r`n[main][info] owner.synthetic@example.test at C:\Users\SyntheticOwner\AppData`r`n"
$utf16Encoding = New-Object System.Text.UnicodeEncoding($false, $false)
[System.IO.File]::WriteAllBytes((Join-Path $fakeLogs 'main.2.log'), $utf16Encoding.GetBytes($utf16Text))

# A very large log with a secret near the start must be skipped, not loaded/leaked.
$largePath = Join-Path $fakeLogs 'main.3.log'
[System.IO.File]::WriteAllText($largePath, "[main][info] Cookie: SID=SYNTH-LARGE-FILE-SECRET`n")
$largeStream = [System.IO.File]::Open($largePath, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Write)
try { $largeStream.SetLength(17MB) } finally { $largeStream.Dispose() }

# A symlink/junction named main.4.log pointing outside the log folder must be skipped.
$outsideSecret = Join-Path $tempRoot 'outside-secret.txt'
[System.IO.File]::WriteAllText($outsideSecret, "[main][info] Cookie: SID=SYNTH-OUTSIDE-SYMLINK-SECRET`n")
$symlinkCreated = $false
$symlinkPath = Join-Path $fakeLogs 'main.4.log'
try {
    New-Item -ItemType SymbolicLink -Path $symlinkPath -Target $outsideSecret -ErrorAction Stop | Out-Null
    $symlinkCreated = $true
} catch { }

$zipPath = Join-Path $tempRoot 'support.zip'
$collectArgs = @(
    '-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass',
    '-File', (Join-Path $scriptDir 'Collect-Logs.ps1'),
    '-AppDataDir', $fakeAppData,
    '-LogDir', $fakeLogs,
    '-OutputPath', $zipPath,
    '-UserName', 'SyntheticOwner',
    '-Quiet'
)
if ($fakeApp) {
    $collectArgs += @('-AppPath', $fakeApp)
}
$psExe = 'pwsh'
if (-not (Get-Command pwsh -ErrorAction SilentlyContinue)) { $psExe = 'powershell' }
& $psExe @collectArgs
$collectorExit = $LASTEXITCODE
Assert-Equal 'collector exits successfully' 0 $collectorExit
Assert-True 'collector writes a local zip' (Test-Path -LiteralPath $zipPath -PathType Leaf)

$extractRoot = Join-Path $tempRoot 'extracted'
if (Test-Path -LiteralPath $zipPath -PathType Leaf) {
    Expand-Archive -LiteralPath $zipPath -DestinationPath $extractRoot -Force
    $entries = @(Get-ChildItem -LiteralPath $extractRoot -Recurse -File)
    $relative = @($entries | ForEach-Object { $_.FullName.Substring($extractRoot.Length).TrimStart('\', '/') -replace '\\', '/' })
    Assert-True 'zip contains main.log' ($relative -contains 'logs/main.log')
    Assert-True 'zip contains main.1.log' ($relative -contains 'logs/main.1.log')
    Assert-True 'zip contains redacted UTF-16 main.2.log' ($relative -contains 'logs/main.2.log')
    Assert-True 'oversized main.3.log is skipped' (-not ($relative -contains 'logs/main.3.log'))
    if ($symlinkCreated) {
        Assert-True 'symlinked main.4.log is skipped' (-not ($relative -contains 'logs/main.4.log'))
    }
    Assert-True 'zip contains system.txt' ($relative -contains 'system.txt')
    Assert-True 'zip contains app-version.txt' ($relative -contains 'app-version.txt')
    Assert-True 'zip contains app-check.txt' ($relative -contains 'app-check.txt')
    Assert-True 'zip contains manifest.txt' ($relative -contains 'manifest.txt')

    $allNames = $relative -join "`n"
    Assert-NotContains 'zip has no webview path' $allNames 'webview'
    Assert-NotContains 'zip has no cookie file' $allNames 'Cookies'
    Assert-NotContains 'zip has no config.json' $allNames 'config.json'
    Assert-NotContains 'zip has no secrets.json' $allNames 'secrets.json'

    $combined = ''
    foreach ($entry in $entries) {
        $combined += [System.IO.File]::ReadAllText($entry.FullName) + "`n"
    }
    $allSecrets = $syntheticSecrets + @(
        'SYNTH-WEBVIEW-COOKIE-SECRET',
        'SYNTH-WEBVIEW-STATE-SECRET',
        'SYNTH-LSIG-77777',
        'C:\Users\SyntheticOwner',
        'SyntheticOwner',
        'SYNTH-UTF16-COOKIE-SECRET',
        'SYNTH-LARGE-FILE-SECRET',
        'SYNTH-OUTSIDE-SYMLINK-SECRET'
    )
    foreach ($secret in $allSecrets) {
        Assert-NotContains ('zip content redacts ' + $secret) $combined $secret
    }
    Assert-Contains 'zip keeps benign log line' $combined 'player ready videoId=dQw4w9WgXcQ'
    Assert-Contains 'manifest records oversized file skip' $combined 'skipped (larger than'
    Assert-NotContains 'encoded cookie line secret syntax was redacted' $combined 'SID%3DSYNTH-ENCODED-COOKIE-444'
    Assert-Contains 'zip has redacted signed URL marker' $combined '[REDACTED-SIGNED-MEDIA-URL]'
    Assert-Contains 'zip system facts include os line' $combined 'os_caption:'
    if ($fakeApp) {
        Assert-Contains 'zip includes app version output' $combined '0.1.0-synthetic'
        Assert-Contains 'zip includes app check output' $combined 'schema version: 2'
    }
}

# Collector and module must never contain network upload calls.
$sourceText = [System.IO.File]::ReadAllText((Join-Path $scriptDir 'Collect-Logs.ps1')) + "`n" + [System.IO.File]::ReadAllText((Join-Path $scriptDir 'VyroRedaction.psm1'))
$forbidden = @('Invoke-WebRequest', 'Invoke-RestMethod', 'Net.WebClient', 'HttpClient', 'Start-BitsTransfer', 'UploadFile', 'UploadString', 'Start-Process -Verb RunAs')
foreach ($word in $forbidden) {
    Assert-NotContains ('collector source has no ' + $word) $sourceText $word
}

try { Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue } catch { }

Write-Output ''
Write-Output ('Redaction/collector tests: ' + $script:Passed + ' passed, ' + $script:Failed + ' failed')
if ($script:Failed -gt 0) { exit 1 }
exit 0
