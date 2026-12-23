// The rows of ADR 0004 §3 on a real devops-operator state file instead of the synthetic corpus.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/real.js <a COPY of state.db> [model dir] [×N]
//
// Never point it at a live file: it writes (audit appends, spend adds) into the copy it is given. The store is built
// from the copy the way devops-operator's double write copies it (records with the SQLite row as the body, chunk
// vectors only — their text and FTS index stay in SQLite —, the history tables and the audit chain as chains with every
// hash checked, spend as counters). ×N (default 1) repeats the facts and chunks N times with new ids, to see the same
// real shapes at a larger size.
'use strict';
const { mkdtempSync, rmSync, copyFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');
const { canonicalJson, sha, GENESIS } = require('./workloads');

const [file, model, xs = '1'] = process.argv.slice(2);
if (!file) { console.error('usage: node bench/dop/real.js <copy of state.db> [model dir] [xN]'); process.exit(2); }
const X = Number(xs);
const base = mkdtempSync(join(tmpdir(), 'dopreal-'));
copyFileSync(file, join(base, 'state.db'));
const db = new DatabaseSync(join(base, 'state.db'));
db.exec('PRAGMA synchronous = FULL; PRAGMA journal_mode = WAL');
const st = {};
const p = (sql) => (st[sql] ??= db.prepare(sql));
const WS = String(p('SELECT workspace, COUNT(*) AS n FROM knowledge_facts GROUP BY workspace ORDER BY n DESC LIMIT 1').get()?.workspace ?? 'hs');

// ×N: the same rows again under new ids (text varied a little so the duplicate check is not hit)
if (X > 1) {
  db.exec('BEGIN');
  const facts = p('SELECT * FROM knowledge_facts WHERE workspace = ?').all(WS);
  const chunks = p('SELECT * FROM knowledge_chunks WHERE workspace = ?').all(WS);
  for (let k = 1; k < X; k++) {
    for (const f of facts) {
      const r = p(`INSERT INTO knowledge_facts (workspace, node, text, hash, status, always, source, expires, reads, created, updated, by, decided_by, replaces) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, NULL)`)
        .run(WS, f.node, `${f.text} (${k})`, sha(`${f.text}${k}`), f.status, f.always, f.source, f.expires, f.created, f.updated, f.by, f.decided_by);
      p('INSERT INTO knowledge_facts_fts (rowid, text) VALUES (?, ?)').run(Number(r.lastInsertRowid), `${f.text} (${k})`);
    }
    for (const c of chunks) {
      const r = p('INSERT INTO knowledge_chunks (workspace, node, service, repo, path, commit_sha, heading, text, hash, tokens, ord) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)')
        .run(WS, c.node, c.service, c.repo, `${c.path}.${k}`, c.commit_sha, c.heading, c.text, sha(`${c.hash}${k}`), c.tokens, c.ord);
      p('INSERT INTO knowledge_chunks_fts (rowid, heading, text) VALUES (?, ?, ?)').run(Number(r.lastInsertRowid), c.heading, c.text);
    }
  }
  db.exec('COMMIT');
}

const n = (sql, ...a) => Number(p(sql).get(...a).n);
const counts = {
  facts: n('SELECT COUNT(*) AS n FROM knowledge_facts WHERE workspace = ?', WS), chunks: n('SELECT COUNT(*) AS n FROM knowledge_chunks WHERE workspace = ?', WS),
  learned: n('SELECT COUNT(*) AS n FROM knowledge_learned WHERE workspace = ?', WS), audit: n('SELECT COUNT(*) AS n FROM audit'), spend: n('SELECT COUNT(*) AS n FROM spend'),
};
const nodes = p('SELECT DISTINCT node FROM knowledge_facts WHERE workspace = ? UNION SELECT DISTINCT node FROM knowledge_chunks WHERE workspace = ?').all(WS, WS).map((r) => r.node);
const texts = p("SELECT text FROM knowledge_facts WHERE workspace = ? AND status = 'confirmed' ORDER BY id").all(WS).map((r) => r.text);
const Q = (texts.length ? texts : ['deploy', 'restart the runner', 'where are the logs']).map((t) => t.split(/\s+/).slice(0, 6).join(' '));
const factNodes = p("SELECT DISTINCT node FROM knowledge_facts WHERE workspace = ? AND status = 'confirmed'").all(WS).map((r) => r.node);
console.log(`## real state ×${X} (workspace ${WS}): ${counts.facts} facts, ${counts.chunks} chunks, ${counts.learned} learned, ${counts.audit} audit rows, ${counts.spend} spend rows, ${nodes.length} nodes${model ? ', vectors on' : ''}`);

// ------------------------------------------------------------------ build the store from the copy (timed, with RSS)
const STOP = new Set(['an', 'to', 'of', 'in', 'on', 'is', 'it', 'be', 'by', 'at', 'as', 'or', 'if', 'do', 'we', 'me', 'my', 'no', 'so', 'up', 'the', 'and', 'for', 'with', 'this', 'that', 'from', 'are', 'was', 'not', 'but', 'you', 'all', 'can', 'has', 'have', 'its', 'our', 'into', 'out', 'when', 'what', 'which', 'will', 'one', 'there', 'their', 'then', 'than', 'also', 'only', 'how', 'who', 'why', 'where', 'step', 'ticket', 'please']);
const fts = (t) => [...new Set((t.toLowerCase().match(/[\p{L}\p{N}_]{2,}/gu) ?? []).filter((w) => !STOP.has(w)))].slice(0, 32).map((w) => `"${w}"`).join(' OR ');
const rss0 = process.memoryUsage().rss;
let t0 = Date.now();
const kv = Store.open(join(base, 'kw'), { durability: 'group' });
if (model) kv.loadEmbedder(model);
const NEVER = Number.MAX_SAFE_INTEGER;
const fr = p('SELECT * FROM knowledge_facts ORDER BY id').all();
for (let i = 0; i < fr.length; i += 500) kv.put('rec.facts', fr.slice(i, i + 500).map((r) => ({ id: r.id, body: canonicalJson(r), text: r.text, embed: !!model,
  fields: { ws: r.workspace, node: r.node, status: r.status, always: r.always ? 1 : 0, exp: r.expires == null ? NEVER : r.expires, updated: r.updated } })));
const lr = p('SELECT * FROM knowledge_learned ORDER BY id').all();
if (lr.length) kv.put('rec.learned', lr.map((r) => ({ id: r.id, body: canonicalJson(r), fields: { ws: r.workspace, kind: r.kind, key: r.key, status: r.status, updated: r.updated } })));
if (model) {
  const cr = p('SELECT id, node, heading, text, hash FROM knowledge_chunks ORDER BY id').all();
  for (let i = 0; i < cr.length; i += 200) kv.put('vec.chunks', cr.slice(i, i + 200).map((r) => ({ id: r.id, body: r.hash.slice(0, 16), fields: { ws: WS, node: r.node }, vector: kv.embed(`${r.heading}\n${r.text}`) })));
}
const hist = (stream, sql, row) => {
  let prev = GENESIS, seq = 0, out = [];
  for (const r of p(sql).iterate()) {
    const x = row(r); seq++;
    const hash = sha(canonicalJson({ seq, at: x.at, task: null, actor: x.actor, kind: x.kind, data: x.data, prev }));
    out.push({ seq, at: x.at, task: null, actor: x.actor, kind: x.kind, data: canonicalJson(x.data), prev, hash }); prev = hash;
    if (out.length === 1000) { kv.chainImportMany(stream, out); out = []; }
  }
  if (out.length) kv.chainImportMany(stream, out);
};
hist('knowledge.facts', 'SELECT * FROM knowledge_facts_hist ORDER BY id', (r) => ({ at: r.at, actor: r.by, kind: `fact.${r.action}`, data: { id: r.id, fact: r.fact, text: r.text, node: r.node, status: r.status } }));
hist('knowledge.learned', 'SELECT * FROM knowledge_learned_hist ORDER BY id', (r) => ({ at: r.at, actor: r.by, kind: `learned.${r.action}`, data: { id: r.id, item: r.item, version: r.version, data: JSON.parse(r.data) } }));
for (let from = 1; ; from += 1000) { const rows = p('SELECT * FROM audit WHERE seq >= ? ORDER BY seq LIMIT 1000').all(from); if (!rows.length) break; kv.chainImportMany('audit', rows.map((r) => ({ ...r, task: r.task ?? null }))); }
const micro = (u) => Math.round(u * 1e6);
const want = new Map();
for (const r of p('SELECT task, day, usd FROM spend').all()) for (const k of [`spend:task:${r.task}`, `spend:day:${r.day}`]) want.set(k, (want.get(k) ?? 0) + micro(r.usd));
if (want.size) kv.counterAdd([...want].map(([name, v]) => ({ name, delta: v })));
kv.sync();
const buildMs = Date.now() - t0;
const rss1 = process.memoryUsage().rss;
const stats = kv.stats();
console.log(`store built in ${buildMs} ms: ${stats.docs} records, ${stats.vectors} vectors, ${stats.chainRows} chain rows, ${stats.counters} counters; process RSS +${((rss1 - rss0) / 1048576).toFixed(1)} MB (model rows paged in included)`);
const v = kv.chainVerify('audit');
const last = p('SELECT seq, hash FROM audit ORDER BY seq DESC LIMIT 1').get();
console.log(`audit chain in the store: ${v.ok ? 'verified' : 'BROKEN'}, ${v.rows} rows, last hash ${kv.chainLast('audit').hash === last?.hash ? 'equal to SQLite' : 'DIFFERENT'}`);

// ------------------------------------------------------------------ timing
function time(N, fn) {
  const t = new Array(N);
  for (let i = 0; i < Math.min(N, 30); i++) fn(i);
  const a0 = process.hrtime.bigint();
  for (let i = 0; i < N; i++) { const a = process.hrtime.bigint(); fn(i); t[i] = Number(process.hrtime.bigint() - a) / 1000; }
  const total = Number(process.hrtime.bigint() - a0) / 1e9;
  t.sort((x, y) => x - y);
  return { ops: N / total, p50: t[Math.floor(N * 0.5)], p99: t[Math.min(N - 1, Math.floor(N * 0.99))] };
}
const row = (name, a) => console.log(`${name.padEnd(58)} ${a.ops.toFixed(0).padStart(8)} ops/s  p50 ${a.p50.toFixed(1).padStart(9)} µs  p99 ${a.p99.toFixed(1).padStart(9)} µs`);
const now = Date.now();
const N = 1000;
const ph = nodes.map(() => '?').join(',');
const sqlFacts = (q, k) => p(`SELECT f.id, f.node, f.text, f.always, -bm25(knowledge_facts_fts) AS s FROM knowledge_facts_fts JOIN knowledge_facts f ON f.id = knowledge_facts_fts.rowid
  WHERE knowledge_facts_fts MATCH ? AND f.workspace = ? AND f.status = 'confirmed' AND (f.expires IS NULL OR f.expires > ?) AND f.node IN (${ph}) ORDER BY s DESC LIMIT ?`).all(q, WS, now, ...nodes, k);
const sqlChunks = (q, k) => p(`SELECT c.id, c.node, c.text, c.heading, c.repo, c.path, c.tokens, -bm25(knowledge_chunks_fts, 2.0, 1.0) AS s FROM knowledge_chunks_fts JOIN knowledge_chunks c ON c.id = knowledge_chunks_fts.rowid
  WHERE knowledge_chunks_fts MATCH ? AND c.workspace = ? AND c.node IN (${ph}) ORDER BY s DESC LIMIT ?`).all(q, WS, ...nodes, k);
const sqlSearch = (text) => { const q = fts(text); if (!q) return []; return [...sqlFacts(q, 8), ...sqlChunks(q, 8)].sort((a, b) => b.s - a.s).slice(0, 8); };
const kwSearch = (text, hybrid) => {
  const q = fts(text); if (!q) return [];
  const f = kv.search('rec.facts', { text, embed: hybrid, k: 8, filters: { ws: WS, node: nodes, status: 'confirmed', exp: { gte: now + 1 } } }).map((h) => ({ s: h.score, d: kv.getBodies('rec.facts', [h.id])[0] }));
  const c = sqlChunks(q, 8);
  let cs;
  if (!hybrid) cs = c.map((r) => ({ s: r.s, d: r }));
  else {
    const rrf = new Map();
    c.forEach((r, i) => rrf.set(r.id, (rrf.get(r.id) ?? 0) + 1 / (61 + i)));
    kv.search('vec.chunks', { vector: kv.embed(text), k: 8, filters: { node: nodes } }).forEach((h, i) => rrf.set(h.id, (rrf.get(h.id) ?? 0) + 1 / (61 + i)));
    const get = p('SELECT * FROM knowledge_chunks WHERE id = ?');
    cs = [...rrf].sort((a, b) => b[1] - a[1]).slice(0, 8).map(([id, s]) => ({ s, d: get.get(id) }));
  }
  return [...f, ...cs].sort((a, b) => b.s - a.s).slice(0, 8);
};
row('search top-8 facts+chunks, all nodes  SQLite FTS5', time(N, (i) => sqlSearch(Q[i % Q.length])));
row('search top-8  store facts bm25 + SQLite chunks', time(N, (i) => kwSearch(Q[i % Q.length], false)));
if (model) row('search top-8  hybrid (store vectors, chunks fused)', time(N, (i) => kwSearch(Q[i % Q.length], true)));
const fn = (i) => factNodes[i % Math.max(1, factNodes.length)] ?? 'org:x';
row('similar top-3 on a node  SQLite FTS5', time(N, (i) => { const q = fts(Q[i % Q.length]); if (q) p(`SELECT f.*, -bm25(knowledge_facts_fts) AS s FROM knowledge_facts_fts JOIN knowledge_facts f ON f.id = knowledge_facts_fts.rowid
  WHERE knowledge_facts_fts MATCH ? AND f.workspace = ? AND f.node = ? AND f.status = 'confirmed' ORDER BY s DESC LIMIT 3`).all(q, WS, fn(i)).map((r) => ({ ...r })); }));
row('similar top-3 on a node  store bm25', time(N, (i) => kv.search('rec.facts', { text: Q[i % Q.length], k: 3, filters: { ws: WS, node: fn(i), status: 'confirmed' } }).map((h) => JSON.parse(kv.getBodies('rec.facts', [h.id])[0]))));
if (model) row('similar top-3 on a node  store hybrid', time(N, (i) => kv.search('rec.facts', { text: Q[i % Q.length], embed: true, k: 3, filters: { ws: WS, node: fn(i), status: 'confirmed' } })));
row('list the facts of a node  SQLite', time(N, (i) => p('SELECT * FROM knowledge_facts WHERE workspace = ? AND node IN (?) ORDER BY id DESC LIMIT 1000').all(WS, fn(i)).map((r) => ({ ...r }))));
row('list the facts of a node  store', time(N, (i) => kv.getBodies('rec.facts', kv.list('rec.facts', { field: 'node', eq: fn(i), limit: 1000, desc: true })).map((b) => JSON.parse(b))));
const ids = fr.map((r) => r.id);
row('get a fact by id  SQLite', time(N, (i) => p('SELECT * FROM knowledge_facts WHERE id = ? AND workspace = ?').get(ids[i % ids.length], WS)));
row('get a fact by id  store', time(N, (i) => JSON.parse(kv.getBodies('rec.facts', [ids[i % ids.length]])[0])));
row('list learned items  SQLite', time(N / 2, () => p('SELECT * FROM knowledge_learned WHERE workspace = ? ORDER BY id DESC LIMIT 2000').all(WS)));
row('list learned items  store', time(N / 2, () => kv.getBodies('rec.learned', kv.list('rec.learned', { field: 'ws', eq: WS, limit: 2000 })).map((b) => JSON.parse(b))));
row('audit last 300  SQLite as the API reads it today (whole chain)', time(20, () => { const all = p('SELECT * FROM audit WHERE seq >= ? ORDER BY seq LIMIT ?').all(1, 1_000_000); return all.slice(-300); }));
row('audit last 300  SQLite, newest first (ORDER BY seq DESC LIMIT)', time(N / 4, () => p('SELECT * FROM audit ORDER BY seq DESC LIMIT 300').all().reverse()));
row('audit last 300  store chain tail', time(N / 4, () => { const l = kv.chainLast('audit').seq; return kv.chainRead('audit', Math.max(1, l - 299), 300); }));
row('spend: day + task totals  SQLite', time(N, (i) => [p('SELECT COALESCE(SUM(usd), 0) AS s FROM spend WHERE day = ?').get('2026-12-22').s, p('SELECT COALESCE(SUM(usd), 0) AS s FROM spend WHERE task = ?').get(`T-${i % 20}`).s]));
row('spend: day + task totals  store counters', time(N, (i) => [kv.counterGet('spend:day:2026-12-22'), kv.counterGet(`spend:task:T-${i % 20}`)]));
row('spend add (fsync)  SQLite', time(200, (i) => p('INSERT INTO spend (task, day, usd) VALUES (?, ?, ?) ON CONFLICT (task, day) DO UPDATE SET usd = spend.usd + excluded.usd').run(`T-${i % 20}`, '2026-12-22', 0.0123)));
row('spend add (fsync)  store counters', time(200, (i) => kv.counterAdd([{ name: `spend:task:T-${i % 20}`, delta: 12300 }, { name: 'spend:day:2026-12-22', delta: 12300 }])));
const ev = (i) => ({ task: null, actor: 'core', kind: 'bench.append', data: { i } });
row('audit append (fsync)  SQLite', time(200, (i) => {
  db.exec('BEGIN IMMEDIATE');
  const l = p('SELECT seq, hash FROM audit ORDER BY seq DESC LIMIT 1').get();
  const e = ev(i); const b = { seq: (l?.seq ?? 0) + 1, at: now + i, task: e.task, actor: e.actor, kind: e.kind, data: e.data, prev: l ? l.hash : GENESIS };
  p('INSERT INTO audit (seq, at, task, actor, kind, data, prev, hash) VALUES (?, ?, ?, ?, ?, ?, ?, ?)').run(b.seq, b.at, null, b.actor, b.kind, canonicalJson(b.data), b.prev, sha(canonicalJson(b)));
  db.exec('COMMIT');
}));
const kwA = Store.open(join(base, 'kw-audit'), { durability: 'group' });
row('audit append (fsync)  store chain', time(200, (i) => kwA.chainAppend('audit', { at: now + i, task: null, actor: 'core', kind: 'bench.append', data: canonicalJson({ i }) })));
kwA.close();
row(`verify the whole audit chain (${counts.audit + 230} rows)  SQLite`, time(3, () => { let prev = GENESIS; for (const r of p('SELECT * FROM audit ORDER BY seq').iterate()) { const b = { seq: r.seq, at: r.at, task: r.task, actor: r.actor, kind: r.kind, data: JSON.parse(r.data), prev: r.prev }; if (r.prev !== prev || sha(canonicalJson(b)) !== r.hash) throw new Error('broken'); prev = r.hash; } }));
row(`verify the whole audit chain (${counts.audit} rows)  store`, time(3, () => { if (!kv.chainVerify('audit').ok) throw new Error('broken'); }));
kv.close();
db.close();
rmSync(base, { recursive: true, force: true });
