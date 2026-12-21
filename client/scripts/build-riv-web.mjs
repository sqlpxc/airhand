// Build the browser binding from the exact RIV checkout Cargo chose for the
// desktop client, including a developer's local [patch] when present.
import { execFileSync } from "node:child_process";
import { copyFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const client = fileURLToPath(new URL("../", import.meta.url));
const target = "wasm32-unknown-unknown";
const metadata = JSON.parse(execFileSync("cargo", [
  "metadata", "--locked", "--format-version", "1", "--manifest-path", "src-tauri/Cargo.toml",
  "--features", "riv", "--filter-platform", target,
], { cwd: client, encoding: "utf8", maxBuffer: 32 * 1024 * 1024 }));
const hybrid = metadata.packages.find((pkg) => pkg.name === "riv-hybrid");
if (!hybrid) throw new Error("riv-hybrid is missing from the desktop dependency graph");
const root = dirname(dirname(hybrid.manifest_path));
const build = join(metadata.target_directory, "riv-web");
execFileSync("cargo", [
  "build", "--locked", "--release", "--target", target, "--target-dir", build, "-p", "riv-web",
], { cwd: root, stdio: "inherit" });
copyFileSync(join(build, target, "release", "riv_web.wasm"), join(client, "src/lib/riv_web.wasm"));
