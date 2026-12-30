@echo off
rem Builds Beckon (release build) from the latest pull: target\release\beckon.exe. Changes nothing on this PC;
rem update.cmd in the repository root builds and updates your own Beckon.
call "%~dp0_run.cmd" _build.ps1 %* & exit /b
