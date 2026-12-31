'use strict';
// The client of a KurwaDB cluster (kurwa-server, ADR 0016): the methods of the embedded `Store`, each returning a
// promise. `open()` gives the same asynchronous interface over an embedded directory or a cluster, so a program can
// move from one to the other by configuration:
//
//   const db = await open(process.env.KURWA_CLUSTER ? { cluster: process.env.KURWA_CLUSTER.split(',') } : { dir });
//
// Wire: frames [u32 length][u32 crc32][u8 kind][u64 request id][JSON], many requests in flight on one connection.
// Every write carries this client's id and a sequence number; a write retried after an unknown outcome (a lost
// answer, a leader change) is applied once.
//
// Mutual TLS: `tls: { ca, cert, key, servername? }` (PEM text or Buffers, or file paths — read again for every new
// connection, so renewed files are picked up) or `tls: { dir }` (a mounted TLS Secret: ca.crt, tls.crt, tls.key).
// A client token (`token`): sent with `auth` first on every connection; a missing or wrong one fails with
// KURWA_DENIED (not retried).

const net = require('node:net');
const tls = require('node:tls');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const { termsText, record, filters, packIn, txnOp, schemaIn, parts, schemaOut, recordOut } = require('./shape.js');

const REQ = 6, RESP = 7;
const RETRY = new Set(['KURWA_CONN', 'KURWA_UNAVAILABLE', 'KURWA_NOT_LEADER', 'KURWA_UNKNOWN', 'KURWA_STOPPED']);

const CRC = (() => {
  const t = new Int32Array(256);
  for (let n = 0; n < 256; n++) { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; t[n] = c; }
  return t;
})();
function crc32(buf) {
  let c = -1;
  for (let i = 0; i < buf.length; i++) c = CRC[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ -1) >>> 0;
}

function frame(id, body) {
  const b = Buffer.from(body, 'utf8');
  const f = Buffer.allocUnsafe(17 + b.length);
  f.writeUInt32LE(9 + b.length, 0);
  f[8] = REQ;
  f.writeBigUInt64LE(BigInt(id), 9);
  b.copy(f, 17);
  f.writeUInt32LE(crc32(f.subarray(8)), 4);
  return f;
}

function kurwaError(code, msg) {
  const e = new Error(`${code}: ${msg}`);
  e.code = code;
  return e;
}

/** What this client supports beyond the embedded store's calls (for callers that gate options on it). */
const clusterFeatures = Object.freeze(['tls', 'token', 'setScan', 'setDrop', 'chainCheckpoint', 'changes', 'lastBackup', 'pack']);

/** PEM text, a Buffer, or a file path (read now). */
function pem(v, what) {
  if (v == null) throw new TypeError(`cluster tls: ${what} is missing`);
  if (Buffer.isBuffer(v)) return v;
  const s = String(v);
  return s.includes('-----BEGIN') ? s : fs.readFileSync(s);
}

/** The TLS options of one new connection. */
function tlsOptions(o, host) {
  const d = o.dir;
  const opt = {
    ca: pem(o.ca ?? (d && path.join(d, 'ca.crt')), 'ca'),
    cert: pem(o.cert ?? (d && path.join(d, 'tls.crt')), 'cert'),
    key: pem(o.key ?? (d && path.join(d, 'tls.key')), 'key'),
    minVersion: 'TLSv1.3',
  };
  const name = o.servername ?? host;
  if (name && !net.isIP(name)) opt.servername = name;
  return opt;
}

/** One connection to one replica, requests multiplexed by id. */
class Conn {
  constructor(addr, onClose, o = {}) {
    const i = addr.lastIndexOf(':');
    const host = addr.slice(0, i).replace(/^\[|\]$/g, '');
    const port = Number(addr.slice(i + 1));
    this.pending = new Map();
    this.buf = Buffer.alloc(0);
    this.next = 1;
    let up;
    try {
      this.sock = o.tls ? tls.connect({ host, port, ...tlsOptions(o.tls, host) }) : net.connect({ host, port, noDelay: true });
      up = new Promise((res, rej) => { this.sock.once(o.tls ? 'secureConnect' : 'connect', res); this.sock.once('error', rej); });
    } catch (e) {
      // a certificate file that cannot be read: no connection
      this.sock = new net.Socket();
      up = Promise.reject(e);
    }
    if (o.tls) this.sock.setNoDelay?.(true);
    this.sock.unref?.();
    this.ready = o.token ? up.then(() => this.auth(o.token, o.timeoutMs ?? 10_000)) : up;
    this.ready.catch(() => {});
    this.sock.on('data', (d) => this.data(d));
    const fail = (err) => {
      if (this.dead) return;
      this.dead = true;
      for (const p of this.pending.values()) p.reject(kurwaError(p.sent ? 'KURWA_UNKNOWN' : 'KURWA_CONN', err?.message ?? 'connection closed'));
      this.pending.clear();
      onClose(this);
    };
    this.sock.on('error', fail);
    this.sock.on('close', () => fail());
  }
  data(d) {
    this.buf = this.buf.length ? Buffer.concat([this.buf, d]) : d;
    while (this.buf.length >= 8) {
      const len = this.buf.readUInt32LE(0);
      if (this.buf.length < 8 + len) break;
      const p = this.buf.subarray(8, 8 + len);
      if (crc32(p) !== this.buf.readUInt32LE(4)) { this.sock.destroy(new Error('frame checksum does not match')); return; }
      const id = Number(p.readBigUInt64LE(1));
      const body = p.subarray(9).toString('utf8');
      this.buf = this.buf.subarray(8 + len);
      const w = this.pending.get(id);
      if (!w) continue;
      this.pending.delete(id);
      if (w.timer) clearTimeout(w.timer);
      w.resolve(body);
    }
  }
  /** The first call of a connection to a cluster with client tokens. */
  async auth(token, timeoutMs) {
    const text = await this.send(JSON.stringify({ m: 'auth', a: [{ token }] }), timeoutMs);
    const v = JSON.parse(text);
    if (v.err) { const e = kurwaError(v.err.code, v.err.msg); e.denied = true; throw e; }
  }
  async request(body, timeoutMs) {
    try { await this.ready; } catch (e) { this.close(); throw e.denied ? e : kurwaError('KURWA_CONN', e.message); }
    return this.send(body, timeoutMs);
  }
  send(body, timeoutMs) {
    if (this.dead) throw kurwaError('KURWA_CONN', 'connection closed');
    const id = this.next++;
    return new Promise((resolve, reject) => {
      const w = { resolve, reject, sent: true };
      w.timer = setTimeout(() => { this.pending.delete(id); reject(kurwaError('KURWA_UNKNOWN', `no answer in ${timeoutMs} ms`)); }, timeoutMs);
      w.timer.unref?.();
      this.pending.set(id, w);
      this.sock.write(frame(id, body));
    });
  }
  close() { this.dead = true; this.sock.destroy(); }
}

class ClusterStore {
  /**
   * @param {string[]} addrs client addresses of the replicas (host:7700), or one Service address
   * @param {{ read?: 'linearizable'|'lease'|`stale:${number}`, timeoutMs?: number, retryMs?: number,
   *   tls?: { ca?: string|Buffer, cert?: string|Buffer, key?: string|Buffer, servername?: string, dir?: string },
   *   token?: string }} [o]
   */
  constructor(addrs, o = {}) {
    if (!Array.isArray(addrs) || !addrs.length) throw new TypeError('cluster: a list of host:port');
    this.addrs = addrs;
    this.read = o.read;
    this.timeoutMs = o.timeoutMs ?? 10_000;
    this.retryMs = o.retryMs ?? 15_000;
    this.client = Number(crypto.randomBytes(6).readUIntLE(0, 6));
    this.seq = 0;
    this.cur = 0;
    this.conn = null;
    if (o.tls != null && typeof o.tls !== 'object') throw new TypeError('cluster: tls is { ca, cert, key, servername } or { dir }');
    this.connOpts = { tls: o.tls ?? undefined, token: o.token || undefined, timeoutMs: this.timeoutMs };
  }
  connection() {
    if (this.closed) throw kurwaError('KURWA_CLOSED', 'the client is closed');
    if (!this.conn) this.conn = new Conn(this.addrs[this.cur % this.addrs.length], (c) => { if (this.conn === c) this.conn = null; }, this.connOpts);
    return this.conn;
  }
  /** Call a server method; `c`: a read mode for this call ('linearizable', 'lease', 'stale:500'). */
  async call(m, a = [], c = this.read, timeoutMs = this.timeoutMs) {
    const req = { m, a, r: [this.client, ++this.seq] };
    if (c) { const [mode, ms] = String(c).split(':'); req.c = mode; if (ms) req.ms = Number(ms); }
    const body = JSON.stringify(req);
    const end = Date.now() + this.retryMs;
    for (;;) {
      let text;
      try {
        text = await this.connection().request(body, timeoutMs);
      } catch (e) {
        if (RETRY.has(e.code) && Date.now() < end) { this.rotate(e.code); await sleep(100); continue; }
        throw e;
      }
      const v = JSON.parse(text);
      if (!v.err) return v.ok;
      if (RETRY.has(v.err.code) && Date.now() < end) { this.rotate(v.err.code); await sleep(100); continue; }
      throw kurwaError(v.err.code, v.err.msg);
    }
  }
  rotate(code) {
    if (code === 'KURWA_UNKNOWN' && this.conn && !this.conn.dead) return;
    if (this.conn) { this.conn.close(); this.conn = null; }
    this.cur++;
  }

  async put(coll, records) { await this.call('put', [coll, (Array.isArray(records) ? records : [records]).map(record)]); }
  async get(coll, id, c) { return recordOut(await this.call('get', [coll, id], c)); }
  async schemaSet(coll, def) { await this.call('schemaSet', [coll, schemaIn(def) ?? null]); }
  async schema(coll) { return schemaOut(await this.call('schema', [coll])) ?? undefined; }
  async getUnique(coll, name, key, c) { return recordOut(await this.call('getUnique', [coll, name, Array.isArray(key) ? key : [key]], c)); }
  async txn(ops, conds) {
    const r = await this.call('txn', [ops.map(txnOp), conds ?? []]);
    if (!r.failed) delete r.failed;
    return r;
  }
  async listIndex(coll, q, c) { return this.call('listIndex', [coll, q], c); }
  async migrate(name, version, fn) {
    if (await this.call('migration', [name])) return false;
    const r = await fn(this);
    const { ops = [], conds = [] } = Array.isArray(r) ? { ops: r } : r ?? {};
    const res = await this.call('txn', [[...ops.map(txnOp), { op: 'migrated', migration: name, n: version }], [...conds, { notMigrated: name }]]);
    if (res.ok) return true;
    if (res.failed.kind === 'cond' && res.failed.index === conds.length) return false;
    throw kurwaError('KURWA_INVALID', `migration ${name} refused: ${res.failed.message}`);
  }
  async migration(name) { return (await this.call('migration', [name])) ?? undefined; }
  async migrations() { return this.call('migrations'); }
  async seqNext(name, n = 1) { return this.call('seqNext', [name, n]); }
  async seqLast(name) { return this.call('seqLast', [name]); }
  async version(coll, id, c) { return (await this.call('version', [coll, id], c)) ?? undefined; }
  async getBodies(coll, ids, c) { return this.call('getBodies', [coll, ids], c); }
  async getJson(coll, ids, c) { return this.call('getJson', [coll, ids], c); }
  async listIndexJson(coll, q, c) { return this.call('listIndexJson', [coll, q], c); }
  async delete(coll, id) { return this.call('delete', [coll, id]); }
  async dropCollection(coll) { await this.call('dropCollection', [coll]); }
  async count(coll, c) { return this.call('count', [coll], c); }
  async ids(coll, c) { return this.call('ids', [coll], c); }
  async list(coll, q, c) { return this.call('list', [coll, q], c); }
  async search(coll, q, c) {
    const { terms, ...rest } = q;
    return this.call('search', [coll, { ...rest, ...(terms ? { text: termsText(terms) } : {}), vector: q.vector ? Array.from(q.vector) : undefined, filters: filters(q.filters) }], c);
  }
  async alike(coll, q, c) { return this.call('alike', [coll, { text: q.terms ? termsText(q.terms) : q.text, filters: filters(q.filters), k: q.k ?? 3, min: q.min ?? 0 }], c); }
  /** The context pack (ADR 0006), answered by a replica from its state (consistency `c` as for reads). */
  async pack(q, c) { return this.call('pack', [packIn(q)], c); }
  async cacheGet(key, c) { return (await this.call('cacheGet', [key], c)) ?? undefined; }
  async cacheSet(key, value, ttlMs = 0) { await this.call('cacheSet', [key, value, ttlMs]); }
  async cacheDel(key) { return this.call('cacheDel', [key]); }
  async cacheScan(prefix, limit, c) { return this.call('cacheScan', [prefix, limit ?? null], c); }
  async counterAdd(items) { return this.call('counterAdd', [Array.isArray(items) ? items : [items]]); }
  async counterGet(name, c) { return this.call('counterGet', [name], c); }
  /** `row.at` 0 or absent: the cluster's command time (the leader's clock, never earlier than the last row). */
  async chainAppend(stream, row) { return this.call('chainAppend', [stream, { ...row, task: row.task ?? undefined }]); }
  async chainRead(stream, fromSeq = 1, limit = 1000, c) { return (await this.call('chainRead', [stream, fromSeq, limit], c)).map(Object.freeze); }
  async chainReadObjects(stream, fromSeq = 1, limit = 1000, c) { return this.call('chainRead', [stream, fromSeq, limit], c); }
  async chainLast(stream, c) { return this.call('chainLast', [stream], c); }
  async chainSeqAt(stream, at, c) { return this.call('chainSeqAt', [stream, at], c); }
  async chainFirst(stream, c) { return this.call('chainFirst', [stream], c); }
  /** Checkpoint signatures are checked with the replicas' checkpoint keys (`--checkpoint-keys`); `keys` is not sent. */
  async chainVerify(stream, _keys, c) { return this.call('chainVerify', [stream], c); }
  /**
   * Close rows `..= upto` with a checkpoint (`made` is the cluster's command time). `keyId`: a key of the replicas'
   * checkpoint key file signs it; a `key` is refused (keys never travel). Needs command version 2.
   */
  async chainCheckpoint(stream, upto, o = {}) {
    if (o.key != null) throw kurwaError('KURWA_INVALID', 'chainCheckpoint: the key stays on the replicas (--checkpoint-keys); pass keyId only');
    return this.call('chainCheckpoint', [stream, upto, { keyId: o.keyId ?? undefined, archive: !!o.archive }]);
  }
  async chainCheckpoints(stream, c) { return this.call('chainCheckpoints', [stream], c); }
  /**
   * `setMark(set, key, { exp?, ttlMs? })`: marks at the cluster's command time; `exp` (an absolute time) is turned
   * into a time to live from now. `at`/`now` of the embedded call are the command time here.
   */
  async setMark(set, key, o = {}) { return this.call('setMark', [set, key, { ttlMs: o.ttlMs, exp: o.exp }]); }
  async setPut(set, items) { await this.call('setPut', [set, (Array.isArray(items) ? items : [items]).map((i) => ({ key: i.key, at: i.at ?? 0, exp: i.exp ?? 0, val: i.val ?? undefined }))]); }
  async setGet(set, key, c) { return (await this.call('setGet', [set, key], c)) ?? undefined; }
  async setFirst(set, keys, now, c) { return (await this.call('setFirst', [set, keys, now ?? null], c)) ?? undefined; }
  async setDel(set, keys) { return this.call('setDel', [set, Array.isArray(keys) ? keys : [keys]]); }
  async setCount(set, c) { return this.call('setCount', [set], c); }
  /** Every entry with its key hash, in hash order (as the embedded `setScan`). */
  async setScan(set, c) { return this.call('setScan', [set], c); }
  /** Remove a key set (command version 2). */
  async setDrop(set) { await this.call('setDrop', [set]); }
  async stats(c) { return this.call('stats', [], c); }

  // ---------------------------------------------------------------- cluster only
  /** Take a lease for `ttlMs`: { ok, fence, owner, exp }; `fence` grows with every grant (the log index). */
  async leaseAcquire(key, owner, ttlMs) { return this.call('leaseAcquire', [key, owner, ttlMs]); }
  async leaseRenew(key, owner, fence, ttlMs) { return this.call('leaseRenew', [key, owner, fence, ttlMs]); }
  async leaseRelease(key, owner, fence) { return this.call('leaseRelease', [key, owner, fence]); }
  async lease(key) { return (await this.call('lease', [key])) ?? undefined; }
  /** Run a write only while `lease` ({ key, owner, fence }) is held; otherwise it fails with KURWA_FENCED. */
  async fenced(lease, method, ...args) {
    const inner = { put: (c, r) => [c, (Array.isArray(r) ? r : [r]).map(record)], txn: (o, k) => [o.map(txnOp), k ?? []] }[method];
    return this.call('fenced', [lease, method, inner ? inner(...args) : args]);
  }
  /** A side effect done at most once: true the first time `key` is marked in `set`. */
  async effectOnce(set, key, ttlMs = 0) { return this.call('setMark', [set, key, { ttlMs }]); }
  /**
   * The change feed (positions are the cluster's log indexes): the events after `since` —
   * `{ events: [{ pos, at, kind, name, id? }], next, head }`, or `{ events: [], next: since, truncated: oldest }`
   * when the cluster no longer holds `since` (read the state again, then resume from `oldest`). `filter`:
   * `{ colls?, prefixes?, kinds?, limit? }`; `waitMs` (≤ 30 000): wait that long for the first event.
   */
  async changes(since = 0, filter = {}, waitMs = 0) {
    return this.call('changes', [since, { ...filter, waitMs }], undefined, waitMs + this.timeoutMs);
  }
  /**
   * Follow the feed: `onEvents(events, next)` for every batch, awaited before the next pull (backpressure); from
   * `o.since` (default: now). Errors other than a lost connection end it (`w.done` rejects): KURWA_TRUNCATED
   * (`e.oldest`), KURWA_DENIED. `w.position` is the position to save; `w.close()` stops after the current pull.
   */
  watch(filter, onEvents, o = {}) {
    let pos = o.since ?? null;
    let stop = false;
    const w = { close() { stop = true; }, get position() { return pos; } };
    w.done = (async () => {
      if (pos == null) pos = (await this.changes(0, { limit: 1 })).head;
      while (!stop && !this.closed) {
        const r = await this.changes(pos, filter ?? {}, o.waitMs ?? 20_000);
        if (r.truncated != null) {
          const e = kurwaError('KURWA_TRUNCATED', `position ${pos} is no longer in the cluster's log; the oldest is ${r.truncated}`);
          e.oldest = r.truncated;
          throw e;
        }
        if (r.events.length && !stop) await onEvents(r.events, r.next);
        pos = r.next;
      }
    })();
    w.done.catch(() => {});
    return w;
  }
  async clusterStatus() { return this.call('clusterStatus', [], 'stale:3600000'); }

  // maintenance runs on the replicas (snapshots, compaction): nothing to do from a client
  async sync() {}
  async compact() {}
  async trim() {}
  async close() { this.closed = true; if (this.conn) this.conn.close(); this.conn = null; }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** The embedded store behind the same asynchronous interface. */
class LocalStore {
  constructor(store) {
    this.store = store;
    return new Proxy(this, {
      get(t, k) {
        if (k in t) return t[k];
        const f = t.store[k];
        if (typeof f !== 'function') return f;
        return async (...a) => f.apply(t.store, a);
      },
    });
  }
  async migrate(name, version, fn) {
    if (this.store.migration(name)) return false;
    const r = await fn(this);
    return this.store.migrate(name, version, () => r);
  }
  async effectOnce(set, key, ttlMs = 0) { const now = Date.now(); return this.store.setMark(set, key, { at: now, exp: ttlMs > 0 ? now + ttlMs : 0 }); }
  async close() { this.store.close(); }
}

/**
 * `open({ dir, ...options })`: the embedded store; `open({ cluster: ['host:7700', ...], read })`: a cluster.
 * Both give the methods of `Store` returning promises.
 */
async function open(target) {
  if (typeof target === 'string') target = { dir: target };
  const { cluster, dir, ...o } = target ?? {};
  if (cluster) {
    const s = new ClusterStore(typeof cluster === 'string' ? cluster.split(',') : cluster, o);
    await s.call('stats', [], 'stale:3600000');
    return s;
  }
  if (!dir) throw new TypeError('open: { dir } or { cluster: [host:port, ...] }');
  const { Store } = require('./index.js');
  return new LocalStore(Store.open(dir, Object.keys(o).length ? o : undefined));
}

module.exports = { open, ClusterStore, LocalStore, crc32, clusterFeatures };
