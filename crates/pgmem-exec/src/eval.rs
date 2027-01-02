//! Expression evaluation.

use crate::catalog_views::cache::CatalogCache;
use crate::plan::{Expr, Row, StoreStep, SubqueryKind};
use crate::run::run;
use crate::session::SessionEnv;
use pgmem_catalog::{Oid, TableDef};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// Per-statement mutable state shared by every evaluation in the statement.
#[derive(Default)]
pub struct StatementState {
    /// Materialized CTEs (and recursive working tables) by id.
    pub ctes: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
    /// The constants among the columns of those that PostgreSQL makes a subquery where they are read,
    /// for the parts of a statement that are planned apart from them.
    pub(crate) cte_constants: RefCell<HashMap<usize, crate::fold::Constants>>,
    /// Results of uncorrelated subqueries, computed once per statement.
    pub subqueries: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
    /// `currval` values set by `nextval` during this statement (merged into the session).
    pub currval: RefCell<HashMap<Oid, i64>>,
    /// `set_config` changes made during this statement: (name, stored value, is_local).
    pub settings: RefCell<Vec<(String, String, bool)>>,
    /// `pg_notify` calls made during this statement: (channel, payload).
    pub notifies: RefCell<Vec<(String, String)>>,
    /// `merge_action()` while a MERGE evaluates RETURNING.
    pub merge_action: std::cell::Cell<&'static str>,
    /// What the running statement is, which decides whether it is planned for its parameters.
    pub(crate) body: std::cell::Cell<crate::fold::Body>,
    /// The deferred constraint checks and constraint triggers this statement put off to the
    /// commit or SET CONSTRAINTS ... IMMEDIATE.
    pub deferred: RefCell<Vec<crate::triggers::Deferred>>,
    /// The row versions stored under deferred exclusion constraints, by the constraint's OID, until the
    /// check is put off.
    pub stored: RefCell<Vec<(pgmem_catalog::Oid, crate::triggers::Stored)>>,
    /// Notices raised while the statement ran (PL/pgSQL `RAISE NOTICE`, ...).
    pub notices: RefCell<Vec<crate::session::Notice>>,
    /// While a CASCADE drops a dependent column or constraint (`ddl::drop_dependent`): one that is
    /// already gone is skipped without the NOTICE of an `IF EXISTS` the user wrote.
    pub quiet_skips: std::cell::Cell<bool>,
    /// While an UPDATE of a partitioned table runs on its partitions: rows whose new partition
    /// key belongs to another partition.
    pub moved_rows: RefCell<Option<Moves>>,
    /// While a statement runs: its AFTER trigger events, fired once all of it is done.
    pub after: RefCell<Option<crate::after_triggers::AfterQueue>>,
    /// `pg_trigger_depth()`: how many trigger functions are running.
    pub trigger_depth: std::cell::Cell<i32>,
    /// The leaf partition the next INSERT / UPDATE / DELETE runs on for a statement on its
    /// partitioned table: its statement-level triggers do not fire (`triggers::routed`).
    pub routed_leaf: std::cell::Cell<Option<Oid>>,
    /// Set by a statement that commits its own transaction work even when it then fails
    /// (`CREATE INDEX CONCURRENTLY` leaves an invalid index behind): the implicit transaction
    /// the statement ran in is committed instead of rolled back.
    pub keep_on_error: std::cell::Cell<bool>,
    /// While an ALTER TABLE runs: the checks on existing rows its actions queued.
    pub row_checks: RefCell<Option<crate::row_checks::RowChecks>>,
    /// The input of the COPY FROM whose rows the next INSERT stores; that INSERT takes it, so
    /// statements its triggers run do not see it.
    pub(crate) copy_rows: RefCell<Option<crate::copy_rows::CopyRows>>,
}

/// The row movement of an UPDATE of a partitioned table.
#[derive(Debug)]
pub struct Moves {
    /// Rows with an id at least this large were stored by the UPDATE itself (moved rows, new
    /// versions): its scans of later partitions do not see them, as Postgres' scan does not
    /// see the statement's own changes.
    pub horizon: pgmem_storage::RowId,
    /// The partitioned table the UPDATE names: moved rows are routed from it.
    pub root: Arc<TableDef>,
    /// The view of that table it names instead, whose CHECK OPTION the moved rows must satisfy.
    pub view: Option<pgmem_ir::ObjectName>,
    /// Whose policies check the moved rows (None: nobody's).
    pub rls: Option<crate::rls::RlsUser>,
    /// The name RETURNING knows it by.
    pub alias: Rc<str>,
    /// The UPDATE's RETURNING list, bound over `root`.
    pub returning: Rc<[Expr]>,
    /// Each row moves, or is stored where it stays, as it is scanned, not once its partition is
    /// done: a BEFORE DELETE or BEFORE INSERT trigger may look at, or change, the rows before it.
    pub at_once: bool,
    /// Rows that wait for their partition's UPDATE to end.
    pub waiting: Vec<MovedRow>,
    /// An INSERT stores a moved row: its foreign keys go to `unchecked`.
    pub storing: bool,
    /// The moved rows stored since the partition's UPDATE began. Their foreign keys are checked
    /// at its end: they may reference a row that it moves or changes later.
    pub unchecked: Vec<(Arc<TableDef>, Row)>,
    /// How many rows moved since the partition's UPDATE began.
    pub count: u64,
    /// Their RETURNING rows, each with its place among the partition's (`MovedRow::pos`).
    pub returned: Vec<(usize, Row)>,
}

/// A row an UPDATE of a partitioned table moves to another partition.
#[derive(Debug)]
pub struct MovedRow {
    /// The partition the row leaves.
    pub leaf: Arc<TableDef>,
    pub id: pgmem_storage::RowId,
    /// The old and the new version, in the leaving partition's layout.
    pub old: Row,
    pub new: Row,
    /// The FROM row it was joined with (empty without FROM), for RETURNING.
    pub from: Row,
    /// Its place among the RETURNING rows of the partition it leaves (rows are returned in
    /// scan order, moved or not).
    pub pos: usize,
    /// The UPDATE reads its target's columns: SELECT policies check the row too.
    pub reads: bool,
    /// How many rows scanned before it stay in the partition.
    pub stayed: usize,
}

impl StatementState {
    /// A setting as this statement sees it: its own `set_config` changes first.
    pub fn setting(&self, env: &crate::session::SessionEnv, name: &str) -> Option<String> {
        let key = name.to_ascii_lowercase();
        if let Some((_, v, _)) = self.settings.borrow().iter().rev().find(|(n, _, _)| *n == key) {
            return Some(v.clone());
        }
        env.setting(&key).or_else(|| crate::settings::lookup(&key).and_then(|d| d.boot).map(str::to_owned))
    }
}

/// Everything an expression needs at run time.
pub struct EvalCtx<'a> {
    pub txn: &'a Txn,
    pub params: &'a [Value],
    pub env: &'a SessionEnv,
    pub state: &'a StatementState,
    /// Rows of enclosing queries, innermost last.
    pub outer: Vec<Row>,
    /// The catalog relations read with this `txn` and `env`, which cannot change under it.
    pub catalog_cache: Rc<CatalogCache>,
}

impl<'a> EvalCtx<'a> {
    pub fn new(txn: &'a Txn, params: &'a [Value], env: &'a SessionEnv, state: &'a StatementState) -> EvalCtx<'a> {
        EvalCtx { txn, params, env, state, outer: Vec::new(), catalog_cache: Rc::default() }
    }

    /// A context for a subquery evaluated on behalf of `row`.
    pub fn child(&self, row: &[Value]) -> EvalCtx<'a> {
        let mut outer = self.outer.clone();
        outer.push(row.to_vec());
        EvalCtx {
            txn: self.txn,
            params: self.params,
            env: self.env,
            state: self.state,
            outer,
            catalog_cache: Rc::clone(&self.catalog_cache),
        }
    }
}

/// Evaluates the constant subexpressions of `expr` (catching errors PostgreSQL's constant
/// folding raises before scanning any rows, e.g. `1 / 0` in an `ALTER ... USING` on an empty
/// table). Volatile or user function calls are left alone.
pub fn check_constant_errors(expr: &Expr, ctx: &EvalCtx) -> SqlResult<()> {
    fn evaluable(e: &Expr) -> bool {
        let mut ok = true;
        e.walk(&mut |node| match node {
            Expr::Col(_)
            | Expr::Element
            | Expr::Outer { .. }
            | Expr::Param(_)
            | Expr::Subquery { .. }
            | Expr::AggCall(_)
            | Expr::WindowCall(_)
            | Expr::SrfCall { .. } => ok = false,
            Expr::Call { func, .. } if !crate::funcs::is_immutable(func) => ok = false,
            _ => {}
        });
        ok
    }
    if evaluable(expr) {
        eval(expr, &[], ctx)?;
        return Ok(());
    }
    match expr {
        Expr::Subquery { .. } | Expr::AggCall(_) | Expr::WindowCall(_) => Ok(()),
        // The domains of a DEFAULT are checked when the call needs it.
        Expr::JsonDefaults { call, defaults } => {
            let has_domain = |d: &Expr| {
                let mut found = false;
                d.walk(&mut |e| found |= matches!(e, Expr::CoerceToDomain(_)));
                found
            };
            check_constant_errors(call, ctx)?;
            defaults.iter().filter(|d| !has_domain(d)).try_for_each(|d| check_constant_errors(d, ctx))
        }
        _ => {
            for child in expr.children() {
                check_constant_errors(child, ctx)?;
            }
            Ok(())
        }
    }
}

/// GROUPING(): its value for the grouping set the row belongs to (the set index is column
/// `col`, or the value of the one argument for a subquery's GROUPING() of an outer query).
fn grouping(col: usize, values: &[i32], args: &[Expr], row: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let v = match args.first() {
        Some(a) if col == crate::plan::GROUPING_SET_ARG => Some(eval(a, row, ctx)?),
        _ => row.get(col).cloned(),
    };
    let set = match v {
        Some(Value::Int4(i)) => usize::try_from(i).unwrap_or(0),
        _ => 0,
    };
    Ok(Value::Int4(values.get(set).copied().unwrap_or(0)))
}

/// `v IS NULL`, or `v IS NOT NULL` when `negated`. A row is NULL when all its fields are, and not
/// NULL when none is, so a row with some NULL fields is neither. Fields that are rows themselves
/// are not looked into.
fn null_test(v: &Value, negated: bool) -> bool {
    match v {
        Value::Record(_, fields) => fields.iter().all(|f| f.is_null() != negated),
        v => v.is_null() != negated,
    }
}

pub fn eval(expr: &Expr, row: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    pgmem_types::stack::check()?;
    Ok(match expr {
        Expr::Const(v) => v.clone(),
        Expr::Col(i) => {
            row.get(*i).cloned().ok_or_else(|| SqlError::internal(format!("column index {i} out of range ({} columns)", row.len())))?
        }
        Expr::Outer { depth, idx } => {
            let level =
                ctx.outer.len().checked_sub(*depth).ok_or_else(|| SqlError::internal("outer reference without an enclosing row"))?;
            ctx.outer[level].get(*idx).cloned().ok_or_else(|| SqlError::internal("outer column index out of range"))?
        }
        Expr::Param(i) => ctx
            .params
            .get(*i)
            .cloned()
            .ok_or_else(|| SqlError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${}", i + 1)))?,
        Expr::Call { func, args } => {
            let mut vals = Vec::with_capacity(args.len());
            let mut null = false;
            // Only bound-aware functions see an array's lower bounds.
            let keep_bounds = BOUND_AWARE.contains(&func.name);
            for a in args {
                let v = eval(a, row, ctx)?;
                null |= v.is_null();
                vals.push(if keep_bounds { v } else { v.unbounded() });
            }
            // The arguments after a NULL are evaluated too, and may fail.
            if func.strict && null {
                return Ok(Value::Null);
            }
            (func.f)(&vals, ctx)?
        }
        Expr::Cast { expr, to, typmod, explicit, total, .. } => {
            let v = eval(expr, row, ctx)?;
            match to {
                _ if *total => crate::cast::cast_operand(v, to, *typmod, *explicit)?,
                pgmem_types::Type::Reg(kind) => crate::reg::to_reg(v, *kind, ctx.txn.catalog(), &ctx.env.user)?,
                pgmem_types::Type::Array(e) if let pgmem_types::Type::Reg(kind) = **e => {
                    crate::reg::to_reg_array(v, kind, ctx.txn.catalog(), &ctx.env.user)?
                }
                pgmem_types::Type::AclItem => crate::acl::with_roles(crate::cast::cast_value_ctx(v, to, *typmod, *explicit)?, ctx)?,
                pgmem_types::Type::Array(e) if **e == pgmem_types::Type::AclItem => {
                    crate::acl::with_roles(crate::cast::cast_value_ctx(v, to, *typmod, *explicit)?, ctx)?
                }
                _ => crate::cast::cast_value_ctx(v, to, *typmod, *explicit)?,
            }
        }
        Expr::And(items) => {
            let mut saw_null = false;
            for e in items {
                match eval(e, row, ctx)? {
                    Value::Bool(false) => return Ok(Value::Bool(false)),
                    Value::Null => saw_null = true,
                    _ => {}
                }
            }
            if saw_null { Value::Null } else { Value::Bool(true) }
        }
        Expr::Or(items) => {
            let mut saw_null = false;
            for e in items {
                match eval(e, row, ctx)? {
                    Value::Bool(true) => return Ok(Value::Bool(true)),
                    Value::Null => saw_null = true,
                    _ => {}
                }
            }
            if saw_null { Value::Null } else { Value::Bool(false) }
        }
        Expr::Not(e) => match eval(e, row, ctx)? {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        },
        Expr::IsNull { expr, negated } => {
            let v = eval(expr, row, ctx)?;
            Value::Bool(null_test(&v, *negated))
        }
        Expr::IsDistinct { left, right, negated } => {
            let l = eval(left, row, ctx)?;
            let r = eval(right, row, ctx)?;
            let distinct = match (l.is_null(), r.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                (false, false) => !pgmem_types::compare_values(&l, &r)?.is_eq(),
            };
            Value::Bool(distinct != *negated)
        }
        Expr::Case { operand, whens, else_result } => {
            let op = operand.as_ref().map(|o| eval(o, row, ctx)).transpose()?;
            for (w, t) in whens {
                let hit = match &op {
                    // The simple form's WHEN is bound as `operand = value` already.
                    Some(_) | None => eval(w, row, ctx)?.is_true(),
                };
                if hit {
                    return eval(t, row, ctx);
                }
            }
            match else_result {
                Some(e) => eval(e, row, ctx)?,
                None => Value::Null,
            }
        }
        Expr::Coalesce(items) => {
            for e in items {
                let v = eval(e, row, ctx)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Value::Null
        }
        Expr::MinMax { args, greatest } => {
            let mut best: Option<Value> = None;
            for e in args {
                let v = eval(e, row, ctx)?;
                if v.is_null() {
                    continue;
                }
                best = Some(match best {
                    None => v,
                    Some(b) => {
                        let ord = pgmem_types::compare_values(&v, &b)?;
                        if (*greatest && ord.is_gt()) || (!*greatest && ord.is_lt()) { v } else { b }
                    }
                });
            }
            best.unwrap_or(Value::Null)
        }
        Expr::NullIf(a, b) => {
            let l = eval(a, row, ctx)?;
            let r = eval(b, row, ctx)?;
            let equal = match (&l, &r) {
                (Value::Null, _) | (_, Value::Null) => false,
                // The binder leaves this pair as it is: the result is the `timestamp`.
                (Value::Timestamp(x), Value::Timestamptz(y)) => pgmem_types::zone::from_local(*x) == *y,
                _ => pgmem_types::compare_values(&l, &r)?.is_eq(),
            };
            if equal { Value::Null } else { l }
        }
        Expr::InList { probe, list, cmp, negated } => {
            let p = eval(probe, row, ctx)?;
            if p.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for e in list {
                let v = eval(e, row, ctx)?;
                if v.is_null() {
                    saw_null = true;
                    continue;
                }
                if (cmp.f)(&[p.clone(), v], ctx)?.is_true() {
                    return Ok(Value::Bool(!*negated));
                }
            }
            if saw_null { Value::Null } else { Value::Bool(*negated) }
        }
        Expr::AnyAll { left, array, cmp, all } => {
            let l = eval(left, row, ctx)?;
            let arr = eval(array, row, ctx)?;
            let items = match arr.unbounded() {
                Value::Null => return Ok(Value::Null),
                // Every element counts, whatever the dimensions.
                Value::Array(items) => {
                    pgmem_types::binary::array_flatten(&items).into_iter().cloned().map(Value::into_item).collect::<Vec<_>>()
                }
                other => return Err(SqlError::internal(format!("ANY/ALL over non-array {}", other.kind()))),
            };
            quantified(&l, items.into_iter(), cmp, *all, ctx)?
        }
        Expr::Subquery { id, plan, kind, correlated, .. } => {
            // EXISTS reads no further than the first row.
            let run = |plan: &crate::plan::Rel, ctx: &EvalCtx| {
                if matches!(kind, SubqueryKind::Exists { .. }) { crate::run::first_row(plan, ctx) } else { run(plan, ctx) }
            };
            let rows = if *correlated {
                Rc::new(run(plan, &ctx.child(row))?)
            } else {
                let cached = ctx.state.subqueries.borrow().get(&id.0).cloned();
                match cached {
                    Some(r) => r,
                    None => {
                        let r = Rc::new(run(plan, &ctx.child(row))?);
                        ctx.state.subqueries.borrow_mut().insert(id.0, Rc::clone(&r));
                        r
                    }
                }
            };
            match kind {
                SubqueryKind::Exists { .. } => Value::Bool(!rows.is_empty()),
                SubqueryKind::Scalar => match rows.len() {
                    0 => Value::Null,
                    1 => rows[0].first().cloned().unwrap_or(Value::Null),
                    _ => {
                        return Err(SqlError::new(
                            code::CARDINALITY_VIOLATION,
                            "more than one row returned by a subquery used as an expression",
                        ));
                    }
                },
                SubqueryKind::Row => match rows.len() {
                    0 => Value::Null,
                    1 => Value::Record(pgmem_types::usertype::RECORD_OID, rows[0].clone()),
                    _ => {
                        return Err(SqlError::new(
                            code::CARDINALITY_VIOLATION,
                            "more than one row returned by a subquery used as an expression",
                        ));
                    }
                },
                SubqueryKind::Array { stacked } => array_subquery(&rows, *stacked)?,
                SubqueryKind::Quantified { probe, cmp, all } => {
                    let p = eval(probe, row, ctx)?;
                    quantified(&p, rows.iter().map(|r| r.first().cloned().unwrap_or(Value::Null)), cmp, *all, ctx)?
                }
            }
        }
        Expr::SrfCall { .. } => {
            return Err(SqlError::feature_not_supported("set-returning function called in a context that cannot accept a set"));
        }
        Expr::Array { items, stacked } => {
            let vals = items.iter().map(|e| eval(e, row, ctx)).collect::<SqlResult<Vec<_>>>()?;
            if *stacked { stack_arrays(vals)? } else { Value::Array(vals) }
        }
        Expr::Subscript { expr, subs, slice } => {
            let arr = eval(expr, row, ctx)?;
            let (lower, items) = match arr {
                Value::Array(items) => (Vec::new(), items),
                Value::BoundedArray(lb, items) => (lb, items),
                _ => return Ok(Value::Null),
            };
            let mut bounds = Vec::with_capacity(subs.len());
            for s in subs {
                let lo = s.lower.as_ref().map(|e| eval(e, row, ctx)).transpose()?;
                let hi = s.upper.as_ref().map(|e| eval(e, row, ctx)).transpose()?;
                // A NULL subscript makes the whole result NULL.
                if lo.as_ref().is_some_and(Value::is_null) || hi.as_ref().is_some_and(Value::is_null) {
                    return Ok(Value::Null);
                }
                // Subscripts count from the dimension's lower bound.
                let shift = i64::from(lower.get(bounds.len()).copied().unwrap_or(1)) - 1;
                bounds.push((lo.and_then(|v| v.as_i64()).map(|v| v - shift), hi.and_then(|v| v.as_i64()).map(|v| v - shift), s.range));
            }
            if *slice { array_slice(&items, &bounds) } else { array_element(&items, &bounds) }
        }
        Expr::Row { fields, type_oid, whole, .. } => {
            if let Some(present) = whole.as_ref().and_then(|w| w.present.as_ref())
                && eval(present, row, ctx)?.is_null()
            {
                return Ok(Value::Null);
            }
            Value::Record(*type_oid, fields.iter().map(|e| eval(e, row, ctx)).collect::<SqlResult<Vec<_>>>()?)
        }
        Expr::Grouping { col, values, args, .. } => grouping(*col, values, args, row, ctx)?,
        Expr::Field { expr, idx } => match eval(expr, row, ctx)? {
            Value::Record(_, mut fields) if *idx < fields.len() => fields.swap_remove(*idx),
            Value::Null => Value::Null,
            other => return Err(SqlError::internal(format!("field selection from {}", other.kind()))),
        },
        Expr::Store { expr, steps, value } => {
            let old = eval(expr, row, ctx)?;
            store(old, steps, value, row, ctx)?
        }
        Expr::CoerceToDomain(d) => {
            let v = eval(&d.expr, row, ctx)?;
            check_domain(d, &v, ctx)?;
            v
        }
        Expr::ArrayCoerce(a) => convert_elements(a, eval(&a.expr, row, ctx)?, ctx)?,
        // `convert_elements` passes the element as the row.
        Expr::Element => row.first().cloned().ok_or_else(|| SqlError::internal("array element outside a conversion"))?,
        Expr::JsonDefaults { call, defaults } => {
            let Expr::Call { func, args } = &**call else { return Err(SqlError::internal("DEFAULT without an SQL/JSON call")) };
            let args = args.iter().map(|a| Ok(eval(a, row, ctx)?.unbounded())).collect::<SqlResult<Vec<_>>>()?;
            crate::funcs::sqljson::with_defaults(func.name, &args, defaults, row, ctx)?
        }
        Expr::AggCall(_) | Expr::WindowCall(_) => return Err(SqlError::internal("unresolved aggregate or window call")),
    })
}

/// `ARRAY[...]` of arrays, which become its inner dimensions (`ExecEvalArrayExpr`): all of one shape
/// (lengths and lower bounds), or all NULL or without dimensions, which makes the empty array.
pub(crate) fn stack_arrays(vals: Vec<Value>) -> SqlResult<Value> {
    let empty = |v: &Value| match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    let empties = vals.iter().filter(|v| empty(v)).count();
    if empties == vals.len() {
        return Ok(Value::Array(Vec::new()));
    }
    let first = crate::agg::shape(&vals[0]);
    if empties > 0 || vals.iter().any(|v| crate::agg::shape(v) != first) {
        return Err(SqlError::new(
            code::ARRAY_SUBSCRIPT_ERROR,
            "multidimensional arrays must have array expressions with matching dimensions",
        ));
    }
    Ok(crate::agg::array_of_items(vals))
}

/// `ARRAY(SELECT ...)`: the first column of each row, or the arrays it holds stacked into one more dimension.
fn array_subquery(rows: &[Vec<Value>], stacked: bool) -> SqlResult<Value> {
    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        let v = r.first().cloned().unwrap_or(Value::Null);
        if stacked {
            crate::agg::check_stackable(&items, &v)?;
        }
        items.push(if stacked { v } else { v.into_element() });
    }
    Ok(crate::agg::array_of_items(items))
}

/// Functions that see arrays' lower bounds (the rest see bounded arrays as plain ones).
const BOUND_AWARE: &[&str] = &[
    crate::funcs::array::ELEMENT,
    "__pgmem_collation_key",
    crate::cast::UNPADDED,
    // The cast of a char(n)[] to an array of another string type; the SQL function takes no array.
    "rtrim",
    "array_append",
    "array_cat",
    "array_dims",
    "array_eq",
    "array_fill",
    "array_length",
    "array_lower",
    "array_ndims",
    "array_position",
    "array_positions",
    "array_prepend",
    "array_remove",
    "array_replace",
    "array_reverse",
    "array_shuffle",
    "array_sort",
    "array_upper",
    "greatest",
    "least",
    "||",
    "=",
    "<>",
    "<",
    "<=",
    ">",
    ">=",
];

/// `x op ANY/ALL (items)` with three-valued logic.
fn quantified(l: &Value, items: impl Iterator<Item = Value>, cmp: &crate::plan::Func, all: bool, ctx: &EvalCtx) -> SqlResult<Value> {
    let mut saw_null = false;
    let mut any_item = false;
    for item in items {
        any_item = true;
        if l.is_null() || item.is_null() {
            saw_null = true;
            continue;
        }
        let hit = (cmp.f)(&[l.clone(), item], ctx)?;
        // Rows with a NULL field can compare as NULL.
        if hit.is_null() {
            saw_null = true;
            continue;
        }
        let hit = hit.is_true();
        if all && !hit {
            return Ok(Value::Bool(false));
        }
        if !all && hit {
            return Ok(Value::Bool(true));
        }
    }
    if !any_item {
        return Ok(Value::Bool(all));
    }
    if saw_null { Ok(Value::Null) } else { Ok(Value::Bool(all)) }
}

/// `old` with what `steps` lead to replaced by `value` ([`Expr::Store`]).
fn store(old: Value, steps: &[StoreStep], value: &Expr, row: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some((step, rest)) = steps.split_first() else { return eval(value, row, ctx) };
    match step {
        StoreStep::Field { idx, type_oid, width } => {
            let mut fields = match old {
                Value::Record(_, fields) => fields,
                _ => vec![Value::Null; *width],
            };
            if let Some(slot) = fields.get_mut(*idx) {
                let field = std::mem::replace(slot, Value::Null);
                *slot = store(field, rest, value, row, ctx)?;
            }
            Ok(Value::Record(*type_oid, fields))
        }
        StoreStep::Subscripts(parts) => {
            let mut subs = Vec::with_capacity(parts.len());
            for part in parts {
                let bound = |e: &Option<Expr>| -> SqlResult<Option<i64>> {
                    let Some(e) = e else { return Ok(None) };
                    let v = eval(e, row, ctx)?;
                    if v.is_null() {
                        return Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null"));
                    }
                    Ok(v.as_i64())
                };
                subs.push((bound(&part.lower)?, bound(&part.upper)?, part.range));
            }
            // A slice is replaced whole: only an element is stored into further.
            let element = match &old {
                Value::Array(items) | Value::BoundedArray(_, items) if !rest.is_empty() => array_element(items, &subs),
                _ => Value::Null,
            };
            let new = store(element, rest, value, row, ctx)?;
            crate::funcs::array::store(&old, &subs, new)
        }
    }
}

/// `arr[i][j]...`: NULL unless there is exactly one subscript per dimension, all in range.
fn array_element(items: &[Value], subs: &[(Option<i64>, Option<i64>, bool)]) -> Value {
    let mut cur = items;
    for (k, (i, _, _)) in subs.iter().enumerate() {
        let Some(i) = *i else { return Value::Null };
        let Some(item) = usize::try_from(i - 1).ok().and_then(|i| cur.get(i)) else { return Value::Null };
        if k + 1 == subs.len() {
            return if matches!(item, Value::Array(_)) { Value::Null } else { item.clone().into_item() };
        }
        match item {
            Value::Array(inner) => cur = inner,
            _ => return Value::Null,
        }
    }
    Value::Null
}

/// `arr[lo:hi][...]`: every dimension sliced (a bare index `i` is `1:i`, missing bounds are
/// the array's); an empty result is the empty array.
fn array_slice(items: &[Value], subs: &[(Option<i64>, Option<i64>, bool)]) -> Value {
    fn go(items: &[Value], subs: &[(Option<i64>, Option<i64>, bool)]) -> Option<Vec<Value>> {
        let Some(((lo, hi, range), rest)) = subs.split_first() else { return Some(items.to_vec()) };
        let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
        let (lo, hi) = if *range { (lo.unwrap_or(1), hi.unwrap_or(len)) } else { (1, lo.unwrap_or(len)) };
        let (lo, hi) = (lo.max(1), hi.min(len));
        if lo > hi {
            return None;
        }
        let picked = &items[usize::try_from(lo - 1).unwrap_or(0)..usize::try_from(hi).unwrap_or(0)];
        if rest.is_empty() {
            return Some(picked.to_vec());
        }
        let mut out = Vec::with_capacity(picked.len());
        for p in picked {
            match p {
                Value::Array(inner) => out.push(Value::Array(go(inner, rest)?)),
                other => out.push(other.clone()),
            }
        }
        Some(out)
    }
    Value::Array(go(items, subs).unwrap_or_default())
}

/// `ExecEvalArrayCoerce`: the array `v`, with its bounds, each element converted.
fn convert_elements(a: &crate::plan::ArrayCoercion, v: Value, ctx: &EvalCtx) -> SqlResult<Value> {
    let all = |items: Vec<Value>| {
        let one = |item: Value| match item {
            // An inner dimension.
            Value::Array(_) => convert_elements(a, item, ctx),
            item => eval(&a.element, &[item.into_item()], ctx).map(Value::into_element),
        };
        items.into_iter().map(one).collect::<SqlResult<Vec<_>>>()
    };
    Ok(match v {
        Value::Null => Value::Null,
        Value::Array(items) => Value::Array(all(items)?),
        Value::BoundedArray(bounds, items) => Value::array_with_bounds(bounds, all(items)?),
        other => return Err(SqlError::internal(format!("conversion of the elements of {}", other.kind()))),
    })
}

/// Evaluates a predicate: true only for SQL TRUE.
/// `ExecEvalConstraintNotNull` / `ExecEvalConstraintCheck`: a CHECK that yields NULL passes.
fn check_domain(d: &crate::plan::DomainCoercion, v: &Value, ctx: &EvalCtx) -> SqlResult<()> {
    let violated = |e: SqlError| match d.json_default {
        Some(clause) => crate::funcs::sqljson::unfit(clause, "DEFAULT", e),
        None => e,
    };
    if d.not_null && v.is_null() {
        return Err(violated(SqlError::new(code::NOT_NULL_VIOLATION, format!("domain {} does not allow null values", d.domain))));
    }
    let one = std::slice::from_ref(v);
    for (name, check) in &d.checks {
        if matches!(eval(check, one, ctx)?, Value::Bool(false)) {
            let e = SqlError::new(code::CHECK_VIOLATION, format!("value for domain {} violates check constraint \"{name}\"", d.domain));
            return Err(violated(e.with_constraint(name.clone())));
        }
    }
    Ok(())
}

pub fn eval_pred(expr: &Expr, row: &[Value], ctx: &EvalCtx) -> SqlResult<bool> {
    Ok(eval(expr, row, ctx)?.is_true())
}
