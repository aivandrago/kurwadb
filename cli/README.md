# kurwa: a read-only command line for a kurwa-core store

`kurwa` looks into the directory of an embedded store (ADR 0004): what is in it, how big it is, one key's value,
a search the way devops-operator searches, and a check of every checksum and hash chain. It never writes. The one
exception is `kurwa ui`, the memory of an AI with its page and MCP server ([ui/](../ui/README.md)), a store of its own.

```
kurwa open <dir>                         # opened read-only: a one-screen summary
kurwa -d <dir> stats [--json]            # counts and sizes by collection, cache, counters, chains, workspace
kurwa -d <dir> ls                        # the collections (records), cache, counters, chain:<name>
kurwa -d <dir> ls <collection> [--prefix P] [--limit N] [--cursor C] [--field ws=hs] [--preview] [--json]
kurwa -d <dir> get <collection> <key> [--json|--raw] [--full] [--history]
kurwa -d <dir> search <collection> "<text>" [--k N] [--mode auto|hybrid|text|vector] [--model DIR]
kurwa -d <dir> verify [--json]           # exit code 1 when a problem is found, 2 when the store cannot be read
kurwa -d <dir> tui                       # keyboard-only view: collections | keys (with a filter) | value
kurwa ui [--folder DIR]                  # your AI's memory on this machine: a page and an MCP server
```

Global flags: `--dir/-d` (or `KURWA_DIR`), `--snapshot` (read a private copy, see below), `--json`,
`--show-secrets`, `--color auto|always|never`.

## Read-only, next to a running writer

A store has one writer (the process that holds the directory's `LOCK`). `kurwa` opens it with
`Store::open_read_only`, which:

* never takes the lock, never creates, changes, truncates or deletes a file and never syncs, so the writer goes on
  as if nobody were looking (to say whether a writer is there, `kurwa` reads `/proc/locks`; it does not try the lock,
  because taking it, even for a moment, could make a writer that starts at that moment fail to open);
* sees a state the writer really had: the snapshot (replaced whole, by rename) plus the whole, checksummed frames of
  that snapshot's log. A frame still being written ends the log and is left alone (`stats` shows it as "a write in
  flight"). If the writer compacts during the open, the snapshot file changes under the reader; the reader notices
  and opens again. Each chain file is read the same way, on its own, so chains and records may be a few writes apart;
* is a picture, not a live view: run the command again to see later writes;
* reports damage that stays the same over a few attempts, like the writer's own open does.

`--snapshot` first copies the store's files (snapshot, logs, chains; not `LOCK`) into a new private (0700)
directory in `$TMPDIR`, reads the copy and removes it. Any order of copying gives a state the writer had (a snapshot
alone is one; a snapshot with a prefix of its log is one), and the read-only open checks the rest. Use it when the
store is on a file system where reading next to the writer is not wanted, or to keep a picture.

## What the commands show

**Names.** Record collections by their name (`rec.facts`, `chunks:hs`), or by a part of the name when only one
collection has it (`facts`). `cache`, `counters`, `chains` and `chain:<name>` (or the chain's own name) are the
other parts of the store. Record keys are their ids; cache and counter keys are strings; chain keys are row numbers.

**stats**: generation, snapshot and log sizes and times, the files ("segments"), the RSS this process grew by to
hold the store (the writer holds the same state in memory, so it is a fair estimate of the store's memory), then:

* per collection: records, vectors and their dimension, records in the text index, secondary index entries, bytes of
  bodies, bytes in the snapshot (records, text index, vectors), what the log holds since the snapshot (puts,
  overwrites, deletes: dead versions until the next compaction) and the last write (the newest time a record
  carries: an indexed time field such as `updated`/`at`, else one in its JSON body; the store keeps no write time
  of its own);
* cache entries (live, expired), by key prefix; counters, by name prefix;
* chains: rows, bytes, head hash, the time of the last row, and whether the chain verifies;
* by workspace, using devops-operator's conventions: an indexed field `ws` (or `workspace`, `profile`), a
  collection named `<kind>:<ws>`, a cache key `<kind>:<ws>:<rest>`.

**ls** lists keys with their size and time; `--cursor` takes the `next` value of the previous page.

**get** prints a record's fields, text, vector (dimension, norm, the first 8 values; `--full` for all; vectors are
kept as int8 of a unit vector, so the norm is about 1) and its JSON body pretty-printed; and the versions of the
record in the log since the last snapshot (with `--history`, their bodies too). `--raw` prints the body as stored.

**search** runs the store's own search: BM25 on the text index, and with the embedding model (`--model`,
`KURWA_EMBED_MODEL` or `DOP_EMBED_MODEL`) the cosine on the vectors, fused by rank as devops-operator does. Scores
are shown per hit (fused score, BM25, cosine). A model whose vectors differ in size from the collection's is
refused.

**verify** checks the snapshot's checksum and every log frame's (by opening), every chain's hash continuity, and per
collection: every vector belongs to a record, every record has a vector when the collection has vectors, one vector
size, the secondary index matches the records, the text index is not larger than the collection. It warns about a
torn log tail and leftover files of a compaction.

## Secrets

The store has no "secret" flag on a value, so values are masked by shape unless `--show-secrets` is given: JSON
fields whose name says they hold a secret (`password`, `token`, `api_key`, `authorization`, `cookie`,
`private_key`, `client_secret`, `accessToken`…) and token-shaped text anywhere (private keys, GitHub, GitLab, Slack,
AWS, OpenAI-style keys, JWTs, `Bearer …`, `password=…`, passwords in URLs, long random-looking strings). Lower-case
hex hashes stay visible. `kurwa` logs nothing; values go only to standard output, for the command that asked.

## Output

Tables for people; `--json` for scripts (every command). Colours only on a terminal (and not with `NO_COLOR`).

## Building

```
cargo build --release -p kurwa-cli                                 # target/release/kurwa
cargo build --release -p kurwa-cli --target x86_64-unknown-linux-musl   # a static Linux binary
cargo build --release -p kurwa-cli --no-default-features           # without the terminal view and `kurwa ui`
```
