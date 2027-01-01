//! Bound plans: what the binder produces and the executor runs. Names are resolved to row
//! positions, operators and functions to implementations, and every expression has a type.

use crate::eval::EvalCtx;
use pgmem_catalog::Oid;
use pgmem_types::{SqlResult, Type, Value};
use std::fmt;
use std::sync::Arc;

pub type Row = Vec<Value>;

/// One result column, as described in `RowDescription`.
#[derive(Clone, Debug, PartialEq)]
pub struct OutCol {
    pub name: String,
    pub ty: Type,
    /// OID and attribute number of the table or view column it is, also when read through subqueries and
    /// WITH queries; zeros when it is none.
    pub table_oid: Oid,
    pub attnum: i16,
    pub typmod: i32,
    pub(crate) doubt: crate::bind::describe::Doubt,
    /// See `ScopeCol::collation`.
    pub collation: Option<Oid>,
    /// Its expression, where the planner may find a constant.
    pub(crate) computed: Option<std::sync::Arc<crate::bind::describe::Computed>>,
}

impl OutCol {
    pub fn new(name: impl Into<String>, ty: Type) -> OutCol {
        OutCol { name: name.into(), ty, table_oid: 0, attnum: 0, typmod: -1, doubt: Default::default(), collation: None, computed: None }
    }
}

/// A scalar function implementation: arguments are already evaluated.
pub type ScalarFn = fn(&[Value], &EvalCtx) -> SqlResult<Value>;
/// A set-returning function implementation producing whole rows.
pub type SrfFn = fn(&[Value], &EvalCtx) -> SqlResult<Vec<Row>>;
/// Produces the rows of a virtual catalog relation from the running transaction's catalog
/// and the session.
pub type VirtualRowsFn = fn(&EvalCtx) -> SqlResult<Vec<Row>>;
/// The rows of a virtual relation whose first column (its `oid`) is one of the given OIDs: those
/// rows of its [`VirtualRowsFn`], in the same order, without making the others.
pub type KeyedRowsFn = fn(&EvalCtx, &[u32]) -> SqlResult<Vec<Row>>;

/// A virtual relation's row source (compared by function address, like [`Srf`]).
#[derive(Clone, Copy)]
pub struct VirtualRows {
    pub rows: VirtualRowsFn,
    /// The rows cannot change while a query runs ([`crate::catalog_views::Def::fixed`]).
    pub fixed: bool,
    /// The rows by OID, for a relation that has many and is often read for one (`pg_class`).
    pub keyed: Option<KeyedRowsFn>,
}

impl PartialEq for VirtualRows {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.rows, other.rows)
    }
}

impl VirtualRows {
    /// The relation's rows. A catalog row that deparses an expression too deep for the stack
    /// fails the query with 54001 (as ruleutils' `check_stack_depth` does) rather than giving a
    /// missing row, a NULL or an empty text in its place.
    pub fn compute(&self, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
        let rows = crate::deparse::guarded(|| (self.rows)(ctx));
        #[cfg(test)]
        crate::catalog_views::keyed::count(&rows);
        rows
    }

    /// The rows whose OID is one of `oids` ([`KeyedRowsFn`]); None when the relation has no such
    /// function.
    pub fn compute_keyed(&self, ctx: &EvalCtx, oids: &[u32]) -> Option<SqlResult<Vec<Row>>> {
        let keyed = self.keyed?;
        let rows = crate::deparse::guarded(|| keyed(ctx, oids));
        #[cfg(test)]
        crate::catalog_views::keyed::count(&rows);
        Some(rows)
    }
}

impl fmt::Debug for VirtualRows {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VirtualRows")
    }
}

/// A function pointer with a name, compared by name (pointer identity is not stable).
#[derive(Clone, Copy)]
pub struct Func {
    pub name: &'static str,
    pub f: ScalarFn,
    /// STRICT: any NULL argument yields NULL without calling `f`.
    pub strict: bool,
    /// Whether the overload called is immutable, where the call says which one it is
    /// ([`crate::funcs::is_immutable`]).
    pub immutable: Option<bool>,
}

impl PartialEq for Func {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.strict == other.strict && std::ptr::fn_addr_eq(self.f, other.f)
    }
}

impl fmt::Debug for Func {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}()", self.name)
    }
}

#[derive(Clone, Copy)]
pub struct Srf {
    pub name: &'static str,
    pub f: SrfFn,
}

impl PartialEq for Srf {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.f, other.f)
    }
}

impl fmt::Debug for Srf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}()", self.name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SubqueryKind {
    /// `(SELECT x ...)`: at most one row, one column.
    Scalar,
    /// `EXISTS (...)`. `written`: the query as written, when the plan leaves out parts that
    /// cannot change the result (they still tell `EXISTS (SELECT 1 ...)` from
    /// `EXISTS (SELECT 2 ...)` when the two are compared).
    Exists { written: Option<Arc<Rel>> },
    /// `probe op ANY/ALL (SELECT ...)` (IN is `= ANY`).
    Quantified { probe: Box<Expr>, cmp: Func, all: bool },
    /// `ARRAY(SELECT ...)`.
    /// `ARRAY(SELECT ...)`. `stacked`: of arrays, which become the inner dimensions of the result.
    Array { stacked: bool },
    /// `SET (a, b) = (SELECT x, y ...)`: at most one row, as a record (NULL without rows).
    Row,
}

/// An identifier the binder hands out: of a subquery (its rows are cached under it) or a CTE.
/// Any two compare equal, so that two copies of the same subquery text do, as in Postgres. What
/// an id stands for is compared elsewhere: a subquery by its plan and the names it uses, which
/// include those of the CTEs it reads ([`Expr::Subquery`]).
#[derive(Clone, Copy, Debug)]
pub struct BindId(pub usize);

impl PartialEq for BindId {
    fn eq(&self, _: &BindId) -> bool {
        true
    }
}

/// What makes an [`Expr::Row`] a whole-row reference (`t`, `t.*`).
#[derive(Clone, Debug, PartialEq)]
pub struct WholeRow {
    /// The FROM item's name.
    pub item: String,
    /// For a table an outer join may give no row: a system column, NULL when there is none
    /// (the reference is NULL then, not a row of NULLs).
    pub present: Option<Expr>,
}

impl WholeRow {
    /// Applies `f` to the presence column.
    pub fn try_map(mut self: Box<Self>, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>) -> SqlResult<Box<WholeRow>> {
        self.present = self.present.map(f).transpose()?;
        Ok(self)
    }
}

/// One dimension of a subscript: `[i]` (`lower` only) or `[lo:hi]` (either bound optional).
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptPart {
    pub lower: Option<Expr>,
    pub upper: Option<Expr>,
    pub range: bool,
}

impl SubscriptPart {
    fn bounds(&self) -> impl Iterator<Item = &Expr> {
        self.lower.iter().chain(&self.upper)
    }

    pub fn try_map(self, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>) -> SqlResult<SubscriptPart> {
        Ok(SubscriptPart { lower: self.lower.map(&mut *f).transpose()?, upper: self.upper.map(&mut *f).transpose()?, range: self.range })
    }
}

/// One step into the value an [`Expr::Store`] changes.
#[derive(Clone, Debug, PartialEq)]
pub enum StoreStep {
    /// Field `idx` of a composite of type `type_oid` with `width` fields; a NULL composite
    /// becomes a row of NULLs first, as in Postgres.
    Field {
        idx: usize,
        type_oid: u32,
        width: usize,
    },
    Subscripts(Vec<SubscriptPart>),
}

impl StoreStep {
    fn bounds(&self) -> impl Iterator<Item = &Expr> {
        let parts: &[SubscriptPart] = if let StoreStep::Subscripts(parts) = self { parts } else { &[] };
        parts.iter().flat_map(SubscriptPart::bounds)
    }

    /// Applies `f` to the subscripts.
    pub fn try_map(self, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>) -> SqlResult<StoreStep> {
        Ok(match self {
            StoreStep::Subscripts(parts) => StoreStep::Subscripts(parts.into_iter().map(|p| p.try_map(f)).collect::<SqlResult<_>>()?),
            field @ StoreStep::Field { .. } => field,
        })
    }
}

/// [`Expr::Grouping`]'s `col` when the grouping-set index is the value of its one argument
/// (an outer reference to the grouped row, from a subquery) rather than a column of the row.
pub const GROUPING_SET_ARG: usize = usize::MAX - 1;

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// `GROUPING(args)`: bound with its arguments, then (after aggregation) the value for
    /// each grouping set, read through the aggregate's set-index column `col`. `levels_up` as
    /// for [`AggCall`], until then. `at`: where each argument is, for the errors about it.
    Grouping {
        args: Vec<Expr>,
        levels_up: usize,
        at: Vec<Option<pgmem_types::ErrorRef>>,
        col: usize,
        values: Vec<i32>,
    },
    Const(Value),
    /// A column of the current input row.
    Col(usize),
    /// A column of an enclosing query's current row; `depth` 1 is the immediate parent.
    Outer {
        depth: usize,
        idx: usize,
    },
    /// A bound parameter (0-based).
    Param(usize),
    Call {
        func: Func,
        args: Vec<Expr>,
    },
    Cast {
        expr: Box<Expr>,
        to: Type,
        typmod: i32,
        /// An explicit cast (truncates to the typmod); otherwise an assignment coercion,
        /// which rejects a too-long string.
        explicit: bool,
        /// No value of the type converted from can fail to convert (`cast::cast_operand`).
        total: bool,
        /// The conversion from that type is immutable (`catalog_views::cast_immutable`): an array without elements
        /// does not tell its type.
        immutable: bool,
    },
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    IsDistinct {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_result: Option<Box<Expr>>,
    },
    Coalesce(Vec<Expr>),
    /// GREATEST / LEAST: NULLs are ignored.
    MinMax {
        args: Vec<Expr>,
        greatest: bool,
    },
    NullIf(Box<Expr>, Box<Expr>),
    /// `probe IN (list)` with SQL three-valued semantics (comparison already resolved).
    InList {
        probe: Box<Expr>,
        list: Vec<Expr>,
        cmp: Func,
        negated: bool,
    },
    /// `left op ANY|ALL (array)`.
    AnyAll {
        left: Box<Expr>,
        array: Box<Expr>,
        cmp: Func,
        all: bool,
    },
    /// `names` is a hash of the names the query uses that its plan does not show (aliases,
    /// output columns): Postgres tells subqueries apart by them.
    Subquery {
        id: BindId,
        names: u64,
        plan: Box<Rel>,
        kind: SubqueryKind,
        correlated: bool,
    },
    /// `ARRAY[items]`. `stacked`: the items are arrays, by their type, and become inner dimensions
    /// (`ArrayExpr.multidims`).
    Array {
        items: Vec<Expr>,
        stacked: bool,
    },
    /// A set-returning function in the select list (`SELECT unnest(a)`); the binder moves it
    /// into a [`Rel::ProjectSet`] and leaves a column reference in its place. `cols` is its
    /// number of output columns (more than one makes a record value).
    SrfCall {
        srf: Srf,
        args: Vec<Expr>,
        cols: usize,
    },
    /// `arr[i][j]` (1-based) / `arr[lo:hi][...]`: one part per dimension. With `slice`, every
    /// part is a range (a bare index `i` meaning `1:i`).
    Subscript {
        expr: Box<Expr>,
        subs: Vec<SubscriptPart>,
        slice: bool,
    },
    /// A composite value built from its fields (`ROW(...)`, a whole-row reference); the type
    /// OID is a named composite type or `record`. `types` are the fields' bound types (string
    /// literals stay `unknown` until the row is coerced to a named type).
    Row {
        fields: Vec<Expr>,
        types: Vec<Type>,
        type_oid: u32,
        whole: Option<Box<WholeRow>>,
    },
    /// `(composite).field`, by field position.
    Field {
        expr: Box<Expr>,
        idx: usize,
    },
    /// The composite or array `expr` with what `steps` lead to replaced by `value`
    /// (`UPDATE ... SET col.f = v`, `SET col[i].f = v`).
    Store {
        expr: Box<Expr>,
        steps: Vec<StoreStep>,
        value: Box<Expr>,
    },
    /// Coercion to a domain (`CoerceToDomain`): the value passes through after the domain's
    /// NOT NULL and CHECK constraints accept it.
    CoerceToDomain(Box<DomainCoercion>),
    /// The conversion of an array by a user's cast between the element types (`ArrayCoerceExpr`).
    ArrayCoerce(Box<ArrayCoercion>),
    /// The element that [`ArrayCoercion::element`] converts (`CaseTestExpr`).
    Element,
    /// A `JSON_VALUE` or `JSON_QUERY` call with its `DEFAULT` expressions, ON EMPTY's and ON ERROR's (NULL
    /// for a clause without one). They are no arguments: only the one the call needs is evaluated.
    JsonDefaults {
        call: Box<Expr>,
        defaults: Vec<Expr>,
    },
    /// Placeholder for an aggregate call while binding a grouped select list; replaced by a
    /// column reference into the aggregate's output before execution.
    AggCall(Box<AggCall>),
    /// Placeholder for a window function call; replaced like `AggCall`.
    WindowCall(Box<WinCall>),
}

/// A domain's constraints, bound for [`Expr::CoerceToDomain`]. The CHECK expressions see the
/// value as column 0 of a one-column row (`VALUE`).
#[derive(Clone, Debug, PartialEq)]
pub struct DomainCoercion {
    pub expr: Expr,
    pub domain: String,
    pub not_null: bool,
    pub checks: Vec<(String, Expr)>,
    /// The clause (`ON EMPTY`) in whose DEFAULT the coercion is: a violation is that clause's error.
    pub json_default: Option<&'static str>,
}

/// What [`Expr::ArrayCoerce`] does: `element` converts each element of `expr`, NULLs too.
#[derive(Clone, Debug, PartialEq)]
pub struct ArrayCoercion {
    pub expr: Expr,
    /// Reads nothing of the row, only [`Expr::Element`].
    pub element: Expr,
}

impl Expr {
    pub fn null() -> Expr {
        Expr::Const(Value::Null)
    }

    pub fn call(func: Func, args: Vec<Expr>) -> Expr {
        Expr::Call { func, args }
    }

    /// True when the expression references the current row or an enclosing row.
    pub fn is_constant(&self) -> bool {
        let mut constant = true;
        self.walk(&mut |e| {
            if matches!(e, Expr::Col(_) | Expr::Outer { .. } | Expr::Subquery { .. } | Expr::AggCall(_) | Expr::WindowCall(_)) {
                constant = false;
            }
        });
        constant
    }

    /// Pre-order traversal of this expression (not descending into subquery plans).
    pub fn walk(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        match self {
            Expr::Const(_) | Expr::Col(_) | Expr::Outer { .. } | Expr::Param(_) | Expr::Element => {}
            Expr::Grouping { args, .. } => args.iter().for_each(|a| a.walk(f)),
            Expr::Call { args, .. }
            | Expr::And(args)
            | Expr::Or(args)
            | Expr::Coalesce(args)
            | Expr::Array { items: args, .. }
            | Expr::MinMax { args, .. } => {
                args.iter().for_each(|a| a.walk(f));
            }
            Expr::Cast { expr, .. } | Expr::Not(expr) | Expr::IsNull { expr, .. } | Expr::Field { expr, .. } => expr.walk(f),
            Expr::Row { fields, whole, .. } => {
                fields.iter().chain(whole.iter().filter_map(|w| w.present.as_ref())).for_each(|a| a.walk(f));
            }
            Expr::Store { expr, steps, value } => {
                expr.walk(f);
                steps.iter().flat_map(StoreStep::bounds).for_each(|b| b.walk(f));
                value.walk(f);
            }
            // The CHECK expressions run against their own one-column row.
            Expr::CoerceToDomain(d) => d.expr.walk(f),
            Expr::ArrayCoerce(a) => {
                a.expr.walk(f);
                a.element.walk(f);
            }
            Expr::JsonDefaults { call, defaults } => {
                call.walk(f);
                defaults.iter().for_each(|d| d.walk(f));
            }
            Expr::IsDistinct { left, right, .. } | Expr::NullIf(left, right) => {
                left.walk(f);
                right.walk(f);
            }
            Expr::Case { operand, whens, else_result } => {
                if let Some(o) = operand {
                    o.walk(f);
                }
                for (w, t) in whens {
                    w.walk(f);
                    t.walk(f);
                }
                if let Some(e) = else_result {
                    e.walk(f);
                }
            }
            Expr::InList { probe, list, .. } => {
                probe.walk(f);
                list.iter().for_each(|a| a.walk(f));
            }
            Expr::AnyAll { left, array, .. } => {
                left.walk(f);
                array.walk(f);
            }
            Expr::Subquery { kind, .. } => {
                if let SubqueryKind::Quantified { probe, .. } = kind {
                    probe.walk(f);
                }
            }
            Expr::Subscript { expr, subs, .. } => {
                expr.walk(f);
                for s in subs {
                    if let Some(l) = &s.lower {
                        l.walk(f);
                    }
                    if let Some(u) = &s.upper {
                        u.walk(f);
                    }
                }
            }
            Expr::SrfCall { args, .. } => args.iter().for_each(|x| x.walk(f)),
            Expr::AggCall(a) => {
                a.args.iter().for_each(|x| x.walk(f));
                if let Some(fl) = &a.filter {
                    fl.walk(f);
                }
            }
            Expr::WindowCall(w) => w.args.iter().for_each(|x| x.walk(f)),
        }
    }

    /// Direct subexpressions of this node (not descending into subquery plans).
    pub fn children(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        match self {
            Expr::Const(_) | Expr::Col(_) | Expr::Outer { .. } | Expr::Param(_) | Expr::Element => {}
            Expr::Grouping { args, .. } => out.extend(args),
            Expr::Call { args, .. }
            | Expr::And(args)
            | Expr::Or(args)
            | Expr::Coalesce(args)
            | Expr::Array { items: args, .. }
            | Expr::MinMax { args, .. } => out.extend(args),
            Expr::Cast { expr, .. } | Expr::Not(expr) | Expr::IsNull { expr, .. } | Expr::Field { expr, .. } => out.push(expr),
            Expr::Row { fields, whole, .. } => out.extend(fields.iter().chain(whole.iter().filter_map(|w| w.present.as_ref()))),
            Expr::Store { expr, steps, value } => {
                out.push(expr);
                out.extend(steps.iter().flat_map(StoreStep::bounds));
                out.push(value);
            }
            Expr::CoerceToDomain(d) => out.push(&d.expr),
            Expr::ArrayCoerce(a) => out.extend([&a.expr, &a.element]),
            Expr::JsonDefaults { call, defaults } => {
                out.push(call);
                out.extend(defaults);
            }
            Expr::IsDistinct { left, right, .. } | Expr::NullIf(left, right) => {
                out.push(left);
                out.push(right);
            }
            Expr::Case { operand, whens, else_result } => {
                if let Some(o) = operand {
                    out.push(o);
                }
                for (w, t) in whens {
                    out.push(w);
                    out.push(t);
                }
                if let Some(e) = else_result {
                    out.push(e);
                }
            }
            Expr::InList { probe, list, .. } => {
                out.push(probe);
                out.extend(list);
            }
            Expr::AnyAll { left, array, .. } => {
                out.push(left);
                out.push(array);
            }
            Expr::Subquery { kind, .. } => {
                if let SubqueryKind::Quantified { probe, .. } = kind {
                    out.push(probe);
                }
            }
            Expr::Subscript { expr, subs, .. } => {
                out.push(expr);
                for s in subs {
                    if let Some(l) = &s.lower {
                        out.push(l);
                    }
                    if let Some(u) = &s.upper {
                        out.push(u);
                    }
                }
            }
            Expr::SrfCall { args, .. } => out.extend(args),
            Expr::AggCall(a) => {
                out.extend(&a.args);
                if let Some(fl) = &a.filter {
                    out.push(fl);
                }
            }
            Expr::WindowCall(w) => out.extend(&w.args),
        }
        out
    }

    /// Rewrites the expression bottom-up (children first, then `f` on the node).
    pub fn transform(self, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>) -> SqlResult<Expr> {
        let boxed = |e: Box<Expr>, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>| -> SqlResult<Box<Expr>> { Ok(Box::new(e.transform(f)?)) };
        let vec = |v: Vec<Expr>, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>| -> SqlResult<Vec<Expr>> {
            v.into_iter().map(|e| e.transform(f)).collect()
        };
        let node = match self {
            e @ (Expr::Const(_)
            | Expr::Col(_)
            | Expr::Outer { .. }
            | Expr::Param(_)
            | Expr::Element
            | Expr::AggCall(_)
            | Expr::WindowCall(_)) => e,
            Expr::Call { func, args } => Expr::Call { func, args: vec(args, f)? },
            Expr::Cast { expr, to, typmod, explicit, total, immutable } => {
                Expr::Cast { expr: boxed(expr, f)?, to, typmod, explicit, total, immutable }
            }
            Expr::And(v) => Expr::And(vec(v, f)?),
            Expr::Or(v) => Expr::Or(vec(v, f)?),
            Expr::Not(e) => Expr::Not(boxed(e, f)?),
            Expr::IsNull { expr, negated } => Expr::IsNull { expr: boxed(expr, f)?, negated },
            Expr::IsDistinct { left, right, negated } => Expr::IsDistinct { left: boxed(left, f)?, right: boxed(right, f)?, negated },
            Expr::Case { operand, whens, else_result } => Expr::Case {
                operand: operand.map(|o| boxed(o, f)).transpose()?,
                whens: whens.into_iter().map(|(w, t)| Ok((w.transform(f)?, t.transform(f)?))).collect::<SqlResult<Vec<_>>>()?,
                else_result: else_result.map(|e| boxed(e, f)).transpose()?,
            },
            Expr::Coalesce(v) => Expr::Coalesce(vec(v, f)?),
            Expr::Grouping { args, levels_up, at, col, values } => {
                let args = if levels_up == 0 { vec(args, f)? } else { args };
                Expr::Grouping { args, levels_up, at, col, values }
            }
            Expr::MinMax { args, greatest } => Expr::MinMax { args: vec(args, f)?, greatest },
            Expr::NullIf(a, b) => Expr::NullIf(boxed(a, f)?, boxed(b, f)?),
            Expr::InList { probe, list, cmp, negated } => Expr::InList { probe: boxed(probe, f)?, list: vec(list, f)?, cmp, negated },
            Expr::AnyAll { left, array, cmp, all } => Expr::AnyAll { left: boxed(left, f)?, array: boxed(array, f)?, cmp, all },
            Expr::Subquery { id, names, plan, kind, correlated } => {
                let kind = match kind {
                    SubqueryKind::Quantified { probe, cmp, all } => SubqueryKind::Quantified { probe: boxed(probe, f)?, cmp, all },
                    k => k,
                };
                Expr::Subquery { id, names, plan, kind, correlated }
            }
            Expr::Array { items, stacked } => Expr::Array { items: vec(items, f)?, stacked },
            Expr::SrfCall { srf, args, cols } => Expr::SrfCall { srf, args: vec(args, f)?, cols },
            Expr::Subscript { expr, subs, slice } => Expr::Subscript {
                expr: boxed(expr, f)?,
                subs: subs
                    .into_iter()
                    .map(|s| {
                        Ok(SubscriptPart {
                            lower: s.lower.map(|l| l.transform(f)).transpose()?,
                            upper: s.upper.map(|u| u.transform(f)).transpose()?,
                            range: s.range,
                        })
                    })
                    .collect::<SqlResult<Vec<_>>>()?,
                slice,
            },
            Expr::Row { fields, types, type_oid, whole } => {
                let whole = whole.map(|w| w.try_map(&mut |e| e.transform(f))).transpose()?;
                Expr::Row { fields: vec(fields, f)?, types, type_oid, whole }
            }
            Expr::Field { expr, idx } => Expr::Field { expr: boxed(expr, f)?, idx },
            Expr::Store { expr, steps, value } => Expr::Store {
                expr: boxed(expr, f)?,
                steps: steps.into_iter().map(|s| s.try_map(&mut |e| e.transform(f))).collect::<SqlResult<_>>()?,
                value: boxed(value, f)?,
            },
            Expr::CoerceToDomain(mut d) => {
                d.expr = d.expr.transform(f)?;
                Expr::CoerceToDomain(d)
            }
            Expr::ArrayCoerce(mut a) => {
                a.expr = a.expr.transform(f)?;
                a.element = a.element.transform(f)?;
                Expr::ArrayCoerce(a)
            }
            Expr::JsonDefaults { call, defaults } => Expr::JsonDefaults { call: boxed(call, f)?, defaults: vec(defaults, f)? },
        };
        f(node)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggKind {
    /// A user-defined aggregate ([`AggCall::user`]).
    User,
    /// `range_agg` / `range_intersect_agg`.
    RangeAgg,
    RangeIntersectAgg,
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    BoolAnd,
    BoolOr,
    StringAgg,
    ArrayAgg,
    JsonbAgg,
    JsonbObjectAgg,
    /// `json_agg` / `json_object_agg`: json text output.
    JsonAgg,
    JsonObjectAgg,
    /// The `_strict` variants skip NULL values.
    JsonbAggStrict,
    JsonAggStrict,
    JsonbObjectAggStrict,
    JsonObjectAggStrict,
    StddevSamp,
    StddevPop,
    VarSamp,
    VarPop,
    BitAnd,
    BitOr,
    BitXor,
    /// Two-argument float8 statistics (`float8_regr_accum`), arguments (Y, X).
    Corr,
    CovarPop,
    CovarSamp,
    RegrCount,
    RegrSxx,
    RegrSyy,
    RegrSxy,
    RegrAvgX,
    RegrAvgY,
    RegrR2,
    RegrSlope,
    RegrIntercept,
    /// Ordered-set aggregates: args are (sorted value, direct argument).
    PercentileCont,
    PercentileDisc,
    Mode,
    /// Hypothetical-set aggregates: args are the sorted columns, then the hypothetical row.
    HypRank,
    HypDenseRank,
    HypPercentRank,
    HypCumeDist,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    pub kind: AggKind,
    pub args: Vec<Expr>,
    pub distinct: bool,
    /// The arguments whose trailing spaces DISTINCT ignores ([`padded_columns`]).
    pub padded: Vec<usize>,
    pub filter: Option<Expr>,
    pub order_by: Vec<SortKey>,
    /// Input (argument) type and result type.
    pub arg_ty: Type,
    pub ty: Type,
    /// Query levels out from where the call appears that it belongs to: an aggregate whose
    /// arguments reference only an enclosing query is that query's aggregate (Postgres'
    /// `agglevelsup`), its arguments rebased to that level. Zero for the query's own.
    pub levels_up: usize,
    /// What [`AggKind::User`] runs.
    pub user: Option<std::sync::Arc<crate::aggregates::call::UserAggregate>>,
}

impl AggCall {
    /// Its arguments, FILTER and ORDER BY.
    pub(crate) fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.args.iter().chain(&self.filter).chain(self.order_by.iter().map(|k| &k.expr))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
    Agg(AggKind),
}

#[derive(Clone, Debug, PartialEq)]
pub struct WinCall {
    pub kind: WinKind,
    pub args: Vec<Expr>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<SortKey>,
    pub frame: Frame,
    pub ty: Type,
    /// For aggregate window functions.
    pub agg: Option<AggCall>,
}

impl WinCall {
    /// Its arguments and those of its aggregate, then the parts of its window.
    pub(crate) fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.own_exprs().chain(self.frame.exprs())
    }

    /// [`Self::exprs`] without its frame.
    pub(crate) fn own_exprs(&self) -> impl Iterator<Item = &Expr> {
        let window = self.partition_by.iter().chain(self.order_by.iter().map(|k| &k.expr));
        self.args.iter().chain(self.agg.iter().flat_map(AggCall::exprs)).chain(window)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Expr),
    CurrentRow,
    Following(Expr),
    UnboundedFollowing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub units: FrameUnits,
    /// For RANGE, an offset bound holds the bound value itself (`key - offset` / `key +
    /// offset`, bound over the input row), as Postgres' `in_range` support computes it.
    pub start: FrameBound,
    pub end: FrameBound,
    pub exclude: pgmem_ir::FrameExclude,
    /// RANGE offsets (checked to be non-negative).
    pub range_offsets: Vec<Expr>,
    /// For RANGE offsets: the ORDER BY key in the type the bounds are compared in.
    pub range_key: Option<Expr>,
}

impl Frame {
    /// Its bounds, its offsets and its key.
    pub(crate) fn exprs(&self) -> impl Iterator<Item = &Expr> {
        let bounds = [&self.start, &self.end].into_iter().filter_map(|b| match b {
            FrameBound::Preceding(e) | FrameBound::Following(e) => Some(e),
            FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => None,
        });
        bounds.chain(&self.range_offsets).chain(&self.range_key)
    }

    /// The SQL default: RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW.
    pub fn default_frame() -> Frame {
        Frame {
            units: FrameUnits::Range,
            start: FrameBound::UnboundedPreceding,
            end: FrameBound::CurrentRow,
            exclude: pgmem_ir::FrameExclude::NoOthers,
            range_offsets: Vec::new(),
            range_key: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: bool,
}

/// The places of the types whose values are equal whatever their trailing spaces: a row's values do not
/// know their types, so a plan that finds equal rows holds these.
pub(crate) fn padded_columns<'t>(types: impl IntoIterator<Item = &'t Type>) -> Vec<usize> {
    types.into_iter().enumerate().filter(|(_, t)| t.is_padded()).map(|(i, _)| i).collect()
}

/// How FOR UPDATE / SHARE locks the rows of a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowLock {
    pub mode: pgmem_storage::locks::RowLockMode,
    pub wait: pgmem_storage::LockWait,
}

/// A table whose rows [`Rel::LockRows`] locks: the columns of its input with their `tableoid` and `ctid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockTarget {
    pub table: usize,
    pub row: usize,
    pub lock: RowLock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Rel {
    /// Literal rows (also the single empty row of a FROM-less SELECT).
    Values {
        rows: Vec<Vec<Expr>>,
    },
    /// A `pg_catalog` / `information_schema` relation, computed when the statement runs.
    Virtual {
        rows: VirtualRows,
    },
    /// A table's live columns: physical slot of each output column, and the value rows
    /// shorter than the slot read back as.
    /// A table's rows: the stored `slots` (`missing` when a row predates the column), then
    /// with `system` the system columns.
    Scan {
        table: Oid,
        slots: Vec<usize>,
        missing: Vec<Value>,
        system: bool,
        /// Include the rows of the table's inheritance children (no `ONLY`).
        inherit: bool,
    },
    /// `SELECT srf(...), ...`: the input row extended with one column per set-returning
    /// function, as many rows as the longest function result (shorter ones padded with
    /// NULLs), no rows when every function returns none.
    ProjectSet {
        input: Box<Rel>,
        /// The number of input columns.
        width: usize,
        srfs: Vec<(Srf, Vec<Expr>, usize)>,
    },
    FuncScan {
        srf: Srf,
        args: Vec<Expr>,
        /// The `DEFAULT` expressions of a `JSON_TABLE`'s columns. They are no arguments: one is evaluated for
        /// each value that needs it ([`crate::funcs::sqljson::json_table_with_defaults`]).
        json_defaults: Vec<Expr>,
        ordinality: bool,
    },
    Filter {
        input: Box<Rel>,
        pred: Expr,
    },
    /// The rows of `input`, a subquery whose constants the query that reads it does not see: a
    /// `security_barrier` view, or one [`crate::fold`] found not to be pulled up.
    Barrier {
        input: Box<Rel>,
    },
    Project {
        input: Box<Rel>,
        exprs: Vec<Expr>,
    },
    Join {
        kind: JoinKind,
        left: Box<Rel>,
        right: Box<Rel>,
        on: Option<Expr>,
        lateral: bool,
        left_width: usize,
        right_width: usize,
    },
    /// Output: group keys, then one column per aggregate. With no keys, exactly one row.
    /// Output: the group keys, one column per aggregate, then (with grouping sets) the index
    /// of the set the row belongs to.
    Aggregate {
        input: Box<Rel>,
        group: Vec<Expr>,
        /// The keys of `group` that are compared without trailing spaces ([`padded_columns`]).
        padded: Vec<usize>,
        aggs: Vec<AggCall>,
        /// GROUPING SETS: the group keys each set groups by (the others are NULL).
        sets: Option<Vec<Vec<usize>>>,
    },
    /// Output: input columns, then one column per window call.
    Window {
        input: Box<Rel>,
        /// The number of input columns.
        width: usize,
        calls: Vec<WinCall>,
    },
    Sort {
        input: Box<Rel>,
        keys: Vec<SortKey>,
    },
    Limit {
        input: Box<Rel>,
        limit: Option<Expr>,
        offset: Option<Expr>,
        /// WITH TIES: also emit following rows equal to the last one on these keys.
        ties: Option<Vec<SortKey>>,
    },
    Distinct {
        input: Box<Rel>,
        on: Option<Vec<Expr>>,
        /// Without `on`: the columns compared without trailing spaces ([`padded_columns`]).
        padded: Vec<usize>,
    },
    SetOp {
        op: SetOpKind,
        all: bool,
        left: Box<Rel>,
        right: Box<Rel>,
        /// The columns compared without trailing spaces ([`padded_columns`]).
        padded: Vec<usize>,
    },
    /// Rows of a CTE materialized earlier in the statement (or the working table of a
    /// recursive CTE while it iterates).
    CteScan {
        id: BindId,
    },
    /// SELECT ... FOR UPDATE / SHARE: locks the rows of each target, then applies OFFSET / LIMIT to the rows it locked; outputs the first
    /// `visible` columns.
    LockRows {
        input: Box<Rel>,
        targets: Vec<LockTarget>,
        limit: Option<Expr>,
        offset: Option<Expr>,
        visible: usize,
    },
    With {
        ctes: Vec<CtePlan>,
        body: Box<Rel>,
    },
}

impl Rel {
    /// The relations directly below this one and the expressions of this one itself.
    pub(crate) fn parts(&self) -> (Vec<&Rel>, Vec<&Expr>) {
        fn keys(keys: &[SortKey]) -> impl Iterator<Item = &Expr> {
            keys.iter().map(|k| &k.expr)
        }
        match self {
            Rel::Virtual { .. } | Rel::Scan { .. } | Rel::CteScan { .. } => (Vec::new(), Vec::new()),
            Rel::Values { rows } => (Vec::new(), rows.iter().flatten().collect()),
            Rel::ProjectSet { input, srfs, .. } => (vec![input], srfs.iter().flat_map(|(_, args, _)| args).collect()),
            Rel::FuncScan { args, json_defaults, .. } => (Vec::new(), args.iter().chain(json_defaults).collect()),
            Rel::Filter { input, pred } => (vec![input], vec![pred]),
            Rel::Barrier { input } => (vec![input], Vec::new()),
            Rel::Project { input, exprs } => (vec![input], exprs.iter().collect()),
            Rel::Join { left, right, on, .. } => (vec![left, right], on.iter().collect()),
            Rel::Aggregate { input, group, aggs, .. } => (vec![input], group.iter().chain(aggs.iter().flat_map(AggCall::exprs)).collect()),
            Rel::Window { input, calls, .. } => (vec![input], calls.iter().flat_map(WinCall::exprs).collect()),
            Rel::Sort { input, keys: k } => (vec![input], keys(k).collect()),
            Rel::Limit { input, limit, offset, ties } => {
                (vec![input], limit.iter().chain(offset).chain(ties.iter().flat_map(|k| keys(k))).collect())
            }
            Rel::Distinct { input, on, .. } => (vec![input], on.iter().flatten().collect()),
            Rel::SetOp { left, right, .. } => (vec![left, right], Vec::new()),
            Rel::LockRows { input, limit, offset, .. } => (vec![input], limit.iter().chain(offset).collect()),
            Rel::With { ctes, body } => {
                let steps = ctes.iter().flat_map(|c| std::iter::once(&c.plan).chain(c.recursive.iter().map(|(step, _)| step)));
                (steps.chain([&**body]).collect(), Vec::new())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CtePlan {
    pub id: BindId,
    pub plan: Rel,
    /// `AS MATERIALIZED` (computed as written, however it is used) or `AS NOT MATERIALIZED`.
    pub materialized: Option<bool>,
    /// For `WITH RECURSIVE`: the recursive term (reading `CteScan { id }` as the working
    /// table) and whether it is UNION ALL.
    pub recursive: Option<(Rel, bool)>,
    /// The columns whose trailing spaces a recursive UNION ignores ([`padded_columns`]).
    pub padded: Vec<usize>,
}
