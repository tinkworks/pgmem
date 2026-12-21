//! Plan-time partition pruning for relation locks (#208, #414). Postgres locks a partitioned
//! table and only the partitions its planner keeps after pruning, so a statement on one
//! partition does not wait for DDL on another. pgmem scans every partition for a query, but it
//! decides the partitions to lock (and the partitions an UPDATE or DELETE runs on) the way the
//! planner prunes them.
//!
//! Each table of a FROM list (and the target and FROM / USING tables of an UPDATE / DELETE)
//! is pruned by the conditions PostgreSQL's planner gives it (`joins`: outer join reduction,
//! join domains, equivalence classes). Single-column list and range levels are pruned as the
//! planner prunes them (`steps`): `=`, `<>` (list levels), `<`, `<=`, `>`, `>=`, `IN`,
//! `NOT IN`, `op ANY / ALL (array)`, `BETWEEN`, `IS [NOT] NULL`, `AND`, `OR` and `NOT`, with
//! constants and with parameters, whose values bound for this execution count as constants,
//! as in a custom plan. Hash levels and range keys of several columns follow the planner's
//! steps for them (`multi`). The binder has the values only when the statement runs with
//! them in a custom plan (a generic plan locks every partition: PostgreSQL 18
//! `AcquireExecutorLocks`).
//!
//! The rule is a superset of what the statement reads: a partition is left out only when no
//! row of it can satisfy the conditions (`partition_pruning_oracle` checks this on generated
//! clauses). Everything else reaches every partition: functions other than integer `+`, `-`,
//! `*` and casts, subqueries, expression keys, and a value that is not an integer for an
//! integer key, a string for a text key or a date for a date key.

mod joins;
mod multi;
mod steps;

use pgmem_catalog::{Catalog, TableDef};
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::{SqlResult, Type, Value};
use std::sync::Arc;

/// Most key value combinations tried (`k1 IN (...) AND k2 IN (...)`); more locks everything.
const MAX_COMBINATIONS: usize = 64;

/// The `column = constant` and `column IN (constants)` conjuncts of a WHERE clause (a
/// parameter counts as a constant), for the table instance the statement reads as `qualifier`.
#[derive(Clone, Debug)]
pub(crate) struct PruneHint {
    qualifier: String,
    /// The conditions on the table, pruned as PostgreSQL's planner prunes (`steps`, `multi`).
    selection: Expr,
}

impl PruneHint {
    /// The hint of the WHERE clause `selection`.
    pub(crate) fn new(qualifier: &str, selection: &Expr) -> Option<PruneHint> {
        Some(PruneHint { qualifier: qualifier.to_owned(), selection: selection.clone() })
    }

    /// The hints of the tables a FROM list reads, with its WHERE clause `selection`, as
    /// PostgreSQL's planner gathers each one's `baserestrictinfo` (`joins`).
    /// `params`: the values bound for this execution (empty: none, or a generic plan).
    pub(crate) fn for_from(catalog: &Catalog, from: &[ir::TableRef], selection: Option<&Expr>, params: &[Value]) -> Vec<PruneHint> {
        joins::for_from(from, selection, None, &|n| columns_of(catalog, n), params)
    }

    /// Whether the hint is for the relation read as `qualifier`.
    pub(crate) fn is_for(&self, qualifier: &str) -> bool {
        self.qualifier == qualifier
    }
}

/// The columns of a table, for resolving the column references of conditions.
fn columns_of(catalog: &Catalog, name: &ir::ObjectName) -> Option<Vec<(String, Type)>> {
    match catalog.find_relation(name) {
        Ok(Some(pgmem_catalog::Relation::Table(t))) => {
            Some(t.columns.iter().filter(|c| !c.dropped).map(|c| (c.name.clone(), c.ty.clone())).collect())
        }
        _ => None,
    }
}

fn integer(v: &Value) -> Option<i64> {
    match v {
        Value::Int2(n) => Some(i64::from(*n)),
        Value::Int4(n) => Some(i64::from(*n)),
        Value::Int8(n) => Some(*n),
        _ => None,
    }
}

/// A value compared with the key as a value of the key's type: an integer of any width for
/// an integer key (PostgreSQL's `integer_ops` compare across widths; a value out of the key's
/// range prunes nothing), a string for a text key, a date for a date key.
fn key_value(col: &pgmem_catalog::ColumnDef, v: Value) -> Option<Value> {
    match (&col.ty, &v) {
        (Type::Int2, _) => integer(&v).and_then(|n| i16::try_from(n).ok()).map(Value::Int2),
        (Type::Int4, _) => integer(&v).and_then(|n| i32::try_from(n).ok()).map(Value::Int4),
        (Type::Int8, _) => integer(&v).map(Value::Int8),
        (Type::Text | Type::Varchar, Value::Text(_)) if col.collation.is_none() => Some(v),
        (Type::Date, Value::Date(_)) => Some(v),
        _ => None,
    }
}

/// The constant as a value of the column's type, when it is exactly what the comparison with
/// the column sees (an integer constant for an integer column, a string for text or a date).
fn constant(col: &pgmem_catalog::ColumnDef, e: &Expr) -> Option<Value> {
    let int = |e: &Expr| -> Option<i64> {
        match e {
            Expr::Literal(Literal::Integer(s) | Literal::String(s)) => s.trim().parse().ok(),
            Expr::Unary { op: ir::UnaryOp::Minus, expr } => match &**expr {
                Expr::Literal(Literal::Integer(s)) => s.parse::<i64>().ok().and_then(i64::checked_neg),
                _ => None,
            },
            _ => None,
        }
    };
    match (&col.ty, e) {
        (Type::Int2, _) => int(e).and_then(|n| i16::try_from(n).ok()).map(Value::Int2),
        (Type::Int4, _) => int(e).and_then(|n| i32::try_from(n).ok()).map(Value::Int4),
        (Type::Int8, _) => int(e).map(Value::Int8),
        (Type::Text | Type::Varchar, Expr::Literal(Literal::String(s))) if col.collation.is_none() => Some(Value::Text(s.clone())),
        (Type::Date, Expr::Literal(Literal::String(s))) => pgmem_types::datetime::parse_date(s).ok().map(Value::Date),
        _ => None,
    }
}

/// The partitions below `table` that rows satisfying the hint can be in, depth first like
/// `Catalog::partition_descendants`. A partitioned table the hint does not pin down
/// contributes all its partitions. `params`: the values bound to the statement's parameters
/// (empty when they are not known before it runs).
pub(crate) fn reachable(catalog: &Catalog, table: &TableDef, hint: &PruneHint, params: &[Value]) -> SqlResult<Vec<Arc<TableDef>>> {
    let mut out = Vec::new();
    let bound = (hint.qualifier.as_str(), &hint.selection, params);
    descend(catalog, table, bound, &mut out)?;
    Ok(out)
}

/// The qualifier the statement reads the table as, its WHERE clause and the parameters'
/// values (empty when they are not known before it runs), for `steps`.
type Bound<'a> = (&'a str, &'a Expr, &'a [Value]);

fn descend(catalog: &Catalog, parent: &TableDef, bound: Bound, out: &mut Vec<Arc<TableDef>>) -> SqlResult<()> {
    let Some(key) = catalog.partition_key(parent.oid) else { return Ok(()) };
    let (qualifier, selection, params) = bound;
    let parts = catalog.partitions(parent.oid);
    let bounds: Vec<&pgmem_catalog::PartitionBound> = parts.iter().map(|(_, of)| &of.bound).collect();
    let mut cols = Vec::new();
    for part in &key.parts {
        match part {
            pgmem_catalog::PartitionKeyPart::Column(slot) if let Some(col) = parent.columns.get(*slot) => cols.push(col),
            // An expression key is not pruned.
            _ => {
                out.extend(catalog.partition_descendants(parent.oid));
                return Ok(());
            }
        }
    }
    let fold = steps::Fold { catalog, params };
    let reached = match (key.strategy, cols.as_slice()) {
        (pgmem_catalog::PartitionStrategy::List | pgmem_catalog::PartitionStrategy::Range, [col]) => {
            steps::Level::new(catalog, qualifier, key.strategy, col, &bounds, params).map(|l| l.reached(selection, parts.len()))
        }
        _ => multi::Multi::new(fold, qualifier, key.strategy, cols, &bounds).map(|m| m.reached(selection, parts.len())),
    };
    let reached = match reached {
        Some(r) => r?,
        None => (0..parts.len()).collect(),
    };
    for &i in &reached {
        let part = &parts[i].0;
        out.push(Arc::clone(part));
        descend(catalog, part, bound, out)?;
    }
    // PostgreSQL folds the whole WHERE clause before it prunes: the keys of the levels below
    // a partition left out are folded too, for their errors.
    for (i, (part, _)) in parts.iter().enumerate() {
        if !reached.contains(&i) && catalog.partition_key(part.oid).is_some() {
            descend(catalog, part, bound, &mut Vec::new())?;
        }
    }
    Ok(())
}

/// The hints of an UPDATE or DELETE: for its target `table` read as `alias`, and for the
/// FROM / USING tables joined to it (as inner joins), under its WHERE clause. An UPDATE that
/// moves a row to another partition locks that partition when it routes the row there, as
/// `ExecFindPartition` does.
pub(crate) fn dml_hints(
    catalog: &Catalog,
    table: &ir::ObjectName,
    alias: Option<&str>,
    from: &[ir::TableRef],
    selection: Option<&Expr>,
    params: &[Value],
) -> (Option<PruneHint>, Vec<PruneHint>) {
    let alias = alias.map(|a| ir::TableAlias { name: a.to_owned(), columns: Vec::new(), column_types: Vec::new() });
    let qualifier = alias.as_ref().map_or_else(|| table.base().to_owned(), |a| a.name.clone());
    let target = ir::TableRef::Table { name: table.clone(), alias, only: false };
    let mut hints = joins::for_from(from, selection, Some(&target), &|n| columns_of(catalog, n), params);
    let own = hints.iter().position(|h| h.qualifier == qualifier).map(|i| hints.remove(i));
    (own, hints)
}

/// The leaves of partitioned `root` an UPDATE or DELETE runs on: those the hint leaves open.
pub(crate) fn dml_leaves(catalog: &Catalog, root: &TableDef, hint: Option<&PruneHint>, params: &[Value]) -> SqlResult<Vec<Arc<TableDef>>> {
    let leaves = catalog.partition_leaves(root.oid);
    let Some(hint) = hint else { return Ok(leaves) };
    let open = reachable(catalog, root, hint, params)?;
    Ok(leaves.into_iter().filter(|l| open.iter().any(|p| p.oid == l.oid)).collect())
}
