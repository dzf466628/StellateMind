@echo off
rem Double-click launcher for the StellateMind local server.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0start.ps1" %*
echo.
pause
