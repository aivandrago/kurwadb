# Handoff

Where kurwadb stands and what is next, for whoever picks it up. State as of
2026-10-12, release **0.18.0** (tag `v0.18.0`).

## What is there

* **Core**: a key-only distributed set - Lamport-stamped LWW records,
  consistent-hash ring, quorum reads and writes (`n=3 r=2 w=2` by default),
  hinted handoff, anti-entropy, two engines (ETS, LSM with a Rust Bloom
  filter). Since 0.18.0 a read asks r replicas, this node first, and the rest
  only after `read_hedge_ms`; `KURWA_READ_FANOUT=all` restores asking all n.
* **Frontends**: HTTP, 9P, Redis (RESP2/3). The PostgreSQL, MySQL, MongoDB
  and SQL Server frontends (with the SQL layer, stored procedures and the SSMS
  recording) were removed after 0.18.0; they are in tag `v0.18.0`.
* **Dashboard**: `/dashboard` on every node, fed by `Kurwa.Metrics`
  (per-request counters, sampled once a second). `docs/dashboard.html` is the
  same page on simulated data, built by `scripts/build_demo_dashboard.py`.
* **Clients**: `clients/js` (no dependencies) and `clients/go` (standard
  library only): discovery with `KURWA.NODES`, the ring with `KURWA.RING`,
  each key routed to a replica, failover. `clients/ring_fixture.json` is what
  both check their placement against.
* **Deployment**: `Dockerfile` (the `test` target runs the suite on both
  engines), `deploy/docker-compose.yml` - three published nodes plus an
  optional `demo` load generator; `deploy/smoke.sh HOST` runs the driver
  check over the network.

## How to work on it

```sh
export PATH=$HOME/.cargo/bin:/opt/homebrew/bin:$PATH   # without cargo the NIF is silently skipped
mix test                                                # 285 tests
KURWA_TEST_ENGINE=lsm mix test                          # the same suite on the LSM engine
mix test --only cluster                                 # 21 tests against three real nodes
```

* Change settings at runtime with `Kurwa.Config.put/2` and `delete/1`, never
  `Application.put_env/3`: settings are cached in `:persistent_term`.
* Since OTP 28 a `~r` literal recompiles on every use: keep regexes off
  request paths, or compile them once into `:persistent_term`.
* The performance rule: a release slower than the previous one is broken.
  Compare against the previous release in a `git worktree`, alternating the
  two, medians - see "What 0.17.0 changed" in PERFORMANCE.md for how.

## Open

* **Named sets over RESP** have no TTL and no atomic add-new, so the clients
  answer those with `UNSUPPORTED`; a server command would close it.
* **Clients** are not published to npm or as a tagged Go module, and have no
  TLS; there is no TLS between nodes either.
* GitHub milestones cannot be created from this setup (pushes go through a
  deploy key); releases are marked by annotated tags.

## Next, in the order they pay

1. RESP commands for named-set TTL and add-new, then clients without `UNSUPPORTED`.
2. Publish the clients.
3. TLS between nodes.
