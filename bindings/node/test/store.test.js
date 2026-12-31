'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { mkdtempSync, rmSync, existsSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { createHash } = require('node:crypto');
const { Store, seal, openSealed } = require('..');

const dir = () => mkdtempSync(join(tmpdir(), 'kurwa-'));

// devops-operator's audit hash, as it is written in its state package (canonical JSON, then SHA-256)
function canonicalJson(v) { return JSON.stringify(sort(v)); }
function sort(v) {
  if (Array.isArray(v)) return v.map(sort);
  if (v && typeof v === 'object') { const o = {}; for (const k of Object.keys(v).sort()) if (v[k] !== undefined) o[k] = sort(v[k]); return o; }
  return v;
}
const rowHash = (r) => createHash('sha256').update(canonicalJson({ seq: r.seq, at: r.at, task: r.task, actor: r.actor, kind: r.kind, data: r.data, prev: r.prev })).digest('hex');

test('records: put, get, list, search, reopen', () => {
  const d = dir();
  let s = Store.open(d, { durability: 'always' });
  s.put('facts', [
    { id: 1, body: { text: 'deploy api' }, fields: { node: 'service:api', at: 100 }, text: 'Deploy the api with helm' },
    { id: 2, body: '{"x":2}', fields: { node: 'service:web', at: 200, tags: ['a', 'b'] }, text: [{ weight: 2, text: 'Web' }, { weight: 1, text: 'runs on nginx' }] },
  ]);
  assert.deepEqual(s.list('facts', { field: 'node', eq: 'service:api' }), [1]);
  assert.deepEqual(s.list('facts', { field: 'at', gte: 150 }), [2]);
  assert.deepEqual(s.list('facts', { field: 'tags', eq: 'b' }), [2]);
  assert.equal(JSON.parse(s.get('facts', 1).body).text, 'deploy api');
  assert.deepEqual(s.search('facts', { text: 'nginx', k: 3 }).map((h) => h.id), [2]);
  assert.deepEqual(s.search('facts', { text: 'helm nginx', filters: { node: ['service:api'] }, k: 3 }).map((h) => h.id), [1]);
  s.put('facts', { id: 3, body: '{}', text: 'kept elsewhere: grafana dashboards', indexOnly: true });
  assert.deepEqual(s.get('facts', 3).text, []);
  s.compact();
  s.close();
  s = Store.open(d);
  assert.deepEqual(s.search('facts', { text: 'grafana', k: 3 }).map((h) => h.id), [3]);
  const [near] = s.alike('facts', { text: 'Kept elsewhere: Grafana dashboards!' });
  assert.deepEqual([near.id, near.score], [3, 1]);
  assert.deepEqual(s.alike('facts', { text: 'grafana', filters: { node: 'nowhere' } }), []);
  assert.equal(s.count('facts'), 3);
  assert.deepEqual(s.getBodies('facts', [2, 9]), ['{"x":2}']);
  s.close();
  rmSync(d, { recursive: true });
});

test('a second open of the same directory is refused', () => {
  const d = dir();
  const s = Store.open(d);
  assert.throws(() => Store.open(d), /KURWA_LOCKED/);
  s.close();
  assert.throws(() => s.cacheSet('a', 'b'), /KURWA_CLOSED/);
});

test('openReadOnly: a picture beside the writer, no lock, writes refused', () => {
  const d = dir();
  const w = Store.open(d, { durability: 'always' });
  w.schemaSet('t', { version: 1, coldBodies: true, fieldIndex: false, indexes: [{ name: 'by', fields: ['k', 'n'] }] });
  w.txn([{ put: 't', record: { id: 1, body: '{"a":1}', fields: { k: 'x', n: 1 } } }, { put: 't', record: { id: 2, body: '{"a":2}', fields: { k: 'x', n: 2 } } }]);
  const r = Store.openReadOnly(d);
  assert.equal(r.get('t', 1).body, '{"a":1}');
  assert.deepEqual(r.listIndex('t', { index: 'by', prefix: ['x'], desc: true }), [2, 1]);
  assert.deepEqual(r.getBodies('t', [2]), ['{"a":2}']);
  assert.throws(() => r.put('t', { id: 3, body: '{}' }));
  w.put('t', { id: 3, body: '{"a":3}', fields: { k: 'x', n: 3 } });
  assert.equal(r.get('t', 3), undefined, 'a picture: later writes are not seen');
  assert.equal(Store.openReadOnly(d).get('t', 3).body, '{"a":3}', 'open again to see them');
  w.close();
  r.close();
  rmSync(d, { recursive: true, force: true });
});

test('cache with ttl and prefix scan', async () => {
  const s = Store.open(dir(), { durability: 'never' });
  s.cacheSet('drafts:ws:Q:F1', '{"a":1}');
  s.cacheSet('drafts:ws:Q:F2', '{"a":2}', 20);
  assert.equal(s.cacheGet('drafts:ws:Q:F1'), '{"a":1}');
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(s.cacheGet('drafts:ws:Q:F2'), undefined);
  assert.deepEqual(s.cacheScan('drafts:ws:').map((e) => e.key), ['drafts:ws:Q:F1']);
});

test('counters: all or nothing, refused over the limit', () => {
  const s = Store.open(dir());
  assert.equal(s.counterAdd([{ name: 'task:T', delta: 300, limit: 1000 }, { name: 'day', delta: 300, limit: 500 }]).ok, true);
  const r = s.counterAdd([{ name: 'task:T', delta: 300, limit: 1000 }, { name: 'day', delta: 300, limit: 500 }]);
  assert.equal(r.ok, false);
  assert.equal(r.refused, 1);
  assert.equal(s.counterGet('task:T'), 300);
});

test('chain hashes are the ones devops-operator computes', () => {
  const s = Store.open(dir());
  const datas = [null, { b: 1, a: [1, 'x', { z: true, y: null }] }, { text: 'quote " backslash \\ newline \n tab \t ctl \u0001 é ✓ \u2028' }, { n: 1.5, big: 1797695691048, neg: -3e-7 }];
  let prev = '0'.repeat(64);
  datas.forEach((data, i) => {
    const at = 1797695691048 + i;
    const task = i % 2 ? 'PLAT-1' : null;
    const row = s.chainAppend('audit', { at, task, actor: 'core', kind: 'task.created', data: canonicalJson(data) });
    const expect = rowHash({ seq: i + 1, at, task, actor: 'core', kind: 'task.created', data: JSON.parse(canonicalJson(data)), prev });
    assert.equal(row.hash, expect, `row ${i + 1}`);
    assert.equal(row.prev, prev);
    prev = row.hash;
  });
  assert.equal(s.chainVerify('audit').ok, true);
  const rows = s.chainRead('audit', 1, 10);
  assert.equal(rows.length, datas.length);
  // import into another stream (a migration of an existing chain)
  for (const r of rows) s.chainImport('copy', r);
  assert.deepEqual(s.chainLast('copy'), s.chainLast('audit'));
  assert.throws(() => s.chainImport('copy2', { ...rows[0], kind: 'changed' }), /does not match its hash/);
  assert.equal(s.chainImportMany('copy3', rows), rows.length);
  assert.deepEqual(s.chainLast('copy3'), s.chainLast('audit'));
  assert.throws(() => s.chainImportMany('copy4', [rows[0], rows[2]]), /where 2 is next/);
  assert.equal(s.chainLast('copy4').seq, 1);
});

test('chain rows read packed are the rows made in native code', () => {
  const s = Store.open(dir(), { durability: 'never' });
  const words = ['', 'a', 'é', '✓ check', '𝄞 clef', 'quote " \\ \n', '\u2028', 'x'.repeat(300)];
  for (let i = 0; i < 700; i++) {
    const w = (k) => words[(i * 7 + k) % words.length];
    s.chainAppend('audit', { at: 1797695691048 + i * 13, task: i % 3 ? `T-${w(1)}` : null, actor: w(2), kind: `k.${w(3)}`, data: canonicalJson({ i, t: w(4), u: [w(5)] }) });
  }
  for (const [from, n] of [[1, 1], [1, 700], [401, 300], [690, 50], [700, 1], [701, 5], [0, 3], [250, 0]]) {
    const packed = s.chainRead('audit', from, n);
    const objects = s.chainReadObjects('audit', from, n).map((r) => ({ ...r, task: r.task ?? null }));
    assert.deepEqual(packed, objects, `from ${from}, ${n}`);
  }
  const tail = s.chainRead('audit', 401, 300);
  assert.equal(tail.length, 300);
  assert.equal(tail[0].seq, 401);
  for (const r of tail) assert.equal(r.hash, rowHash({ ...r, data: JSON.parse(r.data) }));
  assert.equal(s.chainVerify('audit').ok, true);
  assert.ok(Object.isFrozen(tail[0]));
});

test('chain reads from the window of newest rows are the rows in the store, while the chain grows', () => {
  for (const chainCache of [0, 1, 64, 1024]) {
    const s = Store.open(dir(), { durability: 'never', chainCache });
    let x = 7;
    const rnd = (m) => { x = (x * 1103515245 + 12345) % 2147483648; return x % m; };
    for (let round = 0; round < 300; round++) {
      const add = rnd(4) === 0 ? rnd(200) : rnd(5);
      for (let i = 0; i < add; i++) {
        const row = { at: 1797695691048 + round, task: i % 2 ? 'T-1' : null, actor: 'core', kind: 'k', data: canonicalJson({ round, i, s: 'ü'.repeat(rnd(3)) }) };
        if (rnd(3) === 0) s.txn([{ chain: 'audit', row }]); else s.chainAppend('audit', row);
      }
      const last = s.chainLast('audit').seq;
      const kind = rnd(4);
      const n = [1, 20, 300, 1000][rnd(4)];
      const from = kind === 0 ? Math.max(1, last - n + 1) : kind === 1 ? 1 + rnd(last + 3) : kind === 2 ? Math.max(1, last - rnd(80)) : last + 1;
      const want = s.chainReadObjects('audit', from, n).map((r) => ({ ...r, task: r.task ?? null }));
      assert.deepEqual(s.chainRead('audit', from, n), want, `cache ${chainCache}, round ${round}, from ${from}, ${n} of ${last}`);
    }
  }
});

test('embeddings, when a model directory is given', { skip: !process.env.KURWA_MODEL || !existsSync(process.env.KURWA_MODEL) }, () => {
  const s = Store.open(dir(), { durability: 'never' });
  const dim = s.loadEmbedder(process.env.KURWA_MODEL);
  assert.ok(dim > 0);
  const v = s.embed('restart the gitea service');
  assert.equal(v.length, dim);
  s.put('k', [
    { id: 1, body: '{}', text: 'Restart the Gitea service with systemctl on the git host', embed: true },
    { id: 2, body: '{}', text: 'Certificates are renewed by certbot every month', embed: true },
    { id: 3, body: '{}', text: 'The CI runner has six cores', embed: true },
  ]);
  const h = s.search('k', { text: 'how do I reboot gitea', embed: true, k: 3 });
  assert.equal(h[0].id, 1);
  const v2 = s.search('k', { text: 'TLS cert renewal', embed: true, k: 1 });
  assert.equal(v2[0].id, 2);
});

test('txn: records, counters and chain rows in one write, with conditions', () => {
  const d = dir();
  let s = Store.open(d, { durability: 'never' });
  let r = s.txn([
    { put: 'task.steps', record: { id: 1, body: { state: 'pending' }, fields: { state: 'pending' } } },
    { counter: { name: 'spend:T', delta: 5, limit: 10 } },
    { chain: 'audit', row: { at: 1797695691048, task: 'T', actor: 'core', kind: 'step.created', data: '{"step":1}' } },
  ], [{ coll: 'task.steps', id: 1, absent: true }]);
  assert.equal(r.ok, true);
  assert.equal(r.failed, undefined);
  assert.equal(r.results[0].id, 1);
  assert.equal(r.results[1].value, 5);
  assert.equal(r.results[2].row.seq, 1);
  const v = s.get('task.steps', 1).version;
  assert.equal(v, r.lsn);
  assert.equal(s.version('task.steps', 1), v);
  // compare-and-set: only the first approval with this version commits
  const approve = (by) => s.txn([{ put: 'task.steps', record: { id: 1, body: { state: 'approved', by }, fields: { state: 'approved' } } }],
    [{ coll: 'task.steps', id: 1, version: v }, { coll: 'task.steps', id: 1, field: 'state', eq: 'pending' }]);
  assert.equal(approve('ann').ok, true);
  r = approve('bob');
  assert.equal(r.ok, false);
  assert.equal(r.failed.kind, 'cond');
  assert.equal(r.failed.index, 0);
  // over a limit: nothing of it is written
  r = s.txn([{ put: 'x', record: { id: 1, body: '{}' } }, { counter: { name: 'spend:T', delta: 6, limit: 10 } }]);
  assert.equal(r.ok, false);
  assert.equal(r.failed.kind, 'limit');
  assert.equal(s.get('x', 1), undefined);
  assert.equal(s.txn([{ delete: 'task.steps', id: 1 }, { delete: 'task.steps', id: 1 }]).results.map((x) => x.deleted).join(), 'true,false');
  assert.throws(() => s.txn([{ nothing: 1 }]), /^TypeError: a transaction operation: /);
  assert.equal(s.stats().v3, true);
  s.close();
  s = Store.open(d);
  assert.equal(s.chainVerify('audit').rows, 1);
  assert.equal(s.counterGet('spend:T'), 5);
  s.close();
  rmSync(d, { recursive: true });
});

test('migrations run once, with a schema and data in one write', () => {
  const d = dir();
  let s = Store.open(d, { durability: 'never' });
  s.put('users', { id: 1, body: { email: 'a@example.org' }, fields: { email: 'a@example.org' } });
  let runs = 0;
  const m1 = () => { runs++; return [{ schema: 'users', def: { unique: [{ name: 'email', fields: ['email'] }] } }, { put: 'users', record: { id: 2, body: { email: 'b@example.org' }, fields: { email: 'b@example.org' } } }]; };
  assert.equal(s.migrate('0001-users-unique', 1, m1), true);
  assert.equal(s.migrate('0001-users-unique', 1, m1), false);
  assert.equal(runs, 1);
  assert.equal(s.migration('0001-users-unique').version, 1);
  // refused: not marked, nothing written
  assert.throws(() => s.migrate('0002-dup', 1, () => [{ put: 'users', record: { id: 3, body: '{}', fields: { email: 'a@example.org' } } }]), /KURWA_INVALID: migration 0002-dup refused/);
  assert.equal(s.migration('0002-dup'), undefined);
  assert.equal(s.get('users', 3), undefined);
  s.close();
  s = Store.open(d);
  assert.equal(s.migrate('0001-users-unique', 1, m1), false);
  assert.equal(runs, 1);
  assert.deepEqual(s.migrations().map((m) => m.name), ['0001-users-unique']);
  assert.equal(s.getUnique('users', 'email', ['b@example.org']).id, 2);
  s.close();
  rmSync(d, { recursive: true });
});

test('sealed collections take only sealed values', () => {
  const d = dir();
  let s = Store.open(d, { durability: 'never' });
  s.schemaSet('cfg.connections', { sealed: true });
  const body = seal({ keyId: 'k1', nonce: Buffer.alloc(12, 7), ciphertext: Buffer.from([1, 2, 3, 4, 5]) });
  assert.match(body, /^kurwa:sealed:v1:k1:/);
  s.put('cfg.connections', { id: 1, body, fields: { name: 'git' } });
  assert.deepEqual([...openSealed(s.get('cfg.connections', 1).body).ciphertext], [1, 2, 3, 4, 5]);
  assert.throws(() => s.put('cfg.connections', { id: 2, body: { token: 'plain' } }), /sealed/);
  assert.throws(() => openSealed('plain'), /not a sealed value/);
  assert.equal(s.schema('cfg.connections').sealed, true);
  s.close();
  rmSync(d, { recursive: true });
});

test('rings keep the newest records of each group', () => {
  const d = dir();
  const s = Store.open(d, { durability: 'never' });
  s.schemaSet('tele.poller_run', { keepLast: { by: ['component'], keep: 2 } });
  for (const [id, c] of [[1, 'a'], [2, 'a'], [3, 'b'], [4, 'a']]) s.put('tele.poller_run', { id, body: '{}', fields: { component: c } });
  assert.deepEqual(s.ids('tele.poller_run'), [2, 3, 4]);
  assert.deepEqual(s.schema('tele.poller_run').keepLast, { by: ['component'], keep: 2 });
  s.close();
  rmSync(d, { recursive: true });
});

test('bodies read borrowed: getBodies, getJson, listIndexJson', () => {
  const d = dir();
  const s = Store.open(d, { durability: 'never' });
  s.schemaSet('ev', { version: 1, indexes: [{ name: 'by_task', fields: ['task', 'seq'] }] });
  s.put('ev', [1, 2, 3, 4].map((i) => ({ id: i, body: { seq: i, task: i % 2 ? 'a' : 'b', t: `é ${'x'.repeat(i)} ✓` }, fields: { task: i % 2 ? 'a' : 'b', seq: i } })));
  s.put('ev', [{ id: 9, body: 'not json "é"', fields: {} }]);
  assert.deepEqual(s.getBodies('ev', [4, 99, 9, 1]), [JSON.stringify({ seq: 4, task: 'b', t: 'é xxxx ✓' }), 'not json "é"', JSON.stringify({ seq: 1, task: 'a', t: 'é x ✓' })]);
  assert.deepEqual(s.getJson('ev', [3, 99, 1]).map((b) => b.seq), [3, 1]);
  assert.deepEqual(s.getJson('ev', []), []);
  assert.deepEqual(s.listIndexJson('ev', { index: 'by_task', prefix: ['a'], gte: 2 }), [{ seq: 3, task: 'a', t: 'é xxx ✓' }]);
  assert.deepEqual(s.listIndexJson('ev', { index: 'by_task', prefix: ['b'], desc: true }).map((b) => b.seq), [4, 2]);
  assert.throws(() => s.listIndexJson('ev', { index: 'nope' }), /no index/);
  s.close();
  rmSync(d, { recursive: true });
});

test('JSON pages keep every character: Latin-1 as is, the rest as escapes; a collection without a field index', () => {
  const d = dir();
  const s = Store.open(d, { durability: 'never' });
  s.schemaSet('ev', { version: 1, fieldIndex: false, coldBodies: true, indexes: [{ name: 'by_task', fields: ['task', 'seq'] }] });
  assert.equal(s.schema('ev').fieldIndex, false);
  const texts = ['plain', 'naïve café ÿ', 'вывод kubectl — готово', 'emoji 🚀 and 𝄞', 'quote " backslash \\ newline \n tab \t', 'mixed é ✓ \u2028 \u00a0', ''];
  s.put('ev', texts.map((t, i) => ({ id: i + 1, body: { seq: i + 1, task: 'a', t }, fields: { task: 'a', seq: i + 1 } })));
  assert.deepEqual(s.listIndexJson('ev', { index: 'by_task', prefix: ['a'] }).map((b) => b.t), texts);
  assert.deepEqual(s.getJson('ev', [3, 4]).map((b) => b.t), texts.slice(2, 4));
  // without a field index, list walks the records: the same answer
  assert.deepEqual(s.list('ev', { field: 'task', eq: 'a' }), [1, 2, 3, 4, 5, 6, 7]);
  s.compact();
  assert.deepEqual(s.listIndexJson('ev', { index: 'by_task', prefix: ['a'], gte: 3, limit: 2 }).map((b) => b.t), texts.slice(2, 4));
  // a page past one part (~48 kB) comes in several texts, joined in order; a body larger than a part is one part
  const big = Array.from({ length: 300 }, (_, i) => ({ id: 100 + i, body: { seq: 100 + i, task: 'b', t: `${i % 7 ? 'x' : 'ж'}`.repeat(i === 150 ? 70_000 : 900) }, fields: { task: 'b', seq: 100 + i } }));
  s.put('ev', big);
  const page = s.listIndexJson('ev', { index: 'by_task', prefix: ['b'], limit: 1000 });
  assert.deepEqual(page.map((b) => b.seq), big.map((b) => b.id));
  assert.deepEqual(page.map((b) => b.t), big.map((b) => b.body.t));
  assert.equal(s.n.listIndexJson('ev', { index: 'by_task', prefix: ['b'], limit: 1000 }).length > 3, true);
  assert.deepEqual(s.listIndexJson('ev', { index: 'by_task', prefix: ['none'] }), []);
  s.close();
  rmSync(d, { recursive: true });
});

test('chain checkpoints: retention, signatures, verify', () => {
  const d = dir();
  let s = Store.open(d, { durability: 'never' });
  for (let i = 1; i <= 30; i++) s.chainAppend('audit', { at: i, task: null, actor: 'a', kind: 'k', data: JSON.stringify({ i }) });
  const all = s.chainRead('audit', 1, 100);
  const key = Buffer.from('secret key bytes');
  const c = s.chainCheckpoint('audit', 10, { keyId: 'k1', key });
  assert.equal(c.seq, 10); assert.equal(c.rows, 10); assert.equal(c.hash, all[9].hash); assert.equal(c.keyId, 'k1');
  assert.throws(() => s.chainCheckpoint('audit', 12, { keyId: 'k1' }), /keyId and key/);
  assert.equal(s.chainFirst('audit'), 11);
  assert.deepEqual(s.chainRead('audit', 1, 5).map((r) => r.seq), [11, 12, 13, 14, 15]);
  let v = s.chainVerify('audit');
  assert.equal(v.ok, true); assert.equal(v.from, 11); assert.equal(v.rows, 30); assert.equal(v.unchecked, 1);
  assert.equal(s.chainVerify('audit', { k1: key }).unchecked, 0);
  assert.equal(s.chainVerify('audit', { k1: Buffer.from('wrong') }).ok, false);
  s.chainCheckpoint('audit', 25, { archive: true });
  s.close();
  s = Store.open(d);
  assert.deepEqual(s.chainCheckpoints('audit').map((x) => [x.seq, x.rows]), [[10, 10], [25, 15]]);
  assert.equal(s.chainCheckpoints('audit')[1].prev, c.id);
  assert.deepEqual(s.chainRead('audit', 1, 100), all.slice(25));
  v = s.chainVerify('audit', { k1: key });
  assert.equal(v.ok, true); assert.equal(v.checkpoints, 2);
  assert.ok(existsSync(join(d, 'chain-audit.000000000011-000000000025.arch')));
  s.close();
  rmSync(d, { recursive: true });
});

test('key sets: mark, get, first, delete, scan', () => {
  const { setKeyHash } = require('..');
  const d = dir();
  let s = Store.open(d, { durability: 'never' });
  assert.equal(s.setMark('fx.seen', 'gitea\u0000issue-1', { at: 100, exp: 200 }), true);
  assert.equal(s.setMark('fx.seen', 'gitea\u0000issue-1', { at: 150, exp: 250 }), false);
  assert.equal(s.setMark('fx.seen', 'gitea\u0000issue-1', { at: 250, exp: 350 }), true, 'expired by the caller clock');
  assert.deepEqual(s.setGet('fx.seen', 'gitea\u0000issue-1'), { at: 250, exp: 350 });
  assert.equal(s.setGet('fx.seen', 'nope'), undefined);
  s.setPut('fx.deny', [{ key: 'repo:a', at: 1, val: 'frozen' }, { key: 'repo:b', at: 2, val: 'no' }]);
  assert.deepEqual(s.setFirst('fx.deny', ['x', 'repo:b', 'repo:a'], 10), { key: 'repo:b', index: 1, at: 2, exp: 0, val: 'no' });
  assert.equal(s.setDel('fx.deny', ['repo:a', 'zz']), 1);
  assert.deepEqual(s.setScan('fx.deny'), [{ hash: setKeyHash('repo:b'), at: 2, exp: 0, val: 'no' }]);
  assert.equal(s.stats().setKeys, 2);
  s.close();
  s = Store.open(d);
  assert.equal(s.setCount('fx.deny'), 1);
  assert.deepEqual(s.setGet('fx.seen', 'gitea\u0000issue-1'), { at: 250, exp: 350 });
  s.close();
  rmSync(d, { recursive: true });
});

test('cold bodies: bodies on disk read back the same', () => {
  const d = dir();
  let s = Store.open(d, { durability: 'never' });
  s.schemaSet('ev', { version: 1, coldBodies: true, indexes: [{ name: 'by_seq', fields: ['seq'] }] });
  assert.equal(s.schema('ev').coldBodies, true);
  s.put('ev', Array.from({ length: 200 }, (_, i) => ({ id: i + 1, body: { seq: i + 1, t: 'é'.repeat(i) }, fields: { seq: i + 1 } })));
  s.compact();
  assert.ok(s.stats().coldBytes > 0);
  assert.equal(s.stats().coldRamBytes, 0);
  assert.deepEqual(s.getJson('ev', [5, 1]).map((b) => b.seq), [5, 1]);
  assert.equal(JSON.parse(s.get('ev', 7).body).t, 'é'.repeat(6));
  s.close();
  s = Store.open(d);
  assert.equal(s.listIndexJson('ev', { index: 'by_seq', gte: 199 }).length, 2);
  s.close();
  rmSync(d, { recursive: true });
});

test('filtered search: filter first gives the per-record answers (vector, text, hybrid)', () => {
  const d = dir();
  const s = Store.open(d, { durability: 'never' });
  let x = 42;
  const rnd = () => { x = (x * 1103515245 + 12345) % 2147483648; return x / 2147483648 - 0.5; };
  const W = ['deploy', 'runner', 'nginx', 'helm', 'backup', 'alert', 'token', 'queue'];
  const items = Array.from({ length: 2000 }, (_, i) => ({
    id: i + 1, node: `n${Math.min(Math.floor(rnd() * 20 + 10), Math.floor(rnd() * 20 + 10)) - 10}`, at: Math.floor((rnd() + 0.5) * 1000),
    text: Array.from({ length: 5 }, () => W[Math.floor((rnd() + 0.5) * W.length)]).join(' '), vector: Array.from({ length: 12 }, rnd),
  }));
  s.put('k', items.map((it) => ({ id: it.id, body: {}, text: it.text, vector: it.vector, fields: { node: it.node, at: it.at } })));
  const byId = new Map(items.map((it) => [it.id, it]));
  const ref = (q, pass) => s.search('k', { ...q, filters: undefined, k: 1 << 20 }).filter((h) => pass(byId.get(h.id))).slice(0, q.k).map((h) => h.id);
  for (let r = 0; r < 30; r++) {
    const node = `n${r % 22}`; const lo = (r * 37) % 900;
    const v = Array.from({ length: 12 }, rnd);
    const text = `${W[r % W.length]} ${W[(r * 3) % W.length]}`;
    for (const [filters, pass] of [[{ node }, (it) => it.node === node], [{ at: { gte: lo, lt: lo + 100 } }, (it) => it.at >= lo && it.at < lo + 100], [{ node: [node, 'n0'] }, (it) => it.node === node || it.node === 'n0']]) {
      for (const q of [{ vector: v, k: 10 }, { text, k: 10 }]) assert.deepEqual(s.search('k', { ...q, filters }).map((h) => h.id), ref(q, pass), JSON.stringify({ r, filters, q: Object.keys(q) }));
    }
    // hybrid: fused from the filtered lists, so its hits all pass the filter
    const h = s.search('k', { text, vector: v, k: 10, filters: { node } });
    assert.ok(h.every((x) => byId.get(x.id).node === node));
  }
  s.close();
  rmSync(d, { recursive: true });
});

test('vector index: binary pre-filter past its line, exact on request, options, fusion depth, a graph only when asked', () => {
  const d = dir();
  let x = 3;
  const rnd = () => ((x = (x * 1103515245 + 12345) % 2147483648) / 2147483648) - 0.5;
  const centres = Array.from({ length: 40 }, () => Array.from({ length: 32 }, rnd));
  const vec = (i) => centres[i % 40].map((c) => c + rnd() * 0.3);
  const vs = Array.from({ length: 6000 }, (_, i) => vec(i));
  let s = Store.open(d, { vectorIndex: { prefilterMin: 5000 } });
  for (let i = 0; i < 6000; i += 500) s.put('v', vs.slice(i, i + 500).map((v, j) => ({ id: i + j + 1, body: {}, vector: v, text: `item ${i + j}`, fields: { node: `n${(i + j) % 4}` } })));
  let st = s.stats();
  assert.equal(st.prefilters, 1);
  assert.equal(st.vectorGraphs, 0);
  let hit = 0;
  for (let i = 0; i < 100; i++) {
    const q = vec(i * 7);
    const got = s.search('v', { vector: q, k: 10 }).map((h) => h.id);
    const want = new Set(s.search('v', { vector: q, k: 10, exact: true }).map((h) => h.id));
    hit += got.filter((id) => want.has(id)).length;
  }
  assert.ok(hit / 1000 >= 0.95, `recall ${hit / 1000}`);
  assert.ok(s.stats().prefilterRecall >= 0.95);
  // fusionDepth 0: complete lists; a number: that depth
  const a = s.search('v', { text: 'item', vector: vs[0], k: 5, fusionDepth: 0 });
  const b = s.search('v', { text: 'item', vector: vs[0], k: 5, fusionDepth: 50 });
  assert.equal(a.length, 5);
  assert.equal(b.length, 5);
  assert.throws(() => Store.open(join(d, 'x'), { vectorIndex: { m: 1 } }));
  s.close();
  // a graph only when asked; saved and read back
  s = Store.open(d, { vectorIndex: { graphMin: 5000, prefilterMin: 0 } });
  st = s.stats();
  assert.equal(st.prefilters, 0);
  assert.equal(st.vectorGraphs, 1);
  assert.equal(st.graphNodes, 6000);
  assert.equal(s.search('v', { vector: vs[9], k: 3, ef: 64 })[0].id, 10);
  s.close();
  rmSync(d, { recursive: true });
});

test('backup: a checked copy beside the writer; isLocked', () => {
  const dir = mkdtempSync(join(tmpdir(), 'kurwa-bk-'));
  const into = join(mkdtempSync(join(tmpdir(), 'kurwa-bk-')), 'copy');
  const s = Store.open(dir, { durability: 'always' });
  s.txn([{ put: 'a', record: { id: 1, body: '{"n":1}' } }, { chain: 'audit', row: { at: 1, actor: 'x', kind: 'k', data: '{}' } }], []);
  assert.equal(Store.isLocked(dir), true);
  const r = Store.backup(dir, into);
  assert.deepEqual([r.records, r.chains, r.chainRows], [1, 1, 1]);
  assert.ok(r.files.length >= 2 && r.bytes > 0 && !r.files.includes('LOCK'));
  assert.throws(() => Store.backup(dir, into), /not empty/);
  s.close();
  assert.equal(Store.isLocked(dir), false);
  const c = Store.open(into);
  assert.deepEqual(c.getJson('a', [1]), [{ n: 1 }]);
  c.close();
});
