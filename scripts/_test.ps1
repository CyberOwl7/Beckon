. (Join-Path $PSScriptRoot '_common.ps1')
Need-Cargo
Step 'Testing (cargo test)'
cargo test
if ($LASTEXITCODE -ne 0) { Fail 'the tests failed.' }
Ok 'all tests passed'
