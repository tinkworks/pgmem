//! Query analysis for view definitions: FROM scopes with Postgres' range-table names
//! (`set_rtable_names`: unique across enclosing levels), `*` expansion, GROUP BY / ORDER BY
//! references to the select list, set operations and CTEs.

use super::node::{Analyzer, CteScope, Level, Node, Rte, ScopeCol, Sort, UsingName, WinSpec, coerce, common_typmod};
use crate::catalog_views::FromRelation;
use crate::stored_names::is_unseen;
use pgmem_ir as ir;
use pgmem_types::Type;
use std::collections::VecDeque;

/// The name of the range-table entry of a VALUES list.
const VALUES_NAME: &str = "*VALUES*";

/// The qualifier of range-table entries that no reference can name (the inputs of an aliased
/// join, an unnamed join's merged columns).
const HIDDEN_QUALIFIER: &str = "\u{0}";

#[derive(Clone, Debug)]
pub(super) struct OutCol {
    pub name: String,
    pub ty: Type,
    pub typmod: i32,
}

#[derive(Clone, Debug)]
pub(super) struct Cte {
    pub name: String,
    pub colnames: Vec<String>,
    pub materialized: Option<bool>,
    pub query: Query,
}

#[derive(Clone, Debug)]
pub(super) struct Query {
    pub ctes: Vec<Cte>,
    pub recursive: bool,
    pub body: Body,
    pub order_by: Vec<Sort>,
    pub limit: Option<Node>,
    /// `FETCH FIRST n ROWS WITH TIES`.
    pub with_ties: bool,
    pub offset: Option<Node>,
    pub locks: Vec<Lock>,
    /// Whether column references print qualified (`ruleutils`' `varprefix`).
    pub varprefix: bool,
    pub columns: Vec<OutCol>,
    /// The columns that are just a string literal or NULL, which a set operation gives its type.
    pub untyped: Vec<usize>,
}

/// `FOR UPDATE OF refname` and the like.
#[derive(Clone, Debug)]
pub(super) struct Lock {
    pub refname: String,
    pub strength: ir::LockStrength,
    pub nowait: bool,
    pub skip_locked: bool,
}

impl Query {
    pub fn new(body: Body) -> Query {
        Query {
            ctes: Vec::new(),
            recursive: false,
            body,
            order_by: Vec::new(),
            limit: None,
            with_ties: false,
            offset: None,
            locks: Vec::new(),
            varprefix: false,
            columns: Vec::new(),
            untyped: Vec::new(),
        }
    }

    /// Whether the query has range-table entries, which references to a function's arguments
    /// inside it could be mistaken for.
    pub fn has_relations(&self) -> bool {
        match &self.body {
            Body::Select(s) => !s.from.is_empty() || !s.group_by.is_empty(),
            Body::SetOp(_) | Body::Values { .. } | Body::Dml(_) => true,
        }
    }

    /// True when a set-operation leaf needs parentheses (it has its own WITH / ORDER BY / LIMIT).
    pub fn needs_parens_as_leaf(&self) -> bool {
        !self.ctes.is_empty()
            || !self.order_by.is_empty()
            || self.limit.is_some()
            || self.offset.is_some()
            || !self.locks.is_empty()
            || matches!(self.body, Body::SetOp(_))
    }
}

#[derive(Clone, Debug)]
pub(super) enum Body {
    Select(Box<Select>),
    SetOp(Box<SetTree>),
    Values {
        rows: Vec<Vec<Node>>,
        /// The name of its range-table entry (`"*VALUES*"`).
        refname: String,
        /// ORDER BY has a key that is not one of the columns.
        extra_keys: bool,
    },
    Dml(Box<super::dml::Dml>),
}

#[derive(Clone, Debug)]
pub(super) enum SetTree {
    Leaf(Box<Query>),
    Op { op: ir::SetOperator, all: bool, left: Box<SetTree>, right: Box<SetTree> },
}

impl SetTree {
    fn all_leaves(&self, f: &impl Fn(&Query) -> bool) -> bool {
        match self {
            SetTree::Leaf(q) => f(q),
            SetTree::Op { left, right, .. } => left.all_leaves(f) && right.all_leaves(f),
        }
    }
}

/// `transformSetOperationTree`: a select-list item that is just a string literal or NULL takes the type
/// its column has in the other operand (`SELECT 't'::regclass UNION SELECT 'u'`), or `text` when it is
/// untyped there too. Each operation settles its types by itself, before the one it is an operand of.
/// Returns the types of the columns, `Unknown` for the untyped ones of a single query.
fn type_literal_columns(tree: &mut SetTree) -> Vec<Type> {
    let (left, right) = match tree {
        SetTree::Leaf(q) => {
            let ty = |(i, c): (usize, &OutCol)| if q.untyped.contains(&i) { Type::Unknown } else { c.ty.clone() };
            return q.columns.iter().enumerate().map(ty).collect();
        }
        SetTree::Op { left, right, .. } => (left, right),
    };
    let (l, r) = (type_literal_columns(left), type_literal_columns(right));
    let types: Vec<Type> = l.into_iter().zip(r).map(|(l, r)| super::pg::common_type(&[l, r])).collect();
    for side in [left, right] {
        if let SetTree::Leaf(q) = &mut **side {
            type_literals(q, &types);
        }
    }
    types
}

/// Gives the untyped columns of an operand the types its set operation has.
fn type_literals(q: &mut Query, types: &[Type]) {
    let Body::Select(s) = &mut q.body else { return };
    for &i in &q.untyped {
        if let (Some(ty), Some(target), Some(column)) = (types.get(i), s.targets.get_mut(i), q.columns.get_mut(i))
            && let Node::Const { value, .. } = &mut target.expr
        {
            target.expr = coerce(Node::Const { ty: Type::Unknown, typmod: -1, value: value.take() }, ty, -1, false);
            column.ty = ty.clone();
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum DistinctKind {
    None,
    All,
    On(Vec<Node>),
}

#[derive(Clone, Debug)]
pub(super) struct Target {
    pub expr: Node,
    pub resname: String,
}

#[derive(Clone, Debug)]
pub(super) struct Select {
    pub distinct: DistinctKind,
    pub targets: Vec<Target>,
    pub from: Vec<FromItem>,
    pub selection: Option<Node>,
    pub group_by: Vec<Node>,
    /// The GROUP BY list over `group_by`, when it has grouping sets.
    pub group_items: Vec<ir::GroupItem>,
    pub having: Option<Node>,
    pub windows: Vec<(String, WinSpec)>,
}

#[derive(Clone, Debug)]
pub(super) enum FromItem {
    /// `schema` is set when the relation must print qualified (it isn't visible by name).
    Rel {
        schema: Option<String>,
        relname: String,
        refname: String,
        print_alias: bool,
        colaliases: Vec<String>,
        /// `ONLY name`.
        only: bool,
        sample: Option<Sample>,
    },
    /// `(VALUES ...) "*VALUES*"`.
    Values {
        rows: Vec<Vec<Node>>,
        refname: String,
    },
    Sub {
        query: Box<Query>,
        refname: String,
        colaliases: Vec<String>,
        lateral: bool,
    },
    Func {
        call: Node,
        refname: String,
        colnames: Vec<String>,
        lateral: bool,
        ordinality: bool,
    },
    Join {
        left: Box<FromItem>,
        right: Box<FromItem>,
        kind: ir::JoinKind,
        on: Option<Node>,
        using: Vec<String>,
        using_alias: Option<String>,
        /// `(... JOIN ...) alias(cols)`.
        alias: Option<(String, Vec<String>)>,
    },
}

/// `TABLESAMPLE method (percent) REPEATABLE (seed)`.
#[derive(Clone, Debug)]
pub(super) struct Sample {
    pub method: String,
    pub percent: Node,
    pub repeatable: Option<Node>,
}

/// A FROM item's analysis result: the item, its `*` columns (rte index, column index) and the
/// number of range-table entries it adds (joins count too).
pub(super) struct Built {
    pub item: FromItem,
    pub star: Vec<(usize, usize)>,
    rtes: usize,
}

/// The names the FROM items in `t` are written with.
pub(super) fn base_refname(t: &ir::TableRef, out: &mut Vec<String>) {
    refnames(t, &|name| name.base().to_owned(), out);
}

/// The names of the FROM items in `t`, in the order of the range table: an aliased join comes after its inputs.
/// `relname` gives a relation's.
fn refnames(t: &ir::TableRef, relname: &dyn Fn(&ir::ObjectName) -> String, out: &mut Vec<String>) {
    match t {
        ir::TableRef::Table { name, alias, .. } => out.push(alias.as_ref().map_or_else(|| relname(name), |a| a.name.clone())),
        ir::TableRef::Subquery { alias, .. } => out.push(alias.as_ref().map_or_else(|| "unnamed_subquery".to_owned(), |a| a.name.clone())),
        ir::TableRef::Function { call, alias, .. } => {
            out.push(alias.as_ref().map_or_else(|| call.name.base().to_owned(), |a| a.name.clone()))
        }
        ir::TableRef::Join { left, right, alias, .. } => {
            refnames(left, relname, out);
            refnames(right, relname, out);
            out.extend(alias.as_ref().map(|a| a.name.clone()));
        }
    }
}

fn has_natural_join(t: &ir::TableRef) -> bool {
    match t {
        ir::TableRef::Join { left, right, constraint, .. } => {
            matches!(constraint, ir::JoinConstraint::Natural) || has_natural_join(left) || has_natural_join(right)
        }
        _ => false,
    }
}

/// The subqueries in `item` that cannot see the names of the items beside them, in order. Analyzing them again with
/// the FROM clause would take twice as long at each level of nesting.
fn keep_subqueries(item: FromItem, out: &mut VecDeque<Query>) {
    match item {
        FromItem::Sub { query, lateral: false, .. } => out.push_back(*query),
        FromItem::Join { left, right, .. } => {
            keep_subqueries(*left, out);
            keep_subqueries(*right, out);
        }
        _ => {}
    }
}

/// Whether `t` has an aliased join that is, or is in, an input of a NATURAL JOIN (`natural`: `t` itself is in one).
fn has_aliased_join_in_natural(t: &ir::TableRef, natural: bool) -> bool {
    let ir::TableRef::Join { left, right, constraint, alias, .. } = t else { return false };
    let inputs = natural || matches!(constraint, ir::JoinConstraint::Natural);
    natural && alias.is_some() || has_aliased_join_in_natural(left, inputs) || has_aliased_join_in_natural(right, inputs)
}

impl Analyzer<'_> {
    pub(super) fn level(&mut self) -> &mut Level {
        let n = self.levels.len();
        &mut self.levels[n - 1]
    }

    /// Assigns this level's range-table names, unique across all enclosing levels.
    pub(super) fn assign_names(&mut self, from: &[ir::TableRef]) -> VecDeque<String> {
        let mut bases = Vec::new();
        from.iter().for_each(|t| refnames(t, &|name| self.relation_name(name), &mut bases));
        bases.iter().map(|base| self.unique_name(base)).collect()
    }

    /// Adds the range-table name `base` to this level, made unique across all enclosing levels.
    pub(super) fn unique_name(&mut self, base: &str) -> String {
        let taken = |n: &str, a: &Self| a.levels.iter().any(|l| l.names.iter().any(|x| x == n));
        let mut name = base.to_owned();
        let mut i = 1;
        while taken(&name, self) {
            name = format!("{base}_{i}");
            i += 1;
        }
        self.level().names.push(name.clone());
        name
    }

    /// A subquery (sublink) of the current level.
    pub fn subquery(&mut self, q: &ir::Query) -> Query {
        self.query(q, true)
    }

    pub fn query(&mut self, q: &ir::Query, has_parent: bool) -> Query {
        if super::out_of_stack() {
            return self.values_query(&[]);
        }
        // A data-modifying WITH query (only a function body or a rule has one).
        if let ir::SetExpr::Dml(stmt) = &q.body {
            return self.dml(stmt);
        }
        self.levels.push(Level::default());
        let names = match &q.body {
            ir::SetExpr::Select(s) => self.assign_names(&s.from),
            _ => VecDeque::new(),
        };
        let (ctes, recursive) = self.ctes(q.with.as_ref());
        let mut out = match &q.body {
            ir::SetExpr::Select(s) => self.select_query(s, q, names),
            ir::SetExpr::SetOp { .. } => self.setop_query(&q.body, q),
            ir::SetExpr::Values(rows) => self.values_with_options(rows, q),
            // Handled above.
            ir::SetExpr::Dml(_) => self.values_query(&[]),
            ir::SetExpr::Query(inner) => {
                // Only an operand of a set operation is one: the parser gives any other its clauses.
                self.levels.pop();
                return self.query(inner, has_parent);
            }
        };
        out.ctes = ctes;
        out.recursive = recursive;
        out.varprefix |= has_parent;
        self.levels.pop();
        out
    }

    pub(super) fn ctes(&mut self, with: Option<&ir::With>) -> (Vec<Cte>, bool) {
        let Some(with) = with else { return (Vec::new(), false) };
        self.level().cte_names = with.ctes.iter().map(|c| c.name.clone()).collect();
        let mut out = Vec::new();
        for cte in &with.ctes {
            if with.recursive {
                // The recursive term refers to the CTE itself: its columns come from the
                // non-recursive term, the whole left side of the outermost operation.
                let term = match &cte.query.body {
                    ir::SetExpr::SetOp { left, .. } => left,
                    body => body,
                };
                let seed = self.query(&ir::Query::from_body(term.clone()), true);
                let cols = cte_cols(&seed, &cte.columns);
                self.level().ctes.push(CteScope { name: cte.name.clone(), cols });
            }
            let query = self.query(&cte.query, true);
            let cols = cte_cols(&query, &cte.columns);
            let level = self.level();
            level.ctes.retain(|c| c.name != cte.name);
            level.ctes.push(CteScope { name: cte.name.clone(), cols });
            out.push(Cte { name: cte.name.clone(), colnames: cte.columns.clone(), materialized: cte.materialized, query });
        }
        (out, with.recursive)
    }

    fn limit_expr(&mut self, e: &ir::Expr) -> Node {
        let n = self.expr(e);
        coerce(n, &Type::Int8, -1, false)
    }

    /// The row locks `q` takes: one for each table and subquery of its FROM that a locking clause
    /// names (or all of them), as strong as the strongest (`transformLockingClause`).
    fn locks(&self, s: &ir::Select, q: &ir::Query, names: &VecDeque<String>) -> Vec<Lock> {
        if q.locking.is_empty() {
            return Vec::new();
        }
        let mut lockable = Vec::new();
        s.from.iter().for_each(|t| self.lockable(t, &mut lockable));
        let mut out: Vec<Lock> = Vec::new();
        for clause in &q.locking {
            let items = || lockable.iter().zip(names).filter_map(|(item, refname)| Some((item.as_ref()?, refname)));
            // A name means the first item it fits.
            let locked: Vec<&String> = if clause.of.is_empty() {
                items().map(|(_, refname)| refname).collect()
            } else {
                clause.of.iter().filter_map(|o| items().find(|(name, _)| o.base() == *name)).map(|(_, refname)| refname).collect()
            };
            for refname in locked {
                let rank = |s| match s {
                    ir::LockStrength::KeyShare => 0,
                    ir::LockStrength::Share => 1,
                    ir::LockStrength::NoKeyUpdate => 2,
                    ir::LockStrength::Update => 3,
                };
                match out.iter_mut().find(|l| l.refname == *refname) {
                    Some(l) => {
                        if rank(clause.strength) > rank(l.strength) {
                            l.strength = clause.strength;
                        }
                        l.nowait |= clause.nowait;
                        l.skip_locked |= clause.skip_locked;
                    }
                    None => out.push(Lock {
                        refname: refname.clone(),
                        strength: clause.strength,
                        nowait: clause.nowait,
                        skip_locked: clause.skip_locked,
                    }),
                }
            }
        }
        out
    }

    /// The names of the FROM items in `t`, in the order of [`base_refname`]; `None` for one that
    /// is not locked.
    fn lockable(&self, t: &ir::TableRef, out: &mut Vec<Option<String>>) {
        match t {
            ir::TableRef::Table { name, .. } if self.is_cte(name) => out.push(None),
            ir::TableRef::Function { .. } => out.push(None),
            ir::TableRef::Join { left, right, alias, .. } => {
                self.lockable(left, out);
                self.lockable(right, out);
                out.extend(alias.as_ref().map(|_| None));
            }
            _ => {
                let mut name = Vec::new();
                base_refname(t, &mut name);
                out.extend(name.into_iter().map(Some));
            }
        }
    }

    fn is_cte(&self, name: &ir::ObjectName) -> bool {
        name.0.len() == 1 && self.levels.iter().any(|l| l.ctes.iter().any(|c| c.name == name.base()))
    }

    /// The items of a FROM clause, their `*` columns (with those the query does not know) and the number of range-table entries.
    pub(super) fn build_from_items(
        &mut self,
        from: &[ir::TableRef],
        names: &mut VecDeque<String>,
    ) -> (Vec<FromItem>, Vec<(usize, usize)>, usize) {
        let first = names.clone();
        let built = self.build_once(from, names);
        let unique = self.level().dangerous_using && self.unique_using_names(from);
        // What a NATURAL JOIN merges is known only when both sides are, but they print with its names.
        let level = self.level();
        let merged = |c: &ScopeCol| level.join_names.iter().flatten().any(|n| n.name == c.name || n.shown == c.shown);
        let settled = level.join_names.iter().flatten().all(|n| n.name == n.shown)
            && level.rtes.iter().flat_map(|r| &r.cols).all(|c| c.name == c.shown || !merged(c))
            // The names a NATURAL JOIN merges are taken for the columns inside an aliased join.
            && !from.iter().any(|t| has_aliased_join_in_natural(t, false));
        if !unique && (settled || !from.iter().any(has_natural_join)) {
            return built;
        }
        level.rtes.clear();
        level.joins = 0;
        built.0.into_iter().for_each(|item| keep_subqueries(item, &mut level.kept));
        *names = first;
        self.build_once(from, names)
    }

    /// Makes the names of the merged columns unique in the level (`unique_using`): one of them prints without a
    /// relation. They are settled before those of any other column, so the joins are met once more, for their
    /// names only. Returns whether a name changes.
    fn unique_using_names(&mut self, from: &[ir::TableRef]) -> bool {
        let level = self.level();
        level.unique_using = Some(Vec::new());
        let before = level.join_names.clone();
        let mut join = 0;
        from.iter().for_each(|t| self.settle_joins(t, &mut join));
        let level = self.level();
        let unique = level.unique_using.as_deref().unwrap_or_default();
        level.own_names.iter().any(|n| unique.contains(n))
            || before.iter().flatten().zip(level.join_names.iter().flatten()).any(|(a, b)| a.shown != b.shown)
    }

    /// Settles the names that the joins in `t` merge columns under (`set_using_names`).
    fn settle_joins(&mut self, t: &ir::TableRef, join: &mut usize) {
        let ir::TableRef::Join { left, right, alias, .. } = t else { return };
        let merged: Vec<String> = self.level().join_names[*join].iter().map(|n| n.name.clone()).collect();
        let names = self.using_names(&merged, alias.as_ref());
        self.level().join_names[*join].clone_from(&names);
        *join += 1;
        let around = self.enter_join(names, alias.is_some());
        self.settle_joins(left, join);
        self.settle_joins(right, join);
        self.leave_join(around);
    }

    /// Adds the names a join merges columns under to those around its inputs. Returns what `leave_join` restores.
    fn enter_join(&mut self, merging: Vec<UsingName>, aliased: bool) -> (usize, usize) {
        let level = self.level();
        let around = (level.outer_using.len(), level.beyond_alias);
        if aliased {
            level.beyond_alias = around.0;
        }
        level.outer_using.extend(merging);
        around
    }

    fn leave_join(&mut self, (outer, beyond_alias): (usize, usize)) {
        let level = self.level();
        level.outer_using.truncate(outer);
        level.beyond_alias = beyond_alias;
    }

    fn build_once(&mut self, from: &[ir::TableRef], names: &mut VecDeque<String>) -> (Vec<FromItem>, Vec<(usize, usize)>, usize) {
        let (mut items, mut star, mut rtes) = (Vec::new(), Vec::new(), 0);
        for t in from {
            let b = self.build_from_item(t, names);
            items.push(b.item);
            star.extend(b.star);
            rtes += b.rtes;
        }
        (items, star, rtes)
    }

    /// Settles the names that the columns of a range-table entry print with (`set_using_names`,
    /// `set_relation_column_names`): one that a `JOIN ... USING` merges has the name in USING, and no two are the
    /// same. The first `settled` columns keep the names they have: those an aliased join merges. Returns them all
    /// if one is not the column's real name.
    fn settle_names(&mut self, cols: &mut [ScopeCol], settled: usize) -> Vec<String> {
        let level = self.level();
        let merging = &level.outer_using[level.beyond_alias..];
        let mut taken: Vec<String> = merging.iter().filter(|n| cols.iter().any(|c| c.name == n.name)).map(|n| n.shown.clone()).collect();
        let (merged, cols_left) = cols.split_at_mut(settled);
        taken.extend(merged.iter().map(|c| c.shown.clone()));
        // Those of a join that were added since the query was stored come after the ones it knows.
        let (known, added): (Vec<_>, Vec<_>) = cols_left.iter_mut().partition(|c| !is_unseen(&c.name));
        for c in known.into_iter().chain(added) {
            if let Some(n) = merging.iter().find(|n| n.name == c.name) {
                c.shown.clone_from(&n.shown);
                continue;
            }
            let base = c.shown.clone();
            let mut n = 1;
            let unique = level.unique_using.as_deref().unwrap_or_default();
            while taken.contains(&c.shown) || unique.contains(&c.shown) || level.outer_using.iter().any(|u| u.shown == c.shown) {
                c.shown = format!("{base}_{n}");
                n += 1;
            }
            taken.push(c.shown.clone());
            level.own_names.push(c.shown.clone());
        }
        if cols.iter().any(|c| c.shown != c.real) { cols.iter().map(|c| c.shown.clone()).collect() } else { Vec::new() }
    }

    /// The names that the columns a join merges print with (`set_using_names`): the one that a join around it
    /// gives the column, else its name in the join's alias, else the one in USING. No two are the same.
    fn using_names(&mut self, merged: &[String], alias: Option<&ir::TableAlias>) -> Vec<UsingName> {
        let level = self.level();
        let mut names: Vec<UsingName> = Vec::new();
        for (i, name) in merged.iter().enumerate() {
            let output = alias.and_then(|a| a.columns.get(i)).unwrap_or(name);
            let given = level.outer_using[level.beyond_alias..].iter().find(|n| n.name == *output);
            let mut shown = given.map_or_else(|| output.clone(), |n| n.shown.clone());
            let mut n = 1;
            let unique = level.unique_using.as_deref().unwrap_or_default();
            while given.is_none() && (unique.contains(&shown) || level.outer_using.iter().chain(&names).any(|u| u.shown == shown)) {
                shown = format!("{output}_{n}");
                n += 1;
            }
            if given.is_none()
                && let Some(unique) = &mut level.unique_using
            {
                unique.push(shown.clone());
            }
            names.push(UsingName { name: name.clone(), shown });
        }
        names
    }

    fn select_query(&mut self, s: &ir::Select, q: &ir::Query, mut names: VecDeque<String>) -> Query {
        let locks = self.locks(s, q, &names);
        let (from, star, rtes) = self.build_from_items(&s.from, &mut names);
        self.level().windows = s.windows.clone();
        let targets = self.targets(&s.projection, &star);
        let selection = s.selection.as_ref().map(|w| self.boolean(w));
        let group_by = s.group_by.iter().map(|g| self.group_key(g, &targets)).collect();
        let having = s.having.as_ref().map(|h| self.boolean(h));
        let distinct = match &s.distinct {
            ir::Distinct::All => DistinctKind::None,
            ir::Distinct::Distinct => DistinctKind::All,
            ir::Distinct::On(exprs) => DistinctKind::On(exprs.iter().map(|e| self.sort_key(e, &targets)).collect()),
        };
        let windows = s.windows.iter().map(|w| (w.name.clone(), self.window_spec(&w.spec))).collect();
        let order_by = q.order_by.iter().map(|o| self.query_sort(o, &targets)).collect();
        let limit = q.limit.as_ref().map(|l| self.limit_expr(l));
        let offset = q.offset.as_ref().map(|o| self.limit_expr(o));
        let columns = targets.iter().map(|t| OutCol { name: t.resname.clone(), ty: t.expr.ty(), typmod: t.expr.typmod() }).collect();
        let untyped = self.untyped_columns(s, q, &targets);
        let group_items = s.group_items.clone();
        let select = Select { distinct, targets, from, selection, group_by, group_items, having, windows };
        let body = Body::Select(Box::new(select));
        Query { order_by, limit, with_ties: q.with_ties, offset, locks, varprefix: rtes != 1, columns, untyped, ..Query::new(body) }
    }

    /// The columns of `s` that are just a string literal or NULL. One that is a DISTINCT, GROUP BY or ORDER BY
    /// key is text (`addTargetToSortList`).
    fn untyped_columns(&self, s: &ir::Select, q: &ir::Query, targets: &[Target]) -> Vec<usize> {
        let plain = s.projection.iter().all(|p| matches!(p, ir::SelectItem::Expr { .. }));
        if !plain || matches!(s.distinct, ir::Distinct::Distinct) {
            return Vec::new();
        }
        let on: &[ir::Expr] = if let ir::Distinct::On(exprs) = &s.distinct { exprs } else { &[] };
        let sorted = q.order_by.iter().map(|o| &o.expr).chain(on).filter_map(|e| sort_target(e, targets));
        let keys: Vec<usize> = s.group_by.iter().filter_map(|e| self.group_target(e, targets)).chain(sorted).collect();
        let literal = |p: &ir::SelectItem| {
            matches!(p, ir::SelectItem::Expr { expr: ir::Expr::Literal(ir::Literal::String(_) | ir::Literal::Null), .. })
        };
        s.projection.iter().enumerate().filter(|(i, p)| literal(p) && !keys.contains(i)).map(|(i, _)| i).collect()
    }

    fn setop_query(&mut self, body: &ir::SetExpr, q: &ir::Query) -> Query {
        let mut tree = self.set_tree(body);
        let types = type_literal_columns(&mut tree);
        let mut first = &tree;
        while let SetTree::Op { left, .. } = first {
            first = left;
        }
        let mut columns = match first {
            SetTree::Leaf(l) => l.columns.clone(),
            SetTree::Op { .. } => Vec::new(),
        };
        // The names are the first operand's, the types those of the whole operation.
        for (c, ty) in columns.iter_mut().zip(types) {
            c.ty = ty;
        }
        for (i, c) in columns.iter_mut().enumerate() {
            if !tree.all_leaves(&|q| q.columns.get(i).is_some_and(|o| o.ty == c.ty && o.typmod == c.typmod)) {
                c.typmod = -1;
            }
        }
        let order_by = q
            .order_by
            .iter()
            .map(|o| {
                let colno = match &o.expr {
                    ir::Expr::Literal(ir::Literal::Integer(n)) => n.clone(),
                    ir::Expr::Column(parts) => {
                        columns.iter().position(|c| Some(&c.name) == parts.last()).map_or_else(|| parts.join("."), |i| (i + 1).to_string())
                    }
                    other => super::print::expr_text(self.catalog, &self.expr(other)),
                };
                Sort {
                    expr: Node::Raw { text: colno, ty: Type::Unknown },
                    desc: o.desc,
                    using: o.using.clone(),
                    nulls_first: o.nulls_first,
                }
            })
            .collect();
        let limit = q.limit.as_ref().map(|l| self.limit_expr(l));
        let offset = q.offset.as_ref().map(|o| self.limit_expr(o));
        let body = Body::SetOp(Box::new(tree));
        Query { order_by, limit, with_ties: q.with_ties, offset, varprefix: true, columns, ..Query::new(body) }
    }

    fn set_tree(&mut self, body: &ir::SetExpr) -> SetTree {
        if super::out_of_stack() {
            return SetTree::Leaf(Box::new(self.values_query(&[])));
        }
        match body {
            ir::SetExpr::SetOp { op, all, left, right } => {
                SetTree::Op { op: *op, all: *all, left: Box::new(self.set_tree(left)), right: Box::new(self.set_tree(right)) }
            }
            // Parentheses alone make no subquery of a set operation (`transformSetOperationTree`).
            ir::SetExpr::Query(q) if matches!(q.body, ir::SetExpr::SetOp { .. }) && is_bare(q) => self.set_tree(&q.body),
            ir::SetExpr::Query(q) => SetTree::Leaf(Box::new(self.query(q, true))),
            other => SetTree::Leaf(Box::new(self.query(&ir::Query::from_body(other.clone()), true))),
        }
    }

    fn query_sort(&mut self, o: &ir::OrderByExpr, targets: &[Target]) -> Sort {
        Sort { expr: self.sort_key(&o.expr, targets), desc: o.desc, using: o.using.clone(), nulls_first: o.nulls_first }
    }

    /// `VALUES ... ORDER BY ... LIMIT ...`: a query of the columns of `"*VALUES*"`.
    fn values_with_options(&mut self, rows: &[Vec<ir::Expr>], q: &ir::Query) -> Query {
        let refname = self.unique_name(VALUES_NAME);
        let mut out = self.values_query(rows);
        let cols = out.columns.iter().map(|c| ScopeCol::new(&c.name, c.ty.clone(), c.typmod));
        let (_, star) = self.push_rte(VALUES_NAME.to_owned(), refname.clone(), cols.collect());
        let targets = self.targets(&[ir::SelectItem::Wildcard], &star);
        out.order_by = q.order_by.iter().map(|o| self.query_sort(o, &targets)).collect();
        out.limit = q.limit.as_ref().map(|l| self.limit_expr(l));
        out.with_ties = q.with_ties;
        out.offset = q.offset.as_ref().map(|o| self.limit_expr(o));
        let junk = out.order_by.iter().any(|s| !matches!(&s.expr, Node::Var { refname: r, .. } if *r == refname));
        if let Body::Values { refname: name, extra_keys, .. } = &mut out.body {
            (*name, *extra_keys) = (refname, junk);
        }
        out
    }

    fn values_query(&mut self, rows: &[Vec<ir::Expr>]) -> Query {
        let mut rows: Vec<Vec<Node>> = rows.iter().map(|r| r.iter().map(|e| self.expr(e)).collect()).collect();
        let width = rows.first().map_or(0, Vec::len);
        let mut columns = Vec::new();
        for i in 0..width {
            let types: Vec<Type> = rows.iter().filter_map(|r| r.get(i).map(Node::ty)).collect();
            let t = super::pg::common_type(&types);
            for r in &mut rows {
                if let Some(slot) = r.get_mut(i) {
                    let n = std::mem::replace(slot, Node::Raw { text: String::new(), ty: Type::Unknown });
                    *slot = coerce(n, &t, -1, false);
                }
            }
            let typmod = common_typmod(&t, rows.iter().filter_map(|r| r.get(i)));
            columns.push(OutCol { name: format!("column{}", i + 1), ty: t, typmod });
        }
        Query { columns, ..Query::new(Body::Values { rows, refname: VALUES_NAME.to_owned(), extra_keys: false }) }
    }

    pub(super) fn push_rte(&mut self, qualifier: String, refname: String, cols: Vec<ScopeCol>) -> (usize, Vec<(usize, usize)>) {
        let level = self.level();
        let idx = level.rtes.len();
        let star = (0..cols.len()).map(|c| (idx, c)).collect();
        level.rtes.push(Rte { qualifier, refname, cols, row_type: Type::Record, is_value: false });
        (idx, star)
    }

    /// The columns of a function item as the binder has them, with the type of its whole row, and
    /// whether that is its only column.
    fn function_columns(
        &self,
        item: &ir::TableRef,
        call: &ir::FunctionCall,
        alias: Option<&ir::TableAlias>,
        ordinality: bool,
    ) -> (Vec<ScopeCol>, Type, bool) {
        let binder = || crate::bind::Binder::new(self.catalog, &self.param_types);
        let items = self.function_items.get_or_init(|| self.root.map(|q| binder().function_items(q)).unwrap_or_default());
        let bound = items.get(&crate::bind::function_item_key(call)).cloned().or_else(|| {
            // A query inside another expression (a policy's) has only the scopes known here.
            let mut scopes: Vec<crate::bind::Scope> = self.levels.iter().map(binder_scope).collect();
            let left = scopes.pop().unwrap_or_default();
            binder().function_item_columns(item, scopes, &left).ok()
        });
        let cols = bound.unwrap_or_else(|| crate::functions::declared_columns(self.catalog, call, alias, ordinality));
        let whole = cols.iter().find(|c| c.whole_item);
        let (row_type, is_value) = whole.map_or((Type::Record, false), |c| (c.ty.clone(), !c.dropped));
        let shown = cols.into_iter().filter(|c| !c.dropped && !is_unseen(&c.name));
        // `(f).a` names the attribute as it is called now.
        let column = |c: crate::bind::ScopeCol| {
            let attribute = c.attribute_name();
            ScopeCol { attribute, aliased: c.aliased, ..ScopeCol::new(&c.name, c.ty, c.typmod) }
        };
        let cols = shown.map(column).collect();
        (cols, row_type, is_value)
    }

    pub(super) fn build_from_item(&mut self, t: &ir::TableRef, names: &mut VecDeque<String>) -> Built {
        match t {
            ir::TableRef::Table { name, alias, only, sample } => {
                let refname = names.pop_front().unwrap_or_default();
                let only = *only;
                let relname = self.relation_name(name);
                let schema = self.table_item_schema(name);
                let mut cols = self.relation_columns(name);
                let aliases = alias.as_ref().map(|a| a.columns.as_slice()).unwrap_or_default();
                match name.stored_columns() {
                    Some(stored) => {
                        let known: Vec<&String> = stored.iter().filter(|n| !n.is_empty()).collect();
                        for c in &mut cols {
                            if let Some(a) = known.iter().position(|n| **n == c.name).and_then(|i| aliases.get(i)) {
                                (c.name, c.shown) = (a.clone(), a.clone());
                            }
                        }
                    }
                    None => rename(&mut cols, aliases),
                }
                cols.iter_mut().for_each(|c| c.aliased = !aliases.is_empty());
                // One new name prints them all, and so does an alias list on a WITH query.
                let mut colaliases = self.settle_names(&mut cols, 0);
                if !aliases.is_empty() && self.is_cte(name) {
                    colaliases = cols.iter().map(|c| c.shown.clone()).collect();
                }
                let sample = sample.as_ref().map(|s| Sample {
                    method: s.method.clone(),
                    percent: coerce(self.expr(&s.percent), &Type::Float4, -1, false),
                    repeatable: s.repeatable.as_ref().map(|e| coerce(self.expr(e), &Type::Float8, -1, false)),
                });
                let qualifier = alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone());
                let print_alias = alias.is_some() || refname != relname;
                let (rte, star) = self.push_rte(qualifier, refname.clone(), cols);
                self.level().rtes[rte].row_type = self.relation_row_type(name);
                Built { item: FromItem::Rel { schema, relname, refname, print_alias, colaliases, only, sample }, star, rtes: 1 }
            }
            ir::TableRef::Subquery { query, alias, lateral } => {
                let refname = names.pop_front().unwrap_or_default();
                let kept = if *lateral { None } else { self.level().kept.pop_front() };
                let q = kept.unwrap_or_else(|| self.query(query, true));
                let mut cols: Vec<ScopeCol> = q.columns.iter().map(|c| ScopeCol::new(&c.name, c.ty.clone(), c.typmod)).collect();
                let aliases = alias.as_ref().map(|a| a.columns.clone()).unwrap_or_default();
                rename(&mut cols, &aliases);
                let mut colaliases = self.settle_names(&mut cols, 0);
                // A written alias list prints even if it changes no name.
                if !aliases.is_empty() {
                    colaliases = cols.iter().map(|c| c.shown.clone()).collect();
                }
                let qualifier = alias.as_ref().map_or_else(|| refname.clone(), |a| a.name.clone());
                let (_, star) = self.push_rte(qualifier, refname.clone(), cols);
                Built { item: FromItem::Sub { query: Box::new(q), refname, colaliases, lateral: *lateral }, star, rtes: 1 }
            }
            ir::TableRef::Function { call, alias, lateral, with_ordinality, .. } => {
                let refname = names.pop_front().unwrap_or_default();
                let node = self.function(call);
                let (mut cols, row_type, is_value) = self.function_columns(t, call, alias.as_ref(), *with_ordinality);
                self.settle_names(&mut cols, 0);
                let colnames = cols.iter().map(|c| c.shown.clone()).collect();
                let qualifier = alias.as_ref().map_or_else(|| refname.clone(), |a| a.name.clone());
                let (rte, star) = self.push_rte(qualifier, refname.clone(), cols);
                let item = &mut self.level().rtes[rte];
                (item.row_type, item.is_value) = (row_type, is_value);
                let item = FromItem::Func { call: node, refname, colnames, lateral: *lateral, ordinality: *with_ordinality };
                Built { item, star, rtes: 1 }
            }
            ir::TableRef::Join { left, right, kind, constraint, using_alias, alias } => {
                let first_rte = self.level().rtes.len();
                let b = self.join((left, right), *kind, constraint, using_alias.as_deref(), alias.as_ref(), names);
                match alias {
                    Some(a) => {
                        let refname = names.pop_front().unwrap_or_default();
                        self.alias_join(b, a, refname, first_rte)
                    }
                    None => b,
                }
            }
        }
    }

    fn join(
        &mut self,
        (left, right): (&ir::TableRef, &ir::TableRef),
        kind: ir::JoinKind,
        c: &ir::JoinConstraint,
        using_alias: Option<&str>,
        alias: Option<&ir::TableAlias>,
        names: &mut VecDeque<String>,
    ) -> Built {
        let level = self.level();
        let first = level.rtes.len();
        let join = level.joins;
        level.joins += 1;
        let known = match c {
            ir::JoinConstraint::Using(cols) => cols.clone(),
            _ => level.join_names.get(join).into_iter().flatten().map(|n| n.name.clone()).collect(),
        };
        // Names unique in the level were settled before this.
        let settled = level.unique_using.is_some().then(|| level.join_names[join].clone());
        let merging = settled.clone().unwrap_or_else(|| self.using_names(&known, alias));
        let around = self.enter_join(merging, alias.is_some());
        let l = self.build_from_item(left, names);
        let r = self.build_from_item(right, names);
        self.leave_join(around);
        let col_name = |a: &Self, (rte, col): (usize, usize)| a.level_ref().rtes[rte].cols[col].name.clone();
        let using: Vec<String> = match c {
            ir::JoinConstraint::Using(cols) => cols.clone(),
            ir::JoinConstraint::Natural => {
                let right_names: Vec<String> = r.star.iter().map(|&s| col_name(self, s)).collect();
                l.star.iter().map(|&s| col_name(self, s)).filter(|n| !is_unseen(n) && right_names.contains(n)).collect()
            }
            _ => Vec::new(),
        };
        let shown = settled.unwrap_or_else(|| self.using_names(&using, alias));
        let level = self.level();
        if level.join_names.len() <= join {
            level.join_names.resize(join + 1, Vec::new());
        }
        level.join_names[join].clone_from(&shown);
        let mut star: Vec<(usize, usize)> = Vec::new();
        for UsingName { name: u, shown } in &shown {
            let find = |a: &Self, star: &[(usize, usize)]| star.iter().copied().find(|&s| col_name(a, s) == *u);
            let (Some(lat), Some(rat)) = (find(self, &l.star), find(self, &r.star)) else { continue };
            let column = |a: &Self, (rte, col): (usize, usize)| a.level_ref().rtes[rte].cols[col].clone();
            let (lc, rc) = (column(self, lat), column(self, rat));
            let (source, mut merged) = merged_column(kind, (lat, lc), (rat, rc));
            merged.shown.clone_from(shown);
            // The columns it merges are only addressable qualified.
            let level = self.level();
            level.rtes[first..].iter_mut().flat_map(|r| &mut r.cols).filter(|c| c.name == *u).for_each(|c| c.hidden = true);
            level.dangerous_using |= source.is_none() && alias.is_none();
            match (source, using_alias) {
                (Some((rte, col)), alias) => {
                    level.rtes[rte].cols[col].hidden = false;
                    star.push((rte, col));
                    if let Some(alias) = alias {
                        // `j.k` names the input's column (ruleutils looks through the join alias var).
                        let refname = level.rtes[rte].refname.clone();
                        self.push_rte(alias.to_owned(), refname, vec![ScopeCol { hidden: true, ..merged }]);
                    }
                }
                // A join column, printed unqualified (an unnamed join has no refname).
                (None, alias) => {
                    let qualifier = alias.unwrap_or(HIDDEN_QUALIFIER).to_owned();
                    star.extend(self.push_rte(qualifier, String::new(), vec![merged]).1);
                }
            }
        }
        star.extend(l.star.iter().copied().filter(|&s| !using.contains(&col_name(self, s))));
        star.extend(r.star.iter().copied().filter(|&s| !using.contains(&col_name(self, s))));
        let on = match c {
            ir::JoinConstraint::On(e) => Some(self.boolean(e)),
            _ => None,
        };
        let kind = if kind == ir::JoinKind::Inner && on.is_none() && using.is_empty() { ir::JoinKind::Cross } else { kind };
        let using_alias = using_alias.map(str::to_owned);
        let using = shown.into_iter().map(|n| n.shown).collect();
        let item = FromItem::Join { left: Box::new(l.item), right: Box::new(r.item), kind, on, using, using_alias, alias: None };
        Built { item, star, rtes: l.rtes + r.rtes + 1 }
    }

    /// `(a JOIN b) AS j(x, ...)`: the join's columns are addressable only through `j`, and
    /// print as `j.x`, with `refname` for `j`.
    fn alias_join(&mut self, b: Built, a: &ir::TableAlias, refname: String, first: usize) -> Built {
        let mut cols: Vec<ScopeCol> = b.star.iter().map(|&(rte, col)| self.level_ref().rtes[rte].cols[col].clone()).collect();
        for c in &mut cols {
            c.real.clone_from(&c.shown);
            c.hidden = false;
        }
        rename(cols.iter_mut().filter(|c| !is_unseen(&c.name)), &a.columns);
        // The inputs already show the merged columns with the names the alias gives them.
        let merged = if let FromItem::Join { using, .. } = &b.item { using.len().min(cols.len()) } else { 0 };
        cols.iter_mut().take(merged).for_each(|c| c.shown.clone_from(&c.real));
        for rte in &mut self.level().rtes[first..] {
            rte.qualifier = HIDDEN_QUALIFIER.to_owned();
            rte.cols.iter_mut().for_each(|c| c.hidden = true);
        }
        // The column aliases print only if one of them is not the input's name.
        let colnames = self.settle_names(&mut cols, merged);
        let (_, star) = self.push_rte(a.name.clone(), refname.clone(), cols);
        let item = match b.item {
            FromItem::Join { left, right, kind, on, using, using_alias, .. } => {
                FromItem::Join { left, right, kind, on, using, using_alias, alias: Some((refname, colnames)) }
            }
            other => other,
        };
        Built { item, star, rtes: b.rtes }
    }

    fn level_ref(&self) -> &Level {
        &self.levels[self.levels.len() - 1]
    }

    /// What a FROM relation is called now. The query may have been stored under another name.
    pub(super) fn relation_name(&self, name: &ir::ObjectName) -> String {
        let renamed = name.relation_oid().and_then(|_| self.catalog.pinned_relation(name));
        renamed.map_or_else(|| name.base().to_owned(), |rel| rel.name().to_owned())
    }

    /// The schema a FROM relation prints with, if the display search path doesn't find it by
    /// name alone or a CTE has that name (a CTE never prints qualified).
    fn table_item_schema(&self, name: &ir::ObjectName) -> Option<String> {
        if self.is_cte(name) {
            return None;
        }
        // `generate_relation_name`: without its schema it would be the WITH query.
        let relname = self.relation_name(name);
        let hidden = self.levels.iter().any(|l| l.cte_names.contains(&relname));
        self.relation_schema(name, hidden)
    }

    /// The schema a relation prints with: always if `hidden`, else if the display search path doesn't find it by
    /// name alone. The target of a data-modifying statement cannot be a CTE, so none hides it.
    pub(super) fn relation_schema(&self, name: &ir::ObjectName, hidden: bool) -> Option<String> {
        let schema = match crate::catalog_views::from_relation(self.catalog, name).ok().flatten()? {
            FromRelation::System(schema) => schema.to_owned(),
            FromRelation::User(rel) => rel.schema().to_owned(),
        };
        let relname = self.relation_name(name);
        let visible = || crate::reg::relation_visible(self.catalog, &schema, &relname);
        let visible = match &self.display_path {
            Some(path) => pgmem_types::context::with_search_path(path, visible),
            None => visible(),
        };
        (!visible || hidden).then_some(schema)
    }

    /// The row type of a table or view; `record` for a CTE.
    pub(super) fn relation_row_type(&self, name: &ir::ObjectName) -> Type {
        let cte = self.is_cte(name);
        match self.catalog.lookup_relation(name).ok().flatten() {
            Some(rel) if !cte => Type::Composite(crate::catalog_views::rowtype_oid_of(rel.oid())),
            _ => Type::Record,
        }
    }

    /// Columns of a relation named in FROM: a CTE, a table or a view.
    pub(super) fn relation_columns(&self, name: &ir::ObjectName) -> Vec<ScopeCol> {
        let named = |slot: usize, now: &str, ty: Type, typmod: i32| {
            let mut col = ScopeCol::new(now, ty, typmod);
            if let Some(stored) = name.stored_columns() {
                col.name = crate::stored_names::name_in(stored, slot);
            }
            col
        };
        if name.0.len() == 1
            && let Some(cte) = self.levels.iter().rev().find_map(|l| l.ctes.iter().find(|c| c.name == name.base()))
        {
            return cte.cols.clone();
        }
        let rel = match crate::catalog_views::from_relation(self.catalog, name).ok().flatten() {
            Some(FromRelation::System(schema)) => {
                let columns = crate::catalog_views::lookup(schema, name.base()).map(|v| v.columns).unwrap_or_default();
                return columns.into_iter().map(|(n, ty)| ScopeCol::new(&n, ty, -1)).collect();
            }
            Some(FromRelation::User(rel)) => Some(rel),
            None => None,
        };
        if let Some(pgmem_catalog::Relation::Table(t)) = &rel {
            return t.live_columns().map(|(slot, c)| named(slot, &c.name, c.ty.clone(), c.typmod)).collect();
        }
        if let Some(pgmem_catalog::Relation::View(v)) = &rel {
            // Its stored types: the query binds to other relations on a `search_path` that isn't its own.
            return v
                .columns
                .iter()
                .zip(&v.column_types)
                .enumerate()
                .map(|(i, (n, (ty, typmod)))| named(i, n, ty.clone(), *typmod))
                .collect();
        }
        Vec::new()
    }

    pub(super) fn targets(&mut self, items: &[ir::SelectItem], star: &[(usize, usize)]) -> Vec<Target> {
        let mut out = Vec::new();
        for item in items {
            match item {
                ir::SelectItem::Wildcard => {
                    let rtes = &self.level_ref().rtes;
                    let known = star.iter().filter(|(rte, col)| !is_unseen(&rtes[*rte].cols[*col].name));
                    out.extend(known.map(|&(rte, col)| self.var_target(rte, col)));
                }
                ir::SelectItem::QualifiedWildcard(name) => {
                    if !self.level_ref().rtes.iter().any(|r| r.qualifier == name.base()) {
                        self.argument_targets(name, &mut out);
                    }
                    let level = self.level_ref();
                    // The columns under a USING alias are entries of their own.
                    for (rte, r) in level.rtes.iter().enumerate().filter(|(_, r)| r.qualifier == name.base()) {
                        let known = (0..r.cols.len()).filter(|col| !is_unseen(&r.cols[*col].name));
                        out.extend(known.map(|col| self.var_target(rte, col)));
                    }
                }
                ir::SelectItem::FieldStar(expr) => {
                    let inner = self.expr(expr);
                    // `(n).*` stays where columns of `n` have one name (`expand_stars`): it is `n.*`.
                    if let Some(r) = super::node::whole_row_name(&inner, expr).and_then(|name| self.item(name)) {
                        let known = r.cols.iter().filter(|c| !is_unseen(&c.name));
                        out.extend(known.map(|c| Target { expr: c.var(&r.refname), resname: c.name.clone() }));
                        continue;
                    }
                    let text = format!("({}).*", super::print::expr_text(self.catalog, &inner));
                    out.push(Target { expr: Node::Raw { text, ty: Type::Unknown }, resname: "?column?".into() });
                }
                ir::SelectItem::Expr { expr, alias } => {
                    let n = self.expr(expr);
                    // Unknown-typed outputs resolve to text (`resolveTargetListUnknowns`).
                    let keep = self.keep_unknown == Some(self.levels.len());
                    let n = if !keep && n.ty() == Type::Unknown && matches!(n, Node::Const { .. }) {
                        coerce(n, &Type::Text, -1, false)
                    } else {
                        n
                    };
                    let resname = alias.clone().unwrap_or_else(|| crate::bind::output_name(expr));
                    out.push(Target { expr: n, resname });
                }
            }
        }
        out
    }

    /// The fields of the function's argument `name`, for `name.*`.
    fn argument_targets(&mut self, name: &ir::ObjectName, out: &mut Vec<Target>) {
        let whole = ir::Expr::Column(name.0.clone());
        let Type::Composite(oid) = self.expr(&whole).ty().base() else { return };
        for f in crate::usertypes::composite_fields(oid) {
            let field = ir::Expr::FieldAccess { expr: Box::new(whole.clone()), field: f.name.clone() };
            out.push(Target { expr: self.expr(&field), resname: f.name });
        }
    }

    fn var_target(&self, rte: usize, col: usize) -> Target {
        let r = &self.level_ref().rtes[rte];
        let c = &r.cols[col];
        Target { expr: c.var(&r.refname), resname: c.name.clone() }
    }

    fn resolvable_in_from(&self, name: &str) -> bool {
        self.level_ref().rtes.iter().any(|r| r.cols.iter().any(|c| c.name == name && !c.hidden))
    }

    /// A GROUP BY item: a select-list position, an input column, or an output column name.
    fn group_key(&mut self, e: &ir::Expr, targets: &[Target]) -> Node {
        match self.group_target(e, targets) {
            Some(i) => targets[i].expr.clone(),
            None => self.as_target(e, targets),
        }
    }

    /// The target that a GROUP BY item names.
    fn group_target(&self, e: &ir::Expr, targets: &[Target]) -> Option<usize> {
        match e {
            ir::Expr::Column(parts) if parts.len() == 1 && self.resolvable_in_from(&parts[0]) => None,
            _ => sort_target(e, targets),
        }
    }

    /// An ORDER BY / DISTINCT ON item: a select-list position or output name, else an expression.
    fn sort_key(&mut self, e: &ir::Expr, targets: &[Target]) -> Node {
        match sort_target(e, targets) {
            Some(i) => targets[i].expr.clone(),
            None => self.as_target(e, targets),
        }
    }

    /// A key that repeats a target is that target, printed as it was written there:
    /// `SELECT SUBSTRING(s FROM 2) ... GROUP BY substring(s, 2)`.
    fn as_target(&mut self, e: &ir::Expr, targets: &[Target]) -> Node {
        let n = self.expr(e);
        let Node::Func { name, user, args, variadic, .. } = &n else { return n };
        let text = |args: &[Node]| args.iter().map(|a| super::print::expr_text(self.catalog, a)).collect::<Vec<_>>();
        let oid = |user: &Option<std::sync::Arc<pgmem_catalog::FunctionDef>>| user.as_ref().map(|f| f.oid);
        let same = |t: &&Target| match &t.expr {
            Node::Func { name: n, user: u, args: a, variadic: v, .. } => {
                n == name && oid(u) == oid(user) && v == variadic && a.len() == args.len() && text(a) == text(args)
            }
            _ => false,
        };
        targets.iter().find(same).map(|t| t.expr.clone()).unwrap_or(n)
    }
}

/// The target that an ORDER BY / DISTINCT ON item names, by its position or output name.
fn sort_target(e: &ir::Expr, targets: &[Target]) -> Option<usize> {
    match e {
        ir::Expr::Literal(ir::Literal::Integer(n)) => n.parse::<usize>().ok()?.checked_sub(1).filter(|i| *i < targets.len()),
        ir::Expr::Column(parts) if parts.len() == 1 => targets.iter().position(|t| t.resname == parts[0]),
        _ => None,
    }
}

/// `buildMergedJoinVar`: the column a USING column of a join reads, if it is just one of its
/// inputs', and the merged column. It is neither input when they are coalesced or converted.
fn merged_column<At>(kind: ir::JoinKind, (lat, l): (At, ScopeCol), (rat, r): (At, ScopeCol)) -> (Option<At>, ScopeCol) {
    let ty = super::pg::common_type(&[l.ty.clone(), r.ty.clone()]);
    let typmod = if l.ty == ty && r.ty == ty && l.typmod == r.typmod { l.typmod } else { -1 };
    let as_is = |c: &ScopeCol| c.ty == ty && c.typmod == typmod;
    let source = match kind {
        ir::JoinKind::Full => None,
        ir::JoinKind::Right => as_is(&r).then_some(rat),
        ir::JoinKind::Left => as_is(&l).then_some(lat),
        ir::JoinKind::Inner | ir::JoinKind::Cross if as_is(&l) => Some(lat),
        ir::JoinKind::Inner | ir::JoinKind::Cross => as_is(&r).then_some(rat),
    };
    (source, ScopeCol::new(&l.name, ty, typmod))
}

/// The columns of a query level as the binder's scope.
fn binder_scope(level: &Level) -> crate::bind::Scope {
    let cols = level.rtes.iter().flat_map(|r| {
        r.cols.iter().map(|c| {
            let mut col = crate::bind::ScopeCol::new(Some(r.qualifier.clone()), c.name.clone(), c.ty.clone());
            col.typmod = c.typmod;
            col.hidden_unqualified = c.hidden;
            col.whole_item = r.is_value;
            col
        })
    });
    crate::bind::Scope::from_cols(cols.collect())
}

fn rename<'a>(cols: impl IntoIterator<Item = &'a mut ScopeCol>, aliases: &[String]) {
    for (c, a) in cols.into_iter().zip(aliases) {
        (c.name, c.shown) = (a.clone(), a.clone());
    }
}

fn cte_cols(q: &Query, aliases: &[String]) -> Vec<ScopeCol> {
    let mut cols: Vec<ScopeCol> = q.columns.iter().map(|c| ScopeCol::new(&c.name, c.ty.clone(), c.typmod)).collect();
    rename(&mut cols, aliases);
    cols.iter_mut().for_each(|c| c.real.clone_from(&c.name));
    cols
}

/// Whether `q` is its body alone, without a clause of its own.
fn is_bare(q: &ir::Query) -> bool {
    q.with.is_none() && q.order_by.is_empty() && q.limit.is_none() && q.offset.is_none() && q.locking.is_empty()
}
