@echo off
REM ============================================================
REM  SYNC TO GITHUB - Double-click this file.
REM  Saves everything on this PC to your private GitHub repo.
REM  Requires: Git installed + signed in (first run asks you to).
REM ============================================================
setlocal
title Talently AI - Sync to GitHub
cd /d "%~dp0"

echo.
echo   ============================================
echo     TALENTLY AI - SYNC LOCAL PC TO GITHUB
echo   ============================================
echo.

REM --- 1. Is Git installed? ---
where git >nul 2>&1
if errorlevel 1 (
  echo   [X] Git is not installed on this PC.
  echo.
  echo       Download it free from: https://git-scm.com/download/win
  echo       Install it with all default options, then run this file again.
  echo.
  pause
  exit /b 1
)
echo   [OK] Git found.

REM --- 2. Is this folder a git repository? ---
if not exist ".git" (
  echo   [!] This folder is not connected to GitHub yet. One-time setup...
  echo.
  set /p REPO_URL=  Paste your GitHub repo URL (like https://github.com/Valluruvijay/interview-assistant-rust.git): 
  if "%REPO_URL%"=="" (
    echo   [X] No URL entered. Nothing was changed.
    pause
    exit /b 1
  )
  echo.
  echo   Connecting folder to GitHub...
  git init -b main
  git remote add origin %REPO_URL%
  echo   [OK] Connected. If GitHub asks you to sign in, a browser window
  echo        will open - sign in and click Authorize.
  echo.
)

REM --- 3. Show what changed ---
echo   [..] Checking what changed since last sync...
git status --porcelain > "%TEMP%\talently_sync_status.txt" 2>&1
setlocal enabledelayedexpansion
set CHANGED=0
for /f %%A in ('type "%TEMP%\talently_sync_status.txt" ^| find /c /v ""') do set CHANGED=%%A
if "!CHANGED!"=="0" (
  echo   [OK] Everything is already saved to GitHub. Nothing to do.
  echo.
  pause
  exit /b 0
)
echo   [OK] !CHANGED! file(s) changed since last sync.
del "%TEMP%\talently_sync_status.txt" >nul 2>&1
endlocal

REM --- 4. Pull remote changes first (avoid conflicts) ---
echo   [..] Checking GitHub for newer files...
git fetch origin main >nul 2>&1
if errorlevel 0 (
  for /f %%B in ('git rev-parse HEAD 2^>nul') do set LOCAL_HEAD=%%B
  for /f %%C in ('git rev-parse origin/main 2^>nul') do set REMOTE_HEAD=%%C
  if not "!LOCAL_HEAD!"=="!REMOTE_HEAD!" (
    echo   [..] GitHub has newer files. Downloading and merging...
    git pull --rebase origin main
    if errorlevel 1 (
      echo   [X] Merge conflict - two copies of a file were both changed.
      echo       Run this again after deciding which copy to keep, or
      echo       contact support with this message.
      pause
      exit /b 1
    )
  )
)
echo   [OK] Local and GitHub copies match up.

REM --- 5. Commit + push ---
echo   [..] Saving and uploading your files...
git add -A
git commit -m "Sync from local PC %date% %time%"
git push -u origin main
if errorlevel 1 (
  echo.
  echo   [X] Upload failed. Most common reasons:
  echo       1. Not signed in  - run: git login  then retry
  echo       2. Wrong repo URL - check the URL above
  echo       3. No internet    - reconnect and retry
  echo.
  pause
  exit /b 1
)

echo.
echo   ============================================
echo   [DONE] Your PC and GitHub are now in sync!
echo          View at: https://github.com (your repo, main branch)
echo   ============================================
echo.
pause
exit /b 0
