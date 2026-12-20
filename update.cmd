@echo off
rem Pulls the latest Beckon, builds it and installs it. Options go to
rem scripts\update.ps1 (for example: update.cmd -Ref my-branch).
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\update.ps1" %*
set code=%errorlevel%
pause
exit /b %code%
