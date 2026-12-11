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

:CHECK
echo.
echo === Checking Windows Audio Configuration ===
set "SELF=%~f0"
powershell -NoProfile -ExecutionPolicy Bypass -Command "$s = (Get-Content -Raw -LiteralPath $env:SELF) -split '(?m)^:PS_CHECK\r?\n', 2; Invoke-Expression $s[1]"
set "CHECK_RC=%ERRORLEVEL%"

if "%CHECK_RC%"=="0" goto START_APP
if "%CHECK_RC%"=="2" goto CHECK_ERROR_PROMPT
goto CHECK_WARN_PROMPT

:CHECK_ERROR_PROMPT
echo.
echo [ERROR] VB-Audio Virtual Cable ^(CABLE Input^) was not found or is disabled.
echo   [O] Open Sound Settings ^(mmsys.cpl^)
echo   [R] Re-check
echo   [Q] Quit
set "ANS="
set /p "ANS=Choice [O/R/Q]: "
if /i "%ANS%"=="O" (
    start "" mmsys.cpl
    goto CHECK_ERROR_PROMPT
)
if /i "%ANS%"=="R" goto CHECK
if /i "%ANS%"=="Q" exit /b 1
goto CHECK_ERROR_PROMPT

:CHECK_WARN_PROMPT
echo.
echo [WARN] Audio routing has warnings. Check settings above before continuing.
echo   [O] Open Sound Settings ^(mmsys.cpl^)
echo   [R] Re-check
echo   [Enter] Start anyway
echo   [Q] Quit
set "ANS="
set /p "ANS=Choice [O/R/Enter/Q]: "
if not defined ANS goto START_APP
if /i "%ANS%"=="O" (
    start "" mmsys.cpl
    goto CHECK_WARN_PROMPT
)
if /i "%ANS%"=="R" goto CHECK
if /i "%ANS%"=="Q" exit /b 1
goto CHECK_WARN_PROMPT

:START_APP
echo.
echo === Starting phone-mic ===
set "USE_DEFAULT_DEV=1"
for %%A in (%*) do (
    if /i "%%~A"=="-d" set "USE_DEFAULT_DEV=0"
    if /i "%%~A"=="--device" set "USE_DEFAULT_DEV=0"
)

if "%USE_DEFAULT_DEV%"=="1" (
    "%EXE%" --device "CABLE Input" %*
) else (
    "%EXE%" %*
)
set "APP_RC=%ERRORLEVEL%"
echo.
pause
exit /b %APP_RC%

:PS_CHECK
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
[Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator { int NotImpl1(); [PreserveSig] int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice dev); }
[Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice { int NotImpl1(); [PreserveSig] int OpenPropertyStore(int access, out IPropertyStore props); }
[Guid("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPropertyStore { int NotImpl1(); int NotImpl2(); [PreserveSig] int GetValue(ref PROPERTYKEY key, out PROPVARIANT val); }
[StructLayout(LayoutKind.Sequential)] struct PROPERTYKEY { public Guid fmtid; public int pid; }
[StructLayout(LayoutKind.Explicit)] struct PROPVARIANT { [FieldOffset(0)] public ushort vt; [FieldOffset(8)] public IntPtr ptr; }
[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] class MMDeviceEnumerator {}
public class AudioCheck {
    public static string GetDefault(int flow, int role) {
        try {
            var e = (IMMDeviceEnumerator)new MMDeviceEnumerator();
            IMMDevice d; if (e.GetDefaultAudioEndpoint(flow, role, out d) != 0) return "(none)";
            IPropertyStore p; if (d.OpenPropertyStore(0, out p) != 0) return "(unknown)";
            var k = new PROPERTYKEY { fmtid = new Guid("a45c254e-df1c-4efd-8020-67d146a850e0"), pid = 14 };
            PROPVARIANT v; if (p.GetValue(ref k, out v) != 0 || v.ptr == IntPtr.Zero) return "(unknown)";
            return Marshal.PtrToStringUni(v.ptr);
        } catch { return "(error)"; }
    }
}
'@

$outDefault = [AudioCheck]::GetDefault(0, 0)
$outComm    = [AudioCheck]::GetDefault(0, 2)
$inDefault  = [AudioCheck]::GetDefault(1, 0)
$inComm     = [AudioCheck]::GetDefault(1, 2)

$hasCableInput = $false
$listErr = $null
try {
    $listOut = & $env:EXE --list 2>&1
    if ($LASTEXITCODE -eq 0 -and ($listOut | Where-Object { $_ -match 'CABLE Input' })) {
        $hasCableInput = $true
    } elseif ($LASTEXITCODE -ne 0) {
        $listErr = ($listOut | Out-String).Trim()
    }
} catch {
    $listErr = $_.Exception.Message
}

$hasWarn = $false
$hasErr = $false

if ($hasCableInput) {
    Write-Host "[OK]   phone-mic output target  : CABLE Input (available)" -ForegroundColor Green
} else {
    $hasErr = $true
    $detail = if ($listErr) { "error: $listErr" } else { "CABLE Input not found in --list" }
    Write-Host "[ERROR] phone-mic output target : $detail" -ForegroundColor Red
}

if ($outDefault -match 'CABLE Input') {
    $hasWarn = $true
    Write-Host "[WARN] Windows Output (Default) : $outDefault (should be speakers/headphones to avoid loopback)" -ForegroundColor Yellow
} else {
    Write-Host "[OK]   Windows Output (Default) : $outDefault" -ForegroundColor Green
}

if ($outComm -match 'CABLE Input') {
    $hasWarn = $true
    Write-Host "[WARN] Windows Output (Comms)   : $outComm (calls routed to virtual cable instead of speakers)" -ForegroundColor Yellow
} else {
    Write-Host "[OK]   Windows Output (Comms)   : $outComm" -ForegroundColor Green
}

if ($inDefault -match 'CABLE Output') {
    Write-Host "[OK]   Windows Input (Default)  : $inDefault" -ForegroundColor Green
} else {
    $hasWarn = $true
    Write-Host "[WARN] Windows Input (Default)  : $inDefault (set to CABLE Output for apps to hear phone mic)" -ForegroundColor Yellow
}

if ($inComm -match 'CABLE Output') {
    Write-Host "[OK]   Windows Input (Comms)    : $inComm" -ForegroundColor Green
} else {
    $hasWarn = $true
    Write-Host "[WARN] Windows Input (Comms)    : $inComm (set to CABLE Output for call apps to hear phone mic)" -ForegroundColor Yellow
}

if ($hasErr) { exit 2 }
if ($hasWarn) { exit 1 }
exit 0
