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
//! `*` and casts, subqueries, a key expression written another way than in the key, and a value
//! that is not an integer for an integer key, a string for a text key, a date for a date key or a
//! uuid for a uuid key.

mod joins;
mod multi;
mod steps;

use crate::partition::KeyOrder;
use pgmem_catalog::{Catalog, ColumnDef, PartitionKey, PartitionKeyPart, TableDef};
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::{SqlResult, Type, Value};
use std::borrow::Cow;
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
/// range prunes nothing), an integer or numeric for a numeric key (the integer is cast to
/// numeric), a string for a text key, a date for a date key. A domain key is its base type:
/// the comparison relabels the column, and pruning looks through that (`RelabelType`).
fn key_value(col: &pgmem_catalog::ColumnDef, v: Value) -> Option<Value> {
    match (&col.ty.base(), &v) {
        (Type::Text | Type::Varchar, Value::Text(_)) if col.collation.is_none() => Some(v),
        (ty, _) => value_as(ty, v),
    }
}

/// [`key_value`] for the types whose equality and order do not depend on a collation.
fn value_as(ty: &Type, v: Value) -> Option<Value> {
    match (ty, &v) {
        (Type::Int2, _) => integer(&v).and_then(|n| i16::try_from(n).ok()).map(Value::Int2),
        (Type::Int4, _) => integer(&v).and_then(|n| i32::try_from(n).ok()).map(Value::Int4),
        (Type::Int8, _) => integer(&v).map(Value::Int8),
        (Type::Numeric, Value::Numeric(_)) => Some(v),
        (Type::Numeric, _) => integer(&v).map(|n| Value::Numeric(pgmem_types::Numeric::from_i64(n))),
        (Type::Date, Value::Date(_)) => Some(v),
        (Type::Uuid, Value::Uuid(_)) => Some(v),
        _ => None,
    }
}

/// The constant as a value of the column's type, when it is exactly what the comparison with
/// the column sees (an integer constant for an integer column, an integer or decimal for a
/// numeric one, a string for text or a date).
fn constant(col: &pgmem_catalog::ColumnDef, e: &Expr) -> Option<Value> {
    match (&col.ty.base(), e) {
        (Type::Text | Type::Varchar, Expr::Literal(Literal::String(s))) if col.collation.is_none() => Some(Value::Text(s.clone())),
        (ty, e) => constant_as(ty, e),
    }
}

/// [`constant`] for the types whose equality and order do not depend on a collation.
fn constant_as(ty: &Type, e: &Expr) -> Option<Value> {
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
    match (ty, e) {
        (Type::Int2, _) => int(e).and_then(|n| i16::try_from(n).ok()).map(Value::Int2),
        (Type::Int4, _) => int(e).and_then(|n| i32::try_from(n).ok()).map(Value::Int4),
        (Type::Int8, _) => int(e).map(Value::Int8),
        (Type::Numeric, Expr::Literal(Literal::Integer(s) | Literal::Decimal(s) | Literal::String(s))) => {
            pgmem_types::Numeric::parse(s.trim()).ok().map(Value::Numeric)
        }
        (Type::Date, Expr::Literal(Literal::String(s))) => pgmem_types::datetime::parse_date(s).ok().map(Value::Date),
        (Type::Uuid, Expr::Literal(Literal::String(s))) => pgmem_types::text::parse_uuid(s).ok().map(Value::Uuid),
        _ => None,
    }
}

/// A constant or bound parameter as a value of type `ty` (a base type), as the planner
/// coerces it to compare it with a column of that type; None when it cannot tell (a type
/// whose comparison depends on a collation, or a value it does not parse).
pub(super) fn typed_constant(ty: &Type, e: &Expr, params: &[Value]) -> Option<Value> {
    match e {
        Expr::Param(n) => n.checked_sub(1).and_then(|i| params.get(i)).filter(|v| !v.is_null()).and_then(|v| value_as(ty, v.clone())),
        e => constant_as(ty, e),
    }
}

/// The partitions below `table` that rows satisfying the hint can be in, depth first like
/// `Catalog::partition_descendants`. A partitioned table the hint does not pin down
/// contributes all its partitions. `params`: the values bound to the statement's parameters
/// (empty when they are not known before it runs).
pub(crate) fn reachable(catalog: &Catalog, table: &TableDef, hint: &PruneHint, params: &[Value]) -> SqlResult<Vec<Arc<TableDef>>> {
    let mut out = Vec::new();
    let bound = (hint.qualifier.as_str(), &hint.selection, params);
    descend(catalog, table, bound, &[], &mut out)?;
    Ok(out)
}

/// The qualifier the statement reads the table as, its WHERE clause and the parameters'
/// values (empty when they are not known before it runs), for `steps`.
type Bound<'a> = (&'a str, &'a Expr, &'a [Value]);

/// The key of one level as columns, and the conditions on them. An expression of the key is a column
/// of its own here, which stands in the conditions wherever they have that expression as written
/// (`match_clause_to_partition_key` compares the trees), so the steps prune by it like by any other.
struct Keys<'a> {
    cols: Vec<Cow<'a, ColumnDef>>,
    selection: Cow<'a, Expr>,
}

/// Whether an expression means the same whatever the session's `search_path` is. A key keeps the
/// functions and types it was created with, but is stored here by their names, as written: one that a
/// user function or type has too may be another in a condition, or not be found.
fn same_on_every_path(catalog: &Catalog, e: &Expr) -> bool {
    let builtin_schema = |s: Option<&str>| s.is_none_or(|s| s == pgmem_catalog::PG_CATALOG);
    let builtin_type = |t: &ir::TypeName| {
        builtin_schema(t.schema.as_deref()) && Type::from_sql_name(&t.name).is_some() && !catalog.types().any(|u| u.name == t.name)
    };
    let mut same = true;
    e.walk(&mut |x| {
        same &= match x {
            Expr::Column(_) | Expr::Literal(_) | Expr::Unary { .. } | Expr::Binary { .. } => true,
            Expr::And(..) | Expr::Or(..) | Expr::Not(_) | Expr::IsNull { .. } | Expr::Case { .. } => true,
            Expr::Cast { ty, .. } | Expr::TypedString { ty, .. } => builtin_type(ty),
            Expr::Function(f) => builtin_schema(f.name.schema()) && !catalog.functions().any(|u| u.name == f.name.base()),
            _ => false,
        };
    });
    same
}

impl<'a> Keys<'a> {
    /// None: the level is not pruned, for a key expression another `search_path` could change.
    fn of(
        catalog: &Catalog,
        parent: &'a TableDef,
        key: &PartitionKey,
        qualifier: &str,
        selection: &'a Expr,
    ) -> SqlResult<Option<Keys<'a>>> {
        if key.parts.iter().any(|p| matches!(p, PartitionKeyPart::Expr(e) if !same_on_every_path(catalog, e))) {
            return Ok(None);
        }
        let binder = crate::bind::Binder::new(catalog, &[]);
        let mut keys = Keys { cols: Vec::new(), selection: Cow::Borrowed(selection) };
        let mut types = None;
        for (i, part) in key.parts.iter().enumerate() {
            let e = match part {
                PartitionKeyPart::Column(slot) => {
                    keys.cols.push(Cow::Borrowed(&parent.columns[*slot]));
                    continue;
                }
                PartitionKeyPart::Expr(e) => e,
            };
            if types.is_none() {
                types = Some(crate::partition::key_types(&binder, parent, key)?);
            }
            let ty = types.as_ref().and_then(|t| t.get(i)).cloned().unwrap_or(Type::Unknown);
            // No column has this name, nor has the key of another level: a condition of this level
            // may be tried on those above it (`refutes`).
            let mut col = ColumnDef::new(format!("\0{}.{i}", parent.oid), ty);
            let collation = crate::partition::part_collation(&binder, parent, part)?;
            col.collation = Some(collation).filter(|c| *c != crate::bind::ddl::column_collation_oid(&col.ty, None));
            let own = |x: &Expr| {
                let mut x = x.clone();
                x.walk_mut(&mut |c| {
                    if let Expr::Column(path) = c
                        && let [q, name] = path.as_slice()
                        && q == qualifier
                    {
                        *path = vec![name.clone()];
                    }
                });
                x
            };
            keys.selection.to_mut().walk_mut(&mut |x| {
                if std::mem::discriminant(x) == std::mem::discriminant(e) && own(x) == *e {
                    *x = Expr::Column(vec![qualifier.to_owned(), col.name.clone()]);
                }
            });
            keys.cols.push(Cow::Owned(col));
        }
        Ok(Some(keys))
    }

    fn columns(&self) -> Vec<&ColumnDef> {
        self.cols.iter().map(|c| &**c).collect()
    }
}

/// The partitions of one level `parent` that rows satisfying `selection` can be in (None: it
/// is not pruned).
fn level_reached(
    catalog: &Catalog,
    parent: &TableDef,
    qualifier: &str,
    selection: &Expr,
    params: &[Value],
) -> SqlResult<Option<Vec<usize>>> {
    let Some(key) = catalog.partition_key(parent.oid) else { return Ok(None) };
    let parts = catalog.partitions(parent.oid);
    let bounds: Vec<&pgmem_catalog::PartitionBound> = parts.iter().map(|(_, of)| &of.bound).collect();
    let Some(keys) = Keys::of(catalog, parent, key, qualifier, selection)? else { return Ok(None) };
    let (cols, selection) = (keys.columns(), &*keys.selection);
    let fold = steps::Fold { catalog, params };
    let order = KeyOrder::of(&crate::bind::Binder::new(catalog, &[]), parent, key)?;
    let reached = match (key.strategy, cols.as_slice()) {
        (pgmem_catalog::PartitionStrategy::List | pgmem_catalog::PartitionStrategy::Range, [col]) => {
            steps::Level::new(fold, qualifier, key.strategy, col, &bounds, order).map(|l| l.reached(selection, parts.len()))
        }
        _ => multi::Multi::new(fold, qualifier, key.strategy, cols, &bounds, order).map(|m| m.reached(selection, parts.len())),
    };
    reached.transpose()
}

/// `predicate_refuted_by(partition_qual, [clause])` (predtest.c) for a partition below
/// `ancestors` (each a partitioned table and the index of the partition on the way down): no
/// row of it satisfies `clause` (negated when `neg`). An ancestor's pruning that leaves the
/// partition out proves it, as the btree and strictness rules of predtest do for the bounds;
/// and `op ANY` of an empty array is an OR of no arms, which refutes anything.
fn refutes(
    catalog: &Catalog,
    ancestors: &[(&TableDef, usize)],
    qualifier: &str,
    clause: &Expr,
    neg: bool,
    params: &[Value],
) -> SqlResult<bool> {
    if empty_or(clause, neg, params) {
        return Ok(true);
    }
    let negated;
    let clause = if neg {
        negated = Expr::Not(Box::new(clause.clone()));
        &negated
    } else {
        clause
    };
    for (parent, index) in ancestors {
        if level_reached(catalog, parent, qualifier, clause, params)?.is_some_and(|r| !r.contains(index)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether predtest takes `e` (negated when `neg`) as an OR of no arms: `x op ANY` of an
/// empty constant array (an array of up to `MAX_SAOP_ARRAY_SIZE` elements is the OR of its
/// comparisons), or an AND with such an argument, or an OR of only such arguments.
fn empty_or(e: &Expr, neg: bool, params: &[Value]) -> bool {
    match e {
        Expr::And(a, b) if !neg => empty_or(a, neg, params) || empty_or(b, neg, params),
        Expr::Or(a, b) if neg => empty_or(a, neg, params) || empty_or(b, neg, params),
        Expr::And(a, b) | Expr::Or(a, b) => empty_or(a, neg, params) && empty_or(b, neg, params),
        Expr::Not(x) => empty_or(x, !neg, params),
        Expr::AnyAll { right: ir::AnyAllRight::Array(a), all, .. } if *all == neg => empty_array(a, params),
        _ => false,
    }
}

/// Whether `e` is a constant array without elements (a parameter: the value bound to it).
fn empty_array(e: &Expr, params: &[Value]) -> bool {
    match e {
        Expr::Array(items) => items.is_empty(),
        Expr::Cast { expr, .. } => empty_array(expr, params),
        Expr::Literal(Literal::String(s)) => {
            let s = s.trim();
            s.starts_with('{') && s.ends_with('}') && s[1..s.len() - 1].trim().is_empty()
        }
        Expr::Param(n) => matches!(
            n.checked_sub(1).and_then(|i| params.get(i)),
            Some(Value::Array(items) | Value::BoundedArray(_, items)) if items.is_empty()
        ),
        _ => false,
    }
}

fn descend(
    catalog: &Catalog,
    parent: &TableDef,
    bound: Bound,
    ancestors: &[(&TableDef, usize)],
    out: &mut Vec<Arc<TableDef>>,
) -> SqlResult<()> {
    let Some(key) = catalog.partition_key(parent.oid) else { return Ok(()) };
    let (qualifier, selection, params) = bound;
    let parts = catalog.partitions(parent.oid);
    let bounds: Vec<&pgmem_catalog::PartitionBound> = parts.iter().map(|(_, of)| &of.bound).collect();
    let Some(keys) = Keys::of(catalog, parent, key, qualifier, selection)? else {
        out.extend(catalog.partition_descendants(parent.oid));
        return Ok(());
    };
    let cols = keys.columns();
    // A partition that is partitioned: an OR argument without a step for its key is left out
    // when it refutes the partition's constraint (`gen_partprune_steps_internal`), and with a
    // default partition the whole clause refuting it prunes everything.
    let refute = |e: &Expr, neg: bool| refutes(catalog, ancestors, qualifier, e, neg, params);
    let refute: Option<steps::Refute> = if ancestors.is_empty() { None } else { Some(&refute) };
    let fold = steps::Fold { catalog, params };
    let order = KeyOrder::of(&crate::bind::Binder::new(catalog, &[]), parent, key)?;
    let reached = match (key.strategy, cols.as_slice()) {
        _ if let Some(refute) = refute
            && bounds.contains(&&pgmem_catalog::PartitionBound::Default)
            && refute(selection, false)? =>
        {
            Some(Ok(Vec::new()))
        }
        (pgmem_catalog::PartitionStrategy::List | pgmem_catalog::PartitionStrategy::Range, [col]) => {
            steps::Level::new(fold, qualifier, key.strategy, col, &bounds, order)
                .map(|l| l.with_refute(refute).reached(&keys.selection, parts.len()))
        }
        _ => multi::Multi::new(fold, qualifier, key.strategy, cols, &bounds, order).map(|m| m.reached(&keys.selection, parts.len())),
    };
    let reached = match reached {
        Some(r) => r?,
        None => (0..parts.len()).collect(),
    };
    for &i in &reached {
        let part = &parts[i].0;
        out.push(Arc::clone(part));
        let mut below = ancestors.to_vec();
        below.push((parent, i));
        descend(catalog, part, bound, &below, out)?;
    }
    // PostgreSQL folds the whole WHERE clause before it prunes: the keys of the levels below
    // a partition left out are folded too, for their errors.
    for (i, (part, _)) in parts.iter().enumerate() {
        if !reached.contains(&i) && catalog.partition_key(part.oid).is_some() {
            descend(catalog, part, bound, &[], &mut Vec::new())?;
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

/// The leaves of partitioned `root` an UPDATE or DELETE runs on: those the hint leaves open
/// (all of them with `enable_partition_pruning` off, after the same constant folding).
pub(crate) fn dml_leaves(
    catalog: &Catalog,
    root: &TableDef,
    hint: Option<&PruneHint>,
    binder: &crate::bind::Binder,
) -> SqlResult<Vec<Arc<TableDef>>> {
    let leaves = catalog.partition_leaves(root.oid);
    let Some(hint) = hint else { return Ok(leaves) };
    let open = reachable(catalog, root, hint, binder.bound_params())?;
    if !binder.prunes() {
        return Ok(leaves);
    }
    Ok(leaves.into_iter().filter(|l| open.iter().any(|p| p.oid == l.oid)).collect())
}
