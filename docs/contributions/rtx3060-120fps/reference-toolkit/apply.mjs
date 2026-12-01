import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import {fileURLToPath} from 'node:url';
import {execFileSync} from 'node:child_process';
const kit = path.dirname(fileURLToPath(import.meta.url));
const [source,...flags] = process.argv.slice(2);
if (!source) throw new Error('Usage: node apply.mjs SOURCE [--check]');
const payload = JSON.parse(fs.readFileSync(path.join(kit,'android-payload.json'),'utf8'));
const commit = execFileSync('git',['rev-parse','HEAD'],{cwd:source,encoding:'utf8'}).trim();
if (commit !== payload.upstreamCommit) throw new Error('This kit requires exact v0.4.1 commit '+payload.upstreamCommit+'. Port and revalidate for newer versions.');
const hash = text => crypto.createHash('sha256').update(text.replace(/\r\n/g,'\n')).digest('hex');
const states = payload.files.map(file => {
    if (!/^android\/app\/(build\.gradle\.kts|src\/.*\.(kt|xml))$/.test(file.name) || file.name.includes('..')) throw new Error('Invalid payload path');
    if (hash(file.after) !== file.afterHash) throw new Error('Payload checksum mismatch: '+file.name);
    const full = path.join(source,file.name);
    const current = fs.existsSync(full) ? hash(fs.readFileSync(full,'utf8')) : null;
    return {file,full,current};
});
if (states.every(s=>s.current === s.file.afterHash)) {
    console.log('Combined wheel + 120 fps patch is already applied; all source hashes match.');
    process.exit(0);
}
for (const s of states) {
    if (s.current !== s.file.beforeHash) throw new Error('Preserve existing changes and use a fresh v0.4.1 checkout: '+s.file.name);
}
if (flags.includes('--check')) {
    console.log(`Compatible unmodified v0.4.1 source; ${states.length} files checked.`);
    process.exit(0);
}
for (const s of states) {
    fs.mkdirSync(path.dirname(s.full),{recursive:true});
    fs.writeFileSync(s.full,s.file.after);
}
console.log(`Applied combined patch to ${states.length} files.`);
