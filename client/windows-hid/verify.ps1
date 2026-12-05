# Interactive, elevated integration test. Sends real mouse input only inside its
# own test window. Not part of normal builds or unattended unit tests.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System.Runtime.InteropServices;
public static class HidVerifyNative {
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
}
'@
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (!(New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run as administrator.' }
$before = [Windows.Forms.Cursor]::Position
$form = New-Object Windows.Forms.Form
$form.Text = 'Airhand HID input verification'
$form.Size = New-Object Drawing.Size(800, 600)
$form.StartPosition = 'Manual'
$primary = [Windows.Forms.Screen]::PrimaryScreen.Bounds
$form.Location = New-Object Drawing.Point(($primary.Left + ($primary.Width - 800)/2), ($primary.Top + ($primary.Height - 600)/2))
$form.TopMost = $true
$form.Show()
$form.Activate()
[Windows.Forms.Application]::DoEvents()
$process = New-Object Diagnostics.Process
$process.StartInfo = New-Object Diagnostics.ProcessStartInfo
$process.StartInfo.FileName = Join-Path $PSScriptRoot 'publish\airhand-hid.exe'
$process.StartInfo.Arguments = '--stdio-v1'
$process.StartInfo.UseShellExecute = $false
$process.StartInfo.CreateNoWindow = $true
$process.StartInfo.RedirectStandardInput = $true
$process.StartInfo.RedirectStandardOutput = $true
$report = [ordered]@{}
try {
    [void]$process.Start()
    $greeting = $process.StandardOutput.ReadLine() | ConvertFrom-Json
    if ($greeting.version -ne 1) { throw 'Wrong IPC version' }
    $requests = @(
        @{op='probe'}, @{op='enable'},
        @{op='input';event=@{type='mouseMove';x=0.5;y=0.5}},
        @{op='input';event=@{type='mouseButton';button='left';down=$true}},
        @{op='input';event=@{type='mouseDelta';dx=20;dy=10}},
        @{op='input';event=@{type='mouseMove';x=0.5;y=0.5}},
        @{op='release'}, @{op='disable'}
    )
    for ($i = 0; $i -lt $requests.Count; $i++) {
        $process.StandardInput.WriteLine(($requests[$i] | ConvertTo-Json -Compress -Depth 4))
        $replyTask = $process.StandardOutput.ReadLineAsync()
        $deadline = [DateTime]::UtcNow.AddSeconds(25)
        while (!$replyTask.IsCompleted -and [DateTime]::UtcNow -lt $deadline) {
            [Windows.Forms.Application]::DoEvents()
            Start-Sleep -Milliseconds 10
        }
        if (!$replyTask.IsCompleted) { throw "IPC request $i timed out" }
        $reply = $replyTask.Result | ConvertFrom-Json
        $expected = if ($i -eq 0 -or $i -eq 7) { 'off' } else { 'on' }
        if ($reply.state -ne $expected) { throw "Request $i failed: $($reply | ConvertTo-Json -Compress)" }
        [Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 100
        $point = [Windows.Forms.Cursor]::Position
        if ($i -eq 2) {
            $bounds = [Windows.Forms.Screen]::PrimaryScreen.Bounds
            if ([Math]::Abs($point.X - ($bounds.Width - 1)/2) -gt 3 -or [Math]::Abs($point.Y - ($bounds.Height - 1)/2) -gt 3) { throw "Absolute mapping failed: $point" }
            if (!$form.RectangleToScreen($form.ClientRectangle).Contains($point)) { throw 'Refusing to click outside the verification window' }
            $report.absolutePosition = "$point"
        }
        if ($i -ge 3 -and $i -le 5) {
            if ($i -eq 3) { Start-Sleep -Milliseconds 2500 }
            if (([HidVerifyNative]::GetAsyncKeyState(1) -band 0x8000) -eq 0) { throw "Held button lost at step $i" }
            $report["heldAtStep$i"] = $true
        }
        if ($i -eq 6 -and ([HidVerifyNative]::GetAsyncKeyState(1) -band 0x8000) -ne 0) { throw 'Release did not release left button' }
    }
    # Consumer death with a held button must release it at the driver boundary.
    foreach ($request in @(@{op='enable'}, @{op='input';event=@{type='mouseButton';button='left';down=$true}})) {
        $process.StandardInput.WriteLine(($request | ConvertTo-Json -Compress -Depth 4))
        $reply = $process.StandardOutput.ReadLine() | ConvertFrom-Json
        if ($reply.state -ne 'on') { throw 'Crash-release setup failed' }
    }
    $process.Kill()
    $process.WaitForExit()
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    while (([HidVerifyNative]::GetAsyncKeyState(1) -band 0x8000) -ne 0 -and [DateTime]::UtcNow -lt $deadline) {
        [Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 50
    }
    if (([HidVerifyNative]::GetAsyncKeyState(1) -band 0x8000) -ne 0) { throw 'Driver did not release on consumer exit' }
    $report.crashRelease = $true
    $report.passed = $true
} catch {
    $report.passed = $false
    $report.error = $_.Exception.Message
} finally {
    if ($process.Id -and !$process.HasExited) { $process.Kill(); $process.WaitForExit() }
    $process.Dispose()
    [Windows.Forms.Cursor]::Position = $before
    $form.Close()
    $form.Dispose()
    $report | ConvertTo-Json | Set-Content (Join-Path $PSScriptRoot 'obj\live-result.json') -Encoding UTF8
}
if (!$report.passed) { throw $report.error }
$report | ConvertTo-Json
