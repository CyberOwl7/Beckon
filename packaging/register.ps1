<#
.SYNOPSIS
  One-time setup that lets Beckon read your notifications.

.DESCRIPTION
  Windows only lets apps with "package identity" read notifications. This
  registers a tiny sparse package that gives beckon.exe that identity; the exe
  itself stays where it is. Run it again after moving beckon.exe.

  Default: builds and signs the package with a self-signed certificate (needs
  the Windows SDK, which comes with the Rust MSVC build tools). Trusting the
  certificate asks for administrator rights once.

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

    $subject = 'CN=Beckon Local'
    $cert = Get-ChildItem Cert:\CurrentUser\My |
        Where-Object { $_.Subject -eq $subject -and $_.HasPrivateKey -and $_.NotAfter -gt (Get-Date) } |
        Select-Object -First 1
    if (-not $cert) {
        $cert = New-SelfSignedCertificate -Type Custom -Subject $subject -KeyUsage DigitalSignature `
            -FriendlyName 'Beckon local package' -CertStoreLocation Cert:\CurrentUser\My `
            -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}') `
            -NotAfter (Get-Date).AddYears(10)
    }
    & $signtool.FullName sign /fd SHA256 /sha1 $cert.Thumbprint $msix | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'signtool failed' }

    $trusted = Get-ChildItem Cert:\LocalMachine\TrustedPeople | Where-Object Thumbprint -eq $cert.Thumbprint
    if (-not $trusted) {
        $cer = Join-Path $work 'Beckon.cer'
        Export-Certificate -Cert $cert -FilePath $cer | Out-Null
        Write-Host 'Windows will ask for administrator rights to trust the Beckon certificate.'
        Start-Process powershell -Verb RunAs -Wait -ArgumentList @(
            '-NoProfile', '-Command',
            "Import-Certificate -FilePath '$cer' -CertStoreLocation Cert:\LocalMachine\TrustedPeople | Out-Null"
        )
    }
    Add-AppxPackage -Path $msix -ExternalLocation $ExeDir
}

Write-Host ''
Write-Host 'Beckon is registered. Restart it (beckon --quit, then start beckon.exe again),'
Write-Host 'then click the bell and choose Allow.'
