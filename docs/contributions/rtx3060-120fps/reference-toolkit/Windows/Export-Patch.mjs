// Export an explicit public-source allowlist without changing the repository index.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {execFileSync} from 'node:child_process';

const [directory, destination = path.join(import.meta.dirname, 'airhand-v0.4.1-nvidia.patch')] = process.argv.slice(2);
if (!directory) throw new Error('Usage: node Export-Patch.mjs SOURCE_DIRECTORY [PATCH_FILE]');
const base = '27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd';
const files = [
  'Cargo.lock', 'Cargo.toml', 'src/config.rs', 'src/host/capture/dxgi.rs',
  'src/host/capture/dxgi/hybrid.rs', 'src/host/capture/mod.rs',
  'src/host/encoder/mf.rs', 'src/host/encoder/mod.rs',
  'src/host/encoder/nvidia_diagnostic.rs', 'src/host/encoder/nv12_shader.rs',
  'src/host/encoder/nv12.hlsl', 'src/host/pipeline.rs', 'src/main.rs', 'tauri.conf.json',
].map(name => `client/src-tauri/${name}`);
const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'airhand-public-patch-'));
const env = {...process.env, GIT_INDEX_FILE:path.join(temporary, 'index')};
const git = (...args) => execFileSync('git', ['-C', directory, ...args], {env, encoding:'utf8', maxBuffer:8*1024*1024});
try {
  if (git('rev-parse', 'HEAD').trim() !== base) throw new Error('Expected exact official v0.4.1 baseline.');
  git('read-tree', base);
  git('add', '--', ...files);
  const patch = git('diff', '--cached', '--binary', base, '--', ...files);
  const changed = git('diff', '--cached', '--name-only', base, '--', ...files).trim().split('\n');
  if (changed.length !== files.length) throw new Error(`Expected ${files.length} changed public files: ${changed}`);
  fs.writeFileSync(destination, patch.replace(/\r\n/g, '\n'));
  console.log(`Exported ${changed.length} public files to ${destination}`);
} finally {
  // Only the exact isolated index and its lock, never any repository state.
  for (const name of ['index', 'index.lock']) {
    const file = path.join(temporary, name);
    if (fs.existsSync(file)) fs.unlinkSync(file);
  }
  fs.rmdirSync(temporary);
}
