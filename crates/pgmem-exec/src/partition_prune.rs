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
//! steps for them (`multi`). Comparisons of rows are split into their fields first (`rows`). The binder has the values only when the statement runs with
//! them in a custom plan (a generic plan locks every partition: PostgreSQL 18
//! `AcquireExecutorLocks`).
//!
//! The rule is a superset of what the statement reads: a partition is left out only when no
//! row of it can satisfy the conditions (`partition_pruning_oracle` checks this on generated
//! clauses). Immutable builtin functions of constants are constants too (`fold`). Everything else
//! reaches every partition: other functions, subqueries, a key expression written another way than
//! in the key, and a value of another type than the key's operators take (a text for a `character`
//! key, a numeric for an integer one, a date or timestamp for a timestamptz one, whose comparison
//! depends on the time zone, so the planner does not fold it).

mod casts;
mod fold;
mod joins;
mod multi;
mod rows;
mod steps;

pub(crate) use rows::split_rows;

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
    /// The planner removes the join to the table (`joins::removal`): it reads no partition.
    removed: bool,
}

impl PruneHint {
    /// The hint of the WHERE clause `selection`.
    pub(crate) fn new(qualifier: &str, selection: &Expr) -> Option<PruneHint> {
        Some(PruneHint { qualifier: qualifier.to_owned(), selection: selection.clone(), removed: false })
    }

    /// The hint of a table whose join is removed.
    fn removed(qualifier: String) -> PruneHint {
        PruneHint { qualifier, selection: Expr::Literal(Literal::Bool(false)), removed: true }
    }

    /// Whether the statement reads no partition of the table, whatever the settings.
    pub(crate) fn is_removed(&self) -> bool {
        self.removed
    }

    /// The hints of the tables a FROM list reads, with its WHERE clause `selection`, as
    /// PostgreSQL's planner gathers each one's `baserestrictinfo` (`joins`).
    /// `params`: the values bound for this execution (empty: none, or a generic plan), `types` the
    /// parameters' types.
    pub(crate) fn for_from(
        catalog: &Catalog,
        from: &[ir::TableRef],
        selection: Option<&Expr>,
        params: &[Value],
        types: &[Type],
    ) -> Vec<PruneHint> {
        joins::for_from(from, selection, None, None, &|n| columns_of(catalog, n), steps::Fold { catalog, params, types })
    }

    /// [`PruneHint::for_from`] of a whole query, ordered by `order_by`: the outer joins that change
    /// nothing in its result are removed, as the planner removes them.
    pub(crate) fn for_select(
        catalog: &Catalog,
        s: &ir::Select,
        order_by: &[ir::OrderByExpr],
        params: &[Value],
        types: &[Type],
    ) -> Vec<PruneHint> {
        let uses = joins::Uses::of(s, order_by);
        let fold = steps::Fold { catalog, params, types };
        joins::for_from(&s.from, s.selection.as_ref(), None, uses.as_ref(), &|n| columns_of(catalog, n), fold)
    }

    /// Whether the hint is for the relation read as `qualifier`.
    pub(crate) fn is_for(&self, qualifier: &str) -> bool {
        self.qualifier == qualifier
    }
}

/// The columns of a table (name, type, modifier and collation), for resolving the column references of
/// conditions.
fn columns_of(catalog: &Catalog, name: &ir::ObjectName) -> Option<Vec<joins::Column>> {
    match catalog.find_relation(name) {
        Ok(Some(pgmem_catalog::Relation::Table(t))) => Some(
            t.columns
                .iter()
                .filter(|c| !c.dropped)
                .map(|c| (c.name.clone(), c.ty.clone(), c.typmod, crate::bind::ddl::column_collation_oid(&c.ty, c.collation)))
                .collect(),
        ),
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
/// numeric), any number for a double precision key, a string for a text key, a date for a date
/// key, a timestamp or a date (its midnight) for a timestamp key, a timestamptz for a timestamptz
/// key. A domain key is its base type:
/// the comparison relabels the column, and pruning looks through that (`RelabelType`).
fn key_value(col: &pgmem_catalog::ColumnDef, v: Value) -> Option<Value> {
    match (&col.ty.base(), &v) {
        (Type::Text | Type::Varchar, Value::Text(_)) => Some(v),
        (ty, _) => value_as(ty, v),
    }
}

/// [`key_value`] for the types whose equality and order do not depend on a collation, and
/// `character` without its trailing spaces.
fn value_as(ty: &Type, v: Value) -> Option<Value> {
    match (ty, &v) {
        (Type::Int2, _) => integer(&v).and_then(|n| i16::try_from(n).ok()).map(Value::Int2),
        (Type::Int4, _) => integer(&v).and_then(|n| i32::try_from(n).ok()).map(Value::Int4),
        (Type::Int8, _) => integer(&v).map(Value::Int8),
        (Type::Numeric, Value::Numeric(_)) => Some(v),
        (Type::Numeric, _) => integer(&v).map(|n| Value::Numeric(pgmem_types::Numeric::from_i64(n))),
        (Type::Date, Value::Date(_)) | (Type::Timestamp, Value::Timestamp(_)) | (Type::Timestamptz, Value::Timestamptz(_)) => Some(v),
        (Type::Timestamp, Value::Date(_)) => crate::cast::cast_value(v, ty, -1).ok(),
        (Type::Uuid, Value::Uuid(_)) | (Type::Bool, Value::Bool(_)) | (Type::Float8, Value::Float8(_)) => Some(v),
        (Type::Float4, Value::Float4(_) | Value::Float8(_)) => Some(v),
        // Any other number compares with a `real` as double precision (`float48eq`).
        (Type::Float4 | Type::Float8, Value::Int2(_) | Value::Int4(_) | Value::Int8(_) | Value::Float4(_) | Value::Numeric(_)) => {
            crate::cast::cast_value(v, &Type::Float8, -1).ok()
        }
        (Type::Bpchar, Value::Text(_)) => Some(fold::unpadded(v)),
        _ => None,
    }
}

/// The constant as a value of the column's type, when it is exactly what the comparison with
/// the column sees (an integer constant for an integer column, an integer or decimal for a
/// numeric one, a string for text or a date).
fn constant(col: &pgmem_catalog::ColumnDef, e: &Expr) -> Option<Value> {
    match (&col.ty.base(), e) {
        (Type::Text | Type::Varchar, Expr::Literal(Literal::String(s))) => Some(Value::Text(s.clone())),
        (ty, e) => constant_as(ty, e),
    }
}

/// [`constant`] for the types whose equality and order do not depend on a collation.
fn constant_as(ty: &Type, e: &Expr) -> Option<Value> {
    let int = |e: &Expr| -> Option<i64> {
        match e {
            Expr::Literal(Literal::Integer(s) | Literal::String(s)) => s.trim().parse().ok(),
            Expr::Unary { op, expr } if op.name() == "-" => match &**expr {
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
        (Type::Timestamp, Expr::Literal(Literal::String(s))) => pgmem_types::datetime::parse_timestamp(s).ok().map(Value::Timestamp),
        (Type::Timestamptz, Expr::Literal(Literal::String(s))) => pgmem_types::datetime::parse_timestamptz(s).ok().map(Value::Timestamptz),
        (Type::Uuid, Expr::Literal(Literal::String(s))) => pgmem_types::text::parse_uuid(s).ok().map(Value::Uuid),
        (Type::Bool, Expr::Literal(Literal::Bool(b))) => Some(Value::Bool(*b)),
        (Type::Bool, Expr::Literal(Literal::String(s))) => pgmem_types::text::parse_bool(s).ok().map(Value::Bool),
        (Type::Float4, Expr::Literal(Literal::String(s))) => pgmem_types::text::parse_float4(s).ok().map(Value::Float4),
        (Type::Float4, Expr::Literal(Literal::Integer(s) | Literal::Decimal(s)))
        | (Type::Float8, Expr::Literal(Literal::Integer(s) | Literal::Decimal(s) | Literal::String(s))) => {
            pgmem_types::text::parse_float(s, "double precision").ok().map(Value::Float8)
        }
        (Type::Bpchar, Expr::Literal(Literal::String(s))) => Some(fold::unpadded(Value::Text(s.clone()))),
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
/// (empty when they are not known before it runs), `types` their types.
pub(crate) fn reachable(
    catalog: &Catalog,
    table: &TableDef,
    hint: &PruneHint,
    params: &[Value],
    types: &[Type],
) -> SqlResult<Vec<Arc<TableDef>>> {
    let mut out = Vec::new();
    if hint.removed {
        return Ok(out);
    }
    let bound = (hint.qualifier.as_str(), &hint.selection, steps::Fold { catalog, params, types });
    descend(catalog, table, bound, &[], &mut out)?;
    Ok(out)
}

/// The qualifier the statement reads the table as, its WHERE clause and what folds its constants,
/// for `steps`.
type Bound<'a> = (&'a str, &'a Expr, steps::Fold<'a>);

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
            // Of the key as a whole (`k COLLATE "C"`): it orders the bounds, and a condition with it
            // compares in that order.
            Expr::Collate { collation, .. } => {
                std::ptr::eq(x, e) && builtin_schema(collation.schema()) && !catalog.collations().any(|u| u.name == collation.base())
            }
            _ => false,
        };
    });
    same
}

/// A cast that leaves a column's value as it is, by what PostgreSQL's parser makes of it.
#[derive(Clone, Copy, PartialEq)]
enum Relabel {
    /// To the column's own type and modifier: no node, the column itself.
    Same,
    /// A `RelabelType` that operators and functions put on the column anyway, or that theirs
    /// absorbs: between text and varchar without a length, and a domain to its base type.
    Implied,
    /// A `RelabelType` that only drops the modifier: `numeric(10,2)` to `numeric`. Within an
    /// expression it is another expression than the column.
    Bare,
}

/// What the cast of a column of type `from` (with its modifier) to `to` is. None: it computes a value.
fn relabel((from, from_mod): (&Type, i32), (to, to_mod): (&Type, i32)) -> Option<Relabel> {
    if from == to {
        return match (from_mod == to_mod, to_mod) {
            (true, _) => Some(Relabel::Same),
            (false, -1) if *to == Type::Varchar => Some(Relabel::Implied),
            (false, -1) => Some(Relabel::Bare),
            _ => None,
        };
    }
    if to_mod != -1 {
        return None;
    }
    let text = |t: &Type| matches!(t, Type::Text | Type::Varchar);
    let base = from.base();
    (base == *to || (text(&base) && text(to))).then_some(Relabel::Implied)
}

/// The operands of a condition that stay whole when they are an `AND` or `OR`. Those of `=` and `<>`
/// do not: compared with a constant they become conditions themselves (`simplify_boolean_equality`),
/// and `x IN (y)` is `x = y`.
fn whole_operands(condition: &mut Expr) -> [Option<&mut Expr>; 2] {
    match condition {
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } | Expr::Between { expr, .. } => [Some(&mut **expr), None],
        Expr::InList { expr, list, .. } if list.len() > 1 => [Some(&mut **expr), None],
        Expr::AnyAll { left, .. } => [Some(&mut **left), None],
        Expr::Binary { op, left, right } if matches!(op.as_str(), "<" | "<=" | ">" | ">=") => [Some(&mut **left), Some(&mut **right)],
        _ => [None, None],
    }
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
        let cols = parent.columns.iter().filter(|c| !c.dropped).map(|c| (qualifier, c.name.as_str(), &c.ty, c.typmod)).collect();
        let settled = casts::Casts { catalog, cols };
        let mut casts = key.parts.iter().any(|p| matches!(p, PartitionKeyPart::Expr(_)));
        selection.walk(&mut |x| casts |= matches!(x, Expr::Cast { expr, .. } if matches!(**expr, Expr::Column(_))));
        if casts {
            settled.settle(keys.selection.to_mut());
        }
        let mut types = None;
        for (i, part) in key.parts.iter().enumerate() {
            let relabeled;
            let e = match part {
                PartitionKeyPart::Column(slot) => {
                    keys.cols.push(Cow::Borrowed(&parent.columns[*slot]));
                    continue;
                }
                PartitionKeyPart::Expr(e) => {
                    let bare = if let Expr::Collate { expr, .. } = e { &**expr } else { e };
                    relabeled = settled.relabel(bare).is_some_and(|r| r != Relabel::Same);
                    let mut e = e.clone();
                    settled.settle(&mut e);
                    // `((k::text))` over text is the plain column.
                    if let Expr::Column(path) = &e
                        && let Some(c) = parent.columns.iter().find(|c| !c.dropped && path.last() == Some(&c.name))
                    {
                        keys.cols.push(Cow::Borrowed(c));
                        continue;
                    }
                    e
                }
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
            // `NOT (a > 5)`, which is `a <= 5` by now, for the key `(a > 5)`.
            let opposite = match &e {
                Expr::Binary { op, left, right } if col.ty.base() == Type::Bool => {
                    joins::negator(op).map(|op| Expr::Binary { op: op.into(), left: left.clone(), right: right.clone() })
                }
                _ => None,
            };
            // Whether `k` is NULL has nothing to do with the collation of the key `k COLLATE "C"`.
            let uncollated = if let Expr::Collate { expr, .. } = &e { Some(&**expr) } else { None };
            // A key that is only a relabeled column, `((k::int))` over a domain, matches no condition:
            // `match_clause_to_partition_key` takes the cast off the condition, not off the key.
            if relabeled {
                keys.cols.push(Cow::Owned(col));
                continue;
            }
            // `(a AND b) = true` is the two conditions `a` and `b` to the planner, and an OR its arms.
            // It is the key only where the planner leaves it whole.
            let taken_apart = matches!(e, Expr::And(..) | Expr::Or(..));
            keys.selection.to_mut().walk_mut(&mut |x| {
                if taken_apart {
                    for operand in whole_operands(x).into_iter().flatten() {
                        if own(operand) == e {
                            *operand = Expr::Column(vec![qualifier.to_owned(), col.name.clone()]);
                        }
                    }
                    return;
                }
                if let Expr::IsNull { expr, .. } = x
                    && uncollated.is_some_and(|e| own(expr) == *e)
                {
                    **expr = Expr::Column(vec![qualifier.to_owned(), col.name.clone()]);
                    return;
                }
                if std::mem::discriminant(x) == std::mem::discriminant(&e) && own(x) == e {
                    *x = Expr::Column(vec![qualifier.to_owned(), col.name.clone()]);
                } else if let Some(opposite) = &opposite
                    && matches!(x, Expr::Binary { .. })
                    && own(x) == *opposite
                {
                    *x = Expr::Not(Box::new(Expr::Column(vec![qualifier.to_owned(), col.name.clone()])));
                }
            });
            keys.cols.push(Cow::Owned(col));
        }
        // What a condition compares with a plain key loses its relabeling, whatever it is.
        if casts {
            keys.selection.to_mut().walk_mut(&mut |x| {
                if settled.relabel(x).is_some()
                    && let Expr::Cast { expr, .. } = x
                {
                    *x = (**expr).clone();
                }
            });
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
    fold: steps::Fold,
) -> SqlResult<Option<Vec<usize>>> {
    let Some(key) = catalog.partition_key(parent.oid) else { return Ok(None) };
    let parts = catalog.partitions(parent.oid);
    let bounds: Vec<&pgmem_catalog::PartitionBound> = parts.iter().map(|(_, of)| &of.bound).collect();
    let Some(keys) = Keys::of(catalog, parent, key, qualifier, selection)? else { return Ok(None) };
    let (cols, selection) = (keys.columns(), &*keys.selection);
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
    fold: steps::Fold,
) -> SqlResult<bool> {
    if empty_or(clause, neg, fold) {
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
        if level_reached(catalog, parent, qualifier, clause, fold)?.is_some_and(|r| !r.contains(index)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether predtest takes `e` (negated when `neg`) as an OR of no arms: `x op ANY` of an
/// empty constant array (an array of up to `MAX_SAOP_ARRAY_SIZE` elements is the OR of its
/// comparisons), or an AND with such an argument, or an OR of only such arguments.
fn empty_or(e: &Expr, neg: bool, fold: steps::Fold) -> bool {
    match e {
        Expr::And(a, b) if !neg => empty_or(a, neg, fold) || empty_or(b, neg, fold),
        Expr::Or(a, b) if neg => empty_or(a, neg, fold) || empty_or(b, neg, fold),
        Expr::And(a, b) | Expr::Or(a, b) => empty_or(a, neg, fold) && empty_or(b, neg, fold),
        Expr::Not(x) => empty_or(x, !neg, fold),
        Expr::AnyAll { right: ir::AnyAllRight::Array(a), all, .. } if *all == neg => empty_array(a, fold),
        _ => false,
    }
}

/// Whether `e` is a constant array without elements (a parameter: the value bound to it).
fn empty_array(e: &Expr, fold: steps::Fold) -> bool {
    match e {
        Expr::Array(items) => items.is_empty() || matches!(fold.scalar(e), Ok(Some(Value::Array(items))) if items.is_empty()),
        Expr::Cast { expr, .. } => empty_array(expr, fold),
        Expr::Literal(Literal::String(s)) => {
            let s = s.trim();
            s.starts_with('{') && s.ends_with('}') && s[1..s.len() - 1].trim().is_empty()
        }
        Expr::Param(n) => matches!(
            n.checked_sub(1).and_then(|i| fold.params.get(i)),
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
    let (qualifier, selection, fold) = bound;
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
    let refute = |e: &Expr, neg: bool| refutes(catalog, ancestors, qualifier, e, neg, fold);
    let refute: Option<steps::Refute> = if ancestors.is_empty() { None } else { Some(&refute) };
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
    types: &[Type],
) -> (Option<PruneHint>, Vec<PruneHint>) {
    let alias = alias.map(|a| ir::TableAlias { name: a.to_owned(), columns: Vec::new(), column_types: Vec::new() });
    let qualifier = alias.as_ref().map_or_else(|| table.base().to_owned(), |a| a.name.clone());
    let target = ir::TableRef::Table { name: table.clone(), alias, only: false, sample: None };
    let mut hints =
        joins::for_from(from, selection, Some(&target), None, &|n| columns_of(catalog, n), steps::Fold { catalog, params, types });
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
    let open = reachable(catalog, root, hint, binder.bound_params(), &binder.params.borrow())?;
    if !binder.prunes() {
        return Ok(leaves);
    }
    Ok(leaves.into_iter().filter(|l| open.iter().any(|p| p.oid == l.oid)).collect())
}
