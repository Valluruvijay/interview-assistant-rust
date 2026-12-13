@echo off
setlocal
cd /d "%~dp0"

set "REL_EXE=%~dp0src-tauri\target\release\interview-assistant-rust.exe"
set "DBG_EXE=%~dp0src-tauri\target\debug\interview-assistant-rust.exe"

if exist "%REL_EXE%" (
  start "" "%REL_EXE%"
  exit /b 0
)

if exist "%DBG_EXE%" (
  start "" "%DBG_EXE%"
  exit /b 0
)

echo Building Interview Assistant Rust Edition (first-time compile)...
cd /d "%~dp0src-tauri"
cargo build --release
if errorlevel 1 (
  echo Build failed. Please inspect the Cargo output above.
  pause
  exit /b 1
)

start "" "%REL_EXE%"
