# ADR 0005: read-only inspection of an embedded store (the `kurwa` CLI)

Status: accepted · 2026-12-22 · builds on ADR 0004

## Context

The embedded store (ADR 0004) lives inside one process: devops-operator holds the directory's lock while it runs.
People need to look into a live store (what is in it, how big, one value, why a search ranks what it ranks, is it
intact) without stopping that process, without a second writer and without any risk to its files.

## Decision

1. **`Store::open_read_only(dir, ReadOptions)`** in `kurwa-core` (`core/src/readonly.rs`), additive:
   * no lock, no file created, written, truncated or deleted, no sync; every write call returns an error, and an
     unknown chain is not created;
   * the state read is the snapshot plus the whole frames of its generation's log (`Log::open_read_only` scans like
     `Log::open` but leaves a torn tail as it is, and reads a frame that looked unfinished again, straight from the file,
     because the writer may have finished it after the buffered read: only a frame that stays bad with data after it
     is damage); if the snapshot file changes while it is read (a compaction:
     new log, then the snapshot by rename, then the old log removed) the open starts again, up to a few times;
     damage that stays is `Error::Corrupt`;
   * chains are read with `Chain::open_read_only`, each a prefix of its rows.
   The on-disk format is unchanged. The writer's open and recovery are unchanged (the scan of a log was moved into
   one function that both opens use).
2. **Introspection calls** on any `Store` (also additive): `collections`, `collection_info` (records, vectors, dim,
   text index, index entries, body bytes, snapshot bytes per part), `field_values`, `vector_of`, `ids_after`,
   `cache_entries`, `cache_raw`, `counters`, `chains`. `open_read_only` also returns an `OpenReport`: generation,
   snapshot/log sizes and times, frames, a write in flight, per collection what the log holds since the snapshot
   (puts, overwrites, deletes, drops) and, when asked, every version of a record in the log.
3. **The `kurwa` binary** (`cli/`, see `cli/README.md`): `open`, `stats`, `ls`, `get`, `search`, `verify`, `tui`;
   always read-only; `--snapshot` reads a private copy of the files instead. Values that look like secrets are
   masked by default (the store has no secret flag; masking is by field name and by shape).

## Consequences

* A store can be inspected at any time, also while devops-operator writes to it; the cost is reading the files and
  holding the state in the CLI's memory (the same as the writer holds: `stats` shows the RSS this took).
* A reader sees a picture, not a live view, and records and chains may be a few writes apart.
* `kurwa` detects a writer from `/proc/locks` (Linux) instead of trying the lock: trying it could make a writer that
  starts at that very moment fail to open.
