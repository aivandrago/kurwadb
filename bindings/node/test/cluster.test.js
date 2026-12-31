'use strict';
// The cluster client against three kurwa-server processes (KURWA_SERVER: the binary; skipped without it): the same
// calls on `open({ dir })` and `open({ cluster })` give the same answers, and the cluster-only calls (leases, fences,
// effect-once) work. Run: KURWA_SERVER=target/debug/kurwa-server node --test test/cluster.test.js
const test = require('node:test');
const assert = require('node:assert/strict');
const { spawn, execFileSync } = require('node:child_process');
const net = require('node:net');
const { mkdtempSync, rmSync, writeFileSync, readFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { open, crc32, clusterFeatures } = require('../cluster.js');

const BIN = process.env.KURWA_SERVER;

// all of them held at once: ports asked for one after another can repeat, and the second server then does not start
const freePorts = async (n) => {
  const held = await Promise.all(Array.from({ length: n }, () => new Promise((res, rej) => { const s = net.createServer(); s.once('error', rej); s.listen(0, '127.0.0.1', () => res(s)); })));
  const ports = held.map((s) => s.address().port);
  await Promise.all(held.map((s) => new Promise((res) => s.close(res))));
  return ports;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function cluster(n = 3, extra = []) {
  const root = mkdtempSync(join(tmpdir(), 'kurwa-cl-'));
  const ports = [];
  const free = await freePorts(3 * n);
  for (let i = 0; i < n; i++) ports.push({ client: free[3 * i], peer: free[3 * i + 1], http: free[3 * i + 2] });
  const peers = ports.map((p) => `127.0.0.1:${p.peer}`).join(',');
  const procs = [];
  for (let i = n - 1; i >= 0; i--) {
    const p = ports[i];
    const args = ['--id', String(i), '--dir', join(root, `r${i}`), '--peers', peers, '--client', `127.0.0.1:${p.client}`, '--peer', `127.0.0.1:${p.peer}`, '--http', `127.0.0.1:${p.http}`, '--heartbeat-ms', '50', '--election-ms', '300-600', ...extra];
    const c = spawn(BIN, args, { stdio: ['ignore', 'ignore', 'pipe'] });
    c.stderr.on('data', (d) => process.env.KURWA_TEST_LOG && process.stderr.write(d));
    procs[i] = c;
  }
  const ready = async (p) => { try { const r = await fetch(`http://127.0.0.1:${p.http}/ready`); return r.status === 200; } catch { return false; } };
  for (let t = 0; t < 300; t++) {
    const st = await Promise.all(ports.map(async (p) => { try { return await (await fetch(`http://127.0.0.1:${p.http}/status`)).json(); } catch { return null; } }));
    if (st.every((s) => s && s.status.voters.length === n && s.status.learners.length === 0) && (await Promise.all(ports.map(ready))).every(Boolean)) break;
    await sleep(100);
  }
  return {
    addrs: ports.map((p) => `127.0.0.1:${p.client}`),
    ports,
    procs,
    async stop() {
      for (const c of procs) if (c.exitCode === null) c.kill('SIGTERM');
      await Promise.all(procs.map((c) => c.exitCode === null ? new Promise((r) => c.once('exit', r)) : null));
      rmSync(root, { recursive: true, force: true });
    },
  };
}

test('crc32 is the one of the frames (zlib polynomial)', () => {
  assert.equal(crc32(Buffer.from('123456789')), 0xcbf43926);
});

test('the same calls give the same answers embedded and on a cluster', { skip: !BIN && 'KURWA_SERVER not set' }, async () => {
  const cl = await cluster(3);
  const dir = mkdtempSync(join(tmpdir(), 'kurwa-emb-'));
  const local = await open({ dir });
  const remote = await open({ cluster: cl.addrs });
  try {
    const run = async (s) => {
      const out = {};
      await s.schemaSet('tasks', { unique: [{ name: 'by_key', fields: ['key'] }], indexes: [{ name: 'by_state', fields: ['state', 'at'] }] });
      out.schema = await s.schema('tasks');
      await s.put('tasks', [
        { id: 1, body: { title: 'deploy api' }, fields: { key: 'k1', state: 'open', at: 10 }, text: 'Deploy the api with helm' },
        { id: 2, body: '{"title":"web"}', fields: { key: 'k2', state: 'open', at: 20 }, text: 'web runs on nginx' },
        { id: 3, body: { title: 'db' }, fields: { key: 'k3', state: 'done', at: 30 }, text: 'database backup' },
      ]);
      out.get = await s.get('tasks', 1);
      out.missing = await s.get('tasks', 99);
      out.unique = await s.getUnique('tasks', 'by_key', 'k2');
      out.count = await s.count('tasks');
      out.ids = await s.ids('tasks');
      out.list = await s.list('tasks', { field: 'state', eq: 'open' });
      out.listIndex = await s.listIndex('tasks', { index: 'by_state', prefix: ['open'], gte: 15 });
      out.listIndexJson = await s.listIndexJson('tasks', { index: 'by_state', prefix: ['open'] });
      out.getJson = await s.getJson('tasks', [3, 1, 42]);
      out.getBodies = await s.getBodies('tasks', [2]);
      out.search = (await s.search('tasks', { text: 'api helm', k: 2 })).map((h) => h.id);
      out.alike = [await s.alike('tasks', { text: 'the api, deployed with helm' }), await s.alike('tasks', { terms: ['nginx', 'web'], filters: { state: 'open' }, k: 1, min: 0.1 }), await s.alike('tasks', { text: 'nothing here' })];
      out.version = await s.version('tasks', 1);
      out.dupe = await s.put('tasks', [{ id: 4, body: '{}', fields: { key: 'k1' } }]).then(() => 'ok', (e) => e.message.split(':')[0]);
      out.txnOk = await s.txn([{ put: 'tasks', record: { id: 5, body: '{"t":5}', fields: { key: 'k5', state: 'open', at: 50 } } }, { counter: { name: 'made', delta: 1 } }], [{ coll: 'tasks', id: 5, absent: true }]);
      out.txnNo = await s.txn([{ put: 'tasks', record: { id: 5, body: '{}' } }], [{ coll: 'tasks', id: 5, absent: true }]);
      delete out.txnOk.lsn; delete out.txnNo.lsn;
      out.seq = [await s.seqNext('ids', 3), await s.seqNext('ids'), await s.seqLast('ids')];
      out.counter = [await s.counterAdd([{ name: 'budget', delta: 6, limit: 10 }]), await s.counterAdd({ name: 'budget', delta: 6, limit: 10 }), await s.counterGet('budget')];
      await s.cacheSet('c:1', 'one', 60000);
      await s.cacheSet('c:2', 'two');
      out.cache = [await s.cacheGet('c:1'), await s.cacheGet('nope'), await s.cacheScan('c:'), await s.cacheDel('c:2'), await s.cacheDel('c:2')];
      out.migrate = [await s.migrate('m1', 1, () => [{ put: 'tasks', record: { id: 9, body: '{"m":1}', fields: { key: 'k9' } } }]), await s.migrate('m1', 1, () => [])];
      out.migration = (await s.migration('m1'))?.version;
      await s.setPut('known', [{ key: 'a', at: 1, exp: 0, val: 'x' }, { key: 'b', at: 1, exp: 0 }]);
      out.set = [await s.setGet('known', 'a'), await s.setFirst('known', ['z', 'b'], 5), await s.setCount('known'), await s.setDel('known', ['a', 'q'])];
      out.deleted = [await s.delete('tasks', 3), await s.delete('tasks', 3)];
      out.after = await s.ids('tasks');
      await s.dropCollection('tasks');
      out.dropped = await s.count('tasks');
      return out;
    };
    const plain = (x) => JSON.parse(JSON.stringify(x));
    const a = plain(await run(local));
    const b = plain(await run(remote));
    assert.deepEqual(b, a);
    assert.deepEqual(a.alike.map((x) => x.map((h) => h.id)), [[1], [2], []]);
    assert.equal(a.dupe, 'KURWA_CONFLICT');
    assert.deepEqual(a.counter[1].ok, false);

    // chains: rows link and verify the same way (times differ: the cluster stamps its command time)
    const r1 = await remote.chainAppend('audit', { actor: 'op', kind: 'deploy', data: '{"svc":"api"}' });
    const r2 = await remote.chainAppend('audit', { actor: 'op', kind: 'check', data: '{"ok":true}' });
    assert.equal(r2.prev, r1.hash);
    assert.deepEqual((await remote.chainRead('audit', 1, 10)).map((r) => r.seq), [1, 2]);
    assert.equal((await remote.chainLast('audit')).hash, r2.hash);
    assert.equal((await remote.chainVerify('audit')).ok, true);
    assert.equal(await remote.chainFirst('audit'), 1);

    // cluster only: effect once, leases with fences, writes fenced by a lease
    assert.equal(await remote.effectOnce('sent', 'mail-1', 60000), true);
    assert.equal(await remote.effectOnce('sent', 'mail-1', 60000), false);
    assert.equal(await local.effectOnce('sent', 'mail-1', 60000), true);
    assert.equal(await local.effectOnce('sent', 'mail-1', 60000), false);
    const l1 = await remote.leaseAcquire('leader', 'pod-a', 30000);
    assert.equal(l1.ok, true);
    const l2 = await remote.leaseAcquire('leader', 'pod-b', 30000);
    assert.equal(l2.ok, false);
    assert.equal(l2.owner, 'pod-a');
    await remote.fenced({ key: 'leader', owner: 'pod-a', fence: l1.fence }, 'put', 'jobs', { id: 1, body: '{}' });
    await assert.rejects(remote.fenced({ key: 'leader', owner: 'pod-b', fence: l1.fence }, 'put', 'jobs', { id: 2, body: '{}' }), (e) => e.code === 'KURWA_FENCED');
    assert.deepEqual(await remote.ids('jobs'), [1]);
    assert.equal((await remote.lease('leader')).owner, 'pod-a');
    assert.equal((await remote.leaseRelease('leader', 'pod-a', l1.fence)).ok, true);
    assert.equal(await remote.lease('leader'), undefined);

    // a stale read on a follower, explicit per call
    const st = await remote.clusterStatus();
    assert.equal(st.voters.length, 3);
    const follower = new (require('../cluster.js').ClusterStore)([cl.addrs[(st.leader + 1) % 3]], { read: 'stale:5000' });
    await sleep(300);
    assert.deepEqual(await follower.ids('jobs'), [1]);
    await follower.close();

    // the leader stops: calls go on through the others
    const leader = st.leader;
    cl.procs[leader].kill('SIGTERM');
    await new Promise((r) => cl.procs[leader].once('exit', r));
    for (let i = 0; i < 20; i++) await remote.counterAdd({ name: 'after', delta: 1 });
    assert.equal(await remote.counterGet('after'), 20);
  } finally {
    await remote.close();
    await local.close();
    rmSync(dir, { recursive: true, force: true });
    await cl.stop();
  }
});

test('mutual TLS and a client token', { skip: !BIN && 'KURWA_SERVER not set' }, async () => {
  assert.deepEqual([...clusterFeatures], ['tls', 'token', 'setScan', 'setDrop', 'chainCheckpoint', 'changes', 'lastBackup', 'pack']);
  assert.deepEqual(require('../index.js').clusterFeatures, clusterFeatures);
  const certs = mkdtempSync(join(tmpdir(), 'kurwa-certs-'));
  execFileSync(BIN, ['certs', '--release', 'kc', '--names', 'localhost,127.0.0.1', '--clients', 'app,other', '--out', certs]);
  writeFileSync(join(certs, 'tokens'), 'app 0123456789abcdef-node\n');
  const cl = await cluster(3, ['--tls-dir', join(certs, 'kc-tls'), '--tls-clients', 'app', '--tls-peers', 'localhost', '--client-tokens', join(certs, 'tokens')]);
  const app = join(certs, 'kc-client-app');
  try {
    // { dir }, and { ca, cert, key } as paths and as PEM text
    const a = await open({ cluster: cl.addrs, tls: { dir: app }, token: '0123456789abcdef-node' });
    await a.put('notes', [{ id: 1, body: { t: 'over tls' } }]);
    const b = await open({ cluster: cl.addrs, tls: { ca: join(app, 'ca.crt'), cert: join(app, 'tls.crt'), key: readFileSync(join(app, 'tls.key'), 'utf8'), servername: 'localhost' }, token: '0123456789abcdef-node' });
    assert.deepEqual(JSON.parse((await b.get('notes', 1, 'linearizable')).body), { t: 'over tls' });
    await a.close(); await b.close();
    // refused: a wrong token (KURWA_DENIED, not retried), no token, no TLS, a certificate not let in
    await assert.rejects(open({ cluster: cl.addrs, tls: { dir: app }, token: 'wrong-token-0123456789' }), (e) => e.code === 'KURWA_DENIED');
    await assert.rejects(open({ cluster: cl.addrs, tls: { dir: app } }), (e) => e.code === 'KURWA_DENIED');
    await assert.rejects(open({ cluster: cl.addrs, retryMs: 1500, token: '0123456789abcdef-node' }), (e) => e.code === 'KURWA_CONN' || e.code === 'KURWA_UNKNOWN');
    await assert.rejects(open({ cluster: cl.addrs, retryMs: 1500, tls: { dir: join(certs, 'kc-client-other') }, token: '0123456789abcdef-node' }), (e) => e.code === 'KURWA_CONN' || e.code === 'KURWA_UNKNOWN');
    await assert.rejects(open({ cluster: cl.addrs, tls: 'yes' }), TypeError);
  } finally {
    await cl.stop();
    rmSync(certs, { recursive: true, force: true });
  }
});

test('key sets and chain checkpoints on a cluster, as embedded', { skip: !BIN && 'KURWA_SERVER not set' }, async () => {
  const kdir = mkdtempSync(join(tmpdir(), 'kurwa-ck-'));
  writeFileSync(join(kdir, 'keys'), 'k1 AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=\n');
  const cl = await cluster(3, ['--checkpoint-keys', join(kdir, 'keys'), '--auto-enable-version']);
  const dir = mkdtempSync(join(tmpdir(), 'kurwa-emb-'));
  const local = await open({ dir });
  const remote = await open({ cluster: cl.addrs });
  try {
    for (let t = 0; t < 100 && (await remote.clusterStatus()).active_version !== 2; t++) await sleep(100);
    const run = async (s) => {
      await s.setPut('seen', [{ key: 'a', at: 1, exp: 0 }, { key: 'b', at: 2, exp: 0, val: 'x' }]);
      const scan = await s.setScan('seen');
      await s.setDrop('seen');
      return { scan, count: await s.setCount('seen') };
    };
    assert.deepEqual(await run(remote), await run(local));
    for (let i = 0; i < 6; i++) await remote.chainAppend('audit', { actor: 'a', kind: 'k', data: JSON.stringify({ i }) });
    await assert.rejects(remote.chainCheckpoint('audit', 3, { keyId: 'k1', key: Buffer.alloc(32) }), (e) => e.code === 'KURWA_INVALID');
    const ck = await remote.chainCheckpoint('audit', 3, { keyId: 'k1' });
    assert.equal(ck.seq, 3);
    assert.equal(ck.keyId, 'k1');
    assert.deepEqual(await remote.chainCheckpoints('audit'), [ck]);
    assert.equal(await remote.chainFirst('audit'), 4);
    const v = await remote.chainVerify('audit');
    assert.equal(v.ok, true);
    assert.equal(v.checkpoints, 1);
  } finally {
    await remote.close(); await local.close();
    await cl.stop();
    rmSync(dir, { recursive: true, force: true });
    rmSync(kdir, { recursive: true, force: true });
  }
});

test('the change feed: changes, watch, resume', { skip: !BIN && 'KURWA_SERVER not set' }, async () => {
  const cl = await cluster(3);
  const db = await open({ cluster: cl.addrs });
  try {
    const head = (await db.changes(0, { limit: 1 })).head;
    const seen = [];
    const w = db.watch({ colls: ['tasks'] }, async (evs) => { seen.push(...evs); await sleep(50); }, { waitMs: 2000 });
    await sleep(200);
    await db.put('tasks', [{ id: 1, body: { t: 'a' } }, { id: 2, body: { t: 'b' } }]);
    await db.put('other', [{ id: 9, body: {} }]);
    await db.delete('tasks', 1);
    for (let t = 0; t < 100 && seen.length < 3; t++) await sleep(50);
    assert.deepEqual(seen.map((e) => [e.kind, e.name, e.id]), [['put', 'tasks', 1], ['put', 'tasks', 2], ['delete', 'tasks', 1]]);
    w.close();
    // resume from a saved position on another replica: the same events
    const one = await open({ cluster: [cl.addrs[2]] });
    const p = await one.changes(head, { colls: ['tasks'] });
    assert.deepEqual(p.events.map((e) => e.id), [1, 2, 1]);
    const again = await one.changes(p.next, { colls: ['tasks'] });
    assert.deepEqual(again.events, []);
    await one.close();
  } finally {
    await db.close();
    await cl.stop();
  }
});

test('the context pack on a cluster, as embedded', { skip: !BIN && 'KURWA_SERVER not set' }, async () => {
  const cl = await cluster(3);
  const dir = mkdtempSync(join(tmpdir(), 'kurwa-pk-'));
  const local = await open({ dir });
  const remote = await open({ cluster: cl.addrs });
  const unit = (i) => { const v = new Array(8).fill(0); v[i % 8] = 1; return v; };
  try {
    const fill = async (s) => {
      const f = (id, node, status, text, v) => ({ id, body: {}, fields: { node, status }, text, vector: unit(v) });
      await s.put('facts', [f(1, 'task:1', 'confirmed', 'deploy of api failed at step three', 0), f(2, 'svc:api', 'confirmed', 'api deploy uses a canary', 1),
        f(3, 'svc:api', 'confirmed', 'api deploy uses a canary!', 1), f(4, 'org', 'confirmed', 'deploy freeze on fridays', 2), f(5, 'svc:api', 'retired', 'old deploy', 3)]);
      await s.put('chunks', [{ id: 10, body: {}, fields: { node: 'svc:api' }, vector: unit(5) }, { id: 11, body: {}, fields: { node: 'svc:api' }, vector: unit(6) }]);
    };
    await fill(local); await fill(remote);
    const q = {
      text: 'deploy canary', vector: unit(1), budget: 2000,
      scope: { 'task:1': 'task', 'svc:api': 'own', org: 'ancestor' },
      must: [{ coll: 'facts', kind: 'fact', filters: { node: 'task:1', status: 'confirmed' } }],
      sources: [{ coll: 'facts', kind: 'fact', text: true, vector: true, filters: { status: 'confirmed' } }, { coll: 'chunks', kind: 'chunk', external: [11, 10, 99] }],
      classWeights: { ancestor: 0.5 },
    };
    const a = await remote.pack(q);
    const b = await local.pack(q);
    // the same items, order and hash (record versions differ between the two stores: compare without them)
    const strip = (p) => ({ ...p, hash: undefined, items: p.items.map(({ version, ...i }) => i) });
    assert.deepEqual(strip(a), strip(b));
    assert.equal(a.items[0].id, 1);
    assert.equal(a.items[0].why, 'must');
    assert.equal(a.dups.length, 1);
    assert.ok(!a.items.some((i) => i.coll === 'facts' && i.id === 5));
    assert.deepEqual(a.items.filter((i) => i.coll === 'chunks').map((i) => i.id), [11, 10]);
    assert.match(a.hash, /^[0-9a-f]{64}$/);
    assert.ok(a.tokens <= 2000 && !a.over);
  } finally {
    await remote.close(); await local.close();
    await cl.stop();
    rmSync(dir, { recursive: true, force: true });
  }
});
