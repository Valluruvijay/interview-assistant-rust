@echo off
setlocal
cd /d "%~dp0src-tauri"
echo ============================================================
echo   Building Windows Installers (.exe Setup + .msi)
echo ============================================================
npx --yes @tauri-apps/cli@^2 build
if errorlevel 1 (
  echo.
  echo Installer build failed. Make sure Node.js, Rust, and NSIS/WiX build tools are available.
  pause
  exit /b 1
)
echo.
echo [DONE] Installers saved under:
echo   %cd%\target\release\bundle\nsis\
echo   %cd%\target\release\bundle\msi\
explorer "%cd%\target\release\bundle"
