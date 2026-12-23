# ADR 0015: Write-time secret guard

* **Status:** proposed (2026-12-22); small, can be built at any point of the roadmap
* **Date:** 2026-12-22
* **Builds on:** ADR 0005 (the CLI masks by name and shape when *showing*), dop's redactor (`packages/core/src/redact.ts`).

## 1. Context

dop's rule is that knowledge, caches and episodes never hold secrets: "Nothing here is ever a secret" (learned items),
"Facts never hold secrets" (`propose_fact` refuses a text the redactor changes), and every output passes the redactor
before it reaches the model, the UI, the audit, Jira or Slack. The redactor has two layers: **exact values** (the
task's minted credentials, ≥ 6 characters) and **13 patterns**: private-key blocks, AWS access key / secret / session
token, GitHub tokens, Anthropic keys, Slack tokens, Atlassian tokens, GCP access tokens, JWTs, `Authorization: Bearer`,
passwords in URLs, and `password|secret|token|api_key|client_secret = value` assignments.

The store, meanwhile, accepts any bytes. Today the protection is entirely in dop's code paths: a new code path that
forgets the redactor (an episode writer, ADR 0008; a cached answer, ADR 0007; a mirror of a table nobody thought
about) would persist a secret into a store that is snapshotted, backed up, read by the `kurwa` CLI and — with ADR
0016 — replicated. The CLI masks secret-shaped values when showing them (`cli/src/mask.rs`), which is a safety net for
looking, not a guarantee for storing.

## 2. Decision

The store checks values **at write time** with the **same detectors as dop**, and by default **refuses** the write.

### 2.1 What is checked

| target | default policy |
|---|---|
| record text parts and string values in a JSON body (keys named like secrets — the CLI's name list — are checked whatever the value looks like) | `refuse` |
| indexed string fields | `refuse` |
| cache values and answer-cache entries (ADR 0007) | `refuse` |
| episode records (ADR 0008) | `refuse` (a collection setting, same as records) |
| miss terms (ADR 0014) | `drop` (the term is not recorded) |
| chain rows (audit) | `mask` — the audit must be written; dop redacts before, so a match is a bug that is masked *and* counted |
| counter names | `refuse` |

Policies per collection or key prefix: `refuse | mask | count | off`. `count` records the hit without changing the
write (for a trial on existing data).

### 2.2 Detectors: one list, two implementations, shared test vectors

* The 13 patterns of dop's `redact.ts` are ported to Rust (`core/src/guard.rs`, `regex` crate, the same expressions;
  the JS-specific parts — `\b`, lazy `[\s\S]*?` — have direct equivalents).
* **One test-vector file**, `core/tests/secret-vectors.json` — positive and negative examples per detector, including
  near misses (a 39-character "AWS secret", a GitHub-looking word in prose) — is run by the Rust tests and by dop's
  tests (dop vendors the file; a CI check compares its copy's hash). A new detector lands in both with new vectors, or
  in neither.
* **Exact values**: `guard_add(values)` registers values that must never be stored (dop: minted credentials, as
  `redactor.add`). Held **only in memory**, as SHA-256 of the value plus its length, scanned with a rolling check for
  lengths seen (no plaintext kept in the store's memory after the call); cleared on close; never persisted or logged.
* An optional **entropy detector** (a ≥ 32-character base64/hex run with ≥ 4.0 bits a character) is off by default:
  commit hashes, chunk hashes and ids would trip it.

### 2.3 Errors and reporting

`Error::SecretRefused { coll, id, part, detector }` — never the value, never an excerpt. Counters `guard:<detector>`
and the last 20 refusals (coll, id, part, detector, time) are in `stats`. The binding throws an error with
`code = 'KURWA_SECRET'`.

### 2.4 API sketch

```rust
pub enum GuardPolicy { Refuse, Mask, Count, Off }
impl Store {
    pub fn set_guard(&self, target: &str /* "rec.facts", "cache:drafts:", "chain:audit" */, p: GuardPolicy) -> Result<(), Error>;
    pub fn guard_add(&self, values: &[&str]);           // in memory only
    pub fn guard_check(&self, text: &str) -> Vec<Detection>; // the same check, without writing (dop can use it instead of a second regex pass)
    pub fn guard_stats(&self) -> GuardStats;
}
```

```ts
store.guardAdd(task.mintedValues);
try { store.put('rec.episodes', ep); } catch (e) { if (e.code === 'KURWA_SECRET') audit('store.secret-refused', { coll: e.coll, detector: e.detector }); }
```

### 2.5 On-disk impact

None. The guard runs before the log frame is written; a refused write leaves no trace in the store except the counter.
Policies are part of the snapshot (so a reopened store keeps them).

## 3. How dop uses it

* Policies set at open: `refuse` for `rec.*`, the answer cache and drafts; `mask` for the `audit` chain;
  `count` first for the mirrored knowledge collections during the double write (so existing live data is measured
  before anything is refused).
* `guardAdd` with each task's minted credentials (the same call sites that feed `redactor.add`).
* A refusal is audited (`store.secret-refused`, detector only), counted in Health, and raised on the bell like other
  store errors. The SQLite write path is unaffected during the double write (ADR 0004 §5.2 "fail safe for dop").

## 4. Measurement plan (pass/fail)

| what | pass |
|---|---|
| parity | 100% of the shared vectors give the same verdict in Rust and in dop's redactor |
| false positives on live data | `count` mode over every record of a copy of live data (321 facts, 61 learned items, chunk text read from SQLite, drafts): every hit reviewed; 0 false positives in facts and learned items (they must never hold secrets) — a hit is either a real leak (fixed in dop) or a detector bug (fixed with a vector) |
| cost | ≤ 5 µs per 2 KB of text (*target*); fact insert p50 with the guard ≤ +10% over ADR 0004 §3 |
| exact values | a registered value is refused inside JSON, inside text and split by JSON escaping (tests); its plaintext does not appear in a core dump of the test process after `guard_add` returns (test with a marker value) |

## 5. Risks

* **False refusals break a write path.** Mitigated by `count` first on live data, and by dop's redactor running before
  (a refusal means dop let something through).
* **Detector drift between dop and the store.** The shared vectors and the hash check in CI.
* **Not a DLP system.** Patterns catch well-known shapes; an unknown token format passes. The guard is a second
  layer, not the first.

## 6. Rollout order

1. `guard.rs` + vectors + `count` mode; measure on a copy of live data.
2. `refuse` for new collections (episodes, answer cache) from their first release.
3. `refuse` for facts and learned items after the count run is clean.

## 7. Not doing

* Encryption of values at rest (disk/backup encryption is the platform's; dop's backups are already age-encrypted).
* A secret vault: secrets live in the platform's secret store (dop's keyring, Kubernetes Secrets), never here.
* Masking on read (the CLI does that for display, ADR 0005).
