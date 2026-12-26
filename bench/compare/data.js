// Datasets of the comparison: items (facts and document chunks of one workspace), queries, their vectors and the
// exact answers every engine is scored against. One dataset is written once and read by every engine, so all of them
// get the same texts, the same vectors and the same queries.
//
//   synthetic:  node bench/compare/data.js synth <out dir> <scale> <model dir>
//   real copy:  node bench/compare/data.js real  <out dir> <COPY of a state.db> <model dir> [queries.json]
//
// Files: meta.json, items.jsonl ({id, kind, node, text}), vectors.f32 (N × dim, little endian, unit length),
// queries.jsonl ({q, node}), qvectors.f32, truth.json (exact top-10 by cosine, unfiltered and on the query's node, and
// SQLite FTS5's bm25 top-10 the way devops-operator ranks text today).
//
// Vectors: devops-operator's static model (potion-base-8M, 256 dimensions), made by the embedded store's embedder
// (cosine 1.000000 to the reference model2vec library, PERFORMANCE.md). Text of a chunk = heading + "\n" + text, the
// text dop embeds. The real copy never leaves the host it was taken on: run `real` there, and delete the out dir after.
'use strict';
const { mkdirSync, writeFileSync, readFileSync, readdirSync } = require('node:fs');
const { join } = require('node:path');
const { DatabaseSync } = require('node:sqlite');

const K = 10;
// the shape of the live profile, measured 2026-12-26 on a copy (counts and lengths only)
const SHAPE = {
  factNodes: [179, 69, 51, 23, 16, 15, 11, 9, 6, 5, 5, 4, 4, 4, 4, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3], // 428 facts on 27 nodes
  chunkNodes: [376, 196, 58], // 630 chunks on 3 nodes (the three largest fact nodes)
  factLen: [[0, 40], [0.1, 122], [0.5, 197], [0.9, 292], [0.99, 514], [1, 624]],
  chunkLen: [[0, 120], [0.1, 474], [0.5, 1831], [0.9, 3117], [0.99, 3200], [1, 3200]],
  headLen: [[0, 10], [0.1, 26], [0.5, 60], [0.9, 92], [0.99, 138], [1, 161]],
  queries: 245,
};

function rng(seed) { let s = seed >>> 0; return () => ((s = (s * 1664525 + 1013904223) >>> 0) / 2 ** 32); }
const quantile = (tab, u) => { for (let i = 1; i < tab.length; i++) if (u <= tab[i][0]) { const [a, x] = tab[i - 1], [b, y] = tab[i]; return Math.round(x + ((u - a) / (b - a)) * (y - x)); } return tab.at(-1)[1]; };

// A word-bigram chain over this repository's own design documents: technical English with a natural (Zipf-like)
// spread of word frequencies, so that BM25's IDF and the vectors see a realistic vocabulary. No user data.
function chain(root) {
  const dir = join(root, 'docs', 'adr');
  const text = readdirSync(dir).filter((f) => f.endsWith('.md')).sort().map((f) => readFileSync(join(dir, f), 'utf8')).join('\n')
    + readFileSync(join(root, 'PERFORMANCE.md'), 'utf8');
  const words = text.replace(/```[\s\S]*?```/g, ' ').replace(/https?:\/\/\S+/g, ' ').match(/[A-Za-z][A-Za-z0-9_\-.]*[A-Za-z0-9]|[A-Za-z]/g)
    .filter((w) => !/kurwa/i.test(w));
  const next = new Map();
  for (let i = 0; i + 1 < words.length; i++) { const a = words[i].toLowerCase(); (next.get(a) ?? next.set(a, []).get(a)).push(words[i + 1]); }
  return { words, next };
}
function writer(ch, r) {
  const pick = (a) => a[Math.floor(r() * a.length)];
  const sentence = (n) => {
    let w = pick(ch.words); const out = [w];
    for (let i = 1; i < n; i++) { const c = ch.next.get(w.toLowerCase()); w = c && r() < 0.85 ? pick(c) : pick(ch.words); out.push(w); }
    const s = out.join(' '); return s[0].toUpperCase() + s.slice(1);
  };
  const text = (chars) => { let t = ''; while (t.length < chars) t += (t ? '. ' : '') + sentence(6 + Math.floor(r() * 12)); return t.slice(0, chars); };
  return { sentence, text };
}

function synth(out, scale, model) {
  const r = rng(20261226 + scale);
  const w = writer(chain(join(__dirname, '..', '..')), r);
  const kinds = ['service', 'cluster', 'runner', 'org'];
  const nodes = SHAPE.factNodes.map((_, i) => `${kinds[i % 4]}:n${String(i).padStart(2, '0')}`);
  const items = [];
  let id = 0;
  SHAPE.factNodes.forEach((n, ni) => { for (let i = 0; i < n * scale; i++) items.push({ id: ++id, kind: 'fact', node: nodes[ni], text: w.text(quantile(SHAPE.factLen, r())) }); });
  SHAPE.chunkNodes.forEach((n, ni) => { for (let i = 0; i < n * scale; i++) items.push({ id: ++id, kind: 'chunk', node: nodes[ni], text: `${w.text(quantile(SHAPE.headLen, r()))}\n${w.text(quantile(SHAPE.chunkLen, r()))}` }); });
  // the fixed query file of bench/dop (written after real task contexts, no names) + short task-like sentences
  const fixed = JSON.parse(readFileSync(join(__dirname, '..', 'dop', 'search-queries.json'), 'utf8')).queries.map((q) => (typeof q === 'string' ? q : q.q));
  const qs = fixed.slice(0, SHAPE.queries);
  while (qs.length < SHAPE.queries) qs.push(w.sentence(4 + Math.floor(r() * 10)));
  finish(out, items, qs, nodes, model, { source: 'synthetic', scale, seed: 20261226 + scale });
}

function real(out, file, model, qfile) {
  const db = new DatabaseSync(file, { readOnly: true });
  const all = (sql, ...a) => db.prepare(sql).all(...a);
  const WS = String(all('SELECT workspace, COUNT(*) AS n FROM knowledge_facts GROUP BY workspace ORDER BY n DESC LIMIT 1')[0].workspace);
  const items = [];
  for (const f of all('SELECT id, node, text FROM knowledge_facts WHERE workspace = ? ORDER BY id', WS)) items.push({ id: items.length + 1, kind: 'fact', node: String(f.node), text: String(f.text) });
  for (const c of all('SELECT node, heading, text FROM knowledge_chunks WHERE workspace = ? ORDER BY id', WS)) items.push({ id: items.length + 1, kind: 'chunk', node: String(c.node), text: `${c.heading ?? ''}\n${c.text}` });
  // the query set of bench/dop/search-eval.js: the fixed file + task titles, steps, work items, chat questions
  const qs = [];
  const add = (q) => { if (q && /[\p{L}\p{N}]{2,}/u.test(q)) qs.push(String(q).slice(0, 400)); };
  if (qfile) for (const q of JSON.parse(readFileSync(qfile, 'utf8')).queries) add(typeof q === 'string' ? q : q.q);
  for (const t of all('SELECT key, title FROM tasks WHERE workspace = ?', WS)) { add(t.title); for (const s of all('SELECT step FROM steps WHERE task = ?', t.key)) add(`${t.title} ${s.step}`); }
  for (const x of all('SELECT title FROM work_items WHERE workspace = ?', WS)) add(x.title);
  for (const m of all("SELECT text FROM chat WHERE workspace = ? AND role IN ('person', 'user') ORDER BY id", WS)) add(m.text);
  const nodes = [...new Set(items.map((i) => i.node))].sort((a, b) => items.filter((i) => i.node === b).length - items.filter((i) => i.node === a).length);
  // the node names are relabelled: only the shape leaves the store, and results name no real node
  const label = new Map(nodes.map((n, i) => [n, `${n.split(':')[0]}:n${String(i).padStart(2, '0')}`]));
  for (const it of items) it.node = label.get(it.node);
  finish(out, items, qs, nodes.map((n) => label.get(n)), model, { source: 'real copy', scale: 1 });
}

// FTS5 the way devops-operator queries it (bench/dop/search-eval.js): words OR'ed, bm25, ties by id
const STOP = new Set(['an', 'to', 'of', 'in', 'on', 'is', 'it', 'be', 'by', 'at', 'as', 'or', 'if', 'do', 'we', 'me', 'my', 'no', 'so', 'up', 'the', 'and', 'for', 'with', 'this', 'that', 'from', 'are', 'was', 'not', 'but', 'you', 'all', 'can', 'has', 'have', 'its', 'our', 'into', 'out', 'when', 'what', 'which', 'will', 'one', 'there', 'their', 'then', 'than', 'also', 'only', 'how', 'who', 'why', 'where', 'step', 'ticket', 'please']);
const words = (t) => [...new Set((t.toLowerCase().match(/[\p{L}\p{N}]{2,}/gu) ?? []).filter((w) => !STOP.has(w)))].slice(0, 32);
const ftsMatch = (t) => words(t).map((w) => `"${w}"`).join(' OR ');

function finish(out, items, qs, nodes, model, meta) {
  const { Store } = require('../../bindings/node');
  const { mkdtempSync, rmSync } = require('node:fs');
  const { tmpdir } = require('node:os');
  mkdirSync(out, { recursive: true });
  const tmp = mkdtempSync(join(tmpdir(), 'kc-embed-'));
  const s = Store.open(tmp, { durability: 'never' });
  const dim = s.loadEmbedder(model);
  const unit = (v) => { let n = 0; for (const x of v) n += x * x; n = Math.sqrt(n) || 1; return Float32Array.from(v, (x) => x / n); };
  const t0 = Date.now();
  const V = new Float32Array(items.length * dim);
  items.forEach((it, i) => V.set(unit(s.embed(it.text)), i * dim));
  const queries = qs.map((q, i) => ({ q, node: nodes[i % nodes.length] }));
  const QV = new Float32Array(queries.length * dim);
  queries.forEach((q, i) => QV.set(unit(s.embed(q.q)), i * dim));
  const embedMs = Date.now() - t0;
  s.close(); rmSync(tmp, { recursive: true, force: true });

  // exact answers: cosine over the f32 unit vectors (dot product in double), ties by id
  const exact = (qi, node) => {
    const q = QV.subarray(qi * dim, (qi + 1) * dim);
    const sc = [];
    for (let i = 0; i < items.length; i++) {
      if (node && items[i].node !== node) continue;
      let d = 0; const o = i * dim; for (let j = 0; j < dim; j++) d += q[j] * V[o + j];
      sc.push([d, items[i].id]);
    }
    sc.sort((a, b) => b[0] - a[0] || a[1] - b[1]);
    return sc.slice(0, K).map((x) => x[1]);
  };
  const db = new DatabaseSync(':memory:');
  db.exec("CREATE VIRTUAL TABLE f USING fts5(text, tokenize = 'porter unicode61 remove_diacritics 2')");
  const ins = db.prepare('INSERT INTO f (rowid, text) VALUES (?, ?)');
  db.exec('BEGIN'); for (const it of items) ins.run(it.id, it.text); db.exec('COMMIT');
  const fq = db.prepare('SELECT rowid AS id FROM f WHERE f MATCH ? ORDER BY bm25(f), rowid LIMIT ?');
  const truth = {
    k: K,
    vector: queries.map((_, i) => exact(i)),
    filtered: queries.map((q, i) => exact(i, q.node)),
    fts5: queries.map((q) => { const m = ftsMatch(q.q); return m ? fq.all(m, K).map((r) => Number(r.id)) : []; }),
  };
  writeFileSync(join(out, 'items.jsonl'), items.map((x) => JSON.stringify(x)).join('\n') + '\n');
  writeFileSync(join(out, 'vectors.f32'), Buffer.from(V.buffer));
  writeFileSync(join(out, 'queries.jsonl'), queries.map((x) => JSON.stringify(x)).join('\n') + '\n');
  writeFileSync(join(out, 'qvectors.f32'), Buffer.from(QV.buffer));
  writeFileSync(join(out, 'truth.json'), JSON.stringify(truth));
  const len = (k) => { const a = items.filter((x) => x.kind === k).map((x) => x.text.length).sort((x, y) => x - y); return { n: a.length, p50: a[a.length >> 1] ?? 0, mean: Math.round(a.reduce((x, y) => x + y, 0) / Math.max(1, a.length)) }; };
  const m = { ...meta, dim, items: items.length, facts: len('fact'), chunks: len('chunk'), nodes: nodes.length, queries: queries.length, k: K, embedMs, model: 'potion-base-8M' };
  writeFileSync(join(out, 'meta.json'), JSON.stringify(m, null, 1));
  console.log(JSON.stringify(m));
}

if (require.main === module) {
  const [mode, out, a, b, c] = process.argv.slice(2);
  if (mode === 'synth') synth(out, Number(a), b);
  else if (mode === 'real') real(out, a, b, c);
  else { console.error('usage: data.js synth <out> <scale> <model> | real <out> <copy of state.db> <model> [queries.json]'); process.exit(2); }
}
module.exports = { ftsMatch, words, STOP };
