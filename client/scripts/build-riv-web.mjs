// Web 构建用与桌面端锁定版本对应的官方解码器，运行时不访问 GitHub。
// 升级 RIV 时一起更新 Git 修订和两份 SHA-256，不允许旧缓存混入新版本。
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { unzipSync } from "fflate";

const client = fileURLToPath(new URL("../", import.meta.url));
const output = join(client, "src/lib/riv_web.wasm");
const repo = "https://github.com/sqlpxc/riv";
const version = "0.1.1";
const revision = "b17226f9c7a1dafc3b5d068a624d0932b08d1952";
const zipHash = "c146259329a50186ea869b1241c615427919c4748461153cf16578c2a1162b1c";
const wasmHash = "b614eeef33ef1720d4112ebef63d6413835902fa1355b123fff859a6eea18843";
const sha256 = (data) => createHash("sha256").update(data).digest("hex");

async function download(url) {
  for (let attempt = 1; ; attempt++) {
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(60_000) });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      return new Uint8Array(await res.arrayBuffer());
    } catch (error) {
      if (attempt === 3) throw error;
      console.warn(`RIV: download attempt ${attempt} failed: ${error.message}`);
    }
  }
}

// 本地 [patch] 联调时不使用发布包，按 Cargo 实际解析到的源码编译。
function buildLocal() {
  const target = "wasm32-unknown-unknown";
  const metadata = JSON.parse(execFileSync("cargo", [
    "metadata", "--locked", "--format-version", "1", "--manifest-path", "src-tauri/Cargo.toml",
    "--filter-platform", target,
  ], { cwd: client, encoding: "utf8", maxBuffer: 32 * 1024 * 1024 }));
  const hybrid = metadata.packages.find((pkg) => pkg.name === "riv-hybrid");
  if (!hybrid || hybrid.source) throw new Error("Expected a local riv-hybrid checkout");
  const root = dirname(dirname(hybrid.manifest_path));
  const build = join(metadata.target_directory, "riv-web");
  execFileSync("cargo", [
    "build", "--locked", "--release", "--target", target, "--target-dir", build, "-p", "riv-web",
  ], { cwd: root, stdio: "inherit" });
  copyFileSync(join(build, target, "release", "riv_web.wasm"), output);
}

async function prepare() {
  const lock = readFileSync(join(client, "src-tauri/Cargo.lock"), "utf8");
  const hybrid = lock.split("[[package]]").find((entry) => /^name = "riv-hybrid"$/m.test(entry));
  if (!hybrid) throw new Error("riv-hybrid is missing from the desktop lockfile");
  const source = /^source = "([^"]+)"$/m.exec(hybrid)?.[1];
  if (!source) return buildLocal();
  if (source !== `git+${repo}?tag=v${version}#${revision}`) {
    throw new Error("RIV version mismatch: update the browser decoder pin in scripts/build-riv-web.mjs");
  }
  if (existsSync(output) && sha256(readFileSync(output)) === wasmHash) return;
  const name = `riv_${version}_web`;
  console.log(`RIV ${version}: downloading the browser decoder`);
  const zip = await download(`${repo}/releases/download/v${version}/${name}.zip`);
  if (sha256(zip) !== zipHash) throw new Error("RIV: release archive SHA-256 mismatch");
  const wasm = unzipSync(zip)[`${name}/riv_web.wasm`];
  if (!wasm || sha256(wasm) !== wasmHash) throw new Error("RIV: decoder SHA-256 mismatch");
  writeFileSync(output, wasm);
}

await prepare();
