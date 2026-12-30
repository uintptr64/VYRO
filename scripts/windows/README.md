# Windows log collector

Local-only, no administrator rights. `Collect-Logs.ps1` gathers VYRO's own
`main*.log` files (redacted), app version/self-check output and basic system facts
into one zip on the Desktop. It **never uploads anything** and makes no network
requests. It never lists, copies or includes the webview profile, cookie files,
`config.json` or `secrets.json`.

## Use

Double-click `Collect-Logs.cmd`, or in PowerShell:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\Collect-Logs.ps1
```

Useful optional arguments:

```powershell
.\Collect-Logs.ps1 -OutputPath C:\Temp\vyro-support.zip
.\Collect-Logs.ps1 -LogDir "$env:APPDATA\VYRO\logs"
```

The zip contains `manifest.txt`, `system.txt`, `app-version.txt`, `app-check.txt`
and `logs/main*.log`. Share the zip only if you choose to. Delete it when done.

## Redaction and safety rules

`VyroRedaction.psm1` holds the shared rules used by the collector and tests. They
redact:

* `Authorization`, `Proxy-Authorization`, `Cookie` and `Set-Cookie` headers;
* Google/YouTube cookie values including SAPISID, APISID, `SID`, `HSID`, `SSID`,
  `__Secure-*` variants (including rotating `*SIDTS`/`*SIDCC` cookies), `LOGIN_INFO`,
  `PREF` and `SAPISIDHASH` (named or bare);
* bearer/basic/digest credentials, JWTs, Google access tokens, long hex tokens and
  key/value secrets (`token=`, `sessionKey=`, JSON equivalents, query strings);
* signed media URLs (`googlevideo.com`, `/videoplayback`, `sig`/`lsig`/`pot`/
  `expire` query strings);
* email addresses, `C:\Users\<name>` / `C:/Users/<name>` and UNC profile paths
  (including names with spaces), and the current Windows user name;
* percent-encoded forms of the same secrets, and continuation lines of a folded
  cookie/authorization header.

The collector uses an allow-list: only `main.log` and `main.<n>.log` from the log
directory, plus the generated text files. Every staged file is redacted before
zipping; webview/cookie/config/secret paths are rejected by
`Test-VyroExcludedPath`, reparse points/symlinks are skipped, UTF-16 log files
(with or without a BOM) are decoded before redaction, and log files larger than
16 MB are skipped (noted in the manifest) instead of being loaded into memory.

## Tests

```powershell
pwsh -NoLogo -NoProfile -File .\Collect-Logs.Tests.ps1
# or on Windows PowerShell:
powershell -NoProfile -ExecutionPolicy Bypass -File .\Collect-Logs.Tests.ps1
```

The tests use only synthetic secrets and a fake app data directory / fake app
binary. They assert every synthetic secret is absent from the redacted text and
from every file inside the generated zip, that webview/cookie/config/secret files
are excluded, and that the collector source contains no network/upload calls.
