// Phase 3 step 1 (ADR 0017): devops-operator's worker sessions (`session_events`) from a real state file, SQLite against
// the store laid out as dop's double write lays it out: every event a record (`agent.session_events`, SQLite's seq,
// ordered indexes (task, seq), (task, step, seq), (seq)) and every event as it came in the chain of the same name (all
// but the text, which it keeps as a SHA-256), and the newest seq of each task (`agent.session_heads`, unique task, an
// ordered index (seq)), with the reads of the session pages and the write of one event.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/sessions.js <a COPY of state.db> [×N] [cold | lean]
//
// ×N (default 1) repeats every task N times under new names. `cold`: the events collection keeps its bodies on disk
// (`coldBodies`, a memory-mapped segment written at compaction); `lean`: that and no per-field index (`fieldIndex:
// false`), as dop lays the part out. The page reads are also timed in turns with SQLite's (same load on the machine
// for both). Only the copy is written.
'use strict';
const { mkdtempSync, rmSync, copyFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { createHash } = require('node:crypto');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');
const { canonicalJson } = require('./workloads');

const [file, xs = '1', mode = ''] = process.argv.slice(2);
const COLD = mode === 'cold' || mode === 'lean';
// `lean`: also no per-field index (`fieldIndex: false`): the collection is read by its ordered indexes only, as dop reads it
const LEAN = mode === 'lean';
if (!file) { console.error('usage: node bench/dop/sessions.js <copy of state.db> [xN]'); process.exit(2); }
const X = Number(xs);
const base = mkdtempSync(join(tmpdir(), 'dopsess-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
db.exec('PRAGMA synchronous = FULL; PRAGMA journal_mode = WAL');
const st = {};
const p = (sql) => (st[sql] ??= db.prepare(sql));
if (X > 1) {
  db.exec('BEGIN');
  for (let k = 1; k < X; k++) {
    db.exec(`INSERT INTO session_events (task, at, step, kind, stream, ref, text, data, bytes, trimmed) SELECT task || '~x${k}', at, step, kind, stream, ref, text, data, bytes, trimmed FROM session_events WHERE task NOT LIKE '%~x%' ORDER BY seq`);
  }
  db.exec('COMMIT');
}
const n = (t) => Number(p(`SELECT COUNT(*) AS n FROM ${t}`).get().n);
const tasks = p('SELECT DISTINCT task FROM session_events ORDER BY task').all().map((r) => r.task);
const steps = p('SELECT DISTINCT task, step FROM session_events WHERE step IS NOT NULL ORDER BY task, step').all();
const top = Number(p('SELECT MAX(seq) AS m FROM session_events').get().m);
const bytes = Number(p('SELECT SUM(length(text)) AS b FROM session_events').get().b);
console.log(`## sessions ×${X}${COLD ? ' (bodies on disk)' : ''}${LEAN ? ' (no field index)' : ''}: ${n('session_events')} events of ${tasks.length} tasks, ${(bytes / 1024).toFixed(0)} kB of text`);

const sha = (s) => createHash('sha256').update(s).digest('hex');
const GENESIS = '0'.repeat(64);
const COLL = 'agent.session_events';
const HEADS = 'agent.session_heads';
const kv = Store.open(join(base, 'kw'), { durability: 'group' });
const record = (r) => ({ id: r.seq, body: canonicalJson(r), fields: { task: r.task, seq: r.seq, ...(r.step == null ? {} : { step: r.step }) } });
const link = (r) => ({
  at: r.at, task: r.task, actor: 'worker', kind: `session.${r.kind}`,
  data: { seq: r.seq, step: r.step ?? null, stream: r.stream ?? null, ref: r.ref ?? null, data: r.data == null ? null : JSON.parse(r.data), bytes: r.bytes + (r.trimmed ?? 0), ...(r.trimmed == null ? { text: sha(r.text) } : { trimmed: r.trimmed }) },
});
const chain = (rows) => {
  const last = kv.chainLast(COLL);
  let prev = last.seq ? last.hash : GENESIS, seq = last.seq;
  kv.chainImportMany(COLL, rows.map((r) => {
    const x = link(r); seq++;
    const hash = sha(canonicalJson({ seq, at: x.at, task: x.task, actor: x.actor, kind: x.kind, data: x.data, prev }));
    const out = { seq, at: x.at, task: x.task, actor: x.actor, kind: x.kind, data: canonicalJson(x.data), prev, hash };
    prev = hash;
    return out;
  }));
};
const rss0 = process.memoryUsage().rss;
const t0 = process.hrtime.bigint();
kv.schemaSet(COLL, { version: 1, ...(COLD ? { coldBodies: true } : {}), ...(LEAN ? { fieldIndex: false } : {}), indexes: [{ name: 'by_task', fields: ['task', 'seq'] }, { name: 'by_step', fields: ['task', 'step', 'seq'] }, { name: 'by_seq', fields: ['seq'] }] });
kv.schemaSet(HEADS, { version: 1, unique: [{ name: 'task', fields: ['task'] }], indexes: [{ name: 'by_seq', fields: ['seq'] }] });
const all = p('SELECT * FROM session_events ORDER BY seq').all();
for (let i = 0; i < all.length; i += 500) { const part = all.slice(i, i + 500); kv.put(COLL, part.map(record)); chain(part); }
const head = (task) => { const top = p('SELECT MAX(seq) AS seq FROM session_events WHERE task = ?').get(task).seq; const have = kv.getUnique(HEADS, 'task', [task]); kv.put(HEADS, [{ id: have?.id ?? kv.seqNext(HEADS), body: canonicalJson({ task, seq: top }), fields: { task, seq: top } }]); };
for (const t of p('SELECT DISTINCT task FROM session_events').all()) head(t.task);
kv.sync();
console.log(`copy: ${(Number(process.hrtime.bigint() - t0) / 1e6).toFixed(0)} ms, +${((process.memoryUsage().rss - rss0) / 1048576).toFixed(1)} MB RSS, store v3 ${kv.stats().v3}`);

function time(N, fn) {
  const t = new Array(N);
  for (let i = 0; i < Math.min(N, 30); i++) fn(i);
  for (let i = 0; i < N; i++) { const a = process.hrtime.bigint(); fn(i); t[i] = Number(process.hrtime.bigint() - a) / 1000; }
  t.sort((x, y) => x - y);
  return { p50: t[Math.floor(N * 0.5)], p99: t[Math.min(N - 1, Math.floor(N * 0.99))] };
}
// two reads timed in turns (a, b, a, b…), so both see the same load on the machine: their p99 compare fairly
function pair(N, fa, fb) {
  const ta = new Array(N), tb = new Array(N);
  for (let i = 0; i < Math.min(N, 30); i++) { fa(i); fb(i); }
  for (let i = 0; i < N; i++) {
    let x = process.hrtime.bigint(); fa(i); ta[i] = Number(process.hrtime.bigint() - x) / 1000;
    x = process.hrtime.bigint(); fb(i); tb[i] = Number(process.hrtime.bigint() - x) / 1000;
  }
  const q = (t) => { t.sort((x, y) => x - y); return { p50: t[Math.floor(N * 0.5)], p99: t[Math.min(N - 1, Math.floor(N * 0.99))] }; };
  return [q(ta), q(tb)];
}
const row = (name, a) => console.log(`${name.padEnd(58)} p50 ${a.p50.toFixed(1).padStart(8)} µs  p99 ${a.p99.toFixed(1).padStart(8)} µs`);
const bodies = (ids) => kv.getBodies(COLL, ids).map((b) => JSON.parse(b));
const T = (i) => tasks[i % tasks.length];
const S = (i) => steps[i % steps.length];
const evSql = (task, after, limit) => p('SELECT * FROM session_events WHERE task = ? AND seq > ? ORDER BY seq LIMIT ?').all(task, after, limit);
const evStore = (task, after, limit) => bodies(kv.listIndex(COLL, { index: 'by_task', prefix: [task], gte: after + 1, limit }));
const evJson = (task, after, limit) => kv.listIndexJson(COLL, { index: 'by_task', prefix: [task], gte: after + 1, limit });
const stepSql = (s, limit) => p('SELECT * FROM session_events WHERE task = ? AND seq > 0 AND step = ? ORDER BY seq LIMIT ?').all(s.task, s.step, limit);
const stepStore = (s, limit) => bodies(kv.listIndex(COLL, { index: 'by_step', prefix: [s.task, s.step], gte: 1, limit }));
const stepJson = (s, limit) => kv.listIndexJson(COLL, { index: 'by_step', prefix: [s.task, s.step], gte: 1, limit });
const headsSql = (after) => p('SELECT task, MAX(seq) AS seq FROM session_events WHERE seq > ? GROUP BY task ORDER BY task LIMIT 500').all(after).map((r) => ({ task: r.task, seq: r.seq }));
const headsEvents = (after) => { const m = new Map(); for (const r of bodies(kv.listIndex(COLL, { index: 'by_seq', gte: after + 1, limit: 1e6 }))) m.set(r.task, Math.max(m.get(r.task) ?? 0, r.seq)); return [...m.keys()].sort().slice(0, 500).map((task) => ({ task, seq: m.get(task) })); };
const headsStore = (after) => kv.getBodies(HEADS, kv.listIndex(HEADS, { index: 'by_seq', gte: after + 1, limit: 1e6 })).map((b) => JSON.parse(b)).sort((a, b) => (a.task < b.task ? -1 : a.task > b.task ? 1 : 0)).slice(0, 500);
const lastSql = () => Number(p('SELECT MAX(seq) AS seq FROM session_events').get().seq ?? 0);
const lastStore = () => kv.listIndex(COLL, { index: 'by_seq', desc: true, limit: 1 })[0] ?? 0;
const same = (a, b, what) => { if (canonicalJson(a) !== canonicalJson(b)) throw new Error(`${what}: the store and SQLite differ`); };
for (let i = 0; i < Math.min(tasks.length, 50); i++) { same(evSql(T(i), 0, 2000), evStore(T(i), 0, 2000), `events ${i}`); same(evSql(T(i), 10, 7), evStore(T(i), 10, 7), `page ${i}`); same(evSql(T(i), 0, 2000), evJson(T(i), 0, 2000), `events json ${i}`); }
for (let i = 0; i < Math.min(steps.length, 50); i++) { same(stepSql(S(i), 2000), stepStore(S(i), 2000), `step ${i}`); same(stepSql(S(i), 2000), stepJson(S(i), 2000), `step json ${i}`); }
same(headsSql(top - 50), headsStore(top - 50), 'heads'); same(headsSql(top - 50), headsEvents(top - 50), 'heads from the events'); same(headsSql(0), headsStore(0), 'all heads'); same(lastSql(), lastStore(), 'last');

const N = 2000;
{
  const ascii = all.filter((r) => /^[\x00-\x7f]*$/.test(canonicalJson(r))).length;
  console.log(`bodies of ASCII only: ${ascii} of ${all.length}`);
  for (const [name, fa, fb] of [
    ['events of a task (all, ≤ 2000)', (i) => evSql(T(i), 0, 2000), (i) => evJson(T(i), 0, 2000)],
    ['a page of 500 after a cursor', (i) => evSql(T(i), 20, 500), (i) => evJson(T(i), 20, 500)],
    ['events of one step', (i) => stepSql(S(i), 2000), (i) => stepJson(S(i), 2000)],
  ]) {
    const [a, b] = pair(5000, fa, fb);
    row(`${name}  in turns: SQLite`, a);
    row(`${name}  in turns: store listIndexJson`, b);
  }
}
row('events of a task (all, ≤ 2000)  SQLite', time(N, (i) => evSql(T(i), 0, 2000)));
row('events of a task (all, ≤ 2000)  store index (task, seq)', time(N, (i) => evStore(T(i), 0, 2000)));
row('events of a task (all, ≤ 2000)  store listIndexJson', time(N, (i) => evJson(T(i), 0, 2000)));
row('a page of 500 after a cursor  SQLite', time(N, (i) => evSql(T(i), 20, 500)));
row('a page of 500 after a cursor  store', time(N, (i) => evStore(T(i), 20, 500)));
row('a page of 500 after a cursor  store listIndexJson', time(N, (i) => evJson(T(i), 20, 500)));
row('events of one step  SQLite', time(N, (i) => stepSql(S(i), 2000)));
row('events of one step  store index (task, step, seq)', time(N, (i) => stepStore(S(i), 2000)));
row('events of one step  store listIndexJson', time(N, (i) => stepJson(S(i), 2000)));
row('heads: tasks with events after the last 50  SQLite', time(N, () => headsSql(top - 50)));
row('heads: tasks with events after the last 50  store, events (seq)', time(N, () => headsEvents(top - 50)));
row('heads: tasks with events after the last 50  store, heads (seq)', time(N, () => headsStore(top - 50)));
row('newest seq  SQLite', time(N, () => lastSql()));
row('newest seq  store', time(N, () => lastStore()));
// one event recorded, as appendSession writes it, and as the double write applies it (record + chain row, group commit)
let at = Date.now();
const text = 'x'.repeat(300);
row('record an event (event + session row)  SQLite', time(500, (i) => {
  at += 100; const task = T(i);
  db.exec('BEGIN');
  p("INSERT INTO session_events (task, at, step, kind, stream, ref, text, data, bytes) VALUES (?, ?, 's1', 'out', 'stdout', NULL, ?, NULL, ?)").run(task, at, text, text.length);
  p('UPDATE sessions SET updated = ?, events = events + 1, bytes = bytes + ? WHERE task = ?').run(at, text.length, task);
  db.exec('COMMIT');
}));
let applied = top;
row('record an event (the same row applied: record + chain)  store', time(500, () => {
  const r = p('SELECT * FROM session_events WHERE seq > ? ORDER BY seq LIMIT 1').get(applied);
  kv.put(COLL, [record(r)]); chain([r]); head(r.task); applied = r.seq;
}));
const s = kv.stats();
const tv = process.hrtime.bigint();
const v = kv.chainVerify(COLL);
console.log(`store: ${s.docs} records, ${s.chainRows} chain rows (${(s.chainBytes / Math.max(1, s.chainRows)).toFixed(0)} B a row), log ${(s.walBytes / 1024).toFixed(0)} kB, body segment ${(s.coldBytes / 1024).toFixed(0)} kB (${(s.coldRamBytes / 1024).toFixed(0)} kB since); chain verify ${v.ok} in ${(Number(process.hrtime.bigint() - tv) / 1e6).toFixed(1)} ms`);
// retention: a signed checkpoint keeps the newest 1 000 rows of the chain
if (kv.chainCheckpoint) {
  const key = Buffer.from('bench checkpoint key, 32 bytes!!');
  const before = kv.stats().chainBytes;
  const tc = process.hrtime.bigint();
  const c = kv.chainCheckpoint(COLL, Math.max(1, s.chainRows - 1000), { keyId: 'bench', key });
  const ms = Number(process.hrtime.bigint() - tc) / 1e6;
  const tv2 = process.hrtime.bigint();
  const v2 = kv.chainVerify(COLL, { bench: key });
  console.log(`chain checkpoint at ${c.seq} (${c.rows} rows closed): ${ms.toFixed(1)} ms, chain file ${(before / 1024).toFixed(0)} → ${(kv.stats().chainBytes / 1024).toFixed(0)} kB; verify ${v2.ok} from ${v2.from} in ${(Number(process.hrtime.bigint() - tv2) / 1e6).toFixed(1)} ms`);
}
kv.close(); db.close();
// what the store itself holds: a second process opens the store directory alone and reads nothing
{
  const { execFileSync } = require('node:child_process');
  const out = execFileSync(process.execPath, ['--expose-gc', '-e', `const { Store } = require(${JSON.stringify(require.resolve('../../bindings/node'))}); const fs = require('node:fs'); const anon = () => Number(/RssAnon:\\s+(\\d+)/.exec(fs.readFileSync('/proc/self/status', 'utf8'))[1]) * 1024; const k = Store.open(${JSON.stringify(join(base, 'kw2'))}); k.close(); gc(); const r1 = process.memoryUsage().rss, a1 = anon(); const s = Store.open(${JSON.stringify(join(base, 'kw'))}, { durability: 'never' }); const r2 = process.memoryUsage().rss, a2 = anon(); const t = s.listIndex(${JSON.stringify(COLL)}, { index: 'by_seq', limit: 1e7 }); for (let i = 0; i < t.length; i += 500) s.getJson(${JSON.stringify(COLL)}, t.slice(i, i + 500)); gc(); const r3 = process.memoryUsage().rss, a3 = anon(); console.log([r2 - r1, a2 - a1, r3 - r1, a3 - a1].map((x) => (x / 1048576).toFixed(1)).join(' ')); s.close();`], { encoding: 'utf8' }).trim().split(' ');
  console.log(`store opened alone: +${out[0]} MB RSS (+${out[1]} MB anonymous); after reading every body: +${out[2]} MB RSS (+${out[3]} MB anonymous)`);
}
rmSync(base, { recursive: true, force: true });
