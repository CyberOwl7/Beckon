# Removes Beckon's sparse package. Beckon keeps working; the bell then opens
# the Windows notification center. The certificate (if any) stays trusted;
# remove "Beckon Local" from certlm.msc > Trusted People to drop it too.
Get-AppxPackage -Name 'Beckon' | Remove-AppxPackage
Write-Host 'Beckon package removed.'
