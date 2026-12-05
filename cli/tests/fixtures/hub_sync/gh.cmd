@echo off
set FAKE_TOOL=gh
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0fake-forge.ps1" %*
