#requires -Version 5.1
<#
.SYNOPSIS
Collects Vyro logs, version and basic system facts into one
local zip that the owner may choose to share.

.DESCRIPTION
No administrator rights are needed. The script never uploads anything and makes
no network requests. It collects only the app's main*.log files (redacted), app
version/self-check output and basic system facts. It never reads, lists or
copies the webview profile, cookie stores, config.json or secrets.json.

.PARAMETER OutputPath
Where to write the zip. Default: vyro-support-<timestamp>.zip on the Desktop
(falling back to Documents or the temp directory).

.PARAMETER LogDir
Override the log directory (default: YTMD_LOG_DIR, else
%APPDATA%\vyro\logs).

.PARAMETER AppDataDir
Override the app data directory for testing or a portable YTMD_USER_DATA set-up
(default: %APPDATA%\vyro).

.PARAMETER AppPath
Override the app binary/launcher path (default: the per-user install location
or next to this script).

.PARAMETER UserName
Override the user name to redact (for tests; default: the current user name).
#>
[CmdletBinding()]
param(
    [string]$OutputPath,
    [string]$LogDir,
    [string]$AppDataDir,
    [string]$AppPath,
    [string]$UserName = $env:USERNAME,
    [switch]$Quiet
)

$ErrorActionPreference = 'Stop'
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Import-Module (Join-Path $scriptDir 'VyroRedaction.psm1') -Force

function Get-EnvValue {
    param([string]$Name)
    $value = [Environment]::GetEnvironmentVariable($Name)
    if ($null -eq $value) { return '' }
    return $value
}

function Get-FirstExistingDirectory {
    param([string[]]$Candidates)
    $seen = @{}
    $result = New-Object System.Collections.Generic.List[string]
    foreach ($candidate in $Candidates) {
        if ([string]::IsNullOrWhiteSpace($candidate)) { continue }
        try {
            $full = [System.IO.Path]::GetFullPath($candidate)
        } catch {
            continue
        }
        $key = $full.TrimEnd('\', '/').ToLowerInvariant()
        if ($seen.ContainsKey($key)) { continue }
        $seen[$key] = $true
        if (Test-Path -LiteralPath $full -PathType Container) {
            $result.Add($full)
        }
    }
    return $result
}

function Invoke-AppOutput {
    param([string]$Executable, [string[]]$Arguments)
    $record = @{ ExitCode = $null; Text = ''; Error = '' }
    if (-not $Executable -or -not (Test-Path -LiteralPath $Executable -PathType Leaf)) {
        $record.Error = 'app binary not found'
        return $record
    }
    try {
        $output = & $Executable @Arguments 2>&1 | Out-String
        $record.ExitCode = $LASTEXITCODE
        $record.Text = ([string]$output).TrimEnd()
    } catch {
        $record.Error = $_.Exception.Message
    }
    return $record
}

function Get-SafeProperty {
    param($Object, [string]$Name)
    if ($null -eq $Object) { return $null }
    try {
        $property = $Object.PSObject.Properties[$Name]
        if ($null -eq $property) { return $null }
        return $property.Value
    } catch {
        return $null
    }
}

function Read-VyroFileText {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][long]$MaxBytes
    )
    $info = Get-Item -LiteralPath $Path -ErrorAction Stop
    if ($info.Length -gt $MaxBytes) {
        return $null
    }
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    if ($bytes.LongLength -gt $MaxBytes) {
        return $null
    }
    if ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF) {
        return [System.Text.Encoding]::UTF8.GetString($bytes, 3, $bytes.Length - 3)
    }
    if ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFF -and $bytes[1] -eq 0xFE) {
        return [System.Text.Encoding]::Unicode.GetString($bytes, 2, $bytes.Length - 2)
    }
    if ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFE -and $bytes[1] -eq 0xFF) {
        return [System.Text.Encoding]::BigEndianUnicode.GetString($bytes, 2, $bytes.Length - 2)
    }
    # BOM-less UTF-16: ASCII-range text has NUL bytes on every other position.
    $sampleLength = [Math]::Min($bytes.Length, 4096)
    $evenNulls = 0
    $oddNulls = 0
    for ($i = 0; $i -lt $sampleLength; $i++) {
        if ($bytes[$i] -eq 0) {
            if (($i % 2) -eq 0) { $evenNulls++ } else { $oddNulls++ }
        }
    }
    if ($oddNulls -gt 0 -or $evenNulls -gt 0) {
        if ($oddNulls -ge $evenNulls) {
            return [System.Text.Encoding]::Unicode.GetString($bytes)
        }
        return [System.Text.Encoding]::BigEndianUnicode.GetString($bytes)
    }
    return [System.Text.Encoding]::UTF8.GetString($bytes)
}

# --- resolve directories (never walk the webview profile) -------------------
$appdata = Get-EnvValue 'APPDATA'
if ([string]::IsNullOrWhiteSpace($AppDataDir)) {
    if (-not [string]::IsNullOrWhiteSpace($appdata)) {
        $AppDataDir = Join-Path $appdata 'vyro'
    } else {
        $AppDataDir = Join-Path ([System.IO.Path]::GetTempPath()) 'vyro'
    }
}

$envYtmdUserData = Get-EnvValue 'YTMD_USER_DATA'
$envYtmdLogDir = Get-EnvValue 'YTMD_LOG_DIR'
$logCandidates = New-Object System.Collections.Generic.List[string]
if (-not [string]::IsNullOrWhiteSpace($LogDir)) { $logCandidates.Add($LogDir) }
if (-not [string]::IsNullOrWhiteSpace($envYtmdLogDir)) { $logCandidates.Add($envYtmdLogDir) }
if (-not [string]::IsNullOrWhiteSpace($appdata)) {
    $logCandidates.Add((Join-Path (Join-Path $appdata 'vyro') 'logs'))
}
if (-not [string]::IsNullOrWhiteSpace($envYtmdUserData)) {
    $logCandidates.Add((Join-Path $envYtmdUserData 'logs'))
}
$logCandidates.Add((Join-Path $AppDataDir 'logs'))
$logDirs = Get-FirstExistingDirectory -Candidates $logCandidates.ToArray()

# --- resolve the app binary -------------------------------------------------
$appCandidates = New-Object System.Collections.Generic.List[string]
if (-not [string]::IsNullOrWhiteSpace($AppPath)) {
    if (Test-Path -LiteralPath $AppPath -PathType Container) {
        $appCandidates.Add((Join-Path $AppPath 'vyro.exe'))
        $appCandidates.Add((Join-Path $AppPath 'vyro.cmd'))
    } else {
        $appCandidates.Add($AppPath)
    }
} else {
    $localAppData = Get-EnvValue 'LOCALAPPDATA'
    if (-not [string]::IsNullOrWhiteSpace($localAppData)) {
        $installDir = Join-Path (Join-Path $localAppData 'Programs') 'vyro'
        $appCandidates.Add((Join-Path $installDir 'vyro.exe'))
        $appCandidates.Add((Join-Path $installDir 'vyro.cmd'))
    }
    $appCandidates.Add((Join-Path $scriptDir 'vyro.exe'))
    $appCandidates.Add((Join-Path $scriptDir 'vyro.cmd'))
}
$appExecutable = ''
foreach ($candidate in $appCandidates) {
    if (-not [string]::IsNullOrWhiteSpace($candidate) -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        $appExecutable = $candidate
        break
    }
}

# --- staging directory ------------------------------------------------------
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$staging = Join-Path ([System.IO.Path]::GetTempPath()) ('vyro-support-' + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $staging -Force | Out-Null
$stagedLogs = Join-Path $staging 'logs'
New-Item -ItemType Directory -Path $stagedLogs -Force | Out-Null
$manifest = New-Object System.Collections.Generic.List[string]

try {
    # --- logs (allow-list: main.log and main.<n>.log only) ------------------
    $maxLogBytes = 16 * 1024 * 1024
    $seenLogNames = @{}
    $collectedLogs = 0
    foreach ($dir in $logDirs) {
        try {
            $items = @(Get-ChildItem -LiteralPath $dir -File -ErrorAction Stop)
        } catch {
            continue
        }
        foreach ($item in $items) {
            if (-not (Test-VyroLogFileName $item.Name)) { continue }
            if (Test-VyroExcludedPath $item.FullName) { continue }
            try {
                $attributes = $item.Attributes
                if (($attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) { continue }
            } catch { }
            try {
                if ($item.Length -gt $maxLogBytes) {
                    $manifest.Add("logs/$($item.Name)`tskipped (larger than $maxLogBytes bytes)")
                    continue
                }
            } catch {
                continue
            }
            $raw = $null
            try {
                $raw = Read-VyroFileText -Path $item.FullName -MaxBytes $maxLogBytes
            } catch {
                continue
            }
            if ($null -eq $raw) {
                $manifest.Add("logs/$($item.Name)`tskipped (larger than $maxLogBytes bytes)")
                continue
            }
            $clean = Protect-VyroText -Text $raw -UserName $UserName
            $targetName = $item.Name
            $lower = $targetName.ToLowerInvariant()
            if ($seenLogNames.ContainsKey($lower)) {
                $base = [System.IO.Path]::GetFileNameWithoutExtension($item.Name)
                $index = 2
                do {
                    $targetName = $base + '-' + $index + '.log'
                    $lower = $targetName.ToLowerInvariant()
                    $index++
                } while ($seenLogNames.ContainsKey($lower))
            }
            $seenLogNames[$lower] = $true
            $target = Join-Path $stagedLogs $targetName
            $utf8 = New-Object -TypeName System.Text.UTF8Encoding -ArgumentList $false
            [System.IO.File]::WriteAllText($target, $clean, $utf8)
            $bytes = $utf8.GetByteCount($clean)
            $manifest.Add("logs/$targetName`t$bytes bytes after redaction")
            $collectedLogs++
        }
    }
    if ($collectedLogs -eq 0) {
        $manifest.Add('logs/(none found)')
    }

    # --- app version and self check -----------------------------------------
    $versionText = ''
    $checkText = ''
    $fileVersion = ''
    if (-not [string]::IsNullOrWhiteSpace($appExecutable)) {
        try {
            $info = (Get-Item -LiteralPath $appExecutable).VersionInfo
            if ($null -ne $info) {
                if (-not [string]::IsNullOrWhiteSpace($info.ProductVersion)) {
                    $fileVersion = $info.ProductVersion
                } elseif (-not [string]::IsNullOrWhiteSpace($info.FileVersion)) {
                    $fileVersion = $info.FileVersion
                }
            }
        } catch { }

        $versionRun = Invoke-AppOutput -Executable $appExecutable -Arguments @('--version')
        $versionText = "app --version (exit code: $($versionRun.ExitCode))`r`n"
        if (-not [string]::IsNullOrWhiteSpace($versionRun.Error)) {
            $versionText += "error: $($versionRun.Error)`r`n"
        }
        if (-not [string]::IsNullOrWhiteSpace($versionRun.Text)) {
            $versionText += $versionRun.Text + "`r`n"
        } else {
            $versionText += "(no output; the release build is a GUI-subsystem binary)`r`n"
        }
        $versionText += "file version: $fileVersion`r`n"
        $versionText = Protect-VyroText -Text $versionText -UserName $UserName
        $manifest.Add("app-version.txt`t$($versionText.Length) chars after redaction")

        $checkRun = Invoke-AppOutput -Executable $appExecutable -Arguments @('--check')
        $checkText = "app --check (exit code: $($checkRun.ExitCode))`r`n"
        if (-not [string]::IsNullOrWhiteSpace($checkRun.Error)) {
            $checkText += "error: $($checkRun.Error)`r`n"
        }
        if (-not [string]::IsNullOrWhiteSpace($checkRun.Text)) {
            $checkText += $checkRun.Text + "`r`n"
        }
        $checkText = Protect-VyroText -Text $checkText -UserName $UserName
        $manifest.Add("app-check.txt`t$($checkText.Length) chars after redaction")
    } else {
        $versionText = "app binary not found`r`nsearched per-user install folder and the script folder`r`n"
        $checkText = "app binary not found; --check not run`r`n"
        $manifest.Add('app-version.txt (app binary not found)')
        $manifest.Add('app-check.txt (app binary not found)')
    }

    # --- basic system facts (no network, no admin) --------------------------
    $facts = New-Object System.Collections.Generic.List[string]
    $facts.Add('Vyro local support facts')
    $facts.Add('collected_utc: ' + (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'))
    $facts.Add('collector: scripts/windows/Collect-Logs.ps1 (local only; never uploads)')
    $facts.Add('policy: webview profile, cookie stores, config.json and secrets.json are never read or included')

    $osCaption = ''
    $osVersion = ''
    $osBuild = ''
    $memoryMiB = ''
    try {
        $os = Get-CimInstance -ClassName Win32_OperatingSystem -ErrorAction Stop
        $osCaption = [string](Get-SafeProperty $os 'Caption')
        $osVersion = [string](Get-SafeProperty $os 'Version')
        $osBuild = [string](Get-SafeProperty $os 'BuildNumber')
        $totalKb = Get-SafeProperty $os 'TotalVisibleMemorySize'
        if ($null -ne $totalKb) {
            $memoryMiB = [string][math]::Round(([double]$totalKb) / 1024.0, 0)
        }
    } catch {
        try {
            $os = Get-WmiObject -Class Win32_OperatingSystem -ErrorAction Stop
            $osCaption = [string](Get-SafeProperty $os 'Caption')
            $osVersion = [string](Get-SafeProperty $os 'Version')
            $osBuild = [string](Get-SafeProperty $os 'BuildNumber')
            $totalKb = Get-SafeProperty $os 'TotalVisibleMemorySize'
            if ($null -ne $totalKb) {
                $memoryMiB = [string][math]::Round(([double]$totalKb) / 1024.0, 0)
            }
        } catch {
            try { $osCaption = [System.Environment]::OSVersion.VersionString } catch { }
        }
    }
    $cpuName = Get-EnvValue 'PROCESSOR_IDENTIFIER'
    if ([string]::IsNullOrWhiteSpace($cpuName)) {
        try {
            $cpu = Get-CimInstance -ClassName Win32_Processor -ErrorAction Stop | Select-Object -First 1
            $cpuName = [string](Get-SafeProperty $cpu 'Name')
        } catch { }
    }
    $architecture = Get-EnvValue 'PROCESSOR_ARCHITECTURE'
    if ([string]::IsNullOrWhiteSpace($architecture)) {
        try {
            $architecture = [string][System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
        } catch { }
    }
    $is64 = ''
    try { $is64 = [string][System.Environment]::Is64BitOperatingSystem } catch { }
    $displayScale = ''
    try {
        $wm = Get-ItemProperty -LiteralPath 'HKCU:\Control Panel\Desktop\WindowMetrics' -ErrorAction Stop
        $dpi = Get-SafeProperty $wm 'AppliedDPI'
        if ($null -ne $dpi -and [double]$dpi -gt 0) {
            $displayScale = [string]([math]::Round(([double]$dpi / 96.0) * 100.0, 0)) + '%'
        }
    } catch { }
    $webView2 = ''
    $webView2Keys = @(
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
        'HKLM:\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}',
        'HKCU:\Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
    )
    foreach ($key in $webView2Keys) {
        try {
            if (Test-Path -LiteralPath $key) {
                $props = Get-ItemProperty -LiteralPath $key -ErrorAction Stop
                $pv = [string](Get-SafeProperty $props 'pv')
                if (-not [string]::IsNullOrWhiteSpace($pv) -and $pv -ne '0.0.0.0') {
                    $webView2 = $pv
                    break
                }
            }
        } catch { }
    }

    $facts.Add('os_caption: ' + $osCaption)
    $facts.Add('os_version: ' + $osVersion)
    $facts.Add('os_build: ' + $osBuild)
    $facts.Add('architecture: ' + $architecture)
    $facts.Add('is_64bit_os: ' + $is64)
    $facts.Add('memory_total_mib: ' + $memoryMiB)
    $facts.Add('cpu: ' + $cpuName)
    $facts.Add('powershell_version: ' + [string]$PSVersionTable.PSVersion)
    $facts.Add('culture: ' + [System.Globalization.CultureInfo]::CurrentUICulture.Name)
    try { $facts.Add('timezone: ' + [System.TimeZoneInfo]::Local.Id) } catch { }
    $facts.Add('webview2_runtime_version: ' + $webView2)
    $facts.Add('display_scale: ' + $displayScale)
    $facts.Add('app_binary_found: ' + $([bool](-not [string]::IsNullOrWhiteSpace($appExecutable))))
    $facts.Add('app_binary_name: ' + $(if ($appExecutable) { [System.IO.Path]::GetFileName($appExecutable) } else { '' }))
    $facts.Add('app_file_version: ' + $fileVersion)
    $facts.Add('log_directories_checked: ' + [string]$logDirs.Count)
    foreach ($dir in $logDirs) {
        $facts.Add('log_directory: ' + (Protect-VyroText -Text $dir -UserName $UserName))
    }
    $facts.Add('log_files_collected: ' + [string]$collectedLogs)
    $facts.Add('excluded_from_bundle: webview profile and cookie files, config.json, secrets.json')
    $systemText = Protect-VyroText -Text (($facts -join "`r`n") + "`r`n") -UserName $UserName

    # --- write staged files and manifest ------------------------------------
    $utf8 = New-Object -TypeName System.Text.UTF8Encoding -ArgumentList $false
    [System.IO.File]::WriteAllText((Join-Path $staging 'system.txt'), $systemText, $utf8)
    [System.IO.File]::WriteAllText((Join-Path $staging 'app-version.txt'), $versionText, $utf8)
    [System.IO.File]::WriteAllText((Join-Path $staging 'app-check.txt'), $checkText, $utf8)

    $manifestLines = New-Object System.Collections.Generic.List[string]
    $manifestLines.Add('Vyro support bundle')
    $manifestLines.Add('created_utc: ' + (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'))
    $manifestLines.Add('contents (all text files were redacted before zipping):')
    foreach ($line in $manifest) { $manifestLines.Add('  ' + $line) }
    $manifestLines.Add('  system.txt')
    $manifestLines.Add('  app-version.txt')
    $manifestLines.Add('  app-check.txt')
    $manifestLines.Add('  manifest.txt')
    $manifestLines.Add('never included: webview profile, cookie stores, config.json, secrets.json')
    $manifestText = Protect-VyroText -Text (($manifestLines -join "`r`n") + "`r`n") -UserName $UserName
    [System.IO.File]::WriteAllText((Join-Path $staging 'manifest.txt'), $manifestText, $utf8)

    # --- choose output and zip locally --------------------------------------
    if ([string]::IsNullOrWhiteSpace($OutputPath)) {
        $desktop = ''
        try { $desktop = [Environment]::GetFolderPath('Desktop') } catch { }
        if ([string]::IsNullOrWhiteSpace($desktop) -or -not (Test-Path -LiteralPath $desktop -PathType Container)) {
            $profile = Get-EnvValue 'USERPROFILE'
            if (-not [string]::IsNullOrWhiteSpace($profile)) {
                $candidate = Join-Path $profile 'Desktop'
                if (Test-Path -LiteralPath $candidate -PathType Container) { $desktop = $candidate }
            }
        }
        if ([string]::IsNullOrWhiteSpace($desktop) -or -not (Test-Path -LiteralPath $desktop -PathType Container)) {
            $desktop = [System.IO.Path]::GetTempPath()
        }
        $OutputPath = Join-Path $desktop ("vyro-support-$stamp.zip")
    }
    $outputDir = Split-Path -Parent $OutputPath
    if (-not [string]::IsNullOrWhiteSpace($outputDir) -and -not (Test-Path -LiteralPath $outputDir -PathType Container)) {
        New-Item -ItemType Directory -Path $outputDir -Force | Out-Null
    }
    if (Test-Path -LiteralPath $OutputPath -PathType Leaf) {
        Remove-Item -LiteralPath $OutputPath -Force
    }
    Compress-Archive -Path (Join-Path $staging '*') -DestinationPath $OutputPath

    if (-not $Quiet) {
        Write-Output ('Support bundle written: ' + $OutputPath)
        Write-Output ('Logs collected: ' + $collectedLogs + ' (redacted; webview profile and cookie files excluded)')
        Write-Output 'Nothing was uploaded. Share the zip only if you choose to.'
    }
    exit 0
} catch {
    if (-not $Quiet) {
        Write-Error ('Could not create the support bundle: ' + $_.Exception.Message)
    }
    exit 1
} finally {
    try {
        if (Test-Path -LiteralPath $staging) {
            Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
        }
    } catch { }
}
