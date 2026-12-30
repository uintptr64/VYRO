@echo off
rem Starts VYRO in classic graphics mode (swap chain on the window).
rem Use this only if the VYRO window stays black after starting.
cd /d "%~dp0"
start "" "%~dp0vyro.exe" --present=window
exit /b 0
