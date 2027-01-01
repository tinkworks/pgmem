//! The `Filter` EXPLAIN shows for a scan of one table: the WHERE clause after the planner's
//! simplifications (`eval_const_expressions`, `canonicalize_qual`, equivalence classes, NOT
//! NULL columns, `order_qual_clauses`), printed by ruleutils.
//!
//! Every step returns `None` for an expression whose planned form is not known here (a
//! function that may be folded or inlined, a subquery, a cast between other types): EXPLAIN
//! then shows no plan rather than one PostgreSQL would not print.

use super::node::{Analyzer, Level, Node, Rte, ScopeCol, make_op};
use super::print::{expr_text, plan_text};
use super::refute::{Exprs, refutes};
use crate::bind::collate::Collation;
use crate::collation::Linguistic;
use pgmem_catalog::{Catalog, ColumnDef, ConstraintKind, TableDef};
use pgmem_ir as ir;
use pgmem_types::{Type, Value, compare_values, text};
use std::cell::OnceCell;
use std::cmp::Ordering;

/// `MIN_ARRAY_SIZE_FOR_HASHED_SAOP`: a longer constant list is probed by hash.
const HASHED_ARRAY: usize = 9;

/// Built-in immutable functions of `procost` 1 that are neither inlined nor simplified.
const PLAIN_FUNCTIONS: [&str; 6] = ["lower", "upper", "length", "char_length", "abs", "btrim"];

/// Built-in functions without arguments that keep one value while the statement runs.
const CLOCK_FUNCTIONS: [&str; 3] = ["now", "transaction_timestamp", "statement_timestamp"];

/// The parameters of the statement: their types and, in a custom plan, their values.
#[derive(Clone, Copy)]
pub(crate) struct Params<'a> {
    pub types: &'a [Type],
    pub values: Option<&'a [Value]>,
}

/// The simplified WHERE clause.
#[derive(Clone)]
pub(crate) enum Quals {
    /// No row satisfies it (`One-Time Filter: false`).
    Never,
    /// Its conjuncts, in the order the scan checks them.
    All(Vec<Qual>),
}

/// One conjunct.
#[derive(Clone)]
pub(crate) struct Qual(Node);

/// The analysis of expressions on `table` read as `qualifier`.
pub(super) fn analyzer<'a>(catalog: &'a Catalog, table: &TableDef, qualifier: &str, params: Params) -> Analyzer<'a> {
    let cols: Vec<ScopeCol> = table.live_columns().map(|(_, c)| ScopeCol::new(&c.name, c.ty.clone(), c.typmod)).collect();
    let rte = Rte {
        qualifier: qualifier.to_owned(),
        refname: qualifier.to_owned(),
        cols,
        row_type: super::table_row_type(table),
        is_value: false,
    };
    Analyzer {
        catalog,
        levels: vec![Level { rtes: vec![rte], names: vec![qualifier.to_owned()], ..Level::default() }],
        display_path: None,
        function_path: None,
        root: None,
        function_items: OnceCell::new(),
        param_types: params.types.to_vec(),
        arguments: None,
        keep_unknown: None,
    }
}

impl Quals {
    /// The simplified `selection` on `table` read as `qualifier`.
    pub(crate) fn new(catalog: &Catalog, table: &TableDef, qualifier: &str, selection: Option<&ir::Expr>, params: Params) -> Option<Quals> {
        let Some(selection) = selection else { return Some(Quals::All(Vec::new())) };
        let mut analyzer = analyzer(catalog, table, qualifier, params);
        let planner = Planner { catalog, values: params.values };
        let clause = planner.canonical(planner.clause(analyzer.boolean(selection), false)?);
        let quals = match clause {
            Node::And(items) => items,
            other => match truth(&other) {
                Some(true) => Vec::new(),
                Some(false) => return Some(Quals::Never),
                None => vec![other],
            },
        };
        planner.classes(quals)?.on(table)
    }

    /// The quals on `table`, a partition: what its NOT NULL columns decide is left out.
    pub(crate) fn on(&self, table: &TableDef) -> Option<Quals> {
        let Quals::All(quals) = self else { return Some(Quals::Never) };
        let mut kept = Vec::new();
        for q in quals {
            match null_test(&q.0, table) {
                Some(true) => {}
                Some(false) => return Some(Quals::Never),
                None => kept.push((cost(&q.0)?, q.clone())),
            }
        }
        // `order_qual_clauses`: cheapest first, else as they come.
        kept.sort_by(|a, b| a.0.total_cmp(&b.0));
        Some(Quals::All(kept.into_iter().map(|(_, q)| q).collect()))
    }

    /// The quals on `table`, a partition the planner reads as one: it is left out as well when
    /// they contradict each other or its NOT NULL columns
    /// (`relation_excluded_by_constraints`). `None` when a CHECK constraint could decide.
    pub(crate) fn on_partition(&self, catalog: &Catalog, table: &TableDef) -> Option<Quals> {
        let own = self.on(table)?;
        let Quals::All(quals) = &own else { return Some(own) };
        let checks = table.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::Check { .. }));
        if checks && !quals.is_empty() {
            return None;
        }
        let text = |n: &Node| identity(catalog, n);
        let ordered = |n: &Node, ty: &Type, v: Value| match Linguistic::of(collation_of(n, table), ty) {
            Some(order) => order.key(&v),
            None => v,
        };
        let exprs = Exprs { text: &text, ordered: &ordered };
        // Conditions that are not immutable prove nothing (`contain_mutable_functions`).
        let all = Node::And(quals.iter().filter(|q| !mutable(&q.0)).map(|q| q.0.clone()).collect());
        let not_null = |c: &ColumnDef| Node::NullTest {
            arg: Box::new(Node::Var { refname: String::new(), name: c.name.clone(), ty: c.ty.clone(), typmod: c.typmod }),
            negated: true,
            whole: false,
        };
        let columns = table.live_columns().filter(|(_, c)| c.not_null && c.not_null_validated).map(|(_, c)| not_null(c)).collect();
        let excluded = refutes(&all, &all, &exprs) || refutes(&Node::And(columns), &all, &exprs);
        Some(if excluded { Quals::Never } else { own })
    }

    /// The text of `Filter`, its columns with the name `scan`, if any; `None` without conditions.
    pub(crate) fn text(&self, catalog: &Catalog, scan: Option<&str>) -> Option<String> {
        let text = |n: &Node| plan_text(catalog, n, scan, false);
        match self {
            Quals::Never => None,
            Quals::All(quals) => match quals.as_slice() {
                [] => None,
                [Qual(n)] => Some(text(n)),
                many => Some(text(&Node::And(many.iter().map(|q| q.0.clone()).collect()))),
            },
        }
    }

    /// Whether a condition names the column.
    pub(crate) fn mention(&self, column: &str) -> bool {
        matches!(self, Quals::All(quals) if quals.iter().any(|q| mentions(&q.0, column)))
    }

    /// Whether there is no condition.
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Quals::All(quals) if quals.is_empty())
    }

    /// Whether the conditions leave the column one value, by `column = constant`: sorting by it
    /// does nothing (`pathkey_is_redundant`). `None` when it is not known, as with another column
    /// it is equal to, which may stand for it.
    pub(crate) fn pinned(&self, column: &str) -> Option<bool> {
        let Quals::All(quals) = self else { return None };
        fn is_column(n: &Node, column: &str) -> bool {
            match n {
                Node::Var { name, .. } => name == column,
                Node::Coerce { arg, ty, .. } => relabels(&arg.ty(), ty) && is_column(arg, column),
                _ => false,
            }
        }
        let mut pinned = false;
        for q in quals {
            let Node::Op { op, left: Some(left), right, .. } = &q.0 else { continue };
            let other = match (is_column(left, column), is_column(right, column)) {
                _ if op != "=" => continue,
                (false, false) => continue,
                (true, _) => right,
                (_, true) => left,
            };
            if !is_constant(other) {
                return None;
            }
            pinned = true;
        }
        Some(pinned)
    }

    /// Whether a condition is an `=`, or was one before the conditions were found to contradict
    /// each other, which is not known any more.
    pub(crate) fn equates(&self) -> bool {
        match self {
            Quals::Never => true,
            Quals::All(quals) => quals.iter().any(|q| matches!(&q.0, Node::Op { op, .. } if op == "=")),
        }
    }

    /// Whether a condition is an OR.
    pub(crate) fn alternatives(&self) -> bool {
        matches!(self, Quals::All(quals) if quals.iter().any(|q| matches!(q.0, Node::Or(_))))
    }

    /// Whether a condition is not immutable, so that PostgreSQL prunes by it when the plan starts.
    pub(crate) fn mutable(&self) -> bool {
        matches!(self, Quals::All(quals) if quals.iter().any(|q| mutable(&q.0)))
    }

    /// Whether a condition that is not immutable compares a column itself with a value of no
    /// column, the only kind PostgreSQL may prune by when the plan starts
    /// (`match_clause_to_partition_key`).
    pub(crate) fn prunes_at_start(&self) -> bool {
        fn found(n: &Node) -> bool {
            let compares = |a: &Node, b: &Node| is_column(a) && !b.has_vars();
            match n {
                Node::Op { left: Some(l), right: r, .. } => (compares(l, r) || compares(r, l)) && mutable(n),
                Node::ScalarArrayOp { left, right, .. } => compares(left, right) && mutable(n),
                Node::And(items) | Node::Or(items) => items.iter().any(found),
                Node::Not(n) => found(n),
                _ => false,
            }
        }
        fn is_column(n: &Node) -> bool {
            match n {
                Node::Var { .. } => true,
                Node::Coerce { arg, ty, .. } => relabels(&arg.ty(), ty) && is_column(arg),
                _ => false,
            }
        }
        matches!(self, Quals::All(quals) if quals.iter().any(|q| found(&q.0)))
    }

    /// Whether the constants compared with the column are ones pruning takes: integers that
    /// are values of an integer column's type; for a date or timestamp column, dates and
    /// timestamps (in an array, those of its type, or dates for a timestamp).
    pub(crate) fn fit(&self, column: &str, ty: &Type) -> bool {
        if matches!(ty, Type::Date | Type::Timestamp | Type::Timestamptz) {
            return matches!(self, Quals::All(quals) if quals.iter().all(|q| same_time_type(&q.0, column, ty)));
        }
        fn fits(n: &Node, ty: &Type) -> bool {
            let all = |items: &[Node]| items.iter().all(|n| fits(n, ty));
            match n {
                Node::Const { ty: t, value: Some(v), .. } if is_int(t) => text::decode(v, ty).is_ok(),
                Node::Const { ty: Type::Array(e), value: Some(v), .. } if is_int(e) => text::decode(v, &Type::array_of(ty.clone())).is_ok(),
                Node::Op { left, right, .. } => left.as_ref().is_none_or(|l| fits(l, ty)) && fits(right, ty),
                Node::ScalarArrayOp { right, .. } => fits(right, ty),
                Node::And(items) | Node::Or(items) => all(items),
                Node::Not(n) => fits(n, ty),
                _ => true,
            }
        }
        let Quals::All(quals) = self else { return true };
        !is_int(ty) || quals.iter().filter(|q| mentions(&q.0, column)).all(|q| fits(&q.0, ty))
    }

    /// Whether a condition compares with an array the plan has as a parameter: such a clause
    /// prunes nothing when the plan starts (`match_clause_to_partition_key`).
    pub(crate) fn array_param(&self) -> bool {
        fn found(n: &Node) -> bool {
            match n {
                Node::ScalarArrayOp { right, .. } => !matches!(**right, Node::Const { .. }),
                Node::And(items) | Node::Or(items) => items.iter().any(found),
                Node::Not(n) => found(n),
                _ => false,
            }
        }
        matches!(self, Quals::All(quals) if quals.iter().any(|q| found(&q.0)))
    }
}

/// Whether pruning takes what `n` compares the date or timestamp `column`, of type `ty`, with.
fn same_time_type(n: &Node, column: &str, ty: &Type) -> bool {
    let is_column = |n: &Node| matches!(n, Node::Var { name, .. } if name == column);
    let same = |other: &Type| other == ty || (ty, other) == (&Type::Timestamp, &Type::Date);
    match n {
        Node::Op { left: Some(l), right: r, .. } => (!is_column(l) || is_time(&r.ty())) && (!is_column(r) || is_time(&l.ty())),
        Node::ScalarArrayOp { left, right, .. } => !is_column(left) || matches!(right.ty(), Type::Array(e) if same(&e)),
        Node::And(items) | Node::Or(items) => items.iter().all(|n| same_time_type(n, column, ty)),
        Node::Not(n) => same_time_type(n, column, ty),
        _ => true,
    }
}

/// A text two expressions share only when they are equal: with the outermost coercion, which
/// `expr_text` hides when it is implicit.
fn identity(catalog: &Catalog, n: &Node) -> String {
    match n {
        Node::Coerce { arg, ty, .. } => format!("({})::{}", identity(catalog, arg), ty.name()),
        n => expr_text(catalog, n),
    }
}

/// The collation of an expression on `table`, from the columns it is made of. (A clause with a
/// `COLLATE` has no planned form here.)
fn collation_of(n: &Node, table: &TableDef) -> Collation {
    let all = |items: &[Node]| items.iter().map(|n| collation_of(n, table)).fold(Collation::None, Collation::merge);
    match n {
        Node::Var { name, .. } => table.column(name).map_or(Collation::None, |c| Collation::of_column(c.collation, &c.ty)),
        Node::Op { left, right, .. } => left.as_ref().map_or(Collation::None, |l| collation_of(l, table)).merge(collation_of(right, table)),
        Node::Coerce { arg, .. } => collation_of(arg, table),
        Node::Func { args, .. } | Node::Coalesce { args, .. } => all(args),
        _ => Collation::None,
    }
}

fn mentions(n: &Node, column: &str) -> bool {
    let any = |items: &[Node]| items.iter().any(|n| mentions(n, column));
    match n {
        Node::Var { name, .. } => name == column,
        Node::Op { left, right, .. } => left.as_ref().is_some_and(|l| mentions(l, column)) || mentions(right, column),
        Node::Distinct { left, right } | Node::ScalarArrayOp { left, right, .. } => mentions(left, column) || mentions(right, column),
        Node::Coerce { arg, .. } | Node::Not(arg) | Node::NullTest { arg, .. } | Node::BoolTest { arg, .. } => mentions(arg, column),
        Node::Func { args, .. } | Node::And(args) | Node::Or(args) | Node::Coalesce { args, .. } => any(args),
        _ => false,
    }
}

/// `restriction_is_always_true` / `restriction_is_always_false`: an `IS [NOT] NULL` that the
/// table's NOT NULL columns decide, also as the arguments of an OR.
fn null_test(n: &Node, table: &TableDef) -> Option<bool> {
    match n {
        Node::NullTest { arg, negated, whole: false } => match &**arg {
            Node::Var { name, .. } if table.column(name).is_some_and(|c| c.not_null && c.not_null_validated) => Some(*negated),
            _ => None,
        },
        Node::Or(items) => {
            let known: Vec<_> = items.iter().map(|n| null_test(n, table)).collect();
            if known.contains(&Some(true)) { Some(true) } else { known.iter().all(|k| *k == Some(false)).then_some(false) }
        }
        _ => None,
    }
}

fn boolean(b: bool) -> Node {
    Node::Const { ty: Type::Bool, typmod: -1, value: Some(if b { "t" } else { "f" }.into()) }
}

fn null(ty: Type) -> Node {
    Node::Const { ty, typmod: -1, value: None }
}

fn is_null(n: &Node) -> bool {
    matches!(n, Node::Const { value: None, .. })
}

/// The truth of a constant condition; in a WHERE clause NULL is as good as false.
fn truth(n: &Node) -> Option<bool> {
    match n {
        Node::Const { value, .. } => Some(matches!(value.as_deref(), Some("t" | "true"))),
        _ => None,
    }
}

/// `negate_clause` for a condition that is no AND, OR or NOT.
fn negate(n: Node) -> Node {
    match n {
        Node::Op { op, left: Some(left), right, ty } => match negator(&op) {
            Some(op) => Node::Op { op: op.into(), left: Some(left), right, ty },
            None => Node::Not(Box::new(Node::Op { op, left: Some(left), right, ty })),
        },
        Node::ScalarArrayOp { op, any, left, right } => match negator(&op) {
            Some(op) => Node::ScalarArrayOp { op: op.into(), any: !any, left, right },
            None => Node::Not(Box::new(Node::ScalarArrayOp { op, any, left, right })),
        },
        Node::NullTest { arg, negated, whole } => Node::NullTest { arg, negated: !negated, whole },
        Node::BoolTest { arg, test } => {
            let test = match test {
                "IS TRUE" => "IS NOT TRUE",
                "IS NOT TRUE" => "IS TRUE",
                "IS FALSE" => "IS NOT FALSE",
                "IS NOT FALSE" => "IS FALSE",
                "IS UNKNOWN" => "IS NOT UNKNOWN",
                _ => "IS UNKNOWN",
            };
            Node::BoolTest { arg, test }
        }
        Node::Not(n) => *n,
        n => Node::Not(Box::new(n)),
    }
}

/// A comparison's or pattern match's negator.
pub(super) fn negator(op: &str) -> Option<&'static str> {
    Some(match op {
        "=" => "<>",
        "<>" => "=",
        "<" => ">=",
        "<=" => ">",
        ">" => "<=",
        ">=" => "<",
        "~~" => "!~~",
        "!~~" => "~~",
        "~~*" => "!~~*",
        "!~~*" => "~~*",
        "~" => "!~",
        "!~" => "~",
        "~*" => "!~*",
        "!~*" => "~*",
        _ => return None,
    })
}

fn is_int(ty: &Type) -> bool {
    matches!(ty, Type::Int2 | Type::Int4 | Type::Int8)
}

fn is_number(ty: &Type) -> bool {
    is_int(ty) || matches!(ty, Type::Numeric | Type::Float4 | Type::Float8)
}

fn is_time(ty: &Type) -> bool {
    matches!(ty, Type::Date | Type::Timestamp | Type::Timestamptz)
}

/// Whether one of two date or time types is a timestamptz and the other is not: converting or
/// comparing them depends on the time zone.
fn zoned(a: &Type, b: &Type) -> bool {
    is_time(a) && is_time(b) && (*a == Type::Timestamptz) != (*b == Type::Timestamptz)
}

/// `contain_mutable_functions`, for the nodes the planner's steps here let through.
fn mutable(n: &Node) -> bool {
    let any = |items: &[Node]| items.iter().any(mutable);
    match n {
        Node::SqlValue { .. } => true,
        Node::Op { left, right, .. } => {
            let stable = |l: &Node| {
                let (l, r) = (l.ty(), right.ty());
                zoned(&l, &r) || (l, r) == (Type::Timestamptz, Type::Interval)
            };
            left.as_ref().is_some_and(|l| stable(l) || mutable(l)) || mutable(right)
        }
        Node::Distinct { left, right } => zoned(&left.ty(), &right.ty()) || mutable(left) || mutable(right),
        Node::ScalarArrayOp { left, right, .. } => {
            matches!(right.ty(), Type::Array(e) if zoned(&left.ty(), &e)) || mutable(left) || mutable(right)
        }
        Node::Coerce { arg, ty, .. } => zoned(&arg.ty(), ty) || mutable(arg),
        Node::Func { name, args, .. } => {
            let truncates = || name == "date_trunc" && args.iter().any(|a| a.ty() == Type::Timestamptz);
            CLOCK_FUNCTIONS.contains(&name.as_str()) || truncates() || any(args)
        }
        Node::Not(arg) | Node::NullTest { arg, .. } | Node::BoolTest { arg, .. } => mutable(arg),
        Node::And(items) | Node::Or(items) | Node::Coalesce { args: items, .. } => any(items),
        _ => false,
    }
}

/// Types coerced to each other without a function (`RelabelType`).
fn relabels(from: &Type, to: &Type) -> bool {
    match (from, to) {
        (Type::Array(a), Type::Array(b)) => relabels(a, b),
        (a, b) => matches!((a, b), (Type::Text | Type::Varchar, Type::Text | Type::Varchar)),
    }
}

/// The function calls a cast makes for each row; `None` for a cast not modelled.
fn cast_cost(from: &Type, to: &Type) -> Option<f64> {
    if relabels(from, to) {
        Some(0.0)
    } else if is_number(from) && is_number(to) || is_time(from) && is_time(to) {
        Some(1.0)
    } else {
        None
    }
}

/// `cpu_operator_cost`.
const CALL: f64 = 0.0025;

/// `cost_qual_eval`: the cost of checking the condition `n` for a row. Conditions of one cost keep
/// their order, so the sums are made in PostgreSQL's order, for the same rounding: each condition
/// of an AND or OR has a sum of its own (`RestrictInfo`).
fn cost(n: &Node) -> Option<f64> {
    let mut total = 0.0;
    match n {
        Node::And(items) | Node::Or(items) => conditions(items, &mut total)?,
        n => add_cost(n, &mut total)?,
    }
    Some(total)
}

fn conditions(items: &[Node], total: &mut f64) -> Option<()> {
    items.iter().try_for_each(|n| match n {
        Node::And(inner) => conditions(inner, total),
        n => {
            *total += cost(n)?;
            Some(())
        }
    })
}

/// `cost_qual_eval_walker`: a node, then its arguments.
fn add_cost(n: &Node, total: &mut f64) -> Option<()> {
    let args: Vec<&Node> = match n {
        Node::Const { .. } | Node::Var { .. } | Node::Param { .. } => return Some(()),
        Node::SqlValue { .. } => {
            *total += CALL;
            return Some(());
        }
        Node::Op { left, right, .. } => {
            *total += CALL;
            left.iter().chain([right]).map(|n| &**n).collect()
        }
        Node::Distinct { left, right } => {
            *total += CALL;
            vec![left, right]
        }
        Node::Func { args, .. } => {
            *total += CALL;
            args.iter().collect()
        }
        Node::Coerce { arg, ty, .. } => {
            *total += cast_cost(&arg.ty(), ty)? * CALL;
            vec![arg]
        }
        Node::And(items) | Node::Or(items) | Node::Coalesce { args: items, .. } => items.iter().collect(),
        Node::Not(arg) | Node::NullTest { arg, .. } | Node::BoolTest { arg, .. } => vec![arg],
        Node::ScalarArrayOp { op, any, left, right } => {
            let elements = match &**right {
                Node::Const { ty, value: Some(v), .. } => match text::decode(v, ty).ok()? {
                    Value::Array(items) | Value::BoundedArray(_, items) => items.len(),
                    _ => return None,
                },
                // `estimate_array_length` of an array not known.
                _ => 10,
            };
            let hashed = elements >= HASHED_ARRAY && matches!(**right, Node::Const { .. }) && op == if *any { "=" } else { "<>" };
            *total += if hashed { CALL + CALL } else { CALL * f64::from(u32::try_from(elements).ok()?) * 0.5 };
            vec![left]
        }
        _ => return None,
    };
    args.into_iter().try_for_each(|n| add_cost(n, total))
}

/// Types whose `=` is mergejoinable, and whether one value has one text (`5.0` and `5` are
/// one numeric).
fn class_type(ty: &Type) -> Option<bool> {
    match ty {
        Type::Int2 | Type::Int4 | Type::Int8 | Type::Text | Type::Bool | Type::Date | Type::Uuid => Some(true),
        Type::Numeric | Type::Float4 | Type::Float8 | Type::Bpchar | Type::Timestamp | Type::Timestamptz | Type::Time => Some(false),
        _ => None,
    }
}

/// An equivalence class: its members in order, each with its text.
struct Class {
    members: Vec<(String, Node)>,
    /// The clause it came from, while there is only one.
    source: Option<Node>,
}

/// One value for the whole scan (`em_is_const`).
fn is_constant(n: &Node) -> bool {
    !n.has_vars()
}

pub(super) struct Planner<'a> {
    pub catalog: &'a Catalog,
    pub values: Option<&'a [Value]>,
}

impl Planner<'_> {
    fn text(&self, n: &Node) -> String {
        identity(self.catalog, n)
    }

    /// A condition (negated when `neg`) as `eval_const_expressions` leaves it: `NOT` pushed in, constants folded, nested ANDs and ORs flattened.
    fn clause(&self, n: Node, neg: bool) -> Option<Node> {
        if super::out_of_stack() {
            return None;
        }
        match n {
            Node::And(items) => self.combine(items, !neg, neg),
            Node::Or(items) => self.combine(items, neg, neg),
            Node::Not(n) => self.clause(*n, !neg),
            n => {
                let n = self.scalar(n)?;
                Some(match truth(&n) {
                    Some(_) if is_null(&n) => boolean(false),
                    Some(b) => boolean(b != neg),
                    None if neg => negate(n),
                    None => n,
                })
            }
        }
    }

    fn combine(&self, items: Vec<Node>, and: bool, neg: bool) -> Option<Node> {
        let mut out = Vec::new();
        let mut decided = false;
        for n in items {
            match self.clause(n, neg)? {
                Node::And(inner) if and => out.extend(inner),
                Node::Or(inner) if !and => out.extend(inner),
                n => match truth(&n) {
                    // False decides an AND, true an OR; the other changes nothing.
                    Some(b) => decided |= b != and,
                    None => out.push(n),
                },
            }
        }
        if decided || out.is_empty() {
            return Some(boolean(decided != and));
        }
        if out.len() == 1 {
            return out.pop();
        }
        Some(if and { Node::And(out) } else { Node::Or(out) })
    }

    /// `find_duplicate_ors`, from the innermost AND and OR out.
    fn canonical(&self, n: Node) -> Node {
        let (items, and) = match n {
            Node::And(items) => (items, true),
            Node::Or(items) => (items, false),
            n => return n,
        };
        let mut out = Vec::new();
        for n in items {
            match self.canonical(n) {
                Node::And(inner) if and => out.extend(inner),
                Node::Or(inner) if !and => out.extend(inner),
                n => out.push(n),
            }
        }
        if and { Node::And(out) } else { self.common(out) }
    }

    /// `process_duplicate_ors`: conditions every argument of an OR has are taken out of it.
    fn common(&self, items: Vec<Node>) -> Node {
        let arms: Vec<Vec<(String, Node)>> = items
            .iter()
            .map(|n| {
                let list = if let Node::And(list) = n { list.as_slice() } else { std::slice::from_ref(n) };
                list.iter().map(|n| (self.text(n), n.clone())).collect()
            })
            .collect();
        let mut shared: Vec<(String, Node)> = Vec::new();
        for (key, n) in arms.iter().min_by_key(|a| a.len()).into_iter().flatten() {
            if !shared.iter().any(|(k, _)| k == key) && arms.iter().all(|a| a.iter().any(|(k, _)| k == key)) {
                shared.push((key.clone(), n.clone()));
            }
        }
        if shared.is_empty() {
            return Node::Or(items);
        }
        let mut rest = Vec::new();
        for arm in arms {
            let mut left: Vec<Node> = arm.into_iter().filter(|(k, _)| !shared.iter().any(|(s, _)| s == k)).map(|(_, n)| n).collect();
            match left.len() {
                // This argument is no more than what they share.
                0 => {
                    rest.clear();
                    break;
                }
                1 => rest.append(&mut left),
                _ => rest.push(Node::And(left)),
            }
        }
        let mut out: Vec<Node> = shared.into_iter().map(|(_, n)| n).collect();
        if !rest.is_empty() {
            out.push(Node::Or(rest));
        }
        if out.len() == 1 { out.remove(0) } else { Node::And(out) }
    }

    /// An expression below the ANDs and ORs with its constants folded.
    pub fn scalar(&self, n: Node) -> Option<Node> {
        let boxed = |n: Box<Node>| self.scalar(*n).map(Box::new);
        match n {
            Node::Const { ref ty, .. } => (*ty != Type::Unknown).then_some(n),
            Node::Var { ref ty, ref name, .. } => (*ty != Type::Unknown && ty.base() == *ty && name != super::WHOLE_ROW).then_some(n),
            Node::Param { n, ty } => {
                if ty == Type::Unknown {
                    return None;
                }
                let Some(values) = self.values else { return Some(Node::Param { n, ty }) };
                let value = values.get(n.checked_sub(1)?)?;
                let value = if value.is_null() { None } else { Some(text::encode(value, &ty).ok()?) };
                Some(Node::Const { ty, typmod: -1, value })
            }
            Node::Coerce { arg, ty, typmod, implicit } => {
                let arg = self.scalar(*arg)?;
                if typmod >= 0 {
                    return None;
                }
                cast_cost(&arg.ty(), &ty)?;
                if !zoned(&arg.ty(), &ty)
                    && let Node::Const { ty: from, value, .. } = &arg
                {
                    let value = match value {
                        Some(v) if !relabels(from, &ty) => {
                            let v = crate::cast::cast_value(text::decode(v, from).ok()?, &ty, -1).ok()?;
                            Some(text::encode(&v, &ty).ok()?)
                        }
                        v => v.clone(),
                    };
                    return Some(Node::Const { ty, typmod: -1, value });
                }
                Some(Node::Coerce { arg: Box::new(arg), ty, typmod, implicit })
            }
            Node::Op { op, left: Some(left), right, ty } => self.operator(op, self.scalar(*left)?, self.scalar(*right)?, ty),
            Node::Func { name, schema: None, user: None, args, ty, syntax, variadic: false }
                if PLAIN_FUNCTIONS.contains(&name.as_str()) =>
            {
                let args = args.into_iter().map(|a| self.scalar(a)).collect::<Option<Vec<_>>>()?;
                if args.iter().any(is_null) || !args.iter().any(Node::has_vars) {
                    return None;
                }
                Some(Node::Func { name, schema: None, user: None, args, ty, syntax, variadic: false })
            }
            Node::SqlValue { keyword: "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "LOCALTIMESTAMP", precision: None, .. } => Some(n),
            Node::Func { ref name, schema: None, user: None, ref args, .. }
                if args.is_empty() && CLOCK_FUNCTIONS.contains(&name.as_str()) =>
            {
                Some(n)
            }
            Node::Func { name, schema: None, user: None, args, ty, syntax, variadic: false }
                if args.len() == 2 && matches!(name.as_str(), "date_trunc" | "timezone") && is_time(&args[1].ty()) =>
            {
                let args = args.into_iter().map(|a| self.scalar(a)).collect::<Option<Vec<_>>>()?;
                // Of constants alone, one is folded and another is not.
                if args[0].ty() != Type::Text || args.iter().any(is_null) || matches!(args[1], Node::Const { .. }) {
                    return None;
                }
                Some(Node::Func { name, schema: None, user: None, args, ty, syntax, variadic: false })
            }
            Node::Coalesce { args, ty } => {
                let args = args.into_iter().map(|a| self.scalar(a)).collect::<Option<Vec<_>>>()?;
                let (last, first) = args.split_last()?;
                (!first.is_empty() && !is_null(last) && !first.iter().any(is_constant)).then_some(Node::Coalesce { args, ty })
            }
            Node::Agg(a) => super::plan_output::aggregate(self, *a),
            // Not planned, like the null test of a composite value below.
            Node::NullTest { whole: true, .. } => None,
            Node::NullTest { arg, negated, whole: false } => {
                let arg = boxed(arg)?;
                match &*arg {
                    Node::Const { value, .. } => Some(boolean(value.is_some() == negated)),
                    Node::Param { .. } => None,
                    n if matches!(n.ty(), Type::Composite(_) | Type::Record) => None,
                    _ => Some(Node::NullTest { arg, negated, whole: false }),
                }
            }
            Node::BoolTest { arg, test } => {
                let arg = boxed(arg)?;
                (!is_constant(&arg)).then_some(Node::BoolTest { arg, test })
            }
            Node::Distinct { left, right } => {
                let (left, right) = (boxed(left)?, boxed(right)?);
                (!is_null(&left) && !is_null(&right) && (left.has_vars() || right.has_vars())).then_some(Node::Distinct { left, right })
            }
            Node::ScalarArrayOp { op, any, left, right } => {
                let (left, right) = (boxed(left)?, boxed(right)?);
                if is_null(&right) {
                    return Some(null(Type::Bool));
                }
                left.has_vars().then_some(Node::ScalarArrayOp { op, any, left, right })
            }
            Node::Array { elems, ty } => {
                let stacked = elems.iter().any(|e| matches!(e.ty(), Type::Array(_)));
                let values = elems
                    .into_iter()
                    .map(|e| match self.scalar(e)? {
                        Node::Const { value: None, .. } => Some(Value::Null),
                        Node::Const { ty, value: Some(v), .. } => text::decode(&v, &ty).ok(),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                let array = if stacked { crate::eval::stack_arrays(values).ok()? } else { Value::Array(values) };
                let value = Some(text::encode(&array, &ty).ok()?);
                Some(Node::Const { ty, typmod: -1, value })
            }
            _ => None,
        }
    }

    fn operator(&self, op: String, left: Node, right: Node, ty: Type) -> Option<Node> {
        if is_null(&left) || is_null(&right) {
            // `||` of arrays is not strict.
            return (op != "||").then(|| null(ty));
        }
        if let (Node::Const { ty: lt, value: Some(l), .. }, Node::Const { ty: rt, value: Some(r), .. }) = (&left, &right) {
            return constant_operator(&op, (lt, l), (rt, r), ty);
        }
        if !left.has_vars() && !right.has_vars() && self.values.is_some() && !mutable(&left) && !mutable(&right) {
            return None;
        }
        // Functions in SQL, which the planner inlines: `interval + date` is `date + interval`.
        if op == "+" && is_time(&right.ty()) {
            return None;
        }
        // `simplify_boolean_equality`.
        if matches!(op.as_str(), "=" | "<>") && left.ty() == Type::Bool && right.ty() == Type::Bool {
            let (known, other) = match (truth(&left), truth(&right)) {
                (Some(b), _) => (b, right),
                (_, Some(b)) => (b, left),
                _ => return None,
            };
            return Some(if known == (op == "=") { other } else { negate(other) });
        }
        Some(Node::Op { op, left: Some(Box::new(left)), right: Box::new(right), ty })
    }

    /// The conjuncts as the scan gets them: those that make equivalence classes come after
    /// the others, one for each member with the class's constant.
    fn classes(&self, quals: Vec<Node>) -> Option<Quals> {
        let mut others = Vec::new();
        let mut classes: Vec<Class> = Vec::new();
        for q in quals {
            let (left, right) = match &q {
                Node::Op { op, left: Some(l), right: r, .. } if op == "=" => (&**l, &**r),
                // A condition on no column is checked once, above the scan.
                q if !q.has_vars() => return None,
                _ => {
                    others.push(q);
                    continue;
                }
            };
            if !q.has_vars() {
                return None;
            }
            let (lt, rt) = (left.ty(), right.ty());
            if lt != rt && !(is_int(&lt) && is_int(&rt)) && !(is_time(&lt) && is_time(&rt)) {
                return None;
            }
            class_type(&lt)?;
            let key = |n: &Node| if is_constant(n) { format!("{}::{}", self.text(n), n.ty().name()) } else { self.text(n) };
            let members = [(key(left), left.clone()), (key(right), right.clone())];
            // `x = x` becomes `x IS NOT NULL`, which PostgreSQL then prunes with.
            if members[0].0 == members[1].0 {
                return None;
            }
            let [l, r] = members.each_ref().map(|(k, _)| classes.iter().position(|c| c.members.iter().any(|(m, _)| m == k)));
            let [lm, rm] = members;
            match (l, r) {
                (None, None) => classes.push(Class { members: vec![lm, rm], source: Some(q) }),
                (Some(i), None) => {
                    classes[i].members.push(rm);
                    classes[i].source = None;
                }
                (None, Some(i)) => {
                    classes[i].members.push(lm);
                    classes[i].source = None;
                }
                (Some(i), Some(j)) if i == j => classes[i].source = None,
                (Some(i), Some(j)) => {
                    let merged = std::mem::take(&mut classes[j].members);
                    classes[i].members.extend(merged);
                    classes[i].source = None;
                    classes.remove(j);
                }
            }
        }
        for class in classes {
            let (constants, members): (Vec<_>, Vec<_>) = class.members.into_iter().map(|(_, n)| n).partition(is_constant);
            let lead = constants.iter().chain(&members).next()?.ty();
            match constants.as_slice() {
                _ if class.source.is_some() => others.extend(class.source),
                // Which operators compare the members then is not known here.
                _ if constants.iter().chain(&members).any(|n| is_time(&n.ty()) && n.ty() != lead) => return None,
                [] => others.extend(members.windows(2).map(|m| make_op("=", m[0].clone(), m[1].clone()))),
                [c] => others.extend(members.into_iter().map(|m| make_op("=", m, c.clone()))),
                // Two constants: a contradiction when they are two values of one type.
                [Node::Const { ty, .. }, rest @ ..] if class_type(ty)? => {
                    return rest.iter().all(|c| matches!(c, Node::Const { ty: t, .. } if t == ty)).then_some(Quals::Never);
                }
                _ => return None,
            }
        }
        Some(Quals::All(others.into_iter().map(Qual).collect()))
    }
}

/// An operator on two constants: integer `+`, `-`, `*`, and comparisons within a type.
fn constant_operator(op: &str, (lt, l): (&Type, &str), (rt, r): (&Type, &str), ty: Type) -> Option<Node> {
    if matches!(op, "+" | "-" | "*") && is_int(lt) && is_int(rt) {
        let (l, r) = (l.parse::<i64>().ok()?, r.parse::<i64>().ok()?);
        let n = match op {
            "+" => l.checked_add(r),
            "-" => l.checked_sub(r),
            _ => l.checked_mul(r),
        }?;
        let value = n.to_string();
        text::decode(&value, &ty).ok()?;
        return Some(Node::Const { ty, typmod: -1, value: Some(value) });
    }
    if lt != rt || class_type(lt).is_none() {
        return None;
    }
    let order = compare_values(&text::decode(l, lt).ok()?, &text::decode(r, rt).ok()?).ok()?;
    Some(boolean(match op {
        "=" => order == Ordering::Equal,
        "<>" => order != Ordering::Equal,
        // The order of strings depends on the collation.
        _ if matches!(lt, Type::Text | Type::Bpchar) => return None,
        "<" => order == Ordering::Less,
        "<=" => order != Ordering::Greater,
        ">" => order == Ordering::Greater,
        ">=" => order != Ordering::Less,
        _ => return None,
    }))
}
