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
}
export interface RecordOut { id: number; body: string; fields: { name: string; value: FieldValue }[]; text: string[] }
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
export interface Stats { collections: number; docs: number; vectors: number; cacheEntries: number; counters: number; chains: number; chainRows: number; walBytes: number; chainBytes: number; generation: number; recoveredCut: number }

export declare class Store {
  static open(dir: string, options?: OpenOptions): Store;
  put(coll: string, records: RecordIn | RecordIn[]): void;
  get(coll: string, id: number): RecordOut | undefined;
  getBodies(coll: string, ids: number[]): string[];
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
