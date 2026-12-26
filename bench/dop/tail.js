// The audit tail of ADR 0004 §5.4 on a real devops-operator state file: the last 300 rows from SQLite
// (`ORDER BY seq DESC LIMIT 300`, as the API reads them) and from the store's chain.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/tail.js <a COPY of state.db> [×N]
//
// ×N (default 1) makes the chain N times longer: the real rows again with new seq, prev and hash (in SQLite and in the
// store alike). Only the copy is written (the longer audit table), never point it at a live file.
'use strict';
const { mkdtempSync, rmSync, copyFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');
const { canonicalJson, sha, GENESIS } = require('./workloads');

const [file, xs = '1'] = process.argv.slice(2);
if (!file) { console.error('usage: node bench/dop/tail.js <copy of state.db> [xN]'); process.exit(2); }
const X = Number(xs);
const base = mkdtempSync(join(tmpdir(), 'doptail-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
const real = db.prepare('SELECT * FROM audit ORDER BY seq').all();
if (X > 1) {
  const ins = db.prepare('INSERT INTO audit (seq, at, task, actor, kind, data, prev, hash) VALUES (?, ?, ?, ?, ?, ?, ?, ?)');
  let { seq, hash: prev } = real[real.length - 1];
  db.exec('BEGIN');
  for (let k = 1; k < X; k++) for (const r of real) {
    seq++;
    const b = { seq, at: r.at, task: r.task ?? null, actor: r.actor, kind: r.kind, data: JSON.parse(r.data), prev };
    const hash = sha(canonicalJson(b));
    ins.run(seq, r.at, r.task, r.actor, r.kind, r.data, prev, hash);
    prev = hash;
  }
  db.exec('COMMIT');
}
const n = Number(db.prepare('SELECT COUNT(*) AS n FROM audit').get().n);
const bytes = Number(db.prepare('SELECT SUM(LENGTH(data)) AS b FROM audit').get().b);
const sdir = join(base, 'kw');
let kv = Store.open(sdir, { durability: 'group' });
for (let from = 1; ; from += 1000) {
  const rows = db.prepare('SELECT * FROM audit WHERE seq >= ? ORDER BY seq LIMIT 1000').all(from);
  if (!rows.length) break;
  kv.chainImportMany('audit', rows.map((r) => ({ ...r, task: r.task ?? null })));
}
kv.sync();
console.log(`## audit tail ×${X}: ${n} rows, data ${(bytes / n).toFixed(0)} B a row on average; chain verified ${kv.chainVerify('audit').ok}`);

function time(N, fn) {
  const t = new Array(N);
  for (let i = 0; i < Math.min(N, 50); i++) fn(i);
  for (let i = 0; i < N; i++) { const a = process.hrtime.bigint(); fn(i); t[i] = Number(process.hrtime.bigint() - a) / 1000; }
  t.sort((x, y) => x - y);
  return { p50: t[Math.floor(N * 0.5)], p99: t[Math.min(N - 1, Math.floor(N * 0.99))] };
}
const row = (name, a) => console.log(`${name.padEnd(62)} p50 ${a.p50.toFixed(1).padStart(8)} µs  p99 ${a.p99.toFixed(1).padStart(8)} µs`);
const desc = db.prepare('SELECT * FROM audit ORDER BY seq DESC LIMIT 300');
const sqlTail = () => desc.all().reverse();
const kwTail = () => { const l = kv.chainLast('audit').seq; return kv.chainRead('audit', Math.max(1, l - 299), 300); };
const kwTailObjects = () => { const l = kv.chainLast('audit').seq; return kv.chainReadObjects('audit', Math.max(1, l - 299), 300); };
const kwTailPacked = () => { const l = kv.chainLast('audit').seq; return kv.chainReadNative('audit', Math.max(1, l - 299), 300); };
let grow = 0;
const appendOne = () => kv.chainAppend('audit', { at: Date.now(), task: null, actor: 'core', kind: 'bench.append', data: canonicalJson({ grow: grow++ }) });

// the same rows from both (the API compares them as canonical JSON)
const a = sqlTail().map((r) => canonicalJson({ ...r, task: r.task ?? null })), b = kwTail().map((r) => canonicalJson(r));
if (a.length !== 300 || a.some((x, i) => x !== b[i])) throw new Error('the tails differ');

const N = 2000;
for (let round = 1; round <= 3; round++) {
  row(`[${round}] audit last 300  SQLite, newest first (DESC LIMIT 300)`, time(N, sqlTail));
  row(`[${round}] audit last 300  store chainRead (window of newest rows)`, time(N, kwTail));
  row(`[${round}] audit last 300  store, packed read, no window`, time(N, kwTailPacked));
  row(`[${round}] audit last 300  store, objects made in native code`, time(N, kwTailObjects));
}
// the chain grows between reads (one row appended before each read; the read alone is timed)
{
  const t = [];
  for (let i = 0; i < 500; i++) { appendOne(); const a = process.hrtime.bigint(); kwTail(); t.push(Number(process.hrtime.bigint() - a) / 1000); }
  t.sort((x, y) => x - y);
  row('audit last 300  store chainRead, one row appended before each read', { p50: t[250], p99: t[494] });
}
// the first read after an open (nothing of the tail in memory but the page cache)
const cold = [];
for (let i = 0; i < 30; i++) {
  kv.close();
  kv = Store.open(sdir, { durability: 'group' });
  const t0 = process.hrtime.bigint(); kwTail(); cold.push(Number(process.hrtime.bigint() - t0) / 1000);
}
cold.sort((x, y) => x - y);
console.log(`${'audit last 300  store, first read after open'.padEnd(62)} p50 ${cold[15].toFixed(1).padStart(8)} µs  max ${cold[29].toFixed(1).padStart(8)} µs`);
kv.close(); db.close();
rmSync(base, { recursive: true, force: true });
