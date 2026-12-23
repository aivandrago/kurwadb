# ADR 0008: Episodic task memory — "how did similar tasks go?"

* **Status:** proposed (2026-12-22); build after [ADR 0007](0007-semantic-answer-cache.md)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 (records, vectors), [ADR 0006](0006-context-pack.md) (episodes are a pack source),
  [ADR 0010](0010-temporal-facts.md) (retention), [ADR 0015](0015-secret-guard.md) (write-time guard).

## 1. Context

dop keeps two kinds of memory about work today:

* **Facts** — short, confirmed by a person, on a node of the knowledge tree (321 live, measured 2026-12-22). The learn
  step (`knowledge-learn.ts`) turns finished work into *proposed* facts and learned nodes/edges, within its own daily
  budget; a person confirms them.
* **The audit chain** — every step, tool call, ask, approval and model call of every task (~1 200 rows a day,
  measured 2026-12-20), plus spend per task (`spend:task:<task>` counters).

Neither answers the question an agent most often needs before it starts: *"the last time someone did something like
this on this service, what was done, did it work, and what did it cost?"* Facts are deliberately general ("billing is
deployed by Argo CD"); the audit is complete but unindexed and too big for a prompt. A task that failed because of a
change window, or succeeded after a rollback, leaves nothing an agent can find, unless a person writes a fact.

Size: dop had 14 tasks on 2026-12-20; at ~1–10 tasks a day an install has hundreds to a few thousand episodes a year
(estimate). Small N again: a flat vector scan over 5 000 episodes is ~2.5 ms at the measured < 0.5 µs a vector.

## 2. Decision

A collection of **episodes**: one compact, redacted record per finished task (and per failed or cancelled one), with a
vector of its problem and actions, retrievable as "similar past tasks" and packable into the context (ADR 0006).

### 2.1 The episode record

| field | indexed | what |
|---|---|---|
| `id` | — | the task's numeric id |
| `ws`, `node`, `service`, `playbook`, `kind` | yes | where and what kind of work |
| `outcome` | yes | `done` / `failed` / `cancelled` / `rolled-back` |
| `success` | yes | 0 / 1 (a person's verdict when given, else the task's end state) |
| `started`, `ended` | yes (int) | ms |
| `cost_micro_usd`, `tokens`, `turns`, `steps`, `asks`, `approvals` | int | from spend counters and the audit |
| text part 1 (weight 2) | BM25 | **problem**: the ticket title and a one-paragraph summary |
| text part 2 (weight 1) | BM25 | **actions**: the step names and the tools used, in order, with their result class (ok / error / refused), never their output |
| text part 3 (weight 1) | BM25 | **lesson**: one or two sentences ("failed: the change window was closed; next time ask first") |
| vector | — | embedding of problem + actions |
| body | — | canonical JSON of the above plus `cited` (fact and chunk ids the task cited) and `audit: [first_seq, last_seq]` — a pointer, not a copy |

Target size: ≤ 2 KB of text a record (*target*), so an episode costs ~500 tokens at most and the pack gives it a budget
share (default 15% of the context).

### 2.2 How episodes are written

* **By code, at task end**, from what dop already has: the ticket, the step list, tool-call result classes from the
  audit, spend counters, the outcome. No model is needed for the record to exist.
* **The summary and the lesson** come from the learn step's model call that already runs over finished work (it
  writes proposed facts today; it writes the episode's two short texts in the same call, within the same learn
  budget). Without a model the problem is the ticket title and the lesson is empty.
* **Episodes are not facts.** They are never confirmed or edited as truth; they are shown as "past task #25 on
  billing (failed, 3 days ago, $0.41): …". A lesson a person agrees with can be turned into a fact with one click
  (the existing propose → confirm flow).

### 2.3 Privacy and secrets

* Written through the store's secret guard (ADR 0015) in `refuse` mode; dop's redactor runs before, so a refused
  episode is a bug report, not a lost task (the task's audit is complete either way).
* **Never stored**: tool output, log lines, diffs, command arguments beyond the tool name and its target resource,
  people's messages (only that an ask was asked and answered), personal data.
* Workspace-scoped like facts: a pack never reads another workspace's episodes.
* A deleted task deletes its episode (a `delete` on the record, which ADR 0007's dependency invalidation follows).

### 2.4 Retention

* Default 365 days (`valid_to` of ADR 0010 set at write; an expired episode stops being returned and is removed at the
  next compaction). Configurable per workspace; 0 turns episodes off.
* Counts per node and playbook (successes, failures, median cost) survive deletion as counters, so "billing deploys
  failed 3 of 12 times this year" stays true after the texts are gone.

### 2.5 API sketch

No new primitive is required for storage: episodes are records (`rec.episodes`). Two helpers are added:

```rust
impl Store {
    /// Similar past episodes: hybrid search restricted by filters, ranked by fused rank × recency decay × success
    /// weight; returns at most `k`.
    pub fn similar_episodes(&self, coll: &str, text: &str, filters: &[Filter], k: usize,
                            half_life_days: f32) -> Result<Vec<Hit>, Error>;
}
```

```ts
store.put('rec.episodes', { id: task.id, body, fields: { ws, node, service, playbook, outcome, success, ended },
                            text: [{ weight: 2, text: problem }, { weight: 1, text: actions }, { weight: 1, text: lesson }],
                            embed: true });
const past = store.similarEpisodes('rec.episodes', ticketText, { filters: { ws, service }, k: 3, halfLifeDays: 90 });
// or as a source of store.pack(...): { coll: 'rec.episodes', kind: 'episode', text: true, vector: true, share: 0.15, k: 5 }
```

Failures are **not** ranked down: a failed similar task is the most useful one to see. The success field is shown,
not used to hide.

### 2.6 On-disk impact

None beyond records: one more collection. At 5 000 episodes × 2 KB ≈ 10 MB of bodies and text, held in memory
(phase-1 model), plus 1.3 MB of int8 vectors (*estimate*). That is above the memory goal at ×10 if texts stay in RAM;
so episodes are stored `indexOnly` for parts 2–3 when ADR 0009's on-disk segments exist, and the record count is
capped (default 5 000 a workspace, oldest first) until then.

## 3. How dop uses it

* Task end hook (where the learn step already picks up finished work) writes the episode.
* `assembleKnowledge` (via `pack`) gets the source `episodes`; the line format is new: `[E25] billing · deploy ·
  failed · 3 days ago · $0.41 — problem … — lesson …`.
* Agent tool `search_knowledge` gets `where: "past tasks"`.
* "Before I start" (`task-knowledge.ts`) may show the two most similar past tasks to the person approving the start.
* Flag `DOP_EPISODES=off|write|on`: `write` builds the collection without showing it (a week), `on` adds it to packs.

## 4. Measurement plan (pass/fail)

| what | how | pass |
|---|---|---|
| write cost | p50 of writing an episode at task end, with the guard | ≤ 1 ms (*target*) |
| retrieval | p50 `similar_episodes` at 5 000 episodes | ≤ 3 ms (*target*) |
| privacy | the guard and a scan of every episode for the redactor's patterns and for tool output shapes (stack traces, JSON blobs > 200 characters) | 0 hits on live data after the `write` week |
| usefulness | paired comparison once ≥ 100 episodes exist: tasks of the same playbook alternate with and without episodes in the pack, ≥ 30 pairs | median turns or cost per task down ≥ 10%, and failure rate not higher; otherwise episodes stay `write` (shown to people only) |
| context share | tokens spent on episodes | ≤ the configured share in 100% of packs |

The usefulness line cannot be checked on this install before it has enough tasks; until then episodes ship as
`write` plus the people-facing view, and the decision to add them to agent contexts is taken on the numbers.

## 5. Risks

* **Copying a bad plan.** An agent may repeat what a past task did, including its mistake. The line shows the outcome
  and the lesson first; failed episodes say "failed" before anything else.
* **Leakage across tasks.** Mitigated by §2.3 (no outputs, guard, workspace scope).
* **Growth.** Capped (§2.6) and expired (§2.4).

## 6. Rollout order

1. dop: the episode builder from audit + counters (code only), `write` mode.
2. Learn-step summary and lesson in the same call.
3. `similar_episodes` + pack source.
4. Paired comparison; `on` per playbook if it passes.

## 7. Not doing

* Storing transcripts, tool outputs or diffs ("full replay" belongs to the audit chain, which has it).
* Automatic facts from episodes: a person confirms facts, as today.
* Cross-workspace or cross-install episode sharing.
