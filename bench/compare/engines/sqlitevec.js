// sqlite-vec in Node's own SQLite (node:sqlite, the SQLite devops-operator uses today), FTS5 for text, hybrid fused in
// the application by reciprocal rank fusion (k = 60) of the two top-40 lists, as the sqlite-vec docs show.
//   default: vec0(embedding float[256]) (L2 = cosine order on unit vectors), rollback journal, synchronous FULL;
//            filtered by `rowid IN (SELECT id FROM items WHERE node = ?)`
//   tuned:   vec0 with `node text partition key` and distance_metric=cosine (the documented way to filter by a
//            tenant-like column), WAL + synchronous FULL
'use strict';
const { join } = require('node:path');
const { ftsMatch } = require('../data');

const PRE = 40;
const rrf = (lists, k) => {
  const m = new Map();
  for (const l of lists) l.forEach((id, r) => m.set(id, (m.get(id) ?? 0) + 1 / (61 + r)));
  return [...m].sort((a, b) => b[1] - a[1] || a[0] - b[0]).slice(0, k).map((x) => x[0]);
};
const blob = (v) => new Uint8Array(v.buffer, v.byteOffset, v.byteLength);

module.exports = {
  name: 'sqlite-vec',
  configs: { default: { part: false, wal: false }, tuned: { part: true, wal: true } },
  version() {
    const { DatabaseSync } = require('node:sqlite');
    const db = new DatabaseSync(':memory:', { allowExtension: true });
    db.loadExtension(require('sqlite-vec').getLoadablePath());
    const r = db.prepare('SELECT sqlite_version() AS s, vec_version() AS v').get();
    return `sqlite-vec ${r.v} (npm ${require('../lib').pkgVersion('sqlite-vec')}) in SQLite ${r.s} (node:sqlite, Node ${process.versions.node})`;
  },
  preload() { require('node:sqlite'); require('sqlite-vec'); },
  async open(dir, cfg) {
    const { DatabaseSync } = require('node:sqlite');
    const db = new DatabaseSync(join(dir, 'db.sqlite'), { allowExtension: true });
    db.loadExtension(require('sqlite-vec').getLoadablePath());
    db.exec(`PRAGMA synchronous = FULL; PRAGMA journal_mode = ${cfg.wal ? 'WAL' : 'DELETE'}`);
    const P = {};
    const p = (sql) => (P[sql] ??= db.prepare(sql));
    const vecSql = 'SELECT rowid AS id FROM vec WHERE embedding MATCH ? AND k = ? ORDER BY distance';
    const ftsSql = 'SELECT rowid AS id FROM items_fts WHERE items_fts MATCH ? ORDER BY bm25(items_fts), rowid LIMIT ?';
    const ids = (rows) => rows.map((r) => Number(r.id));
    const fts = (q, k) => { const m = ftsMatch(q); return m ? ids(p(ftsSql).all(m, k)) : []; };
    const vector = (qv, k) => ids(p(vecSql).all(blob(qv), k));
    return {
      async ingest(ds) {
        const t0 = performance.now();
        db.exec(`CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, kind TEXT, node TEXT, text TEXT);
          CREATE INDEX IF NOT EXISTS items_node ON items (node);
          CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(text, content = 'items', content_rowid = 'id', tokenize = 'porter unicode61 remove_diacritics 2');
          CREATE VIRTUAL TABLE IF NOT EXISTS vec USING vec0(${cfg.part ? 'node text partition key, embedding float[' + ds.dim + '] distance_metric=cosine' : 'embedding float[' + ds.dim + ']'})`);
        const a = db.prepare('INSERT INTO items (id, kind, node, text) VALUES (?, ?, ?, ?)');
        const f = db.prepare('INSERT INTO items_fts (rowid, text) VALUES (?, ?)');
        const v = cfg.part ? db.prepare('INSERT INTO vec (rowid, node, embedding) VALUES (?, ?, ?)') : db.prepare('INSERT INTO vec (rowid, embedding) VALUES (?, ?)');
        for (let i = 0; i < ds.items.length; i += 500) {
          db.exec('BEGIN');
          for (let j = i; j < Math.min(ds.items.length, i + 500); j++) {
            const it = ds.items[j];
            a.run(it.id, it.kind, it.node, it.text); f.run(it.id, it.text);
            if (cfg.part) v.run(BigInt(it.id), it.node, blob(ds.vec(j))); else v.run(BigInt(it.id), blob(ds.vec(j)));
          }
          db.exec('COMMIT');
        }
        return { ingestMs: performance.now() - t0, indexMs: 0 };
      },
      vector,
      fts,
      hybrid: (q, qv, k) => rrf([fts(q, PRE), vector(qv, PRE)], k),
      filtered: cfg.part
        ? (qv, node, k) => ids(p('SELECT rowid AS id FROM vec WHERE embedding MATCH ? AND k = ? AND node = ? ORDER BY distance').all(blob(qv), k, node))
        : (qv, node, k) => ids(p('SELECT rowid AS id FROM vec WHERE embedding MATCH ? AND k = ? AND rowid IN (SELECT id FROM items WHERE node = ?) ORDER BY distance').all(blob(qv), k, node)),
      durableSetup() { db.exec("CREATE TABLE IF NOT EXISTS budget (k TEXT PRIMARY KEY, v INTEGER NOT NULL); INSERT OR IGNORE INTO budget VALUES ('t1', 0)"); },
      durableWrite: (i) => p("UPDATE budget SET v = v + ? WHERE k = 't1'").run(1 + (i % 7)),
      close() { db.close(); },
    };
  },
};
