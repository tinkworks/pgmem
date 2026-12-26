# pgmem-exec

pgmem's binder (names, types, operator resolution) and executor (relational operators, DML, DDL, builtins).

An internal crate of [pgmem](https://crates.io/crates/pgmem); depend on `pgmem` instead. Its API
follows pgmem's version and may change in any release.

The stemming algorithms in `src/tsearch/snowball/algorithms` and the stop words in
`src/tsearch/stopwords` come from the [Snowball project](https://snowballstem.org), by way of
PostgreSQL, under the BSD license in `src/tsearch/snowball/algorithms/COPYING`.
