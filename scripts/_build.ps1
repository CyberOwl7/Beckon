. (Join-Path $PSScriptRoot '_common.ps1')
Need-Cargo

$branch = Quiet git @('symbolic-ref', '--short', '-q', 'HEAD')
if ($branch) {
    Step "Getting the latest $branch from GitHub"
    git pull --ff-only origin $branch
    if ($LASTEXITCODE -ne 0) { Warn 'That did not work (see above). Building the copy here, which may not be the latest.' }
}
Step 'Building (cargo build --release)'
cargo build --release
if ($LASTEXITCODE -ne 0) { Fail 'the build failed.' }
Ok "built $(Join-Path $repo 'target\release\beckon.exe')"
