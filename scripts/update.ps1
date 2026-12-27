<#
.SYNOPSIS
  Updates (or installs) Beckon on this PC from the latest source in one go.

.DESCRIPTION
  Run it from a clone of the Beckon repository (or double-click update.cmd in
  the repository root). It:

    1. checks that git and cargo are there, that the clone has no uncommitted
       changes, and warns when Windows is waiting to restart for an update;
    2. fetches and checks out the latest origin/main (or -Ref <branch>);
    3. builds with `cargo build --release` (a failed build changes nothing);
    4. backs up your settings (%APPDATA%\Beckon) to
       %LOCALAPPDATA%\Beckon\backups\update-<time>;
    5. runs `beckon.exe --update` (or --install when Beckon isn't installed),
       which also updates Beckon safely while it is your shell;
    6. checks that the installed exe is the new build, that Beckon is running
       again, and that "Sign in to Beckon" (the Winlogon Shell value) is as it
       was. If Beckon was your shell and doesn't come back, it starts it as
       the shell again.

  A terminal opened from Beckon can run inside Beckon's app package. Updating
  re-registers that package, which ends every process inside it, so in that
  case the script starts itself again outside the package in a new window.

.PARAMETER Ref
  Branch to install. Default: main.

.PARAMETER SkipPull
  Build and install what is checked out now, without fetching.

.PARAMETER Force
  Don't stop to ask when Windows has a restart pending.

.EXAMPLE
  .\update.cmd
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\update.ps1 -Ref my-branch
#>
param(
    [string]$Ref = 'main',
    [switch]$SkipPull,
    [switch]$Force,
    # Set when the script restarted itself outside Beckon's package.
    [switch]$Relaunched
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$installDir = Join-Path $env:LOCALAPPDATA 'Programs\Beckon'
$installedExe = Join-Path $installDir 'beckon.exe'
$winlogon = 'HKCU:\Software\Microsoft\Windows NT\CurrentVersion\Winlogon'

function Step([string]$text) { Write-Host "`n== $text" -ForegroundColor Cyan }
function Ok([string]$text) { Write-Host "   OK  $text" -ForegroundColor Green }
function Warn([string]$text) { Write-Host "   !!  $text" -ForegroundColor Yellow }
function Done([int]$code) {
    if ($Relaunched) { Read-Host "`nPress Enter to close" | Out-Null }
    exit $code
}
function Fail([string]$text) {
    Write-Host "`n   FAILED: $text" -ForegroundColor Red
    Done 1
}

# ---------- Run outside Beckon's package ----------

Add-Type -Namespace BeckonUpdate -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
public static extern int GetCurrentPackageFullName(ref uint length, System.Text.StringBuilder name);
'@
function Get-PackageName {
    $len = [uint32]0
    $rc = [BeckonUpdate.Native]::GetCurrentPackageFullName([ref]$len, $null)
    if ($rc -eq 15700) { return $null }  # APPMODEL_ERROR_NO_PACKAGE
    $sb = New-Object System.Text.StringBuilder ([int]$len)
    [void][BeckonUpdate.Native]::GetCurrentPackageFullName([ref]$len, $sb)
    $sb.ToString()
}

$package = Get-PackageName
if ($package) {
    if ($Relaunched) {
        Fail "still running inside the package $package after restarting outside it. Run update.cmd from Win+R or Task Manager > Run new task instead."
    }
    Write-Host "This window runs inside the app package $package."
    Write-Host 'Updating would close it, so the update continues in a new window.'
    $psArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"", '-Ref', $Ref, '-Relaunched')
    if ($SkipPull) { $psArgs += '-SkipPull' }
    if ($Force) { $psArgs += '-Force' }
    # Processes that WMI creates don't inherit the caller's package.
    $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ ShowWindow = [uint16]1 }
    $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine               = "powershell.exe $($psArgs -join ' ')"
        CurrentDirectory          = $repo
        ProcessStartupInformation = $startup
    }
    if ($r.ReturnValue -ne 0) { Fail "could not start the update outside the package (WMI error $($r.ReturnValue))." }
    exit 0
}

# ---------- Helpers ----------

function Get-Beckon {
    # The main Beckon process (not its guard, an installer or a helper).
    @(Get-CimInstance Win32_Process -Filter "name='beckon.exe'" | Where-Object {
            $_.CommandLine -notmatch '--(guard|desktop|update|install|uninstall|explorer-helper|quit|restore)'
        })
}
function Get-ShellValue {
    (Get-ItemProperty $winlogon -Name Shell -ErrorAction SilentlyContinue).Shell
}
function Wait-Beckon([int]$seconds) {
    $until = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $until) {
        $p = Get-Beckon | Where-Object { $_.ExecutablePath -and ($_.ExecutablePath -ieq $installedExe) }
        if ($p) { return $p }
        Start-Sleep -Milliseconds 500
    }
    $null
}

# ---------- 1. Checks ----------

Step 'Checking'
foreach ($tool in 'git', 'cargo') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { Fail "$tool was not found. Install it and open a new window." }
}
Push-Location $repo
try {
    if (-not (Test-Path (Join-Path $repo 'Cargo.toml'))) { Fail "$repo is not the Beckon repository." }
    $dirty = git status --porcelain --untracked-files=no
    if ($LASTEXITCODE -ne 0) { Fail 'git status failed.' }
    if ($dirty) { Fail "the repository has uncommitted changes:`n$($dirty -join "`n")`nCommit or stash them first." }
    Ok 'git, cargo, clean checkout'

    $reboot = (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') -or
              (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending')
    if ($reboot) {
        Warn 'Windows is waiting to restart for an update.'
        if (-not $Force) {
            $a = Read-Host '   Update Beckon anyway? (y/N)'
            if ($a -notmatch '^(y|yes)$') { Write-Host '   Stopped. Nothing was changed.'; Done 0 }
        }
    }

    # ---------- 2. Latest source ----------

    if ($SkipPull) {
        Step 'Using the checked-out source (-SkipPull)'
    }
    else {
        Step "Getting the latest $Ref"
        git fetch origin $Ref
        if ($LASTEXITCODE -ne 0) { Fail "git fetch origin $Ref failed." }
        git checkout --quiet --detach "origin/$Ref"
        if ($LASTEXITCODE -ne 0) { Fail "could not check out origin/$Ref." }
    }
    $commit = (git log -1 --format='%h %s') -join ''
    Ok $commit

    # ---------- 3. Build ----------

    Step 'Building (cargo build --release)'
    cargo build --release
    if ($LASTEXITCODE -ne 0) { Fail 'the build failed. Your installed Beckon was not changed.' }
    $built = Join-Path $repo 'target\release\beckon.exe'
    if (-not (Test-Path $built)) { Fail "$built is missing after the build." }
    $builtHash = (Get-FileHash $built -Algorithm SHA256).Hash
    Ok "built $($builtHash.Substring(0, 12))"

    # The symbols of the 5 newest builds, by commit: a crash report from
    # another PC names the commit, and only that build's file fits it.
    $pdb = Join-Path $repo 'target\release\beckon.pdb'
    if (Test-Path $pdb) {
        $symbols = Join-Path $env:LOCALAPPDATA 'Beckon\symbols'
        try {
            New-Item -ItemType Directory -Force $symbols | Out-Null
            Copy-Item $pdb (Join-Path $symbols "beckon-$((git rev-parse --short HEAD) -join '').pdb") -Force
            Get-ChildItem $symbols -Filter 'beckon-*.pdb' | Sort-Object LastWriteTime -Descending |
                Select-Object -Skip 5 | Remove-Item -Force -ErrorAction SilentlyContinue
        }
        catch { Warn "the symbol file was not kept: $_" }
    }
}
finally {
    Pop-Location
}

# ---------- 4. Back up settings ----------

Step 'Backing up your settings'
$settings = Join-Path $env:APPDATA 'Beckon'
$backups = Join-Path $env:LOCALAPPDATA 'Beckon\backups'
if (Test-Path $settings) {
    $backup = Join-Path $backups ('update-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
    New-Item -ItemType Directory -Force $backup | Out-Null
    Copy-Item (Join-Path $settings '*') $backup -Recurse -Force
    Ok $backup
    # Keep the 10 newest.
    Get-ChildItem $backups -Directory -Filter 'update-*' | Sort-Object Name -Descending |
        Select-Object -Skip 10 | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
}
else {
    Ok 'no settings yet, nothing to back up'
}

# ---------- 5. Install ----------

$installed = Test-Path $installedExe
$shellBefore = Get-ShellValue
$running = Get-Beckon
$wasShell = [bool]($running | Where-Object { $_.CommandLine -match '--shell' }) -or
            ($running -and -not (Get-Process explorer -ErrorAction SilentlyContinue))
if ($installed -and ((Get-FileHash $installedExe -Algorithm SHA256).Hash -eq $builtHash) -and $running) {
    Step 'Installing'
    Ok 'this build is already installed and running; nothing to do'
    Done 0
}

$mode = if ($installed) { '--update' } else { '--install' }
Step "Installing (beckon.exe $mode)$(if ($wasShell) { ', Beckon is your shell' })"
$t0 = Get-Date
# Wait for the installer only: Start-Process -Wait would also wait for the
# Beckon it starts.
$p = Start-Process -FilePath $built -ArgumentList $mode -PassThru
$null = $p.Handle  # keeps the exit code readable
$p.WaitForExit()
if ($p.ExitCode -ne 0) { Warn "beckon.exe $mode exited with code $($p.ExitCode); see the log below." }

# ---------- 6. Check ----------

Step 'Checking the result'
$problems = 0
if ((Test-Path $installedExe) -and ((Get-FileHash $installedExe -Algorithm SHA256).Hash -eq $builtHash)) {
    Ok "installed exe is the new build ($installedExe)"
}
else {
    Warn 'the installed exe is not the new build.'; $problems++
}

$now = Wait-Beckon 30
if (-not $now -and $wasShell) {
    Warn 'Beckon did not come back as the shell; starting it as the shell.'
    Start-Process -FilePath $installedExe -ArgumentList '--shell', '--session'
    $now = Wait-Beckon 15
}
elseif (-not $now) {
    Warn 'Beckon did not start; starting it.'
    Start-Process -FilePath $installedExe
    $now = Wait-Beckon 15
}
if ($now) { Ok "Beckon is running (pid $(@($now)[0].ProcessId))" } else { Warn 'Beckon is not running.'; $problems++ }

if ($wasShell) {
    if ($now | Where-Object { $_.CommandLine -match '--shell' }) { Ok 'Beckon is the shell again' }
    else { Warn 'Beckon is running, but not as the shell.'; $problems++ }
    $explorer = Get-Process explorer -ErrorAction SilentlyContinue | Where-Object { $_.StartTime -ge $t0 }
    if ($explorer) { Warn 'Explorer started during the update.'; $problems++ } else { Ok 'Explorer stayed closed' }
}
$shellAfter = Get-ShellValue
if ($shellAfter -eq $shellBefore) {
    Ok "Sign in to Beckon is $(if ($shellAfter -match 'beckon') { 'on' } else { 'off' }), as before"
}
else {
    Warn "the Winlogon Shell value changed from '$shellBefore' to '$shellAfter'."; $problems++
}

$log = Get-ChildItem (Join-Path $env:LOCALAPPDATA 'Beckon\logs') -Filter 'install.*.log' -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime | Select-Object -Last 1
if ($log) {
    $since = $t0.ToUniversalTime().AddSeconds(-2).ToString('yyyy-MM-ddTHH:mm:ss')
    $lines = Get-Content $log.FullName -Tail 200 | Where-Object { $_ -match '^\d{4}-\d\d-\d\dT' -and $_.Substring(0, 19) -ge $since }
    if ($lines) {
        Write-Host "`n   Install log ($($log.Name)):"
        $lines | ForEach-Object { Write-Host "   $_" }
    }
}

if ($problems) {
    Write-Host "`nUpdated to $commit with $problems problem(s) above." -ForegroundColor Yellow
    if ($wasShell) { Write-Host 'If the desktop is unusable: Ctrl+Win+Alt+E brings Explorer back (or Ctrl+Shift+Esc > Run new task > explorer).' }
    Done 1
}
Write-Host "`nBeckon is up to date: $commit" -ForegroundColor Green
Done 0
