// Phase 3 step 1 (ADR 0017): devops-operator's poller telemetry from a real state file, SQLite against the store laid
// out as dop's double write lays it out (`tele.poller_run` a ring of 50 a component, `tele.poller_hour` and
// `tele.poller_day` records with a unique key and ordered indexes both ways), with the reads of its Health pages.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/pollers.js <a COPY of state.db> [×N]
//
// ×N (default 1) repeats every component N times under new names. Only the copy is written.
'use strict';
const { mkdtempSync, rmSync, copyFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');
const { canonicalJson } = require('./workloads');

const [file, xs = '1'] = process.argv.slice(2);
if (!file) { console.error('usage: node bench/dop/pollers.js <copy of state.db> [xN]'); process.exit(2); }
const X = Number(xs);
const base = mkdtempSync(join(tmpdir(), 'doppoll-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
db.exec('PRAGMA synchronous = FULL; PRAGMA journal_mode = WAL');
const st = {};
const p = (sql) => (st[sql] ??= db.prepare(sql));
if (X > 1) {
  db.exec('BEGIN');
  for (let k = 1; k < X; k++) {
    db.exec(`INSERT INTO poller_day SELECT component || '#${k}', day, runs, errors, read, by_code, by_model, last_at, last_ok, last_error, last_read FROM poller_day WHERE component NOT LIKE '%#%'`);
    db.exec(`INSERT INTO poller_hour SELECT component || '#${k}', hour, runs, errors, read, by_code, by_model FROM poller_hour WHERE component NOT LIKE '%#%'`);
    db.exec(`INSERT INTO poller_run (component, at, ms, ok, error, read, by_code, by_model, run) SELECT component || '#${k}', at, ms, ok, error, read, by_code, by_model, run FROM poller_run WHERE component NOT LIKE '%#%' ORDER BY id`);
  }
  db.exec('COMMIT');
}
const n = (t) => Number(p(`SELECT COUNT(*) AS n FROM ${t}`).get().n);
const comps = p('SELECT DISTINCT component FROM poller_day ORDER BY component').all().map((r) => r.component);
const top = p('SELECT MAX(hour) AS h FROM poller_hour').get().h;
const lastDay = p('SELECT MAX(day) AS d FROM poller_day').get().d;
console.log(`## pollers ×${X}: ${n('poller_run')} runs, ${n('poller_hour')} hours, ${n('poller_day')} days, ${comps.length} components`);

const kv = Store.open(join(base, 'kw'), { durability: 'group' });
const SCHEMAS = {
  'tele.poller_day': { version: 1, unique: [{ name: 'key', fields: ['component', 'day'] }], indexes: [{ name: 'by_day', fields: ['day', 'component'] }, { name: 'by_component', fields: ['component', 'day'] }] },
  'tele.poller_hour': { version: 1, unique: [{ name: 'key', fields: ['component', 'hour'] }], indexes: [{ name: 'by_hour', fields: ['hour', 'component'] }, { name: 'by_component', fields: ['component', 'hour'] }] },
  'tele.poller_run': { version: 1, keepLast: { by: ['component'], keep: 50 } },
  'tele.poller_last': { version: 1, unique: [{ name: 'component', fields: ['component'] }] },
};
// the day row of each component with its newest run, as dop keeps it with every day row it applies
const refreshLast = (c) => {
  let best;
  for (const d of kv.getBodies('tele.poller_day', kv.listIndex('tele.poller_day', { index: 'by_component', prefix: [c], limit: 1e6 })).map((b) => JSON.parse(b))) if (!best || d.last_at > best.last_at || (d.last_at === best.last_at && d.day > best.day)) best = d;
  const have = kv.getUnique('tele.poller_last', 'component', [c]);
  if (best) kv.put('tele.poller_last', [{ id: have?.id ?? kv.seqNext('tele.poller_last'), body: canonicalJson(best), fields: { component: c } }]);
};
const rss0 = process.memoryUsage().rss;
const t0 = process.hrtime.bigint();
for (const [c, d] of Object.entries(SCHEMAS)) kv.schemaSet(c, d);
for (const [coll, table, col, fields] of [['tele.poller_day', 'poller_day', 'day', (r) => ({ component: r.component, day: r.day, last_at: r.last_at })], ['tele.poller_hour', 'poller_hour', 'hour', (r) => ({ component: r.component, hour: r.hour })]]) {
  const rows = p(`SELECT * FROM ${table} ORDER BY component, ${col}`).all();
  for (let i = 0; i < rows.length; i += 1000) {
    const part = rows.slice(i, i + 1000);
    const first = kv.seqNext(coll, part.length);
    kv.put(coll, part.map((r, j) => ({ id: first + j, body: canonicalJson(r), fields: fields(r) })));
  }
}
for (const c of comps) refreshLast(c);
const runRows = p('SELECT * FROM poller_run ORDER BY id').all();
for (let i = 0; i < runRows.length; i += 500) kv.put('tele.poller_run', runRows.slice(i, i + 500).map((r) => ({ id: r.id, body: canonicalJson(r), fields: { component: r.component, at: r.at } })));
kv.sync();
console.log(`copy: ${(Number(process.hrtime.bigint() - t0) / 1e6).toFixed(0)} ms, +${((process.memoryUsage().rss - rss0) / 1048576).toFixed(1)} MB RSS, store v3 ${kv.stats().v3}`);

function time(N, fn) {
  const t = new Array(N);
  for (let i = 0; i < Math.min(N, 30); i++) fn(i);
  for (let i = 0; i < N; i++) { const a = process.hrtime.bigint(); fn(i); t[i] = Number(process.hrtime.bigint() - a) / 1000; }
  t.sort((x, y) => x - y);
  return { p50: t[Math.floor(N * 0.5)], p99: t[Math.min(N - 1, Math.floor(N * 0.99))] };
}
const row = (name, a) => console.log(`${name.padEnd(58)} p50 ${a.p50.toFixed(1).padStart(8)} µs  p99 ${a.p99.toFixed(1).padStart(8)} µs`);
const bodies = (coll, ids) => kv.getBodies(coll, ids).map((b) => JSON.parse(b));
const C = (i) => comps[i % comps.length];
const from24 = top - 23 * 3_600_000;
const from30 = new Date(Date.parse(`${lastDay}T00:00:00Z`) - 29 * 86_400_000).toISOString().slice(0, 10);
const same = (a, b, what) => { if (canonicalJson(a) !== canonicalJson(b)) throw new Error(`${what}: the store and SQLite differ`); };
same(p('SELECT * FROM poller_run WHERE component = ? ORDER BY id DESC LIMIT 50').all(C(0)), bodies('tele.poller_run', kv.list('tele.poller_run', { field: 'component', eq: C(0), limit: 1e6 }).sort((a, b) => b - a).slice(0, 50)), 'runs');
same(p('SELECT * FROM poller_hour WHERE hour >= ? ORDER BY hour, component').all(from24), bodies('tele.poller_hour', kv.listIndex('tele.poller_hour', { index: 'by_hour', gte: from24, limit: 1e6 })), 'hours');
same(p('SELECT * FROM poller_day WHERE day >= ? AND component = ? ORDER BY day, component').all(from30, C(1)), bodies('tele.poller_day', kv.listIndex('tele.poller_day', { index: 'by_component', prefix: [C(1)], gte: from30, limit: 1e6 })), 'days');

const N = 2000;
row('runs of a component (50)  SQLite', time(N, (i) => p('SELECT * FROM poller_run WHERE component = ? ORDER BY id DESC LIMIT 50').all(C(i))));
row('runs of a component (50)  store ring', time(N, (i) => bodies('tele.poller_run', kv.list('tele.poller_run', { field: 'component', eq: C(i), limit: 1e6 }).sort((a, b) => b - a).slice(0, 50))));
row('24 hours, all components  SQLite', time(N, () => p('SELECT * FROM poller_hour WHERE hour >= ? ORDER BY hour, component').all(from24)));
row('24 hours, all components  store index (hour, component)', time(N, () => bodies('tele.poller_hour', kv.listIndex('tele.poller_hour', { index: 'by_hour', gte: from24, limit: 1e6 }))));
row('24 hours of a component  SQLite', time(N, (i) => p('SELECT * FROM poller_hour WHERE hour >= ? AND component = ? ORDER BY hour, component').all(from24, C(i))));
row('24 hours of a component  store index (component, hour)', time(N, (i) => bodies('tele.poller_hour', kv.listIndex('tele.poller_hour', { index: 'by_component', prefix: [C(i)], gte: from24, limit: 1e6 }))));
row('30 days, all components  SQLite', time(N, () => p('SELECT * FROM poller_day WHERE day >= ? ORDER BY day, component').all(from30)));
row('30 days, all components  store index (day, component)', time(N, () => bodies('tele.poller_day', kv.listIndex('tele.poller_day', { index: 'by_day', gte: from30, limit: 1e6 }))));
const statsOf = (today, all) => { const l = new Map(); for (const x of all) { const o = l.get(x.component); if (!o || x.last_at > o.last_at) l.set(x.component, x); } return [today.length, l.size]; };
row('stats (today + last day of each)  SQLite', time(N / 2, () => statsOf(p('SELECT * FROM poller_day WHERE day = ?').all(lastDay), p('SELECT p.* FROM poller_day p JOIN (SELECT component, MAX(last_at) AS m FROM poller_day GROUP BY component) q ON p.component = q.component AND p.last_at = q.m').all())));
row('stats (today + last day of each)  store, every day read', time(N / 2, () => statsOf(bodies('tele.poller_day', kv.listIndex('tele.poller_day', { index: 'by_day', prefix: [lastDay], limit: 1e6 })), bodies('tele.poller_day', kv.ids('tele.poller_day')))));
row('stats (today + last day of each)  store, tele.poller_last', time(N / 2, () => statsOf(bodies('tele.poller_day', kv.listIndex('tele.poller_day', { index: 'by_day', prefix: [lastDay], limit: 1e6 })), bodies('tele.poller_last', kv.ids('tele.poller_last')))));
// one run recorded, as addPollerRun writes it and as the double write applies it (the store side without its fsync wait: group commit)
let at = top + 3_600_000;
row('record a run (day + hour upsert, run, ring trim)  SQLite', time(300, (i) => {
  at += 1000; const c = C(i); const day = new Date(at).toISOString().slice(0, 10);
  db.exec('BEGIN');
  p(`INSERT INTO poller_day (component, day, runs, errors, read, by_code, by_model, last_at, last_ok, last_error, last_read) VALUES (?, ?, 1, 0, 1, 1, 0, ?, 1, NULL, 1)
    ON CONFLICT (component, day) DO UPDATE SET runs = runs + 1, read = read + 1, by_code = by_code + 1, last_at = excluded.last_at, last_ok = 1, last_error = NULL, last_read = 1`).run(c, day, at);
  p(`INSERT INTO poller_hour (component, hour, runs, errors, read, by_code, by_model) VALUES (?, ?, 1, 0, 1, 1, 0) ON CONFLICT (component, hour) DO UPDATE SET runs = runs + 1, read = read + 1, by_code = by_code + 1`).run(c, at - (at % 3_600_000));
  p('INSERT INTO poller_run (component, at, ms, ok, error, read, by_code, by_model, run) VALUES (?, ?, 5, 1, NULL, 1, 1, 0, 1)').run(c, at);
  const cut = p('SELECT id FROM poller_run WHERE component = ? ORDER BY id DESC LIMIT 1 OFFSET 50').get(c);
  if (cut) p('DELETE FROM poller_run WHERE component = ? AND id <= ?').run(c, cut.id);
  db.exec('COMMIT');
}));
row('record a run (the same rows applied)  store', time(300, (i) => {
  const c = C(i); const day = new Date(at).toISOString().slice(0, 10); const hour = at - (at % 3_600_000);
  for (const [coll, key, row, fields] of [['tele.poller_day', [c, day], p('SELECT * FROM poller_day WHERE component = ? AND day = ?').get(c, day), (r) => ({ component: r.component, day: r.day, last_at: r.last_at })], ['tele.poller_hour', [c, hour], p('SELECT * FROM poller_hour WHERE component = ? AND hour = ?').get(c, hour), (r) => ({ component: r.component, hour: r.hour })]]) {
    if (!row) continue;
    const have = kv.getUnique(coll, 'key', key);
    kv.put(coll, [{ id: have?.id ?? kv.seqNext(coll), body: canonicalJson(row), fields: fields(row) }]);
  }
  refreshLast(c);
  const r = p('SELECT * FROM poller_run WHERE component = ? ORDER BY id DESC LIMIT 1').get(c);
  kv.put('tele.poller_run', [{ id: r.id, body: canonicalJson(r), fields: { component: r.component, at: r.at } }]);
}));
const s = kv.stats();
console.log(`store: ${s.docs} records, log ${(s.walBytes / 1024).toFixed(0)} kB`);
kv.close(); db.close();
rmSync(base, { recursive: true, force: true });
