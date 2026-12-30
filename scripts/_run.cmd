@echo off
rem Shared by the scripts here: runs one of the .ps1 files next to it, and keeps a double-clicked window open.
rem Set REPODECK_NO_PAUSE=1 to skip that (RepoDeck does).
setlocal
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0%~1" %2 %3 %4 %5 %6 %7 %8 %9
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" (echo. & echo Failed, see above.)
if defined REPODECK_NO_PAUSE goto end
setlocal enabledelayedexpansion
set "LINE=!CMDCMDLINE!"
if /i not "!LINE: /c =!"=="!LINE!" (
  echo.
  pause
)
:end
exit /b %RC%
