# Shared by the scripts here (dot-sourced).
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $repo

function Step([string]$text) { Write-Host "`n== $text" -ForegroundColor Cyan }
function Ok([string]$text) { Write-Host "   OK  $text" -ForegroundColor Green }
function Warn([string]$text) { Write-Host "   !!  $text" -ForegroundColor Yellow }
function Fail([string]$text) {
    Write-Host "`n   FAILED: $text" -ForegroundColor Red
    exit 1
}

# Started from Explorer, a freshly installed Rust may not be on PATH yet.
function Need-Cargo {
    if (Get-Command cargo -ErrorAction SilentlyContinue) { return }
    $bin = Join-Path $HOME '.cargo\bin'
    if (Test-Path (Join-Path $bin 'cargo.exe')) { $env:PATH = "$bin;$env:PATH"; return }
    Fail 'Rust is not installed (cargo was not found). Get it from https://rustup.rs and run this again.'
}

# Runs a program and returns its output; $LASTEXITCODE tells how it went. Its
# error messages are dropped (Windows PowerShell would stop at the first one).
function Quiet([string]$program, [string[]]$arguments) {
    $before = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $program @arguments 2>$null } finally { $ErrorActionPreference = $before }
}
