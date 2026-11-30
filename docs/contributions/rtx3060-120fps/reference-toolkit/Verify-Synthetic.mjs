// Verify only the generated synthetic streams; desktop pixels are never saved.
import fs from 'node:fs';
import path from 'node:path';
import {execFileSync} from 'node:child_process';
const directory = process.argv[2];
if (!directory) throw new Error('Usage: node Verify-Synthetic.mjs BENCHMARK_DIRECTORY (FFmpeg/ffprobe on PATH)');
const reports = [];
for (const name of fs.readdirSync(directory).filter(name => /^synthetic-.*-120\.(h264|hevc)$/.test(name)).sort()) {
  const file = path.join(directory, name);
  const match = name.match(/(\d+)x(\d+)/);
  const json = JSON.parse(execFileSync('ffprobe', ['-v', 'error', '-count_frames', '-show_entries',
    'stream=codec_name,width,height,nb_read_frames,color_space,color_transfer,color_primaries,color_range',
    '-of', 'json', file], {encoding:'utf8'}));
  const stream = json.streams[0];
  if (stream.width !== Number(match[1]) || stream.height !== Number(match[2]) || Number(stream.nb_read_frames) !== 132) {
    throw new Error(`Unexpected dimensions/frame count: ${name}: ${JSON.stringify(stream)}`);
  }
  execFileSync('ffmpeg', ['-v', 'error', '-xerror', '-err_detect', 'explode', '-r', '120', '-i', file,
    '-map', '0:v:0', '-fps_mode', 'passthrough', '-f', 'null', '-'], {stdio:['ignore','pipe','pipe']});
  if (stream.color_space !== 'bt709' || stream.color_primaries !== 'bt709' || stream.color_transfer !== 'bt709' || stream.color_range !== 'tv') {
    throw new Error(`Missing BT.709 limited-range metadata: ${name}`);
  }
  reports.push({file:name, ...stream, strict_decode:'PASS'});
}
if (reports.length !== 8) throw new Error(`Expected 8 streams; found ${reports.length}`);
fs.writeFileSync(path.join(directory, 'decode-validation.json'), JSON.stringify(reports, null, 2)+'\n');
console.log('PASS: 8 streams, 132 frames each, exact dimensions, strict decode, BT.709 limited range. Not a throughput measurement.');
