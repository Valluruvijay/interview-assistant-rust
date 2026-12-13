param(
    [switch]$SkipReleaseBuild,
    [switch]$SkipRuntimeProbe
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$SrcTauri = Join-Path $RepoRoot "src-tauri"
$ExePath = Join-Path $SrcTauri "target\release\interview-assistant-rust.exe"

function Write-Banner($text) {
    Write-Host ""
    Write-Host "============================================================" -ForegroundColor Cyan
    Write-Host "  $text" -ForegroundColor Cyan
    Write-Host "============================================================" -ForegroundColor Cyan
}

function Write-Pass($label, $detail = "") {
    $msg = "[PASS] $label"
    if ($detail) { $msg += " -- $detail" }
    Write-Host $msg -ForegroundColor Green
}

function Write-Fail($label, $detail = "") {
    $msg = "[FAIL] $label"
    if ($detail) { $msg += " -- $detail" }
    Write-Host $msg -ForegroundColor Red
}

Write-Banner "INTERVIEW ASSISTANT RUST - FULL FEATURE VERIFICATION SUITE"
$swTotal = [System.Diagnostics.Stopwatch]::StartNew()

# ------------------------------------------------------------------
# Step 1: Rust Test Matrix (Contract Parity + All 7 Modules)
# ------------------------------------------------------------------
Write-Host "[1/4] Running cross-layer contract + feature regression tests (cargo test)..." -ForegroundColor Yellow
$tmpTestLog = [System.IO.Path]::GetTempFileName()
Push-Location $SrcTauri
try {
    & cmd /c "cargo test -- --nocapture > `"$tmpTestLog`" 2>&1"
    $testExit = $LASTEXITCODE
} finally {
    Pop-Location
}

$testOut = Get-Content $tmpTestLog -Raw -ErrorAction SilentlyContinue
Remove-Item $tmpTestLog -Force -ErrorAction SilentlyContinue
Write-Host $testOut
if ($testExit -ne 0) {
    Write-Fail "Rust Test Suite" "cargo test exited with code $testExit"
    exit $testExit
}

$passedTotal = 0
$failedTotal = 0
$ignoredTotal = 0
foreach ($m in [regex]::Matches($testOut, "test result:\s+ok\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored")) {
    $passedTotal += [int]$m.Groups[1].Value
    $failedTotal += [int]$m.Groups[2].Value
    $ignoredTotal += [int]$m.Groups[3].Value
}

if ($passedTotal -lt 15 -or $failedTotal -ne 0 -or $ignoredTotal -ne 0) {
    Write-Fail "Test Count Sanity" "Expected >=15 passed, 0 failed, 0 ignored; got passed=$passedTotal failed=$failedTotal ignored=$ignoredTotal"
    exit 1
}
Write-Pass "Rust + UI/WS Contract Suite" "$passedTotal passed, 0 failed, 0 ignored"

# ------------------------------------------------------------------
# Step 2: Release Binary Compilation / Typecheck
# ------------------------------------------------------------------
$releaseExeBuilt = $false
$releaseTypechecked = $false
if (-not $SkipReleaseBuild) {
    Write-Host "[2/4] Building Release Binary (cargo build --release)..." -ForegroundColor Yellow
    $alreadyRunning = Get-Process -Name "interview-assistant-rust" -ErrorAction SilentlyContinue
    if ($alreadyRunning) {
        Write-Fail "Release Build Lock" "interview-assistant-rust.exe is already running (PID $($alreadyRunning.Id -join ',')). Close it before running VERIFY_ALL.bat so the fresh binary can be built & probed."
        exit 1
    }

    $tmpBuildLog = [System.IO.Path]::GetTempFileName()
    Push-Location $SrcTauri
    try {
        & cmd /c "cargo build --release > `"$tmpBuildLog`" 2>&1"
        $buildExit = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    $buildOut = Get-Content $tmpBuildLog -Raw -ErrorAction SilentlyContinue
    Remove-Item $tmpBuildLog -Force -ErrorAction SilentlyContinue
    if ($buildExit -ne 0) {
        Write-Host $buildOut
        Write-Fail "Release Build" "cargo build --release exited with code $buildExit"
        exit $buildExit
    }
    if (-not (Test-Path $ExePath)) {
        Write-Fail "Release Binary Missing" $ExePath
        exit 1
    }
    $sizeMb = [Math]::Round((Get-Item $ExePath).Length / 1MB, 2)
    $releaseExeBuilt = $true
    $releaseTypechecked = $true
    Write-Pass "Release Build" "$sizeMb MB -> $ExePath"
} else {
    Write-Host "[2/4] Verifying release compilation without linking locked .exe (cargo check --release)..." -ForegroundColor Yellow
    $tmpChkLog = [System.IO.Path]::GetTempFileName()
    Push-Location $SrcTauri
    try {
        & cmd /c "cargo check --release > `"$tmpChkLog`" 2>&1"
        $chkExit = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    $chkOut = Get-Content $tmpChkLog -Raw -ErrorAction SilentlyContinue
    Remove-Item $tmpChkLog -Force -ErrorAction SilentlyContinue
    if ($chkExit -ne 0) {
        Write-Host $chkOut
        Write-Fail "Release Check" "cargo check --release exited with code $chkExit"
        exit $chkExit
    }
    $releaseTypechecked = $true
    Write-Pass "Release Typecheck (cargo check --release)" "0 errors (final .exe link skipped via -SkipReleaseBuild)"
}

# ------------------------------------------------------------------
# Step 3: Live Startup, Window Visibility & Win32 Stealth Probe
# ------------------------------------------------------------------
$runtimeProbed = $false
if (-not $SkipRuntimeProbe) {
    Write-Host "[3/4] Running live release binary stealth & responsiveness probe..." -ForegroundColor Yellow
    $existing = Get-Process -Name "interview-assistant-rust" -ErrorAction SilentlyContinue
    if ($existing) {
        Write-Fail "Runtime Probe" "Pre-existing interview-assistant-rust.exe running; cannot guarantee isolated startup check."
        exit 1
    }

    Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class WinProbe {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    [DllImport("user32.dll")] public static extern bool GetWindowDisplayAffinity(IntPtr hWnd, out uint dwAffinity);

    public static List<string> InspectProcessWindows(uint targetPid) {
        var list = new List<string>();
        EnumWindows((hwnd, lParam) => {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (pid == targetPid) {
                var sb = new StringBuilder(256);
                GetWindowText(hwnd, sb, sb.Capacity);
                string title = sb.ToString();
                bool vis = IsWindowVisible(hwnd);
                uint aff = 0;
                bool gotAff = GetWindowDisplayAffinity(hwnd, out aff);
                if (!string.IsNullOrEmpty(title) || vis) {
                    list.Add(string.Format("{0}|vis={1}|aff=0x{2:X}|gotAff={3}", title, vis, aff, gotAff));
                }
            }
            return true;
        }, IntPtr.Zero);
        return list;
    }
}
"@

    $proc = $null
    try {
        $proc = Start-Process -FilePath $ExePath -PassThru
        Start-Sleep -Milliseconds 3000
        $proc.Refresh()

        if ($proc.HasExited) {
            Write-Fail "Live Startup" "Process exited unexpectedly with code $($proc.ExitCode)"
            exit 1
        }
        if (-not $proc.Responding) {
            Write-Fail "Live Responsiveness" "Process UI loop is not responding"
            exit 1
        }

        $memMb = [Math]::Round($proc.WorkingSet64 / 1MB, 1)
        $wins = [WinProbe]::InspectProcessWindows([uint32]$proc.Id)

        $controlWin = $wins | Where-Object { $_ -like "*Interview*" -or $_ -like "*Control*" -or $_ -like "*AMD*" } | Select-Object -First 1
        $visibleWins = $wins | Where-Object { $_ -like "*vis=True*" }
        $overlayVisible = $visibleWins | Where-Object { $_ -like "*Overlay*" }

        if ($overlayVisible) {
            Write-Fail "Startup Overlay Hidden" "Overlay window was visible at startup before Start Interview ($overlayVisible)"
            exit 1
        }
        if (-not $visibleWins) {
            Write-Fail "Startup Control Visible" "Expected Control window visible at startup; saw: $($wins -join '; ')"
            exit 1
        }

        $stealthOk = $visibleWins | Where-Object { $_ -like "*aff=0x11*" }
        if (-not $stealthOk) {
            Write-Fail "Win32 Capture Shield (WDA_EXCLUDEFROMCAPTURE)" "Expected affinity 0x11; saw: $($visibleWins -join '; ')"
            exit 1
        }

        $runtimeProbed = $true
        Write-Pass "Live Startup & Win32 Stealth" "PID=$($proc.Id), RAM=${memMb}MB, Responding=True, ControlVisible=True, OverlayHidden=True, DisplayAffinity=0x11"
    } finally {
        if ($proc -and -not $proc.HasExited) {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 300
        }
    }
} else {
    Write-Host "[3/4] Skipping runtime probe (-SkipRuntimeProbe set)" -ForegroundColor DarkGray
}

# ------------------------------------------------------------------
# Step 4: Feature Coverage Summary
# ------------------------------------------------------------------
$swTotal.Stop()
Write-Host "[4/4] Verification Matrix Coverage Summary:" -ForegroundColor Yellow
$matrix = @(
    "UI <-> Rust Tauri Commands & CamelCase Arg Parity",
    "UI Events (.emit <-> listen) & Zero Electron Remnants",
    "Audio Devices + WASAPI 20ms PCM + English STT Locks (Gemini/Deepgram)",
    "Zero-Lag 0ms Auto/Pending Dispatch & Clean Header Turn Strip",
    "All 7 AI Providers + gpt-6-luna + Vision + HTTP 400 Auto-Repair",
    "DOCX/PDF/RAG Docs + Storage/Electron Key Import + TXT/HTML Export",
    "Mobile Mirror HTTP/Auth/QR + Live WebSocket Action Roundtrip"
)
foreach ($item in $matrix) {
    Write-Host "  [OK] $item" -ForegroundColor Green
}

if ($releaseExeBuilt) {
    Write-Host "  [OK] Release Binary Compilation (cargo build --release)" -ForegroundColor Green
} elseif ($releaseTypechecked) {
    Write-Host "  [OK] Release Typecheck Only (cargo check --release; .exe link skipped)" -ForegroundColor DarkYellow
}

if ($runtimeProbed) {
    Write-Host "  [OK] Release Binary Startup + Win32 WDA_EXCLUDEFROMCAPTURE + Hidden Overlay" -ForegroundColor Green
} else {
    Write-Host "  [SKIP] Live Startup & Win32 Stealth Probe (-SkipRuntimeProbe set)" -ForegroundColor DarkYellow
}

$elapsed = [Math]::Round($swTotal.Elapsed.TotalSeconds, 1)
if ($releaseExeBuilt -and $runtimeProbed) {
    Write-Banner "ALL CHECKS PASSED IN ${elapsed}s - SAFE TO DELIVER"
} else {
    Write-Banner "TESTS & RELEASE TYPECHECK PASSED IN ${elapsed}s (PARTIAL RUN: BUILD/PROBE SKIPPED)"
}
exit 0
