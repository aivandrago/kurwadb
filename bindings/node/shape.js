'use strict';
// The shapes of the native API: records, fields, transactions and schemas as the native addon and kurwa-server take
// them (no native code here, so the cluster client loads without the addon).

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

const CLASSES = ['task', 'own', 'ancestor', 'dependency'];

/** The pack query of ADR 0006 → the native shape: filters as in `search`, `scope` as { node: class },
 *  `classWeights` / `classCaps` as { task, own, ancestor, dependency }. */
function packIn(q) {
  const w = q.classWeights ? CLASSES.map((c, i) => q.classWeights[c] ?? [1, 1, 0.8, 0.6][i]) : undefined;
  const caps = q.classCaps ? CLASSES.map((c) => q.classCaps[c] ?? 0) : undefined;
  return {
    text: q.text,
    vector: q.vector ? Array.from(q.vector) : undefined,
    budget: q.budget,
    scope: q.scope ? Object.entries(q.scope).map(([node, cls]) => ({ node, class: cls })) : undefined,
    nodeField: q.nodeField,
    must: q.must?.map((m) => ({ coll: m.coll, kind: m.kind, filters: filters(m.filters), limit: m.limit })),
    sources: q.sources?.map((s) => ({ coll: s.coll, kind: s.kind, text: s.text, vector: s.vector, external: s.external ? Array.from(s.external) : undefined, filters: filters(s.filters), k: s.k, share: s.share })),
    classWeights: w,
    classCaps: caps,
    dedupeCos: q.dedupeCos,
    dedupeBits: q.dedupeBits,
    mmrLambda: q.mmrLambda,
    tokensField: q.tokensField === null ? '' : q.tokensField,
    defaultTokens: q.defaultTokens,
  };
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
    coldBodies: def.coldBodies,
    fieldIndex: def.fieldIndex,
    unique: def.unique?.map((u) => {
      const un = u.unless && Object.entries(u.unless);
      if (un && un.length !== 1) throw new TypeError(`unique key ${u.name}: unless names one field`);
      return { name: u.name, fields: u.fields, unless: un ? { name: un[0][0], value: un[0][1] } : undefined };
    }),
  };
}

/** JSON array texts (a large page comes in parts of ~48 kB) parsed and joined. */
function parts(texts) {
  if (texts.length === 1) return JSON.parse(texts[0]);
  const out = [];
  for (const t of texts) for (const x of JSON.parse(t)) out.push(x);
  return out;
}

function schemaOut(s) {
  if (!s) return undefined;
  return { version: s.version, unique: s.unique.map((u) => ({ name: u.name, fields: u.fields, ...(u.unless ? { unless: { [u.unless.name]: u.unless.value } } : {}) })), ...(s.ttlMs ? { ttlMs: s.ttlMs } : {}), indexes: s.indexes, ...(s.sealed ? { sealed: true } : {}), ...(s.keepLast ? { keepLast: s.keepLast } : {}), ...(s.coldBodies ? { coldBodies: true } : {}), ...(s.fieldIndex === false ? { fieldIndex: false } : {}) };
}

function recordOut(r) {
  if (!r) return undefined;
  if (r.expiresAt === null || r.expiresAt === undefined) delete r.expiresAt;
  return r;
}

module.exports = { fields, termsText, record, filters, packIn, txnOp, schemaIn, parts, schemaOut, recordOut };
