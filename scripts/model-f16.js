// Write an f16 copy of a safetensors embedding model (the embedder reads F32 and F16; half the file, half the pages).
//
//   node scripts/model-f16.js <model dir> <new dir>
'use strict';
const { readFileSync, writeFileSync, mkdirSync, copyFileSync } = require('node:fs');
const { join } = require('node:path');

// an f16 copy of a safetensors model (the embedder reads F32 and F16)
function toF16(src, dst) {
  mkdirSync(dst, { recursive: true });
  for (const f of ['vocab.txt', 'config.json', 'tokenizer.json', 'tokenizer_config.json']) { try { copyFileSync(join(src, f), join(dst, f)); } catch { /* optional */ } }
  const buf = readFileSync(join(src, 'model.safetensors'));
  const n = Number(buf.readBigUInt64LE(0));
  const hdr = JSON.parse(buf.subarray(8, 8 + n).toString('utf8'));
  const out = {}; const parts = []; let off = 0;
  for (const [k, t] of Object.entries(hdr)) {
    if (k === '__metadata__') { out[k] = t; continue; }
    const [a, b] = t.data_offsets; const data = buf.subarray(8 + n + a, 8 + n + b);
    if (t.dtype !== 'F32') { out[k] = { ...t, data_offsets: [off, off + data.length] }; parts.push(data); off += data.length; continue; }
    const f = new Float32Array(data.buffer.slice(data.byteOffset, data.byteOffset + data.length));
    const h = Buffer.alloc(f.length * 2);
    for (let i = 0; i < f.length; i++) h.writeUInt16LE(f32ToF16(f[i]), i * 2);
    out[k] = { ...t, dtype: 'F16', data_offsets: [off, off + h.length] }; parts.push(h); off += h.length;
  }
  let hj = Buffer.from(JSON.stringify(out)); const pad = (8 - (hj.length % 8)) % 8; hj = Buffer.concat([hj, Buffer.alloc(pad, 0x20)]);
  const len = Buffer.alloc(8); len.writeBigUInt64LE(BigInt(hj.length));
  writeFileSync(join(dst, 'model.safetensors'), Buffer.concat([len, hj, ...parts]));
}
function f32ToF16(v) {
  const f = new Float32Array([v]); const x = new Uint32Array(f.buffer)[0];
  const sign = (x >>> 16) & 0x8000; let e = ((x >>> 23) & 0xff) - 127 + 15; let m = x & 0x7fffff;
  if (e >= 31) return sign | 0x7c00;
  if (e <= 0) { if (e < -10) return sign; m = (m | 0x800000) >> (1 - e); return sign | ((m + 0x1000) >> 13); }
  const r = sign | (e << 10) | (m >> 13); return (m & 0x1000) ? r + 1 : r;
}


if (require.main === module) {
  const [src, dst] = process.argv.slice(2);
  if (!src || !dst) { console.error('usage: node scripts/model-f16.js <model dir> <new dir>'); process.exit(2); }
  toF16(src, dst);
  console.log(`${dst}: written`);
}
module.exports = { toF16 };
