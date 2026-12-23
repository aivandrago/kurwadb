// devops-operator's store workloads: its SQLite state (the same schema, pragmas and statements as its state
// package) against the embedded store, at the sizes measured on a live install and at 10x and 100x of them.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/workloads.js [scale ...]  (KURWA_MODEL=<model dir> adds vectors)
//
// Prints one line per workload: ops/s, p50 and p99 in microseconds. Needs Node 22.13+ (node:sqlite).
'use strict';
const { mkdtempSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { createHash } = require('node:crypto');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');
const { corpus } = require('./corpus');

const MODEL = process.env.KURWA_MODEL;
const sha = (s) => createHash('sha256').update(s).digest('hex');
function canonicalJson(v) { return JSON.stringify(sort(v)); }
function sort(v) {
  if (Array.isArray(v)) return v.map(sort);
  if (v && typeof v === 'object') { const o = {}; for (const k of Object.keys(v).sort()) if (v[k] !== undefined) o[k] = sort(v[k]); return o; }
  return v;
}

const DDL = `
CREATE TABLE knowledge_facts (id INTEGER PRIMARY KEY, workspace TEXT NOT NULL, node TEXT NOT NULL, text TEXT NOT NULL, hash TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('proposed','confirmed','retired')), always INTEGER NOT NULL DEFAULT 0, source TEXT NOT NULL, expires INTEGER,
  reads INTEGER NOT NULL DEFAULT 0, last_read INTEGER, created INTEGER NOT NULL, updated INTEGER NOT NULL, by TEXT NOT NULL, decided_by TEXT, replaces INTEGER);
CREATE INDEX knowledge_facts_node ON knowledge_facts (workspace, node, status);
CREATE INDEX knowledge_facts_hash ON knowledge_facts (workspace, hash);
CREATE TABLE knowledge_facts_hist (id INTEGER PRIMARY KEY, fact INTEGER NOT NULL, at INTEGER NOT NULL, by TEXT NOT NULL, action TEXT NOT NULL,
  text TEXT NOT NULL, node TEXT NOT NULL, status TEXT NOT NULL);
CREATE INDEX knowledge_facts_hist_fact ON knowledge_facts_hist (fact, id);
CREATE TABLE knowledge_chunks (id INTEGER PRIMARY KEY, workspace TEXT NOT NULL, node TEXT NOT NULL, service TEXT NOT NULL, repo TEXT NOT NULL,
  path TEXT NOT NULL, commit_sha TEXT NOT NULL, heading TEXT NOT NULL, text TEXT NOT NULL, hash TEXT NOT NULL, tokens INTEGER NOT NULL, ord INTEGER NOT NULL,
  reads INTEGER NOT NULL DEFAULT 0);
CREATE INDEX knowledge_chunks_node ON knowledge_chunks (workspace, node);
CREATE VIRTUAL TABLE knowledge_facts_fts USING fts5(text, tokenize = 'porter unicode61 remove_diacritics 2');
CREATE VIRTUAL TABLE knowledge_chunks_fts USING fts5(heading, text, tokenize = 'porter unicode61 remove_diacritics 2');
CREATE TABLE knowledge_drafts (workspace TEXT NOT NULL, item TEXT NOT NULL, draft TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (workspace, item));
CREATE TABLE spend (task TEXT NOT NULL, day TEXT NOT NULL, usd REAL NOT NULL, PRIMARY KEY (task, day)) WITHOUT ROWID;
CREATE INDEX spend_day ON spend (day);
CREATE TABLE audit (seq INTEGER PRIMARY KEY, at INTEGER NOT NULL, task TEXT, actor TEXT NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL, prev TEXT NOT NULL, hash TEXT NOT NULL);
CREATE INDEX audit_task ON audit (task);
CREATE TRIGGER audit_no_update BEFORE UPDATE ON audit BEGIN SELECT RAISE(ABORT, 'audit is append-only'); END;
CREATE TRIGGER audit_no_delete BEFORE DELETE ON audit BEGIN SELECT RAISE(ABORT, 'audit is append-only'); END;
`;
const WS = 'acme';
const GENESIS = '0'.repeat(64);
const STOP = new Set(['an', 'to', 'of', 'in', 'on', 'is', 'it', 'be', 'by', 'at', 'as', 'or', 'if', 'do', 'we', 'me', 'my', 'no', 'so', 'up', 'the', 'and', 'for', 'with', 'this', 'that', 'from', 'are', 'was', 'not', 'but', 'you', 'all', 'can', 'has', 'have', 'its', 'our', 'into', 'out', 'when', 'what', 'which', 'will', 'one', 'there', 'their', 'then', 'than', 'also', 'only', 'how', 'who', 'why', 'where', 'step', 'ticket', 'please']);
const ftsQuery = (t) => [...new Set((t.toLowerCase().match(/[\p{L}\p{N}_]{2,}/gu) ?? []).filter((w) => !STOP.has(w)))].slice(0, 32).map((w) => `"${w}"`).join(' OR ');

// ------------------------------------------------------------------ the SQLite side, as devops-operator does it
class Sql {
  constructor(file) {
    this.db = new DatabaseSync(file);
    this.db.exec('PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL');
    this.db.exec(DDL);
    this.st = {};
  }
  p(sql) { return (this.st[sql] ??= this.db.prepare(sql)); }
  tx(fn) { this.db.exec('BEGIN IMMEDIATE'); try { const o = fn(); this.db.exec('COMMIT'); return o; } catch (e) { this.db.exec('ROLLBACK'); throw e; } }
  addFact(node, text, now) {
    const hash = sha(text.toLowerCase().replace(/\s+/g, ' ').trim());
    if (this.p("SELECT * FROM knowledge_facts WHERE workspace = ? AND node = ? AND hash = ? AND status <> 'retired' ORDER BY id LIMIT 1").get(WS, node, hash)) return;
    return this.tx(() => {
      const r = this.p(`INSERT INTO knowledge_facts (workspace, node, text, hash, status, always, source, expires, created, updated, by, decided_by, replaces)
        VALUES (?, ?, ?, ?, 'confirmed', 0, ?, NULL, ?, ?, 'anna', 'anna', NULL)`).run(WS, node, text, hash, '{"kind":"person","by":"anna"}', now, now);
      const id = Number(r.lastInsertRowid);
      this.p('INSERT INTO knowledge_facts_fts (rowid, text) VALUES (?, ?)').run(id, text);
      this.p('INSERT INTO knowledge_facts_hist (fact, at, by, action, text, node, status) VALUES (?, ?, ?, ?, ?, ?, ?)').run(id, now, 'anna', 'added', text, node, 'confirmed');
      return this.p('SELECT * FROM knowledge_facts WHERE id = ? AND workspace = ?').get(id, WS);
    });
  }
  addChunk(c) {
    const r = this.p(`INSERT INTO knowledge_chunks (workspace, node, service, repo, path, commit_sha, heading, text, hash, tokens, ord) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`)
      .run(WS, c.node, c.service, 'gitea:o/r', c.path, 'c0ffee', c.heading, c.text, sha(c.text), Math.ceil(c.text.length / 4), 0);
    this.p('INSERT INTO knowledge_chunks_fts (rowid, heading, text) VALUES (?, ?, ?)').run(Number(r.lastInsertRowid), c.heading, c.text);
  }
  similar(node, text, limit) {
    const q = ftsQuery(text); if (!q) return [];
    return this.p(`SELECT f.*, -bm25(knowledge_facts_fts) AS s FROM knowledge_facts_fts JOIN knowledge_facts f ON f.id = knowledge_facts_fts.rowid
      WHERE knowledge_facts_fts MATCH ? AND f.workspace = ? AND f.node = ? AND f.status = 'confirmed' ORDER BY s DESC LIMIT ?`).all(q, WS, node, limit).map((r) => ({ ...r, source: JSON.parse(r.source) }));
  }
  search(text, nodes, limit, now) {
    const q = ftsQuery(text); if (!q) return [];
    const ph = nodes.map(() => '?').join(',');
    const f = this.p(`SELECT f.id, f.node, f.text, f.always, -bm25(knowledge_facts_fts) AS s FROM knowledge_facts_fts JOIN knowledge_facts f ON f.id = knowledge_facts_fts.rowid
      WHERE knowledge_facts_fts MATCH ? AND f.workspace = ? AND f.status = 'confirmed' AND (f.expires IS NULL OR f.expires > ?) AND f.node IN (${ph}) ORDER BY s DESC LIMIT ?`).all(q, WS, now, ...nodes, limit);
    const c = this.p(`SELECT c.id, c.node, c.text, c.heading, c.repo, c.path, c.tokens, -bm25(knowledge_chunks_fts, 2.0, 1.0) AS s FROM knowledge_chunks_fts JOIN knowledge_chunks c ON c.id = knowledge_chunks_fts.rowid
      WHERE knowledge_chunks_fts MATCH ? AND c.workspace = ? AND c.node IN (${ph}) ORDER BY s DESC LIMIT ?`).all(q, WS, ...nodes, limit);
    return [...f, ...c].sort((a, b) => b.s - a.s).slice(0, limit);
  }
  searchChunks(text, nodes, limit) {
    const q = ftsQuery(text); if (!q) return [];
    return this.p(`SELECT c.id, c.node, c.text, c.heading, c.repo, c.path, c.tokens, -bm25(knowledge_chunks_fts, 2.0, 1.0) AS s FROM knowledge_chunks_fts JOIN knowledge_chunks c ON c.id = knowledge_chunks_fts.rowid
      WHERE knowledge_chunks_fts MATCH ? AND c.workspace = ? AND c.node IN (${nodes.map(() => '?').join(',')}) ORDER BY s DESC LIMIT ?`).all(q, WS, ...nodes, limit);
  }
  listFacts(node) { return this.p('SELECT * FROM knowledge_facts WHERE workspace = ? AND node IN (?) ORDER BY id DESC LIMIT ?').all(WS, node, 1000).map((r) => ({ ...r, source: JSON.parse(r.source) })); }
  setDraft(item, d, now) { this.p('INSERT INTO knowledge_drafts (workspace, item, draft, at) VALUES (?, ?, ?, ?) ON CONFLICT (workspace, item) DO UPDATE SET draft = excluded.draft, at = excluded.at').run(WS, item, JSON.stringify(d), now); }
  getDraft(item) { const r = this.p('SELECT draft, at FROM knowledge_drafts WHERE workspace = ? AND item = ?').get(WS, item); return r ? { draft: JSON.parse(r.draft), at: r.at } : undefined; }
  /** A model call's cost: add it, then the budget check of the next call (task total and day total). */
  spend(task, usd, day) {
    this.p('INSERT INTO spend (task, day, usd) VALUES (?, ?, ?) ON CONFLICT (task, day) DO UPDATE SET usd = spend.usd + excluded.usd').run(task, day, usd);
    const d = this.p('SELECT COALESCE(SUM(usd), 0) AS s FROM spend WHERE day = ?').get(day).s;
    const t = this.p('SELECT COALESCE(SUM(usd), 0) AS s FROM spend WHERE task = ?').get(task).s;
    return d < 5 && t < 2;
  }
  audit(e, now) {
    return this.tx(() => {
      const last = this.p('SELECT seq, hash FROM audit ORDER BY seq DESC LIMIT 1').get();
      const base = { seq: Number(last?.seq ?? 0) + 1, at: now, task: e.task ?? null, actor: e.actor, kind: e.kind, data: JSON.parse(canonicalJson(e.data)), prev: last ? last.hash : GENESIS };
      const hash = sha(canonicalJson(base));
      this.p('INSERT INTO audit (seq, at, task, actor, kind, data, prev, hash) VALUES (?, ?, ?, ?, ?, ?, ?, ?)').run(base.seq, base.at, base.task, base.actor, base.kind, canonicalJson(base.data), base.prev, hash);
      return hash;
    });
  }
  verify() {
    let prev = GENESIS, n = 0;
    for (const r of this.db.prepare('SELECT * FROM audit ORDER BY seq').iterate()) {
      const row = { seq: r.seq, at: r.at, task: r.task, actor: r.actor, kind: r.kind, data: JSON.parse(r.data), prev: r.prev };
      if (r.prev !== prev || sha(canonicalJson(row)) !== r.hash) return { ok: false, n };
      prev = r.hash; n++;
    }
    return { ok: true, n };
  }
}

// ------------------------------------------------------------------ the embedded store side
class Kw {
  constructor(dir, durability, model = MODEL) {
    this.s = Store.open(dir, { durability });
    this.vectors = !!model;
    if (model) this.s.loadEmbedder(model);
  }
  addFact(id, node, text, now) {
    this.s.put('facts', { id, body: JSON.stringify({ node, status: 'confirmed', always: false, source: { kind: 'person', by: 'anna' }, created: now, updated: now, by: 'anna' }),
      fields: { node, status: 'confirmed', exp: Number.MAX_SAFE_INTEGER, at: now }, text, embed: this.vectors });
  }
  addChunks(cs) {
    // option 1 (ADR 0004 §5): the chunk, its text and its full-text index stay in SQLite; the store keeps only its vector
    if (!this.vectors) return;
    this.s.put('chunks', cs.map((c) => ({ id: c.id, body: '', fields: { node: c.node }, vector: this.s.embed(`${c.heading}\n${c.text}`) })));
  }
  similar(node, text, limit, mode) {
    return this.s.search('facts', { text, embed: mode !== 'text', ...(mode === 'vector' ? { text: undefined, vector: this.s.embed(text) } : {}), k: limit, filters: { node, status: 'confirmed' } })
      .map((h) => ({ h, f: JSON.parse(this.s.get('facts', h.id).body) }));
  }
  search(text, nodes, limit, now, mode, sql) {
    const q = { text, embed: mode === 'hybrid', k: limit };
    const f = this.s.search('facts', { ...q, filters: { node: nodes, status: 'confirmed', exp: { gte: now + 1 } } }).map((h) => ({ h, d: this.s.get('facts', h.id) }));
    // chunks: SQLite FTS5 ranks the text; with vectors the store ranks by similarity and both rankings are fused by rank (k = 60)
    const fts = sql.searchChunks(text, nodes, limit);
    let c;
    if (mode !== 'hybrid') c = fts.map((r) => ({ h: { id: r.id, score: r.s }, d: r }));
    else {
      const rrf = new Map();
      fts.forEach((r, i) => rrf.set(r.id, (rrf.get(r.id) ?? 0) + 1 / (61 + i)));
      this.s.search('chunks', { vector: this.s.embed(text), k: limit, filters: { node: nodes } }).forEach((h, i) => rrf.set(h.id, (rrf.get(h.id) ?? 0) + 1 / (61 + i)));
      const get = sql.p('SELECT * FROM knowledge_chunks WHERE id = ? AND workspace = ?');
      c = [...rrf].sort((a, b) => b[1] - a[1]).slice(0, limit).map(([id, score]) => ({ h: { id, score }, d: get.get(id, WS) }));
    }
    return [...f, ...c].sort((a, b) => b.h.score - a.h.score).slice(0, limit);
  }
  listFacts(node) { return this.s.getBodies('facts', this.s.list('facts', { field: 'node', eq: node, limit: 1000, desc: true })).map((b) => JSON.parse(b)); }
  setDraft(item, d, now) { this.s.cacheSet(`drafts:${WS}:${item}`, JSON.stringify({ draft: d, at: now }), 90 * 86_400_000); }
  getDraft(item) { const v = this.s.cacheGet(`drafts:${WS}:${item}`); return v ? JSON.parse(v) : undefined; }
  spend(task, usd, day) {
    const micro = Math.round(usd * 1e6);
    return this.s.counterAdd([{ name: `spend:task:${task}`, delta: micro, limit: 2e6 * 1000 }, { name: `spend:day:${day}`, delta: micro, limit: 5e6 * 1000 }]).ok;
  }
  audit(e, now) { return this.s.chainAppend('audit', { at: now, task: e.task ?? null, actor: e.actor, kind: e.kind, data: canonicalJson(e.data) }).hash; }
  verify() { return this.s.chainVerify('audit'); }
}

// ------------------------------------------------------------------ timing
function time(n, fn) {
  const t = new Array(n);
  for (let i = 0; i < Math.min(n, 50); i++) fn(i); // warm up
  const t0 = process.hrtime.bigint();
  for (let i = 0; i < n; i++) { const a = process.hrtime.bigint(); fn(i); t[i] = Number(process.hrtime.bigint() - a) / 1000; }
  const total = Number(process.hrtime.bigint() - t0) / 1e9;
  t.sort((a, b) => a - b);
  return { ops: n / total, p50: t[Math.floor(n * 0.5)], p99: t[Math.min(n - 1, Math.floor(n * 0.99))] };
}
const row = (name, a) => console.log(`${name.padEnd(52)} ${a.ops.toFixed(0).padStart(9)} ops/s  p50 ${a.p50.toFixed(1).padStart(8)} µs  p99 ${a.p99.toFixed(1).padStart(8)} µs`);

function run(scale) {
  const c = corpus(scale);
  const base = mkdtempSync(join(tmpdir(), 'dopbench-'));
  const sql = new Sql(join(base, 'state.db'));
  const kw = new Kw(join(base, 'kw'), 'group');
  const now = 1_797_000_000_000;
  console.log(`\n## scale ${scale}: ${c.facts.length} facts, ${c.chunks.length} chunks, ${c.audit} audit rows, ${c.nodes.length} nodes${MODEL ? ', vectors on' : ', vectors off'}`);
  // load (not timed per op; the bulk times are printed)
  let t0 = Date.now();
  sql.tx(() => c.chunks.forEach((x) => sql.addChunk(x)));
  c.facts.forEach((f, i) => sql.addFact(f.node, f.text, now + i));
  const sqlLoad = Date.now() - t0;
  t0 = Date.now();
  for (let i = 0; i < c.chunks.length; i += 500) kw.addChunks(c.chunks.slice(i, i + 500));
  c.facts.forEach((f, i) => kw.addFact(i + 1, f.node, f.text, now + i));
  kw.s.sync();
  const kwLoad = Date.now() - t0;
  console.log(`load: sqlite ${sqlLoad} ms, embedded ${kwLoad} ms (facts one by one, chunk vectors in batches)`);

  const N = 2000, Q = c.queries;
  const factId = c.facts.length + 1;
  row('insert fact  sqlite (dedup check + 3 inserts, fsync)', time(300, (i) => sql.addFact(c.nodes[i % c.nodes.length], `${c.facts[i % c.facts.length].text} variant ${i}`, now + 1e6 + i)));
  row('insert fact  embedded (group commit 20 ms)', time(300, (i) => kw.addFact(factId + i, c.nodes[i % c.nodes.length], `${c.facts[i % c.facts.length].text} variant ${i}`, now + 1e6 + i)));
  const kwA = new Kw(join(base, 'kw-always'), 'always');
  row('insert fact  embedded (fsync every write)', time(300, (i) => kwA.addFact(i + 1, c.nodes[i % c.nodes.length], `${c.facts[i % c.facts.length].text} variant ${i}`, now + i)));
  kwA.s.close();
  row('similar top-3 on a node  sqlite FTS5 bm25', time(N, (i) => sql.similar(c.facts[i % c.facts.length].node, Q[i % Q.length], 3)));
  row('similar top-3 on a node  embedded bm25', time(N, (i) => kw.similar(c.facts[i % c.facts.length].node, Q[i % Q.length], 3, 'text')));
  if (MODEL) {
    row('similar top-3 on a node  embedded vector (embed query)', time(N, (i) => kw.similar(c.facts[i % c.facts.length].node, Q[i % Q.length], 3, 'vector')));
    row('similar top-3 on a node  embedded hybrid', time(N, (i) => kw.similar(c.facts[i % c.facts.length].node, Q[i % Q.length], 3, 'hybrid')));
    row('embed one query text (model only)', time(N, (i) => kw.s.embed(Q[i % Q.length])));
  }
  row('search top-8 facts+chunks, all nodes  sqlite FTS5', time(N, (i) => sql.search(Q[i % Q.length], c.nodes, 8, now)));
  row('search top-8 facts+chunks, all nodes  embedded bm25', time(N, (i) => kw.search(Q[i % Q.length], c.nodes, 8, now, 'text', sql)));
  if (MODEL) row('search top-8 facts+chunks, all nodes  embedded hybrid', time(N, (i) => kw.search(Q[i % Q.length], c.nodes, 8, now, 'hybrid', sql)));
  row('list facts by service  sqlite', time(N, (i) => sql.listFacts(c.nodes[i % c.nodes.length])));
  row('list facts by service  embedded', time(N, (i) => kw.listFacts(c.nodes[i % c.nodes.length])));
  for (let i = 0; i < 200; i++) { const d = { stamp: sha(String(i)), question: `Is the fact ${i} still true?`, why: 'checked in the last task', recommended: 'yes', labels: { yes: 'Yes', no: 'No' } }; sql.setDraft(`Q:F${i}`, d, now); kw.setDraft(`Q:F${i}`, d, now); }
  row('cache hit (answer draft)  sqlite', time(N * 5, (i) => sql.getDraft(`Q:F${i % 200}`)));
  row('cache hit (answer draft)  embedded', time(N * 5, (i) => kw.getDraft(`Q:F${i % 200}`)));
  row('budget: add spend + check task/day  sqlite (fsync)', time(500, (i) => sql.spend(`T-${i % 20}`, 0.0123, '2026-12-20')));
  row('budget: add spend + check task/day  embedded (fsync)', time(500, (i) => kw.spend(`T-${i % 20}`, 0.0123, '2026-12-20')));
  // audit: pre-fill to the measured size, then time appends
  const ev = (i) => ({ task: i % 3 ? `PLAT-${i % 50}` : null, actor: 'core', kind: ['cred.probe', 'connection.used', 'mcp.call', 'model.usage'][i % 4], data: c.auditData(i) });
  t0 = Date.now();
  sql.tx(() => { for (let i = 0; i < c.audit; i++) { const last = sql.p('SELECT seq, hash FROM audit ORDER BY seq DESC LIMIT 1').get(); const e = ev(i); const b = { seq: (last?.seq ?? 0) + 1, at: now + i, task: e.task, actor: e.actor, kind: e.kind, data: JSON.parse(canonicalJson(e.data)), prev: last ? last.hash : GENESIS }; sql.p('INSERT INTO audit (seq, at, task, actor, kind, data, prev, hash) VALUES (?, ?, ?, ?, ?, ?, ?, ?)').run(b.seq, b.at, b.task, b.actor, b.kind, canonicalJson(b.data), b.prev, sha(canonicalJson(b))); } });
  console.log(`audit pre-fill sqlite (${c.audit} rows, one transaction): ${Date.now() - t0} ms`);
  const kwFill = new Kw(join(base, 'kw-fill'), 'never');
  // the migration path: read the SQLite chain and import it in batches (one fsync a batch); every hash is checked
  t0 = Date.now();
  for (let from = 1; ; from += 1000) {
    const rows = sql.db.prepare('SELECT * FROM audit WHERE seq >= ? ORDER BY seq LIMIT 1000').all(from);
    if (!rows.length) break;
    kwFill.s.chainImportMany('audit', rows);
  }
  console.log(`audit migration from sqlite (${c.audit} rows, hashes checked): embedded ${Date.now() - t0} ms`);
  row('audit append  sqlite (fsync)', time(300, (i) => sql.audit(ev(i), now + c.audit + i)));
  row('audit append  embedded (fsync)', time(300, (i) => kwFill.audit(ev(i), now + c.audit + i)));
  row(`audit verify whole chain (${c.audit + 350} rows)  sqlite`, time(3, () => { if (!sql.verify().ok) throw new Error('bad chain'); }));
  row(`audit verify whole chain (${c.audit + 350} rows)  embedded`, time(3, () => { if (!kwFill.verify().ok) throw new Error('bad chain'); }));
  kwFill.s.close();
  kw.s.close();
  sql.db.close();
  rmSync(base, { recursive: true, force: true });
}

module.exports = { Sql, Kw, canonicalJson, sha, GENESIS };
if (require.main === module) for (const s of process.argv.slice(2).length ? process.argv.slice(2).map(Number) : [1, 10]) run(s);
