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
//!   `outer = inner` clause to the nullable side, and through a `FULL JOIN USING` merged
//!   column (`COALESCE(l, r) = constant`) to both sides.
//!
//! Column references are resolved to tables (a bare name through USING merges, an alias to
//! the table it renames), so a condition reaches only the table it names.

use super::PruneHint;
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::Type;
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
        /// A FULL JOIN as written: its merged columns stay `COALESCE` after it is reduced.
        full: bool,
        left: Box<Node>,
        right: Box<Node>,
        on: Vec<Expr>,
        using: Vec<String>,
        alias: Option<String>,
        leaves: BTreeSet<usize>,
    },
}

#[derive(Clone, PartialEq, Debug)]
enum Member {
    Col(usize, String),
    Coalesce(Box<Member>, Box<Member>),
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
    leaves: Vec<Leaf>,
    domains: usize,
    pushed: Vec<Pushed>,
    classes: Vec<Class>,
    /// `outer = inner` clauses of left joins: (outer, inner, the inner side's domain).
    left_clauses: Vec<(Member, Member, usize)>,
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
        Expr::Binary { op, left, right } if is_strict_op(op) => folds_to_null(left) || folds_to_null(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => folds_to_null(expr),
        Expr::InList { expr, list, .. } if list.len() == 1 => folds_to_null(expr) || folds_to_null(&list[0]),
        _ => false,
    }
}

fn is_strict_op(op: &str) -> bool {
    matches!(op, "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=" | "+" | "-" | "*" | "/" | "%" | "||")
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
                    conjuncts(e, false, &mut on);
                }
                let using = match constraint {
                    ir::JoinConstraint::Using(cols) => cols.clone(),
                    ir::JoinConstraint::Natural => {
                        let (a, b) = (self.visible(&l), self.visible(&r));
                        a.into_iter().filter(|c| b.contains(c)).collect()
                    }
                    _ => Vec::new(),
                };
                for c in &using {
                    let (Some(a), Some(b)) = (self.bare(&l, c), self.bare(&r, c)) else { return None };
                    on.push(Expr::Binary { op: "=".into(), left: Box::new(self.expr_of(&a)), right: Box::new(self.expr_of(&b)) });
                }
                let (kind, l, r) = match kind {
                    ir::JoinKind::Inner | ir::JoinKind::Cross => (Kind::Inner, l, r),
                    ir::JoinKind::Left => (Kind::Left, l, r),
                    ir::JoinKind::Right => (Kind::Left, r, l),
                    ir::JoinKind::Full => (Kind::Full, l, r),
                };
                let mut leaves = node_leaves(&l);
                leaves.extend(node_leaves(&r));
                let alias = alias.as_ref().map(|a| a.name.clone());
                Node::Join { kind, full: kind == Kind::Full, left: Box::new(l), right: Box::new(r), on, using, alias, leaves }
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

    /// The column a bare `name` is in a subtree: through a USING merge the preserved side's
    /// (both sides' `COALESCE` for FULL), else the one table that has it.
    fn bare(&self, n: &Node, name: &str) -> Option<Member> {
        match n {
            Node::Leaf(l) => self.leaves[*l].cols.iter().find(|c| c.0 == name).map(|c| Member::Col(*l, c.1.clone())),
            Node::Join { full, left, right, using, .. } => {
                if using.iter().any(|c| c == name) {
                    return if *full {
                        Some(Member::Coalesce(Box::new(self.bare(left, name)?), Box::new(self.bare(right, name)?)))
                    } else {
                        self.bare(left, name)
                    };
                }
                self.bare(left, name).or_else(|| self.bare(right, name))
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
            Member::Coalesce(..) => Expr::Column(vec![String::new(), String::new(), String::new()]),
        }
    }

    fn member_type(&self, m: &Member) -> Option<Type> {
        match m {
            Member::Col(l, c) => self.leaves[*l].cols.iter().find(|x| x.1 == *c).map(|x| x.2.clone()),
            Member::Coalesce(a, _) => self.member_type(a),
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
                if let Some(Member::Col(l, _)) = self.resolve(scope, path) {
                    out.insert(l);
                }
            }
            Expr::Binary { op, left, right } if is_strict_op(op) => {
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

    /// `reduce_outer_joins_pass2`.
    fn reduce(&self, n: &mut Node, above: &BTreeSet<usize>) {
        let Node::Join { kind, left, right, on, .. } = n else { return };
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
        let Node::Join { kind, left, right, on, .. } = n else {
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
                        let (mut ol, mut il) = (BTreeSet::new(), BTreeSet::new());
                        o.leaves(&mut ol);
                        i.leaves(&mut il);
                        if ol.is_subset(&ll) && il.is_disjoint(&ll) {
                            self.left_clauses.push((o, i, inner));
                        } else if il.is_subset(&ll) && ol.is_disjoint(&ll) {
                            self.left_clauses.push((i, o, inner));
                        }
                    }
                }
            }
            Kind::Full => {
                let (dl, dr) = (self.new_domain(), self.new_domain());
                self.distribute(left, dl, single);
                self.distribute(right, dr, single);
                let ll = node_leaves(left);
                for c in on {
                    if let Some((a, b)) = self.equality(&scope, c) {
                        let (mut al, mut bl) = (BTreeSet::new(), BTreeSet::new());
                        a.leaves(&mut al);
                        b.leaves(&mut bl);
                        if al.is_subset(&ll) && bl.is_disjoint(&ll) {
                            self.full_clauses.push((a, b, dl, dr, d));
                        } else if bl.is_subset(&ll) && al.is_disjoint(&ll) {
                            self.full_clauses.push((b, a, dl, dr, d));
                        }
                    }
                }
            }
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
                self.join_class(d, a, Some(b), None);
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
    /// parameter as `generate_base_implied_equalities_const` does.
    fn constant_of(&self, d: usize, m: &Member) -> Option<Expr> {
        let k = self.classes.iter().find(|k| k.domain == d && k.members.contains(m))?;
        k.consts.iter().find(|c| !matches!(c, Expr::Param(_))).or_else(|| k.consts.first()).cloned()
    }

    fn member_domain(&self, m: &Member) -> usize {
        match m {
            Member::Col(l, _) => self.leaves[*l].domain,
            Member::Coalesce(a, _) => self.member_domain(a),
        }
    }

    /// `reconsider_outer_join_clauses`, until nothing more is learned.
    fn reconsider(&mut self) {
        loop {
            let mut learned = false;
            for i in (0..self.left_clauses.len()).rev() {
                let (o, inner, d) = self.left_clauses[i].clone();
                if let Some(c) = self.constant_of(self.member_domain(&o), &o) {
                    self.left_clauses.remove(i);
                    self.join_class(d, inner, None, Some(c));
                    learned = true;
                }
            }
            for i in (0..self.full_clauses.len()).rev() {
                let (l, r, dl, dr, d) = self.full_clauses[i].clone();
                let merged = [
                    Member::Coalesce(Box::new(l.clone()), Box::new(r.clone())),
                    Member::Coalesce(Box::new(r.clone()), Box::new(l.clone())),
                ];
                if let Some(c) = merged.iter().find_map(|m| self.constant_of(d, m)) {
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
                for m in &k.members {
                    if let Member::Col(l, col) = m
                        && *l == i
                    {
                        quals.push(Expr::Binary { op: "=".into(), left: Box::new(self.expr_of(m)), right: Box::new(c.clone()) });
                        let _ = col;
                    }
                }
                // Two constants: `c1 = c2` restricts the table when the query reads it alone.
                if single {
                    quals.extend(k.consts.iter().filter(|x| **x != c).map(|x| Expr::Binary {
                        op: "=".into(),
                        left: Box::new(x.clone()),
                        right: Box::new(c.clone()),
                    }));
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
pub(super) fn for_from(from: &[ir::TableRef], selection: Option<&Expr>, target: Option<&ir::TableRef>, columns: Columns) -> Vec<PruneHint> {
    let mut p = Planner {
        columns,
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
        conjuncts(w, false, &mut where_);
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
