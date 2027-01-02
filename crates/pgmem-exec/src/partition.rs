//! Declarative partitioning (`partbounds.c`, `execPartition.c`, `tablecmds.c`): partition keys
//! and bounds, row routing and partition constraints, the DDL that builds partition trees, and
//! DML on partitioned tables, which runs on their partitions (a partitioned table stores no
//! rows itself).

use crate::after_triggers::{self, Origin};
use crate::bind::collate::Collation;
use crate::bind::{Binder, Ctx, Level, Scope};
use crate::collation::Linguistic;
use crate::copy_rows::{Progress, Stage};
use crate::eval::{EvalCtx, MovedRow, Moves, StatementState, eval};
use crate::inherit::Target;
use crate::plan::Row;
use crate::session::{QueryResult, SessionEnv};
use crate::stored_names::child_target;
use crate::triggers::{self, Event, routed};
use pgmem_catalog::{
    Catalog, ColumnDef, ConstraintKind, IndexDef, Inherited, PartitionBound, PartitionKey, PartitionKeyPart, PartitionOf,
    PartitionStrategy, RangeDatum, Relation, TableDef, TriggerTiming,
};
use pgmem_ir::{self as ir, Statement};
use pgmem_storage::{RowId, Txn};
use pgmem_types::{Format, SqlError, SqlResult, Type, Value, code, compare_values};
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;

fn bad_definition(msg: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_OBJECT_DEFINITION, msg)
}

fn bad_bound(msg: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_TABLE_DEFINITION, msg)
}

fn top_ctx<R>(f: impl FnOnce(&Ctx) -> R) -> R {
    let level = Level::new(Scope::default());
    f(&Ctx::new(&level))
}

// ---------------------------------------------------------------------------------------------
// Keys

/// Binds a partition key expression against the table's row.
fn bind_key_expr(b: &Binder, table: &TableDef, e: &ir::Expr) -> SqlResult<(crate::plan::Expr, Type)> {
    let level = Level::new(crate::bind::dml::physical_scope(table, &table.name));
    b.bind_expr(e, &Ctx::new(&level))
}

/// `PARTITION BY strategy (keys)` for `table`.
pub(crate) fn bind_key(b: &Binder, table: &TableDef, spec: &ir::PartitionSpec) -> SqlResult<PartitionKey> {
    let strategy = match spec.strategy.as_str() {
        "range" => PartitionStrategy::Range,
        "list" => PartitionStrategy::List,
        _ => PartitionStrategy::Hash,
    };
    if strategy == PartitionStrategy::List && spec.keys.len() > 1 {
        return Err(bad_definition("cannot use \"list\" partition strategy with more than one column"));
    }
    let mut parts = Vec::new();
    for e in &spec.keys {
        match e {
            ir::Expr::Column(names) if names.len() == 1 => {
                let slot = table.column_index(&names[0]).ok_or_else(|| {
                    SqlError::new(code::UNDEFINED_COLUMN, format!("column \"{}\" named in partition key does not exist", names[0]))
                        .about(pgmem_types::ErrorRef::Column(names[0].clone()))
                })?;
                parts.push(PartitionKeyPart::Column(slot));
            }
            other => {
                bind_key_expr(b, table, other)?;
                parts.push(PartitionKeyPart::Expr(other.clone()));
            }
        }
    }
    let key = PartitionKey { strategy, parts };
    if strategy == PartitionStrategy::Hash {
        for t in key_types(b, table, &key)? {
            if hash_value(&Value::Null, &t).is_none() && !hashable(&t) {
                return Err(SqlError::new(
                    code::UNDEFINED_OBJECT,
                    format!("data type {} has no default operator class for access method \"hash\"", t.name()),
                ));
            }
        }
    }
    Ok(key)
}

pub(crate) fn key_types(b: &Binder, table: &TableDef, key: &PartitionKey) -> SqlResult<Vec<Type>> {
    key.parts
        .iter()
        .map(|p| match p {
            PartitionKeyPart::Column(slot) => Ok(table.columns[*slot].ty.clone()),
            PartitionKeyPart::Expr(e) => bind_key_expr(b, table, e).map(|(_, t)| t),
        })
        .collect()
}

/// The type modifiers of the key parts (`parttypmod`): `numeric(6,2)`, `varchar(3)`. -1: none.
fn key_typmods(catalog: &Catalog, table: &TableDef, key: &PartitionKey, types: &[Type]) -> Vec<i32> {
    let typmod = |(p, ty): (&PartitionKeyPart, &Type)| match p {
        PartitionKeyPart::Column(slot) => table.columns[*slot].typmod,
        PartitionKeyPart::Expr(e) => {
            crate::deparse::expr_type(catalog, table, e).ok().filter(|(t, _)| t == ty).map_or(-1, |(_, typmod)| typmod)
        }
    };
    key.parts.iter().zip(types).map(typmod).collect()
}

/// How each part of a partition key compares, which its bounds are ordered by.
pub(crate) struct KeyOrder(Vec<PartOrder>);

#[derive(Clone, Copy, PartialEq)]
enum PartOrder {
    /// As the values do ([`compare_values`]).
    Plain,
    /// `character` or an array of it: trailing spaces do not count (`bpcharcmp`).
    Unpadded,
    /// By a linguistic collation (`partcollation`).
    Linguistic(Linguistic),
}

impl PartOrder {
    fn of(collation: Collation, ty: &Type) -> PartOrder {
        match Linguistic::of(collation, ty) {
            Some(c) => PartOrder::Linguistic(c),
            None if crate::cast::is_padded(ty) => PartOrder::Unpadded,
            None => PartOrder::Plain,
        }
    }

    fn key(self, v: &Value) -> Value {
        match (self, v) {
            (PartOrder::Unpadded, v) => crate::cast::bpchar_trim(v.clone()),
            (PartOrder::Plain, v) => v.clone(),
            (PartOrder::Linguistic(c), v) => c.key(v),
        }
    }
}

impl KeyOrder {
    pub(crate) fn of(b: &Binder, table: &TableDef, key: &PartitionKey) -> SqlResult<KeyOrder> {
        if key.strategy == PartitionStrategy::Hash {
            return Ok(KeyOrder(Vec::new()));
        }
        let part = |p: &PartitionKeyPart| {
            let level = Level::new(crate::bind::dml::physical_scope(table, &table.name));
            Ok(match p {
                PartitionKeyPart::Column(slot) => {
                    let c = &level.scope.cols[*slot];
                    PartOrder::of(Collation::of_column(c.collation, &c.ty), &c.ty)
                }
                PartitionKeyPart::Expr(e) => {
                    let ((_, ty), collation) = b.bind_with_collation(e, &Ctx::new(&level))?;
                    PartOrder::of(collation, &ty)
                }
            })
        };
        Ok(KeyOrder(key.parts.iter().map(part).collect::<SqlResult<_>>()?))
    }

    /// The value of key part `i` as it compares.
    pub(crate) fn value(&self, i: usize, v: &Value) -> Value {
        self.0.get(i).copied().unwrap_or(PartOrder::Plain).key(v)
    }

    fn side(&self, bound: &[RangeDatum]) -> Vec<RangeDatum> {
        let datum = |(i, d): (usize, &RangeDatum)| match d {
            RangeDatum::Value(v) => RangeDatum::Value(self.value(i, v)),
            other => other.clone(),
        };
        bound.iter().enumerate().map(datum).collect()
    }

    pub(crate) fn cmp_bounds(&self, a: &[RangeDatum], b: &[RangeDatum]) -> Ordering {
        if self.0.iter().all(|p| *p == PartOrder::Plain) { cmp_bounds(a, b) } else { cmp_bounds(&self.side(a), &self.side(b)) }
    }

    /// The bound with its values as they compare.
    pub(crate) fn bound(&self, bound: &PartitionBound) -> PartitionBound {
        match bound {
            PartitionBound::Range { from, to } => PartitionBound::Range { from: self.side(from), to: self.side(to) },
            PartitionBound::List(values) => PartitionBound::List(values.iter().map(|v| self.value(0, v)).collect()),
            other => other.clone(),
        }
    }

    /// Whether a non-default bound accepts key values.
    fn accepts(&self, bound: &PartitionBound, values: &[Value]) -> bool {
        match bound {
            PartitionBound::Range { .. } | PartitionBound::List(_) if self.0.iter().any(|p| *p != PartOrder::Plain) => {
                accepts(&self.bound(bound), &values.iter().enumerate().map(|(i, v)| self.value(i, v)).collect::<Vec<_>>())
            }
            bound => accepts(bound, values),
        }
    }
}

/// The collation of a key part (`partcollation`); 0 for a type without collations.
pub(crate) fn part_collation(b: &Binder, table: &TableDef, part: &PartitionKeyPart) -> SqlResult<u32> {
    match part {
        PartitionKeyPart::Column(slot) => {
            let c = &table.columns[*slot];
            Ok(crate::bind::ddl::column_collation_oid(&c.ty, c.collation))
        }
        PartitionKeyPart::Expr(e) => Ok(crate::bind::ddl::key_collation(b.catalog, table, &bind_key_expr(b, table, e)?.1, e)),
    }
}

/// The partition key values of a row of `table` (its physical layout).
fn key_values(b: &Binder, table: &TableDef, key: &PartitionKey, row: &Row, ectx: &EvalCtx) -> SqlResult<Vec<Value>> {
    key.parts
        .iter()
        .map(|p| match p {
            PartitionKeyPart::Column(slot) => Ok(row.get(*slot).cloned().unwrap_or(Value::Null)),
            PartitionKeyPart::Expr(e) => {
                let (bound, _) = bind_key_expr(b, table, e)?;
                eval(&bound, row, ectx)
            }
        })
        .collect()
}

/// How a key part prints (`pg_get_partkeydef`, routing errors).
fn key_part_text(catalog: &Catalog, table: &TableDef, part: &PartitionKeyPart, partkeydef: bool) -> String {
    match part {
        PartitionKeyPart::Column(slot) => crate::funcs::string::quote_ident(&table.columns[*slot].name),
        // `key COLLATE name`: the key, with its collation when it is not the key's own.
        PartitionKeyPart::Expr(ir::Expr::Collate { expr, .. }) => {
            let inner = match expr.as_ref() {
                ir::Expr::Column(names) => names.last().and_then(|n| table.column_index(n)).map(PartitionKeyPart::Column),
                _ => None,
            };
            let inner = inner.unwrap_or_else(|| PartitionKeyPart::Expr((**expr).clone()));
            let text = key_part_text(catalog, table, &inner, partkeydef);
            let binder = Binder::new(catalog, &[]);
            let collation = |p: &PartitionKeyPart| part_collation(&binder, table, p).unwrap_or_default();
            match crate::collation::display(catalog, collation(part)) {
                Some(name) if partkeydef && collation(part) != collation(&inner) => format!("{text} COLLATE {name}"),
                _ => text,
            }
        }
        PartitionKeyPart::Expr(e) => {
            let text = crate::deparse::deparse_expr(catalog, table, e).unwrap_or_default();
            // A function call prints as is; other expressions keep their parentheses.
            if partkeydef && !matches!(e, ir::Expr::Function(_)) { format!("({text})") } else { text }
        }
    }
}

/// A key part as the error about a bound's type names it (`transformPartitionBound`): a column by its name,
/// without quotes, an expression on one line. `k COLLATE name` is the column `k`.
fn key_part_name(catalog: &Catalog, table: &TableDef, part: &PartitionKeyPart) -> String {
    let mut expr = match part {
        PartitionKeyPart::Column(slot) => return table.columns[*slot].name.clone(),
        PartitionKeyPart::Expr(e) => e,
    };
    while let ir::Expr::Collate { expr: inner, .. } = expr {
        expr = inner;
    }
    match expr {
        ir::Expr::Column(names) if let Some(name) = names.last() => name.clone(),
        expr => crate::deparse::deparse_expr_on_one_line(catalog, table, expr).unwrap_or_default(),
    }
}

/// `pg_get_partkeydef`: `RANGE (at)`.
pub fn key_definition(catalog: &Catalog, table: &TableDef) -> Option<String> {
    let key = catalog.partition_key(table.oid)?;
    let parts: Vec<String> = key.parts.iter().map(|p| key_part_text(catalog, table, p, true)).collect();
    Some(format!("{} ({})", key.strategy.keyword(), parts.join(", ")))
}

// ---------------------------------------------------------------------------------------------
// Bounds

/// What the values of the bound `spec` are assigned to: the parts of the key of `parent`, with their types and
/// modifiers.
struct BoundKey<'a> {
    spec: &'a ir::PartitionBoundSpec,
    parent: &'a TableDef,
    parts: &'a [PartitionKeyPart],
    types: &'a [(Type, i32)],
}

/// A partition bound constant: bound without columns in scope, assigned to the type and modifier of the
/// key's part `i`. `n` is its place in the bound (see [`crate::bind::at_bound_value`]).
fn bound_value(b: &Binder, e: &ir::Expr, key: &BoundKey, i: usize, n: usize, ectx: &EvalCtx) -> SqlResult<Value> {
    let (ty, typmod) = &key.types[i];
    let (bound, from) = top_ctx(|ctx| b.bind_expr(e, ctx)).map_err(|err| {
        if err.code == code::UNDEFINED_COLUMN {
            SqlError::feature_not_supported("cannot use column reference in partition bound expression").subject_of(&err)
        } else {
            err
        }
    })?;
    if !crate::bind::assignable(b, &from, ty) {
        let column = key_part_name(b.catalog, key.parent, &key.parts[i]);
        let err = SqlError::datatype_mismatch(format!("specified value cannot be cast to type {} for column \"{column}\"", ty.name()));
        return Err(crate::bind::at_bound_value(err, key.spec, n));
    }
    let coerced = crate::bind::coerce_bound(b, bound, &from, ty, *typmod)?;
    eval(&coerced, &[], ectx)
}

fn value_text(v: &Value, ty: &Type) -> String {
    if v.is_null() {
        return "NULL".into();
    }
    let text = pgmem_types::encode(v, ty, Format::Text).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    crate::deparse::unlabeled_const(ty, &text)
}

fn datum_text(d: &RangeDatum, ty: &Type) -> String {
    match d {
        RangeDatum::MinValue => "MINVALUE".into(),
        RangeDatum::MaxValue => "MAXVALUE".into(),
        RangeDatum::Value(v) => value_text(v, ty),
    }
}

/// `pg_get_expr(relpartbound)`: `FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')`.
pub fn bound_text(bound: &PartitionBound, types: &[Type]) -> String {
    let ty = |i: usize| types.get(i).cloned().unwrap_or(Type::Text);
    match bound {
        PartitionBound::Default => "DEFAULT".into(),
        PartitionBound::List(values) => {
            let items: Vec<String> = values.iter().map(|v| value_text(v, &ty(0))).collect();
            format!("FOR VALUES IN ({})", items.join(", "))
        }
        PartitionBound::Range { from, to } => {
            let side = |ds: &[RangeDatum]| ds.iter().enumerate().map(|(i, d)| datum_text(d, &ty(i))).collect::<Vec<_>>().join(", ");
            format!("FOR VALUES FROM ({}) TO ({})", side(from), side(to))
        }
        PartitionBound::Hash { modulus, remainder } => format!("FOR VALUES WITH (modulus {modulus}, remainder {remainder})"),
    }
}

/// The relpartbound text of a partition (with its parent's key types).
pub fn partition_bound_text(catalog: &Catalog, table: &TableDef) -> Option<String> {
    let of = catalog.partition_of(table.oid)?;
    let parent = catalog.table_by_oid(of.parent)?;
    let b = Binder::new(catalog, &[]);
    let types = catalog.partition_key(parent.oid).map(|k| key_types(&b, parent, k).unwrap_or_default()).unwrap_or_default();
    Some(bound_text(&of.bound, &types))
}

fn strategy_word(s: PartitionStrategy) -> &'static str {
    match s {
        PartitionStrategy::Range => "range",
        PartitionStrategy::List => "list",
        PartitionStrategy::Hash => "hash",
    }
}

/// `FROM` or `TO` (`which`) of a range bound; `first` is the place of its first value in the bound.
fn range_side(
    b: &Binder,
    items: &[ir::RangeBoundSpec],
    key: &BoundKey,
    which: &str,
    first: usize,
    ectx: &EvalCtx,
) -> SqlResult<Vec<RangeDatum>> {
    if items.len() != key.types.len() {
        return Err(bad_bound(format!("{which} must specify exactly one value per partitioning column")));
    }
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        out.push(match item {
            ir::RangeBoundSpec::MinValue => RangeDatum::MinValue,
            ir::RangeBoundSpec::MaxValue => RangeDatum::MaxValue,
            ir::RangeBoundSpec::Expr(e) => {
                let v = bound_value(b, e, key, i, first + i, ectx)?;
                if v.is_null() {
                    return Err(bad_bound("cannot specify NULL in range bound"));
                }
                RangeDatum::Value(v)
            }
        });
    }
    // After MINVALUE / MAXVALUE every datum must be the same infinity.
    for w in out.windows(2) {
        match (&w[0], &w[1]) {
            (RangeDatum::MinValue, d) if *d != RangeDatum::MinValue => {
                return Err(bad_bound("every bound following MINVALUE must also be MINVALUE"));
            }
            (RangeDatum::MaxValue, d) if *d != RangeDatum::MaxValue => {
                return Err(bad_bound("every bound following MAXVALUE must also be MAXVALUE"));
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Compares two range bound tuples (`partition_rbound_cmp`, without the lower/upper tie-break).
fn cmp_bounds(a: &[RangeDatum], b: &[RangeDatum]) -> Ordering {
    let rank = |d: &RangeDatum| match d {
        RangeDatum::MinValue => 0,
        RangeDatum::Value(_) => 1,
        RangeDatum::MaxValue => 2,
    };
    for (x, y) in a.iter().zip(b) {
        match rank(x).cmp(&rank(y)) {
            Ordering::Equal => {}
            other => return other,
        }
        match (x, y) {
            (RangeDatum::Value(x), RangeDatum::Value(y)) => match compare_values(x, y).unwrap_or(Ordering::Equal) {
                Ordering::Equal => {}
                other => return other,
            },
            _ => return Ordering::Equal,
        }
    }
    Ordering::Equal
}

/// Compares a bound tuple with a key tuple.
fn cmp_bound_key(bound: &[RangeDatum], key: &[Value]) -> Ordering {
    for (d, v) in bound.iter().zip(key) {
        match d {
            RangeDatum::MinValue => return Ordering::Less,
            RangeDatum::MaxValue => return Ordering::Greater,
            RangeDatum::Value(x) => match compare_values(x, v).unwrap_or(Ordering::Equal) {
                Ordering::Equal => {}
                other => return other,
            },
        }
    }
    Ordering::Equal
}

/// A partition bound from its specification, checked against the key.
pub(crate) fn bind_bound(
    b: &Binder,
    parent: &TableDef,
    key: &PartitionKey,
    spec: &ir::PartitionBoundSpec,
    name: &str,
    ectx: &EvalCtx,
) -> SqlResult<PartitionBound> {
    let types = key_types(b, parent, key)?;
    let typmods = key_typmods(b.catalog, parent, key, &types);
    let types: Vec<(Type, i32)> = types.into_iter().zip(typmods).collect();
    let bound_key = BoundKey { spec, parent, parts: &key.parts, types: &types };
    let wrong = || bad_bound(format!("invalid bound specification for a {} partition", strategy_word(key.strategy)));
    Ok(match spec {
        ir::PartitionBoundSpec::Default if key.strategy == PartitionStrategy::Hash => {
            return Err(bad_bound("a hash-partitioned table may not have a default partition"));
        }
        ir::PartitionBoundSpec::Default => PartitionBound::Default,
        ir::PartitionBoundSpec::In(values) => {
            if key.strategy != PartitionStrategy::List {
                return Err(wrong());
            }
            let order = KeyOrder::of(b, parent, key)?;
            let mut out: Vec<Value> = Vec::new();
            for (n, e) in values.iter().enumerate() {
                let v = bound_value(b, e, &bound_key, 0, n, ectx)?;
                if !out.iter().any(|x| same_value(&order.value(0, x), &order.value(0, &v))) {
                    out.push(v);
                }
            }
            PartitionBound::List(out)
        }
        ir::PartitionBoundSpec::Range { from, to } => {
            if key.strategy != PartitionStrategy::Range {
                return Err(wrong());
            }
            let places = from.len();
            let from = range_side(b, from, &bound_key, "FROM", 0, ectx)?;
            let to = range_side(b, to, &bound_key, "TO", places, ectx)?;
            if KeyOrder::of(b, parent, key)?.cmp_bounds(&from, &to) != Ordering::Less {
                let side =
                    |ds: &[RangeDatum]| ds.iter().enumerate().map(|(i, d)| datum_text(d, &types[i].0)).collect::<Vec<_>>().join(", ");
                return Err(bad_definition(format!("empty range bound specified for partition \"{name}\"")).with_detail(format!(
                    "Specified lower bound ({}) is greater than or equal to upper bound ({}).",
                    side(&from),
                    side(&to)
                )));
            }
            PartitionBound::Range { from, to }
        }
        ir::PartitionBoundSpec::Hash { modulus, remainder } => {
            if key.strategy != PartitionStrategy::Hash {
                return Err(wrong());
            }
            let modulus = u32::try_from(*modulus)
                .ok()
                .filter(|m| *m > 0)
                .ok_or_else(|| bad_bound("modulus for hash partition must be an integer value greater than zero"))?;
            let remainder = u32::try_from(*remainder).unwrap_or(u32::MAX);
            if remainder >= modulus {
                return Err(bad_bound("remainder for hash partition must be less than modulus"));
            }
            PartitionBound::Hash { modulus, remainder }
        }
    })
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a.is_null(), b.is_null()) {
        (true, true) => true,
        (false, false) => compare_values(a, b).is_ok_and(|o| o == Ordering::Equal),
        _ => false,
    }
}

/// Rejects a bound that overlaps a sibling's (`check_new_partition_bound`).
pub(crate) fn check_overlap(
    b: &Binder,
    catalog: &Catalog,
    parent: &TableDef,
    key: &PartitionKey,
    bound: &PartitionBound,
    name: &str,
) -> SqlResult<()> {
    let order = KeyOrder::of(b, parent, key)?;
    let overlap = |other: &str| bad_definition(format!("partition \"{name}\" would overlap partition \"{other}\""));
    for (sibling, of) in catalog.partitions(parent.oid) {
        match (bound, &of.bound) {
            (PartitionBound::Default, PartitionBound::Default) => {
                return Err(bad_definition(format!("partition \"{name}\" conflicts with existing default partition \"{}\"", sibling.name)));
            }
            (PartitionBound::List(new), PartitionBound::List(old))
                if new.iter().any(|v| old.iter().any(|o| same_value(&order.value(0, v), &order.value(0, o)))) =>
            {
                return Err(overlap(&sibling.name));
            }
            (PartitionBound::Range { from, to }, PartitionBound::Range { from: of_from, to: of_to })
                if order.cmp_bounds(from, of_to) == Ordering::Less && order.cmp_bounds(of_from, to) == Ordering::Less =>
            {
                return Err(overlap(&sibling.name));
            }
            (PartitionBound::Hash { modulus, remainder }, PartitionBound::Hash { modulus: m, remainder: r }) => {
                let (small, large) = if modulus <= m { (*modulus, *m) } else { (*m, *modulus) };
                if large % small != 0 {
                    let detail = if modulus < m {
                        format!("The new modulus {modulus} is not a factor of {m}, the modulus of existing partition \"{}\".", sibling.name)
                    } else {
                        format!(
                            "The new modulus {modulus} is not divisible by {m}, the modulus of existing partition \"{}\".",
                            sibling.name
                        )
                    };
                    return Err(
                        bad_definition("every hash partition modulus must be a factor of the next larger modulus").with_detail(detail)
                    );
                }
                if remainder % small == r % small {
                    return Err(overlap(&sibling.name));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether a non-default bound accepts key values.
pub(crate) fn accepts(bound: &PartitionBound, values: &[Value]) -> bool {
    match bound {
        PartitionBound::Default => false,
        PartitionBound::List(items) => values.first().is_some_and(|v| items.iter().any(|i| same_value(i, v))),
        // A NULL key goes to the default partition only.
        PartitionBound::Range { from, to } => {
            !values.iter().any(Value::is_null)
                && cmp_bound_key(from, values) != Ordering::Greater
                && cmp_bound_key(to, values) == Ordering::Greater
        }
        PartitionBound::Hash { modulus, remainder } => row_hash(values) % u64::from(*modulus) == u64::from(*remainder),
    }
}

// ---------------------------------------------------------------------------------------------
// Hash partitioning (`compute_partition_hash_value` with the types' extended hash functions)

const HASH_PARTITION_SEED: u64 = 0x7A5B_2236_7996_DCFD;

fn hashable(t: &Type) -> bool {
    matches!(
        t.base(),
        Type::Int2
            | Type::Int4
            | Type::Int8
            | Type::Text
            | Type::Varchar
            | Type::Bpchar
            | Type::Name
            | Type::Bool
            | Type::Date
            | Type::Timestamp
            | Type::Timestamptz
            | Type::Uuid
            | Type::Bytea
            | Type::Oid
            | Type::Char
    )
}

#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
fn hash_value(v: &Value, _ty: &Type) -> Option<u64> {
    use crate::funcs::misc::{hash_bytes_extended, hash_uint32_extended};
    let seed = HASH_PARTITION_SEED;
    let int8 = |n: i64| {
        let lo = n as u32;
        let hi = (n >> 32) as u32;
        hash_uint32_extended(lo ^ if n >= 0 { hi } else { !hi }, seed)
    };
    Some(match v {
        Value::Int2(n) => hash_uint32_extended(i32::from(*n) as u32, seed),
        Value::Int4(n) => hash_uint32_extended(*n as u32, seed),
        Value::Int8(n) => int8(*n),
        Value::Oid(n) => hash_uint32_extended(*n, seed),
        Value::Bool(b) => hash_uint32_extended(u32::from(*b), seed),
        Value::Date(d) => hash_uint32_extended(*d as u32, seed),
        Value::Timestamp(t) | Value::Timestamptz(t) => int8(*t),
        Value::Text(s) => hash_bytes_extended(s.trim_end_matches(' ').as_bytes(), seed),
        Value::Uuid(u) => hash_bytes_extended(u, seed),
        Value::Bytea(b) => hash_bytes_extended(b, seed),
        _ => return None,
    })
}

fn row_hash(values: &[Value]) -> u64 {
    let mut h: u64 = 0;
    for v in values.iter().filter(|v| !v.is_null()) {
        let x = hash_value(v, &v.natural_type()).unwrap_or(0);
        // hash_combine64
        h ^= x.wrapping_add(0x49a0_f4dd_15e5_a8e3).wrapping_add(h << 54).wrapping_add(h >> 7);
    }
    h
}

// ---------------------------------------------------------------------------------------------
// Rows

/// A row of `from` in `to`'s physical layout (columns matched by name).
pub(crate) fn remap(row: &Row, from: &TableDef, to: &TableDef) -> Row {
    if from.columns.len() == to.columns.len()
        && from.columns.iter().zip(&to.columns).all(|(a, b)| a.name == b.name && a.dropped == b.dropped)
    {
        return row.clone();
    }
    to.columns
        .iter()
        .map(|c| {
            if c.dropped {
                return Value::Null;
            }
            from.live_columns().find(|(_, f)| f.name == c.name).and_then(|(i, _)| row.get(i).cloned()).unwrap_or(Value::Null)
        })
        .collect()
}

fn routing_error(catalog: &Catalog, table: &TableDef, key: &PartitionKey, values: &[Value], b: &Binder) -> SqlError {
    let names: Vec<String> = key.parts.iter().map(|p| key_part_text(catalog, table, p, false)).collect();
    let types = key_types(b, table, key).unwrap_or_default();
    let vals: Vec<String> = values
        .iter()
        .zip(types.iter().chain(std::iter::repeat(&Type::Text)))
        .map(|(v, t)| {
            if v.is_null() {
                "null".to_owned()
            } else {
                pgmem_types::encode(v, t, Format::Text).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
            }
        })
        .collect();
    let keys = key.parts.iter().map(|p| match p {
        pgmem_catalog::PartitionKeyPart::Column(c) => Some(*c),
        pgmem_catalog::PartitionKeyPart::Expr(_) => None,
    });
    let detail = crate::detail_privileges::key_visible(table.oid, keys)
        .then(|| format!("Partition key of the failing row contains ({}) = ({}).", names.join(", "), vals.join(", ")));
    crate::dml::with_detail(
        SqlError::new(code::CHECK_VIOLATION, format!("no partition of relation \"{}\" found for row", table.name)),
        detail,
    )
    .with_table(table.name.clone())
}

/// The direct partition of `parent` a row (in `parent`'s layout) belongs to.
fn choose_partition(catalog: &Catalog, b: &Binder, parent: &TableDef, row: &Row, ectx: &EvalCtx) -> SqlResult<Arc<TableDef>> {
    let Some(key) = catalog.partition_key(parent.oid) else {
        return Err(SqlError::internal("routing into a table that is not partitioned"));
    };
    let values = key_values(b, parent, key, row, ectx)?;
    let order = KeyOrder::of(b, parent, key)?;
    let parts = catalog.partitions(parent.oid);
    if let Some((t, _)) = parts.iter().find(|(_, of)| order.accepts(&of.bound, &values)) {
        return Ok(Arc::clone(t));
    }
    if let Some((t, _)) = parts.iter().find(|(_, of)| of.bound == PartitionBound::Default) {
        return Ok(Arc::clone(t));
    }
    Err(routing_error(catalog, parent, key, &values, b))
}

/// The leaf partition a row of the partitioned table `root` (its layout) goes to.
pub(crate) fn route(catalog: &Catalog, b: &Binder, root: &TableDef, row: &Row, ectx: &EvalCtx) -> SqlResult<(Arc<TableDef>, Row)> {
    let mut table = Arc::new(root.clone());
    let mut row = row.clone();
    while catalog.is_partitioned(table.oid) {
        let child = choose_partition(catalog, b, &table, &row, ectx)?;
        row = remap(&row, &table, &child);
        table = child;
    }
    Ok((table, row))
}

/// Whether a row of partition `table` satisfies its partition constraint (and its
/// ancestors').
pub(crate) fn satisfies_constraint(catalog: &Catalog, table: &TableDef, row: &Row, ectx: &EvalCtx) -> SqlResult<bool> {
    let b = Binder::new(catalog, &[]);
    let mut table = table.clone();
    let mut row = row.clone();
    while let Some(of) = catalog.partition_of(table.oid) {
        let Some(parent) = catalog.table_by_oid(of.parent) else { return Ok(true) };
        let Some(key) = catalog.partition_key(parent.oid) else { return Ok(true) };
        let prow = remap(&row, &table, parent);
        let values = key_values(&b, parent, key, &prow, ectx)?;
        let order = KeyOrder::of(&b, parent, key)?;
        let ok = match &of.bound {
            PartitionBound::Default => {
                !catalog.partitions(parent.oid).iter().any(|(t, o)| t.oid != table.oid && order.accepts(&o.bound, &values))
            }
            bound => order.accepts(bound, &values),
        };
        if !ok {
            return Ok(false);
        }
        table = (**parent).clone();
        row = prow;
    }
    Ok(true)
}

pub(crate) fn constraint_error(table: &TableDef, row: &Row) -> SqlError {
    crate::dml::with_detail(
        SqlError::new(code::CHECK_VIOLATION, format!("new row for relation \"{}\" violates partition constraint", table.name)),
        crate::dml::failing_row(table, row),
    )
    .with_table(table.name.clone())
}

/// `ON CONFLICT DO UPDATE` gave the row a partition key of another partition.
pub(crate) fn on_conflict_move_error() -> SqlError {
    SqlError::new(code::FEATURE_NOT_SUPPORTED, "invalid ON UPDATE specification")
        .with_detail("The result tuple would appear in a different partition than the original tuple.")
}

/// The rows of a partitioned table, read from its leaves in its layout: (leaf, row id, row).
pub(crate) fn scan(txn: &Txn, table: pgmem_catalog::Oid) -> Option<Vec<(pgmem_catalog::Oid, RowId, Row)>> {
    let catalog = txn.catalog();
    if !catalog.is_partitioned(table) {
        return None;
    }
    let root = catalog.table_by_oid(table)?;
    let mut out = Vec::new();
    for leaf in catalog.partition_leaves(table) {
        txn.note_read(leaf.oid);
        let rows = txn.scan(leaf.oid);
        // A statement locks the partitions it reads, not those it prunes.
        if txn.has_lock_on(leaf.oid) {
            txn.count_seq_scan(leaf.oid, rows.len());
        }
        for (id, mut row) in rows {
            crate::dml::pad(&mut row, &leaf);
            out.push((leaf.oid, id, remap(&row, &leaf, root)));
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// DDL

/// The rows of a (possibly partitioned) table a new partition bound is checked against, in its own layout.
fn table_rows(txn: &Txn, table: &TableDef) -> Vec<Row> {
    let catalog = txn.catalog();
    if !catalog.is_partitioned(table.oid) {
        return crate::ddl::rows_to_check(txn, table).into_iter().map(|(_, r)| r).collect();
    }
    let leaves = catalog.partition_leaves(table.oid);
    leaves.iter().for_each(|leaf| txn.note_read(leaf.oid));
    // The table itself, which has no rows, tells whether a leaf came or went.
    let oids: Vec<pgmem_catalog::Oid> = std::iter::once(table.oid).chain(leaves.iter().map(|l| l.oid)).collect();
    let rows = txn.scan_to_check(&oids).into_iter().skip(1);
    let mut out = Vec::new();
    for (leaf, rows) in leaves.iter().zip(rows) {
        txn.count_seq_scan(leaf.oid, rows.len());
        for (_, mut row) in rows {
            crate::dml::pad(&mut row, leaf);
            out.push(remap(&row, leaf, table));
        }
    }
    out
}

/// A new non-default partition may not take rows the default partition holds.
fn check_default_rows(txn: &Txn, parent: &TableDef, bound: &PartitionBound, ectx: &EvalCtx) -> SqlResult<()> {
    if *bound == PartitionBound::Default {
        return Ok(());
    }
    let catalog = txn.catalog();
    let Some((default, _)) = catalog.partitions(parent.oid).into_iter().find(|(_, o)| o.bound == PartitionBound::Default) else {
        return Ok(());
    };
    let Some(key) = catalog.partition_key(parent.oid) else { return Ok(()) };
    let b = Binder::new(catalog, &[]);
    let order = KeyOrder::of(&b, parent, key)?;
    for row in table_rows(txn, &default) {
        let values = key_values(&b, parent, key, &remap(&row, &default, parent), ectx)?;
        if order.accepts(bound, &values) {
            return Err(SqlError::new(
                code::CHECK_VIOLATION,
                format!("updated partition constraint for default partition \"{}\" would be violated by some row", default.name),
            ));
        }
    }
    Ok(())
}

fn partitioned_parent(catalog: &Catalog, name: &ir::ObjectName) -> SqlResult<(Arc<TableDef>, PartitionKey)> {
    let parent = match catalog.lookup_relation(name)? {
        Some(Relation::Table(t)) => t,
        Some(r) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", r.name()))),
        None => return Err(catalog.missing_relation(name)),
    };
    let key =
        catalog.partition_key(parent.oid).cloned().ok_or_else(|| bad_definition(format!("\"{}\" is not partitioned", parent.name)))?;
    Ok((parent, key))
}

/// Index name for a partition's copy of a parent index (`<partition>_pkey`, `_key`, `_excl`, `_idx`),
/// derived from its keys and `INCLUDE` columns as `CREATE INDEX` names its own.
fn partition_index_name(catalog: &Catalog, parent: &TableDef, table: &TableDef, idx: &IndexDef, taken: &[String]) -> String {
    let keys: Vec<String> = if idx.exprs.is_empty() {
        idx.columns.iter().map(|c| table.columns[*c].name.clone()).collect()
    } else {
        idx.exprs.iter().map(crate::bind::like_key_name).collect()
    };
    let include: Vec<String> = idx.include.iter().map(|c| table.columns[*c].name.clone()).collect();
    let names = crate::bind::ddl::index_name_columns(keys, &include);
    let temporal_key =
        parent.constraints.iter().any(|c| c.name == idx.name && matches!(c.kind, ConstraintKind::Exclude { temporal: Some(true), .. }));
    let primary = idx.primary || temporal_key;
    let cols: Vec<&str> = if primary { Vec::new() } else { names.iter().map(String::as_str).collect() };
    let label = if primary {
        "pkey"
    } else if crate::partition_index::exclusion(parent, idx).is_some() {
        // UNIQUE (... WITHOUT OVERLAPS) too: PostgreSQL copies it with its exclusion operators.
        "excl"
    } else if crate::partition_index::is_constraint_index(parent, idx) {
        "key"
    } else {
        "idx"
    };
    catalog.choose_relation_name(&table.schema, &table.name, &cols, label, taken)
}

/// Copies the parent's indexes (and their key constraints) to a partition whose slots map
/// `slot_of(parent slot)`, except those an existing index of the partition can stand for.
/// Returns (partition index name, parent index OID) for each index to attach.
/// `only`: the parent indexes to consider (all if None).
pub(crate) fn clone_indexes(
    catalog: &Catalog,
    parent: &TableDef,
    part: &mut TableDef,
    only: Option<&[pgmem_catalog::Oid]>,
    slot_of: &dyn Fn(usize) -> Option<usize>,
) -> Vec<(String, pgmem_catalog::Oid)> {
    let mut taken: Vec<String> = part.indexes.iter().map(|i| i.name.clone()).collect();
    taken.push(part.name.clone());
    let mut links = Vec::new();
    let plan: Vec<(IndexDef, Option<pgmem_catalog::Oid>)> =
        crate::partition_index::plan_partition_indexes(catalog, parent, part, only).into_iter().map(|(i, f)| (i.clone(), f)).collect();
    for (idx, existing) in plan {
        if let Some(found) = existing.and_then(|o: pgmem_catalog::Oid| part.indexes.iter().find(|i| i.oid == o)) {
            links.push((found.name.clone(), idx.oid));
            continue;
        }
        let Some(columns) = idx.columns.iter().map(|c| slot_of(*c)).collect::<Option<Vec<usize>>>() else { continue };
        let Some(include) = idx.include.iter().map(|c| slot_of(*c)).collect::<Option<Vec<usize>>>() else { continue };
        let name = partition_index_name(
            catalog,
            parent,
            part,
            &IndexDef { columns: columns.clone(), include: include.clone(), ..idx.clone() },
            &taken,
        );
        taken.push(name.clone());
        links.push((name.clone(), idx.oid));
        let constraint = parent.index_constraint(&idx.name).cloned();
        if let Some(mut c) = constraint {
            c.name.clone_from(&name);
            c.oid = 0;
            c.kind = match c.kind {
                ConstraintKind::PrimaryKey { .. } => ConstraintKind::PrimaryKey { columns: columns.clone() },
                ConstraintKind::Unique { nulls_not_distinct, .. } => {
                    ConstraintKind::Unique { columns: columns.clone(), nulls_not_distinct }
                }
                other => other,
            };
            part.constraints.push(c);
        }
        part.indexes.push(IndexDef { oid: 0, name, columns, include, stattargets: Vec::new(), valid: true, ready: true, ..idx.clone() });
    }
    links
}

/// `CREATE TABLE name PARTITION OF parent [(constraints)] FOR VALUES ... [PARTITION BY ...]`.
pub(crate) fn create_partition(
    ct: &ir::CreateTable,
    txn: &mut Txn,
    binder: &Binder,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let Some((parent_name, spec)) = &ct.options.partition_of else { return Err(SqlError::internal("not a partition")) };
    let catalog = Arc::new(txn.catalog().clone());
    let (parent, key) = partitioned_parent(&catalog, parent_name)?;
    let schema = catalog.creation_schema(&ct.name)?;
    let name = ct.name.base().to_owned();
    if catalog.relation(&schema, &name).is_some() {
        if ct.if_not_exists {
            return Ok(crate::ddl::notice("CREATE TABLE", code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists, skipping")));
        }
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists")));
    }
    let b = Binder::new(&catalog, &[]);
    let bound = {
        let ectx = EvalCtx::new(txn, &[], env, state);
        let bound = bind_bound(&b, &parent, &key, spec, &name, &ectx)?;
        check_overlap(&b, &catalog, &parent, &key, &bound, &name)?;
        check_default_rows(txn, &parent, &bound, &ectx)?;
        bound
    };
    // The partition has the parent's live columns (not its dropped slots, so attnums may
    // differ from the parent's), CHECK and foreign key constraints, and its own copies of the
    // parent's indexes. `slots[parent slot]` is the partition's slot for that column.
    let mut slots = vec![None; parent.columns.len()];
    for (i, (slot, _)) in parent.live_columns().enumerate() {
        slots[slot] = Some(i);
    }
    let slot_of = |s: usize| slots.get(s).copied().flatten();
    let map = |cols: &[usize]| cols.iter().filter_map(|c| slot_of(*c)).collect::<Vec<usize>>();
    let (reloptions, toast_reloptions) = crate::reloptions::table(&ct.options.reloptions, false)?;
    let mut table = TableDef {
        oid: 0,
        schema,
        name: name.clone(),
        // A partition's NOT NULL constraints keep the parent's names; a new partition holds no
        // rows, so its copies carry no "missing" default (`atthasmissing` is false).
        columns: parent
            .live_columns()
            .map(|(_, c)| {
                let mut c = c.clone();
                c.forget_missing();
                c.ndims = 0;
                if c.not_null {
                    c.not_null_name =
                        Some(c.not_null_name.unwrap_or_else(|| crate::catalog_views::not_null_constraint_name(&parent.name, &c.name)));
                }
                c
            })
            .collect(),
        constraints: parent
            .constraints
            .iter()
            .filter(|c| matches!(c.kind, ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. }))
            .cloned()
            .map(|mut c| {
                c.oid = 0;
                if matches!(c.kind, ConstraintKind::Check { .. }) {
                    // MergeAttributes copies a parent's NOT VALID check as validated.
                    c.validated = true;
                }
                if let ConstraintKind::ForeignKey { columns, delete_set_columns, .. } = &mut c.kind {
                    *columns = map(columns);
                    *delete_set_columns = map(delete_set_columns);
                }
                c
            })
            .collect(),
        indexes: Vec::new(),
        matview: None,
        of_type: None,
        unlogged: ct.options.unlogged,
        replident: 'd',
        reloptions,
        toast_reloptions,
        has_toast_relation: false,
    };
    let mut seen_columns = Vec::new();
    let mut column_constraints = Vec::new();
    let mut not_null_overrides = Vec::new();
    let mut auto_not_null: Vec<usize> = Vec::new();
    let parent_not_null: Vec<bool> = table.columns.iter().map(|c| c.not_null && !c.not_null_no_inherit).collect();
    for c in &ct.columns {
        apply_column_options(
            &b,
            &catalog,
            &mut table,
            c,
            &mut seen_columns,
            &mut column_constraints,
            &mut not_null_overrides,
            &mut auto_not_null,
        )?;
    }
    // Table-level NOT NULL constraints in the partition's option list are local to the
    // partition (Postgres' MergeAttributes applies them to the inherited column).
    for con in &ct.constraints {
        if let ir::TableConstraintKind::NotNull(column) = &con.kind {
            let slot = table.column_index(column).ok_or_else(|| SqlError::undefined_column(&format!("\"{column}\"")))?;
            let inherited_nn = parent_not_null.get(slot).copied().unwrap_or(false);
            if con.timing.no_inherit && inherited_nn {
                return Err(SqlError::datatype_mismatch(format!(
                    "cannot define not-null constraint with NO INHERIT on column \"{column}\""
                ))
                .with_detail("The column has an inherited not-null constraint."));
            }
            table.columns[slot].not_null = true;
            table.columns[slot].not_null_name = con.name.clone();
            if con.name.is_none() {
                auto_not_null.push(slot);
            }
            table.columns[slot].not_null_no_inherit = con.timing.no_inherit;
            table.columns[slot].not_null_validated = true;
            let count = i16::from(inherited_nn && !con.timing.no_inherit);
            not_null_overrides.push((slot, Inherited { count, local: true }));
        }
    }
    let mut occupied: Vec<String> = table.constraints.iter().map(|c| c.name.clone()).collect();
    occupied.extend(table.live_columns().filter(|(_, c)| c.not_null).filter_map(|(_, c)| c.not_null_name.clone()));
    occupied.extend(column_constraints.iter().filter_map(|c| c.name.clone()));
    occupied
        .extend(ct.constraints.iter().filter(|c| !matches!(c.kind, ir::TableConstraintKind::NotNull(_))).filter_map(|c| c.name.clone()));
    for slot in auto_not_null {
        if table.columns[slot].not_null && table.columns[slot].not_null_name.is_none() {
            let column = table.columns[slot].name.clone();
            let name = crate::bind::ddl::choose_not_null_name(&catalog, &table.schema, &table.name, &column, &mut occupied);
            table.columns[slot].not_null_name = Some(name);
        }
    }
    crate::bind::ddl::check_not_null_names(&table)?;
    table.has_toast_relation = ct.options.partition_by.is_none() && crate::reloptions::table_needs_toast(&table);
    if !table.has_toast_relation {
        table.toast_reloptions.clear();
    }
    let index_links = clone_indexes(&catalog, &parent, &mut table, None, &slot_of);
    let sub_key = ct.options.partition_by.as_ref().map(|p| bind_key(&b, &table, p)).transpose()?;
    let cat = txn.catalog_mut();
    crate::ddl::assign_oids(cat, &mut table);
    let oid = table.oid;
    cat.create_table(table)?;
    cat.set_partition_of(oid, Some(PartitionOf { parent: parent.oid, bound }));
    for (slot, inh) in not_null_overrides {
        cat.set_not_null_inheritance_explicit(oid, slot, inh);
    }
    cat.set_partition_key(oid, sub_key);
    crate::partition_index::link_by_name(cat, oid, &index_links);
    crate::scan_counts::created(txn, oid);
    let created = txn.catalog().table_by_oid(oid).cloned().ok_or_else(|| SqlError::internal("partition vanished"))?;
    crate::partition_fk::link_copies(txn.catalog_mut(), &parent, &created);
    crate::triggers::clone_to_partition(txn, parent.oid, &created)?;
    let qualified = created.qualified();
    column_constraints.extend(ct.constraints.iter().filter(|c| !matches!(c.kind, ir::TableConstraintKind::NotNull(_))).cloned());
    for con in crate::bind::keys::merge_keys(column_constraints) {
        let action = ir::AlterTableAction::AddConstraint(con);
        // Through the inheritance path, which records NO INHERIT (a new partition has no children).
        crate::inherit::alter(txn, &qualified, &action, false, env, state)?;
    }
    let _ = binder;
    Ok(QueryResult { tag: "CREATE TABLE".into(), ..Default::default() })
}

/// Column options in `PARTITION OF parent (col WITH OPTIONS ...)`: `MergeAttributes` applies
/// them to the partition's copy of the parent column. Table constraints they imply are
/// returned for `ALTER TABLE ... ADD CONSTRAINT` after the partition exists.
#[allow(clippy::too_many_arguments)]
fn apply_column_options(
    b: &Binder,
    catalog: &Catalog,
    table: &mut TableDef,
    c: &ir::ColumnDef,
    seen: &mut Vec<String>,
    pending: &mut Vec<ir::TableConstraint>,
    not_null_overrides: &mut Vec<(usize, Inherited)>,
    auto_not_null: &mut Vec<usize>,
) -> SqlResult<()> {
    if seen.iter().any(|name| name == &c.name) {
        return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{}\" specified more than once", c.name)));
    }
    seen.push(c.name.clone());
    let slot = table.column_index(&c.name).ok_or_else(|| SqlError::undefined_column(&format!("\"{}\"", c.name)))?;
    let parent_generated = table.columns[slot].generated.is_some();
    let parent_not_null = table.columns[slot].not_null;
    let has_default = c.constraints.iter().any(|con| matches!(con.kind, ir::ColumnConstraintKind::Default(_)));
    let has_generated = c.constraints.iter().any(|con| matches!(con.kind, ir::ColumnConstraintKind::Generated { .. }));
    if has_default && has_generated {
        return Err(SqlError::syntax(format!(
            "both default and generation expression specified for column \"{}\" of table \"{}\"",
            c.name, table.name
        )));
    }
    let mut generated = false;
    for con in &c.constraints {
        match &con.kind {
            ir::ColumnConstraintKind::NotNull => {
                if con.timing.no_inherit && parent_not_null {
                    return Err(SqlError::datatype_mismatch(format!(
                        "cannot define not-null constraint with NO INHERIT on column \"{}\"",
                        c.name
                    ))
                    .with_detail("The column has an inherited not-null constraint."));
                }
                table.columns[slot].not_null = true;
                table.columns[slot].not_null_name = con.name.clone();
                if con.name.is_none() {
                    auto_not_null.push(slot);
                }
                table.columns[slot].not_null_no_inherit = con.timing.no_inherit;
                table.columns[slot].not_null_validated = true;
                let count = i16::from(parent_not_null);
                not_null_overrides.push((slot, Inherited { count, local: true }));
            }
            ir::ColumnConstraintKind::Null | ir::ColumnConstraintKind::Collate(_) => {}
            ir::ColumnConstraintKind::Default(e) => {
                if parent_generated {
                    return Err(SqlError::new(
                        code::INVALID_COLUMN_DEFINITION,
                        format!("column \"{}\" inherits from generated column but specifies default", c.name),
                    ));
                }
                let mut e = e.clone();
                let col = &table.columns[slot];
                crate::bind::ddl::store_regclass_literals(catalog, &col.ty, &mut e);
                crate::bind::ddl::check_default_binds(b, col, &e)?;
                table.columns[slot].default = Some(e);
            }
            ir::ColumnConstraintKind::Generated { expr, kind } => {
                if !parent_generated {
                    return Err(SqlError::new(
                        code::INVALID_COLUMN_DEFINITION,
                        format!("child column \"{}\" specifies generation expression", c.name),
                    )
                    .with_hint("A child table column cannot be generated unless its parent column is."));
                }
                let mut expr = expr.clone();
                crate::bind::ddl::normalize_generated_expr(&table.name, &mut expr);
                table.columns[slot].generated = Some(expr);
                table.columns[slot].generated_kind = *kind;
                generated = true;
            }
            ir::ColumnConstraintKind::Storage(_) | ir::ColumnConstraintKind::Compression(_) => {
                return Err(SqlError::syntax("syntax error"));
            }
            ir::ColumnConstraintKind::Identity { .. } => {
                return Err(SqlError::feature_not_supported("identity columns are not supported on partitions"));
            }
            kind => {
                let table_kind = match kind {
                    ir::ColumnConstraintKind::PrimaryKey => ir::TableConstraintKind::PrimaryKey(vec![c.name.clone()]),
                    ir::ColumnConstraintKind::Unique { nulls_not_distinct } => {
                        ir::TableConstraintKind::Unique { columns: vec![c.name.clone()], nulls_not_distinct: *nulls_not_distinct }
                    }
                    ir::ColumnConstraintKind::Check(e) => ir::TableConstraintKind::Check(e.clone()),
                    ir::ColumnConstraintKind::References(r) => {
                        ir::TableConstraintKind::ForeignKey { columns: vec![c.name.clone()], references: r.clone() }
                    }
                    _ => continue,
                };
                pending.push(ir::TableConstraint {
                    name: con.name.clone(),
                    kind: table_kind,
                    timing: con.timing,
                    reloptions: con.reloptions.clone(),
                    include: Vec::new(),
                });
            }
        }
    }
    if generated {
        crate::bind::ddl::check_generated(b, table, slot)?;
    }
    Ok(())
}

/// `ALTER TABLE parent ATTACH PARTITION name FOR VALUES ...`.
pub(crate) fn attach(
    parent_name: &pgmem_catalog::QualName,
    partition: &ir::ObjectName,
    spec: &ir::PartitionBoundSpec,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let catalog = Arc::new(txn.catalog().clone());
    let parent = catalog.table_q(parent_name).cloned().ok_or_else(|| SqlError::undefined_table(&parent_name.name))?;
    let key = catalog
        .partition_key(parent.oid)
        .cloned()
        .ok_or_else(|| SqlError::new(code::WRONG_OBJECT_TYPE, format!("table \"{}\" is not partitioned", parent.name)))?;
    let part = match catalog.lookup_relation(partition)? {
        Some(Relation::Table(t)) if t.matview.is_none() => t,
        Some(r) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", r.name()))),
        None => return Err(SqlError::undefined_table(&partition.to_string())),
    };
    if catalog.partition_of(part.oid).is_some() {
        return Err(bad_definition(format!("\"{}\" is already a partition", part.name)));
    }
    if part.of_type.is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot attach a typed table as partition"));
    }
    if part.oid == parent.oid || catalog.partition_ancestors(parent.oid).contains(&part.oid) {
        return Err(SqlError::new(code::DUPLICATE_TABLE, "circular inheritance not allowed")
            .with_detail(format!("\"{}\" is already a child of \"{}\".", parent.name, part.name)));
    }
    check_attach_columns(&catalog, &parent, &part)?;
    crate::inherit::check_inheritable_checks(&catalog, &part, &parent)?;
    let b = Binder::new(&catalog, &[]);
    let bound = {
        let ectx = EvalCtx::new(txn, &[], env, state);
        let bound = bind_bound(&b, &parent, &key, spec, &part.name, &ectx)?;
        check_overlap(&b, &catalog, &parent, &key, &bound, &part.name)?;
        check_default_rows(txn, &parent, &bound, &ectx)?;
        bound
    };
    // Existing rows must satisfy the new partition constraint.
    let mut probe = catalog.as_ref().clone();
    probe.set_partition_of(part.oid, Some(PartitionOf { parent: parent.oid, bound: bound.clone() }));
    {
        let ectx = EvalCtx::new(txn, &[], env, state);
        // Above a sub-partitioned parent there are more bounds to meet.
        let implied =
            catalog.partition_of(parent.oid).is_none() && crate::partition_implied::implied(&b, (&parent, &key), &bound, &part, &ectx)?;
        let rows = if implied { Vec::new() } else { table_rows(txn, &part) };
        for row in rows {
            if !satisfies_constraint(&probe, &part, &row, &ectx)? {
                return Err(SqlError::new(
                    code::CHECK_VIOLATION,
                    format!("partition constraint of relation \"{}\" is violated by some row", part.name),
                )
                .with_table(part.name.clone()));
            }
        }
    }
    let mut def = (*part).clone();
    let slot_of = |s: usize| def_slot(&parent, &part, s);
    // The partition takes the parent's identity columns, drawing from the same sequence; its
    // own partitions, if it has any, do not (Postgres' MergeAttributesIntoExisting).
    for (slot, p) in parent.live_columns().filter(|(_, p)| p.identity.is_some()) {
        if let Some(c) = slot_of(slot).and_then(|s| def.columns.get_mut(s)) {
            c.identity = p.identity;
            c.own_default = std::mem::replace(&mut c.default, p.default.clone());
        }
    }
    let cat = txn.catalog_mut();
    let q = def.qualified();
    cat.replace_table(&q, def);
    cat.set_partition_of(part.oid, Some(PartitionOf { parent: parent.oid, bound }));
    crate::partition_index::ensure_indexes(txn, parent.oid, part.oid, None, env, state)?;
    crate::triggers::clone_to_partition(txn, parent.oid, &part)?;
    crate::partition_fk::attach(txn, &parent, part.oid, env, state)
}

fn def_slot(parent: &TableDef, part: &TableDef, slot: usize) -> Option<usize> {
    let name = &parent.columns.get(slot)?.name;
    part.live_columns().find(|(_, c)| c.name == *name).map(|(i, _)| i)
}

/// ATTACH requires the same columns (names and types) as the parent, NOT NULL where the
/// parent has it.
fn check_attach_columns(catalog: &Catalog, parent: &TableDef, part: &TableDef) -> SqlResult<()> {
    let mismatch = |msg: String| SqlError::new(code::DATATYPE_MISMATCH, msg);
    for (_, c) in part.live_columns() {
        if c.identity.is_some() {
            return Err(SqlError::new(
                code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("table \"{}\" being attached contains an identity column \"{}\"", part.name, c.name),
            )
            .with_detail("The new partition may not contain an identity column."));
        }
        if parent.live_columns().all(|(_, p)| p.name != c.name) {
            return Err(mismatch(format!(
                "table \"{}\" contains column \"{}\" not found in parent \"{}\"",
                part.name, c.name, parent.name
            ))
            .with_detail("The new partition may contain only the columns present in parent."));
        }
    }
    crate::triggers::check_attachable(catalog, part)?;
    for (_, p) in parent.live_columns() {
        let Some((_, c)) = part.live_columns().find(|(_, c)| c.name == p.name) else {
            return Err(mismatch(format!("child table is missing column \"{}\"", p.name)));
        };
        if c.ty != p.ty || c.typmod != p.typmod {
            return Err(mismatch(format!("child table \"{}\" has different type for column \"{}\"", part.name, p.name)));
        }
        if p.not_null && !c.not_null {
            return Err(mismatch(format!("column \"{}\" in child table \"{}\" must be marked NOT NULL", p.name, part.name)));
        }
        crate::inherit::check_generated_match(c, p)?;
    }
    Ok(())
}

/// `ALTER TABLE parent DETACH PARTITION name`.
pub(crate) fn detach(parent_name: &pgmem_catalog::QualName, partition: &ir::ObjectName, txn: &mut Txn) -> SqlResult<()> {
    let catalog = txn.catalog();
    let parent = catalog.table_q(parent_name).cloned().ok_or_else(|| SqlError::undefined_table(&parent_name.name))?;
    let part = match catalog.lookup_relation(partition)? {
        Some(Relation::Table(t)) => t,
        _ => return Err(SqlError::undefined_table(&partition.to_string())),
    };
    if catalog.partition_of(part.oid).is_none_or(|of| of.parent != parent.oid) {
        return Err(SqlError::new(
            code::UNDEFINED_TABLE,
            format!("relation \"{}\" is not a partition of relation \"{}\"", part.name, parent.name),
        ));
    }
    let cat = txn.catalog_mut();
    cat.set_partition_of(part.oid, None);
    for slot in 0..part.columns.len() {
        cat.set_not_null_inheritance(part.oid, slot, Inherited::default());
    }
    for (_, c) in part.live_columns().filter(|(_, c)| c.identity.is_some()) {
        crate::ddl_sequences::remove_identity(txn, part.oid, &c.name)?;
    }
    crate::partition_index::detach_indexes(txn.catalog_mut(), &part);
    crate::partition_fk::detach(txn.catalog_mut(), &part);
    crate::triggers::drop_partition_clones(txn, part.oid);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// DML

/// The partitioned table an INSERT targets, itself or through a view, if it targets one. ONLY, in the
/// view, changes nothing: the rows go to the partitions.
pub(crate) fn insert_target(catalog: &Catalog, name: &ir::ObjectName) -> Option<Target> {
    Target::of(catalog, name).filter(|t| catalog.is_partitioned(t.root.oid))
}

/// The partitioned table (or view of one) an UPDATE / DELETE targets, if the statement reaches its
/// partitions: `ONLY` the table has no rows to change.
pub(crate) fn change_target(catalog: &Catalog, name: &ir::ObjectName, only: bool) -> Option<Target> {
    Target::of(catalog, name).filter(|t| !t.only(only) && catalog.is_partitioned(t.root.oid))
}

impl Target {
    /// Whose policies check the rows the statement writes.
    fn rls_user(&self, binder: &Binder) -> Option<crate::rls::RlsUser> {
        match &self.view {
            Some(v) => binder.as_view_owner(&v.view, || binder.rls_user()),
            None => binder.rls_user(),
        }
    }

    /// The table's columns that the targets of `assignments` name.
    fn set_columns(&self, assignments: &[ir::Assignment]) -> Vec<String> {
        let columns = assignments.iter().flat_map(|a| &a.columns).filter_map(|c| c.first());
        columns.filter_map(|c| self.base_column(c).map(str::to_owned)).collect()
    }
}

pub(crate) fn leaf_name(t: &TableDef) -> ir::ObjectName {
    ir::ObjectName(vec![t.schema.clone(), t.name.clone()])
}

/// Statement-level parameter type of a column (domains as their base type).
fn param_type(ty: &Type) -> Type {
    match ty {
        Type::Domain(oid) => pgmem_types::usertype::domain_base(*oid).map_or_else(|| ty.clone(), |(b, _)| b),
        other => other.clone(),
    }
}

/// Whose policies check the rows a partition stores: those of the partitioned table the
/// statement names, not the partition's own.
struct LeafPolicies<'a> {
    /// Whose policies the statement is subject to (None: nobody's).
    user: Option<crate::rls::RlsUser>,
    root: &'a TableDef,
    /// For rows an UPDATE moves: whether it reads its target.
    moved: Option<bool>,
}

/// The parameters of the statement whose rows a partition stores.
#[derive(Default)]
struct OuterParams<'a> {
    types: Vec<Type>,
    values: &'a [Value],
}

/// `i` without its rows: its ON CONFLICT and RETURNING.
fn clauses_of(i: &ir::Insert) -> ir::Insert {
    ir::Insert {
        with: None,
        table: i.table.clone(),
        alias: i.alias.clone(),
        columns: Vec::new(),
        source: ir::InsertSource::DefaultValues,
        overriding_system_value: false,
        overriding_user_value: false,
        on_conflict: i.on_conflict.clone(),
        returning: i.returning.clone(),
    }
}

/// The ON CONFLICT clause of a statement on `root` for its partition `leaf`: a constraint it names is
/// the one of the partition's index below that constraint's (`ExecInitPartitionInfo`).
fn leaf_conflict(catalog: &Catalog, root: &TableDef, leaf: &TableDef, clause: Option<&ir::OnConflict>) -> Option<ir::OnConflict> {
    let mut clause = clause?.clone();
    if let ir::ConflictTarget::Constraint(name) = &mut clause.target
        && let Some(index) = root.indexes.iter().find(|i| i.name == *name)
        && let Some(own) = crate::partition_index::below(catalog, index.oid, leaf)
    {
        name.clone_from(&own.name);
    }
    Some(clause)
}

/// The parameters the ON CONFLICT and RETURNING of `i` need, up to the last one they use: a bulk
/// INSERT can have thousands for its rows, and each run of rows for one partition copies these.
fn outer_params<'a>(i: &ir::Insert, binder: &Binder, ctx: &Ctx, params: &'a [Value]) -> OuterParams<'a> {
    if params.is_empty() || (i.on_conflict.is_none() && i.returning.is_empty()) {
        return OuterParams::default();
    }
    let mut types = binder.params.borrow().clone();
    types.resize(params.len(), Type::Unknown);
    let clauses = clauses_of(i);
    let probe = Binder::new(binder.catalog, &types);
    // What does not bind here fails, or not, where the rows are stored.
    let needed = crate::bind::bind_insert(&probe, &clauses, ctx).map_or(params.len(), |_| probe.params_needed().min(params.len()));
    types.truncate(needed);
    OuterParams { types, values: &params[..needed] }
}

/// What the INSERT of rows into a partition names.
enum LeafTarget<'a> {
    /// The partition itself, as the ON CONFLICT and RETURNING of the statement call it.
    Leaf(ir::ObjectName),
    /// The view of its partitioned table that the statement names.
    View(&'a ir::ObjectName),
    /// The partition, for a row that an UPDATE through this view moves there.
    Moved(&'a ir::ObjectName),
}

/// INSERT of concrete rows (in `leaf`'s layout) into a partition, with the original
/// statement's ON CONFLICT and RETURNING, which refer to its parameters `outer`.
#[allow(clippy::too_many_arguments)]
fn insert_into(
    (leaf, target): (&TableDef, LeafTarget),
    rows: Vec<Row>,
    alias: &str,
    on_conflict: Option<ir::OnConflict>,
    returning: Vec<ir::SelectItem>,
    policies: LeafPolicies,
    outer: &OuterParams,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let cols: Vec<(usize, &ColumnDef)> = leaf.live_columns().filter(|(_, c)| c.generated.is_none()).collect();
    // The statement's own parameters keep their numbers; those of the rows' values follow.
    let mut types = outer.types.clone();
    let mut params = outer.values.to_vec();
    let mut values = Vec::new();
    for row in rows {
        let mut exprs = Vec::new();
        for (slot, c) in &cols {
            types.push(param_type(&c.ty));
            params.push(row.get(*slot).cloned().unwrap_or(Value::Null));
            exprs.push(ir::Expr::Param(params.len()));
        }
        values.push(exprs);
    }
    let ins = ir::Insert {
        with: None,
        table: match &target {
            LeafTarget::Leaf(name) => name.clone(),
            LeafTarget::View(view) => (*view).clone(),
            LeafTarget::Moved(_) => leaf_name(leaf),
        },
        alias: Some(alias.to_owned()),
        columns: cols.iter().map(|(_, c)| c.name.clone()).collect(),
        source: if cols.is_empty() { ir::InsertSource::DefaultValues } else { ir::InsertSource::Values(values) },
        overriding_system_value: true,
        overriding_user_value: false,
        on_conflict,
        returning,
    };
    let catalog = Arc::new(txn.catalog().clone());
    let b = Binder::new(&catalog, &types);
    if let Some(user) = policies.user {
        b.set_rls(user);
    }
    if let Some(reads) = policies.moved {
        b.storing_moved_rows(reads);
    }
    b.with_policy_root(policies.root, || {
        top_ctx(|ctx| {
            let mut plan = match target {
                LeafTarget::Leaf(_) => {
                    return crate::statement::exec_statement(&Statement::Insert(Box::new(ins)), &b, ctx, txn, &params, env, state);
                }
                LeafTarget::View(_) => crate::bind::dml::bind_insert_on(&b, &ins, ctx, Some(leaf))?,
                LeafTarget::Moved(view) => {
                    let mut plan = crate::bind::bind_insert(&b, &ins, ctx)?;
                    plan.view_checks = crate::bind::dml::moved_row_checks(&b, view, leaf)?;
                    plan
                }
            };
            crate::fold::insert(&mut plan, &EvalCtx::new(txn, &params, env, state))?;
            let r = crate::dml::exec_insert(&plan, txn, &params, env, state)?;
            Ok(crate::statement::dml_result(format!("INSERT 0 {}", r.count), plan.returning_cols, r))
        })
    })
}

/// The row count of a statement's command tag.
fn tag_count(r: &QueryResult) -> u64 {
    r.tag.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

pub(crate) fn combine(results: Vec<QueryResult>, verb: &str, columns: Vec<crate::plan::OutCol>) -> QueryResult {
    let mut count = 0u64;
    let mut rows = Vec::new();
    for r in results {
        count += tag_count(&r);
        rows.extend(r.rows);
    }
    let tag = if verb == "INSERT" { format!("INSERT 0 {count}") } else { format!("{verb} {count}") };
    QueryResult { tag, returns_rows: !columns.is_empty(), columns, rows, ..Default::default() }
}

/// INSERT into a partitioned table or a view of it: the rows are built with the parent's defaults, then
/// inserted into the partitions they route to.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_insert(
    i: &ir::Insert,
    target: &Target,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let root = &*target.root;
    let copy = state.copy_rows.take();
    let at = Progress::default();
    // Errors of rows on their way to their partitions; those the partitions raise have their
    // context.
    let locate = |e: SqlError| match &copy {
        Some(copy) => copy.locate(e, at.get(), root, false),
        None => e,
    };
    let mut stripped = i.clone();
    stripped.returning.clear();
    stripped.on_conflict = None;
    let mut plan = crate::bind::bind_insert(binder, &stripped, ctx)?;
    let mut full = if i.returning.is_empty() && i.on_conflict.is_none() { None } else { Some(crate::bind::bind_insert(binder, i, ctx)?) };
    // The ON CONFLICT is the partitioned table's: its errors and the locks on that table's indexes.
    if let Some(full) = &mut full {
        crate::fold::insert(full, &EvalCtx::new(txn, params, env, state))?;
        full.check_arbiter()?;
    }
    if copy.is_none() {
        crate::fold::insert(&mut plan, &EvalCtx::new(txn, params, env, state))?;
    }
    let columns = full.as_ref().map_or_else(Vec::new, |p| p.returning_cols.clone());
    // The columns ON CONFLICT DO UPDATE sets: it fires the UPDATE triggers too.
    let set_columns: Option<Vec<String>> = match &i.on_conflict {
        Some(ir::OnConflict { action: ir::ConflictAction::Update { assignments, .. }, .. }) => Some(target.set_columns(assignments)),
        _ => None,
    };
    crate::triggers::root_statement(txn, root, Event::Insert, TriggerTiming::Before, None, env, state)?;
    if set_columns.is_some() {
        crate::triggers::root_statement(txn, root, Event::Update, TriggerTiming::Before, set_columns.as_deref(), env, state)?;
    }
    let rows = crate::dml::insert_preview(&plan, txn, params, env, state, &at).map_err(locate)?;
    let catalog = Arc::new(txn.catalog().clone());
    let b = Binder::new(&catalog, &[]);
    let mut groups: Vec<(Arc<TableDef>, Vec<Row>)> = Vec::new();
    {
        let ectx = EvalCtx::new(txn, params, env, state);
        for (n, row) in rows.into_iter().enumerate() {
            at.set(Stage::Row(n));
            let (leaf, leaf_row) = route(&catalog, &b, root, &row, &ectx).map_err(locate)?;
            match groups.last_mut() {
                Some((t, rs)) if t.oid == leaf.oid => rs.push(leaf_row),
                _ => groups.push((leaf, vec![leaf_row])),
            }
        }
    }
    let mut locked = std::collections::BTreeSet::new();
    for (leaf, rows) in &groups {
        if locked.insert(leaf.oid) {
            lock_route(&catalog, root, leaf, rows, &EvalCtx::new(txn, params, env, state))?;
        }
    }
    let alias = i.alias.clone().unwrap_or_else(|| i.table.base().to_owned());
    let outer = outer_params(i, binder, ctx, params);
    let results = after_triggers::on_leaves(state, root, || {
        let mut results = Vec::new();
        let mut stored = 0;
        for (leaf, rows) in groups {
            *state.copy_rows.borrow_mut() = copy.as_ref().map(|c| c.from(stored));
            stored += rows.len();
            let on_conflict = leaf_conflict(&catalog, root, &leaf, i.on_conflict.as_ref());
            // The policies check each row where it is stored, after that partition's BEFORE triggers.
            let policies = LeafPolicies { user: binder.rls_user(), root, moved: None };
            let named = match &target.view {
                Some(_) => LeafTarget::View(&i.table),
                None => LeafTarget::Leaf(child_target(&i.table, root, &leaf)),
            };
            let r = routed(state, leaf.oid, || {
                insert_into((&leaf, named), rows, &alias, on_conflict, i.returning.clone(), policies, &outer, txn, env, state)
            })?;
            results.push(r);
        }
        Ok(results)
    })?;
    if set_columns.is_some() {
        crate::triggers::root_statement(txn, root, Event::Update, TriggerTiming::After, set_columns.as_deref(), env, state)?;
    }
    crate::triggers::root_statement(txn, root, Event::Insert, TriggerTiming::After, None, env, state)?;
    Ok(combine(results, "INSERT", columns))
}

/// UPDATE of a partitioned table or a view of it: run on each leaf partition; rows whose new partition key
/// belongs elsewhere move there (deleted, then inserted through the root).
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_update(
    u: &ir::Update,
    target: &Target,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let root = &*target.root;
    // RETURNING bound over the root (its columns, system columns, FROM, old / new): moved rows
    // are evaluated against it, with their FROM row.
    let mut plan = crate::bind::bind_update(binder, u, ctx)?;
    crate::fold::update(&mut plan, &EvalCtx::new(txn, params, env, state))?;
    let (columns, returning) = (plan.returning_cols, plan.returning);
    let alias = u.alias.clone().unwrap_or_else(|| u.table.base().to_owned());
    let set_columns = target.set_columns(&u.assignments);
    crate::triggers::root_statement(txn, root, Event::Update, TriggerTiming::Before, Some(&set_columns), env, state)?;
    let owner = state.moved_rows.borrow().is_none();
    if owner {
        let horizon = txn.database().next_row_id();
        *state.moved_rows.borrow_mut() = Some(Moves {
            horizon,
            root: Arc::clone(&target.root),
            view: target.view.is_some().then(|| u.table.clone()),
            rls: target.rls_user(binder),
            alias: alias.as_str().into(),
            returning: returning.into(),
            at_once: false,
            waiting: Vec::new(),
            storing: false,
            unchecked: Vec::new(),
            count: 0,
            returned: Vec::new(),
        });
    }
    // The partitions the WHERE clause rules out are neither read nor locked (DESIGN.md).
    let (hint, _) = crate::partition_prune::dml_hints(
        txn.catalog(),
        &crate::bind::dml::written_through(binder, &u.table, "update")?,
        u.alias.as_deref(),
        &u.from,
        u.selection.as_ref(),
        binder.bound_params(),
        &binder.params.borrow(),
    );
    let leaves = crate::partition_prune::dml_leaves(txn.catalog(), root, hint.as_ref(), binder)?;
    binder.lock(root.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    if owner && let Some(m) = state.moved_rows.borrow_mut().as_mut() {
        m.at_once = fires_before_move(txn, root, &leaves, env);
    }
    let results = after_triggers::on_leaves(state, root, || {
        let mut results = Vec::new();
        for leaf in &leaves {
            let events = after_triggers::queued(state);
            let mut lu = u.clone();
            lu.alias = Some(alias.clone());
            crate::inherit::root_defaults(&mut lu.assignments, target, leaf);
            let r = binder.with_policy_root(root, || {
                routed(state, leaf.oid, || {
                    if target.view.is_none() {
                        lu.table = child_target(&u.table, root, leaf);
                        return crate::statement::exec_statement(&Statement::Update(Box::new(lu)), binder, ctx, txn, params, env, state);
                    }
                    let mut plan = crate::bind::dml::bind_update_on(binder, &lu, ctx, Some(leaf))?;
                    crate::fold::update(&mut plan, &EvalCtx::new(txn, params, env, state))?;
                    let r = crate::dml::exec_update(&plan, txn, params, env, state)?;
                    Ok(crate::statement::dml_result(format!("UPDATE {}", r.count), plan.returning_cols, r))
                })
            });
            // The partition's moved rows are in their new partitions before the next partition is
            // scanned (so they follow there the rows already stored, and precede the rows that
            // partition's own UPDATE rewrites), their RETURNING rows in scan order.
            let r = r.and_then(|mut r| {
                if owner {
                    let (moved, mut placed) = finish_moves(txn, params, env, state)?;
                    r.tag = format!("UPDATE {}", tag_count(&r) + moved);
                    if !u.returning.is_empty() {
                        let stayed = std::mem::take(&mut r.rows);
                        let mut rows = Vec::with_capacity(stayed.len() + placed.len());
                        let mut placed = placed.drain(..).peekable();
                        for (i, row) in stayed.into_iter().enumerate() {
                            while let Some((_, moved)) = placed.next_if(|(pos, _)| *pos <= i) {
                                rows.push(moved);
                            }
                            rows.push(row);
                        }
                        rows.extend(placed.map(|(_, row)| row));
                        r.rows = rows;
                    }
                    after_triggers::order(state, events);
                }
                Ok(r)
            });
            match r {
                Ok(r) => results.push(r),
                Err(e) => {
                    let e = if owner { earlier_move_error(e, txn, params, env, state) } else { e };
                    if owner {
                        *state.moved_rows.borrow_mut() = None;
                    }
                    return Err(e);
                }
            }
        }
        if owner {
            *state.moved_rows.borrow_mut() = None;
        }
        Ok(results)
    })?;
    crate::triggers::root_statement(txn, root, Event::Update, TriggerTiming::After, Some(&set_columns), env, state)?;
    Ok(combine(results, "UPDATE", columns))
}

/// Whether a row that an UPDATE of `root` moves out of one of `leaves` may fire a BEFORE trigger:
/// a DELETE one there, or an INSERT one of the partition it goes to.
fn fires_before_move(txn: &Txn, root: &TableDef, leaves: &[Arc<TableDef>], env: &SessionEnv) -> bool {
    let has = |t: &TableDef, event| !triggers::load(txn, t, event, TriggerTiming::Before, true, None, env).is_empty();
    leaves.iter().any(|t| has(t, Event::Delete)) || txn.catalog().partition_leaves(root.oid).iter().any(|t| has(t, Event::Insert))
}

/// Takes a row that an UPDATE of a partitioned table moves out of the partition being scanned:
/// moves it now ([`crate::eval::Moves::at_once`]), or keeps it for the end of the partition's UPDATE.
pub(crate) fn move_or_queue(row: MovedRow, ctx: &EvalCtx) -> SqlResult<()> {
    if ctx.state.moved_rows.borrow().as_ref().is_some_and(|m| m.at_once) {
        return ctx.txn.with_statement_side(|txn| move_row(row, txn, ctx.params, ctx.env, ctx.state));
    }
    if let Some(m) = ctx.state.moved_rows.borrow_mut().as_mut() {
        m.waiting.push(row);
    }
    Ok(())
}

/// Keeps the foreign keys of `rows`, just stored in `table`, for the end of the partition's UPDATE
/// that moves them; false when it is another INSERT that stored them.
pub(crate) fn postpone_foreign_keys(table: &Arc<TableDef>, rows: &[Row], state: &StatementState) -> bool {
    match state.moved_rows.borrow_mut().as_mut() {
        Some(m) if m.storing => {
            m.unchecked.extend(rows.iter().map(|r| (Arc::clone(table), r.clone())));
            true
        }
        _ => false,
    }
}

/// The error of an UPDATE whose scan of a partition failed with `e`: Postgres moves each row before it
/// looks at the next, so a row that waited and cannot be moved failed first.
fn earlier_move_error(e: SqlError, txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlError {
    // The statement runs again, or was told to end.
    if [code::STATEMENT_RESTART, code::QUERY_CANCELED].contains(&e.code) {
        return e;
    }
    txn.settle();
    let waiting = state.moved_rows.borrow_mut().as_mut().map(|m| std::mem::take(&mut m.waiting)).unwrap_or_default();
    waiting.into_iter().find_map(|row| move_row(row, txn, params, env, state).err()).unwrap_or(e)
}

/// Ends the UPDATE of one partition: moves the rows that waited for it and checks the foreign keys
/// of all it moved. Returns how many moved, and their RETURNING rows with their places.
fn finish_moves(txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlResult<(u64, Vec<(usize, Row)>)> {
    txn.settle();
    let waiting = state.moved_rows.borrow_mut().as_mut().map(|m| std::mem::take(&mut m.waiting)).unwrap_or_default();
    for row in waiting {
        move_row(row, txn, params, env, state)?;
    }
    let Some((unchecked, count, returned)) = state
        .moved_rows
        .borrow_mut()
        .as_mut()
        .map(|m| (std::mem::take(&mut m.unchecked), std::mem::take(&mut m.count), std::mem::take(&mut m.returned)))
    else {
        return Ok((0, Vec::new()));
    };
    for (table, row) in &unchecked {
        crate::dml::check_foreign_keys(table, &[(None, row)], txn, None, crate::dml::Checks { env, state })?;
    }
    Ok((count, returned))
}

/// Locks the partition `leaf` that `rows` of `root` go to ([`lock_path`]). A row routed to a default
/// partition that waited for a new partition covering it is not routed again: Postgres finds that
/// it breaks the partition constraint now.
pub(crate) fn lock_route(catalog: &Catalog, root: &TableDef, leaf: &Arc<TableDef>, rows: &[Row], ctx: &EvalCtx) -> SqlResult<()> {
    let Err(e) = lock_path(ctx.txn, catalog, root, leaf) else { return Ok(()) };
    let committed = ctx.txn.committed_catalog();
    if e.code == code::STATEMENT_RESTART && committed.table_by_oid(leaf.oid).is_some_and(|now| now == leaf) {
        for row in rows {
            if !satisfies_constraint(&committed, leaf, row, ctx)? {
                ctx.txn.take_lock_restart();
                return Err(constraint_error(leaf, row));
            }
        }
    }
    Err(e)
}

/// Routing opens the partition, and the partitioned tables on the way to it (`ExecFindPartition`).
/// It gives the locks on their indexes back when the statement ends (`ExecCloseIndices`), so they
/// are not taken here, as for an INSERT into a plain table.
fn lock_path(txn: &Txn, catalog: &Catalog, root: &TableDef, leaf: &Arc<TableDef>) -> SqlResult<()> {
    let locker = txn.locker();
    let mut path = vec![Arc::clone(leaf)];
    while let Some(of) = catalog.partition_of(path[path.len() - 1].oid)
        && of.parent != root.oid
        && let Some(parent) = catalog.table_by_oid(of.parent)
    {
        path.push(Arc::clone(parent));
    }
    for t in path.iter().rev() {
        locker.lock(t.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    }
    Ok(())
}

/// Moves a row an UPDATE of a partitioned table takes out of a partition: deletes it (its BEFORE
/// DELETE triggers already fired), then inserts it into the partition it now belongs to.
fn move_row(m: MovedRow, txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some((root, view, user, alias, returning)) = state
        .moved_rows
        .borrow()
        .as_ref()
        .map(|s| (Arc::clone(&s.root), s.view.clone(), s.rls.clone(), Rc::clone(&s.alias), Rc::clone(&s.returning)))
    else {
        return Ok(());
    };
    let (root, leaf) = (root.as_ref(), &m.leaf);
    txn.delete(leaf.oid, m.id);
    let events = after_triggers::queued(state);
    let after = Rc::new(triggers::load(txn, leaf, Event::Delete, TriggerTiming::After, true, None, env));
    after_triggers::queue_rows(state, &after, leaf, Event::Delete, std::iter::once((None, Some(&m.old))), &Origin::default());
    // For the transition tables the UPDATE changed the row, wherever it went.
    after_triggers::collect(txn, state, root, leaf, Event::Update, std::iter::once((None, Some(&m.old))));
    after_triggers::place(state, events, m.stayed);
    let catalog = Arc::new(txn.catalog().clone());
    let (target, target_row) = {
        let ectx = EvalCtx::new(txn, params, env, state);
        route(&catalog, &Binder::new(&catalog, &[]), root, &remap(&m.new, leaf, root), &ectx)?
    };
    lock_route(&catalog, root, &target, std::slice::from_ref(&target_row), &EvalCtx::new(txn, params, env, state))?;
    // The inserted row (after the target's BEFORE triggers and generated columns) comes
    // back through the INSERT's RETURNING; the UPDATE's RETURNING is evaluated here.
    let live: Vec<usize> = target.live_columns().map(|(i, _)| i).collect();
    let inserted_cols = if returning.is_empty() {
        Vec::new()
    } else {
        // Its system columns follow, for `new.ctid`, `new.tableoid`, ...
        target
            .live_columns()
            .map(|(_, c)| c.name.as_str())
            .chain(crate::bind::SYSTEM_COLUMNS.iter().map(|(n, _)| *n))
            .map(|n| ir::SelectItem::Expr { expr: ir::Expr::Column(vec![n.to_owned()]), alias: None })
            .collect()
    };
    let storing = |on| {
        if let Some(s) = state.moved_rows.borrow_mut().as_mut() {
            s.storing = on;
        }
    };
    let policies = LeafPolicies { user, root, moved: Some(m.reads) };
    storing(true);
    let outer = OuterParams::default();
    let named = view.as_ref().map_or_else(|| LeafTarget::Leaf(leaf_name(&target)), LeafTarget::Moved);
    let r = routed(state, target.oid, || {
        insert_into((&target, named), vec![target_row], &alias, None, inserted_cols, policies, &outer, txn, env, state)
    });
    storing(false);
    let r = r?;
    after_triggers::place(state, events, m.stayed);
    // A row that a BEFORE INSERT trigger skipped is gone, and does not count as updated.
    let count = tag_count(&r);
    let mut returned = Vec::new();
    if !returning.is_empty() {
        for mut inserted in r.rows {
            let new_system = inserted.split_off(live.len());
            let mut leaf_row: Row = vec![Value::Null; target.columns.len()];
            for (slot, v) in live.iter().zip(inserted) {
                leaf_row[*slot] = v;
            }
            let new = remap(&leaf_row, &target, root);
            let old = remap(&m.old, leaf, root);
            let old_system = crate::dml::system_values(leaf.oid, Some(m.id), 0);
            let mut current = new.clone();
            current.extend(new_system.iter().cloned());
            current.extend(m.from.iter().cloned());
            let row = crate::dml::returning_row(&current, Some((&old, &old_system)), Some((&new, &new_system)), root.columns.len());
            let ectx = EvalCtx::new(txn, params, env, state);
            returned.push((m.pos, returning.iter().map(|e| eval(e, &row, &ectx)).collect::<SqlResult<Vec<_>>>()?));
        }
    }
    // What the triggers wrote: the next row may be one of theirs (`Txn::side_self_modified`).
    txn.settle();
    if let Some(s) = state.moved_rows.borrow_mut().as_mut() {
        s.count += count;
        s.returned.append(&mut returned);
    }
    Ok(())
}

/// DELETE from a partitioned table or a view of it: run on each leaf partition.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_delete(
    d: &ir::Delete,
    target: &Target,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let root = &*target.root;
    let mut plan = crate::bind::bind_delete(binder, d, ctx)?;
    crate::fold::delete(&mut plan, &EvalCtx::new(txn, params, env, state))?;
    let columns = plan.returning_cols;
    let alias = d.alias.clone().unwrap_or_else(|| d.table.base().to_owned());
    crate::triggers::root_statement(txn, root, Event::Delete, TriggerTiming::Before, None, env, state)?;
    let (hint, _) = crate::partition_prune::dml_hints(
        txn.catalog(),
        &crate::bind::dml::written_through(binder, &d.table, "delete")?,
        d.alias.as_deref(),
        &d.using,
        d.selection.as_ref(),
        binder.bound_params(),
        &binder.params.borrow(),
    );
    binder.lock(root.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    let results = after_triggers::on_leaves(state, root, || {
        let mut results = Vec::new();
        for leaf in crate::partition_prune::dml_leaves(txn.catalog(), root, hint.as_ref(), binder)? {
            let mut ld = d.clone();
            ld.alias = Some(alias.clone());
            results.push(binder.with_policy_root(root, || {
                routed(state, leaf.oid, || {
                    if target.view.is_none() {
                        ld.table = child_target(&d.table, root, &leaf);
                        return crate::statement::exec_statement(&Statement::Delete(Box::new(ld)), binder, ctx, txn, params, env, state);
                    }
                    let mut plan = crate::bind::dml::bind_delete_on(binder, &ld, ctx, Some(&leaf))?;
                    crate::fold::delete(&mut plan, &EvalCtx::new(txn, params, env, state))?;
                    let r = crate::dml::exec_delete(&plan, txn, params, env, state)?;
                    Ok(crate::statement::dml_result(format!("DELETE {}", r.count), plan.returning_cols, r))
                })
            })?);
        }
        Ok(results)
    })?;
    crate::triggers::root_statement(txn, root, Event::Delete, TriggerTiming::After, None, env, state)?;
    Ok(combine(results, "DELETE", columns))
}

/// A unique constraint or index on a partitioned table must contain every partition key
/// column (and the key may not have expressions).
pub(crate) fn check_unique_keys(table: &TableDef, key: &PartitionKey) -> SqlResult<()> {
    for idx in table.indexes.iter().filter(|i| i.unique) {
        let what = if idx.primary { "PRIMARY KEY" } else { "UNIQUE" };
        for part in &key.parts {
            match part {
                PartitionKeyPart::Expr(_) => {
                    return Err(SqlError::feature_not_supported("unsupported UNIQUE constraint with partition key definition")
                        .with_detail(format!("{what} constraints cannot be used when partition keys include expressions.")));
                }
                PartitionKeyPart::Column(slot) if !idx.columns.contains(slot) => {
                    return Err(SqlError::feature_not_supported(
                        "unique constraint on partitioned table must include all partitioning columns",
                    )
                    .with_detail(format!(
                        "{what} constraint on table \"{}\" lacks column \"{}\" which is part of the partition key.",
                        table.name, table.columns[*slot].name
                    )));
                }
                PartitionKeyPart::Column(_) => {}
            }
        }
    }
    Ok(())
}

/// Actions that reach a partitioned table's partitions even with `ONLY`: foreign keys and
/// index-backed key constraints are validated or dropped on their copies regardless, while CHECK
/// and NOT NULL constraints respect `ONLY`.
pub(crate) fn recurses_only(parent: &TableDef, action: &ir::AlterTableAction) -> bool {
    use ir::AlterTableAction as A;
    match action {
        A::DropConstraint { name, .. } => {
            parent.constraints.iter().any(|c| c.name == *name && !matches!(c.kind, ConstraintKind::Check { .. }))
        }
        A::ValidateConstraint { name } => {
            parent.constraints.iter().any(|c| c.name == *name && matches!(c.kind, ConstraintKind::ForeignKey { .. }))
        }
        _ => false,
    }
}

/// The definition of serial or identity column `added` for a partition: the plain type, NOT
/// NULL, and a default drawing from the parent's sequence. Other columns stay as they are.
fn share_sequence(column: &mut ir::ColumnDef, added: &ColumnDef) {
    let serial = crate::bind::ddl::serial_type(&column.ty.name).is_some();
    if !serial && added.identity.is_none() {
        return;
    }
    if serial {
        column.ty = ir::TypeName::simple(added.ty.typname());
    }
    column.constraints.retain(|c| !matches!(c.kind, ir::ColumnConstraintKind::Identity { .. }));
    let mut push = |kind| {
        let timing = ir::ConstraintTiming::default();
        column.constraints.push(ir::ColumnConstraint { name: None, kind, timing, reloptions: Vec::new() });
    };
    push(ir::ColumnConstraintKind::NotNull);
    if let Some(d) = &added.default {
        push(ir::ColumnConstraintKind::Default(d.clone()));
    }
}

/// ALTER TABLE actions that apply to a partitioned table's partitions too: `action` on `parent`
/// translated for its direct partition `child` (constraint names can differ per partition).
pub(crate) fn recurses(
    catalog: &mut Catalog,
    parent: &TableDef,
    child: &TableDef,
    action: &ir::AlterTableAction,
) -> Option<ir::AlterTableAction> {
    use ir::AlterTableAction as A;
    // The names the parent's new CHECK constraints got: a partition's copy has the same.
    let mut new_checks = catalog
        .table_by_oid(parent.oid)
        .map(|t| {
            let new = |c: &&pgmem_catalog::Constraint| matches!(c.kind, ConstraintKind::Check { .. }) && !parent.has_constraint(&c.name);
            t.constraints.iter().filter(new).map(|c| c.name.clone()).collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter();
    Some(match action {
        A::AddColumn { if_not_exists, column } => {
            let mut column = column.clone();
            // The parent's foreign key is copied once the column exists (`partition_fk`).
            column.constraints.retain(|c| !matches!(c.kind, ir::ColumnConstraintKind::References(_)));
            // A serial or identity column's sequence is the parent's.
            if let Some(added) = catalog.table_by_oid(parent.oid).and_then(|t| t.column(&column.name)) {
                share_sequence(&mut column, added);
            }
            if let Some(updated) = catalog.table_by_oid(parent.oid)
                && let Some(pcol) = updated.column(&column.name)
                && pcol.not_null
                && let Some(pname) = pcol.not_null_name.clone()
            {
                for con in &mut column.constraints {
                    if matches!(con.kind, ir::ColumnConstraintKind::NotNull) && con.name.is_none() {
                        con.name = Some(pname.clone());
                    }
                }
            }
            A::AddColumn { if_not_exists: *if_not_exists, column }
        }
        A::DropColumn { .. }
        | A::RenameColumn { .. }
        | A::SetDefault { .. }
        | A::DropDefault { .. }
        | A::AlterType { .. }
        | A::SetExpression { .. }
        | A::DropExpression { .. } => action.clone(),
        A::SetNotNull { column } => {
            if parent.column(column).is_some_and(|c| c.not_null) {
                return None;
            }
            let (slot, c) = child.live_columns().find(|(_, c)| c.name == *column)?;
            if c.not_null {
                // An existing local copy gains the parent's constraint: count 0 -> 1.
                catalog.set_not_null_inheritance_explicit(child.oid, slot, Inherited { count: 1, local: true });
                return None;
            }
            // The child gains an inherited constraint derived from its parent.
            catalog.set_not_null_inheritance(child.oid, slot, Inherited::default());
            A::SetNotNull { column: column.clone() }
        }
        A::DropNotNull { column } => {
            if !parent.column(column).is_some_and(|c| c.not_null) {
                return None;
            }
            let (slot, c) = child.live_columns().find(|(_, c)| c.name == *column)?;
            if !c.not_null {
                return None;
            }
            if catalog.stored_not_null_inheritance(child.oid, slot).is_some_and(|inh| inh.local) {
                // A local copy stays NOT NULL and loses its inherited count.
                catalog.set_not_null_inheritance_explicit(child.oid, slot, Inherited { count: 0, local: true });
                return None;
            }
            // An inherited-only constraint is dropped with the parent's.
            catalog.set_not_null_inheritance(child.oid, slot, Inherited::default());
            A::DropNotNull { column: column.clone() }
        }
        A::AlterConstraint { name, timing } => {
            let con = parent.constraints.iter().find(|c| c.name == *name)?;
            A::AlterConstraint { name: catalog.partition_constraint_name(parent, con, child)?, timing: *timing }
        }
        // Each partition names its own copy of a key constraint.
        A::AddConstraint(c) => {
            if let ir::TableConstraintKind::NotNull(column) = &c.kind
                && parent.column(column).is_some_and(|p| p.not_null)
            {
                // The parent already had its NOT NULL constraint: the ADD is a no-op (or a
                // local merge on the parent) and must not count inherited copies again.
                return None;
            }
            if let ir::TableConstraintKind::NotNull(column) = &c.kind
                && let Some((slot, ccol)) = child.live_columns().find(|(_, c)| c.name == *column)
                && ccol.not_null
                && !ccol.not_null_no_inherit
            {
                // An existing copy (with its own name) gains one parent's inheritance. Its
                // current state comes from before this action: the parent table in the catalog
                // has already been updated to include the new constraint.
                let mut inh = match catalog.stored_not_null_inheritance(child.oid, slot) {
                    Some(inh) => inh,
                    None => {
                        let inherited = parent.column(&ccol.name).is_some_and(|p| p.not_null && !p.not_null_no_inherit);
                        if inherited { Inherited::FROM_PARENT } else { Inherited::default() }
                    }
                };
                inh.count += 1;
                catalog.set_not_null_inheritance(child.oid, slot, inh);
                return None;
            }
            let mut c = c.clone();
            if let ir::TableConstraintKind::NotNull(column) = &c.kind
                && let Some(updated) = catalog.table_by_oid(parent.oid)
                && let Some(pcol) = updated.column(column)
                && pcol.not_null
            {
                c.name = Some(crate::inherit::not_null_name(updated, pcol));
            }
            if matches!(c.kind, ir::TableConstraintKind::Check(_)) {
                c.name = new_checks.next().or(c.name);
            }
            if matches!(c.kind, ir::TableConstraintKind::PrimaryKey(_) | ir::TableConstraintKind::Unique { .. }) {
                c.name = None;
            }
            A::AddConstraint(c)
        }
        A::DropConstraint { name, if_exists, cascade } => {
            let child_name = if let Some(con) = parent.constraints.iter().find(|c| c.name == *name) {
                catalog.partition_constraint_name(parent, con, child)?
            } else {
                // A NOT NULL constraint, by its parent name.
                let col = parent
                    .live_columns()
                    .find_map(|(_, c)| (c.not_null && crate::inherit::not_null_name(parent, c) == *name).then(|| c.name.clone()))?;
                let (slot, c) = child.live_columns().find(|(_, c)| c.name == col)?;
                if !c.not_null {
                    return None;
                }
                if catalog.stored_not_null_inheritance(child.oid, slot).is_some_and(|inh| inh.local) {
                    // A local copy (NOT NULL re-specified in PARTITION OF) stays when the
                    // parent's constraint is dropped; its inherited count goes to zero.
                    catalog.set_not_null_inheritance_explicit(child.oid, slot, Inherited { count: 0, local: true });
                    return None;
                }
                crate::inherit::not_null_name(child, c)
            };
            A::DropConstraint { name: child_name, if_exists: *if_exists, cascade: *cascade }
        }
        A::ValidateConstraint { name } => {
            let child_name = if let Some(con) = parent.constraints.iter().find(|c| c.name == *name) {
                catalog.partition_constraint_name(parent, con, child)?
            } else {
                // A NOT NULL constraint, by its parent name.
                let (_, pcol) = parent.live_columns().find(|(_, c)| c.not_null && crate::inherit::not_null_name(parent, c) == *name)?;
                if pcol.not_null_no_inherit {
                    return None;
                }
                let (_, c) = child.live_columns().find(|(_, c)| c.name == pcol.name)?;
                if !c.not_null {
                    return None;
                }
                crate::inherit::not_null_name(child, c)
            };
            A::ValidateConstraint { name: child_name }
        }
        _ => return None,
    })
}

/// The NOT NULL constraints `ADD PRIMARY KEY` on partitioned table `after` (`before` the action)
/// implies for its partitions. A partition's own constraint is now inherited as well, another
/// partition gets the parent's; with `ONLY` (not `recurse`) it must have one already.
pub(crate) fn primary_key_not_nulls(
    txn: &mut Txn,
    before: &TableDef,
    after: &TableDef,
    action: &ir::AlterTableAction,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let ir::AlterTableAction::AddConstraint(ir::TableConstraint {
        kind: ir::TableConstraintKind::PrimaryKey(columns) | ir::TableConstraintKind::Temporal { primary: true, columns },
        ..
    }) = action
    else {
        return Ok(());
    };
    let parts: Vec<Arc<TableDef>> = txn.catalog().partitions(after.oid).into_iter().map(|(t, _)| t).collect();
    for column in columns.iter().filter(|c| before.column(c).is_some_and(|c| !c.not_null)) {
        let Some(pcol) = after.column(column) else { continue };
        let name = crate::inherit::not_null_name(after, pcol);
        for part in &parts {
            let Some(slot) = part.column_index(column) else { continue };
            if part.columns[slot].not_null {
                txn.catalog_mut().set_not_null_inheritance_explicit(part.oid, slot, Inherited { count: 1, local: true });
            } else if recurse {
                let set = ir::AlterTableAction::SetNotNull { column: column.clone() };
                crate::ddl::alter_table_action(txn, &part.qualified(), &set, true, env, state)?;
                adopt_inherited_not_null_name(txn, part.oid, column, &name)?;
            } else {
                return Err(SqlError::internal(format!("column \"{column}\" of table \"{}\" is not marked NOT NULL", part.name)));
            }
        }
    }
    Ok(())
}

/// Gives `partition` and its inherited-only NOT NULL copies of `column` the parent's
/// constraint name after `ALTER TABLE parent ALTER COLUMN ... SET NOT NULL`.
pub(crate) fn adopt_inherited_not_null_name(txn: &mut Txn, partition: pgmem_catalog::Oid, column: &str, name: &str) -> SqlResult<()> {
    let mut tables = Vec::new();
    if let Some(t) = txn.catalog().table_by_oid(partition).cloned() {
        tables.push(t);
    }
    tables.extend(txn.catalog().partition_descendants(partition));
    for t in tables {
        let Some(slot) = t.column_index(column) else { continue };
        if !t.columns[slot].not_null || txn.catalog().stored_not_null_inheritance(t.oid, slot).is_some_and(|inh| inh.local) {
            continue;
        }
        let mut def = (*t).clone();
        def.columns[slot].not_null_name = Some(name.to_owned());
        let q = t.qualified();
        let cat = txn.catalog_mut();
        cat.set_not_null_inheritance(t.oid, slot, Inherited::default());
        cat.replace_table(&q, def);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Functions

fn reg_class(catalog: &Catalog, oid: pgmem_catalog::Oid) -> Value {
    Value::Reg(pgmem_types::RegKind::Class, oid, crate::reg::reg_name(pgmem_types::RegKind::Class, oid, catalog, ""))
}

fn arg_oid(v: &Value) -> Option<pgmem_catalog::Oid> {
    match v {
        Value::Reg(_, o, _) | Value::Oid(o) => Some(*o),
        _ => None,
    }
}

/// Whether a relation is in a partition tree: a partition or a partitioned table, or an
/// attached or partitioned index.
fn in_tree(catalog: &Catalog, oid: pgmem_catalog::Oid) -> bool {
    match catalog.index_by_oid(oid) {
        Some((t, _)) => catalog.index_parent(oid).is_some() || catalog.is_partitioned(t.oid),
        None => catalog.partition_of(oid).is_some() || catalog.is_partitioned(oid),
    }
}

/// A relation's parent in its partition tree (a table's or an index's).
fn tree_parent(catalog: &Catalog, oid: pgmem_catalog::Oid) -> Option<pgmem_catalog::Oid> {
    catalog.partition_of(oid).map(|p| p.parent).or_else(|| catalog.index_parent(oid))
}

/// A relation's children in its partition tree, in OID order.
fn tree_children(catalog: &Catalog, oid: pgmem_catalog::Oid) -> Vec<pgmem_catalog::Oid> {
    let mut out: Vec<pgmem_catalog::Oid> = catalog.partitions(oid).into_iter().map(|(t, _)| t.oid).collect();
    out.extend(catalog.index_children(oid));
    out
}

/// Whether a tree member is a leaf: not a partitioned table, nor an index on one.
fn tree_leaf(catalog: &Catalog, oid: pgmem_catalog::Oid) -> bool {
    match catalog.index_by_oid(oid) {
        Some((t, _)) => !catalog.is_partitioned(t.oid),
        None => !catalog.is_partitioned(oid),
    }
}

fn tree_ancestors(catalog: &Catalog, oid: pgmem_catalog::Oid) -> Vec<pgmem_catalog::Oid> {
    let mut out = Vec::new();
    let mut cur = oid;
    while let Some(p) = tree_parent(catalog, cur) {
        out.push(p);
        cur = p;
    }
    out
}

/// `pg_partition_ancestors(rel)`: the relation and its ancestors (no rows for a relation that is
/// neither a partition nor partitioned).
pub(crate) fn ancestors_srf(a: &[Value], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let catalog = ctx.txn.catalog();
    let Some(oid) = arg_oid(&a[0]) else { return Ok(Vec::new()) };
    if !in_tree(catalog, oid) {
        return Ok(Vec::new());
    }
    let mut out = vec![vec![reg_class(catalog, oid)]];
    out.extend(tree_ancestors(catalog, oid).into_iter().map(|o| vec![reg_class(catalog, o)]));
    Ok(out)
}

/// `pg_partition_tree(rel)`: (relid, parentrelid, isleaf, level) for the tree under `rel`.
pub(crate) fn tree_srf(a: &[Value], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let catalog = ctx.txn.catalog();
    let Some(oid) = arg_oid(&a[0]) else { return Ok(Vec::new()) };
    if !in_tree(catalog, oid) {
        return Ok(Vec::new());
    }
    fn walk(catalog: &Catalog, oid: pgmem_catalog::Oid, parent: Option<pgmem_catalog::Oid>, level: i32, out: &mut Vec<Row>) {
        out.push(vec![
            reg_class(catalog, oid),
            parent.map_or(Value::Null, |p| reg_class(catalog, p)),
            Value::Bool(tree_leaf(catalog, oid)),
            Value::Int4(level),
        ]);
        for child in tree_children(catalog, oid) {
            walk(catalog, child, Some(oid), level + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(catalog, oid, tree_parent(catalog, oid), 0, &mut out);
    Ok(out)
}

/// `pg_partition_root(rel)`.
pub(crate) fn root_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let catalog = ctx.txn.catalog();
    let Some(oid) = arg_oid(&a[0]) else { return Ok(Value::Null) };
    if !in_tree(catalog, oid) {
        return Ok(Value::Null);
    }
    Ok(reg_class(catalog, tree_ancestors(catalog, oid).last().copied().unwrap_or(oid)))
}

/// The latest rows of a table (a partitioned one's from its leaves, in its layout), as
/// foreign key checks see them, each with its table and row id. `fresh`: in the latest
/// committed state, also when this transaction's snapshot is older.
pub(crate) fn latest_rows(txn: &Txn, table: &TableDef, fresh: bool) -> Vec<(pgmem_catalog::Oid, RowId, Row)> {
    let catalog = txn.catalog();
    let leaves = if catalog.is_partitioned(table.oid) { catalog.partition_leaves(table.oid) } else { vec![Arc::new(table.clone())] };
    let mut out = Vec::new();
    for leaf in leaves {
        for (id, mut row) in if fresh { txn.scan_current(leaf.oid) } else { txn.scan_latest(leaf.oid) } {
            crate::dml::pad(&mut row, &leaf);
            out.push((leaf.oid, id, remap(&row, &leaf, table)));
        }
    }
    out
}

/// Name of the copy of foreign key `con` (on `child`, referencing the partitioned `root`)
/// that PostgreSQL keeps for `leaf`, a descendant of `root`: the first free
/// `<con>_<n>` among `child`'s constraints, numbered over the partition tree depth first.
pub(crate) fn fk_clone_name(catalog: &Catalog, root: &TableDef, leaf: &TableDef, child: &TableDef, con: &str) -> String {
    if leaf.oid == root.oid {
        return con.to_owned();
    }
    let mut taken: std::collections::HashSet<String> = child.constraints.iter().map(|c| c.name.clone()).collect();
    let mut n = 0;
    for part in catalog.partition_descendants(root.oid) {
        let name = loop {
            n += 1;
            let name = pgmem_catalog::make_object_name(con, None, &n.to_string());
            if taken.insert(name.clone()) {
                break name;
            }
        };
        if part.oid == leaf.oid {
            return name;
        }
    }
    con.to_owned()
}
