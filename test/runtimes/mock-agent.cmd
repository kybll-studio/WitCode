@echo off
rem P16 mock external agent. Same protocol as mock-agent.ps1; never calls a real agent.
setlocal
if not exist "%~dp0mock-agent.ps1" (
  echo [error] mock-agent.ps1 not found next to mock-agent.cmd 1>&2
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0mock-agent.ps1" %*
exit /b %ERRORLEVEL%
