param([Parameter(Mandatory = $true)][string]$SourceDirectory)
$ErrorActionPreference = 'Stop'
$source = (Resolve-Path -LiteralPath $SourceDirectory).Path
$base = '27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd'
$patch = Join-Path $PSScriptRoot 'airhand-v0.4.1-nvidia.patch'
if (!(Test-Path -LiteralPath $patch)) { throw 'Patch file is missing.' }
$head = & git -C $source rev-parse HEAD
if ($LASTEXITCODE -ne 0 -or $head.Trim() -ne $base) {
    throw "Expected official v0.4.1 commit $base. Future versions require a reviewed port."
}
# Windows PowerShell 5 treats expected native stderr as a terminating error under Stop.
$savedPreference = $ErrorActionPreference
try {
    $ErrorActionPreference = 'Continue'
    & git -C $source apply --reverse --check -- $patch 2>$null
    $alreadyApplied = $LASTEXITCODE -eq 0
} finally { $ErrorActionPreference = $savedPreference }
if ($alreadyApplied) { Write-Host 'NVIDIA patch is already applied.'; exit 0 }
& git -C $source apply --check -- $patch
if ($LASTEXITCODE -ne 0) { throw 'Patch does not apply cleanly. Existing changes were preserved.' }
& git -C $source apply -- $patch
if ($LASTEXITCODE -ne 0) { throw 'Patch application failed.' }
Write-Host 'Applied the NVIDIA patch to official Airhand v0.4.1.'
