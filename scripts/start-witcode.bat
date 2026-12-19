@echo off
setlocal
chcp 65001 >nul
cd /d "%~dp0"

echo ========================================
echo   WitCode - Dev Launcher
echo ========================================

set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"

where cargo >nul 2>nul
if errorlevel 1 (
  echo [ERROR] cargo not found. Install Rust/rustup first.
  pause
  exit /b 1
)

where npm >nul 2>nul
if errorlevel 1 (
  echo [ERROR] npm not found. Install Node.js first.
  pause
  exit /b 1
)

if not exist "node_modules" (
  echo [1/2] Installing root dependencies...
  call npm install
  if errorlevel 1 (
    echo [ERROR] npm install failed.
    pause
    exit /b 1
  )
)

if not exist "ui\node_modules" (
  echo [2/2] Installing UI dependencies...
  call npm --prefix ui install
  if errorlevel 1 (
    echo [ERROR] UI npm install failed.
    pause
    exit /b 1
  )
)

if exist "ui\node_modules\.vite\lock" del /f /q "ui\node_modules\.vite\lock" >nul 2>nul

echo.
echo Starting WitCode...
echo Close this window or press Ctrl+C to stop.
echo.

call npm run tauri dev
set "EXITCODE=%ERRORLEVEL%"

echo.
echo WitCode exited with code %EXITCODE%.
pause
exit /b %EXITCODE%
