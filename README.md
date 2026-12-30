# pgmem

An in-memory, Postgres-wire-compatible database for tests. **Fidelity over performance.**

pgmem speaks the PostgreSQL frontend/backend protocol, so any Postgres client connects to it
unmodified — tokio-postgres, sqlx, Go's pgx, JDBC, psql. Each server is an isolated database that
boots in milliseconds, lives in memory, and disappears when dropped. Its goal is to behave like
real PostgreSQL wherever a test can observe the difference: result types and formats, SQLSTATE
error codes and messages, transaction semantics, constraint enforcement.

Starting a server, connecting and getting the answer to a first query takes 2.6 ms in a new process, and
0.6 ms (median) for the servers after it. Measured 2026-12-27 on a 4-vCPU cloud VM (Intel Xeon 2.30 GHz,
Linux) with `cargo bench -p pgmem`; the other cases are in [DESIGN.md](DESIGN.md#benchmarks).

> This repository started as **pgmem-go** (Go). It now holds the Rust rewrite, which ports every
> pgmem-go test ([PARITY.md](PARITY.md)); the Go implementation has been removed. The Go
> [`examples/`](examples/) remain as sqlc + pgx suites running against the Rust server.

## Install

```bash
cargo add --dev pgmem          # library, for Rust tests
cargo binstall pgmem           # the `pgmem` server binary, prebuilt (or: cargo install pgmem)
```

Prebuilt binaries for Linux (glibc and static musl), macOS and Windows are attached to each
[GitHub release](https://github.com/tinkworks/pgmem/releases).

## Use it from Rust tests

```rust
let server = pgmem::Server::start()?;            // free localhost port, isolated database
let mut client = postgres::Client::connect(&server.conninfo(), postgres::NoTls)?;
client.batch_execute("CREATE TABLE users (id serial PRIMARY KEY, email text UNIQUE NOT NULL)")?;
let row = client.query_one("INSERT INTO users (email) VALUES ($1) RETURNING id", &[&"a@example.com"])?;
let id: i32 = row.get(0);
// server.dsn() is a postgres:// URL for sqlx and other clients.
```

Test helpers: `Server::set_now(Some(t))` pins `now()` / `CURRENT_TIMESTAMP`; `Server::seed(table,
rows)` loads rows without SQL; `Server::fork()` starts a second server on an independent copy of
the first one's committed data.

## Embedding

`pgmem::Embedded` runs the database in-process, without the wire protocol. With
`pgmem = { version = "...", default-features = false }` it builds without tokio (the `server`
feature adds `Server` and the binary).

```rust
let base = pgmem::Embedded::new();
let mut session = base.session();
// Simple-query semantics: one implicit transaction, rolled back if any statement fails.
for result in session.execute_batch("CREATE TABLE t (id serial, v text); INSERT INTO t (v) VALUES ('a')") {
    result?;                                     // pgmem::DbError: code (SQLSTATE), message, detail, hint
}
let out = session.query("SELECT id, v FROM t")?; // columns (name, type OID) and rows as Postgres text
assert_eq!(out.rows, vec![vec![Some("1".to_owned()), Some("a".to_owned())]]);

let trial = base.fork();                         // cheap copy of the committed state, sequences included
```

`COPY ... TO '<path>'` and `COPY ... FROM '<path>'` reach the host's files with the rights of your
process. Before you run SQL you don't trust, call `base.refuse_file_access()`: both then fail with
`42501` for every role, also in forks, and SQL cannot turn it off.

`pgmem::to_pg_text(&value)` renders a value in Postgres text output form.

### Features pgmem enables on shared crates

Cargo features are additive across a consumer's whole dependency graph, so a feature pgmem turns
on in a crate your program also uses changes that crate for your whole program.

- `serde_json`: none. pgmem does not depend on it; jsonb values, their exact numbers and their key
  order live in pgmem's own JSON tree, so your `serde_json::Number` and `Map` behave as without
  pgmem (`1e300` still equals `json!(1e300)`). The old `jsonb-fidelity` feature is a no-op.
  `scripts/check-serde-json-features.sh` and the `clients/serde-json` consumer crate check this in CI.
- `jiff`: `std`, `tzdb-bundle-always` and `tz-fat` (the bundled time zone database).
- `tokio` (only with the default `server` feature): `rt-multi-thread`, `macros`, `net`, `io-util`,
  `time`, `sync`. Use `default-features = false` to leave it out.
- `icu_collator`: `compiled_data` (Unicode's collation tables, for `COLLATE`), which turns it on in
  `icu_normalizer` and other `icu_*` crates too. `icu_locale_core`: none.
- `regex`: `std`, `unicode-perl`, `unicode-case`. `uuid`, `getrandom`, `num-*` and `sqlparser`: `std`
  only; `blowfish`: `bcrypt`; `md-5` and `sha2`: none.

## Use it from any language

```bash
cargo run --release -p pgmem -- --port 5432  # prints the DSN, serves until interrupted
                                                # --port 0 picks a free port; --now pins now()
psql "postgres://pgmem@127.0.0.1:5432/pgmem?sslmode=disable"
```

## What works

SELECT with joins (inner/left/right/full/cross, USING, NATURAL, LATERAL), subqueries (scalar,
IN/EXISTS/ANY/ALL, correlated), CTEs (including recursive), set operations, DISTINCT ON, GROUP BY
with Postgres' functional-dependency rule, aggregates (DISTINCT, FILTER, ORDER BY), window functions
with frames; INSERT/UPDATE/DELETE with RETURNING, ON CONFLICT, UPDATE ... FROM, DELETE ... USING;
DDL (tables, views, indexes, sequences, ALTER TABLE) — transactional, like Postgres; constraints
(NOT NULL, CHECK, PRIMARY KEY, UNIQUE and unique indexes, FOREIGN KEY with actions, generated and
identity columns); transactions with savepoints and isolation levels; types `bool`, `int2/4/8`,
`float4/8`, `numeric`, `text`/`varchar(n)`, `bytea`, `uuid`, `date`, `time`, `timetz`,
`timestamp`, `timestamptz`, `interval`, `jsonb` and arrays, with binary and text wire formats; a
large builtin function library. Details: [PROGRESS.md](PROGRESS.md). Conformance against PostgreSQL 18: [CONFORMANCE.md](CONFORMANCE.md).
Architecture: [DESIGN.md](DESIGN.md).

## Development

See [AGENTS.md](AGENTS.md). Integration tests run against pgmem by default; set
`PGMEM_TEST_DSN="host=... port=... user=..."` to run the same tests against real PostgreSQL.

## License

Licensed under the [Functional Source License, Version 1.1, ALv2 Future License](LICENSE-FSL.md)
(FSL-1.1-ALv2): the source is available, you may use it for anything except a competing service, and
each version becomes Apache-2.0 two years after its release. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this project by you is licensed the same way.
Versions already on crates.io (0.1.0 to 0.2.2) keep their MIT license.
