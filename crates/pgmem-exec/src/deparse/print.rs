//! The printer: a transcription of `ruleutils.c`'s `get_rule_expr` / `get_query_def` for the
//! `PRETTYFLAG_INDENT` mode that `pg_get_expr`, `pg_get_constraintdef`, `pg_get_indexdef`
//! and `pg_get_viewdef` use (indentation and line breaks on, minimal parentheses off), with
//! `PRETTYFLAG_PAREN` on top when the caller asks for pretty output, and with neither flag for
//! `deparse_expression(expr, NIL, false, false)` (function argument defaults).
//!
//! # When ruleutils adds parentheses
//!
//! Without `PRETTYFLAG_PAREN` every operator-like node prints its own parentheses: an
//! `OpExpr`, `DistinctExpr`, `NullTest`, `BooleanTest`, `BoolExpr`, `ScalarArrayOpExpr` and a
//! `CollateExpr` all print `(`...`)`, so `id + 1` reads back as `(id + 1)`, and a view's
//! `ON` condition and a join are wrapped once more. Nodes that read like a call or a literal
//! (`Var`, `Const`, `Param`, function calls, `ARRAY[]`, `ROW()`, `COALESCE`, `CASE`,
//! subscripts, sub-selects as a whole) never get any.
//!
//! With `PRETTYFLAG_PAREN` the nodes above print bare and the *parent* decides, through
//! `get_rule_expr_paren`, whether an operand needs parentheses: they are added unless
//! `isSimpleNode(operand, parent)` says the operand is unambiguous. That test is [`is_simple`].
//! Its rules, in the order `isSimpleNode` applies them:
//!
//! 1. Words and call-like nodes (`Var`, `Const`, `Param`, calls, `ARRAY`, `ROW`, `COALESCE`,
//!    `GREATEST`/`LEAST`, `NULLIF`, aggregates, window calls, subscripts, `CASE`) are simple.
//! 2. A cast that calls a conversion or length function (a `FuncExpr`) is simple, like any call.
//!    The other coercion nodes (`RelabelType`, `CoerceViaIO`, `ArrayCoerceExpr`) are simple when
//!    their own operand is, judged with the coercion as the parent; so `(a + b)::text` is wrapped
//!    inside an operator but `a::text` is not. A cast to `varchar(5)` over such a conversion
//!    is a length call around a hidden coercion, and its operand is wrapped twice.
//! 3. An arithmetic `OpExpr` (`+ - * / %`) under another arithmetic `OpExpr` is simple when it
//!    binds tighter than the parent, not simple when it binds looser, and for equal priority
//!    only as the parent's left operand. Any other operator under an `OpExpr` is not simple.
//! 4. `OpExpr` (not under an `OpExpr`), `SubLink`, `NullTest`, `BooleanTest` and `DistinctExpr`
//!    are simple only when the parent separates its operands: a call, `AND`/`OR`/`NOT`, `ARRAY`,
//!    `ROW`, `COALESCE`, `GREATEST`/`LEAST`, `NULLIF`, an aggregate, a subscript or a `CASE`.
//!    Under a cast or a `SQL_SYNTAX` call (`AT TIME ZONE`) they are not.
//! 5. A `BoolExpr` under a `BoolExpr` is simple when it binds tighter than its parent (`NOT` and
//!    `AND` under `AND`/`OR`, `OR` under `OR`); under a separating parent as in rule 4.
//! 6. Everything else (`CollateExpr`, `RowCompareExpr`, `ScalarArrayOpExpr`, ...) is not simple.
//!
//! The clauses that are not operands have their own rules: a sort or group key is wrapped in
//! parentheses unless it is a column or a constant (`get_rule_sortgroupclause`, always in
//! pretty mode, for call-like keys otherwise), a `JOIN`'s `ON` condition is wrapped when not
//! pretty, a join is wrapped in parentheses when not pretty or when it has an alias, and a
//! join on the right of a join is wrapped in pretty mode.

use super::node::{AggCall, Bound, Frame, Node, Sort, SubLinkKind, Syntax, WinSpec};
use super::pg::{format_type, quote_ident, quote_literal};
use super::query::{Body, DistinctKind, FromItem, Query, Select, SetTree, Target};
use pgmem_catalog::Catalog;
use pgmem_ir as ir;
use pgmem_types::Type;

const INDENT_STD: i32 = 8;
const INDENT_JOIN: i32 = 4;
const INDENT_VAR: i32 = 4;
const INDENT_LIMIT: i32 = 40;

pub(super) struct Printer<'a> {
    pub buf: String,
    indent: i32,
    varprefix: bool,
    /// `PRETTYFLAG_PAREN` (`pg_get_viewdef(v, true)` and friends): parentheses only where
    /// precedence needs them.
    pretty: bool,
    /// Neither `PRETTYFLAG_INDENT` nor `PRETTYFLAG_PAREN`: keywords are separated by single
    /// spaces, never by line breaks (`deparse_expression`).
    flat: bool,
    /// Resolves `reg*` constants, which Postgres stores as OIDs and prints by name.
    catalog: &'a Catalog,
    /// The search path the printed definition was written under, when it is not the
    /// session's (a view's creation path): `reg*` constants resolve under it and print
    /// under the session's.
    def_path: Option<&'a [String]>,
}

thread_local! {
    static PRETTY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with pretty-mode parenthesization on or off.
pub fn with_pretty<T>(on: bool, f: impl FnOnce() -> T) -> T {
    let prev = PRETTY.with(|p| p.replace(on));
    let out = f();
    PRETTY.with(|p| p.set(prev));
    out
}

/// `isSimpleNode`: whether `n`, an argument of `parent`, prints unambiguously without
/// parentheses in pretty mode. `first` tells whether it is the parent operator's left operand.
fn is_simple(cat: &Catalog, n: &Node, parent: &Node, first: bool) -> bool {
    let low = |op: &str| op == "+" || op == "-";
    let high = |op: &str| op == "*" || op == "/" || op == "%";
    // Function-like parents and lists separate their arguments; casts do not.
    let separated = |parent: &Node| {
        matches!(
            parent,
            Node::Func {
                syntax: Syntax::Call | Syntax::Extract | Syntax::Position | Syntax::Substring | Syntax::Trim(_) | Syntax::Overlay,
                ..
            } | Node::And(_)
                | Node::Or(_)
                | Node::Not(_)
                | Node::Array { .. }
                | Node::Row(_)
                | Node::Coalesce { .. }
                | Node::MinMax { .. }
                | Node::NullIf { .. }
                | Node::Agg(_)
                | Node::Subscript { .. }
        )
    };
    match n {
        Node::Const { .. }
        | Node::Var { .. }
        | Node::Param { .. }
        | Node::Raw { .. }
        | Node::Func { .. }
        | Node::Array { .. }
        | Node::Row(_)
        | Node::Coalesce { .. }
        | Node::MinMax { .. }
        | Node::NullIf { .. }
        | Node::SqlValue { .. }
        | Node::Agg(_)
        | Node::Subscript { .. }
        | Node::Case { .. } => true,
        // A cast implemented by a function is a `FuncExpr`, simple whether it is printed or
        // hidden; the other coercions (binary, I/O, array) are as simple as their operand,
        // which is judged with the coercion as the parent.
        Node::Coerce { arg, ty, typmod, .. } => cast_is_call(cat, &arg.ty(), ty, *typmod) || is_simple(cat, arg, n, first),
        // A row comparison prints its own parentheses and is never an operand without them.
        Node::Op { op, left: Some(l), right, .. } if is_row_compare(op, l, right) => false,
        Node::Op { op, left: Some(_), .. } => match parent {
            Node::Op { op: pop, left: Some(_), .. } => {
                let (lo, hi) = (low(op), high(op));
                let (plo, phi) = (low(pop), high(pop));
                if !(lo || hi) || !(plo || phi) {
                    return false;
                }
                if hi && plo {
                    return true;
                }
                if lo && phi {
                    return false;
                }
                first
            }
            _ => separated(parent),
        },
        Node::NullTest { .. } | Node::BoolTest { .. } | Node::Distinct { .. } | Node::SubLink { .. } => {
            !matches!(parent, Node::Op { .. }) && separated(parent)
        }
        Node::And(_) | Node::Or(_) | Node::Not(_) => match parent {
            Node::And(_) | Node::Or(_) => {
                matches!((n, parent), (Node::Not(_) | Node::And(_), Node::And(_) | Node::Or(_)) | (Node::Or(_), Node::Or(_)))
            }
            Node::Not(_) => false,
            _ => separated(parent),
        },
        _ => false,
    }
}

/// `x < y` and friends over two row constructors: Postgres builds a `RowCompareExpr`, which
/// prints as `(ROW(..) < ROW(..))` whatever the pretty flags.
fn is_row_compare(op: &str, left: &Node, right: &Node) -> bool {
    matches!(op, "<" | "<=" | ">" | ">=") && matches!(left, Node::Row(_)) && matches!(right, Node::Row(_))
}

/// Whether the type conversion from `from` to `to` is a call of a conversion function
/// (`pg_cast.castmethod` `f`) rather than a binary (`RelabelType`) or I/O (`CoerceViaIO`) cast.
fn conversion_is_call(cat: &Catalog, from: &Type, to: &Type) -> bool {
    if from.base() == to.base() {
        return true;
    }
    let method = match cat.find_cast(from, to) {
        Some(c) => Some(c.method),
        None => crate::catalog_views::builtin_cast_method(from.oid(), to.oid()),
    };
    method == Some('f')
}

/// Whether the cast to `to` (with `typmod`) is a `FuncExpr`: a conversion function, or the
/// length-coercion function a type modifier adds on top of any conversion.
fn cast_is_call(cat: &Catalog, from: &Type, to: &Type, typmod: i32) -> bool {
    typmod >= 0 || conversion_is_call(cat, from, to)
}

/// A cast to a type with a modifier (`varchar(5)`) over a binary or I/O conversion is a length
/// function applied to a coercion node hidden inside it: `get_coercion_expr` then wraps the
/// operand twice, once for each of the two nodes.
fn hides_conversion(cat: &Catalog, from: &Type, to: &Type, typmod: i32) -> bool {
    typmod >= 0 && !conversion_is_call(cat, from, to)
}

/// Prints an expression on its own (top level: implicit coercions hidden).
pub(super) fn expr_text(catalog: &Catalog, n: &Node) -> String {
    let mut p = Printer::new(false, catalog, None);
    p.expr(n, false);
    p.buf
}

/// `get_const_expr`. `showtype` -1: never label; 0: label unless the literal reads back as
/// the right type; 1: always label.
fn const_text(ty: &Type, typmod: i32, value: Option<&str>, showtype: i32) -> String {
    let label = |s: String| format!("{s}::{}", format_type(ty, typmod));
    let Some(v) = value else {
        return if showtype >= 0 { label("NULL".into()) } else { "NULL".into() };
    };
    let (text, mut needlabel) = match ty {
        Type::Int4 if !v.starts_with('-') => (v.to_owned(), false),
        Type::Int4 => (quote_literal(v), true),
        Type::Numeric if v.starts_with(|c: char| c.is_ascii_digit()) && v.contains(['e', 'E', '.']) => (v.to_owned(), false),
        Type::Numeric => (quote_literal(v), true),
        Type::Bool => ((if v == "t" || v == "true" { "true" } else { "false" }).to_owned(), false),
        _ => (quote_literal(v), true),
    };
    if showtype < 0 {
        return text;
    }
    match ty {
        Type::Bool | Type::Unknown => needlabel = false,
        Type::Int4 => {}
        Type::Numeric => needlabel |= typmod >= 0,
        _ => needlabel = true,
    }
    if needlabel || showtype > 0 { label(text) } else { text }
}

/// `looks_like_function`: index keys that need no extra parentheses.
pub(super) fn looks_like_function(n: &Node) -> bool {
    matches!(n, Node::Func { .. } | Node::Coalesce { .. } | Node::MinMax { .. } | Node::NullIf { .. } | Node::SqlValue { .. })
}

impl<'a> Printer<'a> {
    /// A printer with neither `PRETTYFLAG_INDENT` nor `PRETTYFLAG_PAREN`: `deparse_expression`.
    pub fn flat(catalog: &'a Catalog) -> Printer<'a> {
        Printer { flat: true, pretty: false, ..Printer::new(false, catalog, None) }
    }

    pub fn new(varprefix: bool, catalog: &'a Catalog, def_path: Option<&'a [String]>) -> Printer<'a> {
        Printer { buf: String::new(), indent: 0, varprefix, pretty: PRETTY.with(std::cell::Cell::get), flat: false, catalog, def_path }
    }

    /// `get_const_expr` for the constant `value` of type `ty`: a `reg*` constant prints the
    /// name its OID has under the session's search path (`regclassout`).
    fn const_text(&self, ty: &Type, typmod: i32, value: Option<&str>, showtype: i32) -> String {
        if let (Type::Reg(kind), Some(v)) = (ty, value) {
            let user = pgmem_types::context::search_path().user;
            if let Some(name) = crate::reg::const_display(*kind, v, self.catalog, &user, self.def_path) {
                return const_text(ty, typmod, Some(&name), showtype);
            }
        }
        const_text(ty, typmod, value, showtype)
    }

    /// `get_rule_expr_paren`: in pretty mode, parentheses unless the argument is simple.
    fn paren(&mut self, n: &Node, showimplicit: bool, parent: &Node, first: bool) {
        let wrap = self.pretty && !is_simple(self.catalog, n, parent, first);
        if wrap {
            self.push("(");
        }
        self.expr(n, showimplicit);
        if wrap {
            self.push(")");
        }
    }

    /// The opening / closing parenthesis non-pretty mode prints around operators.
    fn open(&mut self) {
        if !self.pretty {
            self.push("(");
        }
    }

    fn close(&mut self) {
        if !self.pretty {
            self.push(")");
        }
    }

    fn push(&mut self, s: &str) {
        self.buf.push_str(s);
    }

    fn trim_trailing_spaces(&mut self) {
        let len = self.buf.trim_end_matches(' ').len();
        self.buf.truncate(len);
    }

    /// `appendContextKeyword`.
    fn keyword(&mut self, s: &str, before: i32, after: i32, plus: i32) {
        if self.flat {
            // `CASE` opens the expression; its `WHEN` / `ELSE` / `END` follow a space.
            if s != "CASE" {
                self.buf.push(' ');
            }
            self.buf.push_str(s);
            return;
        }
        self.indent += before;
        self.trim_trailing_spaces();
        self.buf.push('\n');
        let amount = if self.indent < INDENT_LIMIT {
            self.indent.max(0) + plus
        } else {
            (INDENT_LIMIT + (self.indent - INDENT_LIMIT) / (INDENT_STD / 2)) % INDENT_LIMIT + plus
        };
        self.buf.extend(std::iter::repeat_n(' ', usize::try_from(amount).unwrap_or(0)));
        self.buf.push_str(s);
        self.indent = (self.indent + after).max(0);
    }

    /// Runs `f` against an empty buffer and returns what it printed.
    fn capture(&mut self, f: impl FnOnce(&mut Self)) -> String {
        let saved = std::mem::take(&mut self.buf);
        f(self);
        std::mem::replace(&mut self.buf, saved)
    }

    fn list(&mut self, items: &[Node], showimplicit: bool) {
        for (i, n) in items.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.expr(n, showimplicit);
        }
    }

    /// `get_rule_expr`.
    pub fn expr(&mut self, n: &Node, showimplicit: bool) {
        match n {
            Node::Const { ty, typmod, value } => {
                let s = self.const_text(ty, *typmod, value.as_deref(), 0);
                self.push(&s);
            }
            // A domain constraint's placeholder (`CoerceToDomainValue`).
            Node::Var { refname, .. } if refname == super::DOMAIN_VALUE_REF => self.push("VALUE"),
            Node::Var { refname, name, .. } => {
                if self.varprefix && !refname.is_empty() {
                    self.push(&quote_ident(refname));
                    self.push(".");
                }
                self.push(&quote_ident(name));
            }
            Node::Param { n, .. } => self.push(&format!("${n}")),
            Node::Op { op, left: Some(l), right, .. } if is_row_compare(op, l, right) => {
                self.push("(");
                self.paren(l, true, n, true);
                self.push(&format!(" {op} "));
                self.paren(right, true, n, false);
                self.push(")");
            }
            Node::Op { op, left, right, .. } => {
                self.open();
                if let Some(l) = left {
                    self.paren(l, true, n, true);
                    self.push(&format!(" {op} "));
                } else {
                    self.push(&format!("{op} "));
                }
                self.paren(right, true, n, false);
                self.close();
            }
            Node::Func { name, args, syntax, variadic, .. } => self.func(n, name, args, *syntax, *variadic),
            Node::Coerce { arg, ty, typmod, implicit } => {
                if *implicit && !showimplicit {
                    // "Don't show the implicit cast": its operand, wrapped as for any cast.
                    self.paren(arg, false, n, true);
                } else {
                    self.coercion(arg, ty, *typmod, n);
                }
            }
            Node::And(args) | Node::Or(args) => {
                let sep = if matches!(n, Node::And(_)) { " AND " } else { " OR " };
                self.open();
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.push(sep);
                    }
                    self.paren(a, false, n, i == 0);
                }
                self.close();
            }
            Node::Not(arg) => {
                self.open();
                self.push("NOT ");
                self.paren(arg, false, n, true);
                self.close();
            }
            _ => self.expr2(n),
        }
    }

    fn expr2(&mut self, n: &Node) {
        match n {
            Node::NullTest { arg, negated } => {
                self.open();
                self.paren(arg, true, n, true);
                self.push(if *negated { " IS NOT NULL" } else { " IS NULL" });
                self.close();
            }
            Node::BoolTest { arg, test } => {
                self.open();
                self.paren(arg, false, n, true);
                self.push(&format!(" {test}"));
                self.close();
            }
            Node::Distinct { left, right } => {
                self.open();
                self.paren(left, true, n, true);
                self.push(" IS DISTINCT FROM ");
                self.paren(right, true, n, false);
                self.close();
            }
            Node::ScalarArrayOp { op, any, left, right } => {
                self.open();
                self.paren(left, true, n, true);
                self.push(&format!(" {op} {} (", if *any { "ANY" } else { "ALL" }));
                self.paren(right, true, n, false);
                if let Node::SubLink { kind: SubLinkKind::Expr, ty, .. } = right.as_ref() {
                    self.push(&format!("::{}", format_type(ty, -1)));
                }
                self.push(")");
                self.close();
            }
            Node::Case { arg, whens, default, .. } => self.case(arg.as_deref(), whens, default),
            Node::Coalesce { args, .. } => {
                self.push("COALESCE(");
                self.list(args, true);
                self.push(")");
            }
            Node::MinMax { greatest, args, .. } => {
                self.push(if *greatest { "GREATEST(" } else { "LEAST(" });
                self.list(args, true);
                self.push(")");
            }
            Node::NullIf { left, right, .. } => {
                self.push("NULLIF(");
                self.expr(left, true);
                self.push(", ");
                self.expr(right, true);
                self.push(")");
            }
            Node::Array { elems, ty } => {
                self.push("ARRAY[");
                self.list(elems, true);
                self.push("]");
                if elems.is_empty() {
                    self.push(&format!("::{}", format_type(ty, -1)));
                }
            }
            _ => self.expr3(n),
        }
    }

    fn expr3(&mut self, n: &Node) {
        match n {
            Node::Row(items) => {
                self.push("ROW(");
                self.list(items, true);
                self.push(")");
            }
            Node::SubLink { kind, test, op, query, .. } => self.sublink(n, *kind, test.as_deref(), op, query),
            Node::SqlValue { keyword, precision, .. } => {
                self.push(keyword);
                if let Some(p) = precision {
                    self.push(&format!("({p})"));
                }
            }
            Node::Agg(a) => self.agg(a),
            Node::Subscript { arg, lower, upper, slice, .. } => {
                let parens = !matches!(arg.as_ref(), Node::Var { .. });
                if parens {
                    self.push("(");
                }
                self.expr(arg, true);
                if parens {
                    self.push(")");
                }
                self.push("[");
                if *slice {
                    if let Some(l) = lower {
                        self.expr(l, false);
                    }
                    self.push(":");
                }
                if let Some(u) = upper {
                    self.expr(u, false);
                }
                self.push("]");
            }
            Node::Collate { arg, collation } => {
                self.open();
                self.paren(arg, true, n, true);
                self.push(&format!(" COLLATE {}", quote_ident(collation)));
                self.close();
            }
            Node::Raw { text, .. } => self.push(text),
            _ => {}
        }
    }

    /// `get_coercion_expr`: `(arg)::type`, or `literal::type` for an undecorated constant.
    fn coercion(&mut self, arg: &Node, ty: &Type, typmod: i32, node: &Node) {
        match arg {
            Node::Const { ty: cty, typmod: -1, value } if cty == ty => {
                let s = self.const_text(cty, -1, value.as_deref(), -1);
                self.push(&s);
            }
            _ => {
                self.open();
                if hides_conversion(self.catalog, &arg.ty(), ty, typmod) {
                    let wrap = self.pretty && !is_simple(self.catalog, arg, node, true);
                    self.push(if wrap { "((" } else { "" });
                    self.expr(arg, false);
                    self.push(if wrap { "))" } else { "" });
                } else {
                    self.paren(arg, false, node, true);
                }
                self.close();
            }
        }
        self.push(&format!("::{}", format_type(ty, typmod)));
    }

    fn func(&mut self, node: &Node, name: &str, args: &[Node], syntax: Syntax, variadic: bool) {
        match (syntax, args) {
            (Syntax::Extract, [Node::Const { value: Some(field), .. }, src]) => {
                self.push(&format!("EXTRACT({} FROM ", quote_ident(field)));
                self.expr(src, false);
                self.push(")");
            }
            (Syntax::Position, [s, sub]) => {
                self.push("POSITION((");
                self.expr(sub, false);
                self.push(") IN (");
                self.expr(s, false);
                self.push("))");
            }
            (Syntax::Substring, [s, from, rest @ ..]) => {
                self.push("SUBSTRING(");
                self.expr(s, false);
                self.push(" FROM ");
                self.expr(from, false);
                if let [len] = rest {
                    self.push(" FOR ");
                    self.expr(len, false);
                }
                self.push(")");
            }
            (Syntax::Trim(how), [s, chars @ ..]) => {
                self.push(&format!("TRIM({how}"));
                if let [c] = chars {
                    self.push(" ");
                    self.expr(c, false);
                }
                self.push(" FROM ");
                self.expr(s, false);
                self.push(")");
            }
            (Syntax::Overlay, [s, placing, from, rest @ ..]) => {
                self.push("OVERLAY(");
                self.expr(s, false);
                self.push(" PLACING ");
                self.expr(placing, false);
                self.push(" FROM ");
                self.expr(from, false);
                if let [len] = rest {
                    self.push(" FOR ");
                    self.expr(len, false);
                }
                self.push(")");
            }
            (Syntax::AtTimeZone, [zone, ts]) => {
                self.push("(");
                self.paren(ts, false, node, true);
                self.push(" AT TIME ZONE ");
                self.paren(zone, false, node, false);
                self.push(")");
            }
            _ => {
                self.push(&format!("{}(", quote_ident(name)));
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    if variadic && i + 1 == args.len() {
                        self.push("VARIADIC ");
                    }
                    self.expr(a, true);
                }
                self.push(")");
            }
        }
    }

    fn case(&mut self, arg: Option<&Node>, whens: &[(Node, Node)], default: &Node) {
        self.keyword("CASE", 0, INDENT_VAR, 0);
        if let Some(a) = arg {
            self.push(" ");
            self.expr(a, true);
        }
        for (w, t) in whens {
            self.keyword("WHEN ", 0, 0, 0);
            self.expr(w, false);
            self.push(" THEN ");
            self.expr(t, true);
        }
        self.keyword("ELSE ", 0, 0, 0);
        self.expr(default, true);
        self.keyword("END", -INDENT_VAR, 0, 0);
    }

    fn sublink(&mut self, node: &Node, kind: SubLinkKind, test: Option<&Node>, op: &str, query: &Query) {
        self.push(if kind == SubLinkKind::Array { "ARRAY(" } else { "(" });
        if let Some(t) = test {
            self.paren(t, true, node, true);
        }
        let need_paren = match kind {
            SubLinkKind::Exists => {
                self.push("EXISTS ");
                true
            }
            SubLinkKind::Any if op == "=" => {
                self.push(" IN ");
                true
            }
            SubLinkKind::Any => {
                self.push(&format!(" {op} ANY "));
                true
            }
            SubLinkKind::All => {
                self.push(&format!(" {op} ALL "));
                true
            }
            SubLinkKind::Expr | SubLinkKind::Array => false,
        };
        if need_paren {
            self.push("(");
        }
        let indent = self.indent;
        self.query_def(query, None, false, indent);
        self.push(if need_paren { "))" } else { ")" });
    }

    fn agg(&mut self, a: &AggCall) {
        self.push(&format!("{}({}", quote_ident(&a.name), if a.distinct { "DISTINCT " } else { "" }));
        if !a.within_group.is_empty() {
            self.list(&a.args, true);
            self.push(") WITHIN GROUP (ORDER BY ");
            self.orderby(&a.within_group);
        } else {
            if a.star {
                self.push("*");
            } else {
                self.list(&a.args, true);
            }
            if !a.order_by.is_empty() {
                self.push(" ORDER BY ");
                self.orderby(&a.order_by);
            }
        }
        if let Some(f) = &a.filter {
            self.push(") FILTER (WHERE ");
            self.expr(f, false);
        }
        self.push(")");
        match &a.over {
            None => {}
            Some(Err(name)) => self.push(&format!(" OVER {}", quote_ident(name))),
            Some(Ok(spec)) => {
                self.push(" OVER ");
                self.window_spec(spec);
            }
        }
    }

    /// `get_rule_sortgroupclause`: constants are labelled; every key but a column is
    /// parenthesized in pretty mode, and a function-like one always (it would read as a call).
    fn sortgroup(&mut self, n: &Node) {
        match n {
            Node::Const { ty, typmod, value } => {
                let s = self.const_text(ty, *typmod, value.as_deref(), 1);
                self.push(&s);
            }
            Node::Var { .. } | Node::Raw { .. } => self.expr(n, false),
            _ => {
                let wrap = self.pretty
                    || matches!(n, Node::Func { .. } | Node::Agg(_))
                    || matches!(n, Node::Coerce { arg, ty, typmod, .. } if cast_is_call(self.catalog, &arg.ty(), ty, *typmod));
                if wrap {
                    self.push("(");
                }
                self.expr(n, true);
                if wrap {
                    self.push(")");
                }
            }
        }
    }

    /// `get_rule_orderby`.
    fn orderby(&mut self, items: &[Sort]) {
        for (i, s) in items.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.sortgroup(&s.expr);
            match (s.desc, s.nulls_first) {
                (false, Some(true)) => self.push(" NULLS FIRST"),
                (false, _) => {}
                (true, Some(false)) => self.push(" DESC NULLS LAST"),
                (true, _) => self.push(" DESC"),
            }
        }
    }

    fn window_spec(&mut self, w: &WinSpec) {
        self.push("(");
        let mut need_space = false;
        if let Some(base) = &w.base {
            self.push(&quote_ident(base));
            need_space = true;
        }
        if !w.partition_by.is_empty() && w.base.is_none() {
            if need_space {
                self.push(" ");
            }
            self.push("PARTITION BY ");
            for (i, p) in w.partition_by.iter().enumerate() {
                if i > 0 {
                    self.push(", ");
                }
                self.sortgroup(p);
            }
            need_space = true;
        }
        if !w.order_by.is_empty() {
            if need_space {
                self.push(" ");
            }
            self.push("ORDER BY ");
            self.orderby(&w.order_by);
            need_space = true;
        }
        if let Some(f) = &w.frame {
            if need_space {
                self.push(" ");
            }
            self.frame(f);
        }
        self.push(")");
    }

    fn frame(&mut self, f: &Frame) {
        self.push(match f.units {
            ir::FrameUnits::Rows => "ROWS ",
            ir::FrameUnits::Range => "RANGE ",
            ir::FrameUnits::Groups => "GROUPS ",
        });
        self.push("BETWEEN ");
        self.bound(&f.start);
        self.push("AND ");
        self.bound(&f.end);
        self.push(match f.exclude {
            ir::FrameExclude::NoOthers => "",
            ir::FrameExclude::CurrentRow => "EXCLUDE CURRENT ROW ",
            ir::FrameExclude::Group => "EXCLUDE GROUP ",
            ir::FrameExclude::Ties => "EXCLUDE TIES ",
        });
        self.buf.pop();
    }

    fn bound(&mut self, b: &Bound) {
        match b {
            Bound::UnboundedPreceding => self.push("UNBOUNDED PRECEDING "),
            Bound::UnboundedFollowing => self.push("UNBOUNDED FOLLOWING "),
            Bound::CurrentRow => self.push("CURRENT ROW "),
            Bound::Preceding(e) => {
                self.expr(e, false);
                self.push(" PRECEDING ");
            }
            Bound::Following(e) => {
                self.expr(e, false);
                self.push(" FOLLOWING ");
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Queries
    // -----------------------------------------------------------------------------------------

    /// `get_query_def`: prints `q` with its own indentation and qualification settings.
    pub fn query_def(&mut self, q: &Query, result_desc: Option<&[String]>, colnames_visible: bool, start_indent: i32) {
        let saved = (self.indent, self.varprefix);
        self.indent = start_indent;
        self.varprefix = q.varprefix;
        self.with_clause(q);
        match &q.body {
            Body::Select(s) => self.basic_select(s, result_desc, colnames_visible),
            Body::SetOp(tree) => self.setop(tree, result_desc, colnames_visible),
            Body::Values(rows) => {
                self.indent += INDENT_STD;
                self.push(" VALUES ");
                for (i, r) in rows.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.push("(");
                    for (j, n) in r.iter().enumerate() {
                        if j > 0 {
                            self.push(",");
                        }
                        self.expr(n, false);
                    }
                    self.push(")");
                }
            }
        }
        if !q.order_by.is_empty() {
            self.keyword(" ORDER BY ", -INDENT_STD, INDENT_STD, 1);
            self.orderby(&q.order_by);
        }
        if let Some(o) = &q.offset {
            self.keyword(" OFFSET ", -INDENT_STD, INDENT_STD, 0);
            self.expr(o, false);
        }
        if let Some(l) = &q.limit {
            self.keyword(" LIMIT ", -INDENT_STD, INDENT_STD, 0);
            self.expr(l, false);
        }
        (self.indent, self.varprefix) = saved;
    }

    fn with_clause(&mut self, q: &Query) {
        if q.ctes.is_empty() {
            return;
        }
        self.indent += INDENT_STD;
        self.push(" ");
        for (i, cte) in q.ctes.iter().enumerate() {
            self.push(if i > 0 {
                ", "
            } else if q.recursive {
                "WITH RECURSIVE "
            } else {
                "WITH "
            });
            self.push(&quote_ident(&cte.name));
            if !cte.colnames.is_empty() {
                let names: Vec<String> = cte.colnames.iter().map(|c| quote_ident(c)).collect();
                self.push(&format!("({})", names.join(", ")));
            }
            self.push(" AS ");
            match cte.materialized {
                Some(true) => self.push("MATERIALIZED "),
                Some(false) => self.push("NOT MATERIALIZED "),
                None => {}
            }
            self.push("(");
            self.keyword("", 0, 0, 0);
            let indent = self.indent;
            self.query_def(&cte.query, None, true, indent);
            self.keyword("", 0, 0, 0);
            self.push(")");
        }
        self.indent -= INDENT_STD;
        self.keyword("", 0, 0, 0);
    }

    fn basic_select(&mut self, s: &Select, result_desc: Option<&[String]>, colnames_visible: bool) {
        self.indent += INDENT_STD;
        self.push(" SELECT");
        match &s.distinct {
            DistinctKind::None => {}
            DistinctKind::All => self.push(" DISTINCT"),
            DistinctKind::On(exprs) => {
                self.push(" DISTINCT ON (");
                for (i, e) in exprs.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.sortgroup(e);
                }
                self.push(")");
            }
        }
        self.target_list(&s.targets, result_desc, colnames_visible);
        self.print_from_clause(&s.from);
        if let Some(w) = &s.selection {
            self.keyword(" WHERE ", -INDENT_STD, INDENT_STD, 1);
            self.expr(w, false);
        }
        if !s.group_by.is_empty() {
            self.keyword(" GROUP BY ", -INDENT_STD, INDENT_STD, 1);
            for (i, g) in s.group_by.iter().enumerate() {
                if i > 0 {
                    self.push(", ");
                }
                self.sortgroup(g);
            }
        }
        if let Some(h) = &s.having {
            self.keyword(" HAVING ", -INDENT_STD, INDENT_STD, 0);
            self.expr(h, false);
        }
        for (i, (name, spec)) in s.windows.iter().enumerate() {
            if i == 0 {
                self.keyword(" WINDOW ", -INDENT_STD, INDENT_STD, 1);
            } else {
                self.push(", ");
            }
            self.push(&format!("{} AS ", quote_ident(name)));
            self.window_spec(spec);
        }
    }

    /// `get_target_list`, including its line-wrapping rules (wrap column 0: one column per line).
    fn target_list(&mut self, targets: &[Target], result_desc: Option<&[String]>, colnames_visible: bool) {
        let mut sep = " ";
        for (i, t) in targets.iter().enumerate() {
            self.push(sep);
            sep = ", ";
            let item = self.capture(|p| {
                let attname = match &t.expr {
                    Node::Var { name, .. } => {
                        p.expr(&t.expr, false);
                        Some(name.as_str())
                    }
                    other => {
                        p.expr(other, true);
                        if colnames_visible { None } else { Some("?column?") }
                    }
                };
                let colname = result_desc.and_then(|d| d.get(i)).unwrap_or(&t.resname);
                if attname != Some(colname.as_str()) {
                    p.push(&format!(" AS {}", quote_ident(colname)));
                }
            });
            if item.starts_with('\n') {
                self.trim_trailing_spaces();
            } else if i > 0 {
                self.keyword("", -INDENT_STD, INDENT_STD, INDENT_VAR);
            }
            self.push(&item);
        }
    }

    fn print_from_clause(&mut self, from: &[FromItem]) {
        for (i, item) in from.iter().enumerate() {
            if i == 0 {
                self.keyword(" FROM ", -INDENT_STD, INDENT_STD, 2);
                self.print_from_item(item);
                continue;
            }
            self.push(", ");
            let text = self.capture(|p| p.print_from_item(item));
            if text.starts_with('\n') {
                self.trim_trailing_spaces();
            } else {
                self.keyword("", -INDENT_STD, INDENT_STD, INDENT_VAR);
            }
            self.push(&text);
        }
    }

    fn column_aliases(&mut self, names: &[String]) {
        if !names.is_empty() {
            let names: Vec<String> = names.iter().map(|c| quote_ident(c)).collect();
            self.push(&format!("({})", names.join(", ")));
        }
    }

    fn print_from_item(&mut self, item: &FromItem) {
        match item {
            FromItem::Rel { schema, relname, refname, print_alias, colaliases, only } => {
                if *only {
                    self.push("ONLY ");
                }
                if let Some(s) = schema {
                    self.push(&quote_ident(s));
                    self.push(".");
                }
                self.push(&quote_ident(relname));
                if *print_alias || !colaliases.is_empty() {
                    self.push(&format!(" {}", quote_ident(refname)));
                }
                self.column_aliases(colaliases);
            }
            FromItem::Sub { query, refname, colaliases, lateral } => {
                if *lateral {
                    self.push("LATERAL ");
                }
                self.push("(");
                let indent = self.indent;
                self.query_def(query, None, true, indent);
                self.push(&format!(") {}", quote_ident(refname)));
                self.column_aliases(colaliases);
            }
            FromItem::Func { call, refname, colnames, lateral, ordinality } => {
                if *lateral {
                    self.push("LATERAL ");
                }
                self.expr(call, true);
                if *ordinality {
                    self.push(" WITH ORDINALITY");
                }
                self.push(&format!(" {}", quote_ident(refname)));
                self.column_aliases(colnames);
            }
            FromItem::Join { left, right, kind, on, using, using_alias, alias } => {
                let paren_join = !self.pretty || alias.is_some();
                let paren_right = self.pretty && matches!(right.as_ref(), FromItem::Join { alias: None, .. });
                if paren_join {
                    self.push("(");
                }
                self.print_from_item(left);
                let kw = match kind {
                    ir::JoinKind::Inner => " JOIN ",
                    ir::JoinKind::Cross => " CROSS JOIN ",
                    ir::JoinKind::Left => " LEFT JOIN ",
                    ir::JoinKind::Right => " RIGHT JOIN ",
                    ir::JoinKind::Full => " FULL JOIN ",
                };
                self.keyword(kw, -INDENT_STD, INDENT_STD, INDENT_JOIN);
                if paren_right {
                    self.push("(");
                }
                self.print_from_item(right);
                if paren_right {
                    self.push(")");
                }
                if !using.is_empty() {
                    let names: Vec<String> = using.iter().map(|c| quote_ident(c)).collect();
                    self.push(&format!(" USING ({})", names.join(", ")));
                    if let Some(a) = using_alias {
                        self.push(&format!(" AS {}", quote_ident(a)));
                    }
                } else if let Some(on) = on {
                    self.push(" ON ");
                    self.open();
                    self.expr(on, false);
                    self.close();
                } else if *kind != ir::JoinKind::Cross && *kind != ir::JoinKind::Inner {
                    self.push(" ON TRUE");
                }
                if paren_join {
                    self.push(")");
                }
                if let Some((name, cols)) = alias {
                    self.push(" ");
                    self.push(&quote_ident(name));
                    if !cols.is_empty() {
                        let names: Vec<String> = cols.iter().map(|c| quote_ident(c)).collect();
                        self.push(&format!("({})", names.join(", ")));
                    }
                }
            }
        }
    }

    /// `get_setop_query`.
    fn setop(&mut self, tree: &SetTree, result_desc: Option<&[String]>, colnames_visible: bool) {
        match tree {
            SetTree::Leaf(q) => {
                let paren = q.needs_parens_as_leaf();
                if paren {
                    self.push("(");
                }
                let indent = self.indent;
                self.query_def(q, result_desc, colnames_visible, indent);
                if paren {
                    self.push(")");
                }
            }
            SetTree::Op { op, all, left, right } => {
                let need_paren = matches!(left.as_ref(), SetTree::Op { op: lop, all: lall, .. } if lop != op || lall != all);
                let sub = if need_paren {
                    self.push("(");
                    self.keyword("", INDENT_STD, 0, 0);
                    INDENT_STD
                } else {
                    0
                };
                self.setop(left, result_desc, colnames_visible);
                if need_paren {
                    self.keyword(") ", -sub, 0, 0);
                } else {
                    self.keyword("", -sub, 0, 0);
                }
                self.push(match op {
                    ir::SetOperator::Union => "UNION ",
                    ir::SetOperator::Intersect => "INTERSECT ",
                    ir::SetOperator::Except => "EXCEPT ",
                });
                if *all {
                    self.push("ALL ");
                }
                let right_paren = matches!(right.as_ref(), SetTree::Op { .. });
                let sub = if right_paren {
                    self.push("(");
                    INDENT_STD
                } else {
                    0
                };
                self.keyword("", sub, 0, 0);
                self.setop(right, result_desc, false);
                self.indent -= sub;
                if right_paren {
                    self.keyword(")", 0, 0, 0);
                }
            }
        }
    }
}
