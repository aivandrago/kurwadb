'use strict';
// Loads the native addon: KURWA_ADDON (a path), or kurwa.<platform>-<arch>.node next to this file.
const { join } = require('node:path');
const file = process.env.KURWA_ADDON || join(__dirname, `kurwa.${process.platform}-${process.arch}.node`);
const native = require(file);

/** Fields as an object ({ node: 'service:api', at: 1700000000000, tags: ['a', 'b'] }) become name/value pairs. */
function fields(o) {
  if (!o) return undefined;
  const out = [];
  for (const [name, v] of Object.entries(o)) {
    if (v === undefined || v === null) continue;
    for (const x of Array.isArray(v) ? v : [v]) {
      if (typeof x !== 'string' && !Number.isSafeInteger(x)) throw new TypeError(`field ${name}: a string or a whole number`);
      out.push({ name, value: x });
    }
  }
  return out;
}

// Terms as another engine's tokenizer made them (e.g. SQLite FTS5's): taken as given, and scored as FTS5 scores them.
const TERMS = '\u0001';
const termsText = (t) => TERMS + t.filter((x) => x && !x.includes(' ')).join(' ');

function record(r) {
  const text = r.terms ? [{ weight: 1, text: termsText(r.terms) }] : typeof r.text === 'string' ? [{ weight: 1, text: r.text }] : r.text;
  return { id: r.id, body: typeof r.body === 'string' ? r.body : JSON.stringify(r.body), fields: fields(r.fields), text, vector: r.vector ? Array.from(r.vector) : undefined, embed: r.embed, indexOnly: r.indexOnly, expiresAt: r.expiresAt, ttlMs: r.ttlMs };
}

function filters(f) {
  if (!f) return undefined;
  return Object.entries(f).filter(([, v]) => v !== undefined).map(([field, v]) =>
    Array.isArray(v) ? { field, any: v } : typeof v === 'object' ? { field, gte: v.gte, lt: v.lt } : { field, any: [v] });
}

/** A transaction operation: { put: coll, record } | { delete: coll, id } | { counter: item } | { chain: stream, row }. */
function txnOp(o) {
  if (o.put !== undefined) return { op: 'put', coll: o.put, record: record(o.idFrom !== undefined ? { id: 0, ...o.record } : o.record), seq: o.idFrom };
  if (o.seq !== undefined) return { op: 'seq', seq: o.seq, n: o.n };
  if (o.delete !== undefined) return { op: 'delete', coll: o.delete, id: o.id };
  if (o.counter !== undefined) return { op: 'counter', counter: o.counter };
  if (o.schema !== undefined) return { op: 'schema', coll: o.schema, schema: schemaIn(o.def) };
  if (o.chain !== undefined) return { op: 'chain', stream: o.chain, row: { ...o.row, task: o.row?.task ?? undefined } };
  throw new TypeError('a transaction operation: put, delete, counter, chain, schema or seq');
}

/** { version, unique: [{ name, fields, unless: { field: value } }] } → the native shape. */
function schemaIn(def) {
  if (!def) return undefined;
  return {
    version: def.version,
    ttlMs: def.ttlMs,
    indexes: def.indexes,
    sealed: def.sealed,
    keepLast: def.keepLast,
    unique: def.unique?.map((u) => {
      const un = u.unless && Object.entries(u.unless);
      if (un && un.length !== 1) throw new TypeError(`unique key ${u.name}: unless names one field`);
      return { name: u.name, fields: u.fields, unless: un ? { name: un[0][0], value: un[0][1] } : undefined };
    }),
  };
}

function schemaOut(s) {
  if (!s) return undefined;
  return { version: s.version, unique: s.unique.map((u) => ({ name: u.name, fields: u.fields, ...(u.unless ? { unless: { [u.unless.name]: u.unless.value } } : {}) })), ...(s.ttlMs ? { ttlMs: s.ttlMs } : {}), indexes: s.indexes, ...(s.sealed ? { sealed: true } : {}), ...(s.keepLast ? { keepLast: s.keepLast } : {}) };
}

function recordOut(r) {
  if (!r) return undefined;
  if (r.expiresAt === null || r.expiresAt === undefined) delete r.expiresAt;
  return r;
}

class Store {
  /** @param {string} dir @param {{durability?: 'group'|'always'|'never', groupMs?: number, compactBytes?: number}} [options] */
  static open(dir, options) { return new Store(native.Store.open(dir, options)); }
  constructor(n) { this.n = n; }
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
  getBodies(coll, ids) { return this.n.getBodies(coll, ids); }
  delete(coll, id) { return this.n.delete(coll, id); }
  dropCollection(coll) { this.n.dropCollection(coll); }
  count(coll) { return this.n.count(coll); }
  ids(coll) { return this.n.ids(coll); }
  list(coll, q) { return this.n.list(coll, q); }
  search(coll, q) {
    const { terms, ...rest } = q;
    return this.n.search(coll, { ...rest, ...(terms ? { text: termsText(terms) } : {}), vector: q.vector ? Array.from(q.vector) : undefined, filters: filters(q.filters) });
  }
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
  chainRead(stream, fromSeq = 1, limit = 1000) { return this.n.chainRead(stream, fromSeq, limit); }
  chainLast(stream) { return this.n.chainLast(stream); }
  chainSeqAt(stream, at) { return this.n.chainSeqAt(stream, at); }
  chainVerify(stream) { return this.n.chainVerify(stream); }
  sync() { this.n.sync(); }
  compact() { this.n.compact(); }
  stats() { return this.n.stats(); }
  close() { this.n.close(); }
}

/** The body of a record in a sealed collection: bytes the caller encrypted, with the id of the key. */
const seal = (e) => native.seal(e);
/** { keyId, nonce, ciphertext } of a sealed body; throws when it is not one. */
const openSealed = (body) => native.openSealed(body);

module.exports = { Store, seal, openSealed };
