# pgmem

An in-memory, Postgres-wire-compatible database for tests, written in Rust. **Fidelity over
performance**: when pgmem and real PostgreSQL disagree, pgmem is wrong.

pgmem began as pgmem-go; the Go implementation was removed once every Go test had a Rust port
(see PARITY.md). `examples/` is a Go module of sqlc + pgx suites that run against the Rust
`pgmem` binary as a client-compatibility check (CI job `pgx-examples`).

## Working rules

- New dependencies go in root `[workspace.dependencies]` with `default-features = false` and only
  the features used; crates reference them with `{ workspace = true }`.
- One version of every crate (`deny.toml`, enforced by the CI `policy` job). Pure Rust only: no C
  toolchain, no OpenSSL.
- Every behaviour is checked against real PostgreSQL: integration tests run against pgmem by
  default and against real Postgres when `PGMEM_TEST_DSN` is set (CI job `postgres-fidelity`).
  A test that passes on pgmem but fails on Postgres is a bug in the test.
- Error codes and messages follow Postgres (SQLSTATE + wording); clients match on them.
- Integration tests live in one binary: `crates/pgmem/tests/it/` (one module per area). Unit tests
  stay in-module. Doctests are disabled.
- Time goes through the server `Clock` (`Server::set_now`), never `SystemTime::now()` in engine code.
- The SQL conformance corpus (`conformance/<area>/*.slt`, format in
  `crates/pgmem-conformance/src/corpus.rs`) is the feature-completeness measure. Expected results
  are recorded from PostgreSQL 18 (`--dsn ... --record`), never written by hand, and every record
  must pass on Postgres (CI `postgres-fidelity`). pgmem's failures are listed in
  `conformance/known_failures.txt`; CI job `conformance` fails on any change to that set, so after
  fixing something run `cargo run -p pgmem-conformance -- --update` and commit the result
  (it also regenerates CONFORMANCE.md).
- Generated statements (`crates/pgmem-conformance/src/generate.rs`, `--generate`) must get the same
  answer from pgmem and PostgreSQL 18. `conformance/known_differences.txt` lists the bugs already
  found, each with its issue; CI `postgres-fidelity` fails on a difference it doesn't cover and on an
  entry that no longer differs: delete the entry with the fix. A statement PostgreSQL gives no single
  right answer (row order, plan-dependent errors) is a bug in the generator. The nightly `Generated SQL`
  workflow runs a random seed.
- No input may abort the process: `--fuzz` (`crates/pgmem-conformance/src/fuzz.rs`) sends mutated input to
  the wire protocol, the parser and `execute_batch`; CI `conformance` runs a fixed seed, and the `Fuzz`
  workflow, started by hand, a random one. Fix what it finds with a named regression test, and add the
  statement to `fuzz/` (each file there is run as it is, then mutated).
- `parity/go_tests.tsv` maps every pgmem-go test to its Rust port; `scripts/parity.py check` must
  pass. Deviations (where pgmem-go was not Postgres-accurate) need a note.

## Validate

```bash
. /workspaces/tools/env.sh          # in Hive VMs: toolchain lives under /workspaces/tools
cargo c                             # check --all-targets
cargo t                             # nextest run (or: cargo test)
cargo lint                          # clippy --all-targets -D warnings
cargo fmt --all
cargo deny check
python3 scripts/parity.py check
cargo bench -p pgmem                # time and peak memory (DESIGN.md, Benchmarks; -- --short: the CI check)
python3 scripts/progress.py check    # PROGRESS.md's metrics (`update` after adding a test or corpus record)
cargo run -p pgmem-conformance       # corpus vs pgmem (--update after fixes; -v shows failures)
cargo run -p pgmem-conformance -- --dsn "host=127.0.0.1 port=5432 user=postgres" [--record] [area/]
cargo run -p pgmem-conformance -- --generate --dsn "host=127.0.0.1 port=5432 user=postgres" [--seed N|random] [--cases N] [--case N]
cargo run -p pgmem-conformance -- --fuzz [wire|parse|execute] [--seed N|random] [--cases N] [--case N]
(cd examples && go test ./...)       # pgx suites against target/release/pgmem
clients/psql/compare.sh target/release/pgmem postgres://postgres@127.0.0.1:5432/postgres  # psql output vs PG
cargo test --manifest-path clients/rust/Cargo.toml   # tokio-postgres + sqlx (PGMEM_CLIENT_DSN=<PG URL> for PG)
(cd clients/node && npm ci && npm test)              # node-postgres (PGMEM_BIN or PGMEM_CLIENT_DSN as above)
(cd clients/python && uv venv .venv && uv pip install --python .venv/bin/python -r requirements.txt && .venv/bin/pytest)  # psycopg 3
mvn -B -f clients/jdbc/pom.xml test                  # pgjdbc (JDK 17+; PGMEM_BIN or PGMEM_CLIENT_DSN as above)
PGMEM_TEST_DSN="host=127.0.0.1 port=5432 user=postgres" cargo nextest run -p pgmem --test it
```

The workspace is built with the Rust in `rust-toolchain.toml` and promises an older one, `rust-version`. CI compiles it with
that one too (`cargo +1.100.1 check`): use nothing newer.

After any change: `cargo c && cargo lint && cargo t`.

Only the crates the change touches (`cargo binstall one-unit@0.2.0`, or
`cargo install one-unit --version 0.2.0 --locked`):

```bash
one-unit affected origin/main --ignore CHANGELOG.md --ignore CONFORMANCE.md --ignore PROGRESS.md --ignore conformance
```

It lints those crates and the crates that use them, and runs the tests of the changed crates only, with
`cargo test`; CI still runs everything. When `crates/pgmem` itself changed, its integration tests run too,
and that is no faster than the whole workspace. Exit code 125 is "can't tell", never "passed": a
changed file that no crate covers, such as this one, ends in it. The corpus and `clients/` aren't covered:
also run `cargo run -p pgmem-conformance`.

`.github/workflows/consumers.yml` runs pgmig's corpus and mek's `*_on_test_backend` tests on this pgmem, every night,
by hand and before a release tags (RELEASING.md). Its script changes the consumer's checkout, so give it a fresh one:
`python3 scripts/consumers.py pgmig --consumer <pgmig checkout> --pgmem .`

CI is `.github/workflows/ci.yml` (`ci` is the one check to require): `rust` runs fmt, clippy and the
workspace tests; `policy` runs cargo-deny, repo-rules (`repo-rules.toml`), lock-rules, cargo-shear,
actionlint, zizmor, shellcheck and typos; `pgx-examples`, `clients`, `postgres-fidelity`,
`conformance`, `parity` and `build` run the rest. `ci/tools.txt` and `ci/tools.sha256` pin
repo-rules, lock-rules and release-plan, downloaded and checked by `scripts/pinned-binary.sh`.

`ci-verdict.toml` says which paths need the check `rust`. `mek/pull-request.js` holds a copy for mek's `plan()`:
change both, then run `scripts/check-mek-plan.py` (in `policy`; needs node).
A pull request that touches only files under `nothing` (docs, `parity/`) skips mek's `lockRules`, not `repoRules`,
and no job of `ci.yml`. A file that no pattern covers runs every check: give a new top-level path a pattern.

pgmem's library crates must not enable features on crates a consumer shares (cargo unifies them across
the consumer's whole graph): no `serde_json` dependency, jsonb numbers and key order live in
`pgmem-types/src/jsonval.rs`. `scripts/check-serde-json-features.sh` and `clients/serde-json` (a consumer
crate outside the workspace) enforce it in the `rust` job.

## Main is red

The run summary lists the merges it covers. Run the failed test alone at a commit in that range
until you find the one that broke it, then fix forward:

```bash
gh workflow run ci.yml -f job=rust -f ref=<full sha> -f test='test(=name)'
```

Or on your machine: `one-unit` finds the commit in the range, in a worktree of its own. The test's name is
the one nextest prints (`pgmem::it transactions::some_test`):

```bash
one-unit test <crate>::<target> <test name> --range <last green sha>..<red sha>
```

## Releasing

Add user-visible changes to `CHANGELOG.md` under `## [Unreleased]`. A release is dispatched by
hand from `main` (`gh workflow run release.yml`; Actions > Release > Run workflow) — see
[RELEASING.md](RELEASING.md). `release.yml` uses `release-plan` (pinned in `ci/tools.txt`) to pick
the newest green `main` commit, take the `release-in-progress` lock, build the seven binary
archives (`-p pgmem`), package every publishable crate, tag the commit
annotated `release: run <id>`, create the GitHub release, publish the eight publishable crates
(`pgmem-conformance` excepted) through `scripts/publish.sh` with crates.io trusted publishing
(environment `crates-io`), and open the `release-bump` pull request that raises the workspace
version, its `=X.Y.Z` pins and `Cargo.lock` entries and moves the Unreleased changelog entries
under the released version. Merging a pull request never releases anything.

## Map

- `crates/pgmem-types` — `Type` (Postgres OIDs), `Value`, `SqlError` (SQLSTATE), text/binary codecs,
  numeric, date/time (Postgres calendar algorithms), jsonb.
- `crates/pgmem-ir` — dialect-neutral statement tree produced by parsers.
- `crates/pgmem-parse` — SQL → IR via `sqlparser` (PostgreSQL dialect), Postgres identifier folding,
  `42601` syntax errors, rewrites for syntax sqlparser lacks.
- `crates/pgmem-catalog` — tables, columns, constraints, indexes, views, sequences.
- `crates/pgmem-storage` — committed state + per-transaction row overlays, snapshots, savepoints,
  sequences.
- `crates/pgmem-exec` — binder (`bind/`), executor (`run.rs`, `agg.rs`, `window.rs`), DML/DDL,
  builtins (`funcs/`), text search (`tsearch/`: parser, dictionaries, and the Snowball stemmers as
  upstream sources with an interpreter), `Session` (transaction state machine, settings), virtual
  `pg_catalog`/`information_schema` relations (`catalog_views/`, builtin data recorded from
  Postgres in `*.tsv`, some of it by `scripts/record-catalog.sh`), and `deparse/`
  (ruleutils-compatible SQL for defaults, CHECKs, indexes, views).
- `crates/pgmem-wire` — protocol v3 server (startup, simple and extended query).
- `crates/pgmem` — public `Server` API, the `pgmem` binary, integration tests.
- `crates/pgmem-conformance` — corpus runner (records from Postgres, ratchets pgmem's pass
  rate), the seeded statement generator that compares pgmem with a running Postgres, and the fuzzer.
- `examples/` — Go sqlc + pgx projects; `examples/internal/pgmemtest` starts the Rust binary.
- `clients/` — client matrix (CI job `clients`): psql scripts whose output must equal PostgreSQL's,
  and tokio-postgres / sqlx suites in a crate outside the workspace (its own lockfile; the
  workspace dependency policy does not apply), plus node-postgres (`clients/node`, node:test,
  exact-pinned `package-lock.json`) and psycopg 3 (`clients/python`, pytest, pinned
  `requirements.txt`) and pgjdbc (`clients/jdbc`, JUnit through Maven, exact versions in
  `pom.xml`). Every suite runs against the pgmem binary and against PostgreSQL
  (`PGMEM_CLIENT_DSN`).
