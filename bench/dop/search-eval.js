// Do the store's text ranking and SQLite FTS5's agree, on a COPY of a real devops-operator state file?
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/search-eval.js <copy of state.db> [queries.json]
//
// Queries: the file's (a fixed set, no secrets) plus the copy's own task titles, step names, work item titles and the
// questions people asked in chat. For each, the top 10 confirmed facts of the workspace from SQLite (as dop ranks them
// today: bm25 of FTS5, ties by id) and from the store; recall@10 = |store ∩ sqlite| / |sqlite|. A fact named in a past
// task's result or a chat answer, with that task's or question's text, must stay in the store's top 10.
'use strict';
const { mkdtempSync, rmSync, readFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');
const { Store } = require('../../bindings/node');

const [file, qfile] = process.argv.slice(2);
if (!file) { console.error('usage: node bench/dop/search-eval.js <copy of state.db> [queries.json]'); process.exit(2); }
const db = new DatabaseSync(file, { readOnly: true });
const all = (sql, ...a) => db.prepare(sql).all(...a);
const WS = String(all('SELECT workspace, COUNT(*) AS n FROM knowledge_facts GROUP BY workspace ORDER BY n DESC LIMIT 1')[0]?.workspace ?? 'hs');
const STOP = new Set(['an', 'to', 'of', 'in', 'on', 'is', 'it', 'be', 'by', 'at', 'as', 'or', 'if', 'do', 'we', 'me', 'my', 'no', 'so', 'up', 'the', 'and', 'for', 'with', 'this', 'that', 'from', 'are', 'was', 'not', 'but', 'you', 'all', 'can', 'has', 'have', 'its', 'our', 'into', 'out', 'when', 'what', 'which', 'will', 'one', 'there', 'their', 'then', 'than', 'also', 'only', 'how', 'who', 'why', 'where', 'step', 'ticket', 'please']);
// split where FTS5's tokenizer splits (dop does the same since 2026-12-22): runbook_url is two words
const words = (t) => [...new Set((t.toLowerCase().match(/[\p{L}\p{N}]{2,}/gu) ?? []).filter((w) => !STOP.has(w)))].slice(0, 32);
const fts = (t) => words(t).map((w) => `"${w}"`).join(' OR ');

const queries = [];
const add = (q, from, cited = []) => { if (q && words(q).length) queries.push({ q: q.slice(0, 400), from, cited }); };
if (qfile) for (const q of JSON.parse(readFileSync(qfile, 'utf8')).queries) add(typeof q === 'string' ? q : q.q, 'file');
const cites = (t) => [...new Set([...String(t ?? '').matchAll(/\bF(\d+)\b/g)].map((m) => Number(m[1])))];
for (const t of all('SELECT key, title FROM tasks WHERE workspace = ?', WS)) {
  const res = all('SELECT step, result FROM steps WHERE task = ?', t.key);
  add(String(t.title), 'task', res.flatMap((r) => cites(r.result)));
  for (const r of res) add(`${t.title} ${r.step}`, 'step', cites(r.result));
}
for (const w of all('SELECT title FROM work_items WHERE workspace = ?', WS)) add(String(w.title), 'work');
const chat = all('SELECT chat, role, text FROM chat WHERE workspace = ? ORDER BY id', WS);
chat.forEach((m, i) => {
  if (m.role !== 'person' && m.role !== 'user') return;
  const next = chat.slice(i + 1).find((x) => x.chat === m.chat && x.role !== 'user' && x.role !== 'person');
  add(String(m.text), 'chat', cites(next?.text));
});

const facts = all("SELECT id, text, status FROM knowledge_facts WHERE workspace = ? AND status = 'confirmed'", WS);
const live = new Set(facts.map((f) => Number(f.id)));
const sqlite = (q, k) => { const m = fts(q); return m ? all(`SELECT f.id FROM knowledge_facts_fts JOIN knowledge_facts f ON f.id = knowledge_facts_fts.rowid
  WHERE knowledge_facts_fts MATCH ? AND f.workspace = ? AND f.status = 'confirmed' ORDER BY bm25(knowledge_facts_fts), f.id LIMIT ?`, m, WS, k).map((r) => Number(r.id)) : []; };

// SQLite's own tokenizer, for the store to be given the very terms FTS5 indexes
const tk = new DatabaseSync(':memory:');
tk.exec("CREATE VIRTUAL TABLE t USING fts5(x, tokenize = 'porter unicode61 remove_diacritics 2'); CREATE VIRTUAL TABLE v USING fts5vocab(t, 'instance')");
const tokens = (text) => { tk.prepare('INSERT INTO t (rowid, x) VALUES (1, ?)').run(text); const r = tk.prepare('SELECT term FROM v ORDER BY offset').all().map((x) => String(x.term)); tk.exec('DELETE FROM t'); return r; };
const qterms = (q) => words(q).flatMap((w) => tokens(w));

const base = mkdtempSync(join(tmpdir(), 'dopeval-'));
const kv = Store.open(join(base, 'kurwa'));
kv.put('f', facts.map((f) => ({ id: Number(f.id), body: '{}', fields: { ws: WS }, text: String(f.text) })));
// FTS5 ranks over every row of its table (all workspaces, every status): the store is given the same rows
const every = all('SELECT id, workspace, status, text FROM knowledge_facts');
const t0 = process.hrtime.bigint();
kv.put('g', every.map((f) => ({ id: Number(f.id), body: '{}', fields: { ws: String(f.workspace), status: String(f.status) }, terms: tokens(String(f.text)) })));
const tokMs = Number(process.hrtime.bigint() - t0) / 1e6;
const variants = {
  "store, SQLite's terms, FTS5 scoring": (q, k) => kv.search('g', { terms: qterms(q), k, filters: { ws: WS, status: 'confirmed' } }).map((h) => h.id),
  'store, the text as given': (q, k) => kv.search('f', { text: q, k, filters: { ws: WS } }).map((h) => h.id),
  'store, the words SQLite is given': (q, k) => kv.search('f', { text: words(q).join(' '), k, filters: { ws: WS } }).map((h) => h.id),
};
console.log(`## search agreement, real state (workspace ${WS}): ${facts.length} confirmed facts, ${queries.length} queries (${['file', 'task', 'step', 'work', 'chat'].map((f) => `${queries.filter((q) => q.from === f).length} ${f}`).join(', ')})`);
const cited = queries.flatMap((q) => q.cited.filter((id) => live.has(id)).map((id) => ({ q: q.q, id })));
console.log(`facts cited by past tasks/answers (still confirmed): ${cited.length}; in SQLite's top 10 today: ${cited.filter((c) => sqlite(c.q, 10).includes(c.id)).length}\n`);
console.log('| store path | recall@10 mean | queries < 0.9 | worst | same top-10 set | cited kept |');
console.log('|---|---:|---:|---:|---:|---:|');
for (const [name, fn] of Object.entries(variants)) {
  let sum = 0, n = 0, low = 0, worst = 1, same = 0;
  const lows = [];
  for (const { q } of queries) {
    const a = sqlite(q, 10); if (!a.length) continue;
    const b = new Set(fn(q, 10));
    const r = a.filter((x) => b.has(x)).length / a.length;
    sum += r; n++; if (r < 0.9) { low++; lows.push([r, q]); } worst = Math.min(worst, r); if (r === 1 && b.size === a.length) same++;
  }
  const kept = cited.filter((c) => fn(c.q, 10).includes(c.id)).length;
  console.log(`| ${name} | ${(sum / Math.max(1, n)).toFixed(3)} | ${low} of ${n} | ${worst.toFixed(2)} | ${same} | ${kept} of ${cited.length} |`);
  if (process.env.SHOW) for (const [r, q] of lows.sort((x, y) => x[0] - y[0]).slice(0, 8)) console.log(`   ${r.toFixed(2)}  ${q.slice(0, 90)}`);
}
console.log(`\n${every.length} facts tokenized by SQLite and put in ${tokMs.toFixed(1)} ms`);
kv.close(); rmSync(base, { recursive: true, force: true });
