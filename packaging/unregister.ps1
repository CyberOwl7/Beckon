# Removes Beckon's sparse package. Beckon keeps working; the bell then opens
# the Windows notification center. If register.ps1 had Windows trust a
# certificate for it, asks whether to remove that too (needs administrator rights).
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '_certificate.ps1')
Get-AppxPackage -Name 'Beckon' | Remove-AppxPackage
Write-Host 'Beckon package removed.'

Get-ChildItem Cert:\CurrentUser\My | Where-Object Subject -eq $subject |
    ForEach-Object { Remove-Item $_.PSPath -DeleteKey }
$trusted = { @(Get-ChildItem Cert:\LocalMachine\TrustedPeople | Where-Object Subject -eq $subject) }
if ((& $trusted) -and (Read-Host 'Windows still trusts the "Beckon Local" certificate. Remove it? (Y/n)') -notmatch '^(n|no)$') {
    Invoke-AsAdmin "Get-ChildItem Cert:\LocalMachine\TrustedPeople | Where-Object Subject -eq '$subject' | Remove-Item"
    if (& $trusted) { Write-Host 'The certificate is still there.' } else { Write-Host 'Certificate removed.' }
}
