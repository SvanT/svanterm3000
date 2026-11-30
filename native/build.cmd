@echo off
setlocal
rem Started from PowerShell 7, Windows PowerShell inherits its module path and
rem then can't load its own modules (Get-FileHash, Expand-Archive). Unset, it
rem uses its defaults.
set "PSModulePath="
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1"
exit /b %errorlevel%
