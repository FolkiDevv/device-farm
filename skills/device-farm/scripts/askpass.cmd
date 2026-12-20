@echo off
rem SSH_ASKPASS helper for Windows ssh.exe: answers the password prompt with %FARM_SECRET%.
rem Delayed expansion keeps cmd from parsing the value.
setlocal EnableDelayedExpansion
echo(!FARM_SECRET!
