// Phase 3 step 2 (ADR 0017): devops-operator's effect ledger (`seen`, `once_post`, `deny`) from a real state file,
// SQLite against the store's key sets as dop's double write lays them out (`fx.seen`: source \0 id; `fx.once_post`;
// `fx.deny` with the reason), with the point reads and the marks.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/dedup.js <a COPY of state.db> [×N]
//
// ×N (default 1) repeats every key N times under new names. Only the copy is written.
'use strict';
const { mkdtempSync, rmSync, copyFileSync, readFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');

const [file, xs = '1'] = process.argv.slice(2);
if (!file) { console.error('usage: node bench/dop/dedup.js <copy of state.db> [xN]'); process.exit(2); }
const X = Number(xs);
const base = mkdtempSync(join(tmpdir(), 'dopdedup-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
db.exec('PRAGMA synchronous = FULL; PRAGMA journal_mode = WAL');
const st = {};
const p = (sql) => (st[sql] ??= db.prepare(sql));
if (X > 1) {
  db.exec('BEGIN');
  for (let k = 1; k < X; k++) {
    db.exec(`INSERT INTO seen (source, id, at, expires) SELECT source, id || '~x${k}', at, expires FROM seen WHERE id NOT LIKE '%~x%'`);
    db.exec(`INSERT INTO once_post (key, at, expires) SELECT key || '~x${k}', at, expires FROM once_post WHERE key NOT LIKE '%~x%'`);
  }
  db.exec('COMMIT');
}
const n = (t) => Number(p(`SELECT COUNT(*) AS n FROM ${t}`).get().n);
const avgKey = Number(p('SELECT AVG(length(source) + 1 + length(id)) AS a FROM seen').get().a ?? 0);
console.log(`## dedup ×${X}: seen ${n('seen')} (keys ${avgKey.toFixed(0)} B on average), once_post ${n('once_post')}, deny ${n('deny')}`);
const anon = () => Number(/RssAnon:\s+(\d+)/.exec(readFileSync('/proc/self/status', 'utf8'))[1]) * 1024;
const kv = Store.open(join(base, 'kw'), { durability: 'group' });
const SEEN = 'fx.seen', ONCE = 'fx.once_post', DENY = 'fx.deny';
const key = (r) => `${r.source}\u0000${r.id}`;
const t0 = process.hrtime.bigint();
const put = (set, rows, entry) => { for (let i = 0; i < rows.length; i += 1000) kv.setPut(set, rows.slice(i, i + 1000).map(entry)); };
const seen = p('SELECT * FROM seen').all();
put(SEEN, seen, (r) => ({ key: key(r), at: Number(r.at), exp: Number(r.expires) }));
put(ONCE, p('SELECT * FROM once_post').all(), (r) => ({ key: r.key, at: Number(r.at), exp: Number(r.expires) }));
put(DENY, p('SELECT * FROM deny').all(), (r) => ({ key: r.key, at: Number(r.at), exp: 0, val: r.reason }));
kv.sync();
console.log(`copy: ${(Number(process.hrtime.bigint() - t0) / 1e6).toFixed(0)} ms; key sets ${(kv.setMemory() / 1048576).toFixed(2)} MB in memory (${(kv.setMemory() / Math.max(1, seen.length)).toFixed(0)} B a seen key)`);

function time(N, fn) {
  const t = new Array(N);
  for (let i = 0; i < Math.min(N, 200); i++) fn(i);
  for (let i = 0; i < N; i++) { const a = process.hrtime.bigint(); fn(i); t[i] = Number(process.hrtime.bigint() - a) / 1000; }
  t.sort((x, y) => x - y);
  return { p50: t[Math.floor(N * 0.5)], p99: t[Math.min(N - 1, Math.floor(N * 0.99))] };
}
const row = (name, a) => console.log(`${name.padEnd(58)} p50 ${a.p50.toFixed(2).padStart(8)} µs  p99 ${a.p99.toFixed(2).padStart(8)} µs`);
const now = Date.now();
const S = (i) => seen[(i * 7919) % seen.length];
const miss = (i) => ({ source: 'gitea', id: `never-${i}` });
const hasSql = (r) => !!p('SELECT 1 AS x FROM seen WHERE source = ? AND id = ? AND expires > ?').get(r.source, r.id, now);
const hasStore = (r) => { const e = kv.setGet(SEEN, key(r)); return !!e && (e.exp === 0 || e.exp > now); };
for (let i = 0; i < Math.min(seen.length, 2000); i++) { if (hasSql(S(i)) !== hasStore(S(i))) throw new Error(`seen? ${i}: the store and SQLite differ`); if (hasSql(miss(i)) !== hasStore(miss(i))) throw new Error('miss differs'); }
const N = 20000;
row('seen? (a key that is there)  SQLite', time(N, (i) => hasSql(S(i))));
row('seen? (a key that is there)  store setGet', time(N, (i) => hasStore(S(i))));
row('seen? (a key that is not)  SQLite', time(N, (i) => hasSql(miss(i))));
row('seen? (a key that is not)  store setGet', time(N, (i) => hasStore(miss(i))));
const deny = p('SELECT key FROM deny').all().map((r) => r.key);
const dkeys = (i) => [`repo:none-${i}`, deny[i % Math.max(1, deny.length)] ?? 'x', `ns:none-${i}`];
row('denied? (3 keys)  SQLite', time(N, (i) => { const k = dkeys(i); return p(`SELECT key, reason FROM deny WHERE key IN (?, ?, ?) ORDER BY key LIMIT 1`).get(...k); }));
row('denied? (3 keys)  store setFirst', time(N, (i) => kv.setFirst(DENY, dkeys(i).sort(), 0)));
const markSql = p(`INSERT INTO seen (source, id, at, expires) VALUES (?, ?, ?, ?) ON CONFLICT (source, id) DO UPDATE SET at = excluded.at, expires = excluded.expires WHERE seen.expires <= excluded.at`);
row('mark seen (new key, fsync)  SQLite', time(2000, (i) => markSql.run('bench', `new-${i}`, now, now + 86_400_000)));
row('mark seen (new key, fsync)  store setMark', time(2000, (i) => kv.setMark(SEEN, `bench\u0000new-${i}`, { at: now, exp: now + 86_400_000, now })));
row('mark seen (already there)  SQLite', time(N, (i) => markSql.run(S(i).source, S(i).id, now, now + 86_400_000)));
row('mark seen (already there)  store setMark', time(N, (i) => kv.setMark(SEEN, key(S(i)), { at: now, exp: now + 86_400_000, now })));
const s = kv.stats();
console.log(`store: ${s.setKeys} keys, log ${(s.walBytes / 1024).toFixed(0)} kB`);
kv.close(); db.close();
{
  const { execFileSync } = require('node:child_process');
  const out = execFileSync(process.execPath, ['--expose-gc', '-e', `const { Store } = require(${JSON.stringify(require.resolve('../../bindings/node'))}); const fs = require('node:fs'); const anon = () => Number(/RssAnon:\\s+(\\d+)/.exec(fs.readFileSync('/proc/self/status', 'utf8'))[1]) * 1024; const k = Store.open(${JSON.stringify(join(base, 'kw2'))}); k.close(); gc(); const r1 = process.memoryUsage().rss, a1 = anon(); const s = Store.open(${JSON.stringify(join(base, 'kw'))}, { durability: 'never' }); const r2 = process.memoryUsage().rss, a2 = anon(); console.log([r2 - r1, a2 - a1].map((x) => (x / 1048576).toFixed(1)).join(' ')); s.close();`], { encoding: 'utf8' }).trim().split(' ');
  console.log(`store opened alone: +${out[0]} MB RSS (+${out[1]} MB anonymous)`);
}
rmSync(base, { recursive: true, force: true });
