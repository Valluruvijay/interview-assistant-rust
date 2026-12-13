param(
    [string]$Message = "",
    [switch]$Silent
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $RepoRoot

function Log-Info($msg) { if (-not $Silent) { Write-Host $msg -ForegroundColor Cyan } }
function Log-Ok($msg)   { if (-not $Silent) { Write-Host $msg -ForegroundColor Green } }
function Log-Err($msg)  { Write-Host $msg -ForegroundColor Red }

if (-not (Test-Path (Join-Path $RepoRoot ".git"))) {
    Log-Err "Not a git repository: $RepoRoot"
    exit 1
}

$remoteUrl = (& git remote get-url origin 2>$null)
if (-not $remoteUrl) {
    Log-Err "Git remote 'origin' is not configured yet."
    exit 1
}

# Safety check: never stage or commit build outputs or secret/runtime files
$statusLines = & git status --porcelain
$blocked = $statusLines | Where-Object {
    $_ -match "(src-tauri/target/|\.env|settings\.json|sessions\.json|knowledge_base\.json|.*\.key$|.*\.pem$)"
}
if ($blocked) {
    Log-Err "Blocked unsafe files detected in git status:`n$($blocked -join "`n")"
    exit 1
}

Log-Info "Syncing D:\Interview-Assistant-Rust <-> $remoteUrl"

# Check if remote branch exists & pull rebase safely first
$prevEap = $ErrorActionPreference
$ErrorActionPreference = "Continue"
& git fetch origin --quiet 2>$null
$hasRemoteMain = (& git ls-remote --heads origin main 2>$null)
$ErrorActionPreference = $prevEap

$didCommit = $false
if ($statusLines) {
    & git add -A
    $staged = & git diff --cached --name-only
    if ($staged) {
        if (-not $Message) {
            $stamp = Get-Date -Format "yyyy-MM-dd HH:mm"
            $changedCount = ($staged | Measure-Object).Count
            $Message = "Sync $stamp ($changedCount file(s))"
        }
        & git commit -m $Message | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Log-Err "git commit failed."
            exit $LASTEXITCODE
        }
        $didCommit = $true
        Log-Ok "Committed local changes: $Message"
    }
}

if ($hasRemoteMain) {
    $ErrorActionPreference = "Continue"
    & git pull --rebase origin main --quiet
    $pullCode = $LASTEXITCODE
    $ErrorActionPreference = $prevEap
    if ($pullCode -ne 0) {
        Log-Err "Pull/rebase conflict encountered. Resolve conflicts manually before pushing."
        exit $pullCode
    }
}

$ErrorActionPreference = "Continue"
& git push -u origin main
$pushCode = $LASTEXITCODE
$ErrorActionPreference = $prevEap

if ($pushCode -ne 0) {
    Log-Err "git push failed (exit $pushCode). Verify GitHub sign-in & Private repo access."
    exit $pushCode
}

if (-not $didCommit -and -not $hasRemoteMain) {
    Log-Ok "Initial branch pushed cleanly to Private GitHub repo."
} else {
    Log-Ok "Private GitHub repository is 100% in sync with D:\Interview-Assistant-Rust."
}
exit 0
