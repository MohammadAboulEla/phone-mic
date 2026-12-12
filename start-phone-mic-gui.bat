@echo off
setlocal
cd /d "%~dp0"

set "EXE=%~dp0target\release\phone-mic-gui.exe"
if not exist "%EXE%" (
    echo [INFO] Release GUI binary not found. Building with cargo build --release --bin phone-mic-gui...
    cargo build --release --bin phone-mic-gui
    if errorlevel 1 (
        echo [ERROR] Build failed.
        pause
        exit /b 1
    )
)

start "" "%EXE%" %*
exit /b 0
