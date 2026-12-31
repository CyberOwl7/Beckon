@echo off
rem Publishes a release on GitHub: suggests the next version, then tests, builds and signs Beckon on this PC, pushes
rem the version tag and uploads the files with gh. Everyone's Beckon then updates to it. Run it again to finish a
rem release that stopped halfway. Options: -Version 1.2.3, -DryRun (only checks), -Yes (no questions),
rem -Rehearse (everything except tagging and publishing).
call "%~dp0_run.cmd" _publish.ps1 %* & exit /b
