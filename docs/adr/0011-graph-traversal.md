# ADR 0011: Graph traversal — subtree, neighbours and their facts in one call

* **Status:** proposed (2026-12-22)
* **Date:** 2026-12-22
* **Builds on:** ADR 0004 (records with indexed fields); used by [ADR 0006](0006-context-pack.md) as the pack's scope.

## 1. Context

dop's knowledge is a tree with links:

* **The tree**: company → department → team → service → repo / env / cloud account, from the catalogue (Workspace,
  Team and Service resources) plus learned nodes (`host:…`, `cluster:…`, `runner:…`); 25 nodes on 2026-12-20, 61
  learned items on 2026-12-22 (measured).
* **Links**: a Service's `dependsOn`, and learned edges with a relation (`calls`, `runs-on`, `cert-on`,
  `ci-runner`, …).

`KnowledgeTree` (`packages/core/src/knowledge.ts`) rebuilds this in TypeScript from the catalogue and the learned items,
and `scopesOf` computes per task: `own` (the service's subtree), `ancestors` (the path up), `deps` (subtrees of
`dependsOn` services and of one-hop learned edges, minus `own`), the task node. Then every query names its node list
explicitly (`nodes: [...]`). The store sees flat lists of node ids and cannot answer "facts within two hops of
billing" by itself; each new kind of scope is new TypeScript.

The graph is tiny (tens to hundreds of nodes, hundreds of edges at ×10, *estimate*), so this is not a performance
problem today; it is a **shape** problem: a context pack (ADR 0006), a change feed filter (ADR 0013, "tell me when a
fact near my service changes") and an episode filter (ADR 0008) all need the same scope, computed the same way.

## 2. Decision

Store the graph as records and give the store one traversal call whose result is a **scope** (nodes with their
distance class and path), usable directly as the scope of `pack`, `search` filters and change-feed filters.

### 2.1 Model

* **Nodes**: a collection (dop: `rec.nodes`) with `id` (numeric), field `key` (the node id string, e.g.
  `service:billing`), `kind`, `parent` (key), body = the node's JSON. Catalogue nodes are written by dop when the
  catalogue changes; learned nodes are the learned items it already mirrors.
* **Edges**: a collection (`rec.edges`) with fields `src`, `dst` (keys), `rel`, `status`, `confidence`; both `src`
  and `dst` indexed, so neighbours both ways are an index range.
* Parent links are edges of the reserved relation `parent` (derived from the node's `parent` field at put time; no
  separate write).

### 2.2 Traversal

```rust
pub struct TraverseQuery {
    pub nodes_coll: String, pub edges_coll: String,
    pub start: Vec<String>,          // node keys
    pub down: u8,                    // depth along parent edges, downwards (subtree): 255 = all
    pub up: bool,                    // the ancestors' path
    pub follow: Vec<String>,         // relations to follow outwards (e.g. "depends_on", "calls", "runs-on")
    pub hops: u8,                    // how many hops along `follow` (dop today: 1)
    pub expand_followed: bool,       // include the subtree of each node reached by `follow` (dop's deps do)
    pub edge_filter: Vec<Filter>,    // e.g. status = confirmed
    pub max_nodes: usize,            // a guard (default 10 000)
}
pub struct ScopeNode { pub key: String, pub class: Class /* Own | Ancestor | Dependency */, pub dist: u8,
                       pub via: Option<(String, String)> /* (relation, from) */ }
impl Store {
    pub fn traverse(&self, q: &TraverseQuery) -> Result<Vec<ScopeNode>, Error>;
    /// The scope and, per node, the records of `coll` on it matching `filters` — "subtree + neighbours + facts".
    pub fn neighbourhood(&self, q: &TraverseQuery, coll: &str, node_field: &str, filters: &[Filter], limit_per_node: usize)
        -> Result<Vec<(ScopeNode, Vec<u64>)>, Error>;
}
```

* Breadth-first over in-memory adjacency built from the edge indexes at open and kept up to date on put/delete
  (adjacency is derived, not persisted: the edge records are the truth).
* Classes are assigned in dop's order: a node in the start's subtree is `Own`, on the path up `Ancestor`, reached by
  `follow` (and its subtree) `Dependency`; a node reachable two ways takes the closer class (Own < Ancestor <
  Dependency), as `scopesOf` filters `deps` by `own` today.
* Cycles are safe (visited set); `max_nodes` bounds a runaway graph.
* `as_of` (ADR 0010) applies to edges when the edge collection is temporal.

Node:

```ts
const scope = store.traverse({ start: ['service:billing'], down: 255, up: true, follow: ['depends_on', 'calls'], hops: 1, expandFollowed: true });
const near = store.neighbourhood({ start: ['service:billing'], down: 1, up: false, follow: ['runs-on'], hops: 1 },
                                 'rec.facts', 'node', { status: 'confirmed' }, 20);
store.pack({ ..., scope: { traverse: { start: ['service:billing'], down: 255, up: true, follow: ['depends_on'], hops: 1 } } });
```

### 2.3 On-disk impact

None: nodes and edges are records; adjacency is rebuilt at open (microseconds at hundreds of edges; ≤ 10 ms at
100 000 edges, *target*).

## 3. How dop uses it

* dop writes `rec.nodes` / `rec.edges` from the catalogue on load and change, and from learned items (which phase 2
  already mirrors as `rec.learned`: edges become `rec.edges` rows with `status`).
* `scopesOf` becomes a `traverse` call with the agent's `spec.memory.read` mapped to the flags (no service → `down 0`;
  no ancestors → `up false`; no dependencies → `follow []`); the named units (`org:<name>`, …) stay a filter after it.
* During a release both run and are compared (shadow, like ADR 0004 §5.4); the switch when a week shows no
  difference.
* New questions become one call: "facts on hosts billing runs on" = `neighbourhood(start billing, follow runs-on)`.

## 4. Measurement plan (pass/fail)

| what | pass |
|---|---|
| equivalence | `traverse` gives exactly `scopesOf`'s own / ancestors / deps sets for every service and every `memory.read` combination on a copy of live data and on the bench tree (100%) |
| p50 `traverse` for a service, ×10 | ≤ 50 µs (*target*; `scopesOf` measured first in the same script) |
| p50 `neighbourhood` with facts, ×10 | ≤ 200 µs (*target*) |
| open time added by adjacency, ×100 (10 000 edges) | ≤ 5 ms |
| cycle and fan-out guard | property test: random graphs with cycles terminate; `max_nodes` is honoured |

## 5. Risks

* **Two sources of the tree.** The catalogue stays dop's truth for configured nodes; the store's copy is written from
  it and checked in shadow. A missed catalogue change would narrow a scope — shown in Health as a difference.
* **Learned edges with low confidence** widen scopes; the edge filter (status confirmed, confidence ≥ x) is part of the
  query, as dop's learned edges are filtered today.

## 6. Rollout order

1. Edge/node collections and `traverse` in core; equivalence test harness against `scopesOf`.
2. dop writes nodes and edges; shadow comparison.
3. `pack` scope by traversal (ADR 0006); change-feed filters by scope (ADR 0013).

## 7. Not doing

* A graph query language (Cypher, Gremlin, SPARQL) or shortest paths, centrality, community detection.
* A separate graph engine or storage format; graphs at this size are indexes over records.
* Weighted traversal by edge confidence (edges are filtered, not weighted, in the first version).
