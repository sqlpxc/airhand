param([string]$OutputDirectory = '')
$ErrorActionPreference = 'Stop'
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $PSScriptRoot ('results-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) }
$exe = Join-Path $PSScriptRoot 'Airhand-120FPS-Diagnostic.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw 'Diagnostic executable is missing.' }
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$absolute = (Resolve-Path -LiteralPath $OutputDirectory).Path
Write-Host 'Running NVIDIA encode-only tests. GPU load will temporarily increase.'
Write-Host 'No installation or remote-service restart; no desktop images are saved.'
$process = Start-Process -FilePath $exe -ArgumentList @('--benchmark-nvidia-120', ('"' + $absolute + '"')) -WindowStyle Hidden -PassThru
$handle = $process.Handle
$process.WaitForExit()
$exitCode = $process.ExitCode
if ($exitCode -ne 0) { throw "Diagnostic failed ($exitCode). Inspect $absolute" }
$report = Get-Content -LiteralPath (Join-Path $absolute 'performance.json') -Raw | ConvertFrom-Json
if (@($report).Count -ne 20) { throw "Incomplete report: expected 20 cases. Inspect $absolute" }
$report | Select-Object test,codec,width,height,status,mean_encode_ms,mean_processing_ms | Format-Table -AutoSize
if (@($report | Where-Object status -ne 'PASS').Count -gt 0) { throw "Some cases failed. Inspect $absolute\performance.json" }
Write-Host "Finished. Raw results: $absolute\performance.json"
Write-Host 'These are host processing measurements, not end-to-end tablet FPS.'
