@echo off
rem Double-click launcher for Collect-Logs.ps1 (no administrator rights needed).
rem Collects redacted local logs into a zip on the Desktop; never uploads.
setlocal
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0Collect-Logs.ps1" %*
if errorlevel 1 pause
