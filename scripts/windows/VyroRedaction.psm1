# Shared redaction rules for the VYRO Windows support bundle.
#
# Used by Collect-Logs.ps1 and by Collect-Logs.Tests.ps1. Keep this file free of
# network, filesystem and process side effects so it can be tested in isolation.

Set-StrictMode -Version Latest

# Writes cookie/authorization headers whole-line (or JSON keys) out as [REDACTED].
# Accepts either a normal `:` separator or a URL-encoded `%3A`.
$script:HeaderPattern = '(?i)\b(authorization|proxy-authorization|cookie|set-cookie)((?:[ \t]*:[ \t]*)|(?:[ \t]*%3[Aa](?:%20|\+|%09)*))([^\r\n]*)'
$script:CookieNamePattern = '(?i)(?<![A-Za-z0-9_-])("?(?:[A-Za-z0-9_-]*SID(?:TS|CC)?|LOGIN_INFO|PREF|NID|VISITOR_INFO1_LIVE|VISITOR_PRIVACY_METADATA)"?[ \t]*(?:[:=]|%3[AaDd])[ \t]*(?:%20|\+)*)(?!\[REDACTED(?:-[A-Za-z0-9-]+)?\])(?:"[^"\r\n]*"|''[^''\r\n]*''|[^\s;,}\r\n]+)'
$script:SapisidHashPattern = '(?i)\b(SAPISIDHASH|SAPISID1PHASH|SAPISID3PHASH)[ \t]+[A-Za-z0-9._~+/=-]+'
$script:BareSapisidHashPattern = '(?<![A-Za-z0-9_])\d{9,}_[A-Za-z0-9._~+/=-]{8,}'
$script:SignedUrlPattern = '(?i)https?://[^\s"''<>]*(?:googlevideo\.com|/videoplayback)[^\s"''<>]*'
$script:SignedQueryUrlPattern = '(?i)https?://[^\s"''<>]*[?&](?:sig|lsig|signature|pot|expire)=[^\s"''<>]*'
# JSON cookie objects such as {"name":"SAPISID","value":"..."} (either field order).
$script:CookieObjectNameFirstPattern = '(?i)("name"[ \t]*:[ \t]*"[^"\r\n]*(?:SID|LOGIN_INFO|PREF|NID)[^"\r\n]*"[ \t]*,[ \t]*"value"[ \t]*:[ \t]*")([^"\r\n]*)(")'
$script:CookieObjectValueFirstPattern = '(?i)("value"[ \t]*:[ \t]*")([^"\r\n]*)("[ \t]*,[ \t]*"name"[ \t]*:[ \t]*"[^"\r\n]*(?:SID|LOGIN_INFO|PREF|NID)[^"\r\n]*")'
$script:SecretKeyPattern = '(?i)(?<![A-Za-z0-9_-])("?(?:authorization|proxy-authorization|cookie|set-cookie|access_token|refresh_token|id_token|auth_token|api[_-]?key|api[_-]?secret|apisecret|client_secret|password|passwd|session[_-]?key|sessionkey|sapisidhash|sapisid1phash|sapisid3phash|sapisid|cookie|login_info|pref|token|secret|session|signature|sig|lsig|sk|auth|key)"?[ \t]*(?:[:=]|%3[AaDd])[ \t]*(?:%20|\+)*)(?!\[REDACTED(?:-[A-Za-z0-9-]+)?\])(?:"[^"\r\n]*"|''[^''\r\n]*''|[^\s,;&}\r\n]+)'
$script:BearerPattern = '(?i)\b(Bearer|Basic|Digest)[ \t]+[A-Za-z0-9._~+/=-]+'
$script:JwtPattern = '\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\b'
$script:GoogleTokenPattern = '\bya29\.[A-Za-z0-9_-]+'
$script:LongHexPattern = '\b[0-9a-fA-F]{64,}\b'
$script:EmailPattern = '\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b'
# Windows (`C:\Users\name`, `C:/Users/name`) and UNC profile paths. The user
# segment may contain spaces; it ends at the next path separator, quote or line end.
$script:WinUserPathPattern = '(?i)([A-Za-z]:(?:\\|/)Users(?:\\|/))([^\\/"''<>\r\n]+)'
$script:UncUserPathPattern = '(?i)(\\\\[^\\/\s"''<>]+\\(?:Users|Profiles)(?:\\|/))([^\\/"''<>\r\n]+)'

function Invoke-VyroCoreRedaction {
    param(
        [AllowEmptyString()]
        [string]$Text,

        [AllowEmptyString()]
        [string]$UserName
    )
    if ([string]::IsNullOrEmpty($Text)) {
        return $Text
    }

    $out = $Text
    # Normalize embedded NULs (e.g. a UTF-16 file decoded by a caller) so the
    # patterns below match the visible text.
    if ($out.IndexOf([char]0) -ge 0) {
        $out = $out.Replace([string][char]0, '')
    }

    # 1. Whole header values (Cookie: ..., Authorization: ...).
    $out = [regex]::Replace($out, $script:HeaderPattern, '${1}${2}[REDACTED]')

    # 2. Signed media URLs (never leave a replayable signature/query behind).
    $out = [regex]::Replace($out, $script:SignedUrlPattern, '[REDACTED-SIGNED-MEDIA-URL]')
    $out = [regex]::Replace($out, $script:SignedQueryUrlPattern, '[REDACTED-SIGNED-MEDIA-URL]')

    # 3. Cookie names (SAPISID, __Secure-3PSID, ...TS/CC variants, ...) with = or : values.
    $out = [regex]::Replace($out, $script:CookieNamePattern, '${1}[REDACTED]')
    $out = [regex]::Replace($out, $script:SapisidHashPattern, '${1} [REDACTED]')
    $out = [regex]::Replace($out, $script:BareSapisidHashPattern, '[REDACTED]')

    # 4. Key/value credentials in JSON, key=value text and query strings.
    $out = [regex]::Replace($out, $script:CookieObjectNameFirstPattern, '${1}[REDACTED]${3}')
    $out = [regex]::Replace($out, $script:CookieObjectValueFirstPattern, '${1}[REDACTED]${3}')
    $out = [regex]::Replace($out, $script:SecretKeyPattern, '${1}[REDACTED]')

    # 5. Bearer/Basic/Digest, JWT, Google access token, long hex token.
    $out = [regex]::Replace($out, $script:BearerPattern, '${1} [REDACTED]')
    $out = [regex]::Replace($out, $script:JwtPattern, '[REDACTED]')
    $out = [regex]::Replace($out, $script:GoogleTokenPattern, '[REDACTED]')
    $out = [regex]::Replace($out, $script:LongHexPattern, '[REDACTED]')

    # 6. Email addresses (before the user-name pass so a name in an address is
    #    removed together with the whole address).
    $out = [regex]::Replace($out, $script:EmailPattern, '[REDACTED-EMAIL]')

    # 7. Windows profile paths and the current/supplied user name.
    $out = [regex]::Replace($out, $script:WinUserPathPattern, '${1}[REDACTED-USER]')
    $out = [regex]::Replace($out, $script:UncUserPathPattern, '${1}[REDACTED-USER]')
    if (-not [string]::IsNullOrWhiteSpace($UserName) -and $UserName.Length -ge 2) {
        $escaped = [regex]::Escape($UserName)
        $boundaryPattern = '(?i)(?<![A-Za-z0-9._-])' + $escaped + '(?![A-Za-z0-9._-])'
        $out = [regex]::Replace($out, $boundaryPattern, '[REDACTED-USER]')
    }
    # USERNAME=... / USER=... assignments in environment dumps.
    $out = [regex]::Replace($out, '(?i)\b(USERNAME|USER|LOGNAME)[ \t]*=[ \t]*[^\s\r\n]+', '${1}=[REDACTED-USER]')

    return $out
}

function Test-VyroEncodedLineSecret {
    param(
        [AllowEmptyString()]
        [string]$Line,

        [AllowEmptyString()]
        [string]$UserName
    )
    if ([string]::IsNullOrEmpty($Line) -or $Line.IndexOf('%') -lt 0) {
        return $false
    }
    $candidates = @($Line)
    $formSpaces = $Line.Replace('+', ' ')
    if ($formSpaces -cne $Line) {
        $candidates += $formSpaces
    }
    foreach ($candidate in $candidates) {
        $current = $candidate
        for ($pass = 0; $pass -lt 3; $pass++) {
            if ($current.IndexOf('%') -lt 0) { break }
            try {
                $decoded = [System.Uri]::UnescapeDataString($current)
            } catch {
                break
            }
            if ($decoded -ceq $current) { break }
            if ((Invoke-VyroCoreRedaction -Text $decoded -UserName $UserName) -cne $decoded) {
                return $true
            }
            $current = $decoded
        }
    }
    return $false
}

function Protect-VyroText {
    <#
    .SYNOPSIS
    Redacts secrets and personal identifiers from text before it is written to a
    support bundle or shown in a diagnostic file.
    .DESCRIPTION
    Redacts Authorization/Cookie/Set-Cookie headers, cookie values including
    SAPISID-type names (including the rotating *SIDTS/*SIDCC variants) and bare
    SAPISIDHASH values, tokens/bearer credentials, JWT/Google/long-hex tokens,
    signed googlevideo/videoplayback URLs, email addresses, C:\Users\<name> paths
    (backslash or forward slash, names with spaces), UNC profile paths, percent-
    encoded forms of those secrets and the supplied Windows user name.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true, ValueFromPipeline = $true, Position = 0)]
        [AllowEmptyString()]
        [string]$Text,

        [Parameter()]
        [AllowEmptyString()]
        [string]$UserName = $env:USERNAME
    )

    process {
        if ([string]::IsNullOrEmpty($Text)) {
            return $Text
        }

        $out = Invoke-VyroCoreRedaction -Text $Text -UserName $UserName

        # Line-level follow-up:
        # * decode percent-encoded lines and redact the whole line if decoding
        #   would expose a secret;
        # * redact continuation lines of a folded Cookie/Authorization header
        #   even when they carry no cookie name of their own.
        $builder = New-Object System.Text.StringBuilder
        $index = 0
        $previousHeader = $false
        while ($index -lt $out.Length) {
            $newline = $out.IndexOfAny([char[]]@("`r", "`n"), $index)
            if ($newline -lt 0) {
                $content = $out.Substring($index)
                $ending = ''
                $index = $out.Length
            } else {
                $content = $out.Substring($index, $newline - $index)
                if ($out[$newline] -eq "`r" -and ($newline + 1) -lt $out.Length -and $out[$newline + 1] -eq "`n") {
                    $ending = "`r`n"
                    $index = $newline + 2
                } else {
                    $ending = [string]$out[$newline]
                    $index = $newline + 1
                }
            }
            $isHeaderLine = $content -match '(?i)\b(authorization|proxy-authorization|cookie|set-cookie)[ \t]*(?::|%3[Aa])'
            $isLogRecord = $content -match '^\s*(\[|\d{4}[-/]\d{2}[-/]\d{2})'
            $isContinuation = $previousHeader -and -not [string]::IsNullOrWhiteSpace($content) -and -not $isLogRecord
            if ($isContinuation) {
                [void]$builder.Append('[REDACTED]')
            } elseif ($content.IndexOf('%') -ge 0 -and (Test-VyroEncodedLineSecret -Line $content -UserName $UserName)) {
                [void]$builder.Append('[REDACTED-ENCODED]')
            } else {
                [void]$builder.Append($content)
            }
            [void]$builder.Append($ending)
            if ($isHeaderLine) {
                $previousHeader = $true
            } elseif ([string]::IsNullOrWhiteSpace($content) -or $isLogRecord) {
                $previousHeader = $false
            }
        }
        return $builder.ToString()
    }
}

function Test-VyroLogFileName {
    <#
    .SYNOPSIS
    True only for the app's own log files (main.log and rotated main.<n>.log).
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true, Position = 0)]
        [AllowEmptyString()]
        [string]$Name
    )
    return [regex]::IsMatch($Name, '^(main|main\.[0-9]+)\.log$')
}

function Test-VyroExcludedPath {
    <#
    .SYNOPSIS
    True for any path that could be a webview profile, cookie store, config or
    secret file; such paths must never be collected.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true, Position = 0)]
        [AllowEmptyString()]
        [string]$Path
    )
    if ([string]::IsNullOrWhiteSpace($Path)) {
        return $true
    }
    $normalized = $Path -replace '/', '\'
    $segments = @($normalized -split '\\')
    $leaf = $segments[$segments.Length - 1]
    $excludedSegments = @(
        'webview', 'EBWebView', 'Network', 'Local Storage', 'Session Storage',
        'IndexedDB', 'Service Worker', 'Cache', 'Code Cache', 'GPUCache',
        'DawnCache', 'Shared Dictionary', 'cookies'
    )
    foreach ($segment in $segments) {
        foreach ($excluded in $excludedSegments) {
            if ($segment.Equals($excluded, [System.StringComparison]::OrdinalIgnoreCase)) {
                return $true
            }
        }
    }
    $excludedLeaves = @(
        'Cookies', 'Cookies-journal', 'Login Data', 'Login Data For Account',
        'Web Data', 'Network Persistent State', 'Local State', 'Preferences',
        'secrets.json', 'config.json', 'config.json.safe-storage-backup',
        'config.json.pre-rewrite.bak'
    )
    foreach ($name in $excludedLeaves) {
        if ($leaf.Equals($name, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $true
        }
    }
    if ($leaf -match '(?i)\.(sqlite|cookie|ldb|log\.old)$') {
        return $true
    }
    return $false
}

Export-ModuleMember -Function Protect-VyroText, Test-VyroLogFileName, Test-VyroExcludedPath
