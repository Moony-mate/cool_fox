@echo off
setlocal EnableExtensions DisableDelayedExpansion
if not defined VICTORY_PANEL set "VICTORY_PANEL=1"
call "%~dp0..\..\Play-VIctory-4GB.cmd" %*
exit /b %errorlevel%
