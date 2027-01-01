@echo off
rem Starts a test build of Ocean on the Rust server. Its data is its own, in
rem data\ beside this file: nothing of an installed Ocean is read or written, no
rem link handler or PATH entry is made, and it does not update itself.
set "HERE=%~dp0"
set "OCEAN_HOME=%HERE%data\ocean"
set "APPDATA=%HERE%data\appdata"
set "OCEAN_SERVER_PROGRAM=rust"
set "OCEAN_DESKTOP_NO_SYSTEM_CHANGES=1"
set "OCEAN_DISABLE_AUTO_UPDATE=1"
set "OCEAN_TELEMETRY_ENABLED=false"
set "ELECTRON_RUN_AS_NODE="
if not exist "%APPDATA%" mkdir "%APPDATA%"
if not exist "%HERE%app\Ocean.exe" (
  echo Ocean.exe was not found in %HERE%app
  exit /b 1
)
start "" "%HERE%app\Ocean.exe"
