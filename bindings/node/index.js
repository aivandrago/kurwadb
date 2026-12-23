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
  return { id: r.id, body: typeof r.body === 'string' ? r.body : JSON.stringify(r.body), fields: fields(r.fields), text, vector: r.vector ? Array.from(r.vector) : undefined, embed: r.embed, indexOnly: r.indexOnly };
}

function filters(f) {
  if (!f) return undefined;
  return Object.entries(f).filter(([, v]) => v !== undefined).map(([field, v]) =>
    Array.isArray(v) ? { field, any: v } : typeof v === 'object' ? { field, gte: v.gte, lt: v.lt } : { field, any: [v] });
}

class Store {
  /** @param {string} dir @param {{durability?: 'group'|'always'|'never', groupMs?: number, compactBytes?: number}} [options] */
  static open(dir, options) { return new Store(native.Store.open(dir, options)); }
  constructor(n) { this.n = n; }
  put(coll, records) { this.n.put(coll, (Array.isArray(records) ? records : [records]).map(record)); }
  get(coll, id) { return this.n.get(coll, id) ?? undefined; }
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

module.exports = { Store };
