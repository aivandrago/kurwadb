'use strict';
// The context pack (ADR 0006) at ten times dop's live knowledge base, on a three-replica cluster on this machine and
// on the embedded store with the same data: the replicas' memory after the fill and after a snapshot, and the pack's
// latency over the network (linearizable and stale reads) against the embedded call.
//
//   KURWA_SERVER=target/release/kurwa-server node bench/cluster/pack-dop.js [scale=10] [out.json]
//
// Live sizes (ADR 0006 §1, 2026-12-22): 321 facts with 256-number vectors, 61 learned items, 551 document chunks
// (vectors only in the store: their text and full-text index stay in SQLite), 4 575 audit rows.
const { spawn } = require('node:child_process');
const net = require('node:net');
const { mkdtempSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { open } = require('../../bindings/node/cluster.js');
const { corpus } = require('../dop/corpus.js');

const BIN = process.env.KURWA_SERVER;
if (!BIN) { console.error('KURWA_SERVER: the kurwa-server binary'); process.exit(2); }
const SCALE = Number(process.argv[2] || 10);
const OUT = process.argv[3];
const DIM = 256;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const freePort = () => new Promise((res) => { const s = net.createServer(); s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => res(p)); }); });

function rng(seed) { let s = seed >>> 0; return () => ((s = (s * 1664525 + 1013904223) >>> 0) / 2 ** 32); }
function vec(r) { const v = Array.from({ length: DIM }, () => r() - 0.5); const n = Math.hypot(...v); return v.map((x) => x / n); }

async function cluster(n, root) {
  const ports = [];
  for (let i = 0; i < n; i++) ports.push({ client: await freePort(), peer: await freePort(), http: await freePort() });
  const peers = ports.map((p) => `127.0.0.1:${p.peer}`).join(',');
  const procs = [];
  for (let i = n - 1; i >= 0; i--) {
    const p = ports[i];
    procs[i] = spawn(BIN, ['--id', String(i), '--dir', join(root, `r${i}`), '--peers', peers, '--client', `127.0.0.1:${p.client}`, '--peer', `127.0.0.1:${p.peer}`, '--http', `127.0.0.1:${p.http}`], { stdio: ['ignore', 'ignore', 'inherit'] });
  }
  for (let t = 0; t < 300; t++) {
    const st = await Promise.all(ports.map(async (p) => { try { return await (await fetch(`http://127.0.0.1:${p.http}/status`)).json(); } catch { return null; } }));
    if (st.every((s) => s && s.status.voters.length === n && s.status.leader != null)) break;
    await sleep(100);
  }
  return { addrs: ports.map((p) => `127.0.0.1:${p.client}`), ports, procs };
}

async function metric(p, name) {
  const t = await (await fetch(`http://127.0.0.1:${p.http}/metrics`)).text();
  const l = t.split('\n').find((x) => x.startsWith(name + ' '));
  return l ? Number(l.split(' ')[1]) : NaN;
}

function data(scale) {
  const c = corpus(Math.max(scale, 1));
  const live = { facts: 321, learned: 61, chunks: 551, audit: 4575 };
  const r = rng(7);
  const more = corpus(scale * 3).facts;
  const pick = (i) => more[i % more.length];
  const facts = Array.from({ length: live.facts * scale }, (_, i) => ({ id: i + 1, node: pick(i).node, text: pick(i).text, vector: vec(r) }));
  const learned = Array.from({ length: live.learned * scale }, (_, i) => ({ id: i + 1, node: pick(i + 7).node, text: pick(i + 7).text, vector: vec(r) }));
  const chunks = c.chunks.slice(0, live.chunks * scale).map((x) => ({ id: x.id, node: x.node, tokens: Math.ceil(x.text.length / 4), vector: vec(r) }));
  return { nodes: c.nodes, facts, learned, chunks, audit: live.audit * scale, auditData: c.auditData, queries: c.queries, live };
}

async function fill(s, d) {
  const B = 100;
  const status = (i) => (i % 10 === 0 ? 'retired' : 'confirmed');
  for (let i = 0; i < d.facts.length; i += B) {
    await s.put('rec.facts', d.facts.slice(i, i + B).map((f) => ({ id: f.id, body: { text: f.text }, fields: { node: f.node, status: status(f.id), always: f.id % 50 === 0 ? 1 : 0 }, text: f.text, vector: f.vector })));
  }
  for (let i = 0; i < d.learned.length; i += B) {
    await s.put('rec.learned', d.learned.slice(i, i + B).map((f) => ({ id: f.id, body: { text: f.text }, fields: { node: f.node }, text: f.text, vector: f.vector })));
  }
  for (let i = 0; i < d.chunks.length; i += B) {
    await s.put('rec.chunks', d.chunks.slice(i, i + B).map((x) => ({ id: x.id, body: {}, fields: { node: x.node, tokens: x.tokens }, vector: x.vector })));
  }
  for (let i = 0; i < d.audit; i++) await s.chainAppend('audit', { at: 0, actor: 'agent', kind: 'tool', data: JSON.stringify(d.auditData(i)) });
}

function queries(d) {
  const r = rng(99);
  return d.queries.map((text, i) => {
    const own = d.nodes[3 + (i % (d.nodes.length - 3))];
    const dep = d.nodes[3 + ((i * 7 + 1) % (d.nodes.length - 3))];
    const scope = { [`task:${i}`]: 'task', [own]: 'own', 'org:team-0': 'ancestor', 'org:team-1': 'ancestor', [dep]: 'dependency' };
    // the chunk ranking dop gets from SQLite FTS5: 30 ids
    const external = Array.from({ length: 30 }, () => 1 + Math.floor(r() * d.chunks.length));
    return {
      text, vector: vec(r), budget: 2000, scope,
      must: [{ coll: 'rec.facts', kind: 'fact', filters: { node: `task:${i}`, status: 'confirmed' } }, { coll: 'rec.facts', kind: 'fact', filters: { always: 1, status: 'confirmed' } }],
      sources: [
        { coll: 'rec.facts', kind: 'fact', text: true, vector: true, filters: { status: 'confirmed' } },
        { coll: 'rec.learned', kind: 'learned', text: true, vector: true },
        { coll: 'rec.chunks', kind: 'chunk', vector: true, external },
      ],
    };
  });
}

const pct = (a, p) => { const s = [...a].sort((x, y) => x - y); return s[Math.min(s.length - 1, Math.floor(p * s.length))]; };
async function timed(n, f) {
  const ms = [];
  for (let i = 0; i < n; i++) { const t = process.hrtime.bigint(); await f(i); ms.push(Number(process.hrtime.bigint() - t) / 1e6); }
  return { p50: +pct(ms, 0.5).toFixed(3), p99: +pct(ms, 0.99).toFixed(3), mean: +(ms.reduce((a, b) => a + b, 0) / ms.length).toFixed(3) };
}

(async () => {
  const root = mkdtempSync(join(tmpdir(), 'kurwa-pack-'));
  const d = data(SCALE);
  const qs = queries(d);
  const cl = await cluster(3, root);
  const remote = await open({ cluster: cl.addrs });
  const local = await open({ dir: join(root, 'embedded') });
  const out = { scale: SCALE, sizes: { facts: d.facts.length, learned: d.learned.length, chunks: d.chunks.length, audit: d.audit, dim: DIM } };
  try {
    const mb = async () => Promise.all(cl.ports.map(async (p) => +((await metric(p, 'kurwa_process_resident_bytes')) / 1048576).toFixed(1)));
    out.rss_empty_mb = await mb();
    let t = Date.now();
    await fill(remote, d);
    out.fill_cluster_s = (Date.now() - t) / 1000;
    t = Date.now();
    await fill(local, d);
    out.fill_embedded_s = (Date.now() - t) / 1000;
    await sleep(1500);
    out.rss_after_fill_mb = await mb();
    for (const p of cl.ports) await fetch(`http://127.0.0.1:${p.http}/snapshot`, { method: 'POST' });
    await sleep(3000);
    out.rss_after_snapshot_mb = await mb();
    t = Date.now();
    await local.compact();
    out.compact_embedded_s = (Date.now() - t) / 1000;
    out.snapshot_mb = +((await metric(cl.ports[0], 'kurwa_snapshot_bytes')) / 1048576).toFixed(1);
    const N = qs.length * 4;
    // same answers on both
    const strip = (p) => p.items.map((i) => `${i.coll}:${i.id}`).join(',');
    let same = 0;
    for (const q of qs) if (strip(await remote.pack(q)) === strip(await local.pack(q))) same++;
    out.same_items = `${same} of ${qs.length}`;
    const sample = await remote.pack(qs[0]);
    out.sample = { items: sample.items.length, tokens: sample.tokens, dropped: sample.dropped, dups: sample.dups.length, kinds: sample.items.reduce((m, i) => ({ ...m, [i.kind]: (m[i.kind] || 0) + 1 }), {}) };
    out.pack_embedded_ms = await timed(N, (i) => local.pack(qs[i % qs.length]));
    out.pack_embedded_direct_ms = await timed(N, (i) => Promise.resolve(local.store.pack(qs[i % qs.length])));
    out.pack_cluster_linearizable_ms = await timed(N, (i) => remote.pack(qs[i % qs.length]));
    out.pack_cluster_stale_ms = await timed(N, (i) => remote.pack(qs[i % qs.length], 'stale:1000'));
    out.search_cluster_ms = await timed(N, (i) => remote.search('rec.facts', { text: qs[i % qs.length].text, k: 8 }));
    out.rss_after_packs_mb = await mb();
    console.log(JSON.stringify(out, null, 2));
    if (OUT) writeFileSync(OUT, JSON.stringify(out, null, 2) + '\n');
  } finally {
    await remote.close(); await local.close();
    for (const c of cl.procs) c.kill('SIGTERM');
    await Promise.all(cl.procs.map((c) => (c.exitCode === null ? new Promise((r) => c.once('exit', r)) : null)));
    rmSync(root, { recursive: true, force: true });
  }
})().catch((e) => { console.error(e); process.exit(1); });
