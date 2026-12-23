'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { mkdtempSync, rmSync, existsSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { createHash } = require('node:crypto');
const { Store } = require('..');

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
