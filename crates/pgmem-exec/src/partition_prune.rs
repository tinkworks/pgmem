//! Plan-time partition pruning for relation locks (#208). Postgres locks a partitioned table
//! and only the partitions its planner keeps after pruning, so a statement on one partition
//! does not wait for DDL on another. pgmem scans every partition and prunes nothing, but it
//! can decide the partitions a WHERE clause leaves open for the locks, in the one case that is
//! easy to get right: the partition key columns are compared with `=` or `IN` to constants.
//!
//! The rule is a superset of what the statement reads: a partition is left out only when the
//! partition it would route a row with those key values to (the way INSERT routes) is another
//! one. Everything else locks every partition: ranges (`<`, `BETWEEN`), `OR`, parameters,
//! functions, joins, subqueries, expression keys, a key column without a constant, a constant
//! that is not exactly the key's type.

use crate::partition::accepts;
use pgmem_catalog::{Catalog, TableDef};
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::{Type, Value};
use std::sync::Arc;

/// Most key value combinations tried (`k1 IN (...) AND k2 IN (...)`); more locks everything.
const MAX_COMBINATIONS: usize = 64;

/// The `column = constant` and `column IN (constants)` conjuncts of a WHERE clause, for the
/// table instance the statement reads as `qualifier`.
#[derive(Clone, Debug)]
pub(crate) struct PruneHint {
    qualifier: String,
    equalities: Vec<(Vec<String>, Vec<Expr>)>,
}

impl PruneHint {
    /// The conjuncts of `selection` that can prune; None when there are none.
    pub(crate) fn new(qualifier: &str, selection: &Expr) -> Option<PruneHint> {
        let mut equalities = Vec::new();
        conjuncts(selection, &mut equalities);
        (!equalities.is_empty()).then(|| PruneHint { qualifier: qualifier.to_owned(), equalities })
    }

    /// The hint of a SELECT over one table with a WHERE clause.
    pub(crate) fn for_select(s: &ir::Select) -> Option<PruneHint> {
        match (s.from.as_slice(), &s.selection) {
            ([ir::TableRef::Table { name, alias, .. }], Some(w)) => {
                PruneHint::new(&alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone()), w)
            }
            _ => None,
        }
    }

    /// Whether the hint is for the relation read as `qualifier`.
    pub(crate) fn is_for(&self, qualifier: &str) -> bool {
        self.qualifier == qualifier
    }

    /// The key values a column is compared to, by column name: only the first conjunct of
    /// each column (the others only narrow it).
    fn values_by_column(&self, table: &TableDef) -> Vec<(String, Vec<Value>)> {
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
            let values: Option<Vec<Value>> = consts.iter().map(|e| constant(col, e)).collect();
            if let Some(values) = values {
                out.push((name.clone(), values));
            }
        }
        out
    }
}

fn conjuncts(e: &Expr, out: &mut Vec<(Vec<String>, Vec<Expr>)>) {
    match e {
        Expr::And(a, b) => {
            conjuncts(a, out);
            conjuncts(b, out);
        }
        Expr::Binary { op, left, right } if op == "=" => match (&**left, &**right) {
            (Expr::Column(path), c) | (c, Expr::Column(path)) if is_constant(c) => out.push((path.clone(), vec![c.clone()])),
            _ => {}
        },
        Expr::InList { expr, list, negated: false } => {
            if let Expr::Column(path) = &**expr
                && list.iter().all(is_constant)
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
/// contributes all its partitions.
pub(crate) fn reachable(catalog: &Catalog, table: &TableDef, hint: &PruneHint) -> Vec<Arc<TableDef>> {
    let mut out = Vec::new();
    let values = hint.values_by_column(table);
    descend(catalog, table, &values, &mut out);
    out
}

fn descend(catalog: &Catalog, parent: &TableDef, known: &[(String, Vec<Value>)], out: &mut Vec<Arc<TableDef>>) {
    let all = |out: &mut Vec<Arc<TableDef>>| out.extend(catalog.partition_descendants(parent.oid));
    let Some(key) = catalog.partition_key(parent.oid) else { return };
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
            descend(catalog, part, known, out);
        }
    }
}

/// The hint for an UPDATE (`assigned`: the columns it sets) or DELETE of `table` read as
/// `qualifier`: none with a FROM / USING list (a join decides what is read), and none for an
/// UPDATE that can move rows to another partition (it writes there, so it locks there).
pub(crate) fn dml_hint(
    catalog: &Catalog,
    table: &TableDef,
    qualifier: &str,
    selection: Option<&Expr>,
    has_from: bool,
    assigned: Option<&[&str]>,
) -> Option<PruneHint> {
    let hint = PruneHint::new(qualifier, selection.filter(|_| !has_from)?)?;
    (!assigned.is_some_and(|cols| moves_rows(catalog, table, cols))).then_some(hint)
}

/// The leaves of partitioned `root` an UPDATE or DELETE runs on: those the hint leaves open.
pub(crate) fn dml_leaves(catalog: &Catalog, root: &TableDef, hint: Option<&PruneHint>) -> Vec<Arc<TableDef>> {
    let leaves = catalog.partition_leaves(root.oid);
    let Some(hint) = hint else { return leaves };
    let open = reachable(catalog, root, hint);
    leaves.into_iter().filter(|l| open.iter().any(|p| p.oid == l.oid)).collect()
}

/// Whether `UPDATE` assigning `columns` could move a row to another partition of `table`:
/// some partition key (at any level) is an expression or uses one of the columns.
pub(crate) fn moves_rows(catalog: &Catalog, table: &TableDef, columns: &[&str]) -> bool {
    let mut tables = vec![Arc::new(table.clone())];
    tables.extend(catalog.partition_descendants(table.oid));
    tables.iter().any(|t| {
        catalog.partition_key(t.oid).is_some_and(|key| {
            key.parts.iter().any(|p| match p {
                pgmem_catalog::PartitionKeyPart::Column(slot) => t.columns.get(*slot).is_none_or(|c| columns.contains(&c.name.as_str())),
                pgmem_catalog::PartitionKeyPart::Expr(_) => true,
            })
        })
    })
}
