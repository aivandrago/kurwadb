// Phase 3 step 1 (ADR 0017): devops-operator's machine telemetry (what skt-agent reports from plain machines) from a
// real state file, SQLite against the store laid out as dop's double write lays it out (`tele.machines` with a unique
// key (workspace, source, node), `tele.machine_events` by SQLite's id with an ordered index (workspace, source, node,
// at), `tele.machine_gauge_day`: one record per machine and UTC day with that day's quarter-hour slots, a unique key and
// an ordered index (workspace, source, node, day); `ROWS=1` lays the gauge out one record a slot instead), with the reads of
// its pages: the machines of a source, the 24 hours of every machine of a source (the operator dashboard), one
// server's 24 hours, 30 days of one machine, and the write of one report.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/fleet.js <a COPY of state.db> [×N]
//
// ×N (default 1) repeats every machine N times under new names. Only the copy is written.
'use strict';
const { mkdtempSync, rmSync, copyFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');
const { canonicalJson } = require('./workloads');

const [file, xs = '1'] = process.argv.slice(2);
if (!file) { console.error('usage: node bench/dop/fleet.js <copy of state.db> [xN]'); process.exit(2); }
const X = Number(xs);
const base = mkdtempSync(join(tmpdir(), 'dopfleet-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
db.exec('PRAGMA synchronous = FULL; PRAGMA journal_mode = WAL');
const st = {};
const p = (sql) => (st[sql] ??= db.prepare(sql));
if (X > 1) {
  db.exec('BEGIN');
  for (let k = 1; k < X; k++) {
    db.exec(`INSERT INTO machines SELECT workspace, source, node || '#${k}', at, report FROM machines WHERE node NOT LIKE '%#%'`);
    db.exec(`INSERT INTO machine_gauge SELECT workspace, source, node || '#${k}', slot, improvement FROM machine_gauge WHERE node NOT LIKE '%#%'`);
    db.exec(`INSERT INTO machine_events (workspace, source, node, at, reason, message) SELECT workspace, source, node || '#${k}', at, reason, message FROM machine_events WHERE node NOT LIKE '%#%' ORDER BY id`);
  }
  db.exec('COMMIT');
}
const n = (t) => Number(p(`SELECT COUNT(*) AS n FROM ${t}`).get().n);
const machines = p('SELECT workspace, source, node FROM machines ORDER BY workspace, source, node').all();
const sources = p('SELECT DISTINCT workspace, source FROM machines ORDER BY workspace, source').all();
const top = Number(p('SELECT MAX(slot) AS s FROM machine_gauge').get().s);
console.log(`## fleet ×${X}: ${n('machines')} machines, ${n('machine_events')} events, ${n('machine_gauge')} gauge slots, ${sources.length} sources`);

const kv = Store.open(join(base, 'kw'), { durability: 'group' });
const ROWS = process.env.ROWS === '1';
const DAY = 86_400_000;
const dayOf = (slot) => Math.floor(slot / DAY) * DAY;
const C = { machines: 'tele.machines', events: 'tele.machine_events', gauge: ROWS ? 'tele.machine_gauge' : 'tele.machine_gauge_day' };
const SCHEMAS = {
  [C.machines]: { version: 1, unique: [{ name: 'key', fields: ['workspace', 'source', 'node'] }], indexes: [{ name: 'by_source', fields: ['workspace', 'source', 'node'] }] },
  [C.events]: { version: 1, indexes: [{ name: 'by_node', fields: ['workspace', 'source', 'node', 'at'] }] },
  [C.gauge]: ROWS
    ? { version: 1, unique: [{ name: 'key', fields: ['workspace', 'source', 'node', 'slot'] }], indexes: [{ name: 'by_node', fields: ['workspace', 'source', 'node', 'slot'] }] }
    : { version: 1, unique: [{ name: 'key', fields: ['workspace', 'source', 'node', 'day'] }], indexes: [{ name: 'by_node', fields: ['workspace', 'source', 'node', 'day'] }] },
};
const fields = (r) => ({ workspace: r.workspace, source: r.source, node: r.node, ...(r.slot !== undefined ? { slot: r.slot } : {}), ...(r.day !== undefined ? { day: r.day } : {}), ...(r.id !== undefined ? { at: r.at } : {}) });
const gaugeDay = (rows) => { const b = { workspace: rows[0].workspace, source: rows[0].source, node: rows[0].node, day: dayOf(rows[0].slot), slots: rows.map((r) => [r.slot, r.improvement]) }; return { body: canonicalJson(b), fields: fields(b) }; };
const putGauge = (rows) => {
  if (ROWS) { for (let i = 0; i < rows.length; i += 1000) { const part = rows.slice(i, i + 1000); const first = kv.seqNext(C.gauge, part.length); kv.put(C.gauge, part.map((r, j) => ({ id: first + j, body: canonicalJson(r), fields: fields(r) }))); } return; }
  const days = []; let cur = [], key = '';
  for (const r of rows) { const k = `${r.workspace}\u001f${r.source}\u001f${r.node}\u001f${dayOf(r.slot)}`; if (k !== key && cur.length) { days.push(cur); cur = []; } key = k; cur.push(r); }
  if (cur.length) days.push(cur);
  const first = kv.seqNext(C.gauge, days.length);
  for (let i = 0; i < days.length; i += 500) kv.put(C.gauge, days.slice(i, i + 500).map((d, j) => ({ id: first + i + j, ...gaugeDay(d) })));
};
const rss0 = process.memoryUsage().rss;
const t0 = process.hrtime.bigint();
for (const [c, d] of Object.entries(SCHEMAS)) kv.schemaSet(c, d);
{
  const rows = p('SELECT * FROM machines').all();
  const first = kv.seqNext(C.machines, rows.length);
  kv.put(C.machines, rows.map((r, j) => ({ id: first + j, body: canonicalJson(r), fields: fields(r) })));
}
putGauge(p('SELECT * FROM machine_gauge ORDER BY workspace, source, node, slot').all());
const evRows = p('SELECT * FROM machine_events ORDER BY id').all();
for (let i = 0; i < evRows.length; i += 500) kv.put(C.events, evRows.slice(i, i + 500).map((r) => ({ id: r.id, body: canonicalJson(r), fields: fields(r) })));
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
const M = (i) => machines[i % machines.length];
const S = (i) => sources[i % sources.length];
const since24 = top - 24 * 3_600_000;
const since30 = top - 30 * 86_400_000;
const sqlEvents = 'SELECT * FROM machine_events WHERE workspace = ? AND source = ? AND node = ? AND at >= ? ORDER BY at DESC, id DESC LIMIT 200';
const sqlGauge = 'SELECT * FROM machine_gauge WHERE workspace = ? AND source = ? AND node = ? AND slot >= ? ORDER BY slot';
const histSql = (m, since) => [p(sqlEvents).all(m.workspace, m.source, m.node, since), p(sqlGauge).all(m.workspace, m.source, m.node, since)];
const gaugeStore = (m, since) => {
  if (ROWS) return bodies(C.gauge, kv.listIndex(C.gauge, { index: 'by_node', prefix: [m.workspace, m.source, m.node], gte: since, limit: 1e6 }));
  const out = [];
  for (const g of bodies(C.gauge, kv.listIndex(C.gauge, { index: 'by_node', prefix: [m.workspace, m.source, m.node], gte: dayOf(since), limit: 1e6 }))) for (const [slot, improvement] of g.slots) if (slot >= since) out.push({ workspace: g.workspace, source: g.source, node: g.node, slot, improvement });
  return out;
};
const histStore = (m, since) => [
  bodies(C.events, kv.listIndex(C.events, { index: 'by_node', prefix: [m.workspace, m.source, m.node], gte: since, desc: true, limit: 200 })),
  gaugeStore(m, since),
];
// as dop answers it: the node, the time and the report (kept as JSON text in both)
const machine = (x) => ({ workspace: x.workspace, source: x.source, node: x.node, at: x.at, report: JSON.parse(x.report) });
const listSql = (s) => p('SELECT * FROM machines WHERE workspace = ? AND source = ? ORDER BY node').all(s.workspace, s.source).map(machine);
const listStore = (s) => bodies(C.machines, kv.listIndex(C.machines, { index: 'by_source', prefix: [s.workspace, s.source], limit: 1e6 })).map(machine);
const same = (a, b, what) => { if (canonicalJson(a) !== canonicalJson(b)) throw new Error(`${what}: the store and SQLite differ`); };
for (let i = 0; i < Math.min(machines.length, 50); i++) { same(histSql(M(i), since30), histStore(M(i), since30), `history ${i}`); same(histSql(M(i), 0), histStore(M(i), 0), `all of ${i}`); }
for (let i = 0; i < sources.length; i++) same(listSql(S(i)), listStore(S(i)), `machines ${i}`);

const N = 2000;
row('machines of a source  SQLite', time(N, (i) => listSql(S(i))));
row('machines of a source  store index (ws, source, node)', time(N, (i) => listStore(S(i))));
row('24 h of every machine of a source  SQLite', time(N / 4, (i) => { const s = S(i); for (const m of listSql(s)) histSql(m, since24); }));
row('24 h of every machine of a source  store', time(N / 4, (i) => { const s = S(i); for (const m of listStore(s)) histStore(m, since24); }));
row('24 h of one machine  SQLite', time(N, (i) => histSql(M(i), since24)));
row('24 h of one machine  store index (ws, source, node, slot | at)', time(N, (i) => histStore(M(i), since24)));
row('30 days of one machine  SQLite', time(N, (i) => histSql(M(i), since30)));
row('30 days of one machine  store', time(N, (i) => histStore(M(i), since30)));
// one report recorded, as putMachineReport writes it and as the double write applies it (group commit on the store)
let at = top + 15 * 60_000;
let evAt = Number(p('SELECT COALESCE(MAX(id), 0) AS m FROM machine_events').get().m);
const QUARTER = 15 * 60_000;
row('record a report (machine, gauge, 2 events, retention)  SQLite', time(300, (i) => {
  at += 60_000; const m = M(i);
  db.exec('BEGIN');
  p('INSERT INTO machines (workspace, source, node, at, report) VALUES (?, ?, ?, ?, ?) ON CONFLICT (workspace, source, node) DO UPDATE SET at = excluded.at, report = excluded.report').run(m.workspace, m.source, m.node, at, JSON.stringify({ node: m.node, at, improvement: 0.12, sysctl: { 'net.core.somaxconn': 4096 } }));
  p('INSERT INTO machine_gauge (workspace, source, node, slot, improvement) VALUES (?, ?, ?, ?, ?) ON CONFLICT DO UPDATE SET improvement = excluded.improvement').run(m.workspace, m.source, m.node, Math.floor(at / QUARTER) * QUARTER, 0.12);
  const ins = p('INSERT OR IGNORE INTO machine_events (workspace, source, node, at, reason, message) VALUES (?, ?, ?, ?, ?, ?)');
  ins.run(m.workspace, m.source, m.node, at, 'Tuned', `net.core.somaxconn ${i}`); ins.run(m.workspace, m.source, m.node, at, 'Applied', `sysctl ${i}`);
  p('DELETE FROM machine_events WHERE workspace = ? AND at < ?').run(m.workspace, at - 365 * 86_400_000);
  p('DELETE FROM machine_gauge WHERE workspace = ? AND slot < ?').run(m.workspace, at - 90 * 86_400_000);
  db.exec('COMMIT');
}));
row('record a report (the same rows applied)  store', time(300, (i) => {
  const m = M(i);
  const mr = p('SELECT * FROM machines WHERE workspace = ? AND source = ? AND node = ?').get(m.workspace, m.source, m.node);
  const have = kv.getUnique(C.machines, 'key', [m.workspace, m.source, m.node]);
  kv.put(C.machines, [{ id: have?.id ?? kv.seqNext(C.machines), body: canonicalJson(mr), fields: fields(mr) }]);
  const g = p('SELECT * FROM machine_gauge WHERE workspace = ? AND source = ? AND node = ? ORDER BY slot DESC LIMIT 1').get(m.workspace, m.source, m.node);
  if (ROWS) {
    const hg = kv.getUnique(C.gauge, 'key', [g.workspace, g.source, g.node, g.slot]);
    kv.put(C.gauge, [{ id: hg?.id ?? kv.seqNext(C.gauge), body: canonicalJson(g), fields: fields(g) }]);
  } else {
    // the slot's day is made again from SQLite (as dop applies it): up to 96 slots
    const d = dayOf(g.slot);
    const rows = p('SELECT * FROM machine_gauge WHERE workspace = ? AND source = ? AND node = ? AND slot >= ? AND slot < ? ORDER BY slot').all(g.workspace, g.source, g.node, d, d + DAY);
    const hg = kv.getUnique(C.gauge, 'key', [g.workspace, g.source, g.node, d]);
    kv.put(C.gauge, [{ id: hg?.id ?? kv.seqNext(C.gauge), ...gaugeDay(rows) }]);
  }
  const ev = p('SELECT * FROM machine_events WHERE id > ? ORDER BY id LIMIT 2').all(evAt);
  if (ev.length) { kv.put(C.events, ev.map((r) => ({ id: r.id, body: canonicalJson(r), fields: fields(r) }))); evAt = ev.at(-1).id; }
}));
const s = kv.stats();
console.log(`store: ${s.docs} records, log ${(s.walBytes / 1024).toFixed(0)} kB`);
kv.close(); db.close();
// what the store itself holds: a second process opens the store directory alone and reads nothing
{
  const { execFileSync } = require('node:child_process');
  const out = execFileSync(process.execPath, ['-e', `const { Store } = require(${JSON.stringify(require.resolve('../../bindings/node'))}); const r0 = process.memoryUsage().rss; const k = Store.open(${JSON.stringify(join(base, 'kw2'))}); k.close(); global.gc?.(); const r1 = process.memoryUsage().rss; const s = Store.open(${JSON.stringify(join(base, 'kw'))}, { durability: 'never' }); const r2 = process.memoryUsage().rss; console.log(((r2 - r1) / 1048576).toFixed(1)); s.close();`], { encoding: 'utf8' }).trim();
  console.log(`store opened alone: +${out} MB RSS`);
}
rmSync(base, { recursive: true, force: true });
