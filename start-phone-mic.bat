@echo off
setlocal
cd /d "%~dp0"

set "EXE=%~dp0target\release\phone-mic.exe"
if not exist "%EXE%" (
    echo [INFO] Release binary not found. Building with cargo build --release...
    cargo build --release
    if errorlevel 1 (
        echo [ERROR] Build failed.
        pause
        exit /b 1
    )
)

"%EXE%" %*
set "APP_RC=%ERRORLEVEL%"
if not "%APP_RC%"=="0" (
    echo.
    pause
)
exit /b %APP_RC%
