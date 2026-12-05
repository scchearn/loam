@echo off
set FAKE_TOOL=az
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0fake-forge.ps1" %*
