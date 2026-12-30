@echo off
rem Runs Beckon's unit tests (cargo test).
call "%~dp0_run.cmd" _test.ps1 %* & exit /b
