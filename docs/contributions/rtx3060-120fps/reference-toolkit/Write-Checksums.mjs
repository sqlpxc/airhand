import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
const root = path.resolve(process.argv[2] ?? '.');
function collect(directory) {
  return fs.readdirSync(directory, {withFileTypes:true}).flatMap(entry => {
    const file = path.join(directory, entry.name);
    if (entry.isSymbolicLink()) throw new Error(`Unexpected link: ${file}`);
    return entry.isDirectory() ? collect(file) : [file];
  });
}
const files = collect(root).filter(file => path.relative(root, file) !== 'SHA256SUMS.txt').sort();
const lines = files.map(file => `${crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')}  ${path.relative(root, file).replaceAll('\\', '/')}`);
fs.writeFileSync(path.join(root, 'SHA256SUMS.txt'), lines.join('\n')+'\n');
console.log(`Wrote ${lines.length} SHA-256 checksums.`);
