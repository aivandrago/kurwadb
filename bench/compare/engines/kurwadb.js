// KurwaDB: the embedded store in the Node process (N-API addon from bindings/node). No index settings to tune: a
// flat 8-bit vector scan, BM25 over its own text index, rank fusion for hybrid. One config.
'use strict';
const { join } = require('node:path');

module.exports = {
  name: 'kurwadb',
  configs: { default: {} },
  version() { return `kurwa-core ${require('../../../bindings/node/package.json').version} (${process.env.KURWADB_SHA || 'source tree'})`; },
  preload() { require('../../../bindings/node'); },
  async open(dir) {
    const { Store } = require('../../../bindings/node');
    const s = Store.open(join(dir, 'kw'));
    const C = 'items';
    return {
      async ingest(ds) {
        const t0 = performance.now();
        for (let i = 0; i < ds.items.length; i += 500) {
          s.put(C, ds.items.slice(i, i + 500).map((it, j) => ({ id: it.id, body: { kind: it.kind }, text: it.text, vector: ds.vec(i + j), fields: { node: it.node, kind: it.kind } })));
        }
        s.sync();
        return { ingestMs: performance.now() - t0, indexMs: 0 };
      },
      vector: (qv, k) => s.search(C, { vector: qv, k }).map((h) => h.id),
      fts: (q, k) => s.search(C, { text: q, k }).map((h) => h.id),
      hybrid: (q, qv, k) => s.search(C, { text: q, vector: qv, k }).map((h) => h.id),
      filtered: (qv, node, k) => s.search(C, { vector: qv, k, filters: { node } }).map((h) => h.id),
      durableSetup() {},
      // a budget counter: the add is on disk (fsync) before it returns
      durableWrite: (i) => s.counterAdd({ name: 'spend:task:t1', delta: 1 + (i % 7) }),
      close() { s.close(); },
    };
  },
};
