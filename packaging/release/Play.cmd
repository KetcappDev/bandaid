@echo off
rem Starts the game as an Xbox Series X.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0bin\launch.ps1" %*
