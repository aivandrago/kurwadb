// Shared by the Node engines: dataset, timing, memory, CPU, disk, fsync counting. lib.py does the same for Python.
'use strict';
const { readFileSync, readdirSync, statSync, writeFileSync, existsSync } = require('node:fs');
const { join } = require('node:path');
const { spawn } = require('node:child_process');

// Only the queries (a cold process must not hold the items: their memory would hide or inflate the engine's).
function loadQueries(dir) {
  const meta = JSON.parse(readFileSync(join(dir, 'meta.json'), 'utf8'));
  const queries = readFileSync(join(dir, 'queries.jsonl'), 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
  const b = readFileSync(join(dir, 'qvectors.f32')); const QV = new Float32Array(b.buffer, b.byteOffset, b.byteLength / 4);
  const d = meta.dim;
  return { meta, queries, dim: d, qvec: (i) => QV.subarray(i * d, (i + 1) * d) };
}

function load(dir) {
  const meta = JSON.parse(readFileSync(join(dir, 'meta.json'), 'utf8'));
  const lines = (f) => readFileSync(join(dir, f), 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
  const f32 = (f) => { const b = readFileSync(join(dir, f)); return new Float32Array(b.buffer, b.byteOffset, b.byteLength / 4); };
  const items = lines('items.jsonl'), queries = lines('queries.jsonl');
  const V = f32('vectors.f32'), QV = f32('qvectors.f32');
  const d = meta.dim;
  return {
    meta, items, queries, truth: JSON.parse(readFileSync(join(dir, 'truth.json'), 'utf8')), dim: d, V, QV,
    vec: (i) => V.subarray(i * d, (i + 1) * d), qvec: (i) => QV.subarray(i * d, (i + 1) * d),
  };
}

const now = () => Number(process.hrtime.bigint()) / 1e3; // µs
const pct = (a, p) => a[Math.min(a.length - 1, Math.floor(a.length * p))];
function summary(t) { const s = [...t].sort((x, y) => x - y); return { n: s.length, p50: pct(s, 0.5), p99: pct(s, 0.99), mean: s.reduce((x, y) => x + y, 0) / s.length }; }

// fn(i) for i in 0..n: warm-up (min(n, 30) calls, untimed), then every call timed; µs. A slow operation stops after
// CAP_S seconds (default 30) once `min` calls are timed (one pass over the queries), so a 400 ms query is not run
// 1 225 times; `n` in the result says how many were.
// A function that returns a promise is awaited; one that does not is timed without an await.
async function time(n, fn, warm = 30, min = n) {
  for (let i = 0; i < Math.min(n, warm); i++) { const r = fn(i); if (r && r.then) await r; }
  const t = [];
  const cap = Number(process.env.CAP_S || 30) * 1e6, start = now();
  for (let i = 0; i < n; i++) { const a = now(); const r = fn(i); if (r && r.then) await r; t.push(now() - a); if (i + 1 >= min && now() - start > cap) break; }
  return summary(t);
}

function procStatus(pid = 'self') {
  const s = readFileSync(`/proc/${pid}/status`, 'utf8');
  const kb = (k) => Number((new RegExp(`^${k}:\\s+(\\d+)`, 'm').exec(s) ?? [])[1] ?? 0);
  const st = readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1].split(' ');
  return { rssMb: kb('VmRSS') / 1024, anonMb: kb('RssAnon') / 1024, threads: kb('Threads'), cpuMs: (Number(st[11]) + Number(st[12])) * 10 };
}

function du(p) {
  if (!existsSync(p)) return 0;
  const s = statSync(p);
  if (!s.isDirectory()) return s.blocks * 512;
  return readdirSync(p).reduce((a, f) => a + du(join(p, f)), 0);
}

// Count fsync-family calls of a process (and its threads) while fn runs: strace attached from outside.
async function countSyncs(pid, fn) {
  const out = `/tmp/strace-${pid}-${Date.now()}.txt`;
  const st = spawn('strace', ['-f', '-qq', '-c', '-o', out, '-e', 'trace=fsync,fdatasync,sync_file_range,msync,sync,syncfs', '-p', String(pid)], { stdio: 'ignore' });
  await new Promise((r) => setTimeout(r, 700));
  if (st.exitCode != null) return { error: 'strace failed to attach' };
  await fn();
  await new Promise((r) => setTimeout(r, 300));
  st.kill('SIGINT');
  await new Promise((r) => st.on('exit', r));
  const txt = existsSync(out) ? readFileSync(out, 'utf8') : '';
  const calls = {};
  for (const m of txt.matchAll(/^\s*[\d.]+\s+[\d.]+\s+\d+\s+(\d+)\s+(?:\d+\s+)?(\w+)\s*$/gm)) if (m[2] !== 'total') calls[m[2]] = Number(m[1]);
  return calls;
}

// A package's version without importing `<name>/package.json` (some packages do not export it).
function pkgVersion(name) {
  const { dirname } = require('node:path');
  let d = dirname(require.resolve(name));
  for (;;) {
    const f = join(d, 'package.json');
    if (existsSync(f)) { const j = JSON.parse(readFileSync(f, 'utf8')); if (j.name === name) return j.version; }
    const up = dirname(d); if (up === d) return '?'; d = up;
  }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
module.exports = { pkgVersion, load, loadQueries, time, summary, procStatus, du, countSyncs, sleep, now };
