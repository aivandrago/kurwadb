export type FieldValue = string | number;
export interface OpenOptions { durability?: 'group' | 'always' | 'never'; groupMs?: number; compactBytes?: number }
export interface RecordIn {
  id: number;
  body: string | unknown;
  fields?: Record<string, FieldValue | FieldValue[] | undefined | null>;
  /** Text for full-text search: one string, or weighted parts. */
  text?: string | { weight: number; text: string }[];
  /** Instead of `text`: terms as another engine's tokenizer made them (SQLite FTS5's), indexed as given. */
  terms?: string[];
  vector?: Float32Array | number[];
  /** Make the vector from `text` with the loaded embedding model. */
  embed?: boolean;
  /** Index the text without keeping it in memory (`get` then returns no text). */
  indexOnly?: boolean;
  /** ms since the epoch after which the record is gone (invisible to reads, removed at the next compaction)… */
  expiresAt?: number;
  /** …or this many ms from now. Without either, the schema's ttlMs applies, if it has one. */
  ttlMs?: number;
}
export interface RecordOut {
  id: number; body: string; fields: { name: string; value: FieldValue }[]; text: string[];
  /** The write sequence of the write that last put it: compare-and-set with `{ coll, id, version }` in `txn`. */
  version: number;
  /** ms since the epoch; absent: never expires. */
  expiresAt?: number;
}
export interface SchemaDef {
  version?: number;
  /** At most one live record per key; a record without a key field is not in it; `unless: { field: value }` leaves records with that value out. */
  unique?: { name: string; fields: string[]; unless?: Record<string, FieldValue> }[];
  /** Retention: records put without their own expiry expire this many ms after the put. */
  ttlMs?: number;
  /** Ordered indexes on several fields, e.g. { name: 'open', fields: ['ws', 'status', 'updated'] }. */
  indexes?: { name: string; fields: string[] }[];
  /** Every body must be a sealed value (`seal`), with no text and no vector: anything else is refused. */
  sealed?: boolean;
  /** A ring: keep the newest `keep` records (by id) of each group of `by`, trimmed in the same write. */
  keepLast?: { by: string[]; keep: number };
}
export interface Sealed { keyId: string; nonce: Buffer; ciphertext: Buffer }
/** The envelope text of bytes the caller encrypted (the store never sees a key). */
export declare function seal(e: Sealed): string;
export declare function openSealed(body: string): Sealed;
/** Equality on the index's first fields (`prefix`), a range on the next one (both inclusive). */
export interface ListIndexQuery { index: string; prefix?: FieldValue[]; gte?: FieldValue; lte?: FieldValue; limit?: number; desc?: boolean }
export type TxnOp =
  | { schema: string; def?: SchemaDef }
  | { put: string; record: RecordIn }
  /** The record's id is the next value of this sequence (its `id` is ignored). */
  | { put: string; idFrom: string; record: Omit<RecordIn, 'id'> & { id?: number } }
  | { seq: string; n?: number }
  | { delete: string; id: number }
  | { counter: CounterItem }
  | { chain: string; row: ChainInput };
/** Checked against the state before the transaction; the first that does not hold refuses it. */
export type TxnCond =
  | { coll: string; id: number; version: number }
  | { coll: string; id: number; exists: true }
  | { coll: string; id: number; absent: true }
  | { coll: string; id: number; field: string; eq: FieldValue }
  | { counter: string; gte?: number; lte?: number }
  | { notMigrated: string };
export interface TxnResult {
  ok: boolean;
  /** cond: conditions[index] did not hold; limit: ops[index] went over its counter limit. */
  /** unique: ops[index] would give a unique key to a second record. */
  failed?: { index: number; kind: 'cond' | 'limit' | 'unique'; message: string };
  /** The write sequence of this transaction (the version of every record it put). */
  lsn: number;
  /** Per operation, in order: { id } for a put, { deleted } for a delete, { value } for a counter, { row } for a chain row. */
  results: { id?: number; first?: number; deleted?: boolean; value?: number; row?: ChainRow }[];
}
export interface Query {
  text?: string;
  /** Instead of `text`: terms as given, scored like SQLite FTS5 scores an OR of them (repeats count, FTS5's IDF). */
  terms?: string[];
  vector?: Float32Array | number[];
  embed?: boolean;
  /** field → one value, any of several, or a range [gte, lt). Every filter must hold. */
  filters?: Record<string, FieldValue | FieldValue[] | { gte?: FieldValue; lt?: FieldValue } | undefined>;
  k: number;
  minCos?: number;
}
export interface Hit { id: number; score: number; bm25?: number; cos?: number }
export interface ListQuery { field: string; eq?: FieldValue; gte?: FieldValue; lte?: FieldValue; limit?: number; desc?: boolean }
export interface CounterItem { name: string; delta: number; limit?: number; expiresAt?: number }
export interface CounterResult { ok: boolean; values: number[]; refused?: number }
export interface ChainInput { at: number; task?: string | null; actor: string; kind: string; data: string }
export interface ChainRow { seq: number; at: number; task?: string; actor: string; kind: string; data: string; prev: string; hash: string }
export interface Verify { ok: boolean; rows: number; brokenAt?: number; reason?: string }
export interface Stats { collections: number; docs: number; vectors: number; cacheEntries: number; counters: number; chains: number; chainRows: number; walBytes: number; chainBytes: number; generation: number; recoveredCut: number; lsn: number; v3: boolean }

export declare class Store {
  static open(dir: string, options?: OpenOptions): Store;
  /** Throws KURWA_CONFLICT when a record would take a unique key another live record holds (nothing is written). */
  put(coll: string, records: RecordIn | RecordIn[]): void;
  get(coll: string, id: number): RecordOut | undefined;
  getBodies(coll: string, ids: number[]): string[];
  /** Puts, deletes, counter adds and chain rows as one durable write: all of it or none (also across a crash). */
  txn(ops: TxnOp[], conds?: TxnCond[]): TxnResult;
  version(coll: string, id: number): number | undefined;
  listIndex(coll: string, q: ListIndexQuery): number[];
  /** Run a migration exactly once (its writes and its mark in one transaction). Returns whether it ran now. */
  migrate(name: string, version: number, fn: (s: Store) => TxnOp[] | { ops: TxnOp[]; conds?: TxnCond[] }): boolean;
  migration(name: string): { name: string; version: number; at: number } | undefined;
  migrations(): { name: string; version: number; at: number }[];
  /** n new values of a sequence (durable; from 1; never issued twice): the first of them. */
  seqNext(name: string, n?: number): number;
  /** The last value a sequence issued (0: none). */
  seqLast(name: string): number;
  /** Set (or with no def remove) a schema; throws KURWA_CONFLICT when the records there break a unique key. */
  schemaSet(coll: string, def?: SchemaDef): void;
  schema(coll: string): SchemaDef | undefined;
  /** The live record holding a unique key (one value per field of the key). */
  getUnique(coll: string, name: string, key: FieldValue | FieldValue[]): RecordOut | undefined;
  delete(coll: string, id: number): boolean;
  dropCollection(coll: string): void;
  count(coll: string): number;
  ids(coll: string): number[];
  list(coll: string, q: ListQuery): number[];
  search(coll: string, q: Query): Hit[];
  loadEmbedder(dir: string): number;
  embed(text: string): Float32Array;
  /** Give memory back after a bulk load: the model's resident pages, and free heap. */
  trim(): void;
  cacheGet(key: string): string | undefined;
  cacheSet(key: string, value: string, ttlMs?: number): void;
  cacheDel(key: string): boolean;
  cacheScan(prefix: string, limit?: number): { key: string; value: string }[];
  /** All items change durably, or none does (one over its limit refuses the add). I/O errors throw. */
  counterAdd(items: CounterItem | CounterItem[]): CounterResult;
  counterGet(name: string): number;
  chainAppend(stream: string, row: ChainInput): ChainRow;
  chainImport(stream: string, row: ChainRow | (Omit<ChainRow, 'task'> & { task: string | null })): ChainRow;
  /** Many rows with one fsync (migrating an existing chain). Returns how many were added. */
  chainImportMany(stream: string, rows: (ChainRow | (Omit<ChainRow, 'task'> & { task: string | null }))[]): number;
  chainRead(stream: string, fromSeq?: number, limit?: number): ChainRow[];
  chainLast(stream: string): { seq: number; hash: string };
  chainSeqAt(stream: string, at: number): number;
  chainVerify(stream: string): Verify;
  sync(): void;
  compact(): void;
  stats(): Stats;
  close(): void;
}
