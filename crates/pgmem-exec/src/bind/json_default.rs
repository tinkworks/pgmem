//! What an SQL/JSON clause takes as its `DEFAULT` (`transformJsonBehavior`): by the node that PostgreSQL's
//! analysis gives for it, which is noted while it is bound. The bound expression no longer tells: constants are
//! folded in it, and conversions that change nothing are left out.

use super::expr::Bound;
use super::{Binder, Clause, Ctx, at_expr};
use crate::plan::{AggCall, Expr};
use pgmem_catalog::Catalog;
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Type};

impl Binder<'_> {
    /// Binds `args`, those of a `JSON_VALUE` or `JSON_QUERY` call as the parser wrote it: each `DEFAULT` follows
    /// the code of its clause, at the end.
    pub(super) fn bind_json_args(&self, args: &[ir::Expr], ctx: &Ctx) -> SqlResult<Vec<Bound>> {
        let is_default = |i: usize| matches!(args.len() - i, 1 | 3);
        let bind = |(i, arg)| if is_default(i) { self.bind_json_default(arg, ctx, false) } else { self.bind_expr(arg, ctx) };
        args.iter().enumerate().map(bind).collect()
    }

    /// The same for a `JSON_TABLE`: groups of a column's position and its two `DEFAULT`s follow the first five
    /// arguments. `lateral`: whether the level around that of `ctx` has the FROM items before it.
    pub(super) fn bind_json_table_args(&self, args: &[ir::Expr], ctx: &Ctx, lateral: bool) -> SqlResult<Vec<Bound>> {
        let is_default = |i: usize| i.checked_sub(5).is_some_and(|i| i % 3 != 0);
        let bind = |(i, arg)| if is_default(i) { self.bind_json_default(arg, ctx, lateral) } else { self.bind_expr(arg, ctx) };
        args.iter().enumerate().map(bind).collect()
    }

    fn bind_json_default(&self, e: &ir::Expr, ctx: &Ctx, lateral: bool) -> SqlResult<Bound> {
        let bound = self.bind_expr(e, ctx)?;
        let refusal = if !self.json_default.get() {
            "can only specify a constant, non-aggregate function, or operator expression for DEFAULT"
        } else if ctx.clause != Clause::DomainCheck && reads_column(&bound.0, lateral) {
            "DEFAULT expression must not contain column references"
        } else if returns_set(&bound.0) {
            "DEFAULT expression must not return a set"
        } else {
            return Ok(bound);
        };
        Err(at_expr(SqlError::datatype_mismatch(refusal), e))
    }

    /// Notes whether `e`, bound to `bound`, can be a `DEFAULT` (`ValidJsonBehaviorDefaultExpr`): whether it is a
    /// `Const`, a `FuncExpr` or an `OpExpr`.
    pub(super) fn leave_json_default(&self, e: &ir::Expr, bound: Option<&Expr>) {
        self.json_default.set(match e {
            // A conversion is as its argument is, unless it calls a function: `note_json_default_cast`.
            ir::Expr::Cast { .. } | ir::Expr::Collate { .. } => return,
            ir::Expr::Literal(_)
            | ir::Expr::TypedString { .. }
            | ir::Expr::Unary { .. }
            | ir::Expr::Like { .. }
            | ir::Expr::SimilarTo { .. }
            | ir::Expr::AtTimeZone { .. } => true,
            ir::Expr::Binary { left, right, .. } => is_one_operator(left, right),
            // One item is compared by the operator itself, several are an array.
            ir::Expr::InList { expr, list, .. } => matches!(list.as_slice(), [item] if is_one_operator(expr, item)),
            ir::Expr::Function(f) => {
                f.over.is_none() && !matches!(bound, Some(Expr::AggCall(_) | Expr::Grouping { .. })) && !has_own_node(f)
            }
            _ => false,
        });
    }

    /// The same for a cast from `from`, with the modifier `from_typmod`, to `to`. `operand`: whether what it
    /// converts can be a `DEFAULT`.
    pub(super) fn note_json_default_cast(&self, operand: bool, (from, from_typmod): (&Type, i32), (to, typmod): (&Type, i32)) {
        self.json_default.set(operand || cast_calls_function(self.catalog, (from, from_typmod), (to, typmod)));
    }
}

/// Whether PostgreSQL compares `left` with `right` by one operator, not field by field nor with a subquery's row.
fn is_one_operator(left: &ir::Expr, right: &ir::Expr) -> bool {
    match (left, right) {
        (ir::Expr::Row(l), ir::Expr::Row(_)) => l.len() == 1,
        (ir::Expr::Row(_), ir::Expr::Subquery(_)) => false,
        _ => true,
    }
}

/// Whether what is written as the call `f` is no function to PostgreSQL but has a node of its own:
/// `CoalesceExpr`, `MinMaxExpr`, `NullIfExpr`, `SQLValueFunction`, `JsonConstructorExpr`, `JsonExpr`, ...
fn has_own_node(f: &ir::FunctionCall) -> bool {
    let [name] = f.name.0.as_slice() else { return false };
    match name.as_str() {
        "coalesce" | "greatest" | "least" | "nullif" => true,
        "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => true,
        "current_user" | "current_role" | "session_user" | "user" | "current_catalog" => true,
        // `current_schema()` is a function.
        "current_schema" => matches!(f.form, ir::CallForm::SqlSyntax),
        "json" | "json_scalar" | "json_serialize" | "merge_action" => true,
        _ => name.starts_with("__pgmem_json_") || name == "__pgmem_is_json",
    }
}

/// Whether PostgreSQL calls a function to convert a value of type `from` to `to`, or to its length or precision.
/// Otherwise it relabels the value, or converts it through text.
fn cast_calls_function(catalog: &Catalog, (from, from_typmod): (&Type, i32), (to, typmod): (&Type, i32)) -> bool {
    if *from == Type::Unknown {
        // A parameter takes the type, without the modifier.
        return typmod >= 0 && !to.is_domain();
    }
    if from == to && (typmod < 0 || typmod == from_typmod) {
        return false;
    }
    let (base, typmod) = match to {
        Type::Domain(oid) => pgmem_types::usertype::domain_base(*oid).unwrap_or((to.base(), -1)),
        _ => (to.clone(), typmod),
    };
    let source = from.base();
    if typmod >= 0 && (source != base || typmod != from_typmod) {
        return true;
    }
    if source == base {
        return false;
    }
    match (crate::deparse::cast_method(catalog, &source, &base), &source, &base) {
        (Some(method), ..) => method == 'f',
        // `ArrayCoerceExpr` holds the conversion of an element.
        (None, Type::Array(source), Type::Array(base)) => cast_calls_function(catalog, (source, -1), (base, -1)),
        _ => false,
    }
}

/// `contain_var_clause`: whether `e` reads a column of its own query, but for what only a subquery of it reads.
/// `lateral`: the query's columns are those of the level around.
fn reads_column(e: &Expr, lateral: bool) -> bool {
    match e {
        Expr::Col(_) => true,
        Expr::Outer { depth, .. } => lateral && *depth == 1,
        // One of a query further out has the columns of that query.
        Expr::AggCall(a) => a.levels_up == 0 && a.exprs().any(|e| reads_column(e, lateral)),
        Expr::Grouping { levels_up: 1.., .. } => false,
        // PARTITION BY and ORDER BY are in the query's window clause, not in the `WindowFunc`.
        Expr::WindowCall(w) => w.args.iter().chain(w.agg.iter().flat_map(AggCall::exprs)).any(|e| reads_column(e, lateral)),
        _ => e.children().into_iter().any(|e| reads_column(e, lateral)),
    }
}

/// `expression_returns_set`.
fn returns_set(e: &Expr) -> bool {
    matches!(e, Expr::SrfCall { .. }) || e.children().into_iter().any(returns_set)
}
