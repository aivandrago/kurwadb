# Performance

## The rule

Speed is part of the contract, not a side effect of it.

**A release that is slower than the one before it is a broken release.** The
regression is the bug; it gets fixed before the release ships, rather than
recorded as the new baseline.

A promise like that is only worth making if it can be checked, so:

* every number here comes from a script in [`bench/`](bench), committed to the
  repository — no figure in the docs or on the site is hand-written;
* every version gets its own column, measured the same way on the same machine;
* [`docs/index.html`](docs/index.html) (the site) carries the current numbers,
  and is updated in the same commit as this file.

## Reproducing

```sh
cargo build -p kurwa-node --release && cp target/release/libkurwa_node.so target/kurwa.node
export KURWA_ADDON=$PWD/target/kurwa.node KURWA_MODEL=<dir of minishlab/potion-base-8M>
node bench/dop/workloads.js 1 10      # dop's operations against SQLite, ×1 and ×10
bench/compare/run-all.sh              # against LanceDB, Chroma, sqlite-vec and Qdrant (see bench/compare/README.md)
```

Each section below names its scripts, machine and date. The comparison with other engines is in
[docs/BENCHMARKS-compare.md](docs/BENCHMARKS-compare.md).

## devops-operator embedded store

The engine ([ADR 0004](docs/adr/0004-kurwadb-for-dop.md)) against what devops-operator uses today: SQLite
through `node:sqlite`, with its schema, pragmas (`synchronous=FULL`, WAL) and statements copied from its state package.
The data is synthetic (`bench/dop/corpus.js`) in the shape measured on a live install on 2026-12-20: ×1 = 110 facts,
551 document chunks, 4 575 audit rows, 25 nodes; ×10 = a busy year; ×100 = far beyond it.

```sh
cargo build -p kurwa-node --release && cp target/release/libkurwa_node.so target/kurwa.node
export KURWA_ADDON=$PWD/target/kurwa.node KURWA_MODEL=<dir of minishlab/potion-base-8M>
node bench/dop/workloads.js 1 10            # operations: ops/s, p50, p99
node bench/dop/footprint.js 10 60 $KURWA_MODEL   # RSS, idle CPU over 60 s, cold open + first search
node bench/dop/embed_dump.js $KURWA_MODEL > /tmp/ours.json && python3 bench/dop/embed_parity.py $KURWA_MODEL /tmp/ours.json
node bench/dop/real.js <a copy of a state.db> $KURWA_MODEL [xN]   # the same rows on real data (never a live file)
```

Measured 2026-12-20 on a shared build server (KVM guest, AMD EPYC 7K62, 3 of 6 vCPUs for the container at low
priority, virtio disk), Node 26.15, kurwa-core 0.1.0, one run each; the server runs production services, so treat
±20% as noise and the fsync rows as this disk's numbers. Both stores run in the same Node process; "embedded" includes
the N-API call and the JSON a caller parses, the same work dop does with SQLite rows.

### Operations (p50, lower is better)

| workload | ×1 SQLite | ×1 embedded | ×10 SQLite | ×10 embedded |
|---|---|---|---|---|
| insert a fact (dup check + record + index), fsync per write | 770 µs | **313 µs** | 694 µs | **218 µs** |
| insert a fact, group commit (≤ 20 ms at risk) | — | **72 µs** | — | **64 µs** |
| similar top-3 on a node (duplicate check), BM25 | 498 µs | **57 µs** | 682 µs | **119 µs** |
| similar top-3, vector (query embedded) | — | 124 µs | — | 253 µs |
| similar top-3, hybrid (BM25 + vector, rank fusion) | — | 103 µs | — | 280 µs |
| embed one query text (model only) | — | 6.3 µs | — | 5.8 µs |
| search top-8 facts + chunks over all nodes (context assembly), BM25 | 2.10 ms | **0.35 ms** | 24.3 ms | **1.47 ms** |
| the same, hybrid | — | 0.71 ms | — | 4.70 ms |
| list the facts of a service | 123 µs | **37 µs** | 154 µs | **51 µs** |
| answer-cache hit (a review draft) | 6.7 µs | **2.5 µs** | 6.7 µs | **2.4 µs** |
| budget: add spend, check task and day totals (fsync) | 215 µs | **137 µs** | 217 µs | **149 µs** |
| audit append (fsync) | 314 µs | **176 µs** | 471 µs | **201 µs** |
| verify the whole audit chain | 41.6 ms (4 925 rows) | **19.7 ms** | 403 ms (46 100 rows) | **195 ms** |
| migrate the audit chain from SQLite, every hash checked | — | 81 ms (4 575 rows) | — | 613 ms (45 750 rows) |

p99 is in the script output; the embedded store's p99 is below SQLite's in every row. The group-commit insert has the
widest spread (p99 2.7 ms at ×1: a write that waits behind the flusher's fsync).

### Footprint (one Node process holding the data; "bare" is Node alone)

| | cold open + first search | RSS | anonymous | idle CPU, 60 s | on disk |
|---|---|---|---|---|---|
| ×1 bare Node | — | 45.2 MB | 10.3 MB | 0 ms | — |
| ×1 SQLite | **1.7 ms** | 47.4 MB | 10.6 MB | 0 ms | 6.2 MB |
| ×1 embedded | 9.4 ms | 52.3 MB | 13.2 MB | 0 ms | 4.7 MB |
| ×1 embedded + model | 15.6 ms | 55.4 MB | 16.0 MB | 0 ms | 4.7 MB (+30 MB model) |
| ×10 SQLite | **2.9 ms** | 47.6 MB | 11.0 MB | 0 ms | 62 MB |
| ×10 embedded | 54 ms | 65.9 MB | 26.8 MB | 0 ms | 29 MB |
| ×10 embedded + model | 60 ms | 68.9 MB | 29.4 MB | 0 ms | 29 MB |
| ×100 SQLite | **8.3 ms** | 49.1 MB | 12.6 MB | 0 ms | 623 MB |
| ×100 embedded | 549 ms | 196 MB | 156 MB | 0 ms | 288 MB |

* **Idle is zero for both**: no CPU tick in 60 s. The store's one extra thread (group commit) sleeps on a condition
  variable.
* **Memory over bare Node:** the store adds 2.9 MB at ×1 (8.5 MB in the first build of this change, before vectors were
  quantized to 8 bits and the text index was compacted and saved in snapshots) and 16.4 MB at ×10 — just over the 15 MB target. The text index of the document chunks is most of
  it (8-byte postings, ~150 distinct terms a chunk). SQLite keeps its pages in the file cache and adds ~1 MB.
* **Cold start:** the snapshot holds the indexes, so opening loads them instead of tokenizing again (the first build
  re-tokenized: 101 ms at ×1, 1.0 s at ×10). SQLite opens lazily and stays faster.
* **Binary:** the addon is 0.98 MB (Linux x64, LTO, stripped). `node:sqlite` is part of Node. The embedding model is a
  separate 30 MB file, memory-mapped (only the rows of word pieces in use are read).
* **Embedding parity:** the embedded tokenizer and pooling against the reference model2vec library on 15 texts
  (accents, CJK, Cyrillic, punctuation, URLs, a 4 000-character word, the empty text): cosine **1.000000** on all 14
  texts that have a vector; the empty text is a zero vector in both.

### Reading it

The embedded store is faster on every operation dop runs before a model call: 6–16× on search, 4–9× on the duplicate
check, 3× on listing and cache hits, and 1.5–3.2× on the fsync-bound writes (its log is grown ahead in zeroed steps,
so an fsync flushes data only). **SQLite wins on cold start (5–66×) and on memory at scale**: it reads pages on demand,
while the store holds its indexes in RAM. At today's size the difference is 7 ms and 3 MB; at ×100 (55 000 chunks)
it is half a second and 150 MB. ADR 0004 §4 says what is done about it.

### Phase 2, document chunks as option 1 (measured 2026-12-22)

Chunks keep their text and full-text index in SQLite; the store holds only their vectors (ADR 0004 §5.1). Same server,
method and scripts as above (`bench/dop/workloads.js 1 10`, `bench/dop/footprint.js 1|10 60 $KURWA_MODEL`), run in
dop's own image (Node 22.23, glibc 2.36), one run each.

| | ×1 SQLite | ×1 embedded | ×10 SQLite | ×10 embedded |
|---|---|---|---|---|
| search top-8 facts + chunks, all nodes, text (store facts + SQLite chunks) | 2.07 ms | **1.50 ms** | 23.6 ms | **22.3 ms** |
| the same, hybrid (chunk rankings fused with the store's vectors) | — | 2.13 ms | — | 26.6 ms |
| similar top-3 on a node, BM25 | 542 µs | **64 µs** | 697 µs | **105 µs** |
| list the facts of a service | 205 µs | **39 µs** | 260 µs | **53 µs** |
| budget add + check (fsync) | 236 µs | **155 µs** | 287 µs | **192 µs** |
| audit append (fsync) | 303 µs | **164 µs** | 469 µs | **193 µs** |
| verify the whole audit chain | 83.9 ms | **22.5 ms** | 697 ms | **199 ms** |
| memory over bare Node (anonymous), without / with the model | +0.1 MB | +1.7 / +4.5 MB | +0.4 MB | +8.3 / +10.8 MB |
| cold open + first search, without / with the model | 1.6 ms | 7.9 / 13.2 ms | 2.5 ms | 33 / 39 ms |
| idle CPU over 60 s | 0 | 0 | 0 | 0 |

Memory at ×10 halves (16.4 → 8.3 MB without the model) and meets the 15 MB target with the model too. Search loses
the gain of phase 1: SQLite's chunk query is most of the time, and the hybrid search is 3–13% slower than SQLite
alone; the text search is not slower.

### Phase 2 on a real state file (measured 2026-12-22)

`bench/dop/real.js` on a copy of a live devops-operator profile (303 facts, 573 chunks, 59 learned items, 7209 audit
rows, 31 spend rows; ×10 repeats facts and chunks with new ids), with the model, in dop's image. p50:

| | ×1 SQLite | ×1 store | ×10 SQLite | ×10 store |
|---|---|---|---|---|
| search top-8 facts + chunks, text | 1.74 ms | **1.08 ms** | 13.2 ms | **11.6 ms** |
| the same, hybrid (vectors fused) | — | 1.64 ms | — | 18.1 ms |
| similar top-3 on a node | 539 µs | **46 µs** | 1951 µs | **345 µs** |
| list the facts of a node | 94 µs | **27 µs** | 517 µs | **246 µs** |
| get a fact by id | 13.6 µs | **6.7 µs** | 11.0 µs | **7.3 µs** |
| list learned items | 358 µs | **297 µs** | 345 µs | **286 µs** |
| audit, last 300 rows: whole chain read (the API until now) | 14.6 ms | | 14.6 ms | |
| audit, last 300 rows: `ORDER BY seq DESC LIMIT` / chain tail | **492 µs** | 1224 µs | **469 µs** | 1087 µs |
| spend totals | 17.4 µs | **1.1 µs** | 11.5 µs | **1.2 µs** |
| spend add (fsync) | 574 µs | **168 µs** | 230 µs | **177 µs** |
| audit append (fsync) | 718 µs | **157 µs** | 342 µs | **209 µs** |
| verify the whole audit chain | 108 ms | **8.0 ms** | 107 ms | **8.3 ms** |

Chain reads are one read of the file span (they were two reads a row: tail of 300 1973 µs, verify 31 ms). The audit
tail of SQLite with `DESC LIMIT` is the fix the API takes now and stays the read: the store's tail is 2.3–2.5× slower
(an object a row across N-API; one JSON string instead measured the same), so audit reads do not move; the store's
chain is kept for appends (4.6× faster) and verification (13× faster). Hybrid search stays slower than text at ×10 and
is not what reads move to.

### The audit tail, again (measured 2026-12-25)

`bench/dop/tail.js` on a newer copy of the same live profile (12 486 audit rows, data 146 B a row on average; ×10:
124 860 rows, the real rows again with new seq, prev and hash), in dop's image on the build server, 2000 reads a line,
three rounds (the range over the rounds):

| last 300 rows | ×1 p50 | ×1 p99 | ×10 p50 | ×10 p99 |
|---|---|---|---|---|
| SQLite `ORDER BY seq DESC LIMIT 300` (the API today) | 447–474 µs | 1.08–1.18 ms | 454–493 µs | 0.95–1.26 ms |
| store, objects made in native code (eight properties a row; the read until now) | 1051–1097 µs | 1.6–2.2 ms | 1048–1060 µs | 1.6–2.9 ms |
| store, packed: one text and two typed arrays across N-API, sliced into objects in JavaScript | 506–526 µs | 4.4–6.0 ms | 463–533 µs | 3.9–4.2 ms |
| **store `chainRead`: packed + the window of newest rows** | **1.6–2.1 µs** | 3.7–8.9 µs | **2.0–2.8 µs** | 3.5–5.9 µs |
| the same, one row appended before each read (500 reads) | **20.1 µs** | 42.8 µs | **17.6 µs** | 45.4 µs |
| the same, the first read after the store opened (30 opens) | **214 µs** | max 248 µs | **271 µs** | max 409 µs |

Where the 4 µs a row went: the objects. Eight properties set one by one from native code cost about 3.5 µs a row;
reading the span and decoding the rows (now borrowed from the read buffer, no copy a frame and no string a field
until the binding) is a small part. Packing every string of the rows into one text with the end of each field in
UTF-16 units halves it, to SQLite's time, but not below. Chain rows never change once written, so the binding keeps
the newest rows it read (1024 a chain by default, `chainCache`; frozen objects shared by the reads) and a tail read
again asks the store only for the rows written since. Target (≤ 0.47 ms p50, ×1 and ×10): **met** — 2 µs
for a repeated tail, 18–20 µs while the chain grows, and 214–271 µs for the first read after an open.

**Memory** (`bench/dop/mem.js`, the same copy, the steps of the first copy in dop): addon 1.6–1.9 MB, model loaded
(vocabulary) 3.9 MB, facts and learned records with vectors +10.9 MB of which most are model pages read while
embedding, the two history chains +11.4 MB (mostly the benchmark's own hashing in JavaScript: OpenSSL's pages and the
rows read from SQLite). `Store.trim()` after the copy (the model's pages dropped, free heap returned) gives back
8–21 MB; added from the addon on: 20.3 MB right after a first copy, of which about 11 MB is the store. A start without
a copy adds 6.8 MB on the live profile. An f16 model (`scripts/model-f16.js`, 14.4 MB instead of 30 MB, lowest cosine
to the f32 vectors 1.00000) reads half the pages for the same texts and halves the model in the image.

**Search agreement** (`bench/dop/search-eval.js`, 149 confirmed facts, 237 queries: the fixed 66, 17 task titles, 51
steps, 69 work items, 34 chat questions; recall@10 of the store against FTS5, over the 215 queries FTS5 finds
anything for):

| store path | recall@10 | below 0.9 | lowest | same top-10 | cited facts kept |
|---|---:|---:|---:|---:|---:|
| FTS5's terms, scored as FTS5, words split as FTS5 splits them (what dop uses) | **1.000** | 0 | 1.00 | 215 | 2 of 2 |
| the same, a word joined by `_` kept whole (before) | 0.997 | 1 | 0.70 | 211 | 2 of 2 |
| the store's own analysis, the text as given | 0.913 | 44 | 0.57 | 79 | 2 of 2 |
| the store's own analysis, the words SQLite is given | 0.917 | 42 | 0.57 | 82 | 2 of 2 |


### Phase 3 store needs and the effect ledger (measured 2026-12-25, ADR 0017 §5.1 and step 2)

The same live profile copied read-only (305 session events, 66 670 `seen` keys), in dop's image on the build server,
one run each, before (main) and after (cold bodies, borrowed reads, chain checkpoints, key sets). p50 / p99:

| sessions ×100 (30 500 events, 19 MB of text) | before | after |
|---|---|---|
| events of a task: SQLite | 317 / 856 µs | 220 / 710 µs |
| events of a task: store | 287 / 1012 µs (`getBodies`) | **210** / 1041 µs (`listIndexJson`) |
| a page of 500: SQLite | 205 / 786 µs | 220 / 786 µs |
| a page of 500: store | 254 / 1033 µs | 233 / 1242 µs |
| events of one step: store vs SQLite | 52 / 444 vs 81 / 312 µs | **45** / 589 vs 94 / 331 µs |
| store opened alone (RSS) | +73.5 MB | **+46.7 MB** (bodies: 25 MB segment, mapped) |
| chain file; verify | 11.5 MB; 35 ms | after a checkpoint at 30 030: **331 kB; 1.3 ms** (24 ms to close the rows) |

At ×1 the store is within noise of before (+3.2 MB opened). Fleet ×1/×100 unchanged (no cold collections there).
Page p99 in the store stays 1.3–1.6× SQLite's: one large JSON array parsed per read. Pages p50 are at SQLite's.

**Key sets** (`bench/dop/dedup.js`, the live `seen` / `once_post` / `deny` as dop's `dedup` part lays them out):

| ×1 (66 670 seen keys, 65 B a key) | SQLite | store |
|---|---|---|
| seen? (there) | 15.6 / 48.4 µs | **4.6 / 7.1 µs** |
| seen? (not there) | 8.8 / 23.9 µs | **0.95 / 1.5 µs** |
| denied? (3 keys) | 11.1 / 28.0 µs | **1.5 / 2.6 µs** |
| mark seen, new key (fsync) | 315 / 2060 µs | **184 / 1258 µs** |
| mark seen, already there | 287 / 1392 µs | **152 / 392 µs** |
| memory | | **5.36 MB for 68 706 keys** (84 B a key; 30 000 keys ≤ 4 MB in the core test) |
| store opened alone | | +6.4 MB RSS |

Step 2's pass line for the embedded store (`seen?` p99 ≤ SQLite's; 30 000 keys ≤ 4 MB) is met. ×100 (6.7 million
keys) was not run: the benchmark reads the table into JavaScript at once and ran out of heap; dop has 66 670.

### Sessions: index memory and page p99 (measured 2026-12-25, ADR 0017 §5.1)

The same live profile copied read-only (305 session events, 191 kB of text; ×100 = 30 500 events, 19 MB), dop's base
image on the build server, the store opened alone in a second process. Page reads are timed **in turns** with
SQLite's (store, SQLite, store, …; 5 000 each), so both see the same load on the machine; p99 of a single run still
moves by 10–30% between runs, so three runs are shown.

**Memory** (×100, store opened alone, RSS added):

| layout | before (main 7ab4b8c) | after |
|---|---|---|
| bodies on disk (`coldBodies`) | +46.9 MB | **+27.6 MB** (names and text values shared) |
| bodies on disk, no field index (`fieldIndex: false`, what dop uses) | — | **+20.5 MB** |

What it took: every field name and text value is one shared copy (`Name = Arc<str>`, a table of distinct values
dropped of unused ones at compaction), so the record, the field index and each composite index hold a pointer, not a
string each; and a schema may leave out the per-field index (`list` then walks the records; the ordered indexes,
unique keys and filters are as before). About 650 bytes a record remain (the record, three composite index entries,
the body's place), from ~1 500.

**Page reads** (×100, bodies on disk, no field index; `listIndexJson`; p50 / p99, three runs):

| | SQLite | store before (main) | store after |
|---|---|---|---|
| events of a task (≤ 2 000) | 250–300 / 746–1 756 µs | 231 / 1 050 µs (SQLite 212 / 757 that run) | **191–231 / 799–1 232 µs** |
| a page of 500 after a cursor | 233–268 / 697–814 µs | 208 / 963 µs (SQLite 262 / 943) | **184–198 / 888–963 µs** |
| events of one step | 96–115 / 409–479 µs | 40 / 547 µs (SQLite 80 / 354) | **46–56 / 294–370 µs** |

At ×1 every page read is at or under SQLite's p99 (task 603 vs 628 µs, page 648 vs 653, step 298 vs 315). At ×100
the step pages are under SQLite's p99 in every run, the task pages within 0.7–1.1×, the pages of 500 1.1–1.27×
(before: 1.3–1.6×); p50 is 20–25% under SQLite's everywhere. What the tail was, found by timing the parts alone:
reading the ids is 40 µs at p99; the rest was making the text. Fixed: (1) the JSON text is Latin-1 — characters above
U+00FF are written as `\uXXXX` (they are only in JSON strings) — so a page with one Cyrillic letter is no longer a
two-byte string decoded from UTF-8 by N-API; (2) a page is cut into arrays of ~48 kB (a string over ~128 kB is a
large object: fresh pages from the kernel); (3) the buffer is kept between calls. Tried and dropped: UTF-16 parts made
in Rust and UTF-8 parts for non-Latin-1 bodies (both slower at p99), an external string (no gain). What is left at
×100 is `JSON.parse` of the largest pages (100–200 kB of output text): SQLite hands over the text as it is; the next
step would be to keep a large text field beside the JSON body instead of inside it.
