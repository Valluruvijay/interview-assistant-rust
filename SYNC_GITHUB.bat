@echo off
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0sync_github.ps1" %*
exit /b %errorlevel%
