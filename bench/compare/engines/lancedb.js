// LanceDB embedded in the Node process (@lancedb/lancedb). One table: id, kind, node, text, vector.
//   default: no vector index (LanceDB then scans every vector: exact), the FTS index full-text search needs,
//            default distance (L2 = cosine order on unit vectors)
//   tuned:   the docs' advice for this size: "around 100K rows or fewer ... a vector index is usually unnecessary",
//            so no vector index below 100 000 rows and IVF_PQ (dimension <= 256, filtered searches) with refine
//            factor 10 at and above; a BITMAP scalar index on `node` for the filter
//   hybrid:  the SDK's hybrid query with its RRF reranker (k = 60)
'use strict';
const { join } = require('node:path');

module.exports = {
  name: 'lancedb',
  configs: { default: { tuned: false }, tuned: { tuned: true } },
  version() { const { pkgVersion } = require('../lib'); return `@lancedb/lancedb ${pkgVersion('@lancedb/lancedb')} (apache-arrow ${pkgVersion('apache-arrow')})`; },
  preload() { require('@lancedb/lancedb'); require('apache-arrow'); },
  async open(dir, cfg) {
    const lancedb = require('@lancedb/lancedb');
    const arrow = require('apache-arrow');
    const db = await lancedb.connect(join(dir, 'lance'));
    let tbl = (await db.tableNames()).includes('items') ? await db.openTable('items') : null;
    let budget = (await db.tableNames()).includes('budget') ? await db.openTable('budget') : null;
    let ivf = tbl ? (await tbl.listIndices()).some((i) => i.columns.includes('vector')) : false;
    const rr = await lancedb.rerankers.RRFReranker.create(60);
    const ids = (rows) => rows.map((r) => Number(r.id));
    const vq = (qv, k) => { let q = tbl.vectorSearch(qv).select(['id']).limit(k); if (ivf) q = q.refineFactor(10); return q; };
    return {
      async ingest(ds) {
        const t0 = performance.now();
        const n = ds.items.length, d = ds.dim;
        const vtype = new arrow.FixedSizeList(d, new arrow.Field('item', new arrow.Float32(), true));
        const child = arrow.makeData({ type: new arrow.Float32(), length: n * d, data: ds.V.subarray(0, n * d) });
        const vector = arrow.makeVector(arrow.makeData({ type: vtype, length: n, nullCount: 0, child }));
        const col = (f, t) => arrow.vectorFromArray(ds.items.map(f), t);
        const table = new arrow.Table({ id: col((x) => x.id, new arrow.Int32()), kind: col((x) => x.kind, new arrow.Utf8()), node: col((x) => x.node, new arrow.Utf8()), text: col((x) => x.text, new arrow.Utf8()), vector });
        tbl = await db.createTable('items', table, { mode: 'overwrite' });
        const ingestMs = performance.now() - t0;
        const t1 = performance.now();
        await tbl.createIndex('text', { config: lancedb.Index.fts() });
        if (cfg.tuned) {
          await tbl.createIndex('node', { config: lancedb.Index.bitmap() });
          if (n >= 100000) { await tbl.createIndex('vector', { config: lancedb.Index.ivfPq({ distanceType: 'l2' }) }); ivf = true; }
        }
        return { ingestMs, indexMs: performance.now() - t1, notes: ivf ? 'IVF_PQ' : 'flat' };
      },
      vector: async (qv, k) => ids(await vq(qv, k).toArray()),
      fts: async (q, k) => ids(await tbl.query().fullTextSearch(q).select(['id']).limit(k).toArray()),
      hybrid: async (q, qv, k) => ids(await tbl.query().fullTextSearch(q).nearestTo(qv).rerank(rr).select(['id']).limit(k).toArray()),
      filtered: async (qv, node, k) => ids(await vq(qv, k).where(`node = '${node.replace(/'/g, "''")}'`).toArray()),
      async durableSetup() { budget = await db.createTable('budget', [{ k: 't1', v: 0 }], { mode: 'overwrite' }); },
      durableWrite: (i) => budget.update({ where: "k = 't1'", valuesSql: { v: `v + ${1 + (i % 7)}` } }),
      close() { tbl?.close?.(); budget?.close?.(); db.close?.(); },
    };
  },
};
