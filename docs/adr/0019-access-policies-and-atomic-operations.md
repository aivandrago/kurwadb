# ADR 0019: Access policies and atomic operations

* **Status:** proposed (2026-12-26). Design only. Built **with** cluster mode (ADR 0016), ~Feb–Mar 2027; the
  embedded store may switch policies on earlier, in `audit` mode first, as defense in depth (§10).
* **Date:** 2026-12-26
* **Question it answers** (2026-12-26): an access system in KurwaDB like Supabase RLS, with the logic kept in
  procedures inside the database, as in many PostgreSQL-backed multi-tenant applications?
* **Answer in one line:** record-level access policies **yes**; business logic in stored procedures **no** — a fixed
  catalogue of built-in atomic operations instead, composed by the application inside one transaction.
* **Relates to:** ADR 0004 (embedded core, §5.5 step D), ADR 0013 (change feeds), ADR 0015 (secret guard),
  ADR 0016 (cluster mode: commands, apply, mTLS), ADR 0017 (phase 3: approvals, claims, tokens in the store; §3.2 the
  audit-log store for other applications), ADR 0018 (the SQL layer and stored procedures already left `main`).

Numbers marked *measured* come from `bench/` or the live store as in the other ADRs; *target* is a pass/fail line;
*estimate* is a guess.

## 1. Context

### 1.1 Who talks to the store

| mode | clients | who enforces access today |
|---|---|---|
| **embedded** (today, ADR 0004) | one process: dop's `serve`, one store directory per workspace (`<data>/<ws>/kurwa`) | nobody in the store: whoever holds the `Store` object can read and write everything. dop enforces in its own code: the Policy (approver roles, W1 tiers, never self-approve), the agents' tool lists, the redactor |
| **cluster** (ADR 0016) | dop-core, three pollers, the receiver — each with its own client certificate; later several core replicas | the NetworkPolicy and the client certificate: a pod either reaches the store or not; once connected, it can do everything |
| **server for other applications** (ADR 0017 §3.2, an idea) | the backend of another application (for example a multi-tenant application's audit trail), many tenants on one server | nothing yet; the Elixir edition had one `auth_token` for HTTP and RESP (ADR 0018) |

Three things change the picture in 2027:

1. **Phase 3 moves the dangerous state into the store** (ADR 0017 steps 5–7): approvals and the two-person rule,
   claims and leases, sign-in token hashes, sealed connection credentials. Today a bug in one dop code path can only
   damage what that path touches in SQLite; in a shared cluster every pod with a certificate reaches all of it.
2. **Several writers.** With pollers writing "seen?" and claims directly (ADR 0016 §8) and more than one core replica,
   invariants that dop keeps today by being the only writer ("one claim per step", "budget never overrun", "a step
   moves only along allowed transitions") must hold across processes. A read-check-write in the application is a race
   between pods.
3. **Agents with a limited scope.** dop's agents read knowledge through tools; an agent should see the knowledge nodes
   it was granted and the session of its own task, not the workspace. Today that is one `if` in dop's tool code per
   read path; context pack (ADR 0006) and MCP read tools add more paths.

### 1.2 Supabase RLS + PostgREST, and why it is built that way

In Supabase the **browser talks to the database** (through PostgREST, with the user's JWT): there is no application
server between them that could refuse a request. So the database is the only trust boundary and **must** enforce
everything: every table exposed to the API needs row-level security, policies are SQL expressions over the row and
`auth.uid()` / `auth.jwt()`, the `service_role` key bypasses them, and logic that must not be trusted to the browser
lives in database functions called over RPC. Supabase's own guidance on RLS performance (from its public docs as we
know them; not re-checked or measured for this ADR) is to index the columns policies use, to wrap `auth.uid()` in a
sub-select so it is evaluated once per statement, and to name the roles a policy is for — i.e. the per-row cost of
policies is real and has to be designed for.

Many PostgreSQL-backed applications follow that model: RLS and business logic in PostgreSQL functions. What that costs is
visible in our own process: a second language (PL/pgSQL) next to TypeScript with its own tests, migrations whose
versions have to be reserved by a coordinator, functions whose behaviour depends on the order migrations ran,
debugging by `RAISE NOTICE`, and a frontend test suite that breaks when a backend function changes.

### 1.3 Our case is different

* **No browser and no untrusted client talks to KurwaDB.** Every client is our own process (dop's pods with client
  certificates; later one known backend per application). So the store is **not** the only trust boundary: dop's
  Policy engine stays the place where "who may approve what" is decided, and the store is a **second layer**:
  - it catches dop's own bugs (a new code path that forgets a check),
  - it limits the blast radius of one compromised pod or one prompt-injected agent tool,
  - and it **is** the boundary where a client cannot be fully trusted: tenants of the audit-log server, and agents'
    tool reads through a scoped handle.
* **Logic in the application** (TypeScript, tested with dop's tests, deployed with dop's image) stays the rule. What
  the store must own is not workflows but **invariants that span processes** — "one holder", "never over the limit",
  "only these transitions", "posted once" — and those are a short, fixed list (§5).

## 2. Decision

1. **Principal context** (§3): every call runs as a principal — workspace, person, roles, agent and its scope, token
   kind. It is set by the trusted side of the connection (the embedding process, the server's certificate map), never
   taken from record data, and carried in every replicated command.
2. **Policies** (§4): declared per collection, chain, key set and counter/cache prefix in the schema, versioned with
   migrations; predicates over indexed fields and the context in a small, total, typed expression language (a subset
   of CEL's syntax), compiled once; **deny by default** once a store's policy mode is `enforce`; bypass only for named
   system principals, always audited.
3. **Atomic operations** (§5): a fixed catalogue in the core — conditional debit, reserve/settle, claim/lease,
   state-machine step, compare-and-set, unique-reserve, capped take, once, append-if-head — each a transaction
   operation (so they compose with puts and chain rows in one `txn`, one log frame, one Raft command), each with its
   policy check, an idempotency key and an audit row. **No stored procedures, no triggers, no WASM** now; the
   conditions for ever adding versioned WASM are written down (§5.4).
4. **Audit** (§6): every denial and every system bypass goes to a chain; metrics for checks, denials, filtered rows,
   bypasses and operations.

## 3. Principal context

### 3.1 What it holds

```
Principal {
  kind:      person | agent | service | system
  id:        string                 // person name, agent id, service name ("dop-pollers-intakes"), system name
  ws:        string                 // workspace / tenant; "*" only for system
  roles:     [string]               // ≤ 16, e.g. ["platform-lead", "approver-w1"]
  agent?:    { id, task?, scope: [string] }   // scope: granted knowledge node keys, ≤ 4 096
  on_behalf?: string                // the person an agent or service acts for (approvals started from the UI)
  token:     { kind: cert | api | mcp | poller | machine | source | device, id: string /* first 12 hex of the hash */, seat?: string }
}
```

* Encoded size ≤ 4 KB plus the scope (*target*); `roles` and `scope` are compiled into hash sets once, when the
  principal is made, so `x in ctx.agent.scope` is one lookup.
* The **time** a policy sees is the command time (`now`), as every other expiry in ADR 0016 §3.1 — never a clock read
  during evaluation.

### 3.2 How it is passed

**Embedded.** The process that opens the store is trusted (it can read the files anyway). It makes principals and
gets scoped handles:

```ts
const store = Store.open(dir, { policies: 'enforce', system: ['dop-migrate', 'dop-core'] });
const asAgent = store.as({ kind: 'agent', id: 'triage', ws: 'hs', roles: [], agent: { id: 'triage', task: 'T-41', scope: nodes } });
asAgent.search('rec.facts', { text, k: 8 });           // only facts on granted nodes
const sys = store.system('dop-migrate', 'migrate-store copy of fx.seen');   // a named bypass, audited (§6)
```

* With `policies: 'enforce'` the raw `Store` handle refuses calls on policed collections (`Error::NoPrincipal`); dop
  must choose `as(...)` or `system(...)`. So "forgot to say who" fails loudly instead of running as everyone.
* A scoped handle is a cheap view (the compiled principal + a pointer to the store); dop makes one per request and
  per task step.
* **Honest limit:** in one process, code that holds the raw store can always bypass. Embedded policies protect against
  bugs and against scoped code (agent tools, MCP handlers) that is handed only a scoped handle — not against hostile
  code in the same process.

**Cluster / server.**

* The connection's identity is the **mTLS client certificate** (ADR 0016 §5.2). A server-side **principal map**
  (a system collection `sys.principals`, changed only by migrations or a system principal) says, per certificate
  subject, which principals the client may **assert** on a call:

  ```yaml
  - cert: dop-core.dop                   # SAN of the client certificate
    may_assert: { kinds: [person, agent, service], ws: [hs, ops], roles: any }
  - cert: dop-pollers-intakes.dop
    may_assert: { kinds: [service], ids: [dop-pollers-intakes], ws: [hs, ops], roles: [] }
  - cert: app-audit.<jurisdiction>      # another application's backend
    may_assert: { kinds: [service, person], ws: { registered: true }, roles: [] }   # tenants registered on this server only
  ```

* A request carries the asserted principal per call (or once per session, overridable per call). The server checks it
  against the map **before** anything else; outside the map → `Error::AssertNotAllowed`, audited (§6). A poller's
  certificate can therefore never act as a person, and an application's certificate never as a tenant that is not
  registered on that server.
* **In the replicated log** a write command carries the checked principal; followers trust it because it came from the
  leader (peer certificates, ADR 0016 §5.2). Write policies are evaluated **at apply**, in log order, against the state
  at that index — deterministic on every replica (§4.6).
* **Later, only if a client outside our control appears:** signed principal assertions (a short-lived Ed25519-signed
  token from dop's sign-in, verified by the server), so that even a compromised dop-core pod cannot assert a person
  who did not sign in. Not in the first release (open question 3).

### 3.3 Never from data

* The context is never read from a record, a body, a chain row or a request field outside the assertion. There is no
  "set the principal from this row" and no way for an expression to change `ctx`.
* Fields that name a person in a record (`owner`, `actor`, `approver`) can be **forced from the context** at write:
  schema `fromCtx: { actor: 'id', ws: 'ws' }` — the store writes `ctx.id` into `actor` and refuses a write that sets
  another value. dop's audit rows and the audit-log store use this, so an actor cannot be forged by the caller.

## 4. Policies

### 4.1 Where they are declared

Policies are part of `SchemaDef`, so they are versioned, set by `schema` operations and changed only inside a
`migrate(name, version, fn)` (ADR 0017 §3.1); the cluster's version gate applies (ADR 0016 §4). Every audit row of a
check names the policy's hash.

```ts
schemaSet('task.steps', {
  version: 4,
  fields: { ws: 'str', task: 'str', state: 'str', tier: 'str', proposer: 'str', updated: 'int' },  // typed, required by policies
  partition: 'ws',
  indexes: [{ name: 'open', fields: ['ws', 'state', 'updated'] }],
  policies: {
    defs:   { same_ws: "row.ws == ctx.ws", person: "ctx.kind == 'person'" },
    read:   "same_ws && (person || ctx.kind == 'service' || (ctx.kind == 'agent' && row.task == ctx.agent.task))",
    insert: "new.ws == ctx.ws && ctx.kind == 'service'",
    update: { using: "same_ws && ctx.kind == 'service'", check: "new.ws == row.ws" },
    delete: "false",
  },
  machine: { /* §5.2: allowed state transitions */ },
});
```

* `row` is the stored record, `new` the record being written; `update` has `using` (which records may be targeted) and
  `check` (what the result must satisfy), as PostgreSQL does. A missing operation means **deny**.
* **Expressions see indexed fields only** (plus `id`, `version`, `expires_at`), never the body: bodies are opaque and
  may be sealed. A field a policy needs must be declared in `fields` with a type; a put with a wrong type or a missing
  required field is refused. This also makes every policy a predicate the indexes can use (§4.4).
* Other kinds of objects:

| object | operations with a policy | what the expression sees |
|---|---|---|
| record collection | `read`, `insert`, `update {using, check}`, `delete` | `row`, `new`, `ctx`, `now` |
| chain (per stream name or prefix, e.g. `audit/`) | `read`, `append`, `verify`, `checkpoint` | the row's columns `at, task, actor, kind` (never `data`), `ctx` |
| key set (ADR 0017 step 2) | `read` (get, first, count, scan), `mark`/`put`, `delete` | the set name, `ctx` (keys are hashes; no per-key fields) |
| counters, cache | per **key prefix with context placeholders**, e.g. `"spend:{ctx.ws}:"`: `read`, `add` / `set`, `delete` | the key, `ctx` |
| schemas, migrations, `sys.*` | system principals only (fixed, not configurable) | — |

### 4.2 The policy mode of a store

`policies: off | audit | enforce` (store option; in cluster mode a committed setting).

* `off` — today's behaviour, no checks.
* `audit` — every check runs and a would-be denial is **counted and logged** (§6), but the call proceeds; the same
  trial mode as the secret guard's `count` (ADR 0015).
* `enforce` — deny by default: a collection, chain, set or prefix **without** a policy is reachable by system
  principals only.

### 4.3 The expression language

* **Syntax:** a subset of CEL (the Common Expression Language Kubernetes uses for validation rules), so it reads
  familiar: literals (`'str'`, integers, `true`, `false`, `null`), `row.f`, `new.f`, `ctx.f`, `now`; `== != < <= > >=`,
  `&& || !`, `in` (membership in a literal list or `ctx.roles` / `ctx.agent.scope`), `startsWith`, `has(row.f)`,
  integer `+ -`, `defs` names. **Not** included: comprehension macros (`all`, `exists`, `map`), regular expressions,
  functions over strings beyond `startsWith`, floats, lookups of other records.
* **Total:** no loops, no recursion (a `defs` name may use only names defined before it), no calls — every expression
  terminates in a number of steps bounded by its size.
* **Typed:** checked at `schemaSet` against `fields` and the principal's shape; a type error refuses the schema.
  Comparisons with `null` (a missing field) are false, so a record without the policy's field is invisible, not
  visible.
* **Bounded:** ≤ 256 nodes per expression, ≤ 64 literal list items, ≤ 32 `defs` (*defaults*); compiled once at
  `schemaSet` / open into a flat array of instructions, evaluated without allocation.
* **Own evaluator**, not a CEL library: about 600–900 lines of Rust (*estimate*) with a fuzzed parser. The subset is
  small, and owning the evaluator is what gives determinism across versions (§4.6) and partial evaluation (§4.4).

### 4.4 How reads use policies

1. **Partial evaluation per call.** At the start of a read the read policy is evaluated with `ctx` (and `now`) known:
   what is left is a **residual** over row fields only. `row.ws == ctx.ws && row.node in ctx.agent.scope` for agent
   `triage` becomes `row.ws == 'hs' && row.node ∈ {…}`.
   * residual `false` → the whole call is `Error::Forbidden { coll, op }` (nothing about any record is revealed);
   * residual `true` → no per-record check at all (a person in their workspace, the common case);
   * otherwise the residual filters records.
2. **Push-down.** Equality and range conjuncts of the residual on an index's leading fields are intersected with the
   query: `listIndex('open', prefix: ['hs', 'running'])` under a residual `row.ws == 'hs'` is unchanged; with a prefix
   `['ops', …]` it is empty without reading a record. `in` on an indexed field becomes several index ranges when the
   list is short (≤ 64), else a per-record check.
3. **Per-record check** of whatever remains, during the scan, before `limit` is applied — so a page of 50 is 50
   visible records, never 50 minus the invisible ones.
4. **Counts and ids** (`count`, `ids`, `list`, `setCount`) count visible records only. A residual not covered by an
   index scans the collection; up to `policyScanLimit` records (default 100 000; dop's largest table, `seen`, has 28 906 rows
   *measured* in the bench copy, and it is a key set, not a record collection) it scans, beyond it
   `Error::PolicyNeedsIndex` tells the developer which index to add.
5. **Search** (BM25, vectors, hybrid, context pack): the residual is a filter applied during the scan (vector search
   already filters during its scan, ADR 0004 §2.2); top-k is taken over visible records. For principals that are not
   system, hits carry rank-derived `score` only, not `bm25` or `cos`: raw scores depend on collection-wide statistics
   (IDF, document lengths) that include invisible records.
6. **Partitions.** A collection with `partition: 'ws'` keeps its text statistics and vector scan **per partition
   value**, so search in one workspace is not influenced by another workspace's documents at all. In embedded dop the
   store is already per workspace (one directory per profile); partitions matter in cluster mode, where one cluster
   holds every workspace.

### 4.5 Leaks we close, and the ones we name

| channel | rule |
|---|---|
| a `get` of an invisible record | returns "absent", exactly like a missing id (same error kind and message) |
| `update` / `delete` by id of an invisible record | `NotFound`, as for a missing id |
| inserts that probe ids | on a policed collection, non-system principals insert with `idFrom` (a sequence) only; a client-chosen id is refused — so an insert cannot test whether an id exists |
| unique keys across tenants | on a partitioned collection every unique key must include the partition field (`schemaSet` refuses one that does not); a conflict can then only be with a record of the same tenant, and the error never carries the holder's id unless the holder is visible |
| transaction conditions | evaluated against the principal's view: a condition on an invisible record sees "absent" — and the write that follows is refused by the policy, with the same error as a missing record |
| change feeds (ADR 0013) | events of records invisible to the subscriber are not delivered; a record that leaves the subscriber's view (an update that moves it out) is delivered as `Gone { id }` with no fields. **Named leak:** the feed's sequence numbers are global, so gaps show another tenant's write rate; per-partition feeds in cluster mode would close it (not in the first release) |
| errors | denial errors name the operation and the collection, never a value, a body or another record's id |
| timing | not padded. A denied record and a visible one take the same path (fetch + check); a forbidden call is faster than an allowed one, which reveals only that the call is forbidden — already said by the error. Index push-down makes a call's time depend on the visible set, not on the whole collection, which removes the largest timing difference |

### 4.6 Writes, sealed values, chains, TTL, determinism

* **Write checks** run at apply time, inside the transaction, in log order: `insert` / `update.check` on the new
  record, `update.using` / `delete` on the stored one, the forced `fromCtx` fields, then the secret guard (ADR 0015),
  then unique keys and conditions. A refused operation refuses the whole transaction (`failed.kind = 'policy'`, with
  the operation's index), like a failed condition today.
* **Determinism in cluster mode:** apply reads only the command (principal, time, operations) and the state at that
  index; the evaluator has no clock, no randomness, no floats and no iteration over hash maps, so every replica makes
  the same decision. The simulation suite (ADR 0016 §9.1) compares a hash of all policy decisions per log index across
  replicas.
* **Sealed values** (ADR 0017 §3.1): policies never see the body; a sealed collection typically has
  `read: "ctx.kind == 'service' && ctx.id == 'dop-core'"`, and `auditReads: 'each'` (§6) so every read of a
  credential envelope is in the chain. The store never holds the key.
* **Chains** are append-only by construction (no update or delete operation exists). `append` policies plus
  `fromCtx: { actor: 'id' }` stop forged actors; `verify` is its own permission (it reads every row's hash, not its
  data), so an auditor can be allowed to verify without reading; `checkpoint` (retention, ADR 0017 §5.1) is for system
  principals and named roles only.
* **TTL:** expired records are invisible before any policy runs; `expires_at` is visible to expressions, so a policy
  can bound what a principal may write: agents may only put short-lived cache entries,
  `check: "new.expires_at != null && new.expires_at <= now + 86400000"`.
* **Rings** (`keepLast`) trim inside the writer's transaction; the trimmed records are deleted as part of the write
  the policy allowed, not as a separate `delete` by the principal.

## 5. Atomic operations instead of procedures

### 5.1 The catalogue

Each is a **transaction operation** (`TxnOp`): it can stand alone or be combined with puts, deletes, chain rows and the
other operations in one `txn` — one log frame embedded, one Raft command in a cluster, all or nothing. Each runs its
policy check as the operation named in the table, takes an **idempotency key**, and writes an **audit row** (§5.3).

| # | operation | does | conditions it checks itself | policy checked as | exists today as |
|---|---|---|---|---|---|
| 1 | `debit(items: [{counter, amount, limit, windowEnd?}])` | adds to several counters, all or none | every counter stays ≤ its limit; fail closed on any error | counter prefix `add` | `counterAdd` with limits (ADR 0004): gains policy, idempotency, audit |
| 2 | `reserve(counter, amount, limit, ttlMs) → {hold}` / `settle(hold, actual)` / `release(hold)` | holds an amount against a limit before the cost is known (a model call), then books the real cost | reserved + spent ≤ limit; a hold that expires is released by command time; `settle` over the hold books the extra only if still ≤ limit, else books up to the limit and reports `over` | counter prefix `add` | new |
| 3 | `claim(key, owner, ttlMs) → {fence} \| {held: owner, until}`, `renew(key, owner, fence, ttlMs)`, `release(key, owner, fence)` | a lease: take a task or step if free | free = absent or expired by command time; renew/release only with the current `(owner, fence)`; the fence is the write sequence (embedded) / Raft index (cluster), monotonic across leaders | collection `update` (on the claim record) | step D design (ADR 0004 §5.5, ADR 0016 §7) |
| 4 | `step(coll, id, from, to, patch?)` | moves a record along its state machine | the record's state is `from`; `from → to` is an allowed transition of the schema's `machine`; the transition's own guard (an expression, §4.3) holds; then the usual `update` policy | collection `update` + the transition guard | new |
| 5 | `cas(coll, id, version, record)` | put if the record is still at `version` | version equal (absent: `version: 0`) | `insert` or `update` | a `txn` condition: gains policy, idempotency, audit |
| 6 | `reserveUnique(coll, uniqueName, key, record, ttlMs?) → {id, first}` | takes a unique key once ("post once", "decision once", a user name) | the key is free (or held by an expired record); a second caller gets `first: false` and the holder's id **only if** the holder is visible to it | `insert` | a put with a unique key: gains the "first" answer, idempotency, audit |
| 7 | `take(bucket, n, {cap, refillPerSec})` | a capped counter as a token bucket (rate quotas) | tokens available after refill by command time ≥ n | counter prefix `add` | dop's `quota` table (mirrored as counters in phase 2) |
| 8 | `once(set, key, ttlMs) → {first}` | the effect ledger: "seen?", "posted once" | absent or expired | key set `mark` | `setMark` (ADR 0017 step 2): gains policy, idempotency, audit |
| 9 | `appendIfHead(stream, expectedHash, row)` | appends to a chain only if its last hash is the expected one | chain head equals `expectedHash` | chain `append` | new (`chainAppend` without the head check) |

**State machines** are declared in the schema, so the allowed transitions are versioned with the data:

```ts
machine: {
  field: 'state',
  initial: ['proposed'],
  transitions: [
    { from: 'proposed', to: 'approved', guard: "'approver-w1' in ctx.roles && ctx.kind == 'person' && row.proposer != ctx.id" },  // W1: never self-approve
    { from: 'proposed', to: 'rejected', guard: "'approver-w1' in ctx.roles && ctx.kind == 'person'" },
    { from: 'approved', to: 'running',  guard: "ctx.kind == 'service'" },
    { from: 'running',  to: ['done', 'failed'], guard: "ctx.kind == 'service'" },
  ],
}
```

With a `machine`, a plain `put` or `cas` may not change `state` (refused, `failed.kind = 'machine'`); only `step` can.

**An approval in dop, as one transaction** (no procedure; the workflow is dop's code, the invariants are the store's):

```ts
asPerson.txn([
  { step: 'task.steps', id: stepId, from: 'proposed', to: 'approved', patch: { approver: me } },
  { put: 'task.approvals', idFrom: 'task.approvals', record: { fields: { ws, task, step: stepId, plan: planVersion, decision: 'approved' }, body } },
  { chain: 'audit', row: { at, task, kind: 'step.approved', data } },          // actor forced from ctx
], [{ coll: 'task.plans', id: planId, version: planVersionSeen }],               // the plan did not change under the approver
{ idem: `approve:${stepId}:${planVersion}:${me}` });
```

Two approvers racing on two pods: one `step` commits; the other's `from` no longer holds and it gets
`failed.kind = 'machine'`. A proposer approving their own step fails the guard on every replica.

### 5.2 Rules for every operation

* **Time** is command time (ADR 0016 §3.1); no operation reads a clock at apply.
* **Results are values, not exceptions**: `{ok, failed?: {index, kind: 'cond' | 'limit' | 'unique' | 'machine' |
  'held' | 'policy' | 'idem-mismatch', message}}`, as `txn` returns today.
* **Size:** ≤ 256 operations per transaction, ≤ 1 MB encoded (*defaults*).

### 5.3 Idempotency and audit

* `txn(ops, conds, { idem })`: the store keeps `{idem → (hash of the operations, result, lsn)}` in a system key set
  `sys.idem` for 24 h (*default*). A retry with the same key returns the first result without applying again — the
  answer to ADR 0016's `Error::Unknown { idempotency_key }` after a timeout. The same key with different operations is
  refused (`idem-mismatch`). Idempotency keys are scoped by principal (`ctx.ws` + `ctx.id`), so one principal cannot
  read another's results by guessing a key. Size: ~100 B a key (*estimate*); at dop's rate (≤ 20 000 operations a day
  per workspace, *estimate*) ≤ 2 MB.
* **Audit:** operations 2, 3, 4, 6 and 9 write one row to the chain `sys.ops` (or to a chain the schema names) in the
  same transaction: principal (kind, id, ws, token kind + id prefix), operation, collection, record id, result,
  idempotency key, the operations' hash — never bodies or amounts' context. Operations 1, 7 and 8 are hot (every model
  call, every polled event) and are **counted** in metrics by default, with a per-schema switch to audit them too. A
  retry answered from `sys.idem` is not audited twice.

### 5.4 Why not stored procedures or WASM

| concern | stored procedures / WASM in the store | the catalogue + logic in the application |
|---|---|---|
| language | a second one (PL/pgSQL-like, or a WASM toolchain) next to TypeScript, with its own tests and reviewers | one: dop's TypeScript; the store's operations are Rust with property tests, written once |
| testing | logic tested inside a database fixture; such applications need a running database for every function test | dop's unit tests with an in-memory or temporary store; the operations' invariants are proven once in `core/tests` |
| determinism under Raft | every replica must produce identical results: no clock, no randomness, no floats, no iteration order, the same engine version on every replica — a WASM engine upgrade during a rolling upgrade is a divergence risk | nine operations with known inputs, behind the command-version gate (ADR 0016 §4) |
| debugging | inside the database: logs and stack traces are the engine's | in dop's process, with its logs; the store returns a value saying which condition failed |
| rolling upgrades | procedure versions must be gated like commands, and old and new versions coexist during a roll | the same gate, for a fixed list that changes rarely |
| security and cost | a sandbox, fuel limits, memory limits, and a place where a slow function stalls the leader's apply loop for every client | bounded operations: each is O(operations × log of the collection) |
| what we gain | one round trip for multi-step logic | in a cluster a transaction is one round trip anyway; `txn` + conditions + the catalogue cover every case in ADR 0017's inventory (§7) |

**The door left open.** Versioned WASM functions are reconsidered only when **all** of these hold: (1) a real case
cannot be expressed as a `txn` of catalogue operations and conditions; (2) it appears in at least three places;
(3) measured round trips for it matter (cluster mode, a hot path). Then the design would be: pure functions
`(principal, inputs, a read-only snapshot view) → TxnOp[]` — the function only **proposes** a transaction, the store
applies it with all policies — no I/O, fuel-limited, registered by content hash inside a migration, enabled by the
command-version gate. Not before.

## 6. Audit and metrics

* **Chain `sys.access`** (per partition in cluster mode: `sys.access/<ws>`), rows with `at, actor = principal id,
  kind, data` where `data` holds: principal kind, ws, token kind and id prefix, operation, collection / stream / set /
  prefix, record id when the principal could see it, reason (`policy`, `forbidden`, `no-principal`,
  `assert-not-allowed`, `machine`, `idem-mismatch`), the policy hash. Never a value or a body.
* **What is recorded:**
  - every **denial** at call level (`Forbidden`, `AssertNotAllowed`, `NoPrincipal`) and every refused write;
  - every **system bypass session** (`store.system(name, reason)` / a system assertion): a row at open (name, reason,
    collections) and a summary row at close and every 60 s (operations per collection);
  - every single bypass call on objects marked `auditBypass: 'each'` (auth tokens, sealed connections) and every read
    of objects marked `auditReads: 'each'`;
  - every policy or principal-map change (also recorded as the migration that made it);
  - in `audit` mode, every **would-be** denial, marked as such.
* **Not recorded per record:** rows filtered out of a read by the residual — that is the policy working, not a
  denial; they are counted.
* **Flood control:** after 10 identical denials (same principal, operation, object, reason) in 60 s, one summary row
  with a count per minute; metrics stay exact.
* **Metrics** (in `stats()` and on the cluster's metrics port): `policy_checks_total{obj,op}`,
  `policy_denied_total{obj,op,reason}`, `policy_filtered_total{obj}`, `policy_bypass_total{principal,obj}`,
  `policy_eval_ns` (histogram), `policy_scan_records_total`, `op_total{op,result}`, `idem_hits_total`.
* **In dop:** a Health row ("Store access: N denials today, M bypass sessions") and the bell for any denial of a
  person or an agent — in a system where the application already checks, a store denial is either a bug or an attack.

## 7. Mapping

### 7.1 dop

| dop area (ADR 0017 inventory) | what it uses | the rule in the store |
|---|---|---|
| knowledge per workspace (`rec.facts`, `rec.learned`, `kn.*`) | `partition: 'ws'` in cluster mode; one store per workspace embedded | persons and dop-core read their workspace; only dop-core writes (proposals are confirmed in dop) |
| agents' tool reads (facts, chunks, context pack, MCP read tools) | agent principal with `scope` = the knowledge nodes granted to the agent / task | `read: "row.ws == ctx.ws && (ctx.kind != 'agent' \|\| row.node in ctx.agent.scope)"`; search filtered during the scan; scores rank-only |
| agent sessions (`agent.session_events`, chain) | agent principal per task | an agent appends and reads only `row.task == ctx.agent.task`; persons of the workspace read all |
| approvals, two-person rule (`task.steps`, `task.approvals`) | `step` on a `machine`, one `txn` with the approval record, the plan's version condition and the audit row | the W1 guard of §5.1: approver role, a person, never the proposer |
| proposals (`cfg.versions`, status `proposed → running`) | `step` | approver roles from dop's Policy, mirrored as principal roles |
| decisions answered once (`people.decisions`) | `step` `open → answered` + `reserveUnique` on `once` | person of the workspace |
| model spend and budgets | `reserve` before a model call, `settle` after; `debit` for direct books | counter prefix `spend:{ctx.ws}:` — a principal touches its workspace's counters only |
| quotas (`quota` token buckets) | `take` | per workspace and caller |
| work claims (`claim.once_step`), credential leases (`claim.leases`) | `claim` / `renew` / `release` with fences; lease revoke as `step active → revoked` | pollers and core services only; agents never claim |
| intake dedup (`seen`, `once_post`, `deny`) | `once` on key sets | the pollers' service principals for their own sources |
| outbox (`outbox.once`) | `reserveUnique` | dop-core |
| audit chain | chain `append` with `fromCtx: { actor: 'id' }` | every principal appends as itself; `verify` for persons with an auditor role |
| sign-in tokens, device sessions (`auth.*`, step 7) | point reads | dop-core service only, `auditBypass: 'each'`; agents and pollers never |
| connections (`cfg.connections`, sealed) | point reads of envelopes | dop-core only, `auditReads: 'each'` |
| telemetry (`tele.*`) | plain puts, rings | pollers / receiver write their own component; persons read |

What stays in dop: the Policy resource itself (who holds which role, tiers, which tools an agent has), the
playbooks, the planning and the step order. The store receives the **result** of those decisions as principals and
checks the invariants; the two must agree, which the `audit`-mode week (§9) checks on live traffic.

### 7.2 The audit-log store for other applications (ADR 0017 §3.2)

* **One server (or one cluster) per jurisdiction.** The store, its Raft peers and its backups stay in the country
  whose law requires it (for example health records under a national data-residency law); no replication or backup across the border.
  Each jurisdiction has its **own CA**: a certificate from another jurisdiction's CA is not in the principal map and
  cannot connect.
* **Tenant** = the customer organisation, `ws` in the principal; tenants are registered on their server (a system
  operation), and the application's certificate may assert only registered tenants.
* **Shape:** one chain per tenant `audit/<tenant>` + an index collection `audit.rows` (`partition: 'ws'`, fields
  `actor, entity, at, seq`, indexes `(ws, actor, at)`, `(ws, entity, at)`), written in one transaction with the chain
  row (`appendIfHead` when the application writes from several processes, plain `append` with one writer).
* **Policies:** `append` by the application's service principal, `actor` from the context (the person the application
  asserts); `read` only within `ctx.ws`; no update or delete exists; `checkpoint` (retention) for the system principal
  with the tenant's signing key; `verify` for an auditor role.
* **Why the store must enforce here:** one server holds many customers' trails; the application is trusted to name the
  person, but not to read another customer's trail by a bug. Partitioned text statistics and per-tenant chains keep
  tenants apart in search and in proofs.

## 8. Performance targets

Baselines are this repository's *measured* numbers (`bench/dop`, the build server, PERFORMANCE.md):

| what | baseline (*measured*) | target with `enforce` |
|---|---|---|
| per-record residual check, 5 conjuncts, an `in` over 100 scope entries (micro-bench) | — | **≤ 0.25 µs p99** per record |
| call setup: partial evaluation + push-down | — | ≤ 1 µs p99 |
| make a principal (`store.as`) with 4 096 scope entries | — | ≤ 50 µs (once per task step) |
| list the facts of a service ×1 / ×10 | 37 / 51 µs p50 (ADR 0004 §3) | ≤ +5% p50, ≤ +10% p99 |
| search top-8 facts + chunks ×1 / ×10, agent scope of 25 nodes | 0.35 / 1.47 ms p50 (phase 1) | ≤ +5% p50, ≤ +10% p99 |
| `seen?` (`once` / `setGet`) | 4.6 / 7.1 µs p50 / p99 (ADR 0017 step 2) | ≤ +0.5 µs |
| runs of a component (ring, 50 records) | 92 / 203 µs p50 / p99 (ADR 0017 §5.1) | ≤ +10% p99 |
| write check per operation (policy + `fromCtx`) | — | ≤ 1 µs |
| approval `txn` (step + approval + chain row), embedded, group commit | to be measured with SQLite's approval path first | p99 ≤ SQLite's p99 |
| atomic operations in a cluster | ADR 0016 §9 | ADR 0016 §9 lines (≤ 10 ms p99 writes) |
| memory: compiled policies | — | ≤ 64 KB per collection |
| idle CPU | 0 ms / 60 s (*measured*, step 0) | unchanged: no timer, holds and leases expire by command time |

## 9. Test plan

* **Language:** the parser under cargo-fuzz (no panic, no unbounded time); the type checker refuses ill-typed and
  over-size expressions; a property test that **partial evaluation is exact**: for random expressions, principals and
  records, `eval(expr, ctx, row) == eval(residual(expr, ctx), row)`.
* **Enforcement model test** (proptest, through compaction and reopen, as step 0's tests): random principals,
  policies, records and calls (`get`, `list`, `listIndex`, `count`, `ids`, `search`, feeds, `txn` with conditions)
  against a reference that filters every record naively; results equal; **no invisible id in any output**, error, or
  `failed` message.
* **Leak tests:** invisible vs missing give identical errors for get, update, delete and conditions; a unique key
  without the partition field is refused on a partitioned collection; scores hidden for non-system principals; the
  feed delivers `Gone` and nothing else for records leaving the view.
* **Atomic operations:** each against a model with 8 threads (embedded) and SIGKILL at each commit point (as
  `core/tests/txn.rs`); idempotency: a retry after a kill returns the first result; `claim` never two holders and no
  write with a stale fence; `debit` / `reserve` never above the limit; `step` never outside the machine.
* **Cluster:** the ADR 0016 §9.1 simulation and chaos runs extended with racing approvals, claims and debits
  (Porcupine on claims and counters), and a per-index hash of policy decisions equal on every replica.
* **dop:** the `audit` mode on a copy of live data and then live for **7 days**: 0 would-be denials of legitimate
  traffic (each one reviewed: a dop bug or a policy bug, fixed with a test), before `enforce`.
* **Benches:** `bench/dop/policy.js` runs the existing workloads with `off`, `audit` and `enforce`; the §8 lines are
  the pass lines.

## 10. Rollout

| phase | what | when (*estimate*) | size |
|---|---|---|---|
| A | expression language, principals, `as` / `system` handles, read and write policies, `sys.access`, modes `off` / `audit`; embedded only | Jan 2027, after phase 3 steps 2–3 | 2–3 weeks |
| B | dop passes principals at its store adapter (agent tools, MCP, pollers, people) and runs `audit` live; then `enforce` for agent-facing reads (knowledge, sessions) — defense in depth before the cluster | Feb 2027 | 1 week in dop + 7 days of `audit` |
| C | the catalogue of §5 (claim, step, cas, reserveUnique, reserve/settle, take, once, appendIfHead) with idempotency — **before** ADR 0017 step 5, so tasks, steps and approvals move straight into state machines | Feb 2027 | ~2 weeks (debit, once, the conditions exist) |
| D | cluster mode (ADR 0016): principal map over mTLS, assertions, write checks at apply, partitions, per-replica decision hashes in the simulation; `enforce` for every dop collection | Feb–Mar 2027, with ADR 0016 | ~1 week on top of ADR 0016 |
| E | the audit-log server for other applications, per jurisdiction | only after a decision (open question 3) | — |

## 11. Risks

* **Two layers drift** (dop's Policy and the store's policies). Mitigated by keeping store policies coarse — tenant,
  agent scope, service identity, the W1 guard — and the `audit` week before `enforce`.
* **Locking dop out of its own data** with a wrong policy. `audit` mode first; system principals for recovery; the
  read-only CLI (ADR 0005) still opens the files (an operator with the files has the data: policies do not protect
  against file access — sealed values and disk encryption do).
* **Unindexed residuals** make reads slow: `PolicyNeedsIndex` past the scan limit, the bench lines in §8.
* **False confidence in embedded mode:** in-process code can bypass (§3.2); said in the docs and in Health.
* **The catalogue grows into a procedure language one operation at a time.** A new operation needs an ADR amendment
  with the cases it serves, the same as §5.4's door.

## 12. Not doing

* Stored procedures, triggers, user-defined functions, a SQL layer (gone with ADR 0018).
* A PostgREST-like API for browsers or other untrusted clients.
* Lookups of other records inside policies (first release; open question 7).
* Column-level rules beyond sealed values: bodies are opaque; masking for display stays in the application and the
  CLI.
* Per-partition change-feed sequences (named leak in §4.5).

## 13. Open questions

1. **Policy syntax:** a subset of CEL (reads like Kubernetes validation rules; recommended) or our own smaller syntax?
2. **Embedded first:** switch dop's embedded store to `audit` mode in January–February (phases A–B), before the
   cluster, as defense in depth? Recommended: yes; `enforce` only for agent-facing reads until the cluster.
3. **The audit-log store for other applications:** still wanted in 2027, and which jurisdiction first? It decides
   whether signed principal assertions (§3.2) are needed in the first cluster release.
4. **Bypass audit granularity:** a row per bypass session plus a summary every 60 s (proposed), with every call only
   for auth and credentials — or every call everywhere (larger chain: a full copy of `seen` is ~29 000 rows)?
5. **Denial alerts:** the bell on every denial of a person or agent (proposed), or a daily digest?
6. **Idempotency window** of 24 h (proposed): enough for dop's retries and the receiver's redeliveries?
7. **Cross-record rules:** is there a rule like "the approver must belong to the task's team" that cannot be written
   as a role in the principal or a field on the record? If yes, a bounded one-level `lookup(unique key)` in
   expressions is the smallest addition; without a case, it stays out.
