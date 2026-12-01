// Mechanical export of public Android sources only. Never exports local state or signing keys.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import {execFileSync} from 'node:child_process';
const [source, destination] = process.argv.slice(2);
if (!source || !destination) throw new Error('Usage: node export.mjs SOURCE OUTPUT_JSON');
const git = (...args) => execFileSync('git', args, {cwd:source,encoding:'utf8',stdio:['ignore','pipe','pipe']});
const normalize = text => text.replace(/\r\n/g,'\n');
const hash = text => crypto.createHash('sha256').update(text).digest('hex');
const names = git('ls-files','--modified','--others','--exclude-standard','-z').split('\0')
    .filter(name => /^android\/app\/(build\.gradle\.kts|src\/.*\.(kt|xml))$/.test(name));
const files = [...new Set(names)].sort().map(name => {
    let before = null;
    try { before = normalize(git('show',`HEAD:${name}`)); } catch {}
    const after = normalize(fs.readFileSync(path.join(source,name),'utf8'));
    return {name,beforeHash:before === null ? null : hash(before),afterHash:hash(after),after};
});
fs.writeFileSync(destination, JSON.stringify({format:1,version:'0.4.1-wheelpatch.2-120fps',
    upstreamCommit:git('rev-parse','HEAD').trim(),files},null,2)+'\n');
console.log(`Exported ${files.length} public source files.`);
