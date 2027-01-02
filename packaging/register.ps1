<#
.SYNOPSIS
  One-time setup that lets Beckon read your notifications.

.DESCRIPTION
  Windows only lets apps with "package identity" read notifications. This
  registers a tiny sparse package that gives beckon.exe that identity; the exe
  itself stays where it is. Run it again after moving beckon.exe.

  Default: builds and signs the package with a self-signed certificate (needs
  the Windows SDK, which comes with the Rust MSVC build tools). Trusting the
  certificate asks for administrator rights. Its key is deleted as soon as the
  package is signed, so nobody can sign anything else with it; a later run makes
  a new one, and stops trusting the old one.

  -DevMode: registers without a certificate. Needs Developer Mode on
  (Settings > System > For developers).

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File packaging\register.ps1
#>
param(
    [string]$ExeDir = (Join-Path $PSScriptRoot '..\target\release'),
    [switch]$DevMode
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '_certificate.ps1')

$ExeDir = (Resolve-Path $ExeDir).Path
if (-not (Test-Path (Join-Path $ExeDir 'beckon.exe'))) {
    throw "beckon.exe not found in $ExeDir. Run 'cargo build --release' first, or pass -ExeDir."
}

$work = Join-Path $env:LOCALAPPDATA 'Beckon\package'
$content = Join-Path $work 'content'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $content 'Assets') | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'AppxManifest.xml') $content
Copy-Item (Join-Path $PSScriptRoot 'Assets\*') (Join-Path $content 'Assets')

if ($DevMode) {
    # Update in place (keeps notification access); replace only if that fails.
    $manifest = Join-Path $content 'AppxManifest.xml'
    try {
        Add-AppxPackage -Register $manifest -ExternalLocation $ExeDir -ForceApplicationShutdown -ErrorAction Stop
    }
    catch {
        Get-AppxPackage -Name 'Beckon' | Remove-AppxPackage
        Add-AppxPackage -Register $manifest -ExternalLocation $ExeDir
    }
}
else {
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    function Find-Tool($name) {
        Get-ChildItem $kits -Recurse -Filter $name -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -like '*\x64\*' } |
            Sort-Object FullName -Descending | Select-Object -First 1
    }
    $makeappx = Find-Tool 'makeappx.exe'
    $signtool = Find-Tool 'signtool.exe'
    if (-not $makeappx -or -not $signtool) {
        throw "Windows SDK tools (makeappx.exe, signtool.exe) not found under $kits. Install the Windows SDK, or turn on Developer Mode and run with -DevMode."
    }

    # Replace an earlier registration.
    Get-AppxPackage -Name 'Beckon' | Remove-AppxPackage

    $msix = Join-Path $work 'Beckon.msix'
    & $makeappx.FullName pack /d $content /p $msix /nv /o | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'makeappx failed' }

    function Remove-Keys {
        Get-ChildItem Cert:\CurrentUser\My | Where-Object Subject -eq $subject |
            ForEach-Object { Remove-Item $_.PSPath -DeleteKey }
    }
    # An earlier version of this script left its key here.
    Remove-Keys
    $cert = New-SelfSignedCertificate -Type Custom -Subject $subject -KeyUsage DigitalSignature `
        -FriendlyName 'Beckon local package' -CertStoreLocation Cert:\CurrentUser\My `
        -KeyExportPolicy NonExportable `
        -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}') `
        -NotAfter (Get-Date).AddYears(10)
    $public = [Convert]::ToBase64String($cert.RawData)
    try {
        & $signtool.FullName sign /fd SHA256 /sha1 $cert.Thumbprint $msix | Out-Host
        if ($LASTEXITCODE -ne 0) { throw 'signtool failed' }
    }
    finally { Remove-Keys }

    Write-Host 'Windows will ask for administrator rights to trust the Beckon certificate.'
    # The certificate (without its key) goes along in the command, so that no
    # file can be swapped before it is trusted.
    Invoke-AsAdmin @"
`$store = New-Object Security.Cryptography.X509Certificates.X509Store 'TrustedPeople', 'LocalMachine'
`$store.Open('ReadWrite')
foreach (`$old in @(`$store.Certificates | Where-Object Subject -eq '$subject')) { `$store.Remove(`$old) }
`$store.Add([Security.Cryptography.X509Certificates.X509Certificate2]::new([byte[]][Convert]::FromBase64String('$public')))
`$store.Close()
"@
    if (-not (Test-Path "Cert:\LocalMachine\TrustedPeople\$($cert.Thumbprint)")) {
        throw 'the certificate was not trusted, so Windows would refuse the package. Run this again and answer Yes, or turn on Developer Mode and use -DevMode.'
    }
    Add-AppxPackage -Path $msix -ExternalLocation $ExeDir
}

Write-Host ''
Write-Host 'Beckon is registered. Restart it (beckon --quit, then start beckon.exe again),'
Write-Host 'then click the bell and choose Allow.'
