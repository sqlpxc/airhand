param(
    [Parameter(Mandatory = $true)][string]$SourceDirectory,
    [string]$Relay = '39.105.40.56:4433',
    [string]$RelayFingerprint = '5c1e5ad85089bfa938b8b7f5008076c42ad6dfe3aee5e623300ef93d0efa8fbe'
)
$ErrorActionPreference = 'Stop'
$source = (Resolve-Path -LiteralPath $SourceDirectory).Path
foreach ($tool in @('git', 'bun', 'node', 'npm', 'cargo', 'cmake', 'cl')) {
    if (!(Get-Command $tool -ErrorAction SilentlyContinue)) { throw "Required tool is missing: $tool" }
}
# Run in Visual Studio Developer PowerShell configured for x64 so CMake can use MSVC.
# Separate process: Apply-Patch uses exit when the patch is already present.
& powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'Apply-Patch.ps1') -SourceDirectory $source
if ($LASTEXITCODE -ne 0) { throw 'Could not apply the patch.' }
$names = @('RUSTUP_TOOLCHAIN', 'AIRHAND_ENCODER_VENDOR', 'AIRHAND_SERVER', 'AIRHAND_SERVER_FP', 'AIRHAND_UPDATE_REPO')
$before = @{}
foreach ($name in $names) { $before[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
try {
    $env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-msvc'
    $env:AIRHAND_ENCODER_VENDOR = 'nvidia'
    $env:AIRHAND_SERVER = $Relay
    $env:AIRHAND_SERVER_FP = $RelayFingerprint
    $env:AIRHAND_UPDATE_REPO = ''
    Push-Location (Join-Path $source 'client')
    try {
        & bun install --frozen-lockfile
        if ($LASTEXITCODE -ne 0) { throw 'Project dependency installation failed.' }
        & bun run test
        if ($LASTEXITCODE -ne 0) { throw 'Frontend checks failed.' }
        & bun run tauri build --bundles nsis
        if ($LASTEXITCODE -ne 0) { throw 'Windows package build failed.' }
        Write-Host "Installer directory: $source\client\src-tauri\target\release\bundle\nsis"
    } finally { Pop-Location }
} finally {
    foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $before[$name], 'Process') }
}
