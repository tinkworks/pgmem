#!/usr/bin/env bash
# Records the builtin rows of pg_proc, pg_aggregate, pg_operator, pg_type, pg_attribute and pg_collation
# from a fresh PostgreSQL 18 cluster into crates/pgmem-exec/src/catalog_views/*.tsv. Its arguments are psql's:
#
#   scripts/record-catalog.sh -h 127.0.0.1 -U postgres
#
# Initdb imports the collations of the machine it runs on: use the postgres:18 image, as CI does.
#
# Fields are separated by tabs, with newline, tab and backslash escaped as \n, \t and \\. A field
# at its usual value is empty, and empty fields at the end of a line are left out. The readers
# (catalog_views/builtin.rs) say what each field is.
set -euo pipefail
cd "$(dirname "$0")/../crates/pgmem-exec/src/catalog_views"

record() {
  PGOPTIONS="-c search_path=pg_catalog" psql -XAtq -v ON_ERROR_STOP=1 -F $'\t' "${args[@]}" -c "$2" | sed -E 's/\t+$//' >"$1.tmp"
  mv "$1.tmp" "$1"
}
args=("$@")

# Initdb gives its objects OIDs below 16384. pg_attribute.attoptions is not recorded: initdb
# writes values there that differ from one cluster to the next.
record pg_proc.tsv "
  SELECT p.oid, proname, proargtypes, prorettype,
    concat(prokind, provolatile, proparallel, CASE WHEN proisstrict THEN 's' END, CASE WHEN proretset THEN 'r' END,
           CASE WHEN proleakproof THEN 'l' END),
    nullif(procost, 1), nullif(prorows, 0), nullif(provariadic, 0), nullif(prosupport::text, '-'), nullif(pronargdefaults, 0),
    array_to_string(proallargtypes, ' '), array_to_string(proargmodes, ''), array_to_string(proargnames, ' '),
    nullif(lanname, 'internal'), CASE WHEN prosrc <> proname THEN replace(replace(replace(prosrc, '\\', '\\\\'), E'\n', '\n'), E'\t', '\t') END,
    probin, (SELECT string_agg(coalesce(r.rolname, ''), ' ' ORDER BY o) FROM unnest(proacl) WITH ORDINALITY u(item, o),
             aclexplode(ARRAY[item]) x LEFT JOIN pg_roles r ON r.oid = x.grantee),
    pg_get_expr(proargdefaults, 0),
    replace(replace(replace(pg_get_function_sqlbody(p.oid), '\\', '\\\\'), E'\n', '\n'), E'\t', '\t'),
    nullif(pronamespace::regnamespace::text, 'pg_catalog')
  FROM pg_proc p JOIN pg_language l ON l.oid = prolang WHERE p.oid < 16384 ORDER BY p.oid"

record pg_aggregate.tsv "
  SELECT aggfnoid::oid, concat(aggkind, aggfinalmodify, aggmfinalmodify, CASE WHEN aggfinalextra THEN 'x' END, CASE WHEN aggmfinalextra THEN 'm' END),
    nullif(aggnumdirectargs, 0), aggtransfn::oid, nullif(aggfinalfn::oid, 0), nullif(aggcombinefn::oid, 0), nullif(aggserialfn::oid, 0),
    nullif(aggdeserialfn::oid, 0), nullif(aggmtransfn::oid, 0), nullif(aggminvtransfn::oid, 0), nullif(aggmfinalfn::oid, 0),
    nullif(aggsortop, 0), aggtranstype, nullif(aggtransspace, 0), nullif(aggmtranstype, 0), nullif(aggmtransspace, 0), agginitval, aggminitval
  FROM pg_aggregate WHERE aggfnoid::oid < 16384 ORDER BY aggfnoid::oid"

record pg_operator.tsv "
  SELECT o.oid, oprname, oprleft, oprright, proname
  FROM pg_operator o JOIN pg_proc p ON p.oid = oprcode WHERE o.oid < 16384 ORDER BY o.oid"

# Row types and their arrays are made from system_rowtypes.tsv.
record pg_type.tsv "
  SELECT t.oid, typname, typlen, typbyval, typtype, typcategory, typispreferred, typelem, typarray, typinput, typoutput,
    typreceive, typsend, typmodin, typmodout, typalign, typstorage, typcollation, typsubscript, typanalyze,
    nullif(typdelim, ','), nullif(typnamespace::regnamespace::text, 'pg_catalog'), nullif(typbasetype, 0), nullif(typtypmod, -1), typdefault
  FROM pg_type t WHERE t.oid < 16384 AND typrelid = 0
    AND NOT EXISTS (SELECT FROM pg_type e WHERE e.oid = t.typelem AND e.typrelid <> 0) ORDER BY t.oid"

# The columns of the system tables and views; what follows from the type is not recorded.
record pg_attribute.tsv "
  SELECT attrelid, attname, atttypid, concat(CASE relkind WHEN 'r' THEN 't' END, CASE WHEN attnotnull THEN 'n' END), nullif(attndims, 0), nullif(attcollation, 0)
  FROM pg_attribute a JOIN pg_class c ON c.oid = attrelid
  WHERE c.oid < 16384 AND relkind IN ('r', 'v') AND attnum > 0 ORDER BY attrelid, attnum"

# The collations initdb imports from libc and ICU. An ICU one's locale is its name without -x-icu.
record pg_collation.tsv "
  SELECT oid, collname, collcollate, collversion FROM pg_collation WHERE oid BETWEEN 12000 AND 16383 ORDER BY oid"
