# pgmem — design

pgmem is an AST-walking SQL engine behind a PostgreSQL wire-protocol server, built for tests:
it optimizes for behaving exactly like PostgreSQL 18, then for simplicity, and only then for
speed (every operator materializes its rows; there is no planner).

```
client ──wire──► pgmem-wire ──SQL──► pgmem-parse ──IR──► pgmem-exec ──► pgmem-storage
                  (protocol)          (sqlparser)          binder           rows, snapshots
                                                           executor         pgmem-catalog
                                                           builtins
```

## Parsing: sqlparser behind an IR

`pgmem-parse` lowers `sqlparser`'s PostgreSQL-dialect AST into `pgmem-ir`, a small SQL-shaped
tree. Lowering is where Postgres' surface rules live: unquoted identifiers fold to lower case,
special syntax becomes function calls the way Postgres' grammar does it (`EXTRACT`, `POSITION`,
`SUBSTRING`, `TRIM`), a minus sign folds into numeric literals, and syntax errors become `42601
syntax error at or near "..."`. Utility statements clients send at connect time and migration
tools emit (`SET` variants, `COMMENT ON`, `CREATE EXTENSION`, ...) are recognized even when
sqlparser can't parse them, and a token-level rewrite covers the few Postgres forms it lacks
(`FOR NO KEY UPDATE`, `DROP INDEX CONCURRENTLY`).

Options considered: porting pgmem-go's hand-written parser (exact parity, but a narrow grammar
every future feature would have to extend); `pg_query` (libpg_query — the real grammar, but its
build compiles Postgres' C sources and runs bindgen, a heavy requirement for a test dependency);
`sqlparser` (pure Rust, broad PostgreSQL coverage, widely used). The IR boundary keeps a
`pg_query` front end possible as an opt-in feature without touching the engine.

## Binding: Postgres' analyzer, simplified

`pgmem-exec::bind` resolves the IR against the catalog the way Postgres' parse analysis does:
scopes for each query level (with correlation tracking), column resolution with Postgres'
ambiguity rules and error codes, operator and function overload resolution with Postgres' type
promotion (unknown-typed literals and parameters take their type from context; numeric literals
are `int4`/`int8`/`numeric` by magnitude), and the SELECT pipeline: FROM → WHERE → GROUP BY /
aggregates (with the functional-dependency rule) → HAVING → windows → projection → ORDER BY
(output names, ordinals, hidden sort columns) → DISTINCT [ON] → LIMIT. Binding happens at Parse
time, so Describe knows parameter and result types and semantic errors surface where Postgres
reports them; Execute re-binds with the final parameter types (cheap, and always sees the current
schema).

## Execution

Plans (`plan.rs`) are trees of relational operators over materialized rows, with expressions
resolved to row positions and function pointers. Correlated subqueries and LATERAL items re-run
per outer row (an outer-row stack in the evaluation context); uncorrelated subqueries run once per
statement. DML computes all of a statement's effects against its snapshot first (a statement
never sees its own changes), then validates them against the table's final state — NOT NULL,
CHECK, unique indexes (including partial and expression indexes), foreign keys in both directions
with referential actions — and applies them.

### Constant folding

`fold.rs` runs between binding and execution and does the part of PostgreSQL's planning a client can
see. It evaluates constant expressions as `eval_const_expressions` does, so that one that fails does so
without any row, drops the branches that constants decide, and leaves out the columns of a subquery that
nothing reads. The constants of a subquery that PostgreSQL would pull up are substituted where they are
used, but not those of a `security_barrier` view (`Rel::Barrier`) or of a select list with a volatile
function. Only immutable functions, operators and conversions fold (`Func::immutable`,
`catalog_views::cast_immutable`, from the recorded `pg_proc` and `pg_cast`). `$n` parameters count as
constants, as in PostgreSQL's custom plans; pgmem never runs a generic plan, but `EXPLAIN EXECUTE`
folds no parameters where PostgreSQL would show one.

In a function some statements do not know their parameters (`fold/inline.rs`): a PL/pgSQL expression
(`IF`, `:=`, `RETURN`: one `SELECT` without a FROM or subquery), which PostgreSQL runs from a generic plan,
and the body of a SQL function that it inlines. pgmem does not put such a body into the calling query: it
folds the body with the arguments that are constants there, for the error or the one constant that gives,
and runs the call as usual. Volatility, `STRICT`, `SECURITY DEFINER`, `SET` and an argument that is costly,
volatile or a subquery and used twice decide whether a function is inlined, as in `inline_function`.

Describing a statement does not fold it; `EXPLAIN`
does (`statement::plan_statement`). The binder leaves a constant's conversion that fails in the expression for
this step to find.

### Lookups by key

A query reads only the rows a key can match where a condition pins the columns of one of the
table's indexes (`keyscan.rs`, #421): `k = const`, `$1` or an enclosing query's column, `k IN
(...)`, `k = ANY ($1)`, and the inner side of an inner or left join whose `ON` equates its key
with the outer row's. The storage's hash indexes find the rows (a prefix of a multi-column index's
columns finds every row with that prefix), in the scan's order, and the whole condition then runs
on them as on a scan, so rows, order, errors and `FOR UPDATE` locks are the scan's. A lookup is
skipped where it could be seen: a condition before the key one that could fail, or one after it
when the key column is nullable (the scan would evaluate it on a NULL key); a type that
`keyed_alike` does not list, such as `char(n)`, whose `=` ignores trailing spaces. The hash follows
`=` for `numeric` (`1.0` and `1.00` share a key) and for text under any collation, as `=` compares
bytes. `keyscan/tests.rs` compares lookups with scans on generated queries,
also with conditions that fail on some rows before and after the key, and counts the rows read.

Measured 2026-12-20 on Apple silicon, release build, other builds running (load average 6 to
10), through `pgmem::Embedded` on `t (id serial PRIMARY KEY, k int, v text)` with an index on
`k`, mean of 500 statements (200 for the join; `count(*)`: the total of 200), with
`cargo nextest run -p pgmem --test it --release --run-ignored only -E 'test(select_by_key_benchmark)' --no-capture`:

| Rows | | `SELECT v FROM t WHERE id = N` | `UPDATE ... WHERE id = N` | `... FOR UPDATE` | self-join on `id` | 200 `count(*) WHERE k = N` |
| --: | --- | --: | --: | --: | --: | --: |
| 1,000 | before | 0.266 ms | 0.050 ms | 0.267 ms | 0.555 ms | 54.8 ms |
| 1,000 | after | 0.045 ms | 0.052 ms | 0.044 ms | 0.057 ms | 8.8 ms |
| 16,000 | before | 3.599 ms | 0.050 ms | 3.607 ms | 7.450 ms | 708.9 ms |
| 16,000 | after | 0.039 ms | 0.050 ms | 0.043 ms | 0.058 ms | 10.5 ms |

### Catalog rows by OID

A query computes each catalog relation it reads once (`catalog_views/cache.rs`) and joins it
through hash indexes (`join.rs`). A schema tool also sends many small queries, each of which
would make a whole relation for one row: pgmig resolves every column default's sequence with
`... FROM pg_class c JOIN pg_namespace n ON ... WHERE c.oid = to_regclass('s.t_id_seq')`, so
its `inspect` grew with the square of the schema (#427). `pg_class` can make only the rows of
given OIDs (`Def::keyed`), in the whole relation's order; a pure `oid = ...` condition whose
other side is a constant or an enclosing query's column uses it, eight times per query and
relation (`LOOKUPS_BY_OID`; a correlated subquery's later lookups make the whole relation and go
through its index). A `to_reg*` call on constants is evaluated once, when the conditions are read, so
its value can be the key. If it fails (a name of too many parts or in another database), or its
argument is not constant, it is not pure, and runs where the query has it. `catalog_views/keyed.rs` compares the answers with the whole relation's and counts the
catalog rows made.

Measured 2026-12-21 on Apple silicon, release build, other builds running (load average 2 to
4), the issue's schema (`n` tables, each with a bigserial key, text, timestamptz and numeric
columns, a foreign key to the table before it and an index), with
`cargo nextest run -p pgmem --test it --release --run-ignored only -E 'test(inspect_scaling_benchmark)' --no-capture`:

| Tables | | `CREATE` | `inspect`'s 26 queries | a sequence lookup (mean) | queries and lookups |
| --: | --- | --: | --: | --: | --: |
| 100 | before | 19 ms | 55 ms | 1.67 ms | 222 ms |
| 100 | after | 20 ms | 54 ms | 0.20 ms | 74 ms |
| 1,000 | before | 1,076 ms | 598 ms | 20.38 ms | 20,983 ms |
| 1,000 | after | 1,071 ms | 588 ms | 1.21 ms | 1,795 ms |

What a lookup still cost was the statement's (#435): every statement copied the whole catalog and
made the type of every row of every table. Now copies of a catalog share its parts until one of them
changes a part (`pgmem-catalog/src/shared.rs`), and a statement's type registry makes a type when it
is looked up (`usertypes.rs`). The same benchmark, two runs each, measured 2026-12-28 on a cloud VM (4 cores of a 2.1 GHz Xeon):

| Tables | | `CREATE` | `inspect`'s 26 queries | a sequence lookup (mean) |
| --: | --- | --: | --: | --: |
| 100 | before | 43, 49 ms | 256, 242 ms | 0.64, 0.65 ms |
| 100 | after | 28, 27 ms | 265, 265 ms | 0.30, 0.25 ms |
| 1,000 | before | 7,497, 7,238 ms | 1,927, 1,919 ms | 5.40, 5.66 ms |
| 1,000 | after | 1,163, 1,076 ms | 1,765, 1,797 ms | 0.46, 0.48 ms |

### Creating many tables

A DDL statement copies the catalog, changes a few entries, and compares the result with what was
there for the names and rows it has to claim. It also looks for free index and constraint names. Each
of these read or copied every table, so a schema took time with the square of its size (#435).
Now none does:

- The catalog's maps (`pgmem-catalog/src/map.rs`) are lists of sorted chunks of at most 32 entries,
  each behind an `Arc`. A change copies its chunk and the list; a comparison passes over the chunks
  both sides have. The list still grows with the map, by a pointer per chunk.
- Tables, views, sequences and types are also found by OID, by the names of their indexes and
  constraints, by the table that owns a sequence and by the table a foreign key refers to
  (`named.rs`, which every change of these objects goes through).
- The lock table finds a transaction's lock through the relation, and keeps the claimed names of
  system catalogs by transaction. A commit drops the rows of the tables that are gone and does not
  look at the others.

Measured 2026-12-28 on a cloud VM (4 cores of a 2.3 GHz Xeon), release build, the issue's schema
created in one transaction and with a transaction for each statement, with
`cargo nextest run -p pgmem --test it --release --run-ignored only -E 'test(create_scaling_benchmark)' --no-capture`:

| Tables | one transaction, before | after | a transaction each, before | after |
| --: | --: | --: | --: | --: |
| 250 | 68 ms | 59 ms | 128 ms | 119 ms |
| 500 | 214 ms | 116 ms | 399 ms | 242 ms |
| 1,000 | 786 ms | 242 ms | 1,641 ms | 495 ms |
| 2,000 | 3,272 ms | 519 ms | 9,212 ms | 1,046 ms |
| 4,000 | 15,802 ms | 1,206 ms | not measured | 2,228 ms |

### Benchmarks

`cargo bench -p pgmem` (`crates/pgmem/benches/suite.rs`) measures start-up, open sessions (#426), the primary-key lookup of
#421, the `inspect` of #427 (its 26 queries and a sequence lookup per table) and single-row `INSERT`s
in one transaction (#218), on fixed inputs. Each case has a process of its own; the peak memory is that
process's, set-up included, and is read on Linux only. The `rust` CI job runs it with `--short` (small inputs,
an unoptimized build), which checks that it works and not how long it takes.

The nightly `Generated SQL` run compares the times with those of the commit that the nightly run before it measured, 8 runs of
each in turn on one machine, with [perf-report](https://github.com/tinkworks/perf-report) (`scripts/perf.sh`). It has no
limits and fails nothing: the answer is in the run's summary. `scripts/perf.sh <commit> [case]` does the same here.

Measured 2026-12-27 on a 4-vCPU cloud VM (Intel Xeon 2.10 GHz, Linux), nothing else running:

| Case | One run | Runs | First | Median | Peak memory |
| --- | --- | --: | --: | --: | --: |
| `server_start` | `Server::start` | 200 | 435.1 µs | 94.1 µs | 9.7 MiB |
| `server_first_query` | `Server::start`, connect, `SELECT 1` | 200 | 3.97 ms | 755.7 µs | 22.3 MiB |
| `embedded_new` | `Embedded::new` | 200 | 72.8 µs | 3.1 µs | 8.3 MiB |
| `embedded_first_query` | `Embedded::new`, `session`, `SELECT 1` | 200 | 1.65 ms | 119.4 µs | 20.4 MiB |
| `sessions_2000` | `session`, `SELECT 1`, 2000 sessions left open | 2000 | 1.68 ms | 105.4 µs | 33.0 MiB |
| `select_by_key_1000` | one `SELECT` by primary key, 1000 rows | 2000 | 450.9 µs | 104.3 µs | 23.8 MiB |
| `select_by_key_16000` | one `SELECT` by primary key, 16000 rows | 2000 | 574.0 µs | 118.8 µs | 38.5 MiB |
| `inspect_100` | pgmig's inspect, 100 tables | 5 | 309 ms | 290 ms | 66.8 MiB |
| `inspect_1000` | pgmig's inspect, 1000 tables | 5 | 6171 ms | 6171 ms | 220.7 MiB |
| `insert_10000` | 10000 single-row `INSERT`s in one transaction | 5 | 1015 ms | 1081 ms | 59.3 MiB |

### Statement threads

A statement needs far more stack than a caller's thread may have (`pgmem-types/src/stack.rs`), and a
thread's stack size can't be read without `unsafe`. So embedded sessions run their statements on
threads of a known size, which the process shares (`crates/pgmem/src/worker.rs`): a call takes an idle
one or starts one, and one idle for a second ends. The server's runtime has the same threads;
`pgmem_wire::statement_threads` sets them up for a caller that runs `pgmem_wire::serve` on its own.

Measured on the VM above in a release build (#426):

- 2,000 open sessions that each ran `SELECT 1`: 2 threads, 15 MB more resident memory and 14 MB more
  commit charge (`Committed_AS`). With a thread for each session it was 2,001 threads, 178 MB and
  197 GB, as Linux counts a thread's whole stack.
- 1,000 open connections to the `pgmem` binary: 5 threads in all, 30 MB more commit charge.
- `SELECT 1` takes 82 µs, 39 µs without the hand-off to another thread (60,000 statements from one
  thread). Letting the caller spin 5 to 50 µs for the answer gained nothing, and with 8 processes on the
  4 CPUs it took up to twice as long. Running a statement on the caller's thread first is no way out: one that turns
  out to be too deep, through a view or a function, has had effects by then.

### DML row order

SQL leaves the order of `RETURNING` rows unspecified; Postgres returns them in the order its
plan visits the target rows, and clients rely on that by accident. pgmem promises the order of
its own executor, chosen to match the plan Postgres picks for the common shapes:

- Without `FROM` / `USING`, target rows are visited in heap (insertion) order, or by the index
  when the `WHERE` pins a key.
- With `FROM` / `USING`, the `FROM` rows drive the join (a nested loop over the target): target
  rows come out in the order of the first `FROM` row that matches each, and a target matched by
  several `FROM` rows is changed once, by the first. This is Postgres' plan when the `FROM` side
  is small and joined on the target's key, as in a job claim
  (`UPDATE t ... FROM (SELECT id ... ORDER BY ... LIMIT n) s WHERE t.id = s.id RETURNING ...`,
  with or without a CTE, and `DELETE ... USING` of the same shape): the rows follow the subquery's
  `ORDER BY` (#322). Even for this shape it is only Postgres' usual plan, not a guarantee (below).

Where Postgres' order depends on the plan, pgmem does not try to follow it, and tests must not
pin it: a large `FROM` side or an unindexed join key, the job-claim shape itself once its tables
have been `ANALYZE`d, and that shape with an extra target-only condition such as `AND t.due`
(Postgres may hash-join and return heap order), `WHERE id IN (SELECT ... ORDER BY ... LIMIT n)` (a semi-join: Postgres may de-duplicate
the subquery through a hash aggregate or drive from the target; pgmem returns heap order),
and inheritance or partitioned targets with `FROM` (pgmem visits one child at a time).

## Storage and transactions

The committed database is an immutable `DbState` (catalog + table contents) behind an `Arc`;
readers never block writers. A transaction records a row-level overlay — inserted rows and deleted
row ids; an UPDATE is a delete plus an insert under a new row id, so updated rows move to the end
of a scan as in a Postgres heap — plus a private catalog copy once it runs DDL, which makes DDL
transactional. COMMIT replays the overlay onto the latest committed state under a short lock.
Every copy of a catalog shares one OID counter, so open transactions never give different
objects the same OID (relation locks are keyed by OID); a rollback does not return OIDs, a fork
gets a counter of its own.

When other transactions commit DDL meanwhile (theirs), a transaction's own catalog
copy (ours) is replayed onto the new catalog before each of its statements and once more at COMMIT
(`Txn::refresh_catalog`, `Catalog::rebase` in `pgmem-catalog/src/merge.rs`; its header is the
rule). So a statement reads the newest catalog, as Postgres' catalog reads do, and what may change
between it and COMMIT is what the relation locks it took let change. The replay takes each object
from the side that changed it, and fails with `40001` "concurrent schema change" when both changed
one (except indexes added to one table, and comments), when one side dropped, renamed or redefined
something the other's changes mention, or when a name is no longer unique. As a backstop it also fails
when the transaction wrote rows to a table whose columns, constraints, triggers, rules, referring
foreign keys, partition bounds, domains or composite types changed: the writers' relation locks keep
others from changing most of these. A new catalog field does not compile until someone
decides how it merges.

REPEATABLE READ and SERIALIZABLE transactions keep the rows of their snapshot, not its catalog, as in
Postgres: before each statement the newest catalog is put over those rows (`Txn::read_newest_catalog`).
So they see tables, columns, functions and constraints added since, and their DDL merges by the same rule
as at READ COMMITTED. What that means for the rows:

- Rows written before an `ADD COLUMN` are shorter and read the column's missing value, as after any
  `ADD COLUMN`. Composite values get the attributes their type has now (`rowtype_deps::reshape`).
- A table that was created or rewritten since (`TRUNCATE`, a converted column) is empty: Postgres' new file
  holds no row the snapshot sees. A materialized view that was refreshed shows its new rows, which Postgres
  stores frozen.
- Queries of `pg_class` and the other system catalogs read rows, so they show the snapshot's catalog with the
  transaction's own changes (`Txn::catalog_rows`), while `to_regclass`, casts and name lookup go by the
  newest one.
- A statement that waited for a lock starts over at these levels too, by the catalog the holder left, with the
  same rows.

DDL also waits where Postgres waits on its system catalogs (`pgmem-exec/src/ddl_claims.rs`). The
names a statement created (relations with indexes and implicit sequences, types, functions,
schemas, roles, extensions, statistics, casts, collations, event triggers) are claimed as in-flight
keys: a second creator waits, then fails with `23505` on the catalog's unique index. The rows it
updated outside of any relation lock (functions, types, schemas, grants, default privileges, ...)
are claimed too: the second of two `GRANT`s on one object waits, then fails with `XX000` "tuple
concurrently updated". `DROP`, `ALTER TYPE` and `COMMENT` of such objects wait first and then start
over, as does a `CREATE TABLE`, `VIEW` or `SEQUENCE` whose name another transaction gave up.
A `CREATE TABLE` locks its parents and `LIKE` tables before it waits for its name. Generated
names (`t_i_idx`, `t_id_seq`) avoid names in flight.

A relation's `pg_class` row counts as updated where Postgres updates it (`Catalog::updated_relations`: names, storage
parameters, a first trigger, foreign key or child). `GRANT` takes ACCESS SHARE on the relation and updates that row: it
waits for ACCESS EXCLUSIVE and starts over, and fails with `XX000` next to a weaker lock. `ON ALL TABLES IN SCHEMA`
takes no lock, so it always fails. `CREATE INDEX`, `REINDEX` and `ANALYZE` update the row in place: they wait for
its writer (`ddl_claims::await_relation_row`) and claim nothing. A type's row does not have its attributes, labels
and constraints (`CatalogRow::TypeParts`).

A new column locks the relations of the composite and row types in its type in ACCESS SHARE (`Uses::column`), so it and
`ALTER TYPE ... ATTRIBUTE` or `ALTER TABLE` of them wait for each other. A constraint added to a domain locks
the types that have its values inside, at any depth, as a `DROP` does (`typeddl::types_with_domain`): row and composite
types, ranges, multiranges, and domains over those or over arrays, and the array types of the domain and of each domain
over it. Values inside others are not checked, so a constraint is refused when a column has one of these types.

So does a definition that reads an attribute or writes a composite value (`fielddeps::attribute_uses`). Which ones it
does is known once it is made, so these locks come after the statement ran (`object_locks::after`). If the attributes
have changed since, it starts over (`Txn::restart_definitions`): its undo log has the rows and the changed tables, and
the transaction's catalog goes back to what it was before the statement. A statement that truncated or in which a
function wrote cannot be undone, and goes on to be refused by the merge if its definitions no longer hold.

A function in FROM with a composite result has a column for each attribute. A stored query holds what it calls them by the
number of the attribute (`ir::ItemColumns`, written by `fielddeps::expand_stars`), as it does for the columns of a relation:
a rename rewrites nothing, and `fielddeps::readers` finds such a column like `(x).a`.

A definition also locks the relations that its constants name, such as the sequence of `nextval('s')`, in ACCESS SHARE, and
the drop of a table or column locks the sequences it owns.

Schemas, types, functions and collations are locked like relations, by OID (`pgmem-exec/src/object_locks.rs`): a
new definition keeps others from dropping what it uses, and waits for one that is dropping it, then
fails with `42704`; the `DROP` waits, starts over and is refused, or with CASCADE takes the new object
along. `CREATE OR REPLACE FUNCTION` locks the function as a `DROP` does. `CREATE TABLE`, `VIEW` and `SEQUENCE` also wait for a rename of their schema. Everything else
follows a renamed schema: before the merge each side's catalog gets the schema
names the other gave (`Catalog::follow_schemas`).

`ALTER FUNCTION ... RENAME`, `SET SCHEMA` and `OWNER TO` lock the function as `DROP` does. A rename rewrites
the calls in every stored definition (`body_moves::rename_functions`): each call is bound to find out which
overload it is of, and items without an alias get the old name as one, as their columns keep it. Policies and
rules store OIDs instead. The same code runs before the merge on the catalog of the
side that did not rename the function (`Catalog::follow_functions`), so new uses follow it.

Stored expressions name a user function with its schema (`usertypes::qualify_stored_functions`), so they mean
the same one under any `search_path`. What `DROP` finds and what is locked come from one place, the references `pg_depend` lists
(`catalog_views/depend.rs`), for functions. That includes functions used without a call: by a cast, or by a
`regproc` or `regprocedure` constant, which is stored as the function's OID (`enum_labels::store_definition_constants`)
and so follows a rename. Policies, rules and triggers record them when they are created (`Binder::function_pins`).

`DROP TYPE` follows the references of `pg_depend` too, after a quick look for the type's name in signatures, bodies
and stored expressions (`typeddl.rs`). `DROP SCHEMA` and `DROP OWNED` start the same walk from the schemas, or from
everything the roles own, together (`Dependencies::of_objects`), so what is in a schema is found like what is outside
of it. `DROP EXTENSION` still goes by that look for the types it takes. What reads an attribute of a composite type is
found by binding the expressions and bodies that have its name (`fielddeps::readers`). With `CASCADE`, `DROP TYPE`,
`DROP COLUMN`, `DROP ATTRIBUTE`, `DROP SCHEMA` (and `DROP OWNED` always) lock everything that goes along before they start (`cascade_locks.rs`). A `regtype` constant is stored as the type's OID with a mark
(`reg::stored_object`), so it is found there without binding the expression, and follows a rename; views and
rules list theirs instead. So are `regcollation` and `regnamespace` constants, which `DROP COLLATION` and
`DROP SCHEMA` find in the references of `pg_depend`. A `regrole` constant is refused with `0A000`. A
table's or view's row type has a lock of its own, which its `DROP` takes and `ALTER TABLE` does not. What
a statement drops is passed on as a list of names, where a function goes by its OID
(`functions::dropped_name`), as it can share its name with a table.

A `regclass` constant is stored as the relation's OID, without a mark, and so is the sequence of a `nextval`,
`currval` or `setval` (`bind::ddl::store_regclass_literals`, `enum_labels::store_definition_constants`; the
sequences of serial and identity columns get theirs in `bind::ddl::own_sequences`). A sequence that is renamed or
moved needs no rewriting, and the merge lets others start to use it meanwhile.

The relations a view, materialized view or SQL-standard body reads and writes are stored as OIDs too, in the schema
part of their names (`ObjectName::stored_relation`, `usertypes::store_relations`). The rest of the name stays as it
was written: it is what the columns are qualified with, as in the alias of a Postgres range-table entry. Lookups go
by the OID (`Catalog::pinned_relation`), so a rename or move rewrites nothing; `deparse/` prints the new name.
The name also has what each column of the relation was called, by attribute number, and the query is bound with those
names (`stored_names.rs`): a renamed column is found, and one added later cannot be named. A statement of a body that
runs gets the current names in its column lists (`stored_names::to_run`), as rules, triggers and errors go by them;
its expressions keep the stored ones. Writes through a view use the same means for the columns they set: the base
table is a stored relation. In `WHERE`, `SET`, `RETURNING` and `ON CONFLICT` the names are the view's own columns, each
standing for its expression over the table's row (`bind/view_row.rs`, `ScopeCol::stands_for`), whatever views are in
between; so a column can be shown twice or computed.
Policies and rules keep names with a list of OIDs (`Pins`), which a rename rewrites. In the merge, a changed view or
function whose query is the base's conflicts only with a drop of a relation it reads. `CREATE FUNCTION` locks the
relations of such a body, as `CREATE VIEW` locks those of its query.

Differences from Postgres: only uses that `DROP` finds are locked. A sequence in a default is not: when
another transaction drops it meanwhile, the later COMMIT fails with `40001`. A `regclass`
constant outside of views and rules does not keep its relation from being dropped, nor does a SQL-standard
body.

- READ COMMITTED takes a fresh snapshot per statement; REPEATABLE READ and SERIALIZABLE keep the
  rows of the snapshot of their first statement.
- Row locks block. UPDATE, DELETE, `ON CONFLICT DO UPDATE` and `SELECT ... FOR UPDATE / SHARE`
  lock their rows (Postgres' conflict matrix) and wait for a conflicting holder's transaction
  to end; NOWAIT fails with `55P03`, SKIP LOCKED skips. Waits block the session's thread (`block_in_place` on the wire server); on a
  current-thread runtime a wait fails at once (`0A000`) instead of hanging.
- Constraint checks wait for what other transactions have written and not committed. Their
  changes are invisible, so transactions publish them as claims (`locks::Claim`) until they end
  or undo them (ROLLBACK TO, an error under a savepoint): each unique key inserted, each row
  version deleted or replaced, each key written under an exclusion constraint. A unique check
  (`dml/unique.rs`) that meets a row version another transaction is deleting or updating waits,
  as `_bt_check_unique` does, also when the update leaves the key alone, but not for a row that
  is only locked; then the row counts if it is still current, at every isolation level. It waits
  for an in-flight inserter of the key, but holds no claim on the key while it waits for a
  delete. Rows are locked, marked as deleted and their keys claimed one by one, so a statement
  that waits at a later row holds what it did to the rows before, and has not locked the rows
  after. INSERT, UPDATE and MERGE do not run again after such a wait (a duplicate fails with
  `23505` even if `WHERE NOT EXISTS` would now skip it); ON CONFLICT reruns to see the new row,
  and keeps its claims meanwhile. A row of INSERT ... ON CONFLICT claims all its arbiter keys and
  exclusion entries together, without waiting, or none: while it waits it holds nothing, and a
  row that is skipped leaves no claim. After claiming an exclusion entry it looks at the rows
  committed to the table since it last read them, so commits that don't conflict don't make it
  start over. Exclusion constraints (`dml/exclusion.rs`) wait the same way
  and are checked row by row unless deferrable; `ON CONFLICT DO NOTHING` without a target skips
  a row they refuse. A foreign key check locks the parent row FOR KEY SHARE and a referential
  action locks the child rows it finds; both read the latest committed rows. A KEY SHARE lock
  holds on the later versions of the row too, whether an update made them before or after, and
  waits for a conflicting lock on any of them; ROLLBACK TO releases them all.
  Differences from Postgres:
  - A DEFERRABLE unique constraint does not wait for an in-flight insert of its key; the later
    COMMIT fails with `23505`.
  - A foreign key check that waited for its parent to be deleted and inserted again in one
    transaction finds the new row, where Postgres fails with `23503`.
  - MERGE runs again when a row it changes was changed meanwhile, as UPDATE and DELETE do;
    Postgres checks only that row's conditions again. Sequences move on in the second run, so
    `nextval` defaults of the rows it inserts skip values.
  - `ON CONFLICT DO UPDATE ... WHERE` does not lock a row its condition leaves out.
  - A BEFORE INSERT trigger that deletes the row with the new key does not see one committed
    after the statement's snapshot: the insert fails with `23505`.
  - `ON CONFLICT ON CONSTRAINT` does not accept an exclusion constraint (`42704`).
- Relation locks block too: `LOCK TABLE` and the locks queries, DML and DDL take implicitly
  (`lock_levels`) wait for a conflicting lock in Postgres' conflict table, and in its queue
  order: a request also waits behind an earlier waiter it conflicts with (a waiting ACCESS
  EXCLUSIVE holds up later readers; NOWAIT fails behind it), unless the requester holds a lock
  that conflicts with that waiter's request. Statements take their relation locks while they
  are analyzed, as Postgres does, so READ COMMITTED reruns a statement that waited for one
  (not counted against the restart cap): its catalog and snapshot
  then start from what the holder committed. So does a statement whose lock keeps writers out
  (SHARE and above) and that did not wait, when rows of the table were committed after it started.
  `LOCK TABLE` takes no snapshot. Partitions:
  Postgres locks a partitioned table and the partitions its planner keeps after pruning, so
  a statement on one partition does not wait for DDL on another. pgmem scans every partition
  and has no pruning of its own, but `partition_prune` decides the partitions to lock (and
  the partitions `UPDATE` and `DELETE` run on) as the planner prunes them. Each table of a
  FROM list, and the target and `FROM` / `USING` tables of `UPDATE` / `DELETE`, is pruned by
  what Postgres puts in its `baserestrictinfo` before `add_other_rels_to_query` expands
  partitions (`partition_prune::joins`): outer joins a strict condition above them rejects
  NULLs for become inner joins (`reduce_outer_joins`); WHERE and inner join conditions
  restrict the tables of their join domain, an outer join's ON condition its nullable side
  when it names only that side; a condition without columns after folding restricts a table
  only when the query reads that table alone; and equivalence classes give every member
  `member = constant`, also through an outer join's `outer = inner` to the nullable side and
  through a `FULL JOIN ... USING` merged column to both (`reconsider_outer_join_clauses`:
  `COALESCE(l, r)` in the order of the join clause `l = r` as written, nested FULL JOINs
  too). Column references are resolved through aliases and USING merges first; a merged
  column is made as `buildMergedJoinVar` makes it, so an outer join's over columns of
  different types is the preserved side coerced (`int8(t.k)`) and prunes neither table.
  Only strict conditions reduce an outer join: `<> ALL` over an array that may be empty and
  array `||` are not (`k || '{0}'` with `k` an int is `anytextcat`, strict: an unknown
  literal takes the string type). A WHERE or ON condition is first what
  `preprocess_expression` leaves: a parameter bound to NULL is a NULL constant, `NOT` is
  pushed in (`NOT (k <> ALL ('{}'))` is `k = ANY ('{}')`, strict), and `canonicalize_qual`
  drops a NULL or false OR argument and makes an AND with one false (`t.k IN (NULL) OR s.k
  = 3` is `s.k = 3`). An inner join's merged USING column is the side of the common type
  itself, so a domain side yields to a plain one (`dm JOIN r USING (k)` is `r.k`), and an
  outer join's `outer = inner` carries a constant only within one btree family (`int` and
  `numeric` compare `numeric(t.k)`, which no key matches).
  `partition_prune::steps` follows `gen_partprune_steps` / `get_matching_partitions` for a
  single-column list or range level: the key space is cut into cells (list values, spans
  between range bounds, NULL); `=`, `<>` (list levels), `<`, `<=`, `>`, `>=`, `IN`, `NOT
  IN`, `op ANY / ALL (array)`, `BETWEEN`, `IS [NOT] NULL` reach cells, `AND` intersects,
  `OR` unites, `NOT` is pushed in as `negate_clause` does, NULL reaches nothing, and the
  default partition is reached by uncovered spans, list values no partition holds, NULL
  without a partition for it (from then on it is the default reached: `(k = 1 OR k IS NULL)
  AND k <> 2` keeps it), and every range or `<>` on a list level; `IS NULL` with `IS NOT
  NULL` or a strict comparison in one ANDed list reaches nothing. A partition that is itself
  partitioned leaves out an OR argument without a step for its key when the argument refutes
  its partition constraint, and with a default partition prunes everything when the whole
  clause does (`predicate_refuted_by`): an ancestor's pruning leaving the partition out
  proves it, and `op ANY` of an empty array, an OR of no arms, refutes anything. Keys of
  `numeric` and of domains (as their base type) prune like integer keys.
  `partition_prune::multi` ports the steps for hash levels (`=` or `IS NULL` on every key
  column) and range keys of several columns (a prefix, `get_matching_range_bounds` with its
  partial-key comparisons). Constants and the values bound for the execution count alike
  (the binder gets the values with the locker), as Postgres plans a custom plan with them as
  constants before it locks partitions, and folding fails as Postgres' does (`22003`), on
  the levels below a partition left out too. Two constants of one class (`k = '1' AND k =
  '01'`) are compared as the class's type, as `process_implied_equality` folds the `c1 = c2`
  that `generate_base_implied_equalities_const` adds with the class's operator: each one
  restricts the key as `k = constant`, which `steps` coerces to the key's type, and the pair
  is false only when both coerce (integers, numeric, dates) and differ; never as text.
  Leaving a partition out is safe because no row
  of it can satisfy the conditions; the `partition_pruning_oracle` test compares generated
  clauses' rows and locks to check it, and for joins empties each partition to see which
  ones a result depends on. An `UPDATE` or `DELETE` runs only on the partitions it locks, so
  a partition wrongly left out would change its rows: the test runs each statement again
  with `enable_partition_pruning` off (every partition locked and written, after the same
  constant folding, as Postgres does) and requires the same rows. It also compares the partitions each of the reviews' and a
  generated set of statements locks with PostgreSQL 18's, recorded by CI's postgres-fidelity
  job in `partition_locks_*.pg18.txt`: they must be the same partitions. An `UPDATE` that moves a row locks the partition it routes the
  row to, with the partitioned tables on the way (`ExecFindPartition`). A generic plan locks
  every partition a parameter decides (`AcquireExecutorLocks`): under `plan_cache_mode =
  force_generic_plan`, and on a prepared statement's sixth execution with parameters, when
  `choose_custom_plan` plans one to compare costs. pgmem has no cost model and prunes again
  from the seventh, as Postgres does only when the generic plan costs at least the custom
  plans' average, each with its planning charge of `1000 * cpu_operator_cost * (range
  table entries + 1)` (`cached_plan_cost`). When the generic plan is cheaper, Postgres keeps
  it from the sixth execution on and locks every partition on every execution. pgmem does
  so too for a query of one table with `LIMIT` and no `ORDER BY` (`WHERE k = $1 LIMIT 1`:
  the limit makes both plans cost about one row's fetch, the planning charge decides;
  `keeps_generic_plan`). For partitions analyzed as so small that scanning the ones pruned
  away costs less than that charge, pgmem, which has no statistics, locks less from the
  seventh: a missing lock, not a wait (a known difference, which
  `a_prepared_query_on_tiny_analyzed_partitions_prunes_again_only_in_pgmem` pins).
  A constant compared with a `FULL JOIN`'s merged column, or with the same `COALESCE` written out,
  prunes both sides, except when that column is a `varchar` (the type written first, when the
  other is `text`) or both columns are of one domain: the comparison then has the COALESCE under
  a `RelabelType`, which `reconsider_full_join_clause` does not match, so Postgres and pgmem
  prune neither table (`Member::Relabeled`).
  `USING` two columns of one type with different modifiers (`numeric(10,2)` and `numeric`) also
  relabels a side, which the join's own clause does not. Written casts of a column that keep its
  value are told apart the same way (`Relabel`): none at all (to its own type), one that operators
  add anyway (varchar to text, a domain to its base type), or one that only drops a modifier.
  A condition's operand loses any of them, a partition key that is nothing else matches no condition.
  Within an expression, the type the operator, function or common type takes the column as decides
  (`partition_prune/casts.rs`, with PostgreSQL's overload resolution over the recorded `pg_proc`,
  `pg_operator` and `pg_cast`): `k % 4` relabels a domain over int as `k::int % 4` does, but
  `floor(k)` converts the domain itself, so it is not `floor(k::int)`.
  A key that is an `AND` or `OR` is matched only where the planner leaves it whole: under `IS NULL` and
  `IS TRUE`, and as an operand of `<`, `<=`, `>`, `>=`, `BETWEEN`, `op ANY / ALL` and `IN` with several
  values. By itself, or with `=` or `<>` to a constant, it becomes conditions on its arms.
  Postgres removes a useless outer join before it expands partitions: its nullable side is one table
  with a unique index on columns the ON condition fixes, or a subquery or view that is simple over such
  a table or groups by those columns, and nothing else names it.
  A condition `x IN (SELECT ...)` or `x op ANY (SELECT ...)` in that ON, where `x` names only the nullable
  side, makes that side a join, which stays. pgmem also keeps it for a `VALUES` list, a subquery without
  FROM and one that names the outer side, where Postgres removes it (an extra wait).
  `partition_prune/joins/removal.rs` finds these and locks no partition of the table, or of any table in
  the subquery; the join still runs, so an error in it is still raised. What the query names is
  collected through its subqueries and LATERAL items (`joins/refs.rs`), and a subquery's columns are
  those its binding gives (`joins/shape.rs`). A WITH query hides a table or view of its name; what it
  gives is not looked into, so a join to one, or to a subquery that reads one, stays (an extra wait where
  Postgres removes it). It also keeps the join where it cannot tell: when a LATERAL
  item names the table, even if nothing uses that item, and for a computed column of a simple subquery or one of
  another type family than the column it is compared with. Like Postgres, it keeps every join in an UPDATE,
  DELETE, MERGE or a query with FOR UPDATE / SHARE, but not in their scalar and `ARRAY` subqueries,
  which are planned by themselves; it keeps those in a select list's `EXISTS` or `IN` too, and removes
  those of a WITH query that a query with FOR UPDATE reads, where Postgres keeps them (a missing
  lock). (Postgres removes no self-join of a partitioned table.) Both fold immutable functions of
  constants (`partition_prune/fold.rs` binds and runs them; `date` to text and the like depend on
  settings and stay), but none in an expression of more than 64 parts. A user's function runs on an empty
  database with the session's settings (`partition_prune/calls.rs`), and again with the statement, so
  its value counts only when it cannot differ then: a function marked immutable that reads a table, or
  calls a volatile or a stable built-in function, folds to nothing. So does one that fails: pgmem also binds
  subqueries that Postgres drops before it plans them (`CASE WHEN $1 > 0 THEN (SELECT ... k = f($1)) END`), so
  the error is raised only where the statement reaches the call, and not when no row is read. SQL functions of one expression are
  inlined (`inline_function`), but not in their own bodies, in conditions and in partition keys. A key
  keeps its functions by their full names, which follow `ALTER FUNCTION` and `ALTER SCHEMA`
  (`body_moves::rename_functions`), and by OID: it is not pruned when another function has the name. A comparison prunes only if it is in the operator family and the collation of the key:
  a `character(n)` key is not pruned by a `text` value, nor a key by a value with another
  `COLLATE`, and equivalence classes keep their collation. Timestamps are not
  pruned. An expression key is pruned like a column where the
  conditions have the expression as the key does, but for casts of a varchar to text
  (`partition_prune::Keys`), unless a function or
  type in it shares its name with another one: the key is stored by names, which `search_path` could
  turn into others, so such a level is not pruned (`same_on_every_path`). An immutable
  expression of one table's columns is a member of equivalence classes like a column
  (`a.x + 1 = b.y`), so constants pass through it. Not through the equality of a `FULL JOIN` when the expression is
  not strict: PostgreSQL 18 loses rows there (`a FULL JOIN b ON coalesce(a.x, 1) = b.y WHERE
  coalesce(coalesce(a.x, 1), b.y) = 1` leaves out a `b` row of `y = 1` without a match), and
  pgmem returns them. A condition prunes only the tables of its own query: Postgres carries it into
  subqueries, views and WITH queries (`SELECT * FROM view WHERE k = 1`), and pgmem does not. So a statement that Postgres prunes by those means waits for DDL on a
  partition it cannot read (a known difference, #414); a wait on a partition the statement
  can read is right and pinned.
  Lock levels (`alter_action_level`) follow `AlterTableGetLockLevel` of
  PostgreSQL 18, checked by running the statements on a server: a level above Postgres' makes
  a statement wait that does not there. `INSERT` and `MERGE` lock the partitions
  they route rows to. `ALTER TABLE` locks the partitions and inheritance children it changes at the
  level of the parent (`reach`), `CREATE INDEX` on a partitioned table the partitions, a new
  foreign key the partitions of the table it refers to, and `ATTACH PARTITION` the tables whose rows
  it checks, with those the parent's foreign keys refer to. `TRUNCATE ... CASCADE` locks the tables it
  empties, and a foreign key's `CASCADE`, `SET NULL` or `SET DEFAULT` the referencing table (ROW
  EXCLUSIVE). `CREATE SCHEMA` takes the locks of all its elements before it creates the schema, while
  it can still start over. `CREATE RULE` locks the relations its condition and actions use, as those
  statements would (ROW EXCLUSIVE to write, ACCESS SHARE to read). A composite or row type that gains or loses a field (`ALTER TYPE ... ADD | DROP
  ATTRIBUTE`, `ALTER TABLE ... ADD | DROP COLUMN`, `CREATE OR REPLACE VIEW`) has its stored values
  rewritten here, so it takes SHARE ROW EXCLUSIVE on the tables that store them and waits for their
  writers, where Postgres does not. When a `CASCADE` drops the attribute (`DROP TYPE`, `DROP
  COLLATION`), that lock comes too late to start over: if it had to wait for new rows, COMMIT fails
  with `40001`, as for every rewrite of a table whose rows changed since it read them
  (`Txn::rewrite`). A row trigger created, dropped, enabled or disabled on a partitioned table
  has clones on the partitions, which are locked at the same level; `ALTER TRIGGER ... RENAME` locks
  them for every trigger. `{ENABLE | DISABLE} TRIGGER ALL` counts the triggers PostgreSQL has for
  foreign keys and deferrable constraints. Parse and Describe take no locks and never wait.
- One wait-for graph covers relation locks, row locks, in-flight keys and advisory locks. As in Postgres, a
  waiter checks it once per wait, `deadlock_timeout` after the wait started, and fails with `40P01`
  if it is in a cycle that stays after the queue is rearranged (below). A session waits for the
  holders it met; when all of them are gone and another one is in the way, that is a new wait,
  with a check of its own. So the session whose wait closes a cycle always checks after that. Any
  release (row lock, key or advisory lock) takes the holders that are gone out of the waiters'
  edges at once, so a check never sees a lock that is gone, and a relation lock that is granted
  becomes an edge of the requests queued behind it. A holder that joins the ones a session waits
  for (a second `FOR KEY SHARE`) is not an edge until those are gone: Postgres, too, waits for
  the transactions it found on the row before it looks again. Waiters show in `pg_locks` with `granted = false` and in `pg_stat_activity` with `wait_event_type = 'Lock'` (the view is read from a per-database session registry the sessions publish their state to, and from the lock tables for the wait event). `lock_timeout` (`55P03`) and `statement_timeout` (`57014`) bound a wait.
  At a commit only `lock_timeout` does: Postgres switches `statement_timeout` off before it runs the deferred checks.
  For rows and keys `lock_timeout` starts again when the wait moves on to another transaction; a relation or advisory lock has one limit until it is granted.
  Sessions that wait for one row version stand in line, as Postgres' tuple lock makes them (`RowState::ahead`): only the first waits for the transactions that hold the row, and
  it gets the row before the ones behind it. For those the time in line is one wait with one `lock_timeout`, however often that version changes hands; a new limit starts when they are first.
  Two sessions whose lock modes don't conflict can both be first. As in Postgres, a transaction that already has a lock on the row doesn't get in line, and a session
  that finds the row free takes it, even if the first in line was about to.
  When a transaction that replaced or deleted the version commits, the line dissolves: the waiters leave it one after the other, and none waits for another's transaction there. At READ COMMITTED
  each goes on to the new version, and from there to the next for as long as they are replaced (`Txn::lock_version`, as Postgres' `heapam_tuple_lock` does). Each is a new wait with a new `lock_timeout`. If a running transaction is replacing or deleting that one too,
  it waits for that transaction outside any line; if the version is only locked, it gets in line there. So several can reach the new version in another order than they stood in, in Postgres too.
  Once it has locked a version, the statement runs again (below). `ON CONFLICT DO UPDATE` looks for the conflicting row again instead of following it. The stricter levels fail with `40001` when they leave.
  NOWAIT and SKIP LOCKED don't look at the line, and at a replaced version they do as the others do. When the holder rolls back, the version and its line stay.
  **Known differences:** when several transactions hold the row from the start (`FOR SHARE`), Postgres waits for one after the other, each with its own `lock_timeout`; pgmem counts them as one wait.
  `pg_locks` lists a row waiter's `tuple` and `transactionid` locks both as not granted; in Postgres the first in line has the `tuple` lock, and the others wait for that one alone (`wait_event` = `tuple`, where pgmem says `transactionid`).
  A READ COMMITTED statement that comes to a version already replaced, without having waited for that version, runs again before it locks the new one, and then waits as if it had read that one from the start.
  The deadlock check doesn't reorder the line for a row: Postgres can let a waiter pass one it only queues behind, so a rare mix of lock modes fails with `40P01` only in pgmem (pinned by `locks::model::a_cycle_through_the_line_for_a_row_is_a_deadlock`).
  The relation lock queue lives in the graph (`wait.rs`), so the check can reorder it as
  Postgres' `DeadLockCheck` does: an edge is hard (the waiter waits for a holder) or soft (it
  queued behind an earlier waiter whose request conflicts, and holds nothing that conflicts
  with that request). A cycle with soft edges is no deadlock when moving a waiter ahead of the
  one it queued behind breaks it, which also needs no hard cycle through any waiter or blocker
  of the new order (this is what makes Postgres fail the checker in some shapes where
  reordering cannot help); the queue then stays reordered and its waiters are woken.
  A cancel request (wire `CancelRequest` with the backend's key) or `pg_cancel_backend(pid)`
  sets a flag of the session, kept in the graph, if it runs a statement, and wakes the lock waiters.
  The statement ends with `57014` ("canceling statement due to user request") where it looks
  (`Txn::check_interrupts`, Postgres' `CHECK_FOR_INTERRUPTS`): in a wait or a sleep, when it starts
  over because of another transaction's change, before each PL/pgSQL statement, and between the rows of
  filters, projections, joins and aggregates. A builtin that computes for long, such as
  `generate_series` over millions, or a sort, runs to its end first. `statement_timeout` ends
  only a statement that waits, sleeps or starts over. The flag stays until the statement has ended or
  an `EXCEPTION` block caught the error, so folding, which leaves out some errors of constants, can't lose it.
  Between two messages of a pipeline the session waits for its client, and a request is ignored as in Postgres,
  though the implicit transaction is open; a COPY that waits for its data and the commit at Sync are cancelled.
- Ending a session (`Database::end_session`): `pg_terminate_backend`, `DROP DATABASE ... WITH (FORCE)`
  and `idle_in_transaction_session_timeout` set a flag that stays, so no statement of the session starts
  any more, and an `EXCEPTION` block that catches the error meets it again. An idle session's
  locks are released right there, before its client hears of it; Postgres only sends a signal. A running statement
  ends where a cancel request would end it, or at its end. The connection then sends the FATAL error
  (`57P01`, `25P03`) and closes. An embedded session has no connection: each later call fails with that error,
  and its temporary objects stay until its next call or its drop.
  A thread per database waits for the idle deadlines (`idle.rs`); there is none while no session sets the timeout.
  `pg_stat_activity` lists the sessions of one database, but both functions find a pid in any of them.
- **Table statistics** (`pgmem-storage/src/stats.rs`, `scan_counts.rs`): `pg_stat_xact_all_tables` shows what the running
  transaction counted, `pg_stat_all_tables` what the ended ones did, rolled back or not. pgmem counts the scans
  PostgreSQL makes, not its own: `CREATE INDEX` on a plain column reads nothing here and counts one scan. For queries
  that is the planner's choice, which depends on sizes and statistics; a lookup by key counts as an index scan, any other
  read as a sequential one, and `LIMIT` and cursors count the whole table. Reads of system catalogs are not counted, and
  what depends on pages (HOT updates, dead rows) is 0. A partition counts if the statement locked it, so not if it was pruned.
- **`relfilenode`** is the relation's OID until a statement stores it anew (`Txn::new_filenode`). The numbers are kept
  apart from the catalog, so `TRUNCATE` does not change definitions, and savepoints and rollbacks restore them.
- A client that goes away
  while its statement waits keeps its session and locks until the wait ends, as Postgres does
  with `client_connection_check_interval = 0`.
  An error releases the locks taken since the latest savepoint (all without one) at once.
- FOR KEY SHARE keeps only the row's key, so it doesn't conflict with an update that keeps it, before or after that one
  commits: the version the statement read is locked and returned, at every isolation level, with a lock on the latest version
  too (Postgres' `heap_lock_updated_tuple`). When that one's key is being changed, it waits, with NOWAIT and SKIP LOCKED too. Every
  committed state points to the versions the next commit replaced (`lineage.rs`), so a snapshot finds
  the latest version of a row it shows, and the list lives only as long as a snapshot from before it.
  An update counts as one of the key when its transaction held FOR UPDATE on the row, as in Postgres.
- After waiting, REPEATABLE READ and SERIALIZABLE fail with `40001` if the holder committed a
  change to the row. READ COMMITTED reruns the statement instead: its row changes are undone
  (a per-statement undo log; its locks are kept) and it runs again on a fresh snapshot. This
  stands in for Postgres' EvalPlanQual, which re-checks only the row it waited for against the
  newest version and keeps the rest of the statement's snapshot. **Known difference:** the
  rerun also sees rows committed while it waited (pinned by
  `row_lock_waits::a_restarted_statement_sees_rows_committed_while_it_waited`), and notices or
  `nextval` calls of the first run happen again. The rerun also gives up the unique keys the
  undone attempt claimed. A statement whose changes the log cannot undo (DDL, TRUNCATE,
  savepoints, writes made by functions it called) fails with `40001`, as does one rerun more
  than 1000 times (`pgmem.max_statement_restarts`). A statement in a function takes the same locks
  and has an undo log of its own (`Txn::begin_nested`): after a wait only that statement runs again,
  on a new snapshot, and not the one that called the function. A plain query of a volatile function
  reruns the calling statement while that one can be undone, and otherwise runs on a snapshot of its
  own; one of a stable or immutable function that waited for a lock keeps the caller's snapshot then. A row the statement itself replaced or
  deleted is skipped, as Postgres skips a self-modified row (before its BEFORE ROW triggers
  and unique checks); it is never taken for a concurrent change.
- As in Postgres, a data-modifying WITH query that nothing else in the statement reads runs
  after the main statement (Postgres runs such queries to completion at the end), and several
  run last to first, each in its own scope (the WITH names before it). So in
  `WITH d AS (DELETE ... WHERE id = 1) UPDATE ... WHERE id = 1` the UPDATE changes the row and
  the DELETE skips it, and of two unread UPDATEs of one row the later-written one wins. One
  that is read runs first, even when only an unread query reads it (Postgres runs it when
  that query pulls it: a known difference). pgmem decides "read" by name: a later
  query or the main statement naming a relation of that name keeps it first.
- `DECLARE ... FOR UPDATE / SHARE` (without HOLD) runs its query, and waits for its row
  locks, at the first FETCH or MOVE, as in Postgres, reading the snapshot DECLARE took
  (`Txn::enter_snapshot`/`leave_snapshot` around that run only: COMMIT and later statements
  read the transaction's own state). DECLARE only checks the query, and rejects a
  data-modifying WITH as Postgres does. **Known difference:** for a cursor the rerun window
  runs from DECLARE to FETCH: one that meets any row another transaction changed since DECLARE
  (waiting or not) reruns on the newest committed state, so it also returns rows committed
  since DECLARE; it keeps the changes this transaction had made at DECLARE, so its own later
  changes stay out (pinned by `row_lock_waits::a_cursor_rerun_sees_rows_committed_since_declare`
  and `a_cursor_rerun_after_a_wait_skips_rows_changed_since_declare`). A read-only function
  the cursor's query calls reads the DECLARE snapshot too, where Postgres gives each of its
  statements a new one; one that writes runs on the latest state, as in Postgres.
- REPEATABLE READ and SERIALIZABLE do not rerun. A key another transaction committed after
  the snapshot (or while the INSERT waited) fails a plain REPEATABLE READ INSERT with `23505`,
  and SERIALIZABLE or ON CONFLICT with `40001`.
- COMMIT still re-checks deleted rows and unique keys against the latest committed state, as a
  backstop for writers that take no row lock.
- Savepoints snapshot the overlay; sequences are non-transactional, as in Postgres.
- Tables keep dropped columns' slots and give added columns a "missing" value (Postgres'
  `attisdropped` / `attmissingval`), so ADD/DROP COLUMN don't rewrite rows.

Serializable snapshot isolation (detecting read/write dependency cycles) is not implemented.

## Types

`pgmem-types` holds `Type` (with real OIDs, so `RowDescription` matches Postgres), runtime
`Value`s and both wire formats for every type. `numeric` is arbitrary precision with Postgres'
display-scale rules (`select_div_scale`, round half away from zero); date/time arithmetic is a
port of Postgres' own calendar code (`date2j`/`j2date`, `timestamp2tm`, ISO weeks), so ranges and
corner cases match; jsonb is normalized as Postgres stores it (deduplicated keys sorted by length,
Postgres' spacing). Output formats follow the settings pgmem reports: `DateStyle=ISO, MDY`,
`TimeZone=UTC`, `IntervalStyle=postgres`, `extra_float_digits=1`, `bytea_output=hex`.

## Wire protocol

`pgmem-wire` implements protocol 3.0 directly on tokio (one task per connection): startup with
trust authentication, simple query (multiple statements share an implicit transaction), extended
query with named statements and portals, and Postgres' error recovery (discard messages until
Sync). The message codec is hand-written — about 400 lines — which keeps full control over message
ordering, the part of the protocol drivers are most sensitive to.

## Testing strategy

Every integration test is written against a real client and runs twice in CI: against pgmem and
against PostgreSQL 18 (`PGMEM_TEST_DSN`). An assertion that doesn't hold on real Postgres is a
broken test. The pgmem-go suite was ported this way ([PARITY.md](PARITY.md)), and its sqlc + pgx
examples run against the `pgmem` binary in CI.

Feature completeness is measured by the conformance corpus (`conformance/`, run by
`crates/pgmem-conformance`): SQL files in a small sqllogictest dialect whose expected results —
column names and types, text values, SQLSTATEs and messages — are recorded from PostgreSQL 18
and re-verified against it in CI. The corpus deliberately covers what pgmem does not support
yet; the records pgmem fails are listed in `conformance/known_failures.txt`, and CI fails on any
change to that set, so the pass rate ([CONFORMANCE.md](CONFORMANCE.md)) only ratchets up.

One aborted process takes every test of a consumer's suite with it, so the same tool also fuzzes
(`--fuzz`): seeded mutations of the corpus' statements and of protocol messages go to the server,
the parser and `execute_batch` in worker processes. A stack overflow, an uncaught panic or more than
1 GB of memory fails the case that caused it.
