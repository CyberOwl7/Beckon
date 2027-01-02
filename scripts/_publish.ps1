<#
  Publishes a release of Beckon on GitHub: see "Publish release.cmd".

  Installed copies only accept a release that is signed with the key in
  %USERPROFILE%\.beckon\update-signing-key.json. The first run makes it, and
  puts its public half in packaging\update-key.txt, which is built into Beckon.
  KEEP A COPY OF IT somewhere safe, and never share it: without it, everyone
  has to install the next version by hand.

  Beckon also accepts a spare key. Publishing makes it once, next to the first:
  MOVE IT OFF THIS PC (a USB stick, a password manager). If the first key is ever
  lost or stolen, put the spare in its place, as update-signing-key.json, and
  publish: that release drops the old key and gets a new spare.

  A library with a known security problem stops it. -IgnoreProblems goes on
  anyway, for one that doesn't concern Beckon.

  Started with RepoDeck's Publish button it asks nothing: RepoDeck has asked for
  a second click by then, and the next version number is taken.
#>
param(
    [string]$Version,
    [switch]$DryRun,
    [switch]$Rehearse,
    [switch]$Yes,
    [switch]$IgnoreProblems
)
. (Join-Path $PSScriptRoot '_common.ps1')
. (Join-Path $PSScriptRoot '_audit.ps1')
if ($Rehearse -or $env:REPODECK_NO_PAUSE) { $Yes = $true }

$slug = 'CyberOwl7/Beckon'
$keyFile = Join-Path $HOME '.beckon/update-signing-key.json'
$spareFile = Join-Path $HOME '.beckon/update-signing-key-spare.json'
$publicFile = Join-Path $repo 'packaging/update-key.txt'
$dist = Join-Path $repo 'target/dist'

function Hex([byte[]]$bytes) { ([BitConverter]::ToString($bytes) -replace '-', '').ToLower() }
function Unhex([string]$hex) {
    $bytes = New-Object byte[] ($hex.Length / 2)
    for ($i = 0; $i -lt $bytes.Length; $i++) { $bytes[$i] = [Convert]::ToByte($hex.Substring($i * 2, 2), 16) }
    , $bytes
}
# Git may check files out with other line ends, and these must not get a BOM.
function Write-Text([string]$path, [string]$text) {
    [IO.File]::WriteAllText($path, $text, (New-Object Text.UTF8Encoding $false))
}
function Confirm-Step([string]$question) {
    if ($Yes) { return $true }
    (Read-Host "$question (y/N)") -match '^(y|yes)$'
}

# ---------- The signing key ----------

function New-Key([string]$file, [string]$about) {
    $ec = [Security.Cryptography.ECDsa]::Create([Security.Cryptography.ECCurve]::CreateFromFriendlyName('nistP256'))
    $p = $ec.ExportParameters($true)
    New-Item -ItemType Directory -Force (Split-Path $file) | Out-Null
    Write-Text $file (@{
            about = $about
            d = Hex $p.D; x = Hex $p.Q.X; y = Hex $p.Q.Y
        } | ConvertTo-Json)
}
function Read-Key([string]$file) {
    $k = Get-Content $file -Raw | ConvertFrom-Json
    $p = New-Object Security.Cryptography.ECParameters
    $p.Curve = [Security.Cryptography.ECCurve]::CreateFromFriendlyName('nistP256')
    $q = New-Object Security.Cryptography.ECPoint
    $q.X = Unhex $k.x
    $q.Y = Unhex $k.y
    $p.Q = $q
    $p.D = Unhex $k.d
    @{ Public = $k.x + $k.y; Ec = [Security.Cryptography.ECDsa]::Create($p) }
}
# The keys built into Beckon, each a line of 128 hex digits: the one in use,
# then the spare. None before the first release.
function Get-PublicKeys {
    Get-Content $publicFile | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '^[0-9a-f]{128}$' }
}
# What packaging\update-key.txt should hold for a release signed with $public.
# Makes the spare key if there is none that belongs to it.
function Get-KeyList([string]$public, [string[]]$known) {
    $spare = if ($known -and $known[0] -eq $public) { $known | Select-Object -Skip 1 -First 1 }
    if (-not $spare) {
        # One made before, for a release that then wasn't published, still counts.
        $left = if (Test-Path $spareFile) { (Read-Key $spareFile).Public }
        if (-not $left -or $left -eq $public -or $known -contains $left) {
            New-Key $spareFile "The spare key for Beckon's releases. Keep it off the PC that publishes, and never share it."
            $left = (Read-Key $spareFile).Public
        }
        $spare = $left
    }
    $public, $spare
}
# Signs "Beckon <version> <SHA-256>". Keep in step with signed_text in src/update.rs.
function Get-Signature($key, [string]$file, [string]$version) {
    $hash = (Get-FileHash $file -Algorithm SHA256).Hash.ToLower()
    $text = [Text.Encoding]::UTF8.GetBytes("Beckon $version $hash")
    $digest = [Security.Cryptography.SHA256]::Create().ComputeHash($text)
    $signature = $key.Ec.SignHash($digest)
    if (-not $key.Ec.VerifyHash($digest, $signature)) { Fail 'the signature does not verify.' }
    Hex $signature
}

# ---------- Versions ----------

function Get-ManifestVersion { [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "([^"]+)"').Groups[1].Value }
function Set-Version([string]$version) {
    $toml = [IO.File]::ReadAllText((Join-Path $repo 'Cargo.toml'))
    Write-Text (Join-Path $repo 'Cargo.toml') ([regex]'(?m)^version = "[^"]+"').Replace($toml, "version = `"$version`"", 1)
    $lock = [IO.File]::ReadAllText((Join-Path $repo 'Cargo.lock'))
    Write-Text (Join-Path $repo 'Cargo.lock') ([regex]'(name = "beckon"\r?\nversion = )"[^"]+"').Replace($lock, "`${1}`"$version`"", 1)
}

# ---------- 1. Checks ----------

Step 'Checking'
Need-Cargo
if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Fail 'git was not found.' }
if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
    $gh = Join-Path "$env:ProgramFiles" 'GitHub CLI'
    if (-not (Test-Path (Join-Path $gh 'gh.exe'))) { Fail 'the GitHub CLI (gh) was not found. Install it with: winget install GitHub.cli' }
    $env:PATH = "$gh;$env:PATH"
}
$visibility = Quiet gh @('api', "repos/$slug", '--jq', '.visibility')
if ($LASTEXITCODE -ne 0) { Fail "gh can't open $slug. Sign in with: gh auth login" }
if ($visibility -ne 'public') { Warn "$slug is $visibility, so nobody's Beckon can download the release until it is public." }

if (git status --porcelain --untracked-files=no) { Fail 'the repository has uncommitted changes. Commit or stash them first.' }
$branch = Quiet git @('symbolic-ref', '--short', '-q', 'HEAD')
if ($branch -and $branch -ne 'main') { Fail "this is the branch $branch. Releases are made from main: git checkout main" }

# GitHub's tags win: a tag that was moved there would stop the fetch otherwise.
git fetch --quiet --force origin main --tags
if ($LASTEXITCODE -ne 0) { Fail 'could not get the latest main from GitHub.' }
Quiet git @('merge-base', '--is-ancestor', 'HEAD', 'origin/main') | Out-Null
if ($LASTEXITCODE -ne 0) { Fail 'this copy has commits that are not on GitHub. Push them first, or check out main as it is on GitHub.' }
if (-not $DryRun) {
    # A clone that update.cmd used isn't on a branch: it stays like that.
    if ($branch) { git merge --quiet --ff-only origin/main } else { git checkout --quiet --detach origin/main }
    if ($LASTEXITCODE -ne 0) { Fail 'could not move to the latest main.' }
}
$source = if ($DryRun) { 'origin/main' } else { 'HEAD' }
Ok "latest main: $((git log -1 --format='%h %s' $source) -join '')"

$tags = @(git tag --list 'v*' | Where-Object { $_ -match '^v\d+\.\d+\.\d+$' } | Sort-Object { [version]$_.Substring(1) })
$newest = if ($tags) { $tags[-1] } else { $null }
$here = @(git tag --points-at $source | Where-Object { $tags -contains $_ }) | Select-Object -Last 1

$finish = $false
if ($here) {
    # This code has its tag: is the release there and complete?
    $state = Quiet gh @('release', 'view', $here, '--repo', $slug, '--json', 'isDraft,assets', '--jq', '[.isDraft, (.assets | length)] | @csv')
    if ($LASTEXITCODE -eq 0 -and $state -eq 'false,2') {
        Ok "main is already released as $here. There is nothing new to publish."
        exit 0
    }
    Warn "$here was started but never finished: finishing it."
    $finish = $true
    $Version = $here.Substring(1)
}

if (-not $finish) {
    $lock = Join-Path $repo 'Cargo.lock'
    try {
        $problems = @(Find-LibraryProblems $lock)
        foreach ($p in $problems) { Warn "$($p.Where): $($p.Text) (https://osv.dev/$($p.Id))" }
        if (-not @($problems | Where-Object Serious)) { Ok 'no library has a known security hole' }
        elseif ($IgnoreProblems) { Warn 'Going on anyway, as you asked.' }
    }
    catch {
        $problems = @()
        Warn "could not check the libraries for known security problems: $($_.Exception.Message)"
    }
    if (-not $IgnoreProblems -and @($problems | Where-Object Serious)) {
        Fail 'a library in Beckon has a known security problem (see above). Update it first, or add -IgnoreProblems if it does not concern Beckon.'
    }
}

# ---------- 2. The version ----------

if (-not $finish) {
    $current = [version](Get-ManifestVersion)
    if ($newest -and [version]$newest.Substring(1) -gt $current) { $current = [version]$newest.Substring(1) }
    $next = "$($current.Major).$($current.Minor).$($current.Build + 1)"
    if (-not $Version) {
        Write-Host "   Newest release: $(if ($newest) { $newest } else { 'none yet' })"
        $Version = if ($Yes -or $DryRun) { $next } else { Read-Host "   Version to release [$next]" }
        if (-not $Version) { $Version = $next }
    }
    $Version = $Version.Trim().TrimStart('v')
    if ($Version -notmatch '^\d+\.\d+\.\d+$') { Fail "'$Version' is not a version like $next." }
    if ([version]$Version -le $current) { Fail "$Version is not newer than $current, so nobody would get it. The next one is $next." }
}
$tag = "v$Version"

# ---------- 3. The key ----------

$known = @(Get-PublicKeys)
if (-not (Test-Path $keyFile)) {
    if ($known) {
        Fail "the signing key is missing: $keyFile. Put your copy of it there, or the spare key. (Without it, Beckon won't accept the release.)"
    }
    if ($DryRun) { Ok "would make the signing key: $keyFile" }
    else {
        New-Key $keyFile "Signs Beckon's releases. Keep a copy somewhere safe and never share it."
        Warn "Made the key that signs Beckon's releases: $keyFile"
        Warn 'Copy it to a safe place now (a password manager, for example), and never share it.'
        Warn 'Without it, everyone has to install the next version by hand.'
    }
}
# Until a release has the public half, the key may be new: say so again at the end.
$newKey = -not $known
$key = $null
if (Test-Path $keyFile) {
    $key = Read-Key $keyFile
    if ($known -and $known -notcontains $key.Public) { Fail "$keyFile is not the key that Beckon checks releases with (packaging\update-key.txt)." }
    if ($known -and $known[0] -ne $key.Public) {
        Warn 'this is the spare key. The release drops the key before it and gets a new spare.'
    }
    else { Ok 'signing key' }
    if ($known.Count -lt 2 -and ($DryRun -or $Rehearse)) { Ok "publishing would make a spare key: $spareFile" }
}

if ($DryRun) {
    Step 'Dry run'
    Ok "would test, build and sign $tag, push it to main and publish it on $slug. Nothing was changed."
    exit 0
}
if (-not (Confirm-Step "`nPublish Beckon $tag for everyone?")) {
    Write-Host 'Stopped. Nothing was published.'
    exit 0
}

# ---------- 4. Test, commit, build, sign ----------

$before = (git rev-parse HEAD) -join ''
function Undo([string]$why) {
    # Nothing was pushed: back to the code as it was. It was clean before.
    if (-not $finish) { git reset --quiet --hard $before }
    Fail "$why Nothing was published."
}

Step 'Testing'
cargo test
if ($LASTEXITCODE -ne 0) { Undo 'the tests failed.' }

if (-not $finish) {
    Set-Version $Version
    # A rehearsal makes no spare: it would be another one than the published.
    $keys = if ($Rehearse) { @($key.Public) + $known | Select-Object -Unique } else { Get-KeyList $key.Public $known }
    Write-Text $publicFile ("The public halves of the keys that sign Beckon's releases (x and y, ECDSA P-256): the one in use, then the spare.`n" + (@($keys) -join "`n") + "`n")
    git commit --quiet -m "Release $tag" -- Cargo.toml Cargo.lock packaging/update-key.txt
    if ($LASTEXITCODE -ne 0) { Undo 'could not commit the version.' }
}

Step "Building $tag"
# In a folder of its own, and without this PC's folder names in the program.
# These replace the flags in .cargo/config.toml, so its C runtime is here too.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
$flags = @('-Ctarget-feature=+crt-static', "--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$repo=beckon")
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
cargo build --release --locked --target-dir target/publish
$ok = $LASTEXITCODE -eq 0
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
if (-not $ok) { Undo 'the build failed.' }

New-Item -ItemType Directory -Force $dist | Out-Null
$exe = Join-Path $dist 'beckon.exe'
Copy-Item 'target/publish/release/beckon.exe' $exe -Force
# PowerShell only waits for a windowed program that is piped right here (so not through Quiet).
$said = (& $exe --version | Out-String).Trim()
if ($said -notmatch "^Beckon $([regex]::Escape($Version)) \(" -or $said -match '\+changes') { Undo "the built program says '$said', not $Version." }
$ascii = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($exe))
if ($ascii.IndexOf('VCRUNTIME140.dll', [StringComparison]::OrdinalIgnoreCase) -ge 0) { Undo 'the program needs VCRUNTIME140.dll, which not every PC has.' }
if ($ascii.IndexOf($HOME, [StringComparison]::OrdinalIgnoreCase) -ge 0) { Warn "the program has the path $HOME in it." }
$signature = Get-Signature $key $exe $Version
Write-Text "$exe.sig" "$signature`n"
Ok "$said, signed"

# The symbols turn the addresses in a crash report back into lines of code.
$pdb = 'target/publish/release/beckon.pdb'
if ((Test-Path $pdb) -and $env:LOCALAPPDATA) {
    $symbols = Join-Path $env:LOCALAPPDATA 'Beckon\releases'
    New-Item -ItemType Directory -Force $symbols | Out-Null
    Copy-Item $pdb (Join-Path $symbols "beckon-$tag.pdb") -Force
    Ok "symbols kept: $symbols"
}

if ($Rehearse) {
    # Nothing was tagged or pushed: only the local version commit goes.
    if (-not $finish) { git reset --quiet --hard $before }
    Step 'Rehearsal'
    Ok "$tag passes its tests, builds and is signed. Nothing was published: Publish release does that."
    exit 0
}

# ---------- 5. Publish ----------

Step "Publishing $tag"
if (-not $finish) {
    git tag -a $tag -m "Beckon $tag"
    if ($LASTEXITCODE -ne 0) { Undo "could not make the tag $tag." }
    git push --atomic origin HEAD:main "refs/tags/$tag"
    if ($LASTEXITCODE -ne 0) {
        git tag -d $tag | Out-Null
        Undo 'could not push to GitHub (see above).'
    }
}
$again = 'Run Publish release again to finish it.'
# A draft first: nobody updates to it before both files are there.
Quiet gh @('release', 'view', $tag, '--repo', $slug) | Out-Null
if ($LASTEXITCODE -ne 0) {
    gh release create $tag --repo $slug --verify-tag --draft --title "Beckon $Version" --generate-notes
    if ($LASTEXITCODE -ne 0) { Fail "could not create the release. $again" }
}
gh release upload $tag $exe "$exe.sig" --repo $slug --clobber
if ($LASTEXITCODE -ne 0) { Fail "could not upload the files. $again" }
gh release edit $tag --repo $slug --draft=false --latest
if ($LASTEXITCODE -ne 0) { Fail "could not publish the release. $again" }
Write-Host "`nPublished: https://github.com/$slug/releases/tag/$tag" -ForegroundColor Green
if (Test-Path $spareFile) {
    Warn "Move the spare key off this PC (a USB stick, a password manager): $spareFile"
    Warn 'If the signing key is ever lost or stolen, the spare is what still reaches everyone.'
}
if ($newKey) { Warn "Keep a copy of $keyFile somewhere safe. Without it, everyone has to install the next version by hand." }
