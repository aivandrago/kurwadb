# Architecture

KurwaDB is a Rust library that runs inside an AI agent's own process and keeps its memory: records, text and vector
search, a cache, budgets and an audit log, durable in one directory. A replicated mode for Kubernetes is designed in
[ADR 0016](adr/0016-distributed-mode.md).

![KurwaDB architecture](img/architecture.svg)

## Components

```mermaid
flowchart LR
  subgraph agent["Agent process (Node.js)"]
    app["agent code"] --> bind["@kurwa/core<br/>N-API binding<br/>(bindings/node)"]
    bind --> core
    subgraph core["kurwa-core (core/)"]
      rec["records<br/>collections + secondary indexes"]
      fts["full-text index<br/>BM25 / FTS5-compatible terms"]
      vec["vector index<br/>int8; binary pre-filter from 5 000"]
      emb["static embedder<br/>model2vec, memory-mapped"]
      cache["TTL cache"]
      ctr["counters<br/>fail-closed budgets"]
      chain["chains<br/>hash-chained streams"]
    end
  end
  subgraph dir["store directory (one writer, exclusive lock)"]
    snap[("snapshot")]
    wal[("wal-&lt;gen&gt;.log<br/>CRC-framed")]
    chf[("chain files")]
  end
  rec --> wal
  cache --> wal
  ctr --> wal
  chain --> chf
  wal -. compaction .-> snap
  cli["kurwa CLI (cli/)<br/>read-only, no lock"] -. reads .-> dir
```

* **Records** live in collections: an id, a JSON body, indexed fields (service, task, kind, time …), optional text and
  an optional vector. All state is in memory, so reads do no I/O.
* **Search** runs BM25 over the text index and a cosine scan over int8 vectors; from 5 000 vectors a binary-code
  pre-filter picks the candidates the int8 scan rescores ([ADR 0020](adr/0020-vector-index.md)). The best few are scored again with 8 more bits a number from a
  mapped file ([ADR 0023](adr/0023-exact-vectors.md)). When both are asked,
  the two rankings are fused by reciprocal rank (k = 60; from 5 000 records, each side's top N only). Filters use the
  secondary indexes first.
* **Embeddings** come from a static model2vec model loaded from a directory (for example `potion-base-8M`): no
  embedding service and no network, microseconds per text.
* **Counters** are budgets: several counters change in one atomic, durable write, and an add over a limit is refused.
* **Chains** are append-only, SHA-256 hash-chained streams (an audit log); rows stay on disk, memory keeps 16 bytes a
  row.

## Write path and durability

```mermaid
sequenceDiagram
  participant A as agent
  participant S as kurwa-core
  participant L as write-ahead log
  A->>S: put / cacheSet / counterAdd / chainAppend
  S->>S: apply to memory + indexes
  S->>L: append frame [len][crc32][payload]
  alt counters, chains, or durability "always"
    S->>L: fsync before returning
  else records and cache (durability "group")
    S-->>L: group commit, default every 20 ms
  end
  S-->>A: ok
  Note over S,L: an I/O error poisons the store: every later write fails<br/>until it is opened again (fail closed, never "absent")
```

The log file grows ahead of the writes in zeroed 1 MiB steps, so an fsync flushes data only. When the log passes a
size, the whole state is written as a snapshot of the next generation and an empty log is started for it: the new log
first, then the snapshot that names it, so a crash in between leaves the old pair valid.

## Recovery

```mermaid
flowchart TD
  open["Store.open(dir)"] --> lock{"exclusive lock?"}
  lock -- "held by another process" --> refused["KURWA_LOCKED"]
  lock -- ok --> snap["load snapshot (indexes included)"]
  snap --> replay["replay frames of wal-&lt;gen&gt;.log"]
  replay --> frame{"next frame whole<br/>and checksum ok?"}
  frame -- yes --> replay
  frame -- "no, only zeros after it" --> done["end of log: torn write or space grown ahead"]
  frame -- "no, non-zero bytes after it" --> corrupt["refuse: damaged store"]
```

`Store::open_read_only` (used by the `kurwa` CLI, [ADR 0005](adr/0005-read-only-inspection.md)) reads the same files
without the lock and without writing anything, so a running agent's store can be inspected live.

## Where to read more

* [ADR index](adr/README.md): every design decision, including the proposed distributed mode (ADR 0016).
* [PERFORMANCE.md](../PERFORMANCE.md): measured numbers and the scripts that produced them.
* [POSITIONING.md](POSITIONING.md): what KurwaDB is for and what it deliberately does not do.
