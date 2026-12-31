'use strict';
// Loads the native addon: KURWA_ADDON (a path), or kurwa.<platform>-<arch>.node next to this file.
const { join } = require('node:path');
const file = process.env.KURWA_ADDON || join(__dirname, `kurwa.${process.platform}-${process.arch}.node`);
const native = require(file);

const { termsText, record, filters, packIn, txnOp, schemaIn, parts, schemaOut, recordOut } = require('./shape.js');

class Store {
  /** @param {string} dir @param {{durability?: 'group'|'always'|'never', groupMs?: number, compactBytes?: number}} [options] */
  static open(dir, options) {
    const { chainCache, ...rest } = options ?? {};
    return new Store(native.Store.open(dir, options ? rest : undefined), chainCache);
  }
  /** A picture of the directory for reading, beside its writer (no lock, no file changed); every write fails. */
  static openReadOnly(dir) { return new Store(native.Store.openReadOnly(dir)); }
  static backup(dir, into) { return native.Store.backup(dir, into); }
  static isLocked(dir) { return native.Store.isLocked(dir); }
  constructor(n, chainCache = 1024) { this.n = n; this.chainCacheRows = chainCache; this.chainWin = new Map(); }
  put(coll, records) { this.n.put(coll, (Array.isArray(records) ? records : [records]).map(record)); }
  get(coll, id) { return recordOut(this.n.get(coll, id)); }
  schemaSet(coll, def) { this.n.schemaSet(coll, schemaIn(def)); }
  schema(coll) { return schemaOut(this.n.schema(coll)); }
  getUnique(coll, name, key) { return recordOut(this.n.getUnique(coll, name, Array.isArray(key) ? key : [key])); }
  txn(ops, conds) {
    const r = this.n.txn(ops.map(txnOp), conds);
    if (!r.failed) delete r.failed;
    for (const x of r.results) for (const k of Object.keys(x)) if (x[k] === null || x[k] === undefined) delete x[k];
    return r;
  }
  listIndex(coll, q) { return this.n.listIndex(coll, q); }
  /**
   * Run a migration exactly once: `fn(store)` returns the operations (or { ops, conds }); they commit as one transaction
   * with the mark that `name` ran, on the condition that it has not. Returns whether it ran now.
   */
  migrate(name, version, fn) {
    if (this.n.migration(name)) return false;
    const r = fn(this);
    const { ops = [], conds = [] } = Array.isArray(r) ? { ops: r } : r ?? {};
    const res = this.n.txn([...ops.map(txnOp), { op: 'migrated', migration: name, n: version }], [...conds, { notMigrated: name }]);
    if (res.ok) return true;
    if (res.failed.kind === 'cond' && res.failed.index === conds.length) return false;
    throw new Error(`KURWA_INVALID: migration ${name} refused: ${res.failed.message}`);
  }
  migration(name) { return this.n.migration(name) ?? undefined; }
  migrations() { return this.n.migrations(); }
  seqNext(name, n = 1) { return this.n.seqNext(name, n); }
  seqLast(name) { return this.n.seqLast(name); }
  version(coll, id) { return this.n.version(coll, id) ?? undefined; }
  /** Bodies of many records (missing ids skipped): one packed text across N-API, sliced here. */
  getBodies(coll, ids) {
    const { text, ends } = this.n.getBodiesPacked(coll, ids);
    const out = new Array(ends.length);
    for (let i = 0, a = 0; i < ends.length; a = ends[i], i++) out[i] = text.slice(a, ends[i]);
    return out;
  }
  /** Bodies (JSON) of many records, parsed (missing ids skipped): one JSON array text, one parse. */
  getJson(coll, ids) { return parts(this.n.getJson(coll, ids)); }
  /** The bodies (JSON) of the records a composite index read finds, parsed, in its order (`listIndex` + `getJson` in one call). */
  listIndexJson(coll, q) { return parts(this.n.listIndexJson(coll, q)); }
  delete(coll, id) { return this.n.delete(coll, id); }
  dropCollection(coll) { this.n.dropCollection(coll); }
  count(coll) { return this.n.count(coll); }
  ids(coll) { return this.n.ids(coll); }
  list(coll, q) { return this.n.list(coll, q); }
  search(coll, q) {
    const { terms, ...rest } = q;
    return this.n.search(coll, { ...rest, ...(terms ? { text: termsText(terms) } : {}), vector: q.vector ? Array.from(q.vector) : undefined, filters: filters(q.filters) });
  }
  /** The records whose words are closest to a text, best first (ADR 0022). */
  alike(coll, q) { return this.n.alike(coll, q.terms ? termsText(q.terms) : q.text, filters(q.filters), q.k ?? 3, q.min ?? 0); }
  /** The context pack (ADR 0006): must-haves, then the sources fused by rank, deduplicated, within `budget`. */
  pack(q) { return this.n.pack(packIn(q)); }
  loadEmbedder(dir) { return this.n.loadEmbedder(dir); }
  embed(text) { return this.n.embed(text); }
  trim() { this.n.trim(); }
  cacheGet(key) { return this.n.cacheGet(key) ?? undefined; }
  cacheSet(key, value, ttlMs = 0) { this.n.cacheSet(key, value, ttlMs); }
  cacheDel(key) { return this.n.cacheDel(key); }
  cacheScan(prefix, limit) { return this.n.cacheScan(prefix, limit); }
  counterAdd(items) { return this.n.counterAdd(Array.isArray(items) ? items : [items]); }
  counterGet(name) { return this.n.counterGet(name); }
  chainAppend(stream, row) { return this.n.chainAppend(stream, { ...row, task: row.task ?? undefined }); }
  chainImport(stream, row) { return this.n.chainImport(stream, { ...row, task: row.task ?? undefined }); }
  chainImportMany(stream, rows) { return this.n.chainImportMany(stream, rows.map((r) => ({ ...r, task: r.task ?? undefined }))); }
  /**
   * Rows from `fromSeq`, at most `limit`, oldest first. Chain rows never change once written, so the newest rows read
   * are kept here (a window of `chainCache` rows a chain, 1024 by default, 0: none) and a tail read again only asks the
   * store for the rows written since. The rows given out are frozen: they are shared between reads.
   */
  chainRead(stream, fromSeq = 1, limit = 1000) {
    const from = Math.max(1, Math.floor(fromSeq)), n = Math.max(0, Math.floor(limit));
    const keep = this.chainCacheRows;
    if (!keep || n === 0) return this.chainReadNative(stream, from, n);
    const w = this.chainWin.get(stream);
    if (w && from >= w.base && from <= w.base + w.rows.length) {
      const end = w.base + w.rows.length;
      if (from + n > end) { const more = this.chainReadNative(stream, end, from + n - end); for (const r of more) w.rows.push(r); }
      const out = w.rows.slice(from - w.base, from - w.base + n);
      if (w.rows.length > keep) { w.rows.splice(0, w.rows.length - keep); w.base = w.rows[0].seq; }
      return out;
    }
    const rows = this.chainReadNative(stream, from, n);
    // a read reaching past the window (or the first one) starts it again at its newest rows
    if (rows.length && (!w || from + rows.length > w.base + w.rows.length)) { const r = rows.slice(-keep); this.chainWin.set(stream, { base: r[0].seq, rows: r }); }
    return rows;
  }
  /** The rows packed for one crossing of N-API (one text, two typed arrays), sliced back into frozen objects. */
  chainReadNative(stream, fromSeq, limit) {
    const { text, ends, nums } = this.n.chainReadPacked(stream, fromSeq, limit);
    const n = nums.length / 3;
    const out = new Array(n);
    let a = 0;
    for (let i = 0, e = 0, m = 0; i < n; i++, e += 6, m += 3) {
      const t = ends[e], ac = ends[e + 1], k = ends[e + 2], d = ends[e + 3], p = ends[e + 4], h = ends[e + 5];
      out[i] = Object.freeze({ seq: nums[m], at: nums[m + 1], task: nums[m + 2] ? text.slice(a, t) : null, actor: text.slice(t, ac), kind: text.slice(ac, k), data: text.slice(k, d), prev: text.slice(d, p), hash: text.slice(p, h) });
      a = h;
    }
    return out;
  }
  /** The same rows made in native code, eight properties a row (kept for comparison and the tests). */
  chainReadObjects(stream, fromSeq = 1, limit = 1000) { return this.n.chainRead(stream, fromSeq, limit); }
  chainLast(stream) { return this.n.chainLast(stream); }
  chainSeqAt(stream, at) { return this.n.chainSeqAt(stream, at); }
  /**
   * Key sets: "first time?" point reads of an effect ledger. `setMark` puts `key` unless it is there and counts at `now`
   * (its `exp` is later; 0 never ends) and says whether it did; durable before it returns.
   */
  setMark(set, key, { at, exp = 0, now = at }) { return this.n.setMark(set, key, at, exp, now); }
  setPut(set, items) { this.n.setPut(set, (Array.isArray(items) ? items : [items]).map((i) => ({ key: i.key, at: i.at ?? 0, exp: i.exp ?? 0, val: i.val ?? undefined }))); }
  /** The entry of a key ({ at, exp, val? }), one that expired too (compare `exp`): undefined when it is not there. */
  setGet(set, key) { return this.n.setGet(set, key) ?? undefined; }
  /** The first of `keys` that is in the set and counts at `now`: { key, index, at, exp, val? }. */
  setFirst(set, keys, now) { const r = this.n.setFirst(set, keys, now); return r ? { key: keys[r.index], ...r } : undefined; }
  setDel(set, keys) { return this.n.setDel(set, Array.isArray(keys) ? keys : [keys]); }
  setDrop(set) { this.n.setDrop(set); }
  setCount(set) { return this.n.setCount(set); }
  /** Every entry as { hash, at, exp, val? } in hash order (`hash` = `setKeyHash(key)`); the keys themselves are not kept. */
  setScan(set) {
    const { hashes, nums, vals } = this.n.setScan(set);
    const out = new Array(vals.length);
    for (let i = 0; i < vals.length; i++) out[i] = { hash: hashes.slice(i * 32, i * 32 + 32), at: nums[2 * i], exp: nums[2 * i + 1], ...(vals[i] == null ? {} : { val: vals[i] }) };
    return out;
  }
  setMemory() { return this.n.setMemory(); }
  /** `keys`: { keyId: Buffer } to check the signatures of the chain's checkpoints too. */
  chainVerify(stream, keys) { return this.n.chainVerify(stream, keys ?? undefined); }
  /**
   * Retention: close rows `..= upto` with a checkpoint (signed when `keyId` and `key` are given) and remove them from
   * the chain file (`archive: true` first copies them to an archive file). The rest still verifies from it.
   */
  chainCheckpoint(stream, upto, o = {}) { this.chainWin.delete(stream); return this.n.chainCheckpoint(stream, upto, o); }
  chainCheckpoints(stream) { return this.n.chainCheckpoints(stream); }
  /** The first row the chain still holds (1 until a checkpoint). */
  chainFirst(stream) { return this.n.chainFirst(stream); }
  sync() { this.n.sync(); }
  compact() { this.n.compact(); }
  stats() { return this.n.stats(); }
  close() { this.n.close(); }
}

/** The body of a record in a sealed collection: bytes the caller encrypted, with the id of the key. */
const seal = (e) => native.seal(e);
/** { keyId, nonce, ciphertext } of a sealed body; throws when it is not one. */
const openSealed = (body) => native.openSealed(body);

/** The place of a key in a key set: SHA-256's first 32 hex digits (what `setScan` gives). */
const setKeyHash = (key) => require('node:crypto').createHash('sha256').update(key).digest('hex').slice(0, 32);

/** `open({ dir })` or `open({ cluster: ['host:7700', ...] })`: the same methods, as promises (see cluster.js). */
const open = (target) => require('./cluster.js').open(target);

/** The terms of a Russian and English text, for `terms` in `put` and `search`. */
const termsRuEn = (text) => native.termsRuEn(text);

module.exports = { Store, termsRuEn, seal, openSealed, setKeyHash, open, clusterFeatures: require('./cluster.js').clusterFeatures };
