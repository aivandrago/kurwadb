// Side note: KurwaDB with its own built-in embedding (potion-base-8M, static, 256 dims): text in, text queries.
//   node bench/compare/defaults.js <dataset dir> <work dir> <model dir>
'use strict';
const { rmSync, mkdirSync } = require('node:fs');
const { join } = require('node:path');
const L = require('./lib');
const [dir, w, model] = process.argv.slice(2);
const ds = L.load(dir);
rmSync(w, { recursive: true, force: true }); mkdirSync(w, { recursive: true });
(async () => {
  const s0 = L.procStatus();
  const { Store } = require('../../bindings/node');
  const s = Store.open(join(w, 'kw'));
  let t0 = performance.now();
  s.loadEmbedder(model); s.embed('warm up');
  const out = { engine: 'kurwadb', n: ds.items.length, modelLoadMs: performance.now() - t0 };
  t0 = performance.now();
  for (let i = 0; i < ds.items.length; i += 500) s.put('items', ds.items.slice(i, i + 500).map((it) => ({ id: it.id, body: '{}', text: it.text, embed: true, fields: { node: it.node } })));
  s.sync();
  out.ingestMs = performance.now() - t0;
  out.query = await L.time(ds.queries.length, (i) => s.search('items', { vector: s.embed(ds.queries[i].q), k: 10 }));
  out.model = 'potion-base-8M (built in, static, memory-mapped)';
  out.rssAddedMb = L.procStatus().rssMb - s0.rssMb;
  out.modelDiskMb = L.du(model) / 1048576;
  s.close(); rmSync(w, { recursive: true, force: true });
  console.log(JSON.stringify(out));
})();
