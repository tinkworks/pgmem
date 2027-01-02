//! The analyzed expression tree: a small mirror of the Postgres nodes `ruleutils.c` prints
//! (`Const`, `Var`, `OpExpr`, `FuncExpr`, `RelabelType` / coercions, `BoolExpr`, `NullTest`,
//! `ScalarArrayOpExpr`, `CaseExpr`, `SubLink`, ...), and the analysis that builds it from the
//! IR the way Postgres' parse analysis (`parse_expr.c`, `parse_coerce.c`) would, inserting
//! the implicit coercions that later show up in the deparsed text.

use super::pg;
use super::query::Query;
use crate::bind::{resolve_cast_type, resolve_type_name};
use pgmem_catalog::Catalog;
use pgmem_ir as ir;
use pgmem_types::{Numeric, Type, text};

/// How a function call is printed (`COERCE_SQL_SYNTAX` functions use their SQL spelling).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Syntax {
    Call,
    Extract,
    Position,
    Substring,
    Trim(&'static str),
    Overlay,
    CollationFor,
    AtTimeZone,
    Grouping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubLinkKind {
    Exists,
    Any,
    All,
    Expr,
    Array,
}

#[derive(Clone, Debug)]
pub(super) struct Sort {
    pub expr: Node,
    pub desc: bool,
    /// `USING operator`, when it is neither the `<` nor the `>` of the type.
    pub using: Option<String>,
    pub nulls_first: Option<bool>,
}

#[derive(Clone, Debug)]
pub(super) struct WinSpec {
    pub base: Option<String>,
    pub partition_by: Vec<Node>,
    pub order_by: Vec<Sort>,
    pub frame: Option<Frame>,
}

#[derive(Clone, Debug)]
pub(super) struct Frame {
    pub units: ir::FrameUnits,
    pub start: Bound,
    pub end: Bound,
    pub exclude: ir::FrameExclude,
}

#[derive(Clone, Debug)]
pub(super) enum Bound {
    UnboundedPreceding,
    Preceding(Node),
    CurrentRow,
    Following(Node),
    UnboundedFollowing,
}

#[derive(Clone, Debug)]
pub(super) struct AggCall {
    pub name: String,
    /// The user-defined aggregate it is, if not one of PostgreSQL.
    pub user: Option<std::sync::Arc<pgmem_catalog::FunctionDef>>,
    /// The last argument is a VARIADIC array.
    pub variadic: bool,
    pub args: Vec<Node>,
    pub star: bool,
    pub distinct: bool,
    pub order_by: Vec<Sort>,
    pub within_group: Vec<Sort>,
    pub filter: Option<Node>,
    /// `OVER` for window calls (`Err(name)` = a named window).
    pub over: Option<Result<WinSpec, String>>,
    pub ty: Type,
}

#[derive(Clone, Debug)]
pub(super) enum Node {
    Const {
        ty: Type,
        typmod: i32,
        /// Text output of the value; `None` is NULL.
        value: Option<String>,
    },
    Var {
        refname: String,
        name: String,
        ty: Type,
        typmod: i32,
    },
    Param {
        n: usize,
        ty: Type,
    },
    /// A binary (`left` set) or prefix operator.
    Op {
        op: String,
        left: Option<Box<Node>>,
        right: Box<Node>,
        ty: Type,
    },
    Func {
        name: String,
        /// Set when the function is not visible on the search path (an extension's function).
        schema: Option<String>,
        /// The user function called; `None` for a built-in one.
        user: Option<std::sync::Arc<pgmem_catalog::FunctionDef>>,
        args: Vec<Node>,
        ty: Type,
        syntax: Syntax,
        variadic: bool,
    },
    /// Any type coercion (`RelabelType`, cast `FuncExpr`, `CoerceViaIO`, `ArrayCoerceExpr`):
    /// they all print as `(arg)::type`, or as just `arg` when implicit at the top level.
    Coerce {
        arg: Box<Node>,
        ty: Type,
        typmod: i32,
        implicit: bool,
    },
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    NullTest {
        arg: Box<Node>,
        negated: bool,
        /// `IS [NOT] DISTINCT FROM NULL` of a composite value: it is tested itself, not its fields
        /// (a `NullTest` of a row type without `argisrow`).
        whole: bool,
    },
    BoolTest {
        arg: Box<Node>,
        test: &'static str,
    },
    Distinct {
        left: Box<Node>,
        right: Box<Node>,
    },
    ScalarArrayOp {
        op: String,
        any: bool,
        left: Box<Node>,
        right: Box<Node>,
    },
    Case {
        arg: Option<Box<Node>>,
        whens: Vec<(Node, Node)>,
        default: Box<Node>,
        ty: Type,
    },
    Coalesce {
        args: Vec<Node>,
        ty: Type,
    },
    MinMax {
        greatest: bool,
        args: Vec<Node>,
        ty: Type,
    },
    NullIf {
        left: Box<Node>,
        right: Box<Node>,
        ty: Type,
    },
    Array {
        elems: Vec<Node>,
        ty: Type,
    },
    Row(Vec<Node>),
    SubLink {
        kind: SubLinkKind,
        test: Option<Box<Node>>,
        op: String,
        query: Box<Query>,
        ty: Type,
    },
    /// `CURRENT_TIMESTAMP`, `CURRENT_USER`, ... (with an optional precision).
    SqlValue {
        keyword: &'static str,
        precision: Option<i64>,
        ty: Type,
    },
    Agg(Box<AggCall>),
    Subscript {
        arg: Box<Node>,
        lower: Option<Box<Node>>,
        upper: Option<Box<Node>>,
        slice: bool,
        /// `arg` is the subscript before this one, of the same array.
        chained: bool,
        ty: Type,
    },
    /// `(composite).field` (`FieldSelect`).
    Field {
        arg: Box<Node>,
        field: String,
        ty: Type,
        typmod: i32,
    },
    Collate {
        arg: Box<Node>,
        collation: ir::ObjectName,
    },
    /// `name => arg`, an argument of a function (`NamedArgExpr`).
    Named {
        name: String,
        arg: Box<Node>,
    },
    /// Text printed verbatim (shapes the deparser cannot model).
    Raw {
        text: String,
        ty: Type,
    },
}

impl Node {
    pub fn ty(&self) -> Type {
        match self {
            Node::Const { ty, .. }
            | Node::Var { ty, .. }
            | Node::Param { ty, .. }
            | Node::Op { ty, .. }
            | Node::Func { ty, .. }
            | Node::Coerce { ty, .. }
            | Node::Case { ty, .. }
            | Node::Coalesce { ty, .. }
            | Node::MinMax { ty, .. }
            | Node::NullIf { ty, .. }
            | Node::Array { ty, .. }
            | Node::SubLink { ty, .. }
            | Node::SqlValue { ty, .. }
            | Node::Subscript { ty, .. }
            | Node::Field { ty, .. }
            | Node::Raw { ty, .. } => ty.clone(),
            Node::Agg(a) => a.ty.clone(),
            Node::Collate { arg, .. } | Node::Named { arg, .. } => arg.ty(),
            Node::And(_)
            | Node::Or(_)
            | Node::Not(_)
            | Node::NullTest { .. }
            | Node::BoolTest { .. }
            | Node::Distinct { .. }
            | Node::ScalarArrayOp { .. } => Type::Bool,
            Node::Row(_) => Type::Record,
        }
    }

    /// `exprTypmod`.
    pub fn typmod(&self) -> i32 {
        match self {
            Node::Const { typmod, .. } | Node::Var { typmod, .. } | Node::Coerce { typmod, .. } | Node::Field { typmod, .. } => *typmod,
            Node::Case { whens, default, ty, .. } => common_typmod(ty, whens.iter().map(|(_, then)| then).chain([&**default])),
            Node::Coalesce { args, ty } | Node::MinMax { args, ty, .. } => common_typmod(ty, args),
            // An array of arrays has elements of its own type.
            Node::Array { elems, ty: ty @ Type::Array(element) } => {
                common_typmod(if elems.iter().any(|e| e.ty() == *ty) { ty } else { element }, elems)
            }
            Node::NullIf { left: arg, .. } | Node::Subscript { arg, .. } | Node::Collate { arg, .. } => arg.typmod(),
            Node::SubLink { kind: SubLinkKind::Expr | SubLinkKind::Array, query, .. } => query.columns.first().map_or(-1, |c| c.typmod),
            // Their fourth argument is a NULL of the `RETURNING` type.
            Node::Func { name, user: None, args, .. } if matches!(name.as_str(), "__pgmem_json_value" | "__pgmem_json_query") => {
                args.get(3).map_or(-1, Node::typmod)
            }
            _ => -1,
        }
    }

    fn null(ty: Type) -> Node {
        Node::Const { ty, typmod: -1, value: None }
    }

    /// True for nodes that reference a column of the current query level (`contain_vars_of_level`).
    pub fn has_vars(&self) -> bool {
        match self {
            Node::Var { .. } | Node::Agg(_) => true,
            Node::Const { .. } | Node::Param { .. } | Node::SqlValue { .. } | Node::Raw { .. } | Node::SubLink { .. } => false,
            Node::Op { left, right, .. } => left.as_ref().is_some_and(|l| l.has_vars()) || right.has_vars(),
            Node::Coerce { arg, .. }
            | Node::Not(arg)
            | Node::NullTest { arg, .. }
            | Node::BoolTest { arg, .. }
            | Node::Field { arg, .. }
            | Node::Named { arg, .. }
            | Node::Collate { arg, .. } => arg.has_vars(),
            Node::Func { args, .. }
            | Node::And(args)
            | Node::Or(args)
            | Node::Coalesce { args, .. }
            | Node::MinMax { args, .. }
            | Node::Array { elems: args, .. }
            | Node::Row(args) => args.iter().any(Node::has_vars),
            Node::Distinct { left, right } | Node::NullIf { left, right, .. } | Node::ScalarArrayOp { left, right, .. } => {
                left.has_vars() || right.has_vars()
            }
            Node::Case { arg, whens, default, .. } => {
                arg.as_ref().is_some_and(|a| a.has_vars()) || whens.iter().any(|(w, t)| w.has_vars() || t.has_vars()) || default.has_vars()
            }
            Node::Subscript { arg, lower, upper, .. } => {
                arg.has_vars() || lower.as_ref().is_some_and(|l| l.has_vars()) || upper.as_ref().is_some_and(|u| u.has_vars())
            }
        }
    }
}

/// The type modifier all of `nodes` have, if they are of type `ty`; otherwise -1.
pub(super) fn common_typmod<'a>(ty: &Type, nodes: impl IntoIterator<Item = &'a Node>) -> i32 {
    let mut typmods = nodes.into_iter().map(|n| if n.ty() == *ty { n.typmod() } else { -1 });
    let first = typmods.next().unwrap_or(-1);
    if typmods.all(|t| t == first) { first } else { -1 }
}

/// Output text of an untyped literal once typed as `ty` (the value Postgres stores in the
/// coerced `Const`): `'2020-01-01'::timestamp` becomes `2020-01-01 00:00:00`.
fn normalize_literal(s: &str, ty: &Type) -> String {
    match ty {
        Type::Unknown | Type::Text | Type::Varchar | Type::Bpchar | Type::Name | Type::Json => s.to_owned(),
        Type::Reg(_) => s.to_owned(),
        _ => text::decode(s, ty).and_then(|v| text::encode(&v, ty)).unwrap_or_else(|_| s.to_owned()),
    }
}

/// `coerce_type` + `coerce_type_typmod`: converts `n` to `to`. Untyped literals become typed
/// constants; anything else gets a coercion node (implicit unless `explicit`).
pub(super) fn coerce(n: Node, to: &Type, typmod: i32, explicit: bool) -> Node {
    if *to == Type::Unknown {
        return n;
    }
    // The conversion goes under a COLLATE, which a type without collations drops.
    let n = match n {
        Node::Collate { arg, collation } if arg.ty() != *to => {
            let arg = coerce(*arg, to, typmod, explicit);
            return if crate::bind::ddl::collatable(to) { Node::Collate { arg: Box::new(arg), collation } } else { arg };
        }
        n => n,
    };
    let from = n.ty();
    // An untyped literal is read as the domain's base type, then checked (`CoerceToDomain`).
    if let Type::Domain(oid) = to
        && matches!(n, Node::Const { ty: Type::Unknown, .. } | Node::Param { ty: Type::Unknown, .. })
        && let Some((base, base_typmod)) = pgmem_types::usertype::domain_base(*oid)
    {
        let typmod = if base == Type::Interval { base_typmod } else { -1 };
        let arg = Box::new(coerce(n, &base, typmod, false));
        return Node::Coerce { arg, ty: to.clone(), typmod: -1, implicit: !explicit };
    }
    // `coerce_record_to_complex`: a row converts field by field, then its domain is checked.
    let n = match (n, to.base()) {
        (Node::Row(items), base @ Type::Composite(oid)) => {
            let fields = crate::usertypes::composite_fields(oid);
            let field = |(i, n): (usize, Node)| match (fields.get(i), n) {
                // The NULL of an attribute added later prints without its type.
                (Some(f), Node::Raw { text, ty: Type::Unknown }) => Node::Raw { text, ty: f.ty.clone() },
                (Some(f), n) => coerce(n, &f.ty, f.typmod, false),
                (None, n) => n,
            };
            let row = Node::Row(items.into_iter().enumerate().map(field).collect());
            let is_base = base == *to;
            let row = Node::Coerce { arg: Box::new(row), ty: base, typmod: -1, implicit: !(explicit && is_base) };
            if is_base {
                return row;
            }
            row
        }
        (n, _) => n,
    };
    let n = match n {
        Node::Const { ty: Type::Unknown, value, .. } => {
            // Interval input applies the typmod itself; other types get a length coercion.
            if *to == Type::Interval && typmod >= 0 {
                let read = |s: &str| text::encode(&crate::cast::cast_value(crate::cast::decode(s, to, typmod)?, to, typmod)?, to);
                let value = value.map(|s| read(&s).unwrap_or(s));
                return Node::Const { ty: to.clone(), typmod, value };
            }
            let value = value.map(|s| normalize_literal(&s, to));
            Node::Const { ty: to.clone(), typmod: -1, value }
        }
        Node::Param { n, ty: Type::Unknown } => Node::Param { n, ty: to.clone() },
        other => other,
    };
    let same = n.ty() == *to;
    if same && (typmod < 0 || typmod == n.typmod()) {
        return n;
    }
    if from == Type::Unknown && !matches!(n, Node::Const { .. } | Node::Param { .. }) {
        return n;
    }
    Node::Coerce { arg: Box::new(n), ty: to.clone(), typmod, implicit: !explicit }
}

/// `coerce` for a cast that is written: one to the type without a modifier takes the modifier away
/// (`applyRelabelType`).
fn explicit(n: Node, to: &Type, typmod: i32) -> Node {
    match coerce(n, to, typmod, true) {
        // Only an interval constant has a modifier.
        Node::Const { ty, value, .. } if typmod < 0 => Node::Const { ty, typmod, value },
        n if typmod < 0 && n.typmod() >= 0 => Node::Coerce { arg: Box::new(n), ty: to.clone(), typmod, implicit: false },
        n => n,
    }
}

/// Whether `n` is a `ROW(...)` under casts to one composite type or `record`: one to a domain, or from
/// one composite type to another, is not part of the row.
fn under_row_casts(mut n: &Node) -> bool {
    let mut to = None;
    while let Node::Coerce { arg, ty, .. } = n {
        match ty {
            Type::Composite(oid) if to.is_none_or(|t| t == *oid) => to = Some(*oid),
            Type::Record => {}
            _ => return false,
        }
        n = arg;
    }
    matches!(n, Node::Row(_))
}

fn implicit(n: Node, to: &Type) -> Node {
    coerce(n, to, -1, false)
}

/// One column visible in a FROM scope.
#[derive(Clone, Debug)]
pub(super) struct ScopeCol {
    /// What the query calls it.
    pub name: String,
    /// The name it prints with: a relation's column may be called something else now.
    pub shown: String,
    /// The name it has in its relation, subquery or function.
    pub real: String,
    /// What the attribute is called now that a column of a function shows.
    pub attribute: Option<String>,
    /// Its FROM item has a list of column aliases, by which `(item).name` goes.
    pub aliased: bool,
    pub ty: Type,
    pub typmod: i32,
    /// The right-hand copy of a `JOIN ... USING` column: not addressable unqualified.
    pub hidden: bool,
}

impl ScopeCol {
    pub fn new(name: &str, ty: Type, typmod: i32) -> ScopeCol {
        ScopeCol {
            name: name.to_owned(),
            shown: name.to_owned(),
            real: name.to_owned(),
            attribute: None,
            aliased: false,
            ty,
            typmod,
            hidden: false,
        }
    }

    pub fn var(&self, refname: &str) -> Node {
        Node::Var { refname: refname.to_owned(), name: self.shown.clone(), ty: self.ty.clone(), typmod: self.typmod }
    }
}

/// A column that a join merges.
#[derive(Clone, Debug)]
pub(super) struct UsingName {
    /// What the join's inputs call it.
    pub name: String,
    /// The name it prints with, in USING and in the inputs.
    pub shown: String,
}

/// A range-table entry of a query level.
#[derive(Clone, Debug)]
pub(super) struct Rte {
    /// The name qualified references use (alias or relation name, as written).
    pub qualifier: String,
    /// The name printed (made unique across enclosing levels, like `set_rtable_names`).
    pub refname: String,
    pub cols: Vec<ScopeCol>,
    /// The type of the whole-row value the item's name stands for (`record` when it has no
    /// type of its own). For a function with one column it is that column.
    pub row_type: Type,
    pub is_value: bool,
}

/// A CTE visible by name.
#[derive(Clone, Debug)]
pub(super) struct CteScope {
    pub name: String,
    pub cols: Vec<ScopeCol>,
}

#[derive(Default)]
pub(super) struct Level {
    pub rtes: Vec<Rte>,
    pub names: Vec<String>,
    pub ctes: Vec<CteScope>,
    /// The names of all its WITH queries, also of those not in scope yet: a relation of such a name prints
    /// with its schema.
    pub cte_names: Vec<String>,
    /// The columns that each join of the FROM clause merges, in the order the joins are met.
    pub join_names: Vec<Vec<UsingName>>,
    /// How many joins were met.
    pub joins: usize,
    /// The columns that the joins around the item being built merge.
    pub outer_using: Vec<UsingName>,
    /// How many of those are of joins around an aliased join that the item is in: they merge columns of that.
    pub beyond_alias: usize,
    /// An unnamed join merges a column into something that is neither input's (`has_dangerous_join_using`).
    pub dangerous_using: bool,
    /// With such a join, the names of all merged columns of the level, which no other column may have
    /// (`unique_using`).
    pub unique_using: Option<Vec<String>>,
    /// When the FROM clause is built again, its subqueries as they were analyzed the first time, except `LATERAL` ones.
    pub kept: std::collections::VecDeque<super::query::Query>,
    /// The names of the FROM items' columns that no join around them gave.
    pub own_names: Vec<String>,
    pub windows: Vec<ir::NamedWindow>,
}

pub(super) struct Analyzer<'a> {
    pub catalog: &'a Catalog,
    pub levels: Vec<Level>,
    /// The search path names print against (the session's), when the analysis itself runs
    /// under a stored one (a view's creation path): relations not visible print qualified.
    pub display_path: Option<Vec<String>>,
    /// Where the unqualified functions of an expression stored without its creation path are
    /// looked up first: the schema of the object it belongs to, then `public`.
    pub function_path: Option<Vec<String>>,
    /// The view's query, when it is one that is printed.
    pub root: Option<&'a ir::Query>,
    /// The function items of `root`, bound when the first one is met.
    pub function_items: std::cell::OnceCell<crate::bind::FunctionItems>,
    /// The types of the parameters, where they are known (a statement EXPLAIN shows).
    pub param_types: Vec<Type>,
    /// The SQL function whose body is printed: its parameters by name.
    pub arguments: Option<std::rc::Rc<crate::bind::BodyArguments>>,
    /// The number of levels at which a select list keeps its untyped constants: that of the query of
    /// an INSERT, which converts them.
    pub keep_unknown: Option<usize>,
}

impl Analyzer<'_> {
    pub fn expr(&mut self, e: &ir::Expr) -> Node {
        if super::out_of_stack() {
            return Node::null(Type::Unknown);
        }
        match e {
            ir::Expr::Literal(l) => literal(l),
            ir::Expr::Column(parts) => self.column(parts),
            ir::Expr::Param(n) => {
                let ty = n.checked_sub(1).and_then(|i| self.param_types.get(i)).cloned().unwrap_or(Type::Unknown);
                Node::Param { n: *n, ty }
            }
            ir::Expr::TypedString { ty, value } => typed_string(self.catalog, ty, value),
            ir::Expr::Unary { op, expr } => self.unary(op, expr),
            ir::Expr::Binary { op, left, right } => {
                let convert = |(l, r): (Node, Node)| {
                    let (lt, rt) = named_operands(op, &l.ty(), &r.ty());
                    (implicit(l, &lt), implicit(r, &rt))
                };
                let (l, r) = match (self.expr(left), self.expr(right)) {
                    // Rows are compared field by field.
                    (Node::Row(l), Node::Row(r)) if l.len() == r.len() => {
                        let (l, r) = l.into_iter().zip(r).map(convert).unzip();
                        (Node::Row(l), Node::Row(r))
                    }
                    operands => convert(operands),
                };
                make_op(op, l, r)
            }
            ir::Expr::And(..) | ir::Expr::Or(..) => self.bool_expr(e),
            ir::Expr::Not(inner) => Node::Not(Box::new(self.boolean(inner))),
            ir::Expr::IsNull { expr, negated } => Node::NullTest { arg: Box::new(self.expr(expr)), negated: *negated, whole: false },
            ir::Expr::IsBool { expr, value, negated } => {
                let test = match (value, negated) {
                    (Some(true), false) => "IS TRUE",
                    (Some(true), true) => "IS NOT TRUE",
                    (Some(false), false) => "IS FALSE",
                    (Some(false), true) => "IS NOT FALSE",
                    (None, false) => "IS UNKNOWN",
                    (None, true) => "IS NOT UNKNOWN",
                };
                Node::BoolTest { arg: Box::new(self.boolean(expr)), test }
            }
            ir::Expr::IsDistinctFrom { left, right, negated } => {
                let bare = |written: &ir::Expr| matches!(written, ir::Expr::Literal(ir::Literal::Null));
                // `make_nulltest_from_distinct`: the other operand of a bare `NULL` keeps its type.
                if bare(left) || bare(right) {
                    let arg = self.expr(if bare(right) { left } else { right });
                    let whole = arg.ty().base().is_composite();
                    return Node::NullTest { arg: Box::new(arg), negated: !negated, whole };
                }
                let d = make_distinct(self.expr(left), self.expr(right));
                if *negated { Node::Not(Box::new(d)) } else { d }
            }
            ir::Expr::Between { expr, low, high, negated, symmetric } => self.between(expr, low, high, *negated, *symmetric),
            ir::Expr::InList { expr, list, negated } => self.in_list(expr, list, *negated),
            _ => self.expr2(e),
        }
    }

    fn expr2(&mut self, e: &ir::Expr) -> Node {
        match e {
            ir::Expr::InSubquery { expr, query, negated } => {
                let s = self.sublink_test(expr, &"=".into(), query, SubLinkKind::Any);
                if *negated { Node::Not(Box::new(s)) } else { s }
            }
            ir::Expr::Exists { query, negated } => {
                let q = self.subquery(query);
                let s = Node::SubLink { kind: SubLinkKind::Exists, test: None, op: String::new(), query: Box::new(q), ty: Type::Bool };
                if *negated { Node::Not(Box::new(s)) } else { s }
            }
            ir::Expr::Subquery(query) => {
                let q = self.subquery(query);
                let ty = q.columns.first().map_or(Type::Unknown, |c| c.ty.clone());
                Node::SubLink { kind: SubLinkKind::Expr, test: None, op: String::new(), query: Box::new(q), ty }
            }
            ir::Expr::ArraySubquery(query) => {
                let q = self.subquery(query);
                // Arrays become the inner dimensions of an array of their own type.
                let ty = match q.columns.first().map_or(Type::Text, |c| c.ty.clone()) {
                    ty @ Type::Array(_) => ty,
                    ty => Type::array_of(ty),
                };
                Node::SubLink { kind: SubLinkKind::Array, test: None, op: String::new(), query: Box::new(q), ty }
            }
            ir::Expr::AnyAll { left, op, right, all } => self.any_all(left, op, right, *all),
            ir::Expr::Like { expr, pattern, escape, negated, case_insensitive } => {
                let op = match (negated, case_insensitive) {
                    (false, false) => "~~",
                    (true, false) => "!~~",
                    (false, true) => "~~*",
                    (true, true) => "!~~*",
                };
                let l = self.expr(expr);
                let p = self.expr(pattern);
                let p = match escape {
                    Some(esc) => {
                        let esc = self.expr(esc);
                        Node::Func {
                            name: "like_escape".into(),
                            schema: None,
                            user: None,
                            args: vec![implicit(p, &Type::Text), implicit(esc, &Type::Text)],
                            ty: Type::Text,
                            syntax: Syntax::Call,
                            variadic: false,
                        }
                    }
                    None => p,
                };
                make_op(op, l, p)
            }
            ir::Expr::SimilarTo { expr, pattern, escape, negated } => {
                let l = self.expr(expr);
                let mut args = vec![implicit(self.expr(pattern), &Type::Text)];
                if let Some(esc) = escape {
                    args.push(implicit(self.expr(esc), &Type::Text));
                }
                let p = Node::Func {
                    name: "similar_to_escape".into(),
                    schema: None,
                    user: None,
                    args,
                    ty: Type::Text,
                    syntax: Syntax::Call,
                    variadic: false,
                };
                make_op(if *negated { "!~" } else { "~" }, l, p)
            }
            ir::Expr::Case { operand, whens, else_result } => self.case(operand.as_deref(), whens, else_result.as_deref()),
            ir::Expr::Cast { expr, ty } => self.cast(expr, ty),
            ir::Expr::Function(f) => self.function(f),
            _ => self.expr3(e),
        }
    }

    fn expr3(&mut self, e: &ir::Expr) -> Node {
        match e {
            ir::Expr::Array(items) => {
                let elems: Vec<Node> = items.iter().map(|i| self.expr(i)).collect();
                let t = pg::common_type(&elems.iter().map(Node::ty).collect::<Vec<_>>());
                let elems = elems.into_iter().map(|n| implicit(n, &t)).collect();
                let ty = if matches!(t, Type::Array(_)) { t } else { Type::array_of(t) };
                Node::Array { elems, ty }
            }
            ir::Expr::Subscript { .. } => {
                let mut chain = Vec::new();
                let mut base = e;
                while let ir::Expr::Subscript { expr, index, nested } = base {
                    chain.push(index);
                    base = expr;
                    if *nested {
                        break;
                    }
                }
                let mut node = self.expr(base);
                let at = node.ty().base();
                let sliced = chain.iter().any(|i| matches!(i, ir::Subscript::Slice { .. }));
                let ty = if sliced { at } else { at.element().cloned().unwrap_or(Type::Unknown) };
                let int = |a: &mut Self, e: &ir::Expr| Box::new(implicit(a.expr(e), &Type::Int4));
                for (i, index) in chain.into_iter().rev().enumerate() {
                    let (lower, upper) = match index {
                        // Among slices `[n]` is `[1:n]`.
                        ir::Subscript::Index(n) => {
                            let one = ir::Expr::Literal(ir::Literal::Integer("1".into()));
                            (sliced.then(|| int(self, &one)), Some(int(self, n)))
                        }
                        ir::Subscript::Slice { lower, upper } => {
                            (lower.as_ref().map(|l| int(self, l)), upper.as_ref().map(|u| int(self, u)))
                        }
                    };
                    node = Node::Subscript { arg: Box::new(node), lower, upper, slice: sliced, chained: i > 0, ty: ty.clone() };
                }
                node
            }
            ir::Expr::Row(items) => {
                let field = |i: &ir::Expr| match crate::fielddeps::is_added_field(i) {
                    true => Node::Raw { text: "NULL".into(), ty: Type::Unknown },
                    false => self.expr(i),
                };
                Node::Row(items.iter().map(field).collect())
            }
            ir::Expr::FieldAccess { expr, field } => self.field(expr, field),
            // The collation applies to a string: an untyped literal is resolved as `text` first.
            ir::Expr::Collate { expr, collation } => {
                let arg = self.expr(expr);
                let arg = if arg.ty() == Type::Unknown { coerce(arg, &Type::Text, -1, false) } else { arg };
                Node::Collate { arg: Box::new(arg), collation: collation.name.clone() }
            }
            ir::Expr::AtTimeZone { expr, zone } => {
                let ts = self.expr(expr);
                let z = self.expr(zone);
                let zt = if matches!(z.ty().base(), Type::Interval | Type::Time) { Type::Interval } else { Type::Text };
                let (src, ret) = match ts.ty().base() {
                    Type::Timestamp => (Type::Timestamp, Type::Timestamptz),
                    Type::Time => (Type::Time, Type::TimeTz),
                    Type::TimeTz => (Type::TimeTz, Type::TimeTz),
                    _ => (Type::Timestamptz, Type::Timestamp),
                };
                let args = vec![implicit(z, &zt), implicit(ts, &src)];
                Node::Func { name: "timezone".into(), schema: None, user: None, args, ty: ret, syntax: Syntax::AtTimeZone, variadic: false }
            }
            ir::Expr::Default => Node::Raw { text: "DEFAULT".into(), ty: Type::Unknown },
            // Handled by `expr` / `expr2`.
            _ => Node::Raw { text: String::new(), ty: Type::Unknown },
        }
    }

    /// A boolean context (`AND`, `NOT`, `WHERE`, ...): unknown literals become boolean.
    pub fn boolean(&mut self, e: &ir::Expr) -> Node {
        let n = self.expr(e);
        implicit(n, &Type::Bool)
    }

    fn column(&mut self, parts: &[String]) -> Node {
        let (qualifier, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            [.., q, n] => (Some(q.as_str()), n.as_str()),
            [] => (None, ""),
        };
        for level in self.levels.iter().rev() {
            for rte in &level.rtes {
                if qualifier.is_some_and(|q| q != rte.qualifier) {
                    continue;
                }
                if let Some(c) = rte.cols.iter().find(|c| c.name == name && (qualifier.is_some() || !c.hidden)) {
                    return c.var(&rte.refname);
                }
            }
        }
        // No column: the name of a FROM item stands for its whole row (`t` or `t.*`).
        let item = match (qualifier, name) {
            (None, name) => Some(name),
            (Some(q), "*") => Some(q),
            _ => None,
        };
        if let Some(rte) = item.and_then(|n| self.levels.iter().rev().find_map(|l| l.rtes.iter().find(|r| r.qualifier == n))) {
            return match rte.cols.as_slice() {
                [c] if rte.is_value => c.var(&rte.refname),
                _ => Node::Var { refname: rte.refname.clone(), name: super::WHOLE_ROW.to_owned(), ty: rte.row_type.clone(), typmod: -1 },
            };
        }
        if let Some((i, field)) = self.arguments.as_ref().and_then(|a| a.find(parts)) {
            let param = Node::Param { n: i + 1, ty: self.param_types.get(i).cloned().unwrap_or(Type::Unknown) };
            return match field {
                Some(field) => field_of(param, field),
                None => param,
            };
        }
        let ty = crate::bind::SYSTEM_COLUMNS.iter().find(|(n, _)| *n == name).map_or(Type::Unknown, |(_, ty)| ty.clone());
        Node::Var { refname: qualifier.unwrap_or_default().to_owned(), name: name.to_owned(), ty, typmod: -1 }
    }

    /// `(expr).field`; of a FROM item (`(t).c`) it is the column `t.c`.
    fn field(&mut self, expr: &ir::Expr, field: &str) -> Node {
        let arg = self.expr(expr);
        if let Some(item) = whole_row_name(&arg, expr) {
            // By the name it has in the row type. A row without a type of its own has the names of the query, and so has
            // an item with column aliases.
            let called = |r: &Rte, c: &ScopeCol| match r.row_type {
                Type::Record => c.name == field,
                _ if c.aliased => c.name == field,
                _ => c.attribute.as_ref().unwrap_or(&c.real) == field,
            };
            let named = |r: &Rte| r.cols.iter().find(|c| called(r, c)).map(|c| c.var(&r.refname));
            return self.item(item).and_then(named).unwrap_or_else(|| self.column(&[item.to_owned(), field.to_owned()]));
        }
        field_of(arg, field)
    }

    /// The FROM item called `name`, of the innermost query that has one.
    pub(super) fn item(&self, name: &str) -> Option<&Rte> {
        self.levels.iter().rev().find_map(|l| l.rtes.iter().find(|r| r.qualifier == name))
    }

    fn unary(&mut self, op: &ir::UnaryOp, expr: &ir::Expr) -> Node {
        let name = op.name();
        let arg = self.expr(expr);
        let (at, ret) = pg::resolve_unary(name, &arg.ty());
        Node::Op { op: name.to_owned(), left: None, right: Box::new(implicit(arg, &at)), ty: ret }
    }

    /// `a AND b AND c` is one node: the grammar flattens a left-nested chain (`makeAndExpr`).
    fn bool_expr(&mut self, e: &ir::Expr) -> Node {
        let and = matches!(e, ir::Expr::And(..));
        let mut operands = Vec::new();
        let mut cur = e;
        loop {
            match (cur, and) {
                (ir::Expr::And(l, r), true) | (ir::Expr::Or(l, r), false) => {
                    operands.push(r.as_ref());
                    cur = l;
                }
                _ => {
                    operands.push(cur);
                    break;
                }
            }
        }
        operands.reverse();
        let args = operands.into_iter().map(|o| self.boolean(o)).collect();
        if and { Node::And(args) } else { Node::Or(args) }
    }

    fn between(&mut self, expr: &ir::Expr, low: &ir::Expr, high: &ir::Expr, negated: bool, symmetric: bool) -> Node {
        let pair = |a: &mut Self, lo: &ir::Expr, hi: &ir::Expr| {
            let (x1, l) = (a.expr(expr), a.expr(lo));
            let (x2, h) = (a.expr(expr), a.expr(hi));
            if negated {
                Node::Or(vec![make_op("<", x1, l), make_op(">", x2, h)])
            } else {
                Node::And(vec![make_op(">=", x1, l), make_op("<=", x2, h)])
            }
        };
        let first = pair(self, low, high);
        if !symmetric {
            return first;
        }
        let second = pair(self, high, low);
        if negated { Node::And(vec![first, second]) } else { Node::Or(vec![first, second]) }
    }

    /// `transformAExprIn`: constant items become `= ANY (ARRAY[...])`, the rest `=` comparisons
    /// OR-ed (or `<> ALL` / AND-ed for NOT IN).
    fn in_list(&mut self, expr: &ir::Expr, list: &[ir::Expr], negated: bool) -> Node {
        let op = if negated { "<>" } else { "=" };
        let lexpr = self.expr(expr);
        let items: Vec<Node> = list.iter().map(|i| self.expr(i)).collect();
        let nonvars: Vec<&Node> = items.iter().filter(|n| !n.has_vars()).collect();
        let mut result: Option<Node> = None;
        let t = pg::common_type(&std::iter::once(lexpr.ty()).chain(nonvars.iter().map(|n| n.ty())).collect::<Vec<_>>());
        // Rows are compared one by one, field by field, and arrays, which no array has as elements.
        let record = lexpr.ty() == Type::Record || nonvars.iter().any(|n| n.ty() == Type::Record);
        let rest = if nonvars.len() > 1 && !record && !matches!(t.base(), Type::Record | Type::Array(_)) {
            let (vars, nonvars): (Vec<Node>, Vec<Node>) = items.into_iter().partition(Node::has_vars);
            let elems = nonvars.into_iter().map(|n| implicit(n, &t)).collect();
            let array = Node::Array { elems, ty: Type::array_of(t) };
            result = Some(scalar_array_op(op, !negated, lexpr.clone(), array));
            vars
        } else {
            items
        };
        for item in rest {
            let cmp = make_op(op, lexpr.clone(), item);
            result = Some(match result {
                None => cmp,
                Some(prev) if negated => Node::And(vec![prev, cmp]),
                Some(prev) => Node::Or(vec![prev, cmp]),
            });
        }
        result.unwrap_or_else(|| Node::Const { ty: Type::Bool, typmod: -1, value: Some(if negated { "t" } else { "f" }.into()) })
    }

    fn any_all(&mut self, left: &ir::Expr, op: &ir::OperatorName, right: &ir::AnyAllRight, all: bool) -> Node {
        match right {
            ir::AnyAllRight::Array(arr) => {
                let l = self.expr(left);
                let a = self.expr(arr);
                let elem = match a.ty().base() {
                    Type::Array(e) => *e,
                    _ => Type::Unknown,
                };
                let (lt, et) = named_operands(op, &l.ty(), &elem);
                let a = if et == elem { a } else { implicit(a, &Type::array_of(et)) };
                scalar_array_op(op, !all, implicit(l, &lt), a)
            }
            ir::AnyAllRight::Subquery(q) => self.sublink_test(left, op, q, if all { SubLinkKind::All } else { SubLinkKind::Any }),
        }
    }

    fn sublink_test(&mut self, left: &ir::Expr, op: &ir::OperatorName, query: &ir::Query, kind: SubLinkKind) -> Node {
        let mut l = self.expr(left);
        // A row cast to a composite type is still a row, whose fields have the casts.
        if under_row_casts(&l) {
            while let Node::Coerce { arg, .. } = l {
                l = *arg;
            }
        }
        let q = self.subquery(query);
        // `(a, b) IN (...)` compares column by column.
        if let Node::Row(items) = l {
            let column = |i: usize| q.columns.get(i).map_or(Type::Unknown, |c| c.ty.clone());
            let compared = |(i, n): (usize, Node)| {
                let (lt, ct) = named_operands(op, &n.ty(), &column(i));
                let (lt, _, _) = pg::resolve_binary(op, &lt, &ct);
                implicit(n, &lt)
            };
            let mut items: Vec<Node> = items.into_iter().enumerate().map(compared).collect();
            // One field is compared as a single value.
            let test = if items.len() == 1 { items.remove(0) } else { Node::Row(items) };
            let op = if op == "!=" { "<>" } else { op.as_str() }.to_owned();
            return Node::SubLink { kind, test: Some(Box::new(test)), op, query: Box::new(q), ty: Type::Bool };
        }
        let ct = q.columns.first().map_or(Type::Unknown, |c| c.ty.clone());
        let (lt, ct) = named_operands(op, &l.ty(), &ct);
        let (lt, _, _) = pg::resolve_binary(op, &lt, &ct);
        let op = if op == "!=" { "<>" } else { op.as_str() };
        Node::SubLink { kind, test: Some(Box::new(implicit(l, &lt))), op: op.to_owned(), query: Box::new(q), ty: Type::Bool }
    }

    fn case(&mut self, operand: Option<&ir::Expr>, whens: &[(ir::Expr, ir::Expr)], else_result: Option<&ir::Expr>) -> Node {
        let arg = operand.map(|o| self.expr(o));
        let mut conds = Vec::new();
        let mut results = Vec::new();
        for (w, t) in whens {
            let cond = match &arg {
                // `CaseTestExpr = w`: only the (coerced) right-hand side is printed.
                Some(a) => {
                    let w = self.expr(w);
                    let (_, rt, _) = pg::resolve_binary("=", &a.ty(), &w.ty());
                    implicit(w, &rt)
                }
                None => self.boolean(w),
            };
            conds.push(cond);
            results.push(self.expr(t));
        }
        let default = else_result.map(|e| self.expr(e));
        // A missing `ELSE` is an untyped `NULL`, so a domain does not survive it.
        let mut types = vec![default.as_ref().map_or(Type::Unknown, Node::ty)];
        types.extend(results.iter().map(Node::ty));
        let ty = pg::common_type(&types);
        let whens = conds.into_iter().zip(results).map(|(c, r)| (c, implicit(r, &ty))).collect();
        let default = default.map_or_else(|| Node::null(ty.clone()), |d| implicit(d, &ty));
        Node::Case { arg: arg.map(Box::new), whens, default: Box::new(default), ty }
    }

    /// `n`, which is cast to `to`, with the row of a FROM item that has no type of its own as a row constructor of
    /// the item's columns where a composite type is made of it (`coerce_record_to_complex`).
    fn row_items(&self, n: Node, to: &Type) -> Node {
        let Type::Composite(oid) = to.base() else { return n };
        let items = match n {
            Node::Var { refname, name, ty: Type::Record, .. } if name == super::WHOLE_ROW => {
                let rte = self.levels.iter().rev().find_map(|l| l.rtes.iter().find(|r| r.refname == refname));
                let Some(rte) = rte else { return Node::Var { refname, name, ty: Type::Record, typmod: -1 } };
                rte.cols.iter().map(|c| c.var(&rte.refname)).collect()
            }
            Node::Row(items) => items,
            n => return n,
        };
        let mut types = crate::usertypes::composite_fields(oid).into_iter().map(|f| f.ty);
        let item = |n: Node| match types.next() {
            Some(ty) => self.row_items(n, &ty),
            None => n,
        };
        Node::Row(items.into_iter().map(item).collect())
    }

    fn cast(&mut self, expr: &ir::Expr, ty: &ir::TypeName) -> Node {
        let Ok((t, typmod)) = resolve_cast_type(self.catalog, ty) else {
            let inner = self.expr(expr);
            let text = format!("({})::{}", super::print::expr_text(self.catalog, &inner), ty.name);
            return Node::Raw { text, ty: Type::Unknown };
        };
        // A cast applied to ARRAY[...] is pushed down to the elements (`transformArrayExpr`).
        let (base, base_typmod) = match &t {
            Type::Domain(oid) => pgmem_types::usertype::domain_base(*oid).unwrap_or((t.base(), -1)),
            _ => (t.clone(), typmod),
        };
        let arg = match (expr, base.element()) {
            (ir::Expr::Array(items), Some(elem)) if ty.of_field.is_none() => self.array_of(items, &base, elem, base_typmod),
            _ => self.expr(expr),
        };
        let arg = self.row_items(arg, &t);
        if ty.of_field.is_some() { coerce(arg, &t, typmod, false) } else { explicit(arg, &t, typmod) }
    }

    /// `ARRAY[...]` cast to the array type `ty`: its elements, also those of the arrays in it, are
    /// cast to `elem`.
    fn array_of(&mut self, items: &[ir::Expr], ty: &Type, elem: &Type, typmod: i32) -> Node {
        let mut cast = |i: &ir::Expr| match i {
            ir::Expr::Array(nested) if !super::out_of_stack() => self.array_of(nested, ty, elem, typmod),
            i => {
                let n = self.expr(i);
                let to = if matches!(n.ty().base(), Type::Array(_)) { ty } else { elem };
                explicit(n, to, typmod)
            }
        };
        Node::Array { elems: items.iter().map(&mut cast).collect(), ty: ty.clone() }
    }

    pub fn function(&mut self, f: &ir::FunctionCall) -> Node {
        let name = f.name.base().to_owned();
        if let Some(n) = self.sql_value(&name, &f.args) {
            return n;
        }
        if let Some(n) = self.user_aggregate(&name, f) {
            return n;
        }
        let builtin_schema = matches!(f.name.0.as_slice(), [_]) || f.name.0.first().is_some_and(|s| s == "pg_catalog");
        if f.over.is_some() || (builtin_schema && pg::is_aggregate(&name)) {
            return self.aggregate(&name, f);
        }
        match name.as_str() {
            "grouping" if f.name.0.len() == 1 => {
                let args = f.args.iter().map(|a| self.expr(a)).collect();
                Node::Func { name, schema: None, user: None, args, ty: Type::Int4, syntax: Syntax::Grouping, variadic: false }
            }
            "coalesce" | "greatest" | "least" => {
                let args: Vec<Node> = f.args.iter().map(|a| self.expr(a)).collect();
                let ty = pg::common_type(&args.iter().map(Node::ty).collect::<Vec<_>>());
                let args = args.into_iter().map(|a| implicit(a, &ty)).collect();
                match name.as_str() {
                    "coalesce" => Node::Coalesce { args, ty },
                    g => Node::MinMax { greatest: g == "greatest", args, ty },
                }
            }
            "nullif" if f.args.len() == 2 => {
                let (l, r) = (self.expr(&f.args[0]), self.expr(&f.args[1]));
                let (lt, rt, _) = pg::resolve_binary("=", &l.ty(), &r.ty());
                Node::NullIf { left: Box::new(implicit(l, &lt)), right: Box::new(implicit(r, &rt)), ty: lt }
            }
            _ => self.plain_function(&name, f),
        }
    }

    fn sql_value(&mut self, name: &str, args: &[ir::Expr]) -> Option<Node> {
        let (keyword, ty) = match name {
            "current_timestamp" => ("CURRENT_TIMESTAMP", Type::Timestamptz),
            "current_date" => ("CURRENT_DATE", Type::Date),
            "current_time" => ("CURRENT_TIME", Type::TimeTz),
            "localtimestamp" => ("LOCALTIMESTAMP", Type::Timestamp),
            "localtime" => ("LOCALTIME", Type::Time),
            "current_user" | "user" | "current_role" => ("CURRENT_USER", Type::Name),
            "session_user" => ("SESSION_USER", Type::Name),
            "current_catalog" => ("CURRENT_CATALOG", Type::Name),
            "current_schema" => ("CURRENT_SCHEMA", Type::Name),
            _ => return None,
        };
        let precision = match args {
            [] => None,
            [ir::Expr::Literal(ir::Literal::Integer(p))] if ty != Type::Name => p.parse().ok(),
            _ => return None,
        };
        Some(Node::SqlValue { keyword, precision, ty })
    }

    fn plain_function(&mut self, name: &str, f: &ir::FunctionCall) -> Node {
        let args: Vec<Node> = f.args.iter().map(|a| self.expr(a)).collect();
        let types: Vec<Type> = args.iter().map(Node::ty).collect();
        if let Some(call) = self.user_call(f, &types) {
            return user_function(name, args, &call, f.variadic);
        }
        let (targets, ret) = function_signature(name, &types);
        let args: Vec<Node> =
            args.into_iter().zip(targets.iter().chain(std::iter::repeat(&Type::Unknown))).map(|(a, t)| implicit(a, t)).collect();
        let syntax = match (name, args.len()) {
            _ if !matches!(f.form, ir::CallForm::SqlSyntax) && name != "pg_collation_for" => Syntax::Call,
            ("extract", 2) if matches!(&args[0], Node::Const { ty: Type::Text, value: Some(_), .. }) => Syntax::Extract,
            ("position", 2) => Syntax::Position,
            ("substring", 2 | 3) => Syntax::Substring,
            ("btrim", 1 | 2) => Syntax::Trim("BOTH"),
            ("ltrim", 1 | 2) => Syntax::Trim("LEADING"),
            ("rtrim", 1 | 2) => Syntax::Trim("TRAILING"),
            ("overlay", 3 | 4) => Syntax::Overlay,
            // The grammar qualifies the name; a plain call prints as one.
            ("pg_collation_for", 1) if f.name.schema() == Some("pg_catalog") => Syntax::CollationFor,
            _ => Syntax::Call,
        };
        // Only the arguments written print, in their order: the planner adds the defaults.
        let args = match &f.form {
            ir::CallForm::Named(written) => written
                .iter()
                .filter_map(|(i, name)| {
                    let arg = args.get(*i)?.clone();
                    Some(match name {
                        Some(name) => Node::Named { name: name.clone(), arg: Box::new(arg) },
                        None => arg,
                    })
                })
                .collect(),
            _ => args,
        };
        let schema = crate::extensions::hidden_function_schema(self.catalog, name, &types);
        Node::Func { name: name.to_owned(), schema, user: None, args, ty: ret, syntax, variadic: f.variadic }
    }

    /// The user function a call resolves to; a builtin of that name and signature comes first,
    /// except where Postgres prefers the user's.
    fn user_call(&self, f: &ir::FunctionCall, types: &[Type]) -> Option<crate::functions::UserCall> {
        let name = f.name.base();
        let candidates = self.candidates(f);
        // Only user functions live in the schemas other than these.
        let other_schema = matches!(f.name.0.as_slice(), [.., s, _] if s != "pg_catalog" && s != "information_schema");
        if candidates.is_empty()
            || !other_schema
                && !crate::functions::precedes_text_search(name, &candidates, types, f.variadic)
                && (pg::known_function(name, types).is_some()
                    || matches!(crate::funcs::resolve_function(name, types), Ok(Some(_)))
                    || crate::funcs::tsearch::resolve_srf(name, types).is_some())
        {
            return None;
        }
        crate::functions::resolve(name, &candidates, types, false, f.variadic).ok().flatten()
    }

    /// The user functions with the name `f` calls.
    fn candidates(&self, f: &ir::FunctionCall) -> Vec<std::sync::Arc<pgmem_catalog::FunctionDef>> {
        let mut candidates = self.catalog.find_functions(&f.name);
        if let Some(path) = &self.function_path
            && f.name.0.len() == 1
        {
            let stored = pgmem_types::context::with_search_path(path, || self.catalog.find_functions(&f.name));
            if !stored.is_empty() {
                candidates = stored;
            }
        }
        candidates
    }

    fn aggregate(&mut self, name: &str, f: &ir::FunctionCall) -> Node {
        let args: Vec<Node> = f.args.iter().map(|a| self.expr(a)).collect();
        let types: Vec<Type> = args.iter().map(Node::ty).collect();
        let (targets, ty) = pg::window_function(name, &types).unwrap_or_else(|| pg::aggregate(name, &types));
        let args = args.into_iter().zip(targets.iter().chain(std::iter::repeat(&Type::Unknown))).map(|(a, t)| implicit(a, t)).collect();
        let ty = if name == "count" { Type::Int8 } else { ty };
        self.agg_call(name, None, args, false, ty, f)
    }

    /// A call of a user-defined aggregate, if `f` is one.
    fn user_aggregate(&mut self, name: &str, f: &ir::FunctionCall) -> Option<Node> {
        let candidates = self.candidates(f);
        if candidates.iter().all(|c| c.aggregate.is_none()) {
            return None;
        }
        let args: Vec<Node> = f.args.iter().map(|a| self.expr(a)).collect();
        let types: Vec<Type> = args.iter().map(Node::ty).collect();
        let call = crate::aggregates::call::resolve(&f.name, &candidates, &types, f.variadic).ok().flatten()?;
        match user_function(name, args, &call, f.variadic) {
            Node::Func { user, args, ty, variadic, .. } => Some(self.agg_call(name, user, args, variadic, ty, f)),
            _ => None,
        }
    }

    fn agg_call(
        &mut self,
        name: &str,
        user: Option<std::sync::Arc<pgmem_catalog::FunctionDef>>,
        args: Vec<Node>,
        variadic: bool,
        ty: Type,
        f: &ir::FunctionCall,
    ) -> Node {
        let order_by = f.order_by.iter().map(|o| self.sort(o)).collect();
        let within_group = f.within_group.iter().map(|o| self.sort(o)).collect();
        let filter = f.filter.as_ref().map(|fl| self.boolean(fl));
        let over = f.over.as_ref().map(|spec| {
            match (&spec.base, spec.partition_by.is_empty() && spec.order_by.is_empty() && spec.frame.is_none()) {
                (Some(name), true) => Err(name.clone()),
                _ => Ok(self.window_spec(spec)),
            }
        });
        Node::Agg(Box::new(AggCall {
            name: name.to_owned(),
            user,
            variadic,
            args,
            star: f.star,
            distinct: f.distinct,
            order_by,
            within_group,
            filter,
            over,
            ty,
        }))
    }

    pub fn sort(&mut self, o: &ir::OrderByExpr) -> Sort {
        Sort { expr: self.expr(&o.expr), desc: o.desc, using: o.using.clone(), nulls_first: o.nulls_first }
    }

    pub fn window_spec(&mut self, spec: &ir::WindowSpec) -> WinSpec {
        let partition_by = spec.partition_by.iter().map(|p| self.expr(p)).collect();
        let order_by = spec.order_by.iter().map(|o| self.sort(o)).collect();
        let frame = spec.frame.as_ref().map(|fr| {
            let mut bound = |b: &ir::FrameBound| match b {
                ir::FrameBound::UnboundedPreceding => Bound::UnboundedPreceding,
                ir::FrameBound::Preceding(e) => Bound::Preceding(self.frame_offset(fr.units, e)),
                ir::FrameBound::CurrentRow => Bound::CurrentRow,
                ir::FrameBound::Following(e) => Bound::Following(self.frame_offset(fr.units, e)),
                ir::FrameBound::UnboundedFollowing => Bound::UnboundedFollowing,
            };
            Frame { units: fr.units, start: bound(&fr.start), end: bound(&fr.end), exclude: fr.exclude }
        });
        WinSpec { base: spec.base.clone(), partition_by, order_by, frame }
    }

    fn frame_offset(&mut self, units: ir::FrameUnits, e: &ir::Expr) -> Node {
        let n = self.expr(e);
        if units == ir::FrameUnits::Range { n } else { implicit(n, &Type::Int8) }
    }
}

/// The name of the FROM item whose whole row `expr` is, which was analyzed as `node`.
pub(super) fn whole_row_name<'e>(node: &Node, expr: &'e ir::Expr) -> Option<&'e str> {
    match (node, crate::bind::uncast(expr)) {
        (Node::Var { name, .. }, ir::Expr::Column(parts)) if name == super::WHOLE_ROW => {
            parts.iter().rfind(|p| *p != "*").map(String::as_str)
        }
        _ => None,
    }
}

/// `(arg).field`.
fn field_of(arg: Node, field: &str) -> Node {
    let of = |f: &pgmem_types::usertype::Field| (f.ty.clone(), f.typmod);
    let (ty, typmod) = match (&arg, arg.ty().base()) {
        (Node::Row(items), _) => {
            let n = field.strip_prefix('f').and_then(|n| n.parse::<usize>().ok()).and_then(|n| n.checked_sub(1));
            n.and_then(|n| items.get(n)).map(|n| (n.ty(), n.typmod()))
        }
        (_, Type::Composite(oid)) => crate::usertypes::composite_fields(oid).iter().find(|f| f.name == field).map(of),
        _ => None,
    }
    .unwrap_or((Type::Unknown, -1));
    Node::Field { arg: Box::new(arg), field: field.to_owned(), ty, typmod }
}

/// A call of a user function: its arguments converted to the parameters' types, the ones a
/// VARIADIC parameter collects as `VARIADIC ARRAY[...]`.
fn user_function(name: &str, args: Vec<Node>, call: &crate::functions::UserCall, variadic: bool) -> Node {
    let mut args: Vec<Node> = args.into_iter().zip(&call.targets).map(|(a, t)| implicit(a, t)).collect();
    if let Some(from) = call.variadic_from {
        let elems = args.split_off(from);
        args.push(Node::Array { ty: Type::array_of(call.targets[from].clone()), elems });
    }
    let ty = match &call.def.ret {
        pgmem_catalog::FuncReturn::Scalar(t) | pgmem_catalog::FuncReturn::SetOf(t) => t.clone(),
        _ => Type::Record,
    };
    let user = Some(std::sync::Arc::clone(&call.def));
    Node::Func {
        name: name.to_owned(),
        schema: None,
        user,
        args,
        ty,
        syntax: Syntax::Call,
        variadic: variadic || call.variadic_from.is_some(),
    }
}

/// Argument coercion targets and result type of a plain function call.
fn function_signature(name: &str, types: &[Type]) -> (Vec<Type>, Type) {
    if let Some(sig) = crate::funcs::sqljson::written_signature(name, types) {
        return sig;
    }
    // A domain over an array is no array itself: `anyarray` parameters take its base type,
    // `"any"` and `anyelement` the domain.
    let unwrapped = |(i, t): (usize, &Type)| match t.base() {
        base @ Type::Array(_) if t.is_domain() && !crate::catalog_views::builtin_takes_any(name, types.len(), i) => base,
        _ => t.clone(),
    };
    let types = &types.iter().enumerate().map(unwrapped).collect::<Vec<_>>();
    if let Some(sig) = pg::known_function(name, types) {
        return sig;
    }
    if let Some((_, targets, _)) = crate::funcs::tsearch::resolve_srf(name, types) {
        return (targets, Type::Record);
    }
    if let Ok(Some(r)) = crate::funcs::resolve_function(name, types)
        && r.args.len() == types.len()
    {
        // The executor's resolver widens unknown to its own choice; polymorphic arguments
        // (anyarray, anyelement) keep the argument's type. These take `anycompatible` and
        // `anycompatiblearray`, which the resolver gives their common type.
        if matches!(name, "array_position" | "array_positions" | "width_bucket") {
            return (r.args, r.ret);
        }
        let args = r
            .args
            .iter()
            .zip(types)
            .map(|(target, actual)| if is_polymorphic_match(target, actual) { actual.clone() } else { target.clone() })
            .collect();
        return (args, r.ret);
    }
    (types.to_vec(), types.first().cloned().filter(|t| *t != Type::Unknown).unwrap_or(Type::Text))
}

fn is_polymorphic_match(target: &Type, actual: &Type) -> bool {
    matches!((target, actual), (Type::Array(_), Type::Array(_))) && target != actual && !actual.element().is_some_and(Type::is_string)
}

fn literal(l: &ir::Literal) -> Node {
    let c = |ty: Type, v: String| Node::Const { ty, typmod: -1, value: Some(v) };
    match l {
        ir::Literal::Null => Node::null(Type::Unknown),
        ir::Literal::Bool(b) => c(Type::Bool, if *b { "t" } else { "f" }.into()),
        ir::Literal::Integer(s) => match s.parse::<i64>() {
            Ok(n) => match i32::try_from(n) {
                Ok(n) => c(Type::Int4, n.to_string()),
                Err(_) => c(Type::Int8, n.to_string()),
            },
            Err(_) => c(Type::Numeric, Numeric::parse(s).map_or_else(|_| s.clone(), |n| n.to_string())),
        },
        ir::Literal::Decimal(s) => c(Type::Numeric, Numeric::parse(s).map_or_else(|_| s.clone(), |n| n.to_string())),
        ir::Literal::String(s) => c(Type::Unknown, s.clone()),
    }
}

fn typed_string(catalog: &Catalog, ty: &ir::TypeName, value: &str) -> Node {
    match resolve_type_name(catalog, ty) {
        Ok((t, typmod)) => coerce(Node::Const { ty: Type::Unknown, typmod: -1, value: Some(value.to_owned()) }, &t, typmod, true),
        Err(_) => Node::Raw { text: format!("{}::{}", pg::quote_literal(value), ty.name), ty: Type::Unknown },
    }
}

/// `make_op`: resolves the operator and coerces both operands to its argument types.
pub(super) fn make_op(op: &str, l: Node, r: Node) -> Node {
    let op = if op == "!=" { "<>" } else { op };
    match (l, r) {
        (Node::Row(l), Node::Row(r)) if l.len() == r.len() && matches!(op, "=" | "<>" | "<" | "<=" | ">" | ">=") => {
            row_comparison(op, l, r)
        }
        (l, r) => plain_op(op, l, r),
    }
}

/// An operator on two values, rows among them compared as records.
fn plain_op(op: &str, l: Node, r: Node) -> Node {
    let (lt, rt, ret) = pg::resolve_binary(op, &l.ty(), &r.ty());
    Node::Op { op: op.to_owned(), left: Some(Box::new(implicit(l, &lt))), right: Box::new(implicit(r, &rt)), ty: ret }
}

/// `make_row_comparison_op`: rows are equal when all their fields are, different when any is;
/// the ordering operators compare them as wholes (`RowCompareExpr`). A row that is a field is
/// not expanded.
fn row_comparison(op: &str, l: Vec<Node>, r: Vec<Node>) -> Node {
    let single = l.len() == 1;
    let mut fields: Vec<Node> = l.into_iter().zip(r).map(|(l, r)| plain_op(op, l, r)).collect();
    match op {
        _ if single => fields.remove(0),
        "=" => Node::And(fields),
        "<>" => Node::Or(fields),
        _ => {
            let (l, r) = fields
                .into_iter()
                .filter_map(|f| match f {
                    Node::Op { left: Some(l), right, .. } => Some((*l, *right)),
                    _ => None,
                })
                .unzip();
            Node::Op { op: op.to_owned(), left: Some(Box::new(Node::Row(l))), right: Box::new(Node::Row(r)), ty: Type::Bool }
        }
    }
}

/// `make_distinct_op`, and `make_row_distinct_op` for two rows: distinct when any field is, a
/// field that is a row compared as a record.
fn make_distinct(l: Node, r: Node) -> Node {
    match (l, r) {
        (Node::Row(l), Node::Row(r)) if l.len() == r.len() && !l.is_empty() => {
            let mut fields: Vec<Node> = l.into_iter().zip(r).map(|(l, r)| plain_distinct(l, r)).collect();
            if fields.len() == 1 { fields.remove(0) } else { Node::Or(fields) }
        }
        (l, r) => plain_distinct(l, r),
    }
}

fn plain_distinct(l: Node, r: Node) -> Node {
    let (lt, rt, _) = pg::resolve_binary("=", &l.ty(), &r.ty());
    Node::Distinct { left: Box::new(implicit(l, &lt)), right: Box::new(implicit(r, &rt)) }
}

/// The types that the operands of `op` are read as: `citext OPERATOR(pg_catalog.=) text` compares the text it
/// converts to.
fn named_operands(op: &ir::OperatorName, l: &Type, r: &Type) -> (Type, Type) {
    let own = op.qualifier.last().is_some_and(|s| s == pgmem_catalog::PG_CATALOG);
    let types = if own { crate::bind::operator::builtin_operands(op, l, r) } else { None };
    types.unwrap_or_else(|| (l.clone(), r.clone()))
}

/// `make_scalar_array_op`: `left op ANY|ALL (array)`.
fn scalar_array_op(op: &str, any: bool, left: Node, array: Node) -> Node {
    let op = if op == "!=" { "<>" } else { op };
    let at = array.ty().base();
    let elem = match &at {
        Type::Array(e) => (**e).clone(),
        _ => left.ty(),
    };
    let (lt, rt, _) = pg::resolve_binary(op, &left.ty(), &elem);
    let rt = if rt == Type::Unknown { Type::Text } else { rt };
    Node::ScalarArrayOp {
        op: op.to_owned(),
        any,
        left: Box::new(implicit(left, &lt)),
        right: Box::new(implicit(array, &Type::array_of(rt))),
    }
}
