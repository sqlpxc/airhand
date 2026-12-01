$ErrorActionPreference = 'Stop'
if (-not ('AirhandDisplayModes' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AirhandDisplayModes {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    public struct Device {
        public int cb;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string name;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string description;
        public int flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string id;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string key;
    }
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern bool EnumDisplayDevices(string device, uint index, ref Device info, uint flags);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern bool EnumDisplaySettingsEx(string name, int index, byte[] mode, uint flags);
    public static bool GetDevice(uint index, out Device device) {
        device = new Device();
        device.cb = Marshal.SizeOf(device);
        return EnumDisplayDevices(null, index, ref device, 0);
    }
    public static byte[] Mode() {
        var data = new byte[220];
        data[68] = 220;
        return data;
    }
}
'@
}
$results = @()
for ($i = 0; ; $i++) {
    $device = New-Object AirhandDisplayModes+Device
    $device.cb = [Runtime.InteropServices.Marshal]::SizeOf($device)
    if (-not [AirhandDisplayModes]::GetDevice($i, [ref]$device)) { break }
    if (($device.flags -band 1) -eq 0) { continue }
    $current = [AirhandDisplayModes]::Mode()
    if (-not [AirhandDisplayModes]::EnumDisplaySettingsEx($device.name, -1, $current, 0)) { continue }
    $width = [BitConverter]::ToInt32($current, 172)
    $height = [BitConverter]::ToInt32($current, 176)
    $rates = @()
    for ($j = 0; ; $j++) {
        $mode = [AirhandDisplayModes]::Mode()
        if (-not [AirhandDisplayModes]::EnumDisplaySettingsEx($device.name, $j, $mode, 0)) { break }
        if ([BitConverter]::ToInt32($mode, 172) -eq $width -and [BitConverter]::ToInt32($mode, 176) -eq $height) {
            $rates += [BitConverter]::ToInt32($mode, 184)
        }
    }
    $results += [pscustomobject]@{
        device = $device.name; adapter = $device.description; primary = [bool]($device.flags -band 4)
        width = $width; height = $height; currentHz = [BitConverter]::ToInt32($current, 184)
        supportedHzAtCurrentResolution = @($rates | Sort-Object -Unique)
    }
}
$results | ConvertTo-Json -Depth 4
