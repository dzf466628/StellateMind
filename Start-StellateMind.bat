@echo off
rem StellateMind quick launcher
rem Double-click to open the board. If it is already running, this just
rem brings the existing window back to the front (single-instance).
rem Do NOT start it from automation/scheduled jobs: when the parent job
rem closes, Windows tears the process down and the WebView2 window dies.

cd /d "%~dp0"

if not exist "%~dp0StellateMind.exe" (
  echo [StellateMind] StellateMind.exe not found in this folder.
  echo Build it first:  cargo build --release --manifest-path src-tauri\Cargo.toml
  pause
  exit /b 1
)

start "" "%~dp0StellateMind.exe"
exit /b 0
