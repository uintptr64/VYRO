@echo off
rem Starts Vyro in classic graphics mode (swap chain on the window).
rem Use this only if the Vyro window stays black after starting.
cd /d "%~dp0"
start "" "%~dp0vyro.exe" --present=window
exit /b 0
