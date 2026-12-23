# ADR 0018: Remove the PostgreSQL, MongoDB, MySQL and SQL Server frontends

* **Status:** accepted (decision, 2026-12-23: the connectors for PostgreSQL, MongoDB, MySQL and MS SQL are not
  needed any more)
* **Date:** 2026-12-23
* **Supersedes:** in [ADR 0004](0004-kurwadb-for-dop.md), the "Nothing is deleted" bullet, for these four frontends
  only. The rest of the Elixir edition (cluster, HTTP gateway, Redis protocol, 9P, dashboard) stays as ADR 0004 left it.
  The PostgreSQL, MySQL, MongoDB and SQL Server parts of [ADR 0002](0002-valued-sets.md) (§6.3, steps 7 and 9) have
  nothing left to extend.

## Context

ADR 0004 made the embedded store the maintained edition and kept the Elixir server, frontends included, "not
maintained for dop". Nothing uses the four database wire protocols: dop loads the embedded store as a Node addon, the
store's own clients speak RESP, and no deployment turns the protocols on. Kept, they are the largest part of the Elixir
code and of its tests, and every change to the core has to keep them compiling and passing.

## Decision

Remove from `main`:

* `Kurwa.Pg`, `Kurwa.Mysql`, `Kurwa.Mongo`, `Kurwa.Mssql` and what only they used: the SQL layer (`Kurwa.Sql`: lexer,
  parser, executor, T-SQL procedural), stored procedures (`Kurwa.Procedures`, `procedures_dir`, the `.sql` examples),
  `Kurwa.Re`, the SSMS recording (`priv/mssql`, `deploy/tds_*.py`, `deploy/ssms_fixture.py`);
* their settings and environment variables (`start_pg`, `pg_*`, `start_mysql`, `mysql_port`, `start_mongo`,
  `mongo_port`, `start_mssql`, `mssql_*`, `procedures_dir`), their ports in the image and in `deploy/`, their rows in the
  dashboard and in `/info`;
* their tests, test clients, driver checks and benchmarks.

Kept: the cluster, the HTTP gateway, the Redis protocol, 9P, the dashboard, the clients (`clients/js`, `clients/go`,
which speak RESP), the embedded store (`core/`, `bindings/node`, `cli/`).

## Consequences

* The removed code and its measurements stay in git history and in tag `v0.18.0`.
* `INSERT ... ON CONFLICT DO NOTHING` is gone with SQL; the single-winner add (`Kurwa.add_new/2`) stays, through
  `SET NX` over RESP and the HTTP API.
* The `auth_token` is the bearer token for HTTP and the Redis `AUTH` password; there is no "any user name" login any more.
