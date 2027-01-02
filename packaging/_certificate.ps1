# Shared by register.ps1 and unregister.ps1 (dot-sourced).
$subject = 'CN=Beckon Local'

# Runs a few lines of PowerShell with administrator rights and waits for them.
function Invoke-AsAdmin([string]$script) {
    $powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
    Start-Process $powershell -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList '-NoProfile', '-EncodedCommand', $encoded
}
