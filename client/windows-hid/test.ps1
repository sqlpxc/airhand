# Driver-free IPC regression. Never enables a device or invokes installation.
$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSHOME 'Modules\Microsoft.PowerShell.Utility\Microsoft.PowerShell.Utility.psd1')
$exe = Join-Path $PSScriptRoot 'publish\airhand-hid.exe'
if (!(Test-Path $exe)) { throw 'Run build.ps1 first.' }
$cases = @(
    @{ lines = @('{"op":"probe"}', '{"op":"disable"}'); states = @('probe', 'off'); exit = 0 },
    @{ lines = @('{"op":"input","event":{"type":"mouseButton","button":"left","down":true}}', '{"op":"disable"}'); states = @('failed', 'off'); exit = 0 },
    @{ lines = @('{"op":"unknown"}', '{"op":"release"}'); states = @('failed', 'off'); exit = 0 },
    @{ lines = @('{', '{}', '{"op":"disable"}'); states = @('failed', 'failed', 'off'); exit = 0 },
    @{ lines = @(('x' * 4097)); states = @(); exit = 2 }
)
$checks = 0
foreach ($case in $cases) {
    $process = New-Object Diagnostics.Process
    $process.StartInfo = New-Object Diagnostics.ProcessStartInfo
    $process.StartInfo.FileName = $exe
    $process.StartInfo.Arguments = '--stdio-v1'
    $process.StartInfo.UseShellExecute = $false
    $process.StartInfo.CreateNoWindow = $true
    $process.StartInfo.RedirectStandardInput = $true
    $process.StartInfo.RedirectStandardOutput = $true
    try {
        [void]$process.Start()
        $read = $process.StandardOutput.ReadLineAsync()
        if (!$read.Wait(15000)) { throw 'HID greeting timed out' }
        $greeting = $read.Result | ConvertFrom-Json
        if ($greeting.version -ne 1 -or $greeting.state -ne 'ready') { throw 'Invalid HID greeting' }
        $checks++
        for ($i = 0; $i -lt $case.lines.Count; $i++) {
            $process.StandardInput.WriteLine($case.lines[$i])
            if ($i -ge $case.states.Count) { continue }
            $read = $process.StandardOutput.ReadLineAsync()
            if (!$read.Wait(15000)) { throw "HID request $i timed out" }
            $reply = $read.Result | ConvertFrom-Json
            if ($reply.version -ne 1) { throw 'Invalid reply version' }
            $expected = $case.states[$i]
            if ($expected -eq 'probe') {
                if ($reply.state -notin @('off', 'missing', 'adminRequired')) { throw "Read-only probe failed: $($read.Result)" }
            } elseif ($reply.state -ne $expected) { throw "Expected $expected, got $($read.Result)" }
            if ($reply.state -eq 'failed' -and !$reply.detail) { throw 'Failure must include a diagnostic' }
            $checks++
        }
        $process.StandardInput.Close()
        if (!$process.WaitForExit(15000) -or $process.ExitCode -ne $case.exit) { throw 'Unexpected HID process exit' }
        $checks++
    } finally {
        if ($process.Id -and !$process.HasExited) { $process.Kill(); $process.WaitForExit() }
        $process.Dispose()
    }
}
foreach ($file in @('HIDMaestro.LICENSE.txt', 'THIRD-PARTY-NOTICES.txt', 'CsWinRT-LICENSE.txt', 'Windows-SDK-LICENSE.rtf', 'dotnet-LICENSE.TXT', 'dotnet-THIRD-PARTY-NOTICES.TXT', 'README.md')) {
    if (!(Test-Path (Join-Path $PSScriptRoot "publish\licenses\$file"))) { throw "Missing distribution notice: $file" }
    $checks++
}
Write-Output "HID driver-free checks passed: $checks"
