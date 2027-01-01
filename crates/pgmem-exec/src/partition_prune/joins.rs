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
//!   nested ones too) equals a constant, unless it is of type varchar or a domain,
//!   or USING drops a type modifier
//!   ([`Member::Relabeled`]). A member is a column or an immutable expression of one table's
//!   columns (`lower(a.k) = b.k`).
//! - `remove_useless_joins` (analyzejoins.c): the module `removal`.
//!
//! Column references are resolved to tables (a bare name through USING merges, an alias to
//! the table it renames), so a condition reaches only the table it names.

mod removal;

pub(super) use removal::Uses;

use super::PruneHint;
use super::casts::{Casts, type_name};
use super::rows::joined;
use super::steps::Fold;
use pgmem_catalog::{Catalog, Relation, TableDef};
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::{Type, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

/// A column's name, type, type modifier and collation (0: none).
pub(crate) type Column = (String, Type, i32, u32);

/// A type and its modifier (-1: none).
type Typed = (Type, i32);

/// The columns of a table, in order (None: unknown, as for a view).
pub(crate) type Columns<'a> = &'a dyn Fn(&ir::ObjectName) -> Option<Vec<Column>>;

/// `pg_collation.oid` of `default`.
const DEFAULT_COLLATION: u32 = 100;

struct Leaf {
    qualifier: String,
    /// (name as the query sees it, name in the table, type, modifier, collation)
    cols: Vec<(String, String, Type, i32, u32)>,
    /// A table (not a subquery or function) whose partitions may be pruned.
    table: bool,
    /// The table, when its unique indexes cover every row read (see [`removal::indexed`]).
    def: Option<Arc<TableDef>>,
    domain: usize,
    /// The domain of the innermost FULL JOIN it is below. Domains are numbered from the top.
    full: Option<usize>,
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
        /// The sides are swapped (a RIGHT JOIN): `right` was written first.
        swapped: bool,
        left: Box<Node>,
        right: Box<Node>,
        on: Vec<Expr>,
        using: Vec<String>,
        /// The `l = r` of each USING column, on the columns each side shows.
        using_eq: Vec<(Member, Member)>,
        alias: Option<String>,
        /// Its alias has column names of its own (`(a JOIN b) AS j (x, y)`).
        renamed: bool,
        leaves: BTreeSet<usize>,
    },
}

#[derive(Clone, PartialEq, Debug)]
enum Member {
    Col(usize, String),
    Coalesce(Box<Member>, Box<Member>),
    /// A member under a `RelabelType` that the other uses of it do not have, so it is another
    /// member to them: a `Coalesce` whose type has no `=` of its own (varchar, a domain), which
    /// `reconsider_full_join_clause` does not find under it, or a column or `Coalesce` whose type
    /// modifier is dropped (`numeric(10,2)` merged with `numeric`).
    Relabeled(Box<Member>),
    /// A column coerced to another type by a function (`int8(t.k)`): no partition key, and
    /// in a class only with what equals it as written.
    Cast(Box<Member>, Type),
    /// An immutable expression of columns of one table, which are qualified.
    Expr {
        leaf: usize,
        expr: Expr,
        ty: Type,
        collation: u32,
    },
}

impl Member {
    fn leaves(&self, out: &mut BTreeSet<usize>) {
        match self {
            Member::Col(l, _) | Member::Expr { leaf: l, .. } => {
                out.insert(*l);
            }
            Member::Coalesce(a, b) => {
                a.leaves(out);
                b.leaves(out);
            }
            Member::Cast(m, _) | Member::Relabeled(m) => m.leaves(out),
        }
    }

    /// The column it is, relabeled or not: what a partition key or an index matches.
    fn column(&self) -> Option<(usize, &String)> {
        match self {
            Member::Col(l, name) => Some((*l, name)),
            Member::Relabeled(m) => m.column(),
            _ => None,
        }
    }

    /// The member with its type modifier dropped.
    fn relabeled(self) -> Member {
        if matches!(self, Member::Relabeled(_)) { self } else { Member::Relabeled(Box::new(self)) }
    }

    /// The tables the member is NULL for when their columns are (a coercion is strict,
    /// `COALESCE` is not).
    fn strict_leaves(&self, out: &mut BTreeSet<usize>) {
        match self {
            Member::Col(l, _) => {
                out.insert(*l);
            }
            Member::Cast(m, _) | Member::Relabeled(m) => m.strict_leaves(out),
            Member::Coalesce(..) | Member::Expr { .. } => {}
        }
    }

    /// Whether the member is certainly NULL when its columns are. An outer join makes an expression
    /// that is not (`COALESCE(a.x, 1)`) another value than it is of the table's own rows.
    fn strict(&self, catalog: &Catalog) -> bool {
        match self {
            Member::Expr { expr, .. } => {
                let mut strict = true;
                expr.walk(&mut |x| {
                    strict &= match x {
                        Expr::Binary { op, .. } => is_strict_op(op),
                        Expr::Column(_) | Expr::Literal(_) | Expr::Unary { .. } | Expr::Cast { .. } => true,
                        Expr::Function(f) => strict_call(catalog, f),
                        _ => false,
                    };
                });
                strict
            }
            _ => true,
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
    /// The collation its members are compared with, by which PostgreSQL tells classes apart.
    collation: u32,
    members: Vec<Member>,
    consts: Vec<Expr>,
}

struct Planner<'a> {
    columns: Columns<'a>,
    /// The constant folding, with the values bound for this execution (empty: none, or a
    /// generic plan).
    fold: Fold<'a>,
    leaves: Vec<Leaf>,
    domains: usize,
    pushed: Vec<Pushed>,
    classes: Vec<Class>,
    /// `outer = inner` clauses of left joins: (outer, inner, the inner side's domain, the
    /// domain a constant of the outer member is taken from).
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
/// (`preprocess_expression` with `EXPRKIND_QUAL`): comparisons of rows are split into their fields
/// ([`super::split_rows`]) and constants folded ([`with_constants`]); in a custom plan a parameter
/// bound to NULL is a NULL constant; `eval_const_expressions` pushes `NOT` in (`negate_clause`), with
/// `BETWEEN` the two comparisons the parser makes of it; and `canonicalize_qual`
/// (`find_duplicate_ors`) drops a NULL or false argument of an OR and makes an AND with one
/// false, through the AND/OR tree from the top (in a qual NULL is as good as false), and takes the
/// conditions that every argument of an OR has out of it ([`shared_out`]).
fn qual(e: &Expr, fold: Fold) -> Expr {
    let mut e = e.clone();
    super::split_rows(&mut e);
    shared_out(canonical(&negated(&with_constants(&e, fold), false, fold)))
}

/// `process_duplicate_ors`, from the innermost AND and OR out: `(a = 1 AND b = 2) OR (a = 3 AND b = 2)`
/// is `b = 2 AND (a = 1 OR a = 3)`, by which a key `(a, b)` is pruned less. An OR with arithmetic
/// stays, for `steps` to fold all of it for its errors. PostgreSQL has folded it by now, so it also takes
/// out a condition written in two ways: of `(a, b) IN ((1, 1 + 1), (2, 2))` it keeps the partitions
/// of `b = 2`, where pgmem leaves out those of other values of `a`.
fn shared_out(e: Expr) -> Expr {
    fn list(e: Expr, and: bool, out: &mut Vec<Expr>) {
        match e {
            Expr::And(a, b) if and => {
                list(*a, and, out);
                list(*b, and, out);
            }
            Expr::Or(a, b) if !and => {
                list(*a, and, out);
                list(*b, and, out);
            }
            e => out.push(e),
        }
    }
    let e = match e {
        Expr::And(a, b) => return Expr::And(Box::new(shared_out(*a)), Box::new(shared_out(*b))),
        Expr::Or(..) if !arithmetic(&e) => e,
        e => return e,
    };
    let mut arms = Vec::new();
    list(e, false, &mut arms);
    let mut arms: Vec<Vec<Expr>> = arms
        .into_iter()
        .map(|arm| {
            let mut conditions = Vec::new();
            list(shared_out(arm), true, &mut conditions);
            conditions
        })
        .collect();
    let mut shared: Vec<Expr> = Vec::new();
    for c in arms.iter().min_by_key(|a| a.len()).into_iter().flatten() {
        if !shared.contains(c) && arms.iter().all(|a| a.contains(c)) {
            shared.push(c.clone());
        }
    }
    arms.iter_mut().for_each(|arm| arm.retain(|c| !shared.contains(c)));
    // An argument that is no more than what they share makes the rest of the OR redundant.
    let rest: Option<Vec<Expr>> = arms.into_iter().map(|arm| joined(arm, true)).collect();
    shared.extend(rest.and_then(|arms| joined(arms, false)));
    joined(shared, true).unwrap_or(Expr::Literal(Literal::Bool(true)))
}

/// `e` with the parts that fold to NULL, true or false as that literal: such a condition restricts
/// no table, or ends the conditions around it. One that fails stays, for `steps` to fail with it.
fn with_constants(e: &Expr, fold: Fold) -> Expr {
    let side = |e: &Expr| Box::new(with_constants(e, fold));
    match e {
        Expr::And(a, b) => Expr::And(side(a), side(b)),
        Expr::Or(a, b) => Expr::Or(side(a), side(b)),
        Expr::Not(x) => Expr::Not(side(x)),
        e => {
            let mut e = e.clone();
            e.walk_mut(&mut |x| match fold.immutable(x) {
                // One of a date or time type decides how the literals beside it are read.
                Ok(Some((Value::Null, ty))) if matches!(ty.base(), Type::Date | Type::Timestamp) => *x = typed_null(&ty.base()),
                // `||` takes a NULL array for an array, and an untyped NULL for one of the other side.
                Ok(Some((Value::Null, ty))) if ty.element().is_none() => *x = Expr::Literal(Literal::Null),
                Ok(Some((Value::Bool(b), _))) => *x = Expr::Literal(Literal::Bool(b)),
                _ => {}
            });
            e
        }
    }
}

/// `e` (negated when `neg`) with `NOT` pushed in as `negate_clause` does.
fn negated(e: &Expr, neg: bool, fold: Fold) -> Expr {
    let both = |a: &Expr, b: &Expr, and: bool| {
        let (a, b) = (Box::new(negated(a, neg, fold)), Box::new(negated(b, neg, fold)));
        if and != neg { Expr::And(a, b) } else { Expr::Or(a, b) }
    };
    let cmp = |op: &str, l: &Expr, r: &Expr| Expr::Binary { op: op.into(), left: Box::new(l.clone()), right: Box::new(r.clone()) };
    match e {
        Expr::And(a, b) => both(a, b, true),
        Expr::Or(a, b) => both(a, b, false),
        Expr::Not(x) => negated(x, !neg, fold),
        Expr::Between { expr, low, high, negated: not, symmetric: false } => {
            let (lo, hi) = (bound_nulls(low, fold), bound_nulls(high, fold));
            let between = Expr::And(Box::new(cmp(">=", expr, &lo)), Box::new(cmp("<=", expr, &hi)));
            let outside = Expr::Or(Box::new(cmp("<", expr, &lo)), Box::new(cmp(">", expr, &hi)));
            negated(if *not { &outside } else { &between }, neg, fold)
        }
        Expr::Literal(Literal::Bool(b)) => Expr::Literal(Literal::Bool(*b != neg)),
        // `IS UNKNOWN` is `IS NULL` of a boolean.
        Expr::IsBool { expr, value: None, negated: not } => Expr::IsNull { expr: Box::new(bound_nulls(expr, fold)), negated: *not != neg },
        Expr::IsBool { expr, value, negated: not } => {
            Expr::IsBool { expr: Box::new(bound_nulls(expr, fold)), value: *value, negated: *not != neg }
        }
        e => {
            let e = bound_nulls(e, fold);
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
pub(super) fn negator(op: &str) -> Option<&'static str> {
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

/// `NULL::ty`, for a builtin type or an array of one.
fn typed_null(ty: &Type) -> Expr {
    let (element, array_dims) = ty.element().map_or_else(|| (ty.clone(), 0), |el| (el.base(), 1));
    let ty = ir::TypeName { array_dims, ..ir::TypeName::simple(element.typname()) };
    Expr::Cast { expr: Box::new(Expr::Literal(Literal::Null)), ty }
}

/// `e` with the parameters bound to NULL as NULL constants (a custom plan has every bound
/// value as a constant), of their type when it is a date or time one or an array of it: that type
/// decides how the untyped literals beside it in a list or an array are read, and the operator. Not inside `||`, whose
/// function the parameter's type decides.
fn bound_nulls(e: &Expr, fold: Fold) -> Expr {
    let mut e = e.clone();
    let mut concat = false;
    e.walk(&mut |x| concat |= matches!(x, Expr::Binary { op, .. } if op == "||"));
    if !concat {
        e.walk_mut(&mut |x| {
            if let Expr::Param(n) = x
                && let Some(i) = n.checked_sub(1)
                && fold.params.get(i).is_some_and(Value::is_null)
            {
                *x = match fold.types.get(i).map(Type::base) {
                    Some(ty) if super::steps::time_element(&ty).is_some() => typed_null(&ty),
                    _ => Expr::Literal(Literal::Null),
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
                // Nothing after a true argument is folded, nor after a false one of an AND.
                _ if matches!(a, Expr::Literal(Literal::Bool(true))) => a,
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
                _ if matches!(a, Expr::Literal(Literal::Bool(false))) => a,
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

/// Whether `f` calls a strict builtin function.
pub(super) fn strict_call(catalog: &Catalog, f: &ir::FunctionCall) -> bool {
    let plain = !f.star && !f.distinct && !f.variadic && f.filter.is_none() && f.over.is_none() && f.order_by.is_empty();
    plain
        && f.name.schema().is_none_or(|s| s == pgmem_catalog::PG_CATALOG)
        && !catalog.functions().any(|u| u.name == f.name.base())
        && crate::catalog_views::builtin_call_strict(f.name.base(), f.args.len())
}

/// Whether `e` may be an array: an array constructor or cast, a parameter, a column of an
/// array type (`column_type`; None: unknown, taken as one), or `||` of one.
pub(super) fn maybe_array(e: &Expr, column_type: &dyn Fn(&[String]) -> Option<Option<Type>>) -> bool {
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

/// The common type of two USING columns (`select_common_type`), for the types pgmem prunes.
/// Domains come here as their base types (`member_type`), as `select_common_type` takes them.
/// Text and varchar cast to each other implicitly, so the first one stays.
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
        (Type::Text, Type::Varchar) | (Type::Varchar, Type::Text) => Some(a.clone()),
        _ => {
            let (x, y) = (rank(a)?, rank(b)?);
            Some(if x > y { a.clone() } else { b.clone() })
        }
    }
}

/// Whether a column of type `from` stays itself as type `to` (no coercion, or a binary
/// relabeling the planner looks through: `varchar` as `text` and back).
fn passes_as(from: &Type, to: &Type) -> bool {
    from == to || matches!((from, to), (Type::Varchar, Type::Text) | (Type::Text, Type::Varchar))
}

/// `select_common_type` and `select_common_typmod` of two types that may be domains: two of the same
/// type keep it, and their modifier when that is the same too.
fn merged_type(a: Option<&Typed>, b: Option<&Typed>) -> Option<Typed> {
    let (a, b) = (a?, b?);
    if a.0 == b.0 {
        return Some((a.0.clone(), if a.1 == b.1 { a.1 } else { -1 }));
    }
    common_type(&a.0.base(), &b.0.base()).map(|t| (t, -1))
}

/// `COALESCE(a, b)` of type `ty`, as a comparison sees it.
fn coalesce(a: Member, b: Member, ty: Option<&Typed>) -> Member {
    let m = Member::Coalesce(Box::new(a), Box::new(b));
    match ty {
        Some((t, _)) if *t == Type::Varchar || *t != t.base() => m.relabeled(),
        _ => m,
    }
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
            ir::TableRef::Table { name, alias, only, .. } => {
                let real = (self.columns)(name);
                let aliases = alias.as_ref().map_or(&[][..], |a| a.columns.as_slice());
                let stored = crate::stored_names::of_live_columns(self.fold.catalog, name, aliases);
                let renamed = stored.as_deref().unwrap_or(aliases);
                let cols = real
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(i, (n, ty, typmod, collation))| (renamed.get(i).cloned().unwrap_or_else(|| n.clone()), n, ty, typmod, collation))
                    .collect();
                let qualifier = alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone());
                let node = self.leaf(qualifier, cols, true);
                if let Some(leaf) = self.leaves.last_mut() {
                    leaf.def = removal::indexed(self.fold.catalog, name, *only);
                }
                node
            }
            ir::TableRef::Subquery { alias, .. } | ir::TableRef::Function { alias, .. } => {
                self.leaf(alias.as_ref().map_or_else(String::new, |a| a.name.clone()), Vec::new(), false)
            }
            ir::TableRef::Join { left, right, kind, constraint, alias, .. } => {
                let (l, r) = (self.build(left)?, self.build(right)?);
                let mut on = Vec::new();
                if let ir::JoinConstraint::On(e) = constraint {
                    conjuncts(&qual(e, self.fold), false, &mut on);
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
                let swapped = matches!(kind, ir::JoinKind::Right);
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
                let renamed = alias.as_ref().is_some_and(|a| !a.columns.is_empty());
                let alias = alias.as_ref().map(|a| a.name.clone());
                Node::Join {
                    kind,
                    written: kind,
                    swapped,
                    left: Box::new(l),
                    right: Box::new(r),
                    on,
                    using,
                    using_eq,
                    alias,
                    renamed,
                    leaves,
                }
            }
        })
    }

    fn leaf(&mut self, qualifier: String, cols: Vec<(String, String, Type, i32, u32)>, table: bool) -> Node {
        self.leaves.push(Leaf { qualifier, cols, table, def: None, domain: 0, full: None });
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
        self.typed_bare(n, name).map(|(m, _)| m)
    }

    /// [`Self::bare`] with the column's type, a domain as itself: a merged column of a varchar and
    /// a text column is of the type of the one written first, whichever side it is made from.
    fn typed_bare(&self, n: &Node, name: &str) -> Option<(Member, Option<Typed>)> {
        match n {
            Node::Leaf(l) => {
                self.leaves[*l].cols.iter().find(|c| c.0 == name).map(|c| (Member::Col(*l, c.1.clone()), Some((c.2.clone(), c.3))))
            }
            // Its columns go by other names: they are none of the tables' own here.
            Node::Join { renamed: true, .. } => None,
            Node::Join { written, swapped, left, right, using, .. } => {
                if !using.iter().any(|c| c == name) {
                    return self.typed_bare(left, name).or_else(|| self.typed_bare(right, name));
                }
                let ((l, lt), (r, rt)) = (self.typed_bare(left, name)?, self.typed_bare(right, name)?);
                let common = if *swapped { merged_type(rt.as_ref(), lt.as_ref()) } else { merged_type(lt.as_ref(), rt.as_ref()) };
                let coerce = |m: Member, t: &Option<Typed>| match (t, &common) {
                    // Its modifier alone is dropped. (Comparisons relabel a varchar to text anyway.)
                    (Some((t, typmod)), Some((c, to))) if t == c && typmod != to && *t != Type::Varchar => m.relabeled(),
                    (Some((t, _)), Some((c, _))) if passes_as(&t.base(), &c.base()) => m,
                    (_, Some((c, _))) => Member::Cast(Box::new(m), c.clone()),
                    (_, None) => Member::Cast(Box::new(m), Type::Unknown),
                };
                // A side needs no coercion when it is of the common type itself: a domain over
                // it is relabeled (no `Var`), so the other side is taken.
                let plain = |t: &Option<Typed>| common.is_some() && *t == common;
                let differ =
                    |t: &Option<Typed>| !t.as_ref().zip(common.as_ref()).is_some_and(|((t, _), (c, _))| passes_as(&t.base(), &c.base()));
                let m = match written {
                    Kind::Inner if plain(&lt) => l,
                    Kind::Inner if plain(&rt) => r,
                    // Only the left side is cast to another type: that is the clause's `l::numeric`,
                    // so its class has the right side too.
                    Kind::Inner if differ(&lt) && !differ(&rt) => r,
                    Kind::Inner | Kind::Left => coerce(l, &lt),
                    Kind::Full => coalesce(coerce(l, &lt), coerce(r, &rt), common.as_ref()),
                };
                Some((m, common))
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
        self.typed_resolve(scope, path).map(|(m, _)| m)
    }

    fn typed_resolve(&self, scope: &[&Node], path: &[String]) -> Option<(Member, Option<Typed>)> {
        let (q, name) = match path {
            [name] => return scope.iter().find_map(|n| self.typed_bare(n, name)),
            [q, name] | [_, q, name] => (q, name),
            _ => return None,
        };
        let n = scope.iter().find_map(|n| self.named(n, q))?;
        self.typed_bare(n, name)
    }

    fn expr_of(&self, m: &Member) -> Expr {
        match m {
            Member::Col(l, c) => Expr::Column(vec![self.leaves[*l].qualifier.clone(), c.clone()]),
            // A merged column is no table's own column: an opaque reference.
            Member::Coalesce(..) | Member::Cast(..) => Expr::Column(vec![String::new(), String::new(), String::new()]),
            Member::Relabeled(m) => match (&**m, self.member_type(m)) {
                (Member::Col(..), Some(ty)) => Expr::Cast { expr: Box::new(self.expr_of(m)), ty: type_name(&ty) },
                _ => self.expr_of(m),
            },
            Member::Expr { expr, .. } => expr.clone(),
        }
    }

    fn member_type(&self, m: &Member) -> Option<Type> {
        match m {
            // A domain is its base type to operators and `select_common_type` (`getBaseType`):
            // `d.k` over int is only relabeled to compare with an int column.
            Member::Col(l, c) => self.leaves[*l].cols.iter().find(|x| x.1 == *c).map(|x| x.2.base()),
            Member::Coalesce(a, b) => common_type(&self.member_type(a)?, &self.member_type(b)?),
            Member::Relabeled(m) => self.member_type(m),
            Member::Cast(_, Type::Unknown) => None,
            Member::Cast(_, t) => Some(t.clone()),
            Member::Expr { ty, .. } => Some(ty.clone()),
        }
    }

    /// The collation of a member (0: its type has none).
    fn collation(&self, m: &Member) -> u32 {
        match m {
            Member::Col(l, c) => self.leaves[*l].cols.iter().find(|x| x.1 == *c).map_or(0, |x| x.4),
            Member::Coalesce(a, b) => self.common_collation(a, b),
            Member::Cast(m, _) | Member::Relabeled(m) => self.collation(m),
            Member::Expr { collation, .. } => *collation,
        }
    }

    /// The collation `a = b` compares with (`merge_collation_state`: one that is not the default
    /// wins).
    fn common_collation(&self, a: &Member, b: &Member) -> u32 {
        match (self.collation(a), self.collation(b)) {
            (0 | DEFAULT_COLLATION, c) if c != 0 => c,
            (c, _) => c,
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

    /// An equality's member: a column, `COALESCE` of two (a FULL JOIN USING merge), or an
    /// expression of one table's columns.
    fn member(&self, scope: &[&Node], e: &Expr) -> Option<Member> {
        self.typed_member(scope, e).map(|(m, _)| m)
    }

    /// [`Self::member`] with the type `e` has as written.
    fn typed_member(&self, scope: &[&Node], e: &Expr) -> Option<(Member, Option<Typed>)> {
        self.own_member(scope, e).or_else(|| {
            let m = self.expression(scope, e)?;
            let ty = self.member_type(&m).map(|t| (t, -1));
            Some((m, ty))
        })
    }

    /// An immutable expression whose columns are all of one table, with its type and collation.
    fn expression(&self, scope: &[&Node], e: &Expr) -> Option<Member> {
        if matches!(e, Expr::Column(_)) {
            return None;
        }
        let (mut leaf, mut collation, mut one) = (None, DEFAULT_COLLATION, true);
        e.walk(&mut |x| match x {
            Expr::Column(path) => match self.resolve(scope, path) {
                Some(m @ Member::Col(l, _)) => {
                    one &= *leaf.get_or_insert(l) == l;
                    match self.collation(&m) {
                        0 | DEFAULT_COLLATION => {}
                        c => {
                            one &= collation == DEFAULT_COLLATION || collation == c;
                            collation = c;
                        }
                    }
                }
                _ => one = false,
            },
            // Its value is not known here, or its collation is not the columns'.
            Expr::Param(_) | Expr::Collate { .. } => one = false,
            _ => {}
        });
        let leaf = leaf.filter(|_| one)?;
        let mut expr = self.qualify(scope, e);
        // As the key's expression is (`Keys::of`).
        let of = &self.leaves[leaf];
        let cols = of.cols.iter().map(|(_, name, ty, typmod, _)| (of.qualifier.as_str(), name.as_str(), ty, *typmod)).collect();
        Casts { catalog: self.fold.catalog, cols }.settle(&mut expr);
        let cols = of.cols.iter().map(|(_, name, ty, ..)| (of.qualifier.as_str(), name.as_str(), ty));
        let ty = self.fold.immutable_type(&expr, cols)?.base();
        let collation = if ty.is_string() { collation } else { 0 };
        Some(Member::Expr { leaf, expr, ty, collation })
    }

    /// The cast `e` of a column that leaves its value as it is: the column, what the cast is and the
    /// type it gives.
    fn relabel(&self, scope: &[&Node], e: &Expr) -> Option<(Member, super::Relabel, Typed)> {
        let Expr::Cast { expr, ty } = e else { return None };
        let Expr::Column(path) = &**expr else { return None };
        let to = crate::bind::resolve_type_name(self.fold.catalog, ty).ok()?;
        let (m, from) = self.typed_resolve(scope, path)?;
        let (from, typmod) = from?;
        let kind = super::relabel((&from, typmod), (&to.0, to.1))?;
        Some((m, kind, to))
    }

    fn own_member(&self, scope: &[&Node], e: &Expr) -> Option<(Member, Option<Typed>)> {
        match e {
            Expr::Column(path) => self.typed_resolve(scope, path),
            Expr::Cast { .. } => {
                let (m, kind, to) = self.relabel(scope, e)?;
                Some((if kind == super::Relabel::Bare { m.relabeled() } else { m }, Some(to)))
            }
            Expr::Function(f) if f.name.base() == "coalesce" && f.args.len() == 2 => {
                let ((a, at), (b, bt)) = (self.typed_member(scope, &f.args[0])?, self.typed_member(scope, &f.args[1])?);
                let mut leaves = BTreeSet::new();
                a.leaves(&mut leaves);
                b.leaves(&mut leaves);
                let ty = merged_type(at.as_ref(), bt.as_ref());
                // `COALESCE(t.k, b.k)` of int and bigint casts `t.k`, which the join's `t.k = b.k` does not.
                let cast = |m: Member, t: Option<Typed>| match (t, &ty) {
                    (Some((t, _)), Some((c, _))) if !passes_as(&t.base(), &c.base()) => Member::Cast(Box::new(m), c.clone()),
                    _ => m,
                };
                let (a, b) = (cast(a, at), cast(b, bt));
                // Of one table it is an expression like any other.
                (leaves.len() > 1).then(|| (coalesce(a, b, ty.as_ref()), ty))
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
            Expr::Function(f) if strict_call(self.fold.catalog, f) => {
                f.args.iter().for_each(|a| out.extend(self.nonnullable(scope, a, false)));
            }
            Expr::IsNull { expr, negated: true } if top => out.extend(self.nonnullable(scope, expr, false)),
            Expr::AnyAll { left, all: true, right, .. } => {
                if matches!(right, ir::AnyAllRight::Array(a) if self.nonempty_array(scope, a)) {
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
            Expr::IsBool { expr, negated: false, .. } if top => {
                out.extend(self.nonnullable(scope, expr, false));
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

    /// Whether the array of `op ALL (array)` has an element (`is_strict_saop`: over an empty array ALL is true, also
    /// for NULL). A parameter is the value bound to it, as a custom plan has it as a constant before
    /// `reduce_outer_joins` (`params` is empty for a generic plan).
    fn nonempty_array(&self, scope: &[&Node], e: &Expr) -> bool {
        match e {
            // Sub-arrays that are all NULL or empty make an empty array.
            Expr::Array(items) if items.iter().any(|i| self.is_array(scope, i)) => {
                matches!(self.fold.scalar(e), Ok(Some(Value::Array(items) | Value::BoundedArray(_, items))) if !items.is_empty())
            }
            Expr::Array(items) => !items.is_empty(),
            Expr::Cast { expr, .. } => self.nonempty_array(scope, expr),
            Expr::Literal(Literal::String(s)) => {
                let inner = s.trim().trim_start_matches('{').trim_end_matches('}').trim();
                s.trim().starts_with('{') && !inner.is_empty()
            }
            Expr::Param(n) => matches!(
                n.checked_sub(1).and_then(|i| self.fold.params.get(i)),
                Some(Value::Array(items) | Value::BoundedArray(_, items)) if !items.is_empty()
            ),
            _ => false,
        }
    }

    /// [`Fold::is_array`] with the types of the columns in `scope`.
    fn is_array(&self, scope: &[&Node], e: &Expr) -> bool {
        let cols = self
            .leaves
            .iter()
            .flat_map(|l| l.cols.iter().map(|(_, name, ty, ..)| crate::bind::ScopeCol::new(Some(l.qualifier.clone()), name, ty.clone())));
        self.fold.is_array(e, cols.collect(), &|path| Some(self.resolve(scope, path).and_then(|m| self.member_type(&m))))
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
                // The preserved tables the ON condition names.
                let mut outer = BTreeSet::new();
                for (a, b) in using_eq {
                    a.leaves(&mut outer);
                    b.leaves(&mut outer);
                }
                on.iter().for_each(|c| outer.extend(self.named_by(&scope, c)));
                outer.retain(|l| ll.contains(l));
                for c in on {
                    let named = self.named_by(&scope, c);
                    if named.is_disjoint(&ll) {
                        // Degenerate: it names the nullable side only.
                        if !var_free(c) {
                            self.push(&scope, c, inner, false);
                        }
                    } else if let Some((o, i)) = self.equality(&scope, c) {
                        self.left_clause(&ll, &outer, (o, i), inner, d);
                    }
                }
                for (o, i) in using_eq {
                    self.left_clause(&ll, &outer, (o.clone(), i.clone()), inner, d);
                }
            }
            Kind::Full => {
                let (dl, dr) = (self.new_domain(), self.new_domain());
                node_leaves(n).into_iter().for_each(|l| self.leaves[l].full = Some(d));
                self.distribute(left, dl, single);
                self.distribute(right, dr, single);
                let ll = node_leaves(left);
                let eqs: Vec<(Member, Member)> =
                    on.iter().filter_map(|c| self.equality(&scope, c)).chain(using_eq.iter().cloned()).collect();
                let eqs: Vec<(Member, Member)> = eqs.into_iter().filter(|(a, b)| self.one_family(a, b)).collect();
                for (a, b) in eqs.into_iter().filter(|(a, b)| a.strict(self.fold.catalog) && b.strict(self.fold.catalog)) {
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

    /// The tables whose columns `e` names.
    fn named_by(&self, scope: &[&Node], e: &Expr) -> BTreeSet<usize> {
        let mut named = BTreeSet::new();
        e.walk(&mut |x| {
            if let Expr::Column(path) = x
                && let Some(m) = self.resolve(scope, path)
            {
                m.leaves(&mut named);
            }
        });
        named
    }

    /// An outer join's equality `a = b`: kept as `outer = inner` when one side names only the
    /// preserved tables `ll` and the other none of them. `d` is the join's domain, `outer` the
    /// preserved tables its ON condition names.
    fn left_clause(&mut self, ll: &BTreeSet<usize>, outer: &BTreeSet<usize>, (a, b): (Member, Member), inner: usize, d: usize) {
        if !self.one_family(&a, &b) {
            // `n.k = t.k` over numeric and int compares `t.k::numeric`, no key of `t`.
            return;
        }
        let (mut al, mut bl) = (BTreeSet::new(), BTreeSet::new());
        a.leaves(&mut al);
        b.leaves(&mut bl);
        if al.is_subset(ll) && bl.is_disjoint(ll) {
            self.left_clauses.push((a.clone(), b, inner, self.constant_domain(&a, outer, d)));
        } else if bl.is_subset(ll) && al.is_disjoint(ll) {
            self.left_clauses.push((b.clone(), a, inner, self.constant_domain(&b, outer, d)));
        }
    }

    /// The domain where a constant that equals `o`, the outer member of a clause of a left join in
    /// domain `d`, restricts the join's inner side. It is `d` for a FULL JOIN's merged column
    /// (`COALESCE(t.k, r.k)`), which is above that join, as the WHERE clause's
    /// `COALESCE(t.k, r.k) = 2` is (the same nullingrels: `equal` matches them). A column that a join
    /// below makes NULL is there another one than in its table's own conditions, unless the two joins
    /// commute (identity 3 of optimizer/README): both are left joins, and this one's condition is
    /// strict and names only tables on the nullable side of the other.
    fn constant_domain(&self, o: &Member, outer: &BTreeSet<usize>, d: usize) -> usize {
        let own = self.member_domain(o);
        let commutes = o.strict(self.fold.catalog) && !self.under_full(o, d) && outer.iter().all(|l| self.leaves[*l].domain == own);
        let merged = match o {
            Member::Relabeled(m) => matches!(**m, Member::Coalesce(..)),
            _ => matches!(o, Member::Coalesce(..)),
        };
        if merged || !commutes { d } else { own }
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
        // `k = true` is `k` to the planner (`simplify_boolean_equality`), and no equality.
        // `varchar = character` compares as character, which is not the `=` of the column's class.
        let apart = |m: &Member, c: &Expr| match self.member_type(m) {
            Some(Type::Bool) => true,
            Some(Type::Varchar) => self.fold.padded_as_text(c).is_ok_and(|v| v.is_some()),
            _ => false,
        };
        match (self.member(scope, l), self.member(scope, r)) {
            (Some(a), Some(b)) if self.member_type(&a).zip(self.member_type(&b)).is_some_and(|(x, y)| same_family(&x, &y)) => {
                self.class_of_equal(d, a, b);
            }
            (Some(a), None) if var_free(r) && !apart(&a, r) => self.join_class(d, a, None, Some(r.clone())),
            (None, Some(b)) if var_free(l) && !apart(&b, l) => self.join_class(d, b, None, Some(l.clone())),
            _ => {
                let e = self.qualify(scope, c);
                self.pushed.push(Pushed { e, domain: d, var_free: false });
            }
        }
    }

    /// Puts `a` (and `b`, and constant `c`) in one class of domain `d`, merging classes.
    fn join_class(&mut self, d: usize, a: Member, b: Option<Member>, c: Option<Expr>) {
        let collation = b.as_ref().map_or_else(|| self.collation(&a), |b| self.common_collation(&a, b));
        self.join_collated(d, collation, a, b, c);
    }

    fn join_collated(&mut self, d: usize, collation: u32, a: Member, b: Option<Member>, c: Option<Expr>) {
        let find =
            |classes: &[Class], m: &Member| classes.iter().position(|k| k.domain == d && k.collation == collation && k.members.contains(m));
        let ia = match find(&self.classes, &a) {
            Some(i) => i,
            None => {
                self.classes.push(Class { domain: d, collation, members: vec![a], consts: Vec::new() });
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

    /// The constant of the class holding `m` in domain `d` and `collation`.
    fn constant_of(&self, d: usize, collation: u32, m: &Member) -> Option<Expr> {
        self.constant(self.classes.iter().find(|k| k.domain == d && k.collation == collation && k.members.contains(m))?)
    }

    /// The first constant of a class, preferring a literal to a parameter or a stable cast as
    /// `generate_base_implied_equalities_const` does.
    fn constant(&self, k: &Class) -> Option<Expr> {
        let param = |c: &&Expr| matches!(c, Expr::Param(_));
        let unfolded = |c: &Expr| self.not_folded(c) && matches!(self.fold.scalar(c), Ok(None));
        let literal = k.consts.iter().find(|c| !param(c) && !unfolded(c));
        literal.or_else(|| k.consts.iter().find(param)).or_else(|| k.consts.first()).cloned()
    }

    fn member_domain(&self, m: &Member) -> usize {
        match m {
            Member::Col(l, _) | Member::Expr { leaf: l, .. } => self.leaves[*l].domain,
            Member::Coalesce(a, _) | Member::Cast(a, _) | Member::Relabeled(a) => self.member_domain(a),
        }
    }

    /// Whether a FULL JOIN is between a table of `m` and the join of domain `join` above it.
    fn under_full(&self, m: &Member, join: usize) -> bool {
        let mut leaves = BTreeSet::new();
        m.leaves(&mut leaves);
        leaves.iter().any(|l| self.leaves[*l].full.is_some_and(|d| d >= join))
    }

    /// `reconsider_outer_join_clauses`, until nothing more is learned.
    fn reconsider(&mut self) {
        loop {
            let mut learned = false;
            for i in (0..self.left_clauses.len()).rev() {
                let (o, inner, d, od) = self.left_clauses[i].clone();
                let collation = self.common_collation(&o, &inner);
                if let Some(c) = self.constant_of(od, collation, &o) {
                    self.left_clauses.remove(i);
                    self.join_collated(d, collation, inner, None, Some(c));
                    learned = true;
                }
            }
            for i in (0..self.full_clauses.len()).rev() {
                let (l, r, dl, dr, d) = self.full_clauses[i].clone();
                let merged = Member::Coalesce(Box::new(l.clone()), Box::new(r.clone()));
                let collation = self.common_collation(&l, &r);
                if let Some(c) = self.constant_of(d, collation, &merged) {
                    self.full_clauses.remove(i);
                    self.join_collated(dl, collation, l, None, Some(c.clone()));
                    self.join_collated(dr, collation, r, None, Some(c));
                    learned = true;
                }
            }
            if !learned {
                break;
            }
        }
    }

    /// The constant `c` as a value of type `ty`: written as one, or folded to one (`1::float8`,
    /// `1 + 1`). An error of the folding is raised where the conditions are folded.
    fn constant_as(&self, ty: &Type, c: &Expr) -> Option<Value> {
        super::typed_constant(ty, c, self.fold.params).or_else(|| {
            let folded = match ty.base() {
                // Not a `text`: the column is compared with that as a text.
                Type::Bpchar => self.fold.padded_value(c),
                _ => self.fold.scalar(c),
            };
            folded.ok().flatten().and_then(|v| super::value_as(&ty.base(), v))
        })
    }

    /// Whether two constants of class `k` differ as values of its type, as
    /// `process_implied_equality` folds their `c1 = c2` to false. False when it cannot tell:
    /// members of different types, or a type or value [`Self::constant_as`] does not take.
    fn constants_differ(&self, k: &Class) -> bool {
        let mut types = k.members.iter().map(|m| self.member_type(m));
        let Some(Some(ty)) = types.next() else { return false };
        if k.consts.len() < 2 || !types.all(|t| t.as_ref() == Some(&ty)) {
            return false;
        }
        let as_members = || k.consts.iter().map(|c| self.constant_as(&ty, c)).collect::<Option<Vec<Value>>>();
        // A `character` column is a `text` when it is compared with one.
        let as_texts = || k.consts.iter().map(|c| self.fold.text_value(c).ok().flatten()).collect::<Option<Vec<Value>>>();
        let Some(values) = as_members().or_else(|| if ty == Type::Bpchar { as_texts() } else { None }) else { return false };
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
                let Some(c) = self.constant(k) else { continue };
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
                    // A partition key is pruned by comparisons in its own collation only.
                    let of = if let Member::Expr { leaf, .. } = m { Some(*leaf) } else { m.column().map(|(l, _)| l) };
                    if of == Some(i) && self.collation(m) == k.collation {
                        for x in &consts {
                            quals.push(Expr::Binary { op: "=".into(), left: Box::new(self.expr_of(m)), right: Box::new((*x).clone()) });
                        }
                    }
                }
                if single && (times.differ || self.constants_differ(k)) {
                    quals.push(Expr::Literal(Literal::Bool(false)));
                }
            }
            if let Some(selection) = joined(quals, true) {
                out.extend(PruneHint::new(&leaf.qualifier, &selection));
            }
        }
        out
    }
}

/// Whether a FROM item is a partitioned table or joins one: no other table is pruned.
fn reads_partitioned(catalog: &Catalog, t: &ir::TableRef) -> bool {
    match t {
        ir::TableRef::Table { name, .. } => {
            matches!(catalog.find_relation(name), Ok(Some(Relation::Table(t))) if catalog.is_partitioned(t.oid))
        }
        ir::TableRef::Join { left, right, .. } => reads_partitioned(catalog, left) || reads_partitioned(catalog, right),
        _ => false,
    }
}

/// The hints of the tables a FROM list reads (with `target`, the table an UPDATE or DELETE
/// changes, joined to them), under WHERE clause `selection`. `uses`: what else of the query names
/// their columns, when its useless outer joins are removed.
pub(super) fn for_from(
    from: &[ir::TableRef],
    selection: Option<&Expr>,
    target: Option<&ir::TableRef>,
    uses: Option<&Uses>,
    columns: Columns,
    fold: Fold,
) -> Vec<PruneHint> {
    if !target.into_iter().chain(from).any(|t| reads_partitioned(fold.catalog, t)) {
        return Vec::new();
    }
    let mut p = Planner {
        columns,
        fold,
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
    let mut where_ = Vec::new();
    if let Some(w) = selection {
        conjuncts(&qual(w, fold), false, &mut where_);
    }
    let above: BTreeSet<usize> = {
        let scope: Vec<&Node> = nodes.iter().collect();
        where_.iter().flat_map(|c| p.nonnullable(&scope, c, true)).collect()
    };
    for n in &mut nodes {
        p.reduce(n, &above);
    }
    let removed = uses.map(|u| p.removed(&nodes, u)).unwrap_or_default();
    let single = p.leaves.len() == 1 + removed.len();
    for n in &nodes {
        p.distribute(n, 0, single);
    }
    let scope: Vec<&Node> = nodes.iter().collect();
    for c in &where_ {
        p.push(&scope, c, 0, single);
    }
    p.reconsider();
    let mut hints = p.hints(single);
    for qualifier in removed {
        hints.retain(|h| !h.is_for(&qualifier));
        hints.push(PruneHint::removed(qualifier));
    }
    hints
}
