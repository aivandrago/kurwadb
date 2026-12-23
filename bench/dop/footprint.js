// Idle cost and cold start of devops-operator's store in its own process: Node alone, Node + its SQLite state,
// Node + the embedded store (with and without an embedding model), each holding the same knowledge and audit chain.
//
//   KURWA_ADDON=target/kurwa.node node bench/dop/footprint.js <scale> <idle seconds> [model dir]
//
// For each: RSS (anonymous and file-backed) after open + one search, CPU time used while idle, and the time from
// "open" to the first search answer (cold start). RSS of the bare Node process is the baseline to subtract.
'use strict';
const { mkdtempSync, rmSync, readFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { spawn } = require('node:child_process');

const [scale = '1', idle = '60', model] = process.argv.slice(2);
const TICK = 100; // USER_HZ

function status(pid) {
  const s = readFileSync(`/proc/${pid}/status`, 'utf8');
  const kb = (k) => Number((new RegExp(`^${k}:\\s+(\\d+)`, 'm').exec(s) ?? [])[1] ?? 0);
  const st = readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1].split(' ');
  return { rss: kb('VmRSS'), anon: kb('RssAnon'), file: kb('RssFile'), threads: kb('Threads'), cpu: (Number(st[11]) + Number(st[12])) / TICK };
}

if (process.argv[2] === 'child') {
  // child: open, search once, report, then sit idle
  const [, , , mode, dir, mdl] = process.argv;
  const t0 = process.hrtime.bigint();
  let hits = 0;
  if (mode === 'sqlite') {
    const { DatabaseSync } = require('node:sqlite');
    const db = new DatabaseSync(join(dir, 'state.db'));
    db.exec('PRAGMA synchronous = FULL; PRAGMA journal_mode = WAL');
    hits = db.prepare(`SELECT f.id, -bm25(knowledge_facts_fts) AS s FROM knowledge_facts_fts JOIN knowledge_facts f ON f.id = knowledge_facts_fts.rowid WHERE knowledge_facts_fts MATCH ? ORDER BY s DESC LIMIT 8`).all('"deploy" OR "certificate"').length;
    global.keep = db;
  } else if (mode.startsWith('kurwa')) {
    const { Store } = require('../../bindings/node');
    const s = Store.open(join(dir, 'kw'), { durability: 'group' });
    if (mode === 'kurwa-model') s.loadEmbedder(mdl);
    hits = s.search('facts', { text: 'deploy certificate', embed: mode === 'kurwa-model', k: 8 }).length;
    s.chainLast('audit');
    global.keep = s;
  }
  const ms = Number(process.hrtime.bigint() - t0) / 1e6;
  process.stdout.write(JSON.stringify({ ready: true, ms, hits }) + '\n');
  setInterval(() => {}, 1 << 30);
} else {
  const { Sql, Kw, canonicalJson, sha, GENESIS } = require('./workloads');
  const { corpus } = require('./corpus');
  const dir = mkdtempSync(join(tmpdir(), 'dopfoot-'));
  const c = corpus(Number(scale));
  const now = 1_797_000_000_000;
  const sql = new Sql(join(dir, 'state.db'));
  sql.tx(() => { c.chunks.forEach((x) => sql.addChunk(x)); });
  c.facts.forEach((f, i) => sql.addFact(f.node, f.text, now + i));
  sql.tx(() => {
    let prev = GENESIS;
    for (let i = 0; i < c.audit; i++) {
      const b = { seq: i + 1, at: now + i, task: null, actor: 'core', kind: 'mcp.call', data: c.auditData(i), prev };
      const h = sha(canonicalJson(b));
      sql.p('INSERT INTO audit (seq, at, task, actor, kind, data, prev, hash) VALUES (?, ?, ?, ?, ?, ?, ?, ?)').run(b.seq, b.at, null, 'core', 'mcp.call', canonicalJson(b.data), prev, h);
      prev = h;
    }
  });
  const kw = new Kw(join(dir, 'kw'), 'never', model);
  for (let i = 0; i < c.chunks.length; i += 500) kw.addChunks(c.chunks.slice(i, i + 500));
  c.facts.forEach((f, i) => kw.addFact(i + 1, f.node, f.text, now + i));
  for (let from = 1; ; from += 1000) { const rows = sql.db.prepare('SELECT * FROM audit WHERE seq >= ? ORDER BY seq LIMIT 1000').all(from); if (!rows.length) break; kw.s.chainImportMany('audit', rows); }
  kw.s.compact();
  kw.s.close();
  sql.db.close();
  const st = kw.s; // closed; stats were printed by the load
  void st;
  const du = (p) => require('node:child_process').execSync(`du -sk ${p}`).toString().split('\t')[0];
  console.log(`## scale ${scale}: ${c.facts.length} facts, ${c.chunks.length} chunks, ${c.audit} audit rows; on disk: sqlite ${du(join(dir, 'state.db*'))} kB (+wal), embedded ${du(join(dir, 'kw'))} kB`);
  const modes = ['bare', 'sqlite', 'kurwa', ...(model ? ['kurwa-model'] : [])];
  (async () => {
    for (const mode of modes) {
      const p = spawn(process.execPath, [__filename, 'child', mode, dir, model ?? ''], { stdio: ['ignore', 'pipe', 'inherit'] });
      const first = await new Promise((res) => p.stdout.once('data', (d) => res(JSON.parse(String(d)))));
      await new Promise((r) => setTimeout(r, 2000));
      const a = status(p.pid);
      await new Promise((r) => setTimeout(r, Number(idle) * 1000));
      const b = status(p.pid);
      const gone = new Promise((r) => p.once('exit', r));
      p.kill('SIGKILL');
      await gone;
      console.log(`${mode.padEnd(12)} cold open+first search ${first.ms.toFixed(1).padStart(7)} ms  RSS ${(b.rss / 1024).toFixed(1).padStart(6)} MB (anon ${(b.anon / 1024).toFixed(1)}, file ${(b.file / 1024).toFixed(1)})  threads ${b.threads}  idle CPU ${((b.cpu - a.cpu) * 1000).toFixed(0)} ms over ${idle} s`);
    }
    rmSync(dir, { recursive: true, force: true });
  })();
}
