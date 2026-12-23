// Where the memory of the double write goes, on a COPY of a real devops-operator state file.
//
//   KURWA_ADDON=target/kurwa.node node --expose-gc bench/dop/mem.js <copy of state.db> [model dir]
//
// Steps the way devops-operator opens the store at its first start (addon, store, model, copy of facts, learned and
// both history tables), printing after each the resident memory split into anonymous (heap, store) and file-backed
// (the mapped model and the addon) pages, the V8 heap and the native allocations. With a model directory it also
// writes an f16 copy of the model next to the store and measures that one in a second process.
'use strict';
const { mkdtempSync, rmSync, readFileSync, copyFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { execFileSync } = require('node:child_process');

const [file, model, mode = 'main'] = process.argv.slice(2);
if (!file) { console.error('usage: node --expose-gc bench/dop/mem.js <copy of state.db> [model dir]'); process.exit(2); }

const status = () => {
  const s = readFileSync('/proc/self/status', 'utf8');
  const kb = (k) => Number((new RegExp(`^${k}:\\s+(\\d+)`, 'm').exec(s) || [0, 0])[1]);
  return { anon: kb('RssAnon') / 1024, file: kb('RssFile') / 1024 };
};
const rows = [];
let prev;
const mark = (step) => {
  global.gc?.(); global.gc?.();
  const m = process.memoryUsage();
  const s = status();
  const r = { step, rss: m.rss / 1048576, anon: s.anon, file: s.file, heap: m.heapUsed / 1048576, ext: m.external / 1048576 };
  const d = prev ? r.rss - prev.rss : 0;
  console.log(`| ${step.padEnd(34)} | ${r.rss.toFixed(1).padStart(6)} | ${(d >= 0 ? '+' : '') + d.toFixed(1).padStart(5)} | ${r.anon.toFixed(1).padStart(6)} | ${r.file.toFixed(1).padStart(6)} | ${r.heap.toFixed(1).padStart(5)} |`);
  rows.push(r); prev = r;
};

const { toF16 } = require('../../scripts/model-f16');

console.log(`\n### ${mode === 'main' ? 'model as shipped' : 'model ' + mode}${model ? '' : ' (no model)'}\n`);
console.log('| step                               |    RSS |     Δ |   anon |   file |  heap |');
console.log('|---|---:|---:|---:|---:|---:|');
const { DatabaseSync } = require('node:sqlite');
const base = mkdtempSync(join(tmpdir(), 'dopmem-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
db.prepare('SELECT COUNT(*) FROM audit').get();
mark('node + SQLite open');
const { Store } = require('../../bindings/node');
mark('addon loaded');
const kv = Store.open(join(base, 'kurwa'));
mark('store opened (empty)');
const dir = mode === 'main' ? model : join(process.env.DOPMEM_BASE, 'm16');
if (model) {
  kv.loadEmbedder(dir);
  mark('model loaded (mapped)');
  kv.embed('restart the runner after a deploy');
  mark('one text embedded');
}
const facts = db.prepare('SELECT * FROM knowledge_facts').all();
const learned = db.prepare('SELECT * FROM knowledge_learned').all();
kv.put('rec.facts', facts.map((f) => ({ id: Number(f.id), body: JSON.stringify(f), fields: { ws: f.workspace, node: f.node, status: f.status }, text: f.text, ...(model ? { embed: true } : {}) })));
mark(`${facts.length} facts put${model ? ' with vectors' : ''}`);
kv.put('rec.learned', learned.map((l) => ({ id: Number(l.id), body: JSON.stringify(l), fields: { ws: l.workspace, kind: l.kind, key: l.key } })));
mark(`${learned.length} learned put`);
let seq = 0; let prevH = '0'.repeat(64);
const crypto = require('node:crypto');
const canon = (v) => (v === null || typeof v !== 'object' ? JSON.stringify(v) : Array.isArray(v) ? `[${v.map(canon).join(',')}]` : `{${Object.keys(v).sort().filter((k) => v[k] !== undefined).map((k) => `${JSON.stringify(k)}:${canon(v[k])}`).join(',')}}`);
for (const [stream, t] of [['knowledge.facts', 'knowledge_facts_hist'], ['knowledge.learned', 'knowledge_learned_hist']]) {
  seq = 0; prevH = '0'.repeat(64);
  const out = db.prepare(`SELECT * FROM ${t} ORDER BY id`).all().map((r) => {
    seq += 1; const at = Number(r.at ?? 0); const data = canon({ id: Number(r.id) });
    const hash = crypto.createHash('sha256').update(canon({ seq, at, task: null, actor: String(r.by ?? 'core'), kind: 'x', data: JSON.parse(data), prev: prevH })).digest('hex');
    const row = { seq, at, task: null, actor: String(r.by ?? 'core'), kind: 'x', data, prev: prevH, hash }; prevH = hash; return row;
  });
  try { kv.chainImportMany(stream, out); } catch (e) { console.log(`(chain ${stream}: ${e.message})`); }
}
mark('both histories chained');
kv.sync();
mark('synced');
kv.trim();
mark('trimmed');
kv.embed('where are the logs of the runner');
mark('one more text embedded');
const st = kv.stats();
const first = rows[1]; const last = rows.at(-1);
console.log(`\nstore: ${st.docs} docs, ${st.vectors} vectors, ${st.chainRows} chain rows; added from the addon on: ${(last.rss - rows[0].rss).toFixed(1)} MB (anon ${(last.anon - rows[0].anon).toFixed(1)}, file ${(last.file - rows[0].file).toFixed(1)})`);
kv.close(); db.close();
if (mode === 'main' && model) {
  toF16(model, join(base, 'm16'));
  // how far the f16 vectors are from the f32 ones
  const a = Store.open(join(base, 'qa')); a.loadEmbedder(model);
  const b = Store.open(join(base, 'qb')); b.loadEmbedder(join(base, 'm16'));
  let worst = 1;
  for (const f of facts.slice(0, 200)) {
    const x = a.embed(f.text); const y = b.embed(f.text);
    let d = 0, nx = 0, ny = 0; for (let i = 0; i < x.length; i++) { d += x[i] * y[i]; nx += x[i] * x[i]; ny += y[i] * y[i]; }
    worst = Math.min(worst, d / Math.sqrt(nx * ny || 1));
  }
  a.close(); b.close();
  console.log(`f16 model file ${(require('node:fs').statSync(join(base, 'm16', 'model.safetensors')).size / 1048576).toFixed(1)} MB; lowest cosine f16 vs f32 over ${Math.min(200, facts.length)} facts: ${worst.toFixed(5)}`);
  process.stdout.write(execFileSync(process.execPath, ['--expose-gc', __filename, file, model, 'f16'], { env: { ...process.env, DOPMEM_BASE: base } }).toString());
}
if (mode === 'f16') { /* the parent owns base */ } else rmSync(base, { recursive: true, force: true });
