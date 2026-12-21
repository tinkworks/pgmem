//! Plan-time partition pruning for relation locks (#208, #414). Postgres locks a partitioned
//! table and only the partitions its planner keeps after pruning, so a statement on one
//! partition does not wait for DDL on another. pgmem scans every partition for a query, but it
//! decides the partitions to lock (and the partitions an UPDATE or DELETE runs on) the way the
//! planner prunes them.
//!
//! Each table of a FROM list (and the target and FROM / USING tables of an UPDATE / DELETE)
//! is pruned by the conditions on it alone (`PruneHint::for_from`). Single-column list and
//! range levels are pruned as PostgreSQL's planner prunes (`steps`): `=`, `<>` (list levels),
//! `<`, `<=`, `>`, `>=`, `IN`, `NOT IN`, `op ANY / ALL (array)`, `BETWEEN`, `IS [NOT] NULL`,
//! `AND`, `OR` and `NOT`, with constants and with parameters, whose values bound for this
//! execution count as constants, as in a custom plan. The binder has those values only when
//! the statement runs with them and `plan_cache_mode` does not force a generic plan (which
//! locks every partition: PostgreSQL 18 `AcquireExecutorLocks`). Hash and multi-column levels
//! are pruned only by `=` / `IN` of every key column (`equalities`).
//!
//! The rule is a superset of what the statement reads: a partition is left out only when no
//! row of it can satisfy the conditions (`partition_pruning_oracle` checks this on generated
//! clauses). Everything else reaches every partition: functions other than integer `+`, `-`,
//! `*` and casts, subqueries, expression keys, conditions that join tables, and a value that
//! is not an integer for an integer key, a string for a text key or a date for a date key.

mod steps;

use crate::partition::accepts;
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
    equalities: Vec<(Vec<String>, Vec<Expr>)>,
    /// The WHERE clause: single-column list and range levels are pruned with it as
    /// PostgreSQL's planner prunes (`steps`), the others by `equalities`.
    selection: Expr,
}

impl PruneHint {
    /// The hint of the WHERE clause `selection`.
    pub(crate) fn new(qualifier: &str, selection: &Expr) -> Option<PruneHint> {
        let mut equalities = Vec::new();
        conjuncts(selection, &mut equalities);
        Some(PruneHint { qualifier: qualifier.to_owned(), equalities, selection: selection.clone() })
    }

    /// The hints of the tables a FROM list reads, with its WHERE clause `selection`: each table
    /// is pruned by what PostgreSQL puts in its `baserestrictinfo`. That is the WHERE clause
    /// (for a table on the nullable side of an outer join only its conjuncts without `IS
    /// NULL`, which are strict and make the join an inner one), the ON condition of an inner
    /// join above it, and the ON condition of an outer join whose nullable side it is on.
    /// Conditions on other tables reach every partition (`steps`), so each table keeps only
    /// its own. Tables under a join alias and in subqueries get none.
    pub(crate) fn for_from(from: &[ir::TableRef], selection: Option<&Expr>) -> Vec<PruneHint> {
        let mut tables = Vec::new();
        for t in from {
            from_item(t, &[], false, &mut tables);
        }
        let strict: Vec<&Expr> = {
            let mut all = Vec::new();
            if let Some(w) = selection {
                conjunct_list(w, &mut all);
            }
            all.into_iter().filter(|c| !has_null_test(c)).collect()
        };
        tables
            .into_iter()
            .filter_map(|(qualifier, mut quals, nullable)| {
                match (selection, nullable) {
                    (Some(w), false) => quals.push(w.clone()),
                    (Some(_), true) => quals.extend(strict.iter().map(|c| (*c).clone())),
                    (None, _) => {}
                }
                let selection = quals.into_iter().reduce(|a, b| Expr::And(Box::new(a), Box::new(b)))?;
                PruneHint::new(&qualifier, &selection)
            })
            .collect()
    }

    /// Whether the hint is for the relation read as `qualifier`.
    pub(crate) fn is_for(&self, qualifier: &str) -> bool {
        self.qualifier == qualifier
    }

    /// The key values a column is compared to, by column name: only the first conjunct of
    /// each column (the others only narrow it). `params` are the values bound to `$1`, ...
    fn values_by_column(&self, table: &TableDef, params: &[Value]) -> Vec<(String, Vec<Value>)> {
        let mut out: Vec<(String, Vec<Value>)> = Vec::new();
        for (path, consts) in &self.equalities {
            let name = match path.as_slice() {
                [name] => name,
                [q, name] if *q == self.qualifier => name,
                _ => continue,
            };
            let Some(col) = table.columns.iter().find(|c| !c.dropped && c.name == *name) else { continue };
            if out.iter().any(|(n, _)| n == name) {
                continue;
            }
            let values: Option<Vec<Value>> = consts.iter().map(|e| constant(col, e).or_else(|| bound(col, e, params))).collect();
            if let Some(values) = values {
                out.push((name.clone(), values));
            }
        }
        out
    }
}

/// The tables under `t` as (qualifier, the ON conditions that restrict it, whether it is on the
/// nullable side of an outer join).
fn from_item(t: &ir::TableRef, quals: &[Expr], nullable: bool, out: &mut Vec<(String, Vec<Expr>, bool)>) {
    match t {
        ir::TableRef::Table { name, alias, .. } => {
            out.push((alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone()), quals.to_vec(), nullable));
        }
        ir::TableRef::Join { left, right, kind, constraint, alias: None, .. } => {
            let mut with_on = quals.to_vec();
            if let ir::JoinConstraint::On(on) = constraint {
                with_on.push(on.clone());
            }
            let (l, r) = match kind {
                ir::JoinKind::Inner | ir::JoinKind::Cross => ((&with_on, nullable), (&with_on, nullable)),
                ir::JoinKind::Left => ((&quals.to_vec(), nullable), (&with_on, true)),
                ir::JoinKind::Right => ((&with_on, true), (&quals.to_vec(), nullable)),
                ir::JoinKind::Full => ((&quals.to_vec(), true), (&quals.to_vec(), true)),
            };
            from_item(left, l.0, l.1, out);
            from_item(right, r.0, r.1, out);
        }
        _ => {}
    }
}

fn conjunct_list<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::And(a, b) => {
            conjunct_list(a, out);
            conjunct_list(b, out);
        }
        e => out.push(e),
    }
}

/// Whether `IS [NOT] NULL` (or `IS DISTINCT FROM`) appears in `e`: such a condition can hold
/// for a NULL-extended row, so it does not restrict the nullable side of an outer join.
fn has_null_test(e: &Expr) -> bool {
    match e {
        Expr::IsNull { .. } | Expr::IsDistinctFrom { .. } | Expr::IsBool { .. } => true,
        Expr::And(a, b) | Expr::Or(a, b) => has_null_test(a) || has_null_test(b),
        Expr::Not(x) => has_null_test(x),
        _ => false,
    }
}

fn conjuncts(e: &Expr, out: &mut Vec<(Vec<String>, Vec<Expr>)>) {
    match e {
        Expr::And(a, b) => {
            conjuncts(a, out);
            conjuncts(b, out);
        }
        Expr::Binary { op, left, right } if op == "=" => match (&**left, &**right) {
            (Expr::Column(path), c) | (c, Expr::Column(path)) if is_constant(c) || is_param(c) => out.push((path.clone(), vec![c.clone()])),
            _ => {}
        },
        Expr::InList { expr, list, negated: false } => {
            if let Expr::Column(path) = &**expr
                && list.iter().all(|e| is_constant(e) || is_param(e))
            {
                out.push((path.clone(), list.clone()));
            }
        }
        _ => {}
    }
}

fn is_constant(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Integer(_) | Literal::String(_)) => true,
        Expr::Unary { op: ir::UnaryOp::Minus, expr } => matches!(&**expr, Expr::Literal(Literal::Integer(_))),
        _ => false,
    }
}

/// `$n`, or `$n::type` for a plain type name: the parameter's index (1-based) and the type.
fn param(e: &Expr) -> Option<(usize, Option<&str>)> {
    match e {
        Expr::Param(n) => Some((*n, None)),
        Expr::Cast { expr, ty } if ty.modifiers.is_empty() && ty.array_dims == 0 && ty.schema.is_none() => match &**expr {
            Expr::Param(n) => Some((*n, Some(ty.name.as_str()))),
            _ => None,
        },
        _ => None,
    }
}

fn is_param(e: &Expr) -> bool {
    param(e).is_some()
}

fn integer(v: &Value) -> Option<i64> {
    match v {
        Value::Int2(n) => Some(i64::from(*n)),
        Value::Int4(n) => Some(i64::from(*n)),
        Value::Int8(n) => Some(*n),
        _ => None,
    }
}

/// `v` cast to the type named `name` (integers, text and dates only; None for anything else
/// or a value the cast would reject).
fn cast(v: &Value, name: &str) -> Option<Value> {
    let int = || {
        integer(v).or_else(|| match v {
            Value::Text(s) => s.trim().parse().ok(),
            _ => None,
        })
    };
    match name {
        "int2" | "smallint" => int().and_then(|n| i16::try_from(n).ok()).map(Value::Int2),
        "int4" | "int" | "integer" => int().and_then(|n| i32::try_from(n).ok()).map(Value::Int4),
        "int8" | "bigint" => int().map(Value::Int8),
        "text" | "varchar" | "character varying" => matches!(v, Value::Text(_)).then(|| v.clone()),
        "date" => match v {
            Value::Date(_) => Some(v.clone()),
            Value::Text(s) => pgmem_types::datetime::parse_date(s).ok().map(Value::Date),
            _ => None,
        },
        _ => None,
    }
}

/// A bound parameter's value as a value of the column's type, when the comparison with the
/// column is the key's own equality: an integer of any width for an integer key (PostgreSQL's
/// `integer_ops` compare across widths; a value out of the key's range locks everything), a
/// string for a text key, a date for a date key. NULL, other types and a parameter without a
/// bound value give None.
fn bound(col: &pgmem_catalog::ColumnDef, e: &Expr, params: &[Value]) -> Option<Value> {
    let (n, ty) = param(e)?;
    let v = params.get(n.checked_sub(1)?)?;
    let v = match ty {
        Some(name) => cast(v, name)?,
        None => v.clone(),
    };
    key_value(col, v)
}

/// A value compared with the key as a value of the key's type (see [`bound`]).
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
    let values = hint.values_by_column(table, params);
    let bound = (hint.qualifier.as_str(), &hint.selection, params);
    descend(catalog, table, &values, bound, &mut out)?;
    Ok(out)
}

/// The qualifier the statement reads the table as, its WHERE clause and the parameters'
/// values (empty when they are not known before it runs), for `steps`.
type Bound<'a> = (&'a str, &'a Expr, &'a [Value]);

fn descend(
    catalog: &Catalog,
    parent: &TableDef,
    known: &[(String, Vec<Value>)],
    bound: Bound,
    out: &mut Vec<Arc<TableDef>>,
) -> SqlResult<()> {
    let all = |out: &mut Vec<Arc<TableDef>>| {
        out.extend(catalog.partition_descendants(parent.oid));
        Ok(())
    };
    let Some(key) = catalog.partition_key(parent.oid) else { return Ok(()) };
    let (qualifier, selection, params) = bound;
    if let [pgmem_catalog::PartitionKeyPart::Column(slot)] = key.parts.as_slice()
        && let Some(col) = parent.columns.get(*slot)
    {
        let parts = catalog.partitions(parent.oid);
        let bounds: Vec<&pgmem_catalog::PartitionBound> = parts.iter().map(|(_, of)| &of.bound).collect();
        if let Some(level) = steps::Level::new(catalog, qualifier, key.strategy, col, &bounds, params) {
            for i in level.reached(selection, parts.len())? {
                let part = &parts[i].0;
                out.push(Arc::clone(part));
                descend(catalog, part, known, bound, out)?;
            }
            return Ok(());
        }
    }
    // The candidate values of each key column.
    let mut per_part: Vec<&[Value]> = Vec::new();
    for part in &key.parts {
        let pgmem_catalog::PartitionKeyPart::Column(slot) = part else { return all(out) };
        let Some(col) = parent.columns.get(*slot) else { return all(out) };
        let Some((_, values)) = known.iter().find(|(n, _)| *n == col.name) else { return all(out) };
        per_part.push(values);
    }
    let mut combos: Vec<Vec<Value>> = vec![Vec::new()];
    for values in per_part {
        if combos.len().saturating_mul(values.len()) > MAX_COMBINATIONS {
            return all(out);
        }
        combos = combos.iter().flat_map(|c| values.iter().map(move |v| c.iter().cloned().chain([v.clone()]).collect())).collect();
    }
    let parts = catalog.partitions(parent.oid);
    let mut chosen = Vec::new();
    for combo in &combos {
        let hit = parts
            .iter()
            .find(|(_, of)| accepts(&of.bound, combo))
            .or_else(|| parts.iter().find(|(_, of)| of.bound == pgmem_catalog::PartitionBound::Default));
        chosen.extend(hit.map(|(t, _)| t.oid));
    }
    for (part, _) in &parts {
        if chosen.contains(&part.oid) {
            out.push(Arc::clone(part));
            descend(catalog, part, known, bound, out)?;
        }
    }
    Ok(())
}

/// The hint for the target of an UPDATE or DELETE read as `qualifier`: its WHERE clause (the
/// FROM / USING tables are joined to it as inner joins). An UPDATE that moves a row to another
/// partition locks that partition when it routes the row there, as `ExecFindPartition` does.
pub(crate) fn dml_hint(qualifier: &str, selection: Option<&Expr>) -> Option<PruneHint> {
    PruneHint::new(qualifier, selection?)
}

/// The leaves of partitioned `root` an UPDATE or DELETE runs on: those the hint leaves open.
pub(crate) fn dml_leaves(catalog: &Catalog, root: &TableDef, hint: Option<&PruneHint>, params: &[Value]) -> SqlResult<Vec<Arc<TableDef>>> {
    let leaves = catalog.partition_leaves(root.oid);
    let Some(hint) = hint else { return Ok(leaves) };
    let open = reachable(catalog, root, hint, params)?;
    Ok(leaves.into_iter().filter(|l| open.iter().any(|p| p.oid == l.oid)).collect())
}
