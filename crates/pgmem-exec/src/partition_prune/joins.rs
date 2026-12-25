//! The conditions each table of a FROM list is pruned by, as PostgreSQL 18's planner gathers
//! a base relation's `baserestrictinfo` before it expands partitions
//! (`add_other_rels_to_query` runs after `query_planner` has done the following):
//!
//! - `reduce_outer_joins` (prepjointree.c): an outer join whose nullable side a strict
//!   condition above it rejects NULLs of becomes an inner join (`find_nonnullable_rels`).
//! - `distribute_qual_to_rels` (initsplan.c): a WHERE or inner join condition restricts the
//!   tables of its join domain; an outer join's ON condition restricts its nullable side when
//!   it names only that side, and is otherwise an outer-join clause. A condition from above
//!   an outer join never reaches its nullable side, and one without columns (after folding:
//!   `v > NULL` is NULL) restricts a table only when the query reads just that table.
//! - Equivalence classes (equivclass.c): `a = b` and `a = constant` in one join domain make a
//!   class, and each member gets `member = constant` (`generate_base_implied_equalities`).
//!   `reconsider_outer_join_clauses` carries a constant through an outer join's
//!   `outer = inner` clause to the nullable side, and through a `FULL JOIN`'s `l = r` to
//!   both sides when `COALESCE(l, r)` (in that order: a USING merged column of one type,
//!   nested ones too) equals a constant.
//!
//! Column references are resolved to tables (a bare name through USING merges, an alias to
//! the table it renames), so a condition reaches only the table it names.

use super::{Params, PruneHint};
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::{Type, Value};
use std::collections::BTreeSet;

/// The columns of a table by name, in order (None: unknown, as for a view).
pub(crate) type Columns<'a> = &'a dyn Fn(&ir::ObjectName) -> Option<Vec<(String, Type)>>;

struct Leaf {
    qualifier: String,
    /// (name as the query sees it, name in the table, type)
    cols: Vec<(String, String, Type)>,
    /// A table (not a subquery or function) whose partitions may be pruned.
    table: bool,
    domain: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Inner,
    /// The right side is nullable (a RIGHT JOIN has its sides swapped, as PostgreSQL does).
    Left,
    Full,
}

enum Node {
    Leaf(usize),
    Join {
        kind: Kind,
        /// The kind as written: merged USING columns are made from it, before any reduction.
        written: Kind,
        left: Box<Node>,
        right: Box<Node>,
        on: Vec<Expr>,
        using: Vec<String>,
        /// The `l = r` of each USING column, on the columns each side shows.
        using_eq: Vec<(Member, Member)>,
        alias: Option<String>,
        leaves: BTreeSet<usize>,
    },
}

#[derive(Clone, PartialEq, Debug)]
enum Member {
    Col(usize, String),
    Coalesce(Box<Member>, Box<Member>),
    /// A column coerced to another type by a function (`int8(t.k)`): no partition key, and
    /// in a class only with what equals it as written.
    Cast(Box<Member>, Type),
}

impl Member {
    fn leaves(&self, out: &mut BTreeSet<usize>) {
        match self {
            Member::Col(l, _) => {
                out.insert(*l);
            }
            Member::Coalesce(a, b) => {
                a.leaves(out);
                b.leaves(out);
            }
            Member::Cast(m, _) => m.leaves(out),
        }
    }

    /// The tables the member is NULL for when their columns are (a coercion is strict,
    /// `COALESCE` is not).
    fn strict_leaves(&self, out: &mut BTreeSet<usize>) {
        match self {
            Member::Col(l, _) => {
                out.insert(*l);
            }
            Member::Cast(m, _) => m.strict_leaves(out),
            Member::Coalesce(..) => {}
        }
    }
}

struct Pushed {
    e: Expr,
    domain: usize,
    /// The query reads one table only (a condition without columns restricts it).
    var_free: bool,
}

/// An equivalence class: members and constants (in the order the conditions name them).
struct Class {
    domain: usize,
    members: Vec<Member>,
    consts: Vec<Expr>,
}

struct Planner<'a> {
    columns: Columns<'a>,
    /// The constant folding, with the values bound for this execution (empty: none, or a
    /// generic plan).
    fold: super::steps::Fold<'a>,
    params: Params<'a>,
    leaves: Vec<Leaf>,
    domains: usize,
    pushed: Vec<Pushed>,
    classes: Vec<Class>,
    /// `outer = inner` clauses of left joins: (outer, inner, the inner side's domain, the
    /// join's domain).
    left_clauses: Vec<(Member, Member, usize, usize)>,
    /// `l = r` of full joins: (l, r, l's domain, r's domain, the join's domain).
    full_clauses: Vec<(Member, Member, usize, usize, usize)>,
}

fn node_leaves(n: &Node) -> BTreeSet<usize> {
    match n {
        Node::Leaf(l) => BTreeSet::from([*l]),
        Node::Join { leaves, .. } => leaves.clone(),
    }
}

/// The conjuncts of `e` with `NOT` pushed in (`negate_clause`) and `BETWEEN` split into its
/// two comparisons, as `eval_const_expressions` flattens them.
fn conjuncts(e: &Expr, neg: bool, out: &mut Vec<Expr>) {
    match e {
        Expr::And(a, b) if !neg => {
            conjuncts(a, neg, out);
            conjuncts(b, neg, out);
        }
        Expr::Or(a, b) if neg => {
            conjuncts(a, neg, out);
            conjuncts(b, neg, out);
        }
        Expr::Not(x) => conjuncts(x, !neg, out),
        Expr::Between { expr, low, high, negated, symmetric: false } if *negated == neg => {
            out.push(Expr::Binary { op: ">=".into(), left: expr.clone(), right: low.clone() });
            out.push(Expr::Binary { op: "<=".into(), left: expr.clone(), right: high.clone() });
        }
        e if neg => out.push(Expr::Not(Box::new(e.clone()))),
        e => out.push(e.clone()),
    }
}

/// A WHERE or ON condition as the planner has it before it distributes it
/// (`preprocess_expression` with `EXPRKIND_QUAL`): in a custom plan a parameter bound to NULL
/// is a NULL constant; `eval_const_expressions` pushes `NOT` in (`negate_clause`), with
/// `BETWEEN` the two comparisons the parser makes of it; and `canonicalize_qual`
/// (`find_duplicate_ors`) drops a NULL or false argument of an OR and makes an AND with one
/// false, through the AND/OR tree from the top (in a qual NULL is as good as false).
fn qual(e: &Expr, params: Params) -> Expr {
    canonical(&negated(e, false, params))
}

/// `e` (negated when `neg`) with `NOT` pushed in as `negate_clause` does.
fn negated(e: &Expr, neg: bool, params: Params) -> Expr {
    let both = |a: &Expr, b: &Expr, and: bool| {
        let (a, b) = (Box::new(negated(a, neg, params)), Box::new(negated(b, neg, params)));
        if and != neg { Expr::And(a, b) } else { Expr::Or(a, b) }
    };
    let cmp = |op: &str, l: &Expr, r: &Expr| Expr::Binary { op: op.into(), left: Box::new(l.clone()), right: Box::new(r.clone()) };
    match e {
        Expr::And(a, b) => both(a, b, true),
        Expr::Or(a, b) => both(a, b, false),
        Expr::Not(x) => negated(x, !neg, params),
        Expr::Between { expr, low, high, negated: not, symmetric: false } => {
            let (lo, hi) = (bound_nulls(low, params), bound_nulls(high, params));
            let between = Expr::And(Box::new(cmp(">=", expr, &lo)), Box::new(cmp("<=", expr, &hi)));
            let outside = Expr::Or(Box::new(cmp("<", expr, &lo)), Box::new(cmp(">", expr, &hi)));
            negated(if *not { &outside } else { &between }, neg, params)
        }
        Expr::Literal(Literal::Bool(b)) => Expr::Literal(Literal::Bool(*b != neg)),
        e => {
            let e = bound_nulls(e, params);
            if !neg {
                return e;
            }
            match e {
                Expr::Binary { op, left, right } if let Some(op) = negator(&op) => Expr::Binary { op: op.into(), left, right },
                Expr::IsNull { expr, negated: not } => Expr::IsNull { expr, negated: !not },
                Expr::InList { expr, list, negated: not } => Expr::InList { expr, list, negated: !not },
                Expr::AnyAll { left, op, right: ir::AnyAllRight::Array(a), all } if let Some(op) = negator(&op) => {
                    Expr::AnyAll { left, op: op.into(), right: ir::AnyAllRight::Array(a), all: !all }
                }
                e => Expr::Not(Box::new(e)),
            }
        }
    }
}

/// A comparison's negator (`<` is `>=` negated).
fn negator(op: &str) -> Option<&'static str> {
    Some(match op {
        "=" => "<>",
        "<>" | "!=" => "=",
        "<" => ">=",
        "<=" => ">",
        ">" => "<=",
        ">=" => "<",
        _ => return None,
    })
}

/// `e` with the parameters bound to NULL as NULL constants (a custom plan has every bound
/// value as a constant), of their type when it is a date or time one: that type decides how the
/// untyped literals beside it in a list or an array are read. Not inside `||`, whose
/// function the parameter's type decides.
fn bound_nulls(e: &Expr, params: Params) -> Expr {
    let mut e = e.clone();
    let mut concat = false;
    e.walk(&mut |x| concat |= matches!(x, Expr::Binary { op, .. } if op == "||"));
    if !concat {
        e.walk_mut(&mut |x| {
            if let Expr::Param(n) = x
                && let Some(i) = n.checked_sub(1)
                && params.values.get(i).is_some_and(Value::is_null)
            {
                let null = Expr::Literal(Literal::Null);
                *x = match params.types.get(i).map(Type::base) {
                    Some(ty @ (Type::Date | Type::Timestamp | Type::Timestamptz)) => {
                        Expr::Cast { expr: Box::new(null), ty: ir::TypeName::simple(ty.typname()) }
                    }
                    _ => null,
                };
            }
        });
    }
    e
}

/// `find_duplicate_ors` on constants: OR drops a NULL or false argument and is true with a
/// true one; AND drops a true argument and is false with a NULL or false one. The planner
/// has folded every argument before (`eval_const_expressions`), so one whose arithmetic may
/// fail (`11 * 2147483647`) is kept, for `steps` to fold it and fail as PostgreSQL does.
fn canonical(e: &Expr) -> Expr {
    let truth = |e: &Expr| match e {
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        // Arithmetic is folded for its errors (`11 * 2147483647`): such a clause stays.
        e if folds_to_null(e) && !arithmetic(e) => Some(false),
        _ => None,
    };
    match e {
        Expr::Or(a, b) => {
            let (a, b) = (canonical(a), canonical(b));
            match (truth(&a), truth(&b)) {
                (Some(true), _) if !arithmetic(&b) => Expr::Literal(Literal::Bool(true)),
                (_, Some(true)) if !arithmetic(&a) => Expr::Literal(Literal::Bool(true)),
                (Some(false), _) => b,
                (_, Some(false)) => a,
                _ => Expr::Or(Box::new(a), Box::new(b)),
            }
        }
        Expr::And(a, b) => {
            let (a, b) = (canonical(a), canonical(b));
            match (truth(&a), truth(&b)) {
                (Some(false), _) if !arithmetic(&b) => Expr::Literal(Literal::Bool(false)),
                (_, Some(false)) if !arithmetic(&a) => Expr::Literal(Literal::Bool(false)),
                (Some(true), _) => b,
                (_, Some(true)) => a,
                _ => Expr::And(Box::new(a), Box::new(b)),
            }
        }
        e => e.clone(),
    }
}

/// Whether `e` computes with `+`, `-` or `*`.
fn arithmetic(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| found |= matches!(x, Expr::Binary { op, .. } if matches!(op.as_str(), "+" | "-" | "*")));
    found
}

/// Whether `e` names no column once constants are folded: it has none, or a strict operator
/// gets a NULL constant (`v > NULL` folds to NULL).
fn var_free(e: &Expr) -> bool {
    let mut cols = false;
    e.walk(&mut |x| cols |= matches!(x, Expr::Column(_) | Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. }));
    !cols || folds_to_null(e)
}

/// Whether strict operators make `e` NULL whatever its columns hold.
pub(super) fn folds_to_null(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Null) => true,
        Expr::Binary { op, left, right } if op == "||" => {
            // `textcat` is strict, `array_cat` and `array_append` are not: only operands that
            // are no array and no column (whose type is not known here) fold.
            !maybe_array(e, &|_| None) && (folds_to_null(left) || folds_to_null(right))
        }
        Expr::Binary { op, left, right } if is_strict_op(op) => folds_to_null(left) || folds_to_null(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => folds_to_null(expr),
        Expr::InList { expr, list, .. } if list.len() == 1 => folds_to_null(expr) || folds_to_null(&list[0]),
        _ => false,
    }
}

/// Operators whose functions are strict whatever their operands' types (`||` depends on
/// them: `is_concat_strict`).
fn is_strict_op(op: &str) -> bool {
    matches!(op, "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=" | "+" | "-" | "*" | "/" | "%")
}

/// Whether `e` may be an array: an array constructor or cast, a parameter, a column of an
/// array type (`column_type`; None: unknown, taken as one), or `||` of one.
fn maybe_array(e: &Expr, column_type: &dyn Fn(&[String]) -> Option<Option<Type>>) -> bool {
    match e {
        Expr::Array(_) | Expr::ArraySubquery(_) | Expr::Param(_) => true,
        Expr::Cast { ty, .. } => ty.array_dims > 0 || ty.name.starts_with('_') || ty.name.ends_with("[]"),
        Expr::Column(path) => match column_type(path) {
            Some(Some(t)) => matches!(t, Type::Array(_)),
            _ => true,
        },
        // An unknown-typed literal takes the type of the other side: `k || '{0}'` with `k` an
        // int is `anytextcat` (strict), with `k` an array `array_cat`. The operator resolution
        // prefers the string category for an unknown operand (`func_select_candidate`), so
        // `'{1}' || 2` is `textanycat`, and only an array on the other side makes it an array.
        Expr::Binary { op, left, right } if op == "||" => {
            let side = |e: &Expr| !matches!(e, Expr::Literal(Literal::String(_))) && maybe_array(e, column_type);
            side(left) || side(right)
        }
        Expr::Literal(Literal::String(s)) => s.trim_start().starts_with('{'),
        Expr::Literal(_) | Expr::Binary { .. } | Expr::Unary { .. } | Expr::TypedString { .. } => false,
        _ => true,
    }
}

/// Whether the array of `op ALL (array)` is a constant with an element (`is_strict_saop`:
/// over an empty array ALL is true, also for NULL). A parameter is the value bound to it, as
/// a custom plan has it as a constant before `reduce_outer_joins` (`params` is empty for a
/// generic plan).
fn nonempty_array(e: &Expr, params: &[Value]) -> bool {
    match e {
        Expr::Array(items) => !items.is_empty(),
        Expr::Cast { expr, .. } => nonempty_array(expr, params),
        Expr::Literal(Literal::String(s)) => {
            let inner = s.trim().trim_start_matches('{').trim_end_matches('}').trim();
            s.trim().starts_with('{') && !inner.is_empty()
        }
        Expr::Param(n) => matches!(
            n.checked_sub(1).and_then(|i| params.get(i)),
            Some(Value::Array(items) | Value::BoundedArray(_, items)) if !items.is_empty()
        ),
        _ => false,
    }
}

/// The common type of two USING columns (`select_common_type`), for the types pgmem prunes.
/// Domains come here as their base types (`member_type`), as `select_common_type` takes them.
fn common_type(a: &Type, b: &Type) -> Option<Type> {
    if a == b {
        return Some(a.clone());
    }
    let rank = |t: &Type| match t {
        Type::Int2 => Some(0),
        Type::Int4 => Some(1),
        Type::Int8 => Some(2),
        Type::Numeric => Some(3),
        Type::Float4 => Some(4),
        Type::Float8 => Some(5),
        _ => None,
    };
    match (a, b) {
        (Type::Text, Type::Varchar) | (Type::Varchar, Type::Text) => Some(Type::Text),
        _ => {
            let (x, y) = (rank(a)?, rank(b)?);
            Some(if x > y { a.clone() } else { b.clone() })
        }
    }
}

/// Whether a column of type `from` stays itself as type `to` (no coercion, or a binary
/// relabeling the planner looks through: `varchar` as `text`).
fn passes_as(from: &Type, to: &Type) -> bool {
    from == to || matches!((from, to), (Type::Varchar, Type::Text))
}

/// Types an `=` of the btree family of both can put in one equivalence class.
fn same_family(a: &Type, b: &Type) -> bool {
    let fam = |t: &Type| match t {
        Type::Int2 | Type::Int4 | Type::Int8 => 1,
        Type::Text | Type::Varchar => 2,
        _ => 0,
    };
    a == b || (fam(a) != 0 && fam(a) == fam(b))
}

/// What the constants of a class of dates or times do to its members ([`Planner::times`]).
#[derive(Default)]
struct Times<'k> {
    /// The one constant that restricts them, when the others must not prune in its place.
    only: Option<&'k Expr>,
    /// Two constants differ, so the class holds for no row.
    differ: bool,
}

/// Whether the planner folds `a = b` to false for two dates or times. The comparison of a
/// timestamptz with the other two depends on the time zone, so it is not folded.
fn times_differ(a: &Value, b: &Value) -> bool {
    let as_type = |ty: &Type| super::value_as(ty, a.clone()).zip(super::value_as(ty, b.clone()));
    [Type::Date, Type::Timestamp, Type::Timestamptz]
        .iter()
        .find_map(as_type)
        .is_some_and(|(a, b)| super::steps::cmp(&a, &b) != std::cmp::Ordering::Equal)
}

impl<'a> Planner<'a> {
    fn build(&mut self, t: &ir::TableRef) -> Option<Node> {
        Some(match t {
            ir::TableRef::Table { name, alias, .. } => {
                let real = (self.columns)(name);
                let renamed = alias.as_ref().map_or(&[][..], |a| a.columns.as_slice());
                let cols = real
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(i, (n, ty))| (renamed.get(i).cloned().unwrap_or_else(|| n.clone()), n, ty))
                    .collect();
                let qualifier = alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone());
                self.leaf(qualifier, cols, true)
            }
            ir::TableRef::Subquery { alias, .. } | ir::TableRef::Function { alias, .. } => {
                self.leaf(alias.as_ref().map_or_else(String::new, |a| a.name.clone()), Vec::new(), false)
            }
            ir::TableRef::Join { left, right, kind, constraint, alias, .. } => {
                let (l, r) = (self.build(left)?, self.build(right)?);
                let mut on = Vec::new();
                if let ir::JoinConstraint::On(e) = constraint {
                    conjuncts(&qual(e, self.params), false, &mut on);
                }
                let using = match constraint {
                    ir::JoinConstraint::Using(cols) => cols.clone(),
                    ir::JoinConstraint::Natural => {
                        let (a, b) = (self.visible(&l), self.visible(&r));
                        a.into_iter().filter(|c| b.contains(c)).collect()
                    }
                    _ => Vec::new(),
                };
                let mut using_eq = Vec::new();
                for c in &using {
                    let (Some(a), Some(b)) = (self.bare(&l, c), self.bare(&r, c)) else { return None };
                    using_eq.push((a, b));
                }
                let (kind, l, r) = match kind {
                    ir::JoinKind::Inner | ir::JoinKind::Cross => (Kind::Inner, l, r),
                    ir::JoinKind::Left => (Kind::Left, l, r),
                    ir::JoinKind::Right => {
                        // The clause stays `l = r` as written; the sides swap.
                        (Kind::Left, r, l)
                    }
                    ir::JoinKind::Full => (Kind::Full, l, r),
                };
                let mut leaves = node_leaves(&l);
                leaves.extend(node_leaves(&r));
                let alias = alias.as_ref().map(|a| a.name.clone());
                Node::Join { kind, written: kind, left: Box::new(l), right: Box::new(r), on, using, using_eq, alias, leaves }
            }
        })
    }

    fn leaf(&mut self, qualifier: String, cols: Vec<(String, String, Type)>, table: bool) -> Node {
        self.leaves.push(Leaf { qualifier, cols, table, domain: 0 });
        Node::Leaf(self.leaves.len() - 1)
    }

    /// The column names a subtree shows (for NATURAL).
    fn visible(&self, n: &Node) -> Vec<String> {
        match n {
            Node::Leaf(l) => self.leaves[*l].cols.iter().map(|c| c.0.clone()).collect(),
            Node::Join { left, right, .. } => {
                let mut v = self.visible(left);
                v.extend(self.visible(right).into_iter().filter(|c| !v.contains(c)).collect::<Vec<_>>());
                v
            }
        }
    }

    /// The column a bare `name` is in a subtree, else the one table that has it. Through a
    /// USING merge it is as `buildMergedJoinVar` (parse_clause.c) makes it: each side coerced
    /// to the common type; an inner join takes a side that needs no coercion, an outer join
    /// its preserved side, a FULL JOIN `COALESCE` of both.
    fn bare(&self, n: &Node, name: &str) -> Option<Member> {
        match n {
            Node::Leaf(l) => self.leaves[*l].cols.iter().find(|c| c.0 == name).map(|c| Member::Col(*l, c.1.clone())),
            Node::Join { written, left, right, using, .. } => {
                if !using.iter().any(|c| c == name) {
                    return self.bare(left, name).or_else(|| self.bare(right, name));
                }
                let (l, r) = (self.bare(left, name)?, self.bare(right, name)?);
                let (lt, rt) = (self.member_type(&l), self.member_type(&r));
                let common = lt.as_ref().zip(rt.as_ref()).and_then(|(a, b)| common_type(a, b));
                let coerce = |m: Member, t: &Option<Type>| match (t, &common) {
                    (Some(t), Some(c)) if passes_as(t, c) => m,
                    (_, Some(c)) => Member::Cast(Box::new(m), c.clone()),
                    (_, None) => Member::Cast(Box::new(m), Type::Unknown),
                };
                // A side needs no coercion when it is of the common type itself: a domain over
                // it is relabeled (no `Var`), so the other side is taken.
                let plain = |m: &Member| common.is_some() && self.declared_type(m) == common;
                Some(match written {
                    Kind::Inner if plain(&l) => l,
                    Kind::Inner if plain(&r) => r,
                    Kind::Inner | Kind::Left => coerce(l, &lt),
                    Kind::Full => Member::Coalesce(Box::new(coerce(l, &lt)), Box::new(coerce(r, &rt))),
                })
            }
        }
    }

    /// The subtree a qualifier names in `n` (a table, or an aliased join), not looking into
    /// aliased joins.
    fn named<'n>(&self, n: &'n Node, q: &str) -> Option<&'n Node> {
        match n {
            Node::Leaf(l) => (self.leaves[*l].qualifier == q).then_some(n),
            Node::Join { alias: Some(a), .. } => (a == q).then_some(n),
            Node::Join { left, right, .. } => self.named(left, q).or_else(|| self.named(right, q)),
        }
    }

    fn resolve(&self, scope: &[&Node], path: &[String]) -> Option<Member> {
        let (q, name) = match path {
            [name] => return scope.iter().find_map(|n| self.bare(n, name)),
            [q, name] | [_, q, name] => (q, name),
            _ => return None,
        };
        let n = scope.iter().find_map(|n| self.named(n, q))?;
        self.bare(n, name)
    }

    fn expr_of(&self, m: &Member) -> Expr {
        match m {
            Member::Col(l, c) => Expr::Column(vec![self.leaves[*l].qualifier.clone(), c.clone()]),
            // A merged column is no table's own column: an opaque reference.
            Member::Coalesce(..) | Member::Cast(..) => Expr::Column(vec![String::new(), String::new(), String::new()]),
        }
    }

    /// The member's type as declared: a domain is not its base type.
    fn declared_type(&self, m: &Member) -> Option<Type> {
        match m {
            Member::Col(l, c) => self.leaves[*l].cols.iter().find(|x| x.1 == *c).map(|x| x.2.clone()),
            _ => self.member_type(m),
        }
    }

    fn member_type(&self, m: &Member) -> Option<Type> {
        match m {
            // A domain is its base type to operators and `select_common_type` (`getBaseType`):
            // `d.k` over int is only relabeled to compare with an int column.
            Member::Col(l, c) => self.leaves[*l].cols.iter().find(|x| x.1 == *c).map(|x| x.2.base()),
            Member::Coalesce(a, b) => common_type(&self.member_type(a)?, &self.member_type(b)?),
            Member::Cast(_, Type::Unknown) => None,
            Member::Cast(_, t) => Some(t.clone()),
        }
    }

    /// `e` with its columns qualified by the tables they are in (opaque when unresolved).
    fn qualify(&self, scope: &[&Node], e: &Expr) -> Expr {
        let mut e = e.clone();
        e.walk_mut(&mut |x| {
            if let Expr::Column(path) = x {
                *x = match self.resolve(scope, path) {
                    Some(m) => self.expr_of(&m),
                    None => Expr::Column(vec![String::new(), String::new(), String::new()]),
                };
            }
        });
        e
    }

    /// An equality's member: a column, or `COALESCE` of two (a FULL JOIN USING merge).
    fn member(&self, scope: &[&Node], e: &Expr) -> Option<Member> {
        match e {
            Expr::Column(path) => self.resolve(scope, path),
            Expr::Function(f) if f.name.base() == "coalesce" && f.args.len() == 2 => {
                Some(Member::Coalesce(Box::new(self.member(scope, &f.args[0])?), Box::new(self.member(scope, &f.args[1])?)))
            }
            _ => None,
        }
    }

    /// `find_nonnullable_rels`: the tables `e` is NULL or false for when their columns are NULL.
    fn nonnullable(&self, scope: &[&Node], e: &Expr, top: bool) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        match e {
            Expr::Column(path) => {
                if let Some(m) = self.resolve(scope, path) {
                    m.strict_leaves(&mut out);
                }
            }
            Expr::Binary { op, left, right } if is_strict_op(op) || (op == "||" && !self.maybe_array(scope, e)) => {
                out.extend(self.nonnullable(scope, left, false));
                out.extend(self.nonnullable(scope, right, false));
            }
            Expr::And(a, b) if top => {
                out.extend(self.nonnullable(scope, a, true));
                out.extend(self.nonnullable(scope, b, true));
            }
            Expr::And(a, b) | Expr::Or(a, b) => {
                let x = self.nonnullable(scope, a, top);
                let y = self.nonnullable(scope, b, top);
                out.extend(x.intersection(&y).copied());
            }
            Expr::Not(x) => out.extend(self.nonnullable(scope, x, false)),
            Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => out.extend(self.nonnullable(scope, expr, false)),
            Expr::IsNull { expr, negated: true } if top => out.extend(self.nonnullable(scope, expr, false)),
            Expr::AnyAll { left, all: true, right, .. } => {
                if matches!(right, ir::AnyAllRight::Array(a) if nonempty_array(a, self.fold.params)) {
                    out.extend(self.nonnullable(scope, left, false));
                }
            }
            Expr::InList { expr, .. } | Expr::AnyAll { left: expr, .. } => out.extend(self.nonnullable(scope, expr, false)),
            Expr::Between { expr, low, high, negated: false, symmetric: false } => {
                out.extend(self.nonnullable(scope, expr, false));
                if top {
                    out.extend(self.nonnullable(scope, low, false));
                    out.extend(self.nonnullable(scope, high, false));
                }
            }
            Expr::Between { expr, .. } => out.extend(self.nonnullable(scope, expr, false)),
            _ => {}
        }
        out
    }

    /// `maybe_array` with the types of the columns in `scope`.
    fn maybe_array(&self, scope: &[&Node], e: &Expr) -> bool {
        maybe_array(e, &|path| Some(self.resolve(scope, path).and_then(|m| self.member_type(&m))))
    }

    /// `reduce_outer_joins_pass2`.
    fn reduce(&self, n: &mut Node, above: &BTreeSet<usize>) {
        let Node::Join { kind, left, right, on, using_eq, .. } = n else { return };
        let (ll, rl) = (node_leaves(left), node_leaves(right));
        let hits = |s: &BTreeSet<usize>| !above.is_disjoint(s);
        match *kind {
            Kind::Left if hits(&rl) => *kind = Kind::Inner,
            Kind::Full => match (hits(&ll), hits(&rl)) {
                (true, true) => *kind = Kind::Inner,
                (true, false) => *kind = Kind::Left,
                (false, true) => {
                    *kind = Kind::Left;
                    std::mem::swap(left, right);
                }
                _ => {}
            },
            _ => {}
        }
        let scope: Vec<&Node> = vec![&**left, &**right];
        let mut local = BTreeSet::new();
        if *kind != Kind::Full {
            for c in on.iter() {
                local.extend(self.nonnullable(&scope, c, true));
            }
            for (a, b) in using_eq.iter() {
                a.strict_leaves(&mut local);
                b.strict_leaves(&mut local);
            }
            if *kind == Kind::Inner {
                local.extend(above.iter().copied());
            }
        }
        let (pass_left, pass_right) = match *kind {
            Kind::Inner => (local.clone(), local),
            Kind::Left => (above.clone(), local),
            Kind::Full => (BTreeSet::new(), BTreeSet::new()),
        };
        self.reduce(left, &pass_left);
        self.reduce(right, &pass_right);
    }

    fn new_domain(&mut self) -> usize {
        self.domains += 1;
        self.domains - 1
    }

    fn set_domain(&mut self, n: &Node, d: usize) {
        for l in node_leaves(n) {
            self.leaves[l].domain = d;
        }
    }

    /// `distribute_qual_to_rels` for the ON conditions below `n` in domain `d`.
    fn distribute(&mut self, n: &Node, d: usize, single: bool) {
        let Node::Join { kind, left, right, on, using_eq, .. } = n else {
            self.set_domain(n, d);
            return;
        };
        let scope: Vec<&Node> = vec![&**left, &**right];
        match kind {
            Kind::Inner => {
                self.distribute(left, d, single);
                self.distribute(right, d, single);
                for c in on {
                    self.push(&scope, c, d, single);
                }
                for (a, b) in using_eq {
                    self.class_of_equal(d, a.clone(), b.clone());
                }
            }
            Kind::Left => {
                self.distribute(left, d, single);
                let inner = self.new_domain();
                self.distribute(right, inner, single);
                let ll = node_leaves(left);
                for c in on {
                    let mut named = BTreeSet::new();
                    c.walk(&mut |x| {
                        if let Expr::Column(path) = x
                            && let Some(m) = self.resolve(&scope, path)
                        {
                            m.leaves(&mut named);
                        }
                    });
                    if named.is_disjoint(&ll) {
                        // Degenerate: it names the nullable side only.
                        if !var_free(c) {
                            self.push(&scope, c, inner, false);
                        }
                    } else if let Some((o, i)) = self.equality(&scope, c) {
                        self.left_clause(&ll, o, i, inner, d);
                    }
                }
                for (o, i) in using_eq {
                    self.left_clause(&ll, o.clone(), i.clone(), inner, d);
                }
            }
            Kind::Full => {
                let (dl, dr) = (self.new_domain(), self.new_domain());
                self.distribute(left, dl, single);
                self.distribute(right, dr, single);
                let ll = node_leaves(left);
                let eqs: Vec<(Member, Member)> =
                    on.iter().filter_map(|c| self.equality(&scope, c)).chain(using_eq.iter().cloned()).collect();
                let eqs: Vec<(Member, Member)> = eqs.into_iter().filter(|(a, b)| self.one_family(a, b)).collect();
                for (a, b) in eqs {
                    // As written: `reconsider_full_join_clause` matches `COALESCE(a, b)` only.
                    let (mut al, mut bl) = (BTreeSet::new(), BTreeSet::new());
                    a.leaves(&mut al);
                    b.leaves(&mut bl);
                    if al.is_subset(&ll) && bl.is_disjoint(&ll) {
                        self.full_clauses.push((a, b, dl, dr, d));
                    } else if bl.is_subset(&ll) && al.is_disjoint(&ll) {
                        self.full_clauses.push((a, b, dr, dl, d));
                    }
                }
            }
        }
    }

    /// An outer join's equality `a = b`: kept as `outer = inner` when one side names only the
    /// preserved tables `ll` and the other none of them. `d` is the join's domain.
    fn left_clause(&mut self, ll: &BTreeSet<usize>, a: Member, b: Member, inner: usize, d: usize) {
        if !self.one_family(&a, &b) {
            // `n.k = t.k` over numeric and int compares `t.k::numeric`, no key of `t`.
            return;
        }
        let (mut al, mut bl) = (BTreeSet::new(), BTreeSet::new());
        a.leaves(&mut al);
        b.leaves(&mut bl);
        if al.is_subset(ll) && bl.is_disjoint(ll) {
            self.left_clauses.push((a, b, inner, d));
        } else if bl.is_subset(ll) && al.is_disjoint(ll) {
            self.left_clauses.push((b, a, inner, d));
        }
    }

    /// Whether one btree family has `=` for the types of `a` and `b`, so that neither is cast.
    fn one_family(&self, a: &Member, b: &Member) -> bool {
        self.member_type(a).zip(self.member_type(b)).is_some_and(|(x, y)| same_family(&x, &y))
    }

    /// `a = b` of domain `d` makes a class when one btree family has `=` for both types.
    fn class_of_equal(&mut self, d: usize, a: Member, b: Member) {
        if self.one_family(&a, &b) {
            self.join_class(d, a, Some(b), None);
        }
    }

    fn equality(&self, scope: &[&Node], c: &Expr) -> Option<(Member, Member)> {
        match c {
            Expr::Binary { op, left, right } if op == "=" => Some((self.member(scope, left)?, self.member(scope, right)?)),
            _ => None,
        }
    }

    /// A pushed-down condition of domain `d`: into an equivalence class when it is one.
    fn push(&mut self, scope: &[&Node], c: &Expr, d: usize, single: bool) {
        if var_free(c) {
            self.pushed.push(Pushed { e: c.clone(), domain: d, var_free: single });
            return;
        }
        let (l, r) = match c {
            Expr::Binary { op, left, right } if op == "=" => (&**left, &**right),
            Expr::InList { expr, list, negated: false } if list.len() == 1 => (&**expr, &list[0]),
            _ => {
                let e = self.qualify(scope, c);
                self.pushed.push(Pushed { e, domain: d, var_free: false });
                return;
            }
        };
        match (self.member(scope, l), self.member(scope, r)) {
            (Some(a), Some(b)) if self.member_type(&a).zip(self.member_type(&b)).is_some_and(|(x, y)| same_family(&x, &y)) => {
                self.class_of_equal(d, a, b);
            }
            (Some(a), None) if var_free(r) => self.join_class(d, a, None, Some(r.clone())),
            (None, Some(b)) if var_free(l) => self.join_class(d, b, None, Some(l.clone())),
            _ => {
                let e = self.qualify(scope, c);
                self.pushed.push(Pushed { e, domain: d, var_free: false });
            }
        }
    }

    /// Puts `a` (and `b`, and constant `c`) in one class of domain `d`, merging classes.
    fn join_class(&mut self, d: usize, a: Member, b: Option<Member>, c: Option<Expr>) {
        let find = |classes: &[Class], m: &Member| classes.iter().position(|k| k.domain == d && k.members.contains(m));
        let ia = match find(&self.classes, &a) {
            Some(i) => i,
            None => {
                self.classes.push(Class { domain: d, members: vec![a], consts: Vec::new() });
                self.classes.len() - 1
            }
        };
        if let Some(b) = b {
            match find(&self.classes, &b) {
                Some(ib) if ib != ia => {
                    let other = self.classes.remove(ib);
                    let ia = if ib < ia { ia - 1 } else { ia };
                    self.classes[ia].members.extend(other.members);
                    self.classes[ia].consts.extend(other.consts);
                    if let Some(c) = c {
                        self.classes[ia].consts.push(c);
                    }
                    return;
                }
                Some(_) => {}
                None => self.classes[ia].members.push(b),
            }
        }
        if let Some(c) = c {
            self.classes[ia].consts.push(c);
        }
    }

    /// The first constant of the class holding `m` in domain `d`, preferring a literal to a
    /// parameter or a stable cast as `generate_base_implied_equalities_const` does.
    fn constant_of(&self, d: usize, m: &Member) -> Option<Expr> {
        let k = self.classes.iter().find(|k| k.domain == d && k.members.contains(m))?;
        let param = |c: &&Expr| matches!(c, Expr::Param(_));
        let unfolded = |c: &Expr| self.not_folded(c) && matches!(self.fold.scalar(c), Ok(None));
        let literal = k.consts.iter().find(|c| !param(c) && !unfolded(c));
        literal.or_else(|| k.consts.iter().find(param)).or_else(|| k.consts.first()).cloned()
    }

    fn member_domain(&self, m: &Member) -> usize {
        match m {
            Member::Col(l, _) => self.leaves[*l].domain,
            Member::Coalesce(a, _) | Member::Cast(a, _) => self.member_domain(a),
        }
    }

    /// `reconsider_outer_join_clauses`, until nothing more is learned.
    fn reconsider(&mut self) {
        loop {
            let mut learned = false;
            for i in (0..self.left_clauses.len()).rev() {
                let (o, inner, d, join) = self.left_clauses[i].clone();
                // A FULL JOIN's merged column (`COALESCE(t.k, r.k)`) is above that join, in
                // the domain of the outer join it is the outer side of, as the WHERE clause's
                // `COALESCE(t.k, r.k) = 2` is (the same nullingrels: `equal` matches them).
                let od = if matches!(o, Member::Coalesce(..)) { join } else { self.member_domain(&o) };
                if let Some(c) = self.constant_of(od, &o) {
                    self.left_clauses.remove(i);
                    self.join_class(d, inner, None, Some(c));
                    learned = true;
                }
            }
            for i in (0..self.full_clauses.len()).rev() {
                let (l, r, dl, dr, d) = self.full_clauses[i].clone();
                let merged = Member::Coalesce(Box::new(l.clone()), Box::new(r.clone()));
                if let Some(c) = self.constant_of(d, &merged) {
                    self.full_clauses.remove(i);
                    self.join_class(dl, l, None, Some(c.clone()));
                    self.join_class(dr, r, None, Some(c));
                    learned = true;
                }
            }
            if !learned {
                break;
            }
        }
    }

    /// Whether two constants of class `k` differ as values of its type, as
    /// `process_implied_equality` folds their `c1 = c2` to false. False when it cannot tell:
    /// members of different types, or a type or value [`super::typed_constant`] does not take.
    fn constants_differ(&self, k: &Class) -> bool {
        let mut types = k.members.iter().map(|m| self.member_type(m));
        let Some(Some(ty)) = types.next() else { return false };
        if k.consts.len() < 2 || !types.all(|t| t.as_ref() == Some(&ty)) {
            return false;
        }
        let Some(values) = k.consts.iter().map(|c| super::typed_constant(&ty, c, self.fold.params)).collect::<Option<Vec<Value>>>() else {
            return false;
        };
        values.windows(2).any(|w| super::steps::cmp(&w[0], &w[1]) != std::cmp::Ordering::Equal)
    }

    /// The constants of class `k` when its members are dates or times, whose `=` across types is
    /// not always one the planner prunes by. It restricts the members by one constant only, the
    /// first that folds, and folds `c1 = c2` for the others when that operator is immutable
    /// (`generate_base_implied_equalities_const`).
    fn times<'k>(&self, k: &'k Class) -> Times<'k> {
        let mut out = Times::default();
        let Some(ty) = k.members.first().and_then(|m| self.member_type(m)) else { return out };
        if k.consts.len() < 2 || !matches!(ty, Type::Date | Type::Timestamp | Type::Timestamptz) {
            return out;
        }
        // An error is raised when the conditions are folded, so they all stay.
        if k.consts.iter().any(|c| self.fold.scalar(c).is_err()) {
            return out;
        }
        let mut first: Option<Value> = None;
        for c in &k.consts {
            let value = match c {
                // Read as the member's type.
                Expr::Literal(Literal::String(_)) => super::constant_as(&ty, c),
                c => self.fold.scalar(c).ok().flatten(),
            };
            match (&first, value) {
                (Some(first), Some(v)) => out.differ |= times_differ(first, &v),
                (Some(_), None) => {}
                (None, Some(v)) => {
                    // A constant of the members' type prunes as the ones equal to it do, and
                    // so does a timestamp for a date key, by its `date = timestamp`, which
                    // `steps` does not compare itself. One of another type may not: a date
                    // prunes no hash level of a timestamp key.
                    let as_member = match v {
                        Value::Date(_) => ty == Type::Date,
                        Value::Timestamp(_) => ty != Type::Timestamptz,
                        Value::Timestamptz(_) => ty == Type::Timestamptz,
                        _ => true,
                    };
                    if !as_member {
                        out.only = Some(c);
                    }
                    first = Some(v);
                }
                // A parameter without a value, or a stable cast, is no `Const` to the planner,
                // which takes the next one. Another expression may be one, of any type: the
                // members are not pruned. A date key keeps its other constants.
                (None, None) if ty == Type::Date || self.not_folded(c) => {}
                (None, None) => {
                    out.only = Some(c);
                    return out;
                }
            }
        }
        out
    }

    /// Whether the planner leaves `c`, which [`super::steps::Fold::scalar`] does not take, unfolded:
    /// a parameter without a value, or a cast of one, or a cast that depends on settings.
    fn not_folded(&self, c: &Expr) -> bool {
        match c {
            Expr::Param(_) => true,
            Expr::Cast { expr, ty } => self.not_folded(expr) || self.fold.stable_cast(expr, ty),
            _ => false,
        }
    }

    /// Each table's conditions: those of its domain, and `column = constant` of its classes.
    fn hints(&self, single: bool) -> Vec<PruneHint> {
        let mut out = Vec::new();
        for (i, leaf) in self.leaves.iter().enumerate() {
            if !leaf.table {
                continue;
            }
            let mut quals: Vec<Expr> =
                self.pushed.iter().filter(|p| p.domain == leaf.domain && (!var_free(&p.e) || p.var_free)).map(|p| p.e.clone()).collect();
            for k in self.classes.iter().filter(|k| k.domain == leaf.domain) {
                let Some(c) = self.constant_of(k.domain, &k.members[0]) else { continue };
                // Two constants: PostgreSQL adds `c1 = c2` with the class's operator, which
                // restricts the table when the query reads it alone. Each constant then
                // restricts the members as the column's type (`steps` coerces it to the key's
                // type and compares it so: `k = '1' AND k = '01'` on an int key is `k = 1`),
                // unless the first is a date or time the key is not pruned by (`times`).
                let times = if single { self.times(k) } else { Times::default() };
                let consts: Vec<&Expr> = match times.only {
                    Some(c) => vec![c],
                    None if single => k.consts.iter().collect(),
                    None => vec![&c],
                };
                for m in &k.members {
                    if let Member::Col(l, _) = m
                        && *l == i
                    {
                        for x in &consts {
                            quals.push(Expr::Binary { op: "=".into(), left: Box::new(self.expr_of(m)), right: Box::new((*x).clone()) });
                        }
                    }
                }
                if single && (times.differ || self.constants_differ(k)) {
                    quals.push(Expr::Literal(Literal::Bool(false)));
                }
            }
            if let Some(selection) = quals.into_iter().reduce(|a, b| Expr::And(Box::new(a), Box::new(b))) {
                out.extend(PruneHint::new(&leaf.qualifier, &selection));
            }
        }
        out
    }
}

/// The hints of the tables a FROM list reads (with `target`, the table an UPDATE or DELETE
/// changes, joined to them), under WHERE clause `selection`.
pub(super) fn for_from(
    from: &[ir::TableRef],
    selection: Option<&Expr>,
    target: Option<&ir::TableRef>,
    columns: Columns,
    catalog: &pgmem_catalog::Catalog,
    params: Params,
) -> Vec<PruneHint> {
    let mut p = Planner {
        columns,
        fold: super::steps::Fold { catalog, params: params.values },
        params,
        leaves: Vec::new(),
        domains: 1,
        pushed: Vec::new(),
        classes: Vec::new(),
        left_clauses: Vec::new(),
        full_clauses: Vec::new(),
    };
    let mut nodes = Vec::new();
    for t in target.into_iter().chain(from) {
        match p.build(t) {
            Some(n) => nodes.push(n),
            // A USING column the tables do not show: nothing is pruned.
            None => return Vec::new(),
        }
    }
    let single = p.leaves.len() == 1;
    let mut where_ = Vec::new();
    if let Some(w) = selection {
        conjuncts(&qual(w, params), false, &mut where_);
    }
    let above: BTreeSet<usize> = {
        let scope: Vec<&Node> = nodes.iter().collect();
        where_.iter().flat_map(|c| p.nonnullable(&scope, c, true)).collect()
    };
    for n in &mut nodes {
        p.reduce(n, &above);
    }
    for n in &nodes {
        p.distribute(n, 0, single);
    }
    let scope: Vec<&Node> = nodes.iter().collect();
    for c in &where_ {
        p.push(&scope, c, 0, single);
    }
    p.reconsider();
    p.hints(single)
}
