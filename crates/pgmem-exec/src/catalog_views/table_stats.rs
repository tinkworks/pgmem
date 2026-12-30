//! `pg_stat_all_tables` and `pg_stat_xact_all_tables`, each with its `user` and `sys` part: what the
//! transactions that ended, or the running one, did to each table (`pgmem_storage::stats`). pgmem has no
//! pages and no dead rows, so HOT updates, dead rows and the times maintenance took are 0, and it does
//! not count what a statement reads of the system catalogs. It has no autovacuum.

use super::{Def, Spec, int8, name, oid, rows_of, snapshot, toast_oid};
use crate::eval::EvalCtx;
use crate::plan::Row;
use pgmem_storage::stats::{RelationStats, RowCounts, ScanCounts};
use pgmem_types::{SqlResult, Value};

const ALL: &str = "relid:oid, schemaname:name, relname:name, seq_scan:int8=0, last_seq_scan:timestamptz, seq_tup_read:int8=0, \
    idx_scan:int8, last_idx_scan:timestamptz, idx_tup_fetch:int8, n_tup_ins:int8=0, n_tup_upd:int8=0, n_tup_del:int8=0, \
    n_tup_hot_upd:int8=0, n_tup_newpage_upd:int8=0, n_live_tup:int8=0, n_dead_tup:int8=0, n_mod_since_analyze:int8=0, \
    n_ins_since_vacuum:int8=0, last_vacuum:timestamptz, last_autovacuum:timestamptz, last_analyze:timestamptz, \
    last_autoanalyze:timestamptz, vacuum_count:int8=0, autovacuum_count:int8=0, analyze_count:int8=0, autoanalyze_count:int8=0, \
    total_vacuum_time:float8=0, total_autovacuum_time:float8=0, total_analyze_time:float8=0, total_autoanalyze_time:float8=0";
const XACT: &str = "relid:oid, schemaname:name, relname:name, seq_scan:int8=0, seq_tup_read:int8=0, idx_scan:int8, idx_tup_fetch:int8, \
    n_tup_ins:int8=0, n_tup_upd:int8=0, n_tup_del:int8=0, n_tup_hot_upd:int8=0, n_tup_newpage_upd:int8=0";

macro_rules! view {
    ($name:literal, $oid:expr, $spec:expr, $rows:expr) => {
        Def { schema: "pg_catalog", name: $name, oid: $oid, kind: 'v', spec: $spec, rows: $rows, fixed: false, keyed: None }
    };
}

pub static DEFS: &[Def] = &[
    view!("pg_stat_all_tables", 12_146, ALL, |ctx| ended(ctx, |_| true)),
    view!("pg_stat_xact_all_tables", 12_151, XACT, |ctx| running(ctx, |_| true)),
    view!("pg_stat_sys_tables", 12_156, ALL, |ctx| ended(ctx, is_system)),
    view!("pg_stat_xact_sys_tables", 12_161, XACT, |ctx| running(ctx, is_system)),
    view!("pg_stat_user_tables", 12_165, ALL, |ctx| ended(ctx, |s| !is_system(s))),
    view!("pg_stat_xact_user_tables", 12_170, XACT, |ctx| running(ctx, |s| !is_system(s))),
];

fn is_system(schema: &str) -> bool {
    matches!(schema, "pg_catalog" | "information_schema") || schema.starts_with("pg_toast")
}

/// A table with a row in the views.
struct Table<'a> {
    oid: u32,
    schema: &'a str,
    name: String,
    /// Its indexes; none for one of a system or TOAST table, which are not counted.
    indexes: Vec<u32>,
    /// Whether it has any: without, the sums over them are NULL.
    indexed: bool,
}

/// The tables, materialized views and TOAST tables of the schemas that `wanted` accepts.
fn tables<'a>(ctx: &'a EvalCtx, wanted: fn(&str) -> bool) -> Vec<Table<'a>> {
    let mut out = Vec::new();
    for t in snapshot(ctx).tables() {
        if wanted(&t.schema) {
            let indexes: Vec<u32> = t.indexes.iter().map(|i| i.oid).collect();
            out.push(Table { oid: t.oid, schema: &t.schema, name: t.name.clone(), indexed: !indexes.is_empty(), indexes });
        }
        if t.has_toast_relation && wanted("pg_toast") {
            let name = format!("pg_toast_{}", t.oid);
            out.push(Table { oid: toast_oid(t.oid), schema: "pg_toast", name, indexes: Vec::new(), indexed: true });
        }
    }
    for d in super::defs().filter(|d| d.kind == 'r' && wanted(d.schema)) {
        out.push(Table { oid: d.oid, schema: d.schema, name: d.name.to_owned(), indexes: Vec::new(), indexed: true });
    }
    out
}

/// The columns both kinds of view have.
fn counts(t: &Table, scans: ScanCounts, rows: RowCounts, index_scans: i64) -> Vec<(&'static str, Value)> {
    let of_indexes = |n: i64| if t.indexed { Value::Int8(n) } else { Value::Null };
    vec![
        ("relid", oid(t.oid)),
        ("schemaname", name(t.schema)),
        ("relname", name(&t.name)),
        ("seq_scan", Value::Int8(scans.scans)),
        ("seq_tup_read", Value::Int8(scans.read)),
        ("idx_scan", of_indexes(index_scans)),
        ("idx_tup_fetch", of_indexes(scans.fetched)),
        ("n_tup_ins", Value::Int8(rows.inserted)),
        ("n_tup_upd", Value::Int8(rows.updated)),
        ("n_tup_del", Value::Int8(rows.deleted)),
    ]
}

/// What the running transaction counted so far.
fn running(ctx: &EvalCtx, wanted: fn(&str) -> bool) -> SqlResult<Vec<Row>> {
    let row = |s: &Spec, t: &Table| {
        let (scans, rows) = ctx.txn.xact_stats(t.oid);
        s.row(counts(t, scans, rows, t.indexes.iter().map(|i| ctx.txn.xact_stats(*i).0.scans).sum()))
    };
    Ok(rows_of(XACT, |s| tables(ctx, wanted).iter().map(|t| row(s, t)).collect()))
}

/// What the transactions that ended counted.
fn ended(ctx: &EvalCtx, wanted: fn(&str) -> bool) -> SqlResult<Vec<Row>> {
    let database = ctx.txn.database();
    let time = |t: Option<i64>| t.map_or(Value::Null, Value::Timestamptz);
    let row = |s: &Spec, t: &Table| {
        let stats = database.stats().get(t.oid);
        let indexes: Vec<RelationStats> = t.indexes.iter().map(|i| database.stats().get(*i)).collect();
        let mut values = counts(t, stats.scans, stats.rows, indexes.iter().map(|i| i.scans.scans).sum());
        values.extend([
            ("last_seq_scan", time(stats.last_scan)),
            ("last_idx_scan", time(indexes.iter().filter_map(|i| i.last_scan).max())),
            ("n_live_tup", int8(database.committed_rows(t.oid))),
            ("n_mod_since_analyze", Value::Int8(stats.changed_since_analyze)),
            ("n_ins_since_vacuum", Value::Int8(stats.inserted_since_vacuum)),
            ("last_vacuum", time(stats.last_vacuum)),
            ("last_analyze", time(stats.last_analyze)),
            ("vacuum_count", Value::Int8(stats.vacuum_count)),
            ("analyze_count", Value::Int8(stats.analyze_count)),
        ]);
        s.row(values)
    };
    Ok(rows_of(ALL, |s| tables(ctx, wanted).iter().map(|t| row(s, t)).collect()))
}
