using System.Diagnostics;
using System.Reflection;
using System.Security.Principal;
using System.Text.Json;
using HIDMaestro;

// Private, versioned JSON-lines IPC over inherited pipes. No listening port and no
// arbitrary executable, profile, driver path or command supplied by the controller.
internal static class Program {
    internal static bool Administrator {
        get {
            using var identity = WindowsIdentity.GetCurrent();
            return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator);
        }
    }

    internal static bool Installed() {
        // Read-only checks from the pinned SDK. CreateController otherwise may
        // upgrade or repair either driver package without an InstallDriver call.
        // No HMContext here: its constructor can stage deployment resources.
        var sdk = typeof(HMContext).Assembly;
        var deploy = sdk.GetType("HIDMaestro.Internal.DriverDeploy", true)!;
        var builder = sdk.GetType("HIDMaestro.Internal.DriverBuilder", true)!;
        bool both = (bool)builder.GetMethod("DriverStoreHasBothPackages", BindingFlags.NonPublic | BindingFlags.Static)!.Invoke(null, null)!;
        var older = (System.Collections.ICollection)deploy.GetMethod("OlderThanBuild", BindingFlags.NonPublic | BindingFlags.Static)!.Invoke(null, null)!;
        return both && older.Count == 0;
    }

    private static int Main(string[] args) {
        if (args is ["--install-driver"]) {
            try {
                if (!Administrator) return 2;
                using var setup = new HMContext(HMBackend.Umdf2);
                setup.InstallDriver();
                return setup.IsDriverInstalled ? 0 : 3;
            } catch { return 1; }
        }
        if (args is not ["--stdio-v1"]) return 2;
        Mouse? mouse = null;
        // Consumer exit releases reports at the driver too. EOF/parent death must
        // dispose devices; an input-idle timer would break intentional long holds.
        Console.Out.WriteLine("{\"version\":1,\"state\":\"ready\"}");
        Console.Out.Flush();
        try {
            while (Console.ReadLine() is { } line) {
                if (line.Length > 4096) return 2;
                string state = mouse == null ? "off" : "on";
                string? detail = null;
                try {
                    using var json = JsonDocument.Parse(line);
                    var request = json.RootElement;
                    switch (request.GetProperty("op").GetString()) {
                        case "probe":
                            state = Installed() ? (Administrator ? "off" : "adminRequired") : "missing";
                            break;
                        case "install":
                            if (mouse != null) throw new InvalidOperationException("Disable HID before installation.");
                            if (Administrator) {
                                using var setup = new HMContext(HMBackend.Umdf2);
                                setup.InstallDriver();
                            } else {
                                using var installer = Process.Start(new ProcessStartInfo(Environment.ProcessPath!, "--install-driver") {
                                    UseShellExecute = true, Verb = "runas", WindowStyle = ProcessWindowStyle.Hidden
                                }) ?? throw new InvalidOperationException("Could not start the driver installer.");
                                if (!installer.WaitForExit(120_000)) throw new TimeoutException("Driver installation is still running; check the host computer.");
                                if (installer.ExitCode != 0) throw new InvalidOperationException($"Driver installation failed ({installer.ExitCode}). Check the host computer's UAC and signing policy.");
                            }
                            if (!Installed()) throw new InvalidOperationException("HIDMaestro driver package was not found after installation.");
                            state = Administrator ? "off" : "adminRequired";
                            break;
                        case "enable":
                            if (!Installed()) { state = "missing"; break; }
                            if (!Administrator) { state = "adminRequired"; break; }
                            mouse ??= new Mouse();
                            state = "on";
                            break;
                        case "disable":
                            mouse?.Dispose(); mouse = null; state = "off";
                            break;
                        case "input":
                            if (mouse == null) throw new InvalidOperationException("HID mouse is not enabled.");
                            mouse.Handle(request.GetProperty("event"));
                            state = "on";
                            break;
                        case "release":
                            mouse?.Release();
                            break;
                        default: throw new InvalidOperationException("Unknown HID IPC operation.");
                    }
                } catch (Exception e) {
                    try { mouse?.Dispose(); } catch { }
                    mouse = null; state = "failed"; detail = e.GetBaseException().Message;
                }
                Console.Out.WriteLine(JsonSerializer.Serialize(new { version = 1, state, detail }));
                Console.Out.Flush();
            }
        } finally { mouse?.Dispose(); }
        return 0;
    }
}

internal sealed class Mouse : IDisposable {
    private readonly HMContext context;
    private readonly HMController[] controllers = new HMController[2];
    private HMMouseButtons buttons;
    private int wheel, pan;

    internal Mouse() {
        // The SDK's own machine-wide gate closes the detection/create race with
        // another application's install/uninstall. Nested creates reenter it on
        // this same OS thread. Refuse before constructing HMContext if repair is
        // needed, so a normal enable can never deploy a package or certificate.
        using var deployment = (Mutex)typeof(HMContext).Assembly.GetType("HIDMaestro.Internal.DriverDeploy", true)!
            .GetMethod("Acquire", BindingFlags.NonPublic | BindingFlags.Static)!.Invoke(null, null)!;
        try {
            if (!Program.Installed()) throw new InvalidOperationException("Driver installation or upgrade is required. Use the explicit install action.");
            context = new HMContext(HMBackend.Umdf2);
            try {
                for (int i = 0; i < 2; i++) {
                    var profile = new HMProfileBuilder().Id($"airhand-mouse-beta-{i}")
                        .Name("Airhand HID Mouse (Beta)").Vendor("Airhand")
                        // Lab identity for this experimental implementation; obtain an
                        // assigned VID/PID before distributing as a production device.
                        .Vid(0x1209).Pid(0x0001).ProductString("Airhand HID Mouse (Beta)")
                        .ManufacturerString("Airhand").Type("mouse")
                        .FromDescriptorBuilder(new HidDescriptorBuilder().Mouse(buttons: 5, absolute: i == 1, wheel: true, pan: true)).Build();
                    controllers[i] = context.CreateController(profile, $"airhand-mouse-beta-{Environment.ProcessId}-{i}", HMBackend.Umdf2);
                    if (controllers[i].Backend != HMBackend.Umdf2 || !controllers[i].DeliversEveryReport || !controllers[i].ReleasesOnConsumerExit)
                        throw new InvalidOperationException("Required UMDF2 input/release guarantees are unavailable.");
                }
            } catch { context.Dispose(); throw; }
        } finally { deployment.ReleaseMutex(); }
    }

    internal void Handle(JsonElement e) {
        var type = e.GetProperty("type").GetString();
        int dx = 0, dy = 0, vertical = 0, horizontal = 0;
        switch (type) {
            case "mouseMove":
                // Buttons always belong to the relative collection. Absolute
                // movement never releases/represses a held button when Auto
                // switches to relative input in the middle of a drag.
                controllers[1].SubmitMouse(new HMMouseState {
                    X = (int)Math.Round(Math.Clamp(e.GetProperty("x").GetDouble(), 0, 1) * 32767),
                    Y = (int)Math.Round(Math.Clamp(e.GetProperty("y").GetDouble(), 0, 1) * 32767)
                });
                return;
            case "mouseDelta": dx = e.GetProperty("dx").GetInt32(); dy = e.GetProperty("dy").GetInt32(); break;
            case "mouseButton":
                var b = e.GetProperty("button").GetString() switch {
                    "left" => HMMouseButtons.Left, "right" => HMMouseButtons.Right,
                    "middle" => HMMouseButtons.Middle, "back" => HMMouseButtons.Back,
                    "forward" => HMMouseButtons.Forward, _ => throw new InvalidOperationException("Unknown mouse button.")
                };
                buttons = e.GetProperty("down").GetBoolean() ? buttons | b : buttons & ~b;
                break;
            case "wheel":
                wheel += e.GetProperty("dy").GetInt32(); pan += e.GetProperty("dx").GetInt32();
                vertical = wheel / 120; horizontal = pan / 120;
                wheel %= 120; pan %= 120;
                if (vertical == 0 && horizontal == 0) return;
                break;
            default: throw new InvalidOperationException("Unknown mouse input.");
        }
        controllers[0].SubmitMouse(new HMMouseState {
            Buttons = buttons, X = dx, Y = dy, Wheel = vertical, Pan = horizontal
        });
    }

    internal void Release() {
        controllers[0].SubmitMouse(new HMMouseState());
        buttons = 0; wheel = 0; pan = 0;
    }

    public void Dispose() {
        try { Release(); } finally { context.Dispose(); }
    }
}
