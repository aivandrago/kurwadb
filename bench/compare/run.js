// One run of one engine (Node side) on one dataset: ingest, timed searches, recall, durable writes, fsync count,
// disk; then a fresh process for cold open, memory and idle CPU. Prints one JSON object.
//
//   node bench/compare/run.js <engine> <config> <dataset dir> <work dir> [--idle 60] [--passes 5] [--writes 500]
//
// engines: kurwadb, lancedb, sqlite-vec (engines/*.js)
'use strict';
const { mkdirSync, rmSync } = require('node:fs');
const { join } = require('node:path');
const { spawnSync } = require('node:child_process');
const L = require('./lib');

const ENGINES = { kurwadb: './engines/kurwadb', lancedb: './engines/lancedb', 'sqlite-vec': './engines/sqlitevec' };
const arg = (name, d) => { const i = process.argv.indexOf(name); return i > 0 ? Number(process.argv[i + 1]) : d; };
const K = 10;

function recall(got, truth) {
  let s = 0, n = 0;
  got.forEach((g, i) => { const t = truth[i]; if (!t.length) return; const set = new Set(g); s += t.filter((x) => set.has(x)).length / t.length; n++; });
  return n ? s / n : null;
}

async function ops(h, ds, passes) {
  const Q = ds.queries.length, N = Q * passes;
  const out = {}, got = {};
  const run = async (name, fn) => {
    if (!fn) { out[name] = null; return; }
    got[name] = [];
    for (let i = 0; i < Q; i++) { const r = fn(i); got[name][i] = r && r.then ? await r : r; }
    out[name] = await L.time(N, (i) => fn(i % Q), 30, Q);
  };
  await run('vector', (i) => h.vector(ds.qvec(i), K));
  await run('filtered', (i) => h.filtered(ds.qvec(i), ds.queries[i].node, K));
  await run('fts', h.fts && ((i) => h.fts(ds.queries[i].q, K)));
  await run('hybrid', h.hybrid && ((i) => h.hybrid(ds.queries[i].q, ds.qvec(i), K)));
  const rec = {
    vector: recall(got.vector, ds.truth.vector),
    filtered: recall(got.filtered, ds.truth.filtered),
    ftsAgreeFts5: got.fts ? recall(got.fts, ds.truth.fts5) : null,
  };
  return { ops: out, recall: rec };
}

async function main() {
  const a = process.argv.slice(2);
  if (a[0] === 'cold') return cold(...a.slice(1));
  const [eName, cName, dir, wdir] = a;
  const E = require(ENGINES[eName]);
  const cfg = E.configs[cName];
  if (!cfg) throw new Error(`${eName}: no config ${cName} (${Object.keys(E.configs)})`);
  const ds = L.load(dir);
  rmSync(wdir, { recursive: true, force: true }); mkdirSync(wdir, { recursive: true });
  const r = { engine: eName, config: cName, runtime: `node ${process.version}`, version: E.version(), dataset: ds.meta, n: ds.items.length };
  const s0 = L.procStatus();
  const h = await E.open(wdir, cfg);
  r.ingest = await h.ingest(ds);
  r.rssAfterIngestMb = L.procStatus().rssMb - s0.rssMb;
  Object.assign(r, await ops(h, ds, arg('--passes', 5)));
  await h.durableSetup();
  const W = arg('--writes', 500);
  r.ops.durableWrite = await L.time(W, (i) => h.durableWrite(i), 20);
  const syncs = await L.countSyncs(process.pid, async () => { for (let i = 0; i < 100; i++) { const x = h.durableWrite(i); if (x && x.then) await x; } });
  r.fsyncPerWrite = syncs.error ? syncs : Object.fromEntries(Object.entries(syncs).map(([k, v]) => [k, v / 100]));
  await h.close();
  r.diskMb = L.du(wdir) / 1048576;
  const c = spawnSync(process.execPath, ['--expose-gc', __filename, 'cold', eName, cName, dir, wdir, String(arg('--idle', 0))], { encoding: 'utf8', maxBuffer: 1 << 24 });
  if (c.status !== 0) throw new Error(`cold child: ${c.stderr}`);
  r.cold = JSON.parse(c.stdout.trim().split('\n').pop());
  rmSync(wdir, { recursive: true, force: true });
  console.log(JSON.stringify(r));
}

// A new process: import, open the store the run wrote, first query; memory; all queries once; idle CPU.
async function cold(eName, cName, dir, wdir, idleS) {
  const s0 = L.procStatus();
  const ds = L.loadQueries(dir); // the queries only, read before the baseline
  if (global.gc) global.gc();
  const s1 = L.procStatus();
  const t0 = L.now();
  const E = require(ENGINES[eName]);
  if (E.preload) E.preload(); // import the engine's module(s) here, not in the open
  const t1 = L.now();
  const s2 = L.procStatus();
  const h = await E.open(wdir, E.configs[cName]);
  let first = h.vector(ds.qvec(0), K); if (first && first.then) first = await first;
  const t2 = L.now();
  const s3 = L.procStatus();
  for (let i = 0; i < ds.queries.length; i++) {
    for (const x of [h.vector(ds.qvec(i), K), h.filtered(ds.qvec(i), ds.queries[i].node, K), h.fts && h.fts(ds.queries[i].q, K)]) if (x && x.then) await x;
  }
  const s4 = L.procStatus();
  const out = { importMs: (t1 - t0) / 1000, openFirstQueryMs: (t2 - t1) / 1000, rssImportMb: s2.rssMb - s1.rssMb, rssOpenFirstMb: s3.rssMb - s2.rssMb, rssAfterQueriesMb: s4.rssMb - s2.rssMb, baseRssMb: s0.rssMb, threads: s4.threads, firstHits: first.length };
  const idle = Number(idleS || 0);
  if (idle > 0) { const c0 = L.procStatus().cpuMs; await L.sleep(idle * 1000); out.idleCpuMs = L.procStatus().cpuMs - c0; out.idleS = idle; }
  await h.close();
  console.log(JSON.stringify(out));
}

main().catch((e) => { console.error(e.stack || e); process.exit(1); });
