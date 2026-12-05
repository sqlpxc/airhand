$ErrorActionPreference = 'Stop'
# Cargo may inherit PowerShell 7's PSModulePath when it launches Windows
# PowerShell 5.1; load the built-in modules from that interpreter explicitly.
Import-Module (Join-Path $PSHOME 'Modules\Microsoft.PowerShell.Utility\Microsoft.PowerShell.Utility.psd1')
Import-Module (Join-Path $PSHOME 'Modules\Microsoft.PowerShell.Archive\Microsoft.PowerShell.Archive.psd1')
$env:DOTNET_GENERATE_ASPNET_CERTIFICATE = 'false'
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$vendor = Join-Path $PSScriptRoot 'vendor'
$manifest = Get-Content (Join-Path $PSScriptRoot 'sdk.json') -Raw | ConvertFrom-Json
$valid = Test-Path $vendor
foreach ($entry in $manifest.files.PSObject.Properties) {
    $file = Join-Path $vendor $entry.Name
    if (!(Test-Path $file) -or (Get-FileHash $file -Algorithm SHA256).Hash -ne $entry.Value) { $valid = $false }
}
if (!$valid) {
    $download = Join-Path $PSScriptRoot 'obj\sdk.zip'
    New-Item -ItemType Directory -Force (Split-Path $download) | Out-Null
    Invoke-WebRequest 'https://github.com/hifihedgehog/HIDMaestro/releases/download/v2.4.2/HIDMaestro-v2.4.2.zip' -UseBasicParsing -OutFile $download
    if ((Get-FileHash $download -Algorithm SHA256).Hash -ne $manifest.archive_sha256) { throw 'HIDMaestro archive hash mismatch' }
    $expanded = Join-Path $PSScriptRoot 'obj\sdk'
    Expand-Archive -LiteralPath $download -DestinationPath $expanded -Force
    New-Item -ItemType Directory -Force $vendor | Out-Null
    foreach ($entry in $manifest.files.PSObject.Properties) {
        $source = @(Get-ChildItem $expanded -Recurse -File -Filter $entry.Name | Where-Object { (Get-FileHash $_.FullName -Algorithm SHA256).Hash -eq $entry.Value })
        if ($source.Count -eq 0) { throw "Pinned SDK file missing: $($entry.Name)" }
        Copy-Item -LiteralPath $source[0].FullName -Destination (Join-Path $vendor $entry.Name) -Force
    }
}
foreach ($name in @('HIDMaestro.LICENSE.txt', 'THIRD-PARTY-NOTICES.txt')) {
    if ((Get-FileHash (Join-Path $PSScriptRoot "licenses\$name") -Algorithm SHA256).Hash -ne $manifest.files.$name) {
        throw "Update the tracked upstream notice when changing the SDK: $name"
    }
}
$output = Join-Path $PSScriptRoot 'publish'
& dotnet publish (Join-Path $PSScriptRoot 'Airhand.Hid.csproj') -c Release -r win-x64 --self-contained true -o $output -p:DebugType=None -p:DebugSymbols=false
if ($LASTEXITCODE -ne 0) { throw 'Building airhand-hid failed; install the .NET 10 SDK.' }
