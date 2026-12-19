@echo off
rem dockur/windows runs this at the first logon; the work is in setup.ps1.
powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0setup.ps1"
