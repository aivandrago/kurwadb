export type FieldValue = string | number;
export interface OpenOptions { durability?: 'group' | 'always' | 'never'; groupMs?: number; compactBytes?: number; /** Newest chain rows kept in memory a chain for repeated tail reads (rows never change once written); default 1024, 0: none. */ chainCache?: number; /** The vector index (ADR 0020): from `prefilterMin` vectors (default 5000; 0: never) binary codes pre-filter the scan and the best rows are rescored, widened while the recall@10 measured on one search in `sampleEvery` (256) against the full scan is below `minRecall` (0.95); a filtered search with at most `exactMax` candidates (4000) scans them. An HNSW graph only from `graphMin` vectors (default 0: never), `m` neighbors (16), `efConstruction` (100), `efSearch` (96); it answers only while its measured recall is at least `minRecall`. Not saved: give it at every open. */ vectorIndex?: { prefilterMin?: number; graphMin?: number; m?: number; efConstruction?: number; efSearch?: number; exactMax?: number; minRecall?: number; sampleEvery?: number } }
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
  /** Bodies on disk, not in memory: at each compaction they go to a memory-mapped segment file; bodies written since stay in memory until the next one (at most ~4 MiB, then a compaction runs). */
  coldBodies?: boolean;
  /** `false`: no per-field index. Records cost less memory (an entry per field of each record less); `list` on the collection walks its records; ordered indexes, unique keys, ids and search filters are as before. Older store modules refuse a store with such a schema. */
  fieldIndex?: boolean;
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
  /** Text and vector together: how many of each side's best are fused by rank; 0: the complete lists. Default: the complete lists below 5 000 records, max(4 k, 50) from there. */
  fusionDepth?: number;
  /** Score every vector (a full scan) even when the collection has a vector graph. */
  exact?: boolean;
  /** Candidates kept by a graph search (default `efSearch`; at least k). */
  ef?: number;
}
export interface Hit { id: number; score: number; bm25?: number; cos?: number }
/** One of `text` and `terms`. `k` 3 by default; `min`: nothing that shares less (0..1, default 0). */
export interface AlikeQuery { text?: string; terms?: string[]; filters?: Query['filters']; k?: number; min?: number }
export interface ListQuery { field: string; eq?: FieldValue; gte?: FieldValue; lte?: FieldValue; limit?: number; desc?: boolean }
export interface CounterItem { name: string; delta: number; limit?: number; expiresAt?: number }
export interface CounterResult { ok: boolean; values: number[]; refused?: number }
export interface ChainInput { at: number; task?: string | null; actor: string; kind: string; data: string }
export interface ChainRow { seq: number; at: number; task?: string; actor: string; kind: string; data: string; prev: string; hash: string }
export interface SetItem { key: string; at?: number; exp?: number; val?: string }
export interface SetEntry { at: number; exp: number; val?: string }
export interface Verify { ok: boolean; rows: number; brokenAt?: number; reason?: string; from: number; checkpoints: number; unchecked: number }
/** A checkpoint closed rows `..= seq`: `hash`/`at` of row `seq`, `id` = SHA-256 of its canonical text, `sig` = HMAC-SHA256 with key `keyId` (zeros when unsigned). */
export interface Checkpoint { seq: number; hash: string; at: number; made: number; rows: number; prev: string; keyId: string; sig: string; id: string }
export interface Stats { collections: number; docs: number; vectors: number; cacheEntries: number; counters: number; chains: number; chainRows: number; walBytes: number; chainBytes: number; generation: number; recoveredCut: number; lsn: number; v3: boolean; coldBytes: number; coldRamBytes: number; setKeys: number; /** Collections with a vector graph, the vectors in their graphs, bytes of all vectors and graphs. */ vectorGraphs: number; graphNodes: number; vectorBytes: number; /** Bytes of the finer half of the vectors, in a mapped file (on disk, not in memory). */ vectorExactBytes: number; /** Collections whose graph answers now (its recall, measured on a sample of the searches, holds); the lowest measured graph recall@10. */ graphsUsed: number; graphRecall: number; /** Collections whose graph was dropped for a measured recall below the line (built again at twice the size). */ graphsParked: number; /** Collections with the binary pre-filter on; its lowest measured recall@10 (1 before any measurement). */ prefilters: number; prefilterRecall: number }

export declare class Store {
  static open(dir: string, options?: OpenOptions): Store;
  /** A picture of the directory for reading, beside the process that writes it (no lock, no file changed): what the writer had at the open; every write throws. */
  static openReadOnly(dir: string): Store;
  /**
   * A copy of the store in `dir` in `into` (a new or empty directory), also while another process writes it: one moment
   * of the store, opened and with every chain verified before this returns. Throws (and leaves `into` empty) when the
   * store is damaged. `files`: the names in `into`.
   */
  static backup(dir: string, into: string): { generation: number; bytes: number; files: string[]; collections: number; records: number; chains: number; chainRows: number };
  /** Whether a process has the store in `dir` open for writing now (nothing is changed). */
  static isLocked(dir: string): boolean;
  /** Throws KURWA_CONFLICT when a record would take a unique key another live record holds (nothing is written). */
  put(coll: string, records: RecordIn | RecordIn[]): void;
  get(coll: string, id: number): RecordOut | undefined;
  getBodies(coll: string, ids: number[]): string[];
  /** Bodies that are JSON, parsed: one array text across N-API, one JSON.parse (missing ids skipped). */
  getJson(coll: string, ids: number[]): unknown[];
  /** `listIndex` + `getJson` in one call: the parsed bodies of the records the index read finds, in its order (the native call gives Latin-1 JSON texts of ~48 kB each, parsed and joined here). */
  listIndexJson(coll: string, q: ListIndexQuery): unknown[];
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
  /** "Is this known already?": the records whose words are closest to a text, best first. `score` is what they share,
   *  0..1 (1: the same words), rare words weigh more. Nothing is decided by it: records on one subject can be close and
   *  still say different things (ADR 0022). */
  alike(coll: string, q: AlikeQuery): { id: number; score: number }[];
  /** The context pack (ADR 0006): must-haves first, then the sources fused by rank with a weight per scope class,
   *  near-duplicates dropped (cosine, or SimHash without vectors), MMR order, greedy within `budget` tokens. */
  pack(q: PackQuery): Pack;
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
  /** The same rows made in native code, eight properties a row (kept for comparison). */
  chainReadObjects(stream: string, fromSeq?: number, limit?: number): ChainRow[];
  chainLast(stream: string): { seq: number; hash: string };
  chainSeqAt(stream: string, at: number): number;
  /** Key sets: put `key` unless it is there and counts at `now` (exp later, 0 never); true when it was put. Durable. */
  setMark(set: string, key: string, o: { at: number; exp?: number; now?: number }): boolean;
  setPut(set: string, items: SetItem | SetItem[]): void;
  /** The entry of a key, also one that expired (compare `exp`). */
  setGet(set: string, key: string): SetEntry | undefined;
  /** The first of `keys` in the set that counts at `now`. */
  setFirst(set: string, keys: string[], now: number): (SetEntry & { key: string; index: number }) | undefined;
  setDel(set: string, keys: string | string[]): number;
  setDrop(set: string): void;
  setCount(set: string): number;
  /** Every entry with its key hash (`setKeyHash`), in hash order. */
  setScan(set: string): (SetEntry & { hash: string })[];
  /** Bytes the key sets take in memory. */
  setMemory(): number;
  /** `keys`: key id → key, to check the signatures of the chain's checkpoints too. */
  chainVerify(stream: string, keys?: Record<string, Buffer>): Verify;
  /** Retention: close rows `..= upto` with a checkpoint and remove them from the chain file; the rest still verifies. */
  chainCheckpoint(stream: string, upto: number, o?: { keyId?: string; key?: Buffer; archive?: boolean }): Checkpoint;
  chainCheckpoints(stream: string): Checkpoint[];
  /** The first row the chain still holds (1 until a checkpoint). */
  chainFirst(stream: string): number;
  sync(): void;
  compact(): void;
  stats(): Stats;
  close(): void;
}
/** The terms of a Russian and English text, each word stemmed by its script, stop words of both dropped: for `terms` in
 *  `put` and `search`. The store's own analysis of `text` is English only and stays as it is. */
export declare function termsRuEn(text: string): string[];
/** The place of a key in a key set: SHA-256's first 32 hex digits (what `setScan` gives). */
export declare function setKeyHash(key: string): string;

/** A read mode of a cluster call: through the leader's read index (default), the leader's lease, or this replica's
 *  data when it heard from the leader within `ms` (stale:500). */
export type ReadMode = 'linearizable' | 'lease' | `stale:${number}`;
export interface Lease { ok: boolean; fence: number; owner: string; exp: number }
type Async<T> = { [K in keyof T]: T[K] extends (...a: infer A) => infer R ? (...a: A) => Promise<Awaited<R>> : T[K] };
/** The methods of `Store` as promises, over an embedded directory or a cluster (ADR 0016). */
export type AsyncStore = Async<Omit<Store, 'loadEmbedder' | 'embed' | 'chainImport' | 'chainImportMany' | 'setMemory' | 'chainReadNative'>> & {
  migrate(name: string, version: number, fn: (s: AsyncStore) => TxnOp[] | { ops: TxnOp[]; conds?: TxnCond[] } | Promise<TxnOp[] | { ops: TxnOp[]; conds?: TxnCond[] }>): Promise<boolean>;
  /** A side effect done at most once: true the first time `key` is marked in `set`. */
  effectOnce(set: string, key: string, ttlMs?: number): Promise<boolean>;
};
export interface ClusterStore extends AsyncStore {
  /** Any server method with an explicit read mode for this call. */
  call(method: string, args?: unknown[], read?: ReadMode): Promise<unknown>;
  leaseAcquire(key: string, owner: string, ttlMs: number): Promise<Lease>;
  leaseRenew(key: string, owner: string, fence: number, ttlMs: number): Promise<Lease>;
  leaseRelease(key: string, owner: string, fence: number): Promise<Lease>;
  lease(key: string): Promise<{ owner: string; fence: number; exp: number } | undefined>;
  /** Run a write only while the lease is held with this fence; otherwise it fails with KURWA_FENCED. */
  fenced(lease: { key: string; owner: string; fence: number }, method: string, ...args: unknown[]): Promise<unknown>;
  /** The cluster as this replica sees it; `lastBackup` once a scheduled backup ran (README, "Backups"). */
  clusterStatus(): Promise<{ lastBackup?: BackupRecord; [k: string]: unknown }>;
  /** The events after `since`; `waitMs` (≤ 30 000) waits for the first one. */
  changes(since?: number, filter?: ChangeFilter, waitMs?: number): Promise<ChangesPage>;
  /** Follow the feed from `o.since` (default: now); `onEvents` is awaited before the next pull. */
  watch(filter: ChangeFilter | undefined, onEvents: (events: ChangeEvent[], next: number) => unknown, o?: { since?: number; waitMs?: number }): Watch;
}
export type Filters = Query["filters"];
export type PackClass = 'task' | 'own' | 'ancestor' | 'dependency';
export interface PackSource { coll: string; kind?: string; text?: boolean; vector?: boolean; external?: number[]; filters?: Filters; k?: number; share?: number }
export interface PackQuery {
  text?: string; vector?: number[] | Float32Array; budget?: number;
  /** node value → class; none: every record, class own */
  scope?: Record<string, PackClass>; nodeField?: string;
  must?: { coll: string; kind?: string; filters?: Filters; limit?: number }[];
  sources?: PackSource[];
  classWeights?: Partial<Record<PackClass, number>>; classCaps?: Partial<Record<PackClass, number>>;
  dedupeCos?: number; dedupeBits?: number; mmrLambda?: number;
  /** an integer field with the item's tokens (default "tokens"; null: none), else text characters / 4 */
  tokensField?: string | null; defaultTokens?: number;
}
export interface PackItem { coll: string; id: number; kind: string; node: string; class: PackClass; why: 'must' | 'text' | 'vector' | 'external' | 'fused'; score: number; tokens: number; version: number }
export interface Pack { items: PackItem[]; tokens: number; budget: number; dropped: number; dups: { coll: string; id: number; dupOfColl: string; dupOf: number }[]; over: boolean; hash: string }
/** Mutual TLS of a cluster client: PEM text, Buffers or file paths (files are read again for each new connection),
 *  or `dir` with ca.crt, tls.crt and tls.key (a mounted TLS Secret). `servername`: the name the replicas'
 *  certificate must carry (default: the host of the address). */
export interface ClusterTls { ca?: string | Buffer; cert?: string | Buffer; key?: string | Buffer; servername?: string; dir?: string }
export interface OpenTarget extends OpenOptions { dir?: string; cluster?: string[] | string; read?: ReadMode; timeoutMs?: number; retryMs?: number; tls?: ClusterTls; token?: string }
/** The change feed of a cluster: what was written (kind, collection or key, record id), never values. */
export interface ChangeEvent { pos: number; at: number; kind: string; name: string; id?: number }
export interface ChangesPage { events: ChangeEvent[]; next: number; head: number; truncated?: number }
export interface ChangeFilter { colls?: string[]; prefixes?: string[]; kinds?: string[]; limit?: number }
export interface Watch { readonly position: number | null; close(): void; done: Promise<void> }
/** What the cluster client supports beyond the embedded calls: 'tls', 'token', 'setScan', 'setDrop',
 *  'chainCheckpoint' (on a cluster: signed with the replicas' keys by `keyId`, no `key`), 'changes',
 *  'lastBackup' (in `clusterStatus()`), 'pack'. */
export interface BackupRecord { at: number; target: string; bytes: number; index: number; by: number; ok: boolean; error?: string | null; lastOkAt: number }
export declare const clusterFeatures: readonly string[];
/** `open({ dir })`: the embedded store; `open({ cluster: ['host:7700', ...] })`: a cluster. The same methods, as promises. */
export declare function open(target: OpenTarget & { cluster: string[] | string }): Promise<ClusterStore>;
export declare function open(target: string | OpenTarget): Promise<AsyncStore>;
