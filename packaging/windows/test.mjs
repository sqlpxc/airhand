// Only synthetic fixtures run. Never execute the Airhand setup or app.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { build, compileInstaller, compiler, packageVersion, payloadSource } from "./build.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const read = (name) => readFileSync(join(here, name), "utf8");

function checkLayout() {
  assert.deepEqual(packageVersion('[package]\nversion.workspace = true\n[workspace.package]\nversion = "1.2.3-rc.4"\n[dependencies]\nversion = "1"'), {
    version: "1.2.3-rc.4", productVersion: "1.2.3.0",
  });
  assert.throws(() => packageVersion('[workspace.package]\nversion = "1.2.3/other"'));
  const payload = read("payload.txt").trim().split(/\r?\n/);
  assert.equal(payload.length, new Set(payload).size);
  for (const entry of payload) {
    assert.match(entry, /^[\w.-]+(?:\/[\w.-]+)*$/);
    assert.doesNotMatch(entry, /\.\.|config\.toml|profile\.dat|privacy|setup\.exe/i);
  }
  assert.deepEqual(payload.filter((name) => /\.exe$/i.test(name)), ["airhand.exe"]);
  assert.doesNotMatch(payload.join("\n"), /conpty|usbip|vdd|openconsole/i);
  assert.throws(() => payloadSource("conpty/OpenConsole.exe"), /Unexpected/);
  assert.ok(payload.includes("licenses/libaom.txt"));
  assert.equal(payloadSource("licenses/libaom.txt"), join(here, "../../assets/licenses/libaom.txt"));
  assert.ok(payload.includes("vcruntime140.dll"));
  assert.equal(payloadSource("vcruntime140.dll", "binary", "crt"), join("crt", "vcruntime140.dll"));
  assert.equal(payloadSource("airhand.exe", "binary"), "binary");
  const installer = read("installer.nsi");
  const setup = installer + read("hooks.nsh");
  assert.ok(setup.includes('!define APPID "app.airhand.desktop"'));
  assert.doesNotMatch(setup, /AirhandDrivers|--install-vdd|USBIP_DIR|usbip-win2-setup|\/USBIP/i);
  assert.ok(setup.includes("UninstPage custom un.Components un.ComponentsLeave"));
  for (const control of ["VddCheckbox", "UsbCheckbox", "ConptyCheckbox"]) {
    assert.ok(setup.includes(`ComponentChoice $${control}`));
    assert.ok(!setup.includes("${NSD_Check} $" + control));
  }
  assert.ok(setup.includes(String.raw`Software\Microsoft\Windows\CurrentVersion\Uninstall\Airhand`));
  assert.ok(setup.includes('"/P" $PassiveMode'));
  assert.ok(setup.includes(String.raw`Local\Airhand.Quit`));
  assert.ok(setup.includes("UninstPage custom un.RemovalPage un.RemovalPageLeave"));
  const helpers = [...installer.matchAll(/^\s*File "\$\{WORK\}\\([^"]+)"/gm)].map(([, name]) => name);
  assert.deepEqual(helpers, ["transaction.exe", "transaction.exe"]);
  const modes = [...installer.matchAll(/StrCpy \$2 "([\w-]+)"/g)].map(([, mode]) => mode);
  assert.deepEqual(modes.sort(), ["fresh", "keep", "resume", "uninstall", "upgrade"]);
  const cli = read("../../desktop/host/src/winsvc/mod.rs");
  for (const flag of ["--check-host", "--check-host-user", "--install", "--install-user", "--stop", "--uninstall"]) {
    assert.ok(cli.includes(`"${flag}"`), `desktop does not handle ${flag}`);
  }
  assert.match(installer, /!insertmacro WaitForSetup "runas"\s+\$\{IfNot\} \$\{Errors\}\s+Call FinishElevation/);
  const handoff = installer.match(/Function FinishElevation\b.*?FunctionEnd/s)[0];
  assert.ok(handoff.includes("$1 == ${AH_INSTALLED_RUN}"));
  assert.ok(handoff.includes("$1 == ${AH_RESTORED_RUN}"));
  assert.match(handoff, /!insertmacro Lock\s+SetShellVarContext all\s+!insertmacro BindRegistered\s+Call AirhandCheckInstDir/);
  assert.match(handoff, /ReadRegStr \$1 HKLM .*? "DisplayVersion".*?\$1 != \$OldVersion.*?Call LaunchAirhand/s);
  assert.match(installer, /\$\{If\} \$AirhandAdmin != 1\s+ExecShell "open" "\$INSTDIR\\airhand\.exe"/);
  assert.match(installer, /\$\{If\} \$0 == 2\s+\$\{AndIf\} \$AirhandRelaunch == 1.*?!insertmacro Fail \$\{AH_RESTORED_RUN\}/s);
  for (const choice of ["KeepChoice", "DeleteChoice"]) {
    for (const lang of [1033, 2052]) assert.ok(setup.includes(`LangString ${choice} ${lang} `));
    assert.ok(!setup.includes("${NSD_Check} $" + choice + "Button"), "data choice must be explicit");
  }
  assert.doesNotMatch(setup, /RMDir\s+\/r\b|sc\.exe|taskkill/i);
  assert.doesNotMatch(setup, /firewall\s+delete\s+rule\s+name=all/i);
}

function checkTransaction(work) {
  const pkg = packageVersion(read("../../desktop/Cargo.toml"));
  const run = (tool, args) => execFileSync(tool, args, { cwd: work, stdio: "inherit", windowsHide: true });
  const tests = join(work, "transaction-tests.exe");
  run("rustc", [
    "--edition=2024", "--test", "-Dwarnings", "-Ctarget-feature=+crt-static",
    join(here, "transaction.rs"), "-o", tests,
  ]);
  run(tests, []);
  if (process.argv[2]) {
    const handoff = join(work, "handoff.exe");
    run(compiler(process.env), ["/V2", "/WX", `/DOUTPUT=${handoff}`, join(here, "verify-handoff.nsi")]);
    if (process.argv[2] === "--nsis-fixture") {
      // Compile without component files or a network connection.
      mkdirSync(join(work, "payload"));
      writeFileSync(join(work, "payload/airhand.exe"), "fixture");
      writeFileSync(join(work, "transaction.exe"), "fixture");
      compileInstaller(work, join(work, "minimal.exe"), pkg);
      return;
    }
    run(handoff, []);
    const installer = build(resolve(process.argv[2]), work);
    assert.equal(basename(installer), `Airhand_${pkg.version}_x64-setup.exe`);
    assert.ok(statSync(installer).size > 1000000);
  }
}

checkLayout();
if (process.argv[2] !== "--layout-only") {
  const work = mkdtempSync(join(tmpdir(), "airhand-nsis-tests-"));
  try {
    checkTransaction(work);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}
