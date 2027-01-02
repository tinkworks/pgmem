//! `pg_depend` and `pg_rewrite`, and the object-address functions that name what they point
//! at (`pg_describe_object`, `pg_identify_object`, `pg_identify_object_as_address`).
//!
//! Dependencies are derived from the catalog the way Postgres 18 records them when the objects
//! are created: references to pinned (builtin) objects are not recorded. pgmem models no toast
//! tables and no internal RI triggers, so their rows are missing.

use super::model::{
    ATTRDEF_CLASS_OID, CLASS_CLASS_OID, CONSTRAINT_CLASS_OID, INFORMATION_SCHEMA_NAMESPACE_OID, Model, NAMESPACE_CLASS_OID, PROC_CLASS_OID,
    TRIGGER_CLASS_OID, attrdef_oid, rowtype_array_oid, rowtype_oid, rowtype_relid,
};
use super::{FromRelation, Spec, boolean, ch, name, oid, snapshot, txt};
use crate::bind::ddl::column_collation_oid;
use crate::bind::{Binder, Ctx, FunctionItems, Level, Scope, ScopeCol, expr_key, function_item_key, output_name};
use crate::eval::EvalCtx;
use crate::funcs::string::quote_ident;
use crate::opclass::{OPCLASS_CLASS_OID, OPFAMILY_CLASS_OID};
use crate::operators::{self, OPERATOR_CLASS_OID};
use crate::plan::Row;
use crate::rls::POLICY_CLASS_OID;
use crate::rules::RETURN_RULE;
use crate::statistics::STATISTIC_EXT_CLASS_OID;
use crate::typeddl::FIRST_UNPINNED_OID;
use crate::usercast::CAST_CLASS_OID;
use pgmem_catalog::{
    ArgMode, Catalog, ColumnDef, ConstraintKind, ExtMemberClass, FIRST_USER_OID, FuncArg, FuncReturn, MatView, Oid,
    PG_CATALOG_NAMESPACE_OID, PartitionKeyPart, QueryContext, Relation, TableDef, TypeDefKind, ViewDef,
};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Type, Value};
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

pub const TYPE_CLASS_OID: Oid = 1247;
pub const REWRITE_CLASS_OID: Oid = 2618;
pub const LANGUAGE_CLASS_OID: Oid = 2612;
pub const EXTENSION_CLASS_OID: Oid = 3079;
pub const COLLATION_CLASS_OID: Oid = 3456;
pub const EVENT_TRIGGER_CLASS_OID: Oid = 3466;
pub const PLPGSQL_LANGUAGE_OID: Oid = 13_627;
/// The built-in plpgsql extension's `pg_extension` OID.
pub const PLPGSQL_EXTENSION_OID: Oid = 13_623;
const PG_TOAST_NAMESPACE_OID: Oid = 99;

const RULE_OID_BASE: Oid = 0x3000_0000;

/// The OID of a view's (or materialized view's) `_RETURN` rule.
pub fn rule_oid(relation: Oid) -> Oid {
    RULE_OID_BASE.wrapping_add(relation)
}

/// The relation whose row type (or row type's array) has OID `type_oid`: (relation, is array).
pub(crate) fn rowtype_relation(catalog: &Catalog, type_oid: Oid) -> Option<(Oid, bool)> {
    let (rel, array) = rowtype_relid(type_oid)?;
    let exists = catalog.table_by_oid(rel).is_some() || catalog.views().any(|v| v.oid == rel);
    exists.then_some((rel, array))
}

/// The `pg_type` OID of a column or argument type.
fn type_oid(catalog: &Catalog, ty: &Type) -> Oid {
    match ty {
        Type::Array(e) => match e.as_ref() {
            Type::Enum(o) | Type::Domain(o) | Type::Composite(o) | Type::Range(o) | Type::Multirange(o) => match catalog.type_by_oid(*o) {
                Some(t) => t.array_oid,
                None if let Some((rel, false)) = rowtype_relid(*o) => rowtype_array_oid(rel),
                None => ty.oid(),
            },
            _ => ty.oid(),
        },
        other => other.oid(),
    }
}

/// Types Postgres records dependencies on (builtin types are pinned).
fn user_type(o: Oid) -> bool {
    o >= FIRST_USER_OID
}

// ---------------------------------------------------------------------------------------------
// What an expression or query refers to
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Refs {
    /// Relations read (in FROM, or named by a regclass constant).
    rels: Vec<Oid>,
    /// (relation, attnum) of the columns referenced.
    cols: Vec<(Oid, i32)>,
    /// User functions, and the operators of extensions.
    funcs: Vec<Oid>,
    types: Vec<Oid>,
    /// User collations named by COLLATE or a `regcollation` constant.
    collations: Vec<Oid>,
    /// Schemas named by `regnamespace` constants.
    schemas: Vec<Oid>,
    /// Constraints named by ON CONFLICT.
    constraints: Vec<Oid>,
}

impl Refs {
    fn extend(&mut self, other: Refs) {
        other.rels.into_iter().for_each(|x| push(&mut self.rels, x));
        other.cols.into_iter().for_each(|x| push(&mut self.cols, x));
        other.funcs.into_iter().for_each(|x| push(&mut self.funcs, x));
        other.types.into_iter().for_each(|x| push(&mut self.types, x));
        other.collations.into_iter().for_each(|x| push(&mut self.collations, x));
        other.schemas.into_iter().for_each(|x| push(&mut self.schemas, x));
        other.constraints.into_iter().for_each(|x| push(&mut self.constraints, x));
    }

    /// Adds the user object that a constant names, if it is one of these.
    fn constant(&mut self, catalog: &Catalog, o: Oid) -> bool {
        let to = if catalog.function_by_oid(o).is_some() {
            &mut self.funcs
        } else if catalog.type_by_oid(o).is_some() || rowtype_relation(catalog, o).is_some() {
            &mut self.types
        } else if catalog.collation_by_oid(o).is_some() {
            &mut self.collations
        } else if catalog.schema_by_oid(o).is_some() {
            &mut self.schemas
        } else {
            return false;
        };
        push(to, o);
        true
    }
}

fn push<T: PartialEq>(v: &mut Vec<T>, x: T) {
    if !v.contains(&x) {
        v.push(x);
    }
}

/// A FROM item: its name and columns.
#[derive(Clone)]
struct Item {
    alias: String,
    rel: Option<Oid>,
    cols: Vec<ItemColumn>,
}

#[derive(Clone)]
struct ItemColumn {
    name: String,
    /// What `(t).c` goes by: what a relation's column is called now, or its name here if `t` has column aliases.
    now: String,
    /// The relation column (relation, attnum) it is, if it isn't derived.
    source: Option<(Oid, i32)>,
    /// `JOIN ... USING` merged it into the left side's column: `*` leaves it out.
    merged: bool,
}

impl ItemColumn {
    fn new(name: &str, source: Option<(Oid, i32)>) -> ItemColumn {
        ItemColumn { name: name.to_owned(), now: name.to_owned(), source, merged: false }
    }
}

struct Analyzer<'a> {
    catalog: &'a Catalog,
    refs: Refs,
    ctes: Vec<(String, Vec<String>)>,
    /// The functions the expression calls, when they were recorded as it was stored. Otherwise a call
    /// is taken for the first function of its name that takes as many arguments.
    pinned: Option<&'a [Oid]>,
    /// The query analyzed, when it is a whole one, and the columns of its function items.
    root: Option<&'a ir::Query>,
    function_items: OnceCell<FunctionItems>,
}

/// The columns of a CTE: its column list may be shorter than its query's columns.
fn listed(mut names: Vec<String>, columns: &[String]) -> Vec<String> {
    for (n, c) in names.iter_mut().zip(columns) {
        n.clone_from(c);
    }
    names.extend(columns.iter().skip(names.len()).cloned());
    names
}

fn input_args(f: &pgmem_catalog::FunctionDef) -> Vec<&FuncArg> {
    f.args.iter().filter(|a| a.mode.is_input()).collect()
}

impl<'a> Analyzer<'a> {
    fn new(catalog: &'a Catalog) -> Analyzer<'a> {
        Analyzer { catalog, refs: Refs::default(), ctes: Vec::new(), pinned: None, root: None, function_items: OnceCell::new() }
    }

    /// The WITH queries of a statement, which stay in scope.
    fn with(&mut self, with: Option<&ir::With>, outer: &[Vec<Item>]) {
        if let Some(w) = with {
            for c in &w.ctes {
                if w.recursive {
                    let cols = listed(self.seed_names(&c.query, outer), &c.columns);
                    self.ctes.push((c.name.clone(), cols));
                }
                let cols = listed(self.query(&c.query, outer), &c.columns);
                if w.recursive {
                    self.ctes.pop();
                }
                self.ctes.push((c.name.clone(), cols));
            }
        }
    }

    /// An action of a rule or a statement of a SQL-standard body; returns the names of its result columns.
    fn statement(&mut self, s: &ir::Statement, outer: &[Vec<Item>]) -> Vec<String> {
        let depth = self.ctes.len();
        let (with, table, alias, from) = match s {
            ir::Statement::Query(q) => return self.query(q, outer),
            ir::Statement::Insert(i) => (&i.with, &i.table, &i.alias, &[][..]),
            ir::Statement::Update(u) => (&u.with, &u.table, &u.alias, u.from.as_slice()),
            ir::Statement::Delete(d) => (&d.with, &d.table, &d.alias, d.using.as_slice()),
            ir::Statement::Merge(m) => (&m.with, &m.table, &m.alias, std::slice::from_ref(&m.source)),
            _ => return Vec::new(),
        };
        self.with(with.as_ref(), outer);
        let mut items = Vec::new();
        let alias = alias.as_ref().map(|a| ir::TableAlias { name: a.clone(), columns: Vec::new(), column_types: Vec::new() });
        self.table_ref(&ir::TableRef::Table { name: table.clone(), alias, only: false, sample: None }, outer, &mut items);
        let Some(target) = items.first().cloned() else { return Vec::new() };
        from.iter().for_each(|t| self.table_ref(t, outer, &mut items));
        let mut levels = outer.to_vec();
        levels.push(items.clone());
        let returning = match s {
            ir::Statement::Insert(i) => {
                self.insert(i, &target, outer, &levels);
                &i.returning
            }
            ir::Statement::Update(u) => {
                self.assignments(&u.assignments, &target, &levels);
                u.selection.iter().for_each(|e| self.expr(e, &levels));
                &u.returning
            }
            ir::Statement::Delete(d) => {
                d.selection.iter().for_each(|e| self.expr(e, &levels));
                &d.returning
            }
            ir::Statement::Merge(m) => {
                self.expr(&m.on, &levels);
                m.clauses.iter().for_each(|c| self.merge_when(c, &levels));
                // `*` has the columns of the source first.
                items.rotate_left(1);
                &m.returning
            }
            _ => return Vec::new(),
        };
        let names = self.projection(returning, &items, &levels);
        self.ctes.truncate(depth);
        names
    }

    /// PostgreSQL does not record the columns that a `MERGE` writes to.
    fn merge_when(&mut self, when: &ir::MergeWhen, levels: &[Vec<Item>]) {
        when.condition.iter().for_each(|e| self.expr(e, levels));
        match &when.action {
            ir::MergeAction::Update(assignments) => assignments.iter().for_each(|a| self.expr(&a.value, levels)),
            ir::MergeAction::Insert { values, .. } => values.iter().flatten().for_each(|e| self.expr(e, levels)),
            ir::MergeAction::Delete | ir::MergeAction::DoNothing => {}
        }
    }

    /// The columns of `target` that an INSERT of `width` values writes to: those in `columns`, or else the first ones.
    fn inserted<'e>(&mut self, target: &Item, columns: &[String], width: usize, rows: impl Iterator<Item = &'e [ir::Expr]>) {
        let first = || target.cols.iter().take(width).map(|c| c.name.clone()).collect();
        let columns: Vec<String> = if columns.is_empty() { first() } else { columns.to_vec() };
        columns.iter().for_each(|c| self.written(target, c, None));
        for row in rows {
            columns.iter().zip(row).for_each(|(c, e)| self.written(target, c, Some(e)));
        }
    }

    fn insert(&mut self, i: &ir::Insert, target: &Item, outer: &[Vec<Item>], levels: &[Vec<Item>]) {
        match &i.source {
            ir::InsertSource::Values(rows) => {
                rows.iter().flatten().for_each(|e| self.expr(e, outer));
                self.inserted(target, &i.columns, rows.first().map_or(0, Vec::len), rows.iter().map(Vec::as_slice));
            }
            ir::InsertSource::Query(q) => {
                let width = self.query(q, outer).len();
                self.inserted(target, &i.columns, width, std::iter::empty());
            }
            ir::InsertSource::DefaultValues => {}
        }
        let Some(conflict) = &i.on_conflict else { return };
        match &conflict.target {
            ir::ConflictTarget::None => {}
            ir::ConflictTarget::Columns { columns, exprs, selection } => {
                columns.iter().for_each(|c| self.written(target, c, None));
                exprs.iter().chain(selection).for_each(|e| self.expr(e, levels));
            }
            ir::ConflictTarget::Constraint(name) => {
                let table = target.rel.and_then(|o| self.catalog.table_by_oid(o));
                if let Some(c) = table.and_then(|t| t.constraints.iter().find(|c| c.name == *name)) {
                    push(&mut self.refs.constraints, c.oid);
                }
            }
        }
        if let ir::ConflictAction::Update { assignments, selection } = &conflict.action {
            // `excluded` is a range-table entry with every column.
            self.all_columns(target);
            let mut levels = levels.to_vec();
            if let Some(last) = levels.last_mut() {
                last.push(Item { alias: "excluded".to_owned(), ..target.clone() });
            }
            self.assignments(assignments, target, &levels);
            selection.iter().for_each(|e| self.expr(e, &levels));
        }
    }

    fn assignments(&mut self, list: &[ir::Assignment], target: &Item, levels: &[Vec<Item>]) {
        for a in list {
            self.expr(&a.value, levels);
            for c in &a.columns {
                let whole = a.columns.len() == 1 && c.len() == 1;
                c.first().into_iter().for_each(|c| self.written(target, c, whole.then_some(&a.value)));
            }
        }
    }

    /// Column `name` of `target`, which `value` is stored in: an untyped constant or `ROW(...)` takes its type.
    fn written(&mut self, target: &Item, name: &str, value: Option<&ir::Expr>) {
        let Some((rel, attnum)) = find_column(std::slice::from_ref(target), name) else { return };
        push(&mut self.refs.cols, (rel, attnum));
        let slot = usize::try_from(attnum).ok().and_then(|n| n.checked_sub(1));
        if matches!(value, Some(ir::Expr::Literal(ir::Literal::String(_)) | ir::Expr::Row(_)))
            && let Some(ty) = slot.and_then(|s| self.catalog.table_by_oid(rel)?.columns.get(s)).map(|c| type_oid(self.catalog, &c.ty))
            && user_type(ty)
        {
            push(&mut self.refs.types, ty);
        }
    }

    fn query(&mut self, q: &ir::Query, outer: &[Vec<Item>]) -> Vec<String> {
        let depth = self.ctes.len();
        self.with(q.with.as_ref(), outer);
        let names = self.set(&q.body, outer, &q.order_by);
        for e in q.limit.iter().chain(q.offset.iter()) {
            self.expr(e, outer);
        }
        self.ctes.truncate(depth);
        names
    }

    /// The columns of recursive CTE `q` as its recursive term sees them: those of the first term.
    fn seed_names(&mut self, q: &ir::Query, outer: &[Vec<Item>]) -> Vec<String> {
        let mut first = &q.body;
        while let ir::SetExpr::SetOp { left, .. } = first {
            first = left;
        }
        let mut seed = ir::Query::from_body(first.clone());
        seed.with.clone_from(&q.with);
        // What it references is recorded when the whole CTE is analyzed.
        let refs = std::mem::take(&mut self.refs);
        let names = self.query(&seed, outer);
        self.refs = refs;
        names
    }

    fn set(&mut self, s: &ir::SetExpr, outer: &[Vec<Item>], order_by: &[ir::OrderByExpr]) -> Vec<String> {
        match s {
            ir::SetExpr::Select(sel) => self.select(sel, outer, order_by),
            ir::SetExpr::Values(rows) => {
                for e in rows.iter().flatten() {
                    self.expr(e, outer);
                }
                (1..=rows.first().map_or(0, Vec::len)).map(|i| format!("column{i}")).collect()
            }
            ir::SetExpr::SetOp { left, right, .. } => {
                let names = self.set(left, outer, &[]);
                self.set(right, outer, &[]);
                names
            }
            ir::SetExpr::Query(q) => self.query(q, outer),
            ir::SetExpr::Dml(s) => self.statement(s, outer),
        }
    }

    fn select(&mut self, sel: &ir::Select, outer: &[Vec<Item>], order_by: &[ir::OrderByExpr]) -> Vec<String> {
        let mut items = Vec::new();
        for t in &sel.from {
            self.table_ref(t, outer, &mut items);
        }
        let mut levels = outer.to_vec();
        levels.push(items.clone());
        let names = self.projection(&sel.projection, &items, &levels);
        let mut exprs: Vec<&ir::Expr> = sel.selection.iter().chain(sel.having.iter()).collect();
        // A bare name in GROUP BY is a column of FROM, then an output column, then one of an outer query.
        let is_input = |c: &String| levels.last().is_some_and(|items| items.iter().any(|i| i.cols.iter().any(|x| x.name == *c)));
        exprs.extend(
            sel.group_by
                .iter()
                .filter(|e| !matches!(e, ir::Expr::Column(parts) if matches!(parts.as_slice(), [c] if names.contains(c) && !is_input(c)))),
        );
        // A bare name in ORDER BY or DISTINCT ON is an output column first.
        let is_output = |e: &ir::Expr| matches!(e, ir::Expr::Column(parts) if matches!(parts.as_slice(), [c] if names.contains(c)));
        if let ir::Distinct::On(on) = &sel.distinct {
            exprs.extend(on.iter().filter(|e| !is_output(e)));
        }
        for w in &sel.windows {
            exprs.extend(w.spec.partition_by.iter());
            exprs.extend(w.spec.order_by.iter().map(|o| &o.expr));
        }
        exprs.extend(order_by.iter().map(|o| &o.expr).filter(|e| !is_output(e)));
        for e in exprs {
            self.expr(e, &levels);
        }
        names
    }

    /// A select list or RETURNING list over `items`, the last of `levels`; returns its names.
    fn projection(&mut self, list: &[ir::SelectItem], items: &[Item], levels: &[Vec<Item>]) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for p in list {
            match p {
                ir::SelectItem::Expr { expr, alias } => {
                    self.expr(expr, levels);
                    names.push(alias.clone().unwrap_or_else(|| output_name(expr)));
                }
                ir::SelectItem::Wildcard => {
                    for it in items {
                        let mut shown = it.clone();
                        shown.cols.retain(|c| !c.merged);
                        names.extend(self.all_columns(&shown));
                    }
                }
                ir::SelectItem::QualifiedWildcard(n) => {
                    if let Some(it) = self.item_named(levels, &n.0) {
                        names.extend(self.all_columns(it));
                    }
                }
                ir::SelectItem::FieldStar(e) => {
                    self.expr(e, levels);
                    // `(t).*` of a FROM item is `t.*`.
                    if let ir::Expr::Column(parts) = e
                        && self.resolve_column(levels, parts).is_none()
                        && let Some(it) = self.item_named(levels, parts)
                    {
                        names.extend(self.all_columns(it));
                    } else if let Some(fields) = self.bound_columns().get(&expr_key(e)) {
                        names.extend(fields.iter().map(|c| c.name.clone()));
                    }
                }
            }
        }
        names
    }

    /// The columns of `it`, all read by a `*`.
    fn all_columns(&mut self, it: &Item) -> Vec<String> {
        for column in it.cols.iter().filter_map(|c| c.source) {
            push(&mut self.refs.cols, column);
        }
        it.cols.iter().map(|c| c.name.clone()).collect()
    }

    fn table_ref(&mut self, t: &ir::TableRef, outer: &[Vec<Item>], items: &mut Vec<Item>) {
        let rename = |cols: &mut Vec<ItemColumn>, alias: Option<&ir::TableAlias>| {
            if let Some(a) = alias {
                for (c, n) in cols.iter_mut().zip(&a.columns) {
                    c.name.clone_from(n);
                    c.now.clone_from(n);
                }
            }
        };
        match t {
            ir::TableRef::Table { name, alias, .. } => {
                let alias_name = alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone());
                if name.0.len() == 1
                    && let Some((_, cols)) = self.ctes.iter().rev().find(|(n, _)| n == name.base())
                {
                    let mut cols: Vec<ItemColumn> = cols.iter().map(|c| ItemColumn::new(c, None)).collect();
                    rename(&mut cols, alias.as_ref());
                    items.push(Item { alias: alias_name, rel: None, cols });
                    return;
                }
                let rel = match crate::catalog_views::from_relation(self.catalog, name) {
                    Ok(Some(FromRelation::User(rel))) => rel,
                    // Its columns hide those of outer queries; nothing depends on them.
                    Ok(Some(FromRelation::System(schema))) => {
                        let columns = crate::catalog_views::lookup(schema, name.base()).map(|v| v.columns).unwrap_or_default();
                        let mut cols: Vec<ItemColumn> = columns.iter().map(|(c, _)| ItemColumn::new(c, None)).collect();
                        rename(&mut cols, alias.as_ref());
                        items.push(Item { alias: alias_name, rel: None, cols });
                        return;
                    }
                    Ok(None) | Err(_) => return,
                };
                let column = |i: usize| Some((rel.oid(), attnum(i)));
                let aliases = alias.as_ref().map_or(&[][..], |a| &a.columns);
                if let Some(names) = crate::stored_names::of_item(name, aliases) {
                    let now = crate::stored_names::columns_of(&rel);
                    let known = names.iter().zip(&now).enumerate().filter(|(_, (stored, now))| !stored.is_empty() && !now.is_empty());
                    let column = |(i, (stored, now)): (usize, (&String, &String))| {
                        let now = if aliases.is_empty() { now } else { stored };
                        ItemColumn { now: now.clone(), ..ItemColumn::new(stored, column(i)) }
                    };
                    let cols = known.map(column).collect();
                    push(&mut self.refs.rels, rel.oid());
                    items.push(Item { alias: alias_name, rel: Some(rel.oid()), cols });
                    return;
                }
                let mut cols: Vec<ItemColumn> = match &rel {
                    Relation::Table(t) => t.live_columns().map(|(i, c)| ItemColumn::new(&c.name, column(i))).collect(),
                    Relation::View(v) => v.columns.iter().enumerate().map(|(i, c)| ItemColumn::new(c, column(i))).collect(),
                    Relation::Sequence(_) => {
                        ["last_value", "log_cnt", "is_called"].iter().enumerate().map(|(i, c)| ItemColumn::new(c, column(i))).collect()
                    }
                    Relation::Index { .. } => Vec::new(),
                };
                rename(&mut cols, alias.as_ref());
                push(&mut self.refs.rels, rel.oid());
                items.push(Item { alias: alias_name, rel: Some(rel.oid()), cols });
            }
            ir::TableRef::Subquery { query, alias, lateral } => {
                let mut levels = outer.to_vec();
                if *lateral {
                    levels.push(items.clone());
                }
                let names = self.query(query, &levels);
                let mut cols: Vec<ItemColumn> = names.iter().map(|n| ItemColumn::new(n, None)).collect();
                rename(&mut cols, alias.as_ref());
                items.push(Item { alias: alias.as_ref().map_or_else(String::new, |a| a.name.clone()), rel: None, cols });
            }
            ir::TableRef::Function { call, alias, with_ordinality, .. } => {
                let mut levels = outer.to_vec();
                levels.push(items.clone());
                self.expr(&ir::Expr::Function(Box::new(call.clone())), &levels);
                // Of a column definition list, or of the columns of `JSON_TABLE`.
                for ty in alias.iter().flat_map(|a| &a.column_types) {
                    self.cast(ty, None);
                }
                let alias_name = alias.as_ref().map_or_else(|| call.name.base().to_owned(), |a| a.name.clone());
                let cols = self.function_columns(t, call, alias.as_ref(), *with_ordinality, &levels);
                items.push(Item { alias: alias_name, rel: None, cols });
            }
            ir::TableRef::Join { left, right, constraint, alias, .. } => {
                let start = items.len();
                self.table_ref(left, outer, items);
                let mid = items.len();
                self.table_ref(right, outer, items);
                let using: Vec<String> = match constraint {
                    ir::JoinConstraint::On(e) => {
                        let mut levels = outer.to_vec();
                        levels.push(items.clone());
                        self.expr(e, &levels);
                        Vec::new()
                    }
                    ir::JoinConstraint::Using(cols) => cols.clone(),
                    ir::JoinConstraint::Natural => {
                        let right_names: Vec<&String> = items[mid..].iter().flat_map(|i| i.cols.iter().map(|c| &c.name)).collect();
                        let left_names = items[start..mid].iter().flat_map(|i| i.cols.iter().filter(|c| !c.merged).map(|c| &c.name));
                        left_names.filter(|n| right_names.contains(n)).cloned().collect()
                    }
                    ir::JoinConstraint::None => Vec::new(),
                };
                for c in &using {
                    for side in [&items[start..mid], &items[mid..]] {
                        if let Some(column) = find_column(side, c) {
                            push(&mut self.refs.cols, column);
                        }
                    }
                }
                for c in &using {
                    let mut right = items[mid..].iter_mut().flat_map(|i| i.cols.iter_mut());
                    if let Some(column) = right.find(|column| column.name == *c && !column.merged) {
                        column.merged = true;
                    }
                }
                // An aliased join hides its items behind its output: the merged columns, then
                // the rest of each side.
                if let Some(a) = alias {
                    let mut cols: Vec<ItemColumn> = items.drain(start..).flat_map(|i| i.cols).filter(|c| !c.merged).collect();
                    cols.sort_by_key(|c| using.iter().position(|u| *u == c.name).unwrap_or(using.len()));
                    rename(&mut cols, Some(a));
                    items.push(Item { alias: a.name.clone(), rel: None, cols });
                }
            }
        }
    }

    /// What the binder recorded for the query analyzed.
    fn bound_columns(&self) -> &FunctionItems {
        self.function_items.get_or_init(|| self.root.map(|q| Binder::new(self.catalog, &[]).function_items(q)).unwrap_or_default())
    }

    /// The output columns of a function item, as the binder has them. `levels` ends with the items
    /// before it.
    fn function_columns(
        &self,
        item: &ir::TableRef,
        call: &ir::FunctionCall,
        alias: Option<&ir::TableAlias>,
        ordinality: bool,
        levels: &[Vec<Item>],
    ) -> Vec<ItemColumn> {
        let binder = || Binder::new(self.catalog, &[]);
        let bound = self.bound_columns().get(&function_item_key(call)).cloned().or_else(|| {
            // Not reached when the whole query was bound: only the scopes known here.
            let mut scopes: Vec<Scope> = levels.iter().map(|items| self.binder_scope(items)).collect();
            let left = scopes.pop().unwrap_or_default();
            binder().function_item_columns(item, scopes, &left).ok()
        });
        let cols = bound.unwrap_or_else(|| crate::functions::declared_columns(self.catalog, call, alias, ordinality));
        let shown = cols.iter().filter(|c| !c.dropped && !crate::stored_names::is_unseen(&c.name));
        let column = |c: &ScopeCol| {
            let item = ItemColumn::new(&c.name, c.attribute.and_then(|a| attribute_column(self.catalog, a)));
            ItemColumn { now: c.attribute_name().filter(|_| !c.aliased).unwrap_or_else(|| c.name.clone()), ..item }
        };
        shown.map(column).collect()
    }

    /// `items` for the binder. Only the columns of tables have a known type.
    fn binder_scope(&self, items: &[Item]) -> Scope {
        let ty = |c: &ItemColumn| {
            let (rel, attnum) = c.source?;
            let slot = usize::try_from(attnum).ok()?.checked_sub(1)?;
            Some(self.catalog.table_by_oid(rel)?.columns.get(slot)?.ty.clone())
        };
        let cols = items.iter().flat_map(|i| i.cols.iter().map(move |c| (i, c))).map(|(i, c)| {
            let mut col = ScopeCol::new(Some(i.alias.clone()), c.name.clone(), ty(c).unwrap_or(Type::Unknown));
            col.hidden_unqualified = c.merged;
            col
        });
        Scope::from_cols(cols.collect())
    }

    fn expr(&mut self, e: &ir::Expr, levels: &[Vec<Item>]) {
        let mut columns: Vec<Vec<String>> = Vec::new();
        // The item, the types it is cast to, from the outermost, and the field.
        let mut fields: Vec<(Vec<String>, Vec<Type>, String)> = Vec::new();
        let mut calls: Vec<ir::FunctionCall> = Vec::new();
        let mut casts: Vec<(ir::TypeName, Option<String>)> = Vec::new();
        let mut collations: Vec<ir::ObjectName> = Vec::new();
        // What constants stored as OIDs name.
        let mut constants: Vec<Oid> = Vec::new();
        e.walk(&mut |x| match x {
            ir::Expr::Column(parts) => columns.push(parts.clone()),
            ir::Expr::FieldAccess { expr, field } => {
                if let ir::Expr::Column(parts) = crate::bind::uncast(expr) {
                    fields.push((parts.clone(), self.cast_types(expr), field.clone()));
                }
            }
            ir::Expr::Function(call) => calls.push((**call).clone()),
            ir::Expr::Cast { expr, ty } => casts.push((ty.clone(), string_literal(expr).map(str::to_owned))),
            ir::Expr::TypedString { ty, value } => {
                casts.push((ty.clone(), Some(value.clone())));
                constants.extend(crate::reg::stored_oid(value));
            }
            ir::Expr::Literal(ir::Literal::String(s)) => constants.extend(crate::reg::stored_oid(s)),
            ir::Expr::Collate { collation, .. } => collations.push(collation.name.clone()),
            _ => {}
        });
        // `(t).c` of a FROM item is `t.c`, unless a cast converts the row: then it is the field of the type.
        for (parts, casts, field) in fields {
            if self.resolve_column(levels, &parts).is_some() {
                continue;
            }
            let Some(item) = self.item_named(levels, &parts) else { continue };
            let row = item.cols.iter().find_map(|c| c.source).map(|(rel, _)| rel);
            let own = |ty: &Type| *ty == Type::Record || row.is_some() && self.row_relation(ty) == row;
            let column = if casts.iter().all(own) {
                item.cols.iter().find(|c| c.now == field).and_then(|c| c.source)
            } else {
                casts.iter().find(|ty| **ty != Type::Record).and_then(|ty| self.type_column(ty, &field))
            };
            if let Some(column) = column {
                push(&mut self.refs.cols, column);
            }
        }
        for parts in &columns {
            if let Some(column) = self.resolve_column(levels, parts) {
                push(&mut self.refs.cols, column);
            }
        }
        // Not copied first: function items are known by their address.
        e.walk(&mut |x| match x {
            ir::Expr::Subquery(q)
            | ir::Expr::ArraySubquery(q)
            | ir::Expr::Exists { query: q, .. }
            | ir::Expr::InSubquery { query: q, .. }
            | ir::Expr::AnyAll { right: ir::AnyAllRight::Subquery(q), .. } => {
                self.query(q, levels);
            }
            _ => {}
        });
        for o in constants {
            self.refs.constant(self.catalog, o);
        }
        for (ty, literal) in &casts {
            self.cast(ty, literal.as_deref());
        }
        for call in &calls {
            self.call(call, levels);
        }
        for name in &collations {
            if let Some(o) = crate::collation::find(self.catalog, name).ok().flatten().filter(|o| *o >= FIRST_UNPINNED_OID) {
                push(&mut self.refs.collations, o);
            }
        }
    }

    /// The FROM item a (possibly schema-qualified) name refers to, innermost scope first.
    fn item_named<'l>(&self, levels: &'l [Vec<Item>], parts: &[String]) -> Option<&'l Item> {
        let alias = parts.last()?;
        // Two tables of the same name can only be told apart by their schemas.
        let rel = if parts.len() > 1 {
            self.catalog.find_relation(&ir::ObjectName(parts.to_vec())).ok().flatten().map(|r| r.oid())
        } else {
            None
        };
        levels.iter().rev().find_map(|items| items.iter().find(|i| i.alias == *alias && (rel.is_none() || i.rel == rel)))
    }

    /// The relation column a (possibly qualified) column reference names, innermost scope first.
    fn resolve_column(&self, levels: &[Vec<Item>], parts: &[String]) -> Option<(Oid, i32)> {
        let (column, qualifier) = parts.split_last()?;
        let item = if qualifier.is_empty() {
            levels.iter().rev().find_map(|items| items.iter().find(|i| i.cols.iter().any(|c| c.name == *column)))
        } else {
            self.item_named(levels, qualifier)
        };
        find_column(std::slice::from_ref(item?), column)
    }

    /// The types of the casts around `e`, from the outermost.
    fn cast_types(&self, mut e: &ir::Expr) -> Vec<Type> {
        let mut types = Vec::new();
        while let ir::Expr::Cast { expr, ty } = e {
            types.push(crate::bind::resolve_cast_type(self.catalog, ty).map_or(Type::Unknown, |(t, _)| t));
            e = expr;
        }
        types
    }

    /// The relation that has the fields of the composite type `ty` as its columns.
    fn row_relation(&self, ty: &Type) -> Option<Oid> {
        let Type::Composite(oid) = ty else { return None };
        match self.catalog.type_by_oid(*oid).map(|t| &t.kind) {
            Some(TypeDefKind::Composite { relid, .. }) => Some(*relid),
            _ => rowtype_relation(self.catalog, *oid).map(|(relation, _)| relation),
        }
    }

    /// The relation column that the field `name` of the type `ty` is.
    fn type_column(&self, ty: &Type, name: &str) -> Option<(Oid, i32)> {
        let Type::Composite(oid) = ty.base() else { return None };
        let field = crate::usertypes::composite_fields(oid).into_iter().find(|f| f.name == name)?;
        attribute_column(self.catalog, (oid, field.id))
    }

    fn cast(&mut self, ty: &ir::TypeName, literal: Option<&str>) {
        if ty.name == "regclass" && ty.array_dims == 0 {
            if let Some(rel) = literal.and_then(|l| self.relation_named(l)) {
                push(&mut self.refs.rels, rel);
            }
            return;
        }
        let mut qualified: Vec<String> = ty.schema.iter().cloned().collect();
        qualified.push(ty.name.clone());
        let name = ir::ObjectName(qualified);
        let base = match crate::usertypes::lookup_type(self.catalog, &name).ok().flatten() {
            Some(t) => t,
            None => match Type::from_sql_name(&ty.name) {
                Some(t) => t,
                None => return,
            },
        };
        let t = (0..ty.array_dims).fold(base, |t, _| Type::array_of(t));
        let o = type_oid(self.catalog, &t);
        if user_type(o) {
            push(&mut self.refs.types, o);
        }
    }

    /// The relation a regclass string constant names (`'public.s'`).
    fn relation_named(&self, s: &str) -> Option<Oid> {
        // Stored constants are OIDs.
        if let Ok(oid) = s.parse::<Oid>() {
            return self.catalog.relation_by_oid(oid).map(|r| r.oid());
        }
        let parts = ir::ObjectName(s.split('.').map(|p| p.trim_matches('"').to_owned()).collect());
        self.catalog.find_relation(&parts).ok().flatten().map(|r| r.oid())
    }

    fn call(&mut self, call: &ir::FunctionCall, levels: &[Vec<Item>]) {
        let mut extra: Vec<&ir::Expr> = call.order_by.iter().chain(call.within_group.iter()).map(|o| &o.expr).collect();
        if let Some(w) = &call.over {
            extra.extend(w.partition_by.iter());
            extra.extend(w.order_by.iter().map(|o| &o.expr));
        }
        for e in extra {
            self.expr(e, levels);
        }
        if matches!(call.name.base(), "nextval" | "currval" | "setval")
            && call.name.0.len() == 1
            && let Some(rel) = call.args.first().and_then(string_literal).and_then(|l| self.relation_named(l))
        {
            push(&mut self.refs.rels, rel);
        }
        let n = call.args.len();
        let candidates = self.catalog.find_functions(&call.name);
        let Some(f) = candidates.iter().filter(|f| self.pinned.is_none_or(|p| p.contains(&f.oid))).find(|f| {
            let inputs = input_args(f);
            let required = inputs.iter().filter(|a| a.default.is_none()).count();
            (required..=inputs.len()).contains(&n) || inputs.last().is_some_and(|a| a.mode == ArgMode::Variadic)
        }) else {
            return;
        };
        push(&mut self.refs.funcs, f.oid);
        // An untyped string argument becomes a constant of the parameter's type.
        for (arg, param) in call.args.iter().zip(input_args(f)) {
            if matches!(arg, ir::Expr::Literal(ir::Literal::String(_))) {
                let o = type_oid(self.catalog, &param.ty);
                if user_type(o) {
                    push(&mut self.refs.types, o);
                }
            }
        }
    }
}

/// Replaces the functions `refs` took from the names called with those the calls resolve to, by the
/// types of their arguments, and adds the types that untyped constants are read as (`mood = 'sad'`).
/// `refs` stays as it is when `bind` fails.
fn resolve_refs(catalog: &Catalog, refs: &mut Refs, bind: impl FnOnce(&Binder) -> SqlResult<()>) {
    let b = Binder::new(catalog, &[]);
    b.constants_read.replace(Some(Vec::new()));
    if bind(&b).is_err() {
        return;
    }
    refs.funcs.clear();
    b.functions_called().into_iter().for_each(|f| push(&mut refs.funcs, f));
    for ty in b.constants_read.take().unwrap_or_default() {
        let o = type_oid(catalog, &ty);
        if user_type(o) {
            push(&mut refs.types, o);
        }
    }
}

/// [`resolve_refs`] for expressions over `scope`, whose values are converted to `target` if given (a default).
fn resolve_expr_refs(catalog: &Catalog, refs: &mut Refs, exprs: &[&ir::Expr], scope: Scope, target: Option<&Type>) {
    let level = Level::new(scope);
    resolve_refs(catalog, refs, |b| {
        exprs.iter().try_for_each(|e| {
            let (bound, ty) = b.bind_expr(e, &Ctx::new(&level))?;
            if let Some(target) = target {
                // Only for the function of the cast; what else is wrong was reported when it was stored.
                let _ = crate::bind::coerce_assignment(b, bound, &ty, target, -1, "");
            }
            Ok(())
        })
    });
}

/// Adds the relations that untyped constants name when they are converted to `regclass`.
fn relation_constants(catalog: &Catalog, refs: &mut Refs, exprs: &[&ir::Expr], target: Option<&Type>) {
    if !matches!(target, Some(Type::Reg(pgmem_types::RegKind::Class))) {
        return;
    }
    for e in exprs {
        if let ir::Expr::Literal(ir::Literal::String(s)) = e
            && let Some(rel) = Analyzer::new(catalog).relation_named(s)
        {
            push(&mut refs.rels, rel);
        }
    }
}

fn attnum(i: usize) -> i32 {
    i32::try_from(i + 1).unwrap_or(0)
}

fn string_literal(e: &ir::Expr) -> Option<&str> {
    match e {
        ir::Expr::Literal(ir::Literal::String(s)) => Some(s),
        ir::Expr::Cast { expr, .. } => string_literal(expr),
        _ => None,
    }
}

fn find_column(items: &[Item], column: &str) -> Option<(Oid, i32)> {
    items.iter().find_map(|i| i.cols.iter().find(|c| c.name == column).and_then(|c| c.source))
}

/// What the query of a view references.
fn query_refs(catalog: &Catalog, q: &ir::Query, context: &QueryContext) -> Refs {
    context.enter(|| {
        let mut a = Analyzer::new(catalog);
        a.root = Some(q);
        a.query(q, &[]);
        let mut refs = a.refs;
        let top = Level::new(Scope::default());
        resolve_refs(catalog, &mut refs, |b| b.bind_query(q, &Ctx::new(&top)).map(|_| ()));
        refs
    })
}

/// Whether view `v` reads the column in `slot` of relation `rel`. A whole-row reference (`t`)
/// reads none.
pub(crate) fn view_reads_column(catalog: &Catalog, v: &ViewDef, rel: Oid, slot: usize) -> bool {
    query_refs(catalog, &v.query, &v.context).cols.contains(&(rel, attnum(slot)))
}

/// [`view_reads_column`] for materialized view `t`.
pub(crate) fn matview_reads_column(catalog: &Catalog, t: &TableDef, rel: Oid, slot: usize) -> bool {
    let reads = |m: &MatView| query_refs(catalog, &m.query, &m.context).cols.contains(&(rel, attnum(slot)));
    t.matview.as_deref().is_some_and(reads)
}

/// What an expression over table `t`'s columns (a default, CHECK, index key) references.
fn table_expr_refs(catalog: &Catalog, t: &TableDef, exprs: &[&ir::Expr]) -> Refs {
    converted_expr_refs(catalog, t, exprs, None)
}

/// Whether expression `e` over `t`'s columns reads the one in `slot`. A whole-row reference (`t`) reads none.
pub(crate) fn reads_column(catalog: &Catalog, t: &TableDef, e: &ir::Expr, slot: usize) -> bool {
    table_expr_refs(catalog, t, &[e]).cols.contains(&(t.oid, attnum(slot)))
}

/// [`table_expr_refs`] of a default or generated column of type `target`.
fn converted_expr_refs(catalog: &Catalog, t: &TableDef, exprs: &[&ir::Expr], target: Option<&Type>) -> Refs {
    let path = [t.schema.clone(), "public".to_owned()];
    pgmem_types::context::with_search_path(&path, || {
        let mut a = Analyzer::new(catalog);
        let mut cols: Vec<_> = t.live_columns().map(|(i, c)| ItemColumn::new(&c.name, Some((t.oid, attnum(i))))).collect();
        cols.push(ItemColumn::new("tableoid", Some((t.oid, -6))));
        let levels = vec![vec![Item { alias: t.name.clone(), rel: Some(t.oid), cols }]];
        for e in exprs {
            a.expr(e, &levels);
        }
        let mut refs = a.refs;
        resolve_expr_refs(catalog, &mut refs, exprs, crate::bind::dml::physical_scope(t, &t.name), target);
        relation_constants(catalog, &mut refs, exprs, target);
        refs
    })
}

/// What the `WHEN` condition of trigger `t` references (through `NEW` and `OLD`). The functions are
/// those it was created with.
fn trigger_when_refs(catalog: &Catalog, t: &pgmem_catalog::TriggerDef) -> Refs {
    let (rel, Some(when)) = (t.table, &t.when) else { return Refs::default() };
    let Some(relation) = catalog.relation_by_oid(rel) else { return Refs::default() };
    let column = |i: usize, name: &str| ItemColumn::new(name, Some((rel, attnum(i))));
    let cols: Vec<ItemColumn> = match &relation {
        Relation::Table(t) => t.live_columns().map(|(i, c)| column(i, &c.name)).collect(),
        Relation::View(v) => v.columns.iter().enumerate().map(|(i, c)| column(i, c)).collect(),
        _ => Vec::new(),
    };
    let row = |alias: &str| Item { alias: alias.to_owned(), rel: Some(rel), cols: cols.clone() };
    let path = [relation.schema().to_owned(), "public".to_owned()];
    pgmem_types::context::with_search_path(&path, || {
        let mut a = Analyzer::new(catalog);
        a.pinned = t.when_functions.as_deref();
        a.expr(when, &[vec![row("new"), row("old")]]);
        if let Some(functions) = &t.when_functions {
            a.refs.funcs.clone_from(functions);
        }
        a.refs
    })
}

/// The user functions a trigger's WHEN condition references, and the types, collations and schemas (what
/// `DROP FUNCTION`, `DROP TYPE`, ... are refused for).
pub(crate) fn trigger_when_users(catalog: &Catalog, t: &pgmem_catalog::TriggerDef) -> (Vec<Oid>, Vec<Oid>) {
    let refs = trigger_when_refs(catalog, t);
    (refs.funcs, [refs.types, refs.collations, refs.schemas].concat())
}

/// The relations a trigger's WHEN condition names in a constant or a `nextval`, or reads columns of.
pub(crate) fn trigger_when_relations(catalog: &Catalog, t: &pgmem_catalog::TriggerDef) -> Vec<Oid> {
    trigger_when_refs(catalog, t).rels
}

/// What a policy's expression references. The functions are those it was analyzed with.
fn policy_expr_refs(catalog: &Catalog, table: &TableDef, e: &pgmem_catalog::PolicyExpr) -> Refs {
    e.in_context(|| {
        let mut a = Analyzer::new(catalog);
        let cols = table.live_columns().map(|(i, c)| ItemColumn::new(&c.name, Some((table.oid, attnum(i))))).collect();
        a.expr(&e.expr, &[vec![Item { alias: table.name.clone(), rel: Some(table.oid), cols }]]);
        a.refs.funcs.clear();
        e.pins.functions.iter().for_each(|(_, f)| push(&mut a.refs.funcs, *f));
        a.refs
    })
}

/// What the SQL-standard body of `f` references.
fn body_refs(catalog: &Catalog, f: &pgmem_catalog::FunctionDef) -> Refs {
    let Some(body) = &f.sql_body else { return Refs::default() };
    let mut refs = pgmem_types::context::with_search_path(&body.search_path, || {
        let mut a = Analyzer::new(catalog);
        for s in &body.statements {
            a.root = if let ir::Statement::Query(q) = s { Some(q) } else { None };
            a.function_items = OnceCell::new();
            a.statement(s, &[]);
        }
        a.refs
    });
    // The analyzer takes a call for the first function of its name.
    let (functions, constants) = crate::body_moves::functions_and_constants(catalog, f);
    refs.funcs = functions;
    let types = constants.iter().map(|ty| type_oid(catalog, ty)).filter(|o| user_type(*o));
    types.for_each(|o| push(&mut refs.types, o));
    refs
}

/// The relations the SQL-standard body of `f` reads, writes to or names in a constant.
pub(crate) fn relations_of_body(catalog: &Catalog, f: &pgmem_catalog::FunctionDef) -> Vec<Oid> {
    let refs = body_refs(catalog, f);
    let mut out = refs.rels;
    refs.cols.iter().for_each(|(rel, _)| push(&mut out, *rel));
    out
}

/// What the actions of a rule reference, and what its condition does (`InsertRule` records them one
/// after the other).
fn rule_refs(catalog: &Catalog, r: &pgmem_catalog::RuleDef) -> (Refs, Refs) {
    let Some(table) = crate::rules::event_table(catalog, r.table) else { return Default::default() };
    let cols: Vec<ItemColumn> = table.live_columns().map(|(i, c)| ItemColumn::new(&c.name, Some((table.oid, attnum(i))))).collect();
    let row = |alias: &str| Item { alias: alias.to_owned(), rel: Some(table.oid), cols: cols.clone() };
    let levels = [vec![row("new"), row("old")]];
    let functions: Vec<Oid> = r.pins.functions.iter().map(|(_, f)| *f).collect();
    r.in_context(|| {
        let mut a = Analyzer::new(catalog);
        a.pinned = Some(&functions);
        for action in &r.actions {
            a.statement(action, &levels);
        }
        // The rows are range-table entries of every query, `NOTHING` included.
        if r.actions.is_empty() || r.actions.iter().any(|s| !matches!(s, ir::Statement::Notify { .. })) {
            push(&mut a.refs.rels, table.oid);
        }
        for o in &r.constants {
            a.refs.constant(catalog, *o);
        }
        let mut actions = std::mem::take(&mut a.refs);
        r.condition.iter().for_each(|e| a.expr(e, &levels));
        // Those that are not called by name, which the condition may be what uses.
        for (_, f) in r.pins.functions.iter().filter(|(name, _)| name.is_empty()) {
            push(&mut actions.funcs, *f);
        }
        (actions, a.refs)
    })
}

/// Whether rule `r` reads or writes the column in `slot` of relation `rel`.
pub(crate) fn rule_reads_column(catalog: &Catalog, r: &pgmem_catalog::RuleDef, rel: Oid, slot: usize) -> bool {
    let (actions, condition) = rule_refs(catalog, r);
    [actions, condition].iter().any(|refs| refs.cols.contains(&(rel, attnum(slot))))
}

/// The types, collations and schemas rule `r` names or has constants of.
pub(crate) fn rule_objects(catalog: &Catalog, r: &pgmem_catalog::RuleDef) -> Vec<Oid> {
    let (mut refs, condition) = rule_refs(catalog, r);
    refs.extend(condition);
    [refs.types, refs.collations, refs.schemas].concat()
}

/// Whether policy `p` reads the column in `slot` of relation `rel`.
pub(crate) fn policy_reads_column(catalog: &Catalog, p: &pgmem_catalog::PolicyDef, rel: Oid, slot: usize) -> bool {
    let Some(table) = catalog.table_by_oid(p.table) else { return false };
    p.exprs().any(|e| policy_expr_refs(catalog, table, e).cols.contains(&(rel, attnum(slot))))
}

/// What an expression over no relation (a domain CHECK, whose `VALUE` is of type `value`, or an
/// argument default, converted to `target`) references.
fn free_expr_refs(catalog: &Catalog, schema: &str, exprs: &[&ir::Expr], value: Option<&Type>, target: Option<&Type>) -> Refs {
    let path = [schema.to_owned(), "public".to_owned()];
    pgmem_types::context::with_search_path(&path, || {
        let mut a = Analyzer::new(catalog);
        for e in exprs {
            a.expr(e, &[]);
        }
        let mut refs = a.refs;
        let value = value.map(|ty| ScopeCol::new(None, "value".to_owned(), ty.clone()));
        resolve_expr_refs(catalog, &mut refs, exprs, Scope::from_cols(value.into_iter().collect()), target);
        relation_constants(catalog, &mut refs, exprs, target);
        refs
    })
}

// ---------------------------------------------------------------------------------------------
// pg_depend
// ---------------------------------------------------------------------------------------------

/// An object address: (classid, objid, objsubid).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Addr(Oid, Oid, i32);

struct Deps(Vec<(Addr, Addr, char)>);

impl Deps {
    fn add(&mut self, from: Addr, to: Addr, deptype: char) {
        self.0.push((from, to, deptype));
    }

    /// Adds each distinct dependency in `refs` (a whole relation only when none of its columns
    /// is referenced); columns of `self_rel` get `self_type`, everything else `deptype`.
    fn add_refs(&mut self, from: Addr, refs: &Refs, self_rel: Option<Oid>, self_type: char, deptype: char) {
        let mut targets: Vec<(Addr, char)> = Vec::new();
        for (rel, a) in &refs.cols {
            push(&mut targets, (Addr(CLASS_CLASS_OID, *rel, *a), if Some(*rel) == self_rel { self_type } else { deptype }));
        }
        for rel in &refs.rels {
            if Some(*rel) != self_rel && !refs.cols.iter().any(|(r, _)| r == rel) {
                push(&mut targets, (Addr(CLASS_CLASS_OID, *rel, 0), deptype));
            }
        }
        for f in &refs.funcs {
            let class = if operators::is_provided(*f) { OPERATOR_CLASS_OID } else { PROC_CLASS_OID };
            push(&mut targets, (Addr(class, *f, 0), deptype));
        }
        for t in &refs.types {
            push(&mut targets, (Addr(TYPE_CLASS_OID, *t, 0), deptype));
        }
        for c in &refs.collations {
            push(&mut targets, (Addr(COLLATION_CLASS_OID, *c, 0), deptype));
        }
        for s in &refs.schemas {
            push(&mut targets, (Addr(NAMESPACE_CLASS_OID, *s, 0), deptype));
        }
        for c in &refs.constraints {
            push(&mut targets, (Addr(CONSTRAINT_CLASS_OID, *c, 0), deptype));
        }
        for (to, d) in targets {
            self.add(from, to, d);
        }
    }

    /// A partition's index or constraint goes with its parent's (`P`) and with its table (`S`).
    fn partition(&mut self, from: Addr, parent: Addr, table: Oid) {
        self.add(from, parent, 'P');
        self.add(from, Addr(CLASS_CLASS_OID, table, 0), 'S');
    }

    fn namespace(&mut self, from: Addr, ns: Oid) {
        if ns != PG_CATALOG_NAMESPACE_OID && ns != PG_TOAST_NAMESPACE_OID {
            self.add(from, Addr(NAMESPACE_CLASS_OID, ns, 0), 'n');
        }
    }

    fn column_type(&mut self, rel: Oid, a: i32, o: Oid) {
        if user_type(o) {
            self.add(Addr(CLASS_CLASS_OID, rel, a), Addr(TYPE_CLASS_OID, o, 0), 'n');
        }
    }

    /// The operator class of an index or range type; built-in ones are pinned.
    fn opclass(&mut self, from: Addr, class: Oid) {
        if crate::opclass::is_provided(class) {
            self.add(from, Addr(OPCLASS_CLASS_OID, class, 0), 'n');
        }
    }

    /// The collation of a column, type or index; built-in ones are pinned, imported ones are not.
    fn collation(&mut self, from: Addr, o: Oid) {
        let to = (from, Addr(COLLATION_CLASS_OID, o, 0), 'n');
        if o >= FIRST_UNPINNED_OID && !self.0.contains(&to) {
            self.0.push(to);
        }
    }

    /// A relation's row type and its array type.
    fn rowtype(&mut self, rel: Oid) {
        self.add(Addr(TYPE_CLASS_OID, rowtype_oid(rel), 0), Addr(CLASS_CLASS_OID, rel, 0), 'i');
        self.add(Addr(TYPE_CLASS_OID, rowtype_array_oid(rel), 0), Addr(TYPE_CLASS_OID, rowtype_oid(rel), 0), 'i');
    }

    fn rule(&mut self, catalog: &Catalog, rel: Oid, mut refs: Refs, constants: &[Oid]) {
        let r = Addr(REWRITE_CLASS_OID, rule_oid(rel), 0);
        self.add(r, Addr(CLASS_CLASS_OID, rel, 0), 'i');
        for o in constants {
            if !refs.constant(catalog, *o) {
                push(&mut refs.rels, *o);
            }
        }
        self.add_refs(r, &refs, None, 'n', 'n');
    }
}

/// Whether a column has a `pg_attrdef` row (as `pg_attrdef` lists them: no identity columns,
/// no `DEFAULT NULL`).
fn has_attrdef(catalog: &Catalog, t: &TableDef, c: &ColumnDef) -> bool {
    c.generated.is_some() || crate::deparse::deparse_default(catalog, t, c).ok().flatten().is_some()
}

fn constraint_deps(catalog: &Catalog, constraints: &[super::model::Con], d: &mut Deps) {
    for c in constraints {
        let me = Addr(CONSTRAINT_CLASS_OID, c.oid, 0);
        if c.parent != 0 {
            d.partition(me, Addr(CONSTRAINT_CLASS_OID, c.parent, 0), c.table.oid);
        }
        for a in &c.conkey {
            d.add(me, Addr(CLASS_CLASS_OID, c.table.oid, i32::try_from(*a).unwrap_or(0)), 'a');
        }
        if c.conkey.is_empty() {
            d.add(me, Addr(CLASS_CLASS_OID, c.table.oid, 0), 'a');
        }
        match c.kind {
            Some(ConstraintKind::Check { expr }) => {
                d.add_refs(me, &table_expr_refs(catalog, c.table, &[expr]), Some(c.table.oid), 'n', 'n')
            }
            Some(ConstraintKind::ForeignKey { .. }) => {
                for a in &c.confkey {
                    d.add(me, Addr(CLASS_CLASS_OID, c.confrelid, i32::try_from(*a).unwrap_or(0)), 'n');
                }
                if c.conindid != 0 {
                    d.add(me, Addr(CLASS_CLASS_OID, c.conindid, 0), 'n');
                }
            }
            _ => {}
        }
    }
}

fn relation_deps(m: &Model, d: &mut Deps) {
    let catalog = m.catalog;
    let constraints = m.constraints();
    for t in m.tables() {
        let me = Addr(CLASS_CLASS_OID, t.oid, 0);
        d.namespace(me, m.namespace(&t.schema));
        d.rowtype(t.oid);
        if let Some(mv) = &t.matview {
            d.rule(catalog, t.oid, query_refs(catalog, &mv.query, &mv.context), &mv.constants);
        }
        if let Some(of) = catalog.partition_of(t.oid) {
            d.add(me, Addr(CLASS_CLASS_OID, of.parent, 0), 'a');
        }
        if let Some(ty) = t.of_type {
            d.add(me, Addr(TYPE_CLASS_OID, ty, 0), 'n');
        }
        for parent in catalog.inherit_parents(t.oid) {
            d.add(me, Addr(CLASS_CLASS_OID, *parent, 0), 'n');
        }
        if let Some(key) = catalog.partition_key(t.oid) {
            let binder = crate::bind::Binder::new(catalog, &[]);
            for part in &key.parts {
                d.collation(me, crate::partition::part_collation(&binder, t, part).unwrap_or_default());
                let cols: Vec<i32> = match part {
                    PartitionKeyPart::Column(i) => vec![attnum(*i)],
                    PartitionKeyPart::Expr(e) => {
                        // `key COLLATE name` is a key with a collation, recorded above.
                        let key = if let ir::Expr::Collate { expr, .. } = e { expr } else { e };
                        let mut refs = table_expr_refs(catalog, t, &[key]);
                        let cols = std::mem::take(&mut refs.cols);
                        d.add_refs(me, &refs, Some(t.oid), 'n', 'n');
                        cols.iter().map(|(_, a)| *a).collect()
                    }
                };
                for a in cols {
                    d.add(Addr(CLASS_CLASS_OID, t.oid, a), me, 'i');
                }
            }
        }
        for (i, c) in t.live_columns() {
            d.column_type(t.oid, attnum(i), type_oid(catalog, &c.ty));
            d.collation(Addr(CLASS_CLASS_OID, t.oid, attnum(i)), column_collation_oid(&c.ty, c.collation));
            let (expr, own) = match (&c.generated, c.written_default()) {
                (Some(g), _) => (g, 'i'),
                (None, Some(e)) if has_attrdef(catalog, t, c) => (e, 'a'),
                _ => continue,
            };
            let ad = Addr(ATTRDEF_CLASS_OID, attrdef_oid(t.oid, i + 1), 0);
            d.add(ad, Addr(CLASS_CLASS_OID, t.oid, attnum(i)), own);
            d.add_refs(ad, &converted_expr_refs(catalog, t, &[expr], Some(&c.ty)), Some(t.oid), 'n', 'n');
        }
        for idx in &t.indexes {
            let me = Addr(CLASS_CLASS_OID, idx.oid, 0);
            if let Some(parent) = catalog.index_parent(idx.oid) {
                d.partition(me, Addr(CLASS_CLASS_OID, parent, 0), t.oid);
            }
            for o in super::index_collations(t, idx) {
                d.collation(me, o);
            }
            for o in super::index_opclasses(catalog, t, idx) {
                d.opclass(me, o);
            }
            let exprs: Vec<&ir::Expr> = idx.exprs.iter().chain(idx.predicate.iter()).collect();
            let mut refs = table_expr_refs(catalog, t, &exprs);
            // An index enforcing a constraint depends on the constraint, and on what its expressions use.
            if let Some(con) =
                constraints.iter().find(|c| c.conindid == idx.oid && c.table.oid == t.oid && matches!(c.contype, 'p' | 'u' | 'x'))
            {
                d.add(me, Addr(CONSTRAINT_CLASS_OID, con.oid, 0), 'i');
                d.add_refs(me, &refs, Some(t.oid), 'a', 'n');
                continue;
            }
            for c in idx.columns.iter().chain(&idx.include) {
                d.add(me, Addr(CLASS_CLASS_OID, t.oid, attnum(*c)), 'a');
            }
            if idx.columns.is_empty() {
                d.add(me, Addr(CLASS_CLASS_OID, t.oid, 0), 'a');
            }
            refs.cols.retain(|(r, a)| *r != t.oid || !idx.columns.iter().any(|c| attnum(*c) == *a));
            d.add_refs(me, &refs, Some(t.oid), 'a', 'n');
        }
    }
    constraint_deps(catalog, &constraints, d);
    for v in m.views() {
        let me = Addr(CLASS_CLASS_OID, v.oid, 0);
        d.namespace(me, m.namespace(&v.schema));
        d.rowtype(v.oid);
        d.rule(catalog, v.oid, query_refs(catalog, &v.query, &v.context), &v.constants);
        for a in m.view_atts(v) {
            d.column_type(v.oid, attnum(a.attnum - 1), type_oid(catalog, &a.ty));
        }
    }
    for seq in m.sequences() {
        let me = Addr(CLASS_CLASS_OID, seq.oid, 0);
        d.namespace(me, m.namespace(&seq.schema));
        let Some((tname, cname)) = &seq.owned_by else { continue };
        let Some(t) = catalog.table(&seq.schema, tname) else { continue };
        let Some(i) = t.column_index(cname) else { continue };
        d.add(me, Addr(CLASS_CLASS_OID, t.oid, attnum(i)), if seq.identity { 'i' } else { 'a' });
    }
}

fn type_deps(m: &Model, d: &mut Deps) {
    let catalog = m.catalog;
    for ty in catalog.types() {
        let me = Addr(TYPE_CLASS_OID, ty.oid, 0);
        d.namespace(me, m.namespace(&ty.schema));
        d.add(Addr(TYPE_CLASS_OID, ty.array_oid, 0), me, 'i');
        match &ty.kind {
            TypeDefKind::Composite { relid, .. } => {
                d.add(Addr(CLASS_CLASS_OID, *relid, 0), me, 'i');
                for (i, (f, _)) in ty.kind.attributes().into_iter().enumerate().filter(|(_, (_, dropped))| !dropped) {
                    d.column_type(*relid, attnum(i), type_oid(catalog, &f.ty));
                    d.collation(Addr(CLASS_CLASS_OID, *relid, attnum(i)), column_collation_oid(&f.ty, f.collation));
                }
            }
            TypeDefKind::Domain { base, default, checks, collation, .. } => {
                d.collation(me, *collation);
                d.collation(Addr(TYPE_CLASS_OID, ty.array_oid, 0), *collation);
                let b = type_oid(catalog, base);
                if user_type(b) {
                    d.add(me, Addr(TYPE_CLASS_OID, b, 0), 'n');
                }
                if let Some(e) = default {
                    let mut refs = free_expr_refs(catalog, &ty.schema, &[e], None, Some(base));
                    // A constant default is cooked to a constant of the base type.
                    if string_literal(e).is_some() && user_type(b) {
                        push(&mut refs.types, b);
                    }
                    d.add_refs(me, &refs, None, 'n', 'n');
                }
                for con in super::domain_constraints(catalog, ty) {
                    let ca = Addr(CONSTRAINT_CLASS_OID, con.oid, 0);
                    d.add(ca, me, 'a');
                    if let Some(check) = checks.iter().find(|c| c.oid == con.oid) {
                        d.add_refs(ca, &free_expr_refs(catalog, &ty.schema, &[&check.expr], Some(base), None), None, 'n', 'n');
                    }
                }
            }
            TypeDefKind::Range { subtype, subdiff, collation, opclass, .. } => {
                d.collation(me, *collation);
                d.opclass(me, *opclass);
                let sub = type_oid(catalog, subtype);
                if user_type(sub) {
                    d.add(me, Addr(TYPE_CLASS_OID, sub, 0), 'n');
                }
                if let Some(pgmem_catalog::SubtypeDiff::User(f)) = subdiff {
                    d.add(me, Addr(PROC_CLASS_OID, *f, 0), 'n');
                }
            }
            TypeDefKind::Multirange { range, .. } => d.add(me, Addr(TYPE_CLASS_OID, *range, 0), 'i'),
            TypeDefKind::Enum { .. } => {}
        }
    }
}

fn routine_deps(m: &Model, d: &mut Deps) {
    let catalog = m.catalog;
    for f in catalog.functions() {
        let me = Addr(PROC_CLASS_OID, f.oid, 0);
        d.namespace(me, m.namespace(&f.schema));
        if f.language == "plpgsql" {
            d.add(me, Addr(LANGUAGE_CLASS_OID, PLPGSQL_LANGUAGE_OID, 0), 'n');
        }
        if let Some(t) = catalog.range_constructor(f.oid) {
            d.add(me, Addr(TYPE_CLASS_OID, type_oid(catalog, &t), 0), 'i');
        }
        let mut types: Vec<Oid> = Vec::new();
        match &f.ret {
            FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => push(&mut types, type_oid(catalog, t)),
            FuncReturn::Table(cols) => cols.iter().for_each(|(_, t)| push(&mut types, type_oid(catalog, t))),
            FuncReturn::EventTrigger | FuncReturn::None => {}
        }
        for a in &f.args {
            push(&mut types, type_oid(catalog, &a.ty));
        }
        for t in types.into_iter().filter(|t| user_type(*t)) {
            d.add(me, Addr(TYPE_CLASS_OID, t, 0), 'n');
        }
        for used in f.aggregate.iter().flat_map(|a| a.functions()).filter(|o| *o >= FIRST_USER_OID) {
            d.add(me, Addr(PROC_CLASS_OID, used, 0), 'n');
        }
        // Argument defaults are recorded separately, cooked to the parameter types.
        let mut refs = Refs::default();
        for (ty, e) in f.args.iter().filter_map(|a| Some((&a.ty, a.default.as_ref()?))) {
            refs.extend(free_expr_refs(catalog, &f.schema, &[e], None, Some(ty)));
        }
        for a in &f.args {
            let o = type_oid(catalog, &a.ty);
            if a.default.as_ref().is_some_and(|e| string_literal(e).is_some()) && user_type(o) {
                push(&mut refs.types, o);
            }
        }
        refs.extend(body_refs(catalog, f));
        d.add_refs(me, &refs, None, 'n', 'n');
        // ALTER FUNCTION ... DEPENDS ON EXTENSION: 'x'.
        for e in &f.extensions {
            let ext = if e == "plpgsql" { Some(PLPGSQL_EXTENSION_OID) } else { catalog.extension(e).map(|x| x.oid) };
            if let Some(ext) = ext {
                d.add(me, Addr(EXTENSION_CLASS_OID, ext, 0), 'x');
            }
        }
    }
    for c in catalog.casts() {
        let me = Addr(CAST_CLASS_OID, c.oid, 0);
        // The cast from a range type to its multirange type goes with either.
        let deptype = if c.function.is_some_and(|f| catalog.range_constructor(f).is_some()) { 'i' } else { 'n' };
        let mut types = vec![type_oid(catalog, &c.source)];
        push(&mut types, type_oid(catalog, &c.target));
        for t in types.into_iter().filter(|t| user_type(*t)) {
            d.add(me, Addr(TYPE_CLASS_OID, t, 0), deptype);
        }
        if let Some(f) = c.function.filter(|f| *f >= FIRST_USER_OID) {
            d.add(me, Addr(PROC_CLASS_OID, f, 0), deptype);
        }
    }
    for tr in catalog.triggers() {
        let me = Addr(TRIGGER_CLASS_OID, tr.oid, 0);
        d.add(me, Addr(PROC_CLASS_OID, tr.function, 0), 'n');
        if tr.parent == 0 {
            d.add(me, Addr(CLASS_CLASS_OID, tr.table, 0), 'a');
        } else {
            d.partition(me, Addr(TRIGGER_CLASS_OID, tr.parent, 0), tr.table);
        }
        if tr.constr_rel != 0 {
            d.add(me, Addr(CLASS_CLASS_OID, tr.constr_rel, 0), 'a');
        }
        if tr.constraint != 0
            && let Some(t) = catalog.table_by_oid(tr.table)
        {
            let con = Addr(CONSTRAINT_CLASS_OID, tr.constraint, 0);
            d.add(con, Addr(CLASS_CLASS_OID, t.oid, 0), 'a');
            d.add(con, me, 'i');
        }
        if let (Some(cols), Some(t)) = (&tr.update, catalog.table_by_oid(tr.table)) {
            for c in cols {
                if let Some(i) = t.column_index(c) {
                    d.add(me, Addr(CLASS_CLASS_OID, t.oid, attnum(i)), 'n');
                }
            }
        }
        d.add_refs(me, &trigger_when_refs(catalog, tr), None, 'n', 'n');
    }
    for r in catalog.rules() {
        let me = Addr(REWRITE_CLASS_OID, r.oid, 0);
        d.add(me, Addr(CLASS_CLASS_OID, r.table, 0), 'a');
        let (actions, condition) = rule_refs(catalog, r);
        d.add_refs(me, &actions, None, 'n', 'n');
        d.add_refs(me, &condition, None, 'n', 'n');
    }
    for t in catalog.event_triggers() {
        d.add(Addr(EVENT_TRIGGER_CLASS_OID, t.oid, 0), Addr(PROC_CLASS_OID, t.function, 0), 'n');
    }
    for c in catalog.collations() {
        d.namespace(Addr(COLLATION_CLASS_OID, c.oid, 0), m.namespace(&c.schema));
    }
    for e in catalog.extensions() {
        let me = Addr(EXTENSION_CLASS_OID, e.oid, 0);
        d.namespace(me, m.namespace(&e.schema));
        for required in &e.requires {
            d.add(me, Addr(EXTENSION_CLASS_OID, *required, 0), 'n');
        }
    }
    extension_deps(m, d);
}

/// The objects that belong to an extension depend on it with deptype `e`: those `ALTER EXTENSION
/// ... ADD` attached, and the types, functions, casts, operators, operator classes and families pgmem provides for an installed
/// extension.
fn extension_deps(m: &Model, d: &mut Deps) {
    let catalog = m.catalog;
    for member in catalog.extension_members() {
        let class = match member.class {
            ExtMemberClass::Relation => CLASS_CLASS_OID,
            ExtMemberClass::Function => PROC_CLASS_OID,
            ExtMemberClass::Type => TYPE_CLASS_OID,
            ExtMemberClass::Schema => NAMESPACE_CLASS_OID,
        };
        d.add(Addr(class, member.oid, 0), Addr(EXTENSION_CLASS_OID, member.ext, 0), 'e');
    }
    for (ext, _, o) in crate::extensions::EXTENSION_TYPES {
        let Some(e) = catalog.extension(ext) else { continue };
        let (ty, array, owner) = (Addr(TYPE_CLASS_OID, *o, 0), Addr(TYPE_CLASS_OID, o + 1, 0), Addr(EXTENSION_CLASS_OID, e.oid, 0));
        d.namespace(ty, m.namespace(&e.schema));
        d.add(ty, owner, 'e');
        d.add(array, owner, 'e');
        d.add(array, ty, 'i');
    }
    for p in crate::extensions::extension_procs() {
        let Some(e) = catalog.extension(p.extension) else { continue };
        // Redefined: a member like those attached.
        if catalog.function_by_oid(p.oid).is_some() {
            continue;
        }
        let me = Addr(PROC_CLASS_OID, p.oid, 0);
        d.namespace(me, m.namespace(&e.schema));
        d.add(me, Addr(EXTENSION_CLASS_OID, e.oid, 0), 'e');
    }
    for (e, o) in operators::installed(catalog) {
        let me = Addr(OPERATOR_CLASS_OID, o.oid, 0);
        d.namespace(me, m.namespace(&e.schema));
        let mut types = Vec::new();
        [o.left, o.right, o.result].into_iter().filter(|t| user_type(*t)).for_each(|t| push(&mut types, t));
        types.into_iter().for_each(|t| d.add(me, Addr(TYPE_CLASS_OID, t, 0), 'n'));
        for f in [Some(o.code), operators::own_estimator(o, o.restriction), operators::own_estimator(o, o.join)].into_iter().flatten() {
            d.add(me, Addr(PROC_CLASS_OID, f, 0), 'n');
        }
        d.add(me, Addr(EXTENSION_CLASS_OID, e.oid, 0), 'e');
    }
    for c in crate::opclass::classes(catalog) {
        let Some(e) = c.extension.and_then(|e| catalog.extension(e)) else { continue };
        let (me, family) = (Addr(OPCLASS_CLASS_OID, c.oid, 0), Addr(OPFAMILY_CLASS_OID, c.family, 0));
        for a in [family, me] {
            d.namespace(a, m.namespace(&e.schema));
            d.add(a, Addr(EXTENSION_CLASS_OID, e.oid, 0), 'e');
        }
        d.add(me, family, 'a');
        if user_type(c.intype) {
            d.add(me, Addr(TYPE_CLASS_OID, c.intype, 0), 'n');
        }
    }
    for c in crate::extensions::extension_casts() {
        let Some(e) = catalog.extension(c.extension) else { continue };
        let me = Addr(CAST_CLASS_OID, c.oid, 0);
        for ty in [c.source, c.target].into_iter().filter(|t| user_type(*t)) {
            d.add(me, Addr(TYPE_CLASS_OID, ty, 0), 'n');
        }
        if c.function != 0 {
            d.add(me, Addr(PROC_CLASS_OID, c.function, 0), 'n');
        }
        d.add(me, Addr(EXTENSION_CLASS_OID, e.oid, 0), 'e');
    }
}

fn policy_deps(m: &Model, d: &mut Deps) {
    for p in m.catalog.policies() {
        let Some(table) = m.catalog.table_by_oid(p.table) else { continue };
        let me = Addr(POLICY_CLASS_OID, p.oid, 0);
        d.add(me, Addr(CLASS_CLASS_OID, p.table, 0), 'a');
        for e in p.exprs() {
            d.add_refs(me, &policy_expr_refs(m.catalog, table, e), None, 'n', 'n');
        }
    }
}

fn statistics_deps(m: &Model, d: &mut Deps) {
    for st in m.catalog.statistics() {
        let Some(table) = m.catalog.table_by_oid(st.table) else { continue };
        let me = Addr(STATISTIC_EXT_CLASS_OID, st.oid, 0);
        for c in &st.columns {
            d.add(me, Addr(CLASS_CLASS_OID, table.oid, attnum(*c)), 'a');
        }
        if st.columns.is_empty() {
            d.add(me, Addr(CLASS_CLASS_OID, table.oid, 0), 'a');
        }
        let mut refs = table_expr_refs(m.catalog, table, &st.exprs.iter().collect::<Vec<_>>());
        refs.cols.retain(|(r, a)| *r != table.oid || !st.columns.iter().any(|c| attnum(*c) == *a));
        d.add_refs(me, &refs, Some(table.oid), 'a', 'n');
        d.namespace(me, m.namespace(&st.schema));
    }
}

fn dependencies(m: &Model) -> Vec<(Addr, Addr, char)> {
    let mut d = Deps(Vec::new());
    relation_deps(m, &mut d);
    type_deps(m, &mut d);
    routine_deps(m, &mut d);
    policy_deps(m, &mut d);
    statistics_deps(m, &mut d);
    d.0
}

/// An object that depends, directly or not, on one being dropped.
#[derive(Clone, Debug)]
pub(crate) struct Dependent {
    pub class: Oid,
    pub oid: Oid,
    pub sub: i32,
    /// `pg_describe_object`'s text.
    pub label: String,
    /// What it depends on.
    on: String,
}

impl Dependent {
    /// Its DETAIL line in the error of a DROP without CASCADE.
    pub fn line(&self) -> String {
        format!("{} depends on {}", self.label, self.on)
    }
}

/// What dropping `objects` of class `class` together takes along ([`Dependencies::of`]).
pub(crate) fn dependents_of(catalog: &Catalog, env: &crate::session::SessionEnv, class: Oid, objects: &[Oid]) -> Vec<Dependent> {
    Dependencies::new(catalog, env).of(class, objects)
}

/// What depends on what in a catalog, worked out when it is first asked for.
pub(crate) struct Dependencies<'a> {
    model: Model<'a>,
    /// An attribute of a composite type (its relation and number) that may go.
    attribute: Option<(Oid, i32)>,
    edges: OnceCell<Edges>,
}

/// The rows of `pg_depend`, found by either side.
struct Edges {
    all: Vec<(Addr, Addr, char)>,
    /// By the dependent object.
    of: HashMap<Addr, Vec<usize>>,
    /// By the class and OID of what is depended on.
    on: HashMap<(Oid, Oid), Vec<usize>>,
}

impl Edges {
    fn new(all: Vec<(Addr, Addr, char)>) -> Edges {
        let (mut of, mut on) = (HashMap::<_, Vec<usize>>::new(), HashMap::<_, Vec<usize>>::new());
        for (i, (from, to, _)) in all.iter().enumerate() {
            of.entry(*from).or_default().push(i);
            on.entry((to.0, to.1)).or_default().push(i);
        }
        Edges { all, of, on }
    }

    /// What `a` depends on, and how.
    fn of(&self, a: Addr) -> impl Iterator<Item = (Addr, char)> {
        self.of.get(&a).into_iter().flatten().filter_map(|i| self.all.get(*i)).map(|(_, to, deptype)| (*to, *deptype))
    }

    /// What depends on `a` or, if that is a whole relation, on a column of it, and how.
    fn on(&self, a: Addr) -> impl Iterator<Item = (Addr, char)> {
        let edges = self.on.get(&(a.0, a.1)).into_iter().flatten().filter_map(|i| self.all.get(*i));
        edges.filter(move |(_, to, _)| a.2 == 0 || to.2 == a.2).map(|(from, _, deptype)| (*from, *deptype))
    }
}

/// What dropping `attribute` of a composite type, its relation and number, takes along.
pub(crate) fn dependents_of_attribute(catalog: &Catalog, env: &crate::session::SessionEnv, attribute: (Oid, i32)) -> Vec<Dependent> {
    Dependencies::with_attribute(catalog, env, attribute).of_parts(CLASS_CLASS_OID, &[attribute])
}

impl<'a> Dependencies<'a> {
    pub(crate) fn new(catalog: &'a Catalog, env: &'a crate::session::SessionEnv) -> Dependencies<'a> {
        Dependencies { model: Model::new(catalog, env), attribute: None, edges: OnceCell::new() }
    }

    /// With what reads `attribute` of a composite type, its relation and number.
    pub(crate) fn with_attribute(catalog: &'a Catalog, env: &'a crate::session::SessionEnv, attribute: (Oid, i32)) -> Dependencies<'a> {
        Dependencies { attribute: Some(attribute), ..Dependencies::new(catalog, env) }
    }

    /// What dropping `objects` of class `class` together takes along, in the order Postgres reports
    /// it: the last object's dependents first, one that depends on several with the first of them.
    /// Objects that go silently with another one (a column's index, a view's rule) are left out.
    pub(crate) fn of(&self, class: Oid, objects: &[Oid]) -> Vec<Dependent> {
        self.of_parts(class, &objects.iter().map(|o| (*o, 0)).collect::<Vec<_>>())
    }

    /// [`Dependencies::of`] for objects or columns, each an OID and a column number or 0.
    pub(crate) fn of_parts(&self, class: Oid, objects: &[(Oid, i32)]) -> Vec<Dependent> {
        self.of_roots(&objects.iter().map(|(o, sub)| Addr(class, *o, *sub)).collect::<Vec<_>>())
    }

    /// [`Dependencies::of`] for objects of several classes, each a class and an OID.
    pub(crate) fn of_objects(&self, objects: &[(Oid, Oid)]) -> Vec<Dependent> {
        self.of_roots(&objects.iter().map(|(class, o)| Addr(*class, *o, 0)).collect::<Vec<_>>())
    }

    /// The first of `objects`, each a class and an OID, that cannot be dropped with the others because it is a
    /// member of an extension that is not among them, and that extension. One that an earlier object takes
    /// along is not refused: its extension goes too.
    pub(crate) fn kept_by_extension(&self, objects: &[(Oid, Oid)]) -> Option<((Oid, Oid), Oid)> {
        let roots: Vec<Addr> = objects.iter().map(|(class, o)| Addr(*class, *o, 0)).collect();
        let extension =
            |root: Addr| self.edges().of(root).find(|(to, d)| *d == 'e' && !roots.contains(to)).map(|(to, _)| ((root.0, root.1), to.1));
        // The walk is only needed when there is a member at all.
        roots.iter().find_map(|r| extension(*r))?;
        (0..roots.len()).find_map(|i| {
            let (earlier, root) = (roots.get(..i)?, *roots.get(i)?);
            extension(root).filter(|_| !self.walk(earlier).at.contains_key(&root))
        })
    }

    /// Everything that goes along with `objects`, each a class, an OID and a column number or 0. Unlike
    /// [`Dependencies::of`] it has what goes silently too, except for parts of a relation that goes itself.
    pub(crate) fn everything(&self, objects: &[(Oid, Oid, i32)]) -> Vec<(Oid, Oid, i32)> {
        let roots: Vec<Addr> = objects.iter().map(|(class, o, sub)| Addr(*class, *o, *sub)).collect();
        let walk = self.walk(&roots);
        let roots: HashSet<Addr> = roots.into_iter().collect();
        let along = walk.found.iter().map(|f| f.object).filter(|a| !roots.contains(a) && !walk.has_whole(*a));
        along.map(|a| (a.0, a.1, a.2)).collect()
    }

    fn of_roots(&self, roots: &[Addr]) -> Vec<Dependent> {
        self.shown(&self.walk(roots), roots)
    }

    fn walk(&self, roots: &[Addr]) -> Walk<'_> {
        let mut walk = Walk { edges: self.edges(), path: Vec::new(), found: Vec::new(), at: HashMap::new() };
        for root in roots {
            // One that depends on another of them has been visited with it, and a part of another goes with that.
            if !walk.at.contains_key(root) && !walk.owner(*root).is_some_and(|o| roots.contains(&o)) {
                walk.dependents(*root);
                walk.add(Found { object: *root, on: *root, silent: false });
            }
        }
        walk
    }

    /// `pg_describe_object`'s text for an object.
    pub(crate) fn describe(&self, class: Oid, oid: Oid) -> String {
        describe_object(&self.model, class, oid, 0).unwrap_or_default()
    }

    fn edges(&self) -> &Edges {
        self.edges.get_or_init(|| {
            let mut edges = dependencies(&self.model);
            edges.extend(attribute_readers(self.model.catalog, self.attribute));
            edges.extend(partition_references(self.model.catalog));
            Edges::new(edges)
        })
    }

    /// Those that `walk` found and that are reported, in that order.
    fn shown(&self, walk: &Walk, roots: &[Addr]) -> Vec<Dependent> {
        let describe = |a: Addr| describe_object(&self.model, a.0, a.1, a.2).unwrap_or_default();
        // A partition's index, constraint or trigger goes silently with the parent's, when that is dropped too.
        let with_parent = |a: Addr| walk.edges.of(a).any(|(to, deptype)| deptype == 'P' && walk.at.contains_key(&to));
        let roots: HashSet<Addr> = roots.iter().copied().collect();
        let shown = walk
            .found
            .iter()
            .rev()
            .filter(|f| !f.silent && !roots.contains(&f.object) && !walk.has_whole(f.object) && !with_parent(f.object));
        shown
            .map(|f| Dependent { class: f.object.0, oid: f.object.1, sub: f.object.2, label: describe(f.object), on: describe(f.on) })
            .collect()
    }
}

/// The user functions table (or materialized view) `t` calls: in defaults, generated columns, CHECK
/// constraints, indexes, the partition key or its query.
pub(crate) fn functions_of_table(catalog: &Catalog, t: &TableDef) -> Vec<Oid> {
    if let Some(m) = &t.matview {
        return functions_of_query(catalog, &m.query, &m.context, &m.constants);
    }
    let columns = t.live_columns().flat_map(|(_, c)| c.generated.iter().chain(&c.default).chain(&c.own_default).map(|e| (e, Some(&c.ty))));
    let checks = t.constraints.iter().filter_map(|c| if let ConstraintKind::Check { expr } = &c.kind { Some(expr) } else { None });
    let indexes = t.indexes.iter().flat_map(|i| i.exprs.iter().chain(&i.predicate));
    let key = catalog.partition_key(t.oid).into_iter().flat_map(|k| &k.parts);
    let key = key.filter_map(|p| if let PartitionKeyPart::Expr(e) = p { Some(e) } else { None });
    functions_in(catalog, columns.chain(checks.chain(indexes).chain(key).map(|e| (e, None))), |e, ty| {
        converted_expr_refs(catalog, t, &[e], ty)
    })
}

/// The user functions a stored query calls. `constants` are the objects its constants name.
pub(crate) fn functions_of_query(catalog: &Catalog, q: &ir::Query, context: &QueryContext, constants: &[Oid]) -> Vec<Oid> {
    if catalog.functions().next().is_none() {
        return Vec::new();
    }
    let mut out = query_refs(catalog, q, context).funcs;
    constants.iter().filter(|o| catalog.function_by_oid(**o).is_some()).for_each(|o| push(&mut out, *o));
    out
}

/// The user functions the default and CHECK constraints of a domain call.
pub(crate) fn functions_of_type(catalog: &Catalog, t: &pgmem_catalog::TypeDef) -> Vec<Oid> {
    let TypeDefKind::Domain { base, default, checks, .. } = &t.kind else { return Vec::new() };
    let exprs = default.iter().map(|e| (e, Some(base))).chain(checks.iter().map(|c| (&c.expr, None)));
    functions_in(catalog, exprs, |e, ty| free_expr_refs(catalog, &t.schema, &[e], Some(base), ty))
}

/// The user functions `f` depends on: those of an aggregate, and those its argument defaults and
/// SQL-standard body call.
pub(crate) fn functions_of_function(catalog: &Catalog, f: &pgmem_catalog::FunctionDef) -> Vec<Oid> {
    let defaults = f.args.iter().filter_map(|a| Some((a.default.as_ref()?, Some(&a.ty))));
    let mut out = functions_in(catalog, defaults, |e, ty| free_expr_refs(catalog, &f.schema, &[e], None, ty));
    crate::body_moves::functions_called(catalog, f).into_iter().for_each(|o| push(&mut out, o));
    f.aggregate.iter().flat_map(|a| a.functions()).filter(|o| *o >= FIRST_USER_OID).for_each(|o| push(&mut out, o));
    out
}

/// The user functions the expressions of a statistics object call.
pub(crate) fn functions_of_statistics(catalog: &Catalog, s: &pgmem_catalog::StatisticsDef) -> Vec<Oid> {
    let Some(table) = catalog.table_by_oid(s.table) else { return Vec::new() };
    functions_in(catalog, s.exprs.iter().map(|e| (e, None)), |e, _| table_expr_refs(catalog, table, &[e]))
}

/// The functions of expressions, each with the type its value is converted to.
fn functions_in<'e>(
    catalog: &Catalog,
    exprs: impl IntoIterator<Item = (&'e ir::Expr, Option<&'e Type>)>,
    refs: impl Fn(&ir::Expr, Option<&Type>) -> Refs,
) -> Vec<Oid> {
    let mut out = Vec::new();
    if catalog.functions().next().is_some() {
        exprs.into_iter().flat_map(|(e, ty)| refs(e, ty).funcs).for_each(|o| push(&mut out, o));
    }
    out
}

/// The relation column (relation, attnum) that the attribute numbered `id` of the composite or row type `ty` is.
fn attribute_column(catalog: &Catalog, (ty, id): (Oid, u32)) -> Option<(Oid, i32)> {
    if let Some(TypeDefKind::Composite { relid, .. }) = catalog.type_by_oid(ty).map(|t| &t.kind) {
        let kind = &catalog.type_by_oid(ty)?.kind;
        let place = kind.attributes().iter().position(|(f, dropped)| !dropped && f.id == id)?;
        return Some((*relid, attnum(place)));
    }
    let (relation, _) = rowtype_relation(catalog, ty)?;
    Some((relation, i32::try_from(id).ok()?))
}

/// What reads the attributes of composite types that a drop can take: those with a type or collation that
/// can be dropped, and `named`. Postgres records the collation of the attribute for each reader too.
/// `pg_depend` does not list these yet.
fn attribute_readers(catalog: &Catalog, named: Option<(Oid, i32)>) -> Vec<(Addr, Addr, char)> {
    use crate::column_drop::Node;
    use crate::fielddeps::FieldUser as U;
    let mut out = Vec::new();
    for ty in catalog.types() {
        let TypeDefKind::Composite { relid, .. } = &ty.kind else { continue };
        for (i, (f, _)) in ty.kind.attributes().into_iter().enumerate().filter(|(_, (_, dropped))| !dropped) {
            let collation = column_collation_oid(&f.ty, f.collation);
            let has_collation = collation >= FIRST_USER_OID;
            if !has_collation && !user_type(type_oid(catalog, &f.ty)) && named != Some((*relid, attnum(i))) {
                continue;
            }
            let found = crate::fielddeps::readers(catalog, ty.oid, &f.name);
            let users = found.users.iter().map(|user| {
                let class = match user {
                    U::Check { .. } | U::DomainCheck { .. } => CONSTRAINT_CLASS_OID,
                    U::Statistics { .. } => STATISTIC_EXT_CLASS_OID,
                    U::Object(Node::Default(_)) => ATTRDEF_CLASS_OID,
                    U::Object(Node::Policy(_)) => POLICY_CLASS_OID,
                    U::Object(Node::Rule(_)) => REWRITE_CLASS_OID,
                    U::Object(Node::Trigger(_)) => TRIGGER_CLASS_OID,
                    U::Index { .. } | U::Generated { .. } | U::Partitioned { .. } | U::Object(_) => CLASS_CLASS_OID,
                };
                let (oid, sub) = user.object(catalog);
                Addr(class, oid, sub)
            });
            let domains = found.domains.iter().map(|d| Addr(TYPE_CLASS_OID, d.oid, 0));
            for reader in users.chain(domains).chain(found.functions.iter().map(|o| Addr(PROC_CLASS_OID, *o, 0))) {
                out.push((reader, Addr(CLASS_CLASS_OID, *relid, attnum(i)), 'n'));
                if has_collation {
                    out.push((reader, Addr(COLLATION_CLASS_OID, collation, 0), 'n'));
                }
            }
        }
    }
    out
}

/// The columns of partitions that foreign keys to the partitioned table reference. PostgreSQL has a constraint of
/// its own for each partition, which takes the foreign key along; `pg_constraint` does not list these.
fn partition_references(catalog: &Catalog) -> Vec<(Addr, Addr, char)> {
    let mut out = Vec::new();
    for con in catalog.tables().flat_map(|t| &t.constraints) {
        let ConstraintKind::ForeignKey { ref_table, ref_columns, .. } = &con.kind else { continue };
        let Some(parent) = catalog.table_q(ref_table).filter(|t| catalog.is_partitioned(t.oid)) else { continue };
        for p in catalog.partition_descendants(parent.oid) {
            let slots = ref_columns.iter().filter_map(|c| p.column_index(&parent.columns.get(*c)?.name));
            let from = Addr(CONSTRAINT_CLASS_OID, con.oid, 0);
            out.extend(slots.map(|slot| (from, Addr(CLASS_CLASS_OID, p.oid, attnum(slot)), 'n')));
        }
    }
    out
}

struct Found {
    object: Addr,
    on: Addr,
    /// It goes with another dropped object.
    silent: bool,
}

/// `findDependentObjects`: an object is added after what depends on it, the newest dependent
/// first, and is said to depend on the object it was first reached from.
struct Walk<'a> {
    edges: &'a Edges,
    /// The objects being visited, for dependency loops.
    path: Vec<Addr>,
    found: Vec<Found>,
    /// Where each object is in `found`.
    at: HashMap<Addr, usize>,
}

impl Walk<'_> {
    /// An object `a` is an internal part or an extension's member of and that is not being visited, if any: `a` cannot
    /// be dropped without it. (A cast to a multirange type is part of both types and of its function.)
    fn owner(&self, a: Addr) -> Option<Addr> {
        let visited = |to: &Addr| self.path.iter().any(|p| p == to || *p == Addr(to.0, to.1, 0));
        self.edges.of(a).find(|(to, d)| matches!(d, 'i' | 'e') && !visited(to)).map(|(to, _)| to)
    }

    /// `a`, or what it is a part of in the end: a multirange type is one of its range type.
    fn outermost(&self, mut a: Addr) -> Addr {
        while let Some(owner) = self.owner(a) {
            a = owner;
        }
        a
    }

    /// Whether `a` is a column of a relation that goes itself.
    fn has_whole(&self, a: Addr) -> bool {
        a.2 != 0 && self.at.contains_key(&Addr(a.0, a.1, 0))
    }

    fn add(&mut self, found: Found) {
        self.at.insert(found.object, self.found.len());
        self.found.push(found);
    }

    fn visit(&mut self, object: Addr, on: Addr, silent: bool) {
        if let Some(f) = self.at.get(&object).and_then(|i| self.found.get_mut(*i)) {
            f.silent |= silent;
        } else if !self.path.contains(&object) {
            self.dependents(object);
            self.add(Found { object, on, silent });
        }
    }

    /// Where a dependent is visited: the newest first. The OIDs of a default and a row type are made up;
    /// PostgreSQL gives them ones after their relation's, when they are created together.
    fn order(&self, a: Addr) -> impl Ord + use<> {
        use std::cmp::Reverse;
        let made_up = matches!(a.0, ATTRDEF_CLASS_OID | TYPE_CLASS_OID);
        // The array type of a row type is a part of that.
        let element = |(to, d): &(Addr, char)| a.0 == TYPE_CLASS_OID && to.0 == a.0 && *d == 'i';
        let a = self.edges.of(a).find(element).map_or(a, |(to, _)| to);
        // PostgreSQL makes the types and functions of an extension with it.
        let extension = self.edges.of(a).find(|(to, d)| *d == 'e' && to.0 == EXTENSION_CLASS_OID && crate::extensions::is_provided(a.1));
        if let Some((to, _)) = extension {
            let newest = u32::MAX - crate::extensions::creation_rank(a.1);
            return (Reverse(to.1), Reverse(0), newest, a.2, Reverse(a.1));
        }
        let part_of = |(to, d): &(Addr, char)| to.0 == CLASS_CLASS_OID && (a.0 != TYPE_CLASS_OID || *d == 'i');
        match self.edges.of(a).filter(|_| made_up).find(part_of) {
            Some((to, _)) => (Reverse(to.1), Reverse(to.2), 0, 0, Reverse(0)),
            None => (Reverse(a.1), Reverse(0), a.0, a.2, Reverse(0)),
        }
    }

    /// What depends on `on`, the newest first, whether it goes silently, and through which part of it.
    fn next(&self, on: Addr) -> Vec<(Addr, bool, Addr)> {
        // A partition's index goes with its table, which depends on the parent anyway.
        let direct = self.edges.on(on).filter(|(_, deptype)| !matches!(deptype, 'P' | 'S'));
        let mut next: Vec<(Addr, bool, Addr)> = direct
            .map(|(from, deptype)| match self.owner(from) {
                // Reached from outside its owner: the owner goes.
                Some(owner) => (self.outermost(owner), false, from),
                None => (from, matches!(deptype, 'a' | 'i' | 'e' | 'x'), from),
            })
            .collect();
        // Another column of the same relation (a generated one) goes on its own.
        next.retain(|(a, _, _)| (a.0, a.1) != (on.0, on.1) || (on.2 != 0 && a.2 != 0 && a.2 != on.2));
        // An object with an OID of its own is as old as that says, whatever its owner's.
        let own = |from: Addr| matches!(from.0, ATTRDEF_CLASS_OID | PROC_CLASS_OID | CAST_CLASS_OID);
        next.sort_by_cached_key(|(a, _, from)| self.order(if own(*from) { *from } else { *a }));
        next
    }

    fn dependents(&mut self, on: Addr) {
        self.path.push(on);
        for (object, silent, _) in self.next(on) {
            self.visit(object, on, silent);
        }
        self.path.pop();
    }
}

/// The table and column whose default is `pg_attrdef` row `attrdef`.
pub(crate) fn default_column(
    catalog: &Catalog,
    env: &crate::session::SessionEnv,
    attrdef: Oid,
) -> Option<(pgmem_catalog::QualName, String)> {
    let (table, column) = attrdef_info(&Model::new(catalog, env), attrdef)?;
    let table = catalog.table_by_oid(table)?;
    let slot = usize::try_from(column).ok()?.checked_sub(1)?;
    Some((table.qualified(), table.columns.get(slot)?.name.clone()))
}

pub(super) fn pg_depend(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(super::pg_catalog::PG_DEPEND);
    Ok(dependencies(&m)
        .into_iter()
        .map(|(from, to, deptype)| {
            s.row(vec![
                ("classid", oid(from.0)),
                ("objid", oid(from.1)),
                ("objsubid", Value::Int4(from.2)),
                ("refclassid", oid(to.0)),
                ("refobjid", oid(to.1)),
                ("refobjsubid", Value::Int4(to.2)),
                ("deptype", ch(deptype)),
            ])
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// pg_rewrite
// ---------------------------------------------------------------------------------------------

pub(super) const PG_REWRITE: &str = "oid:oid, rulename:name, ev_class:oid, ev_type:\"char\"=1, ev_enabled:\"char\"=O, \
    is_instead:bool=t, ev_qual:pg_node_tree=<>, ev_action:pg_node_tree";

/// Views and materialized views, the relations with a `_RETURN` rule, with their queries
/// deparsed (borrowed, not cloned: cloning a deep query recurses as deeply as it nests).
fn rule_relations(m: &Model) -> Vec<(pgmem_catalog::Oid, String)> {
    let views = m.views().into_iter().map(|v| (v.oid, crate::deparse::deparse_view(m.catalog, v)));
    let matviews = m.tables().into_iter().filter_map(|t| Some((t.oid, crate::deparse::deparse_matview(m.catalog, t)?)));
    views.chain(matviews).map(|(oid, text)| (oid, text.unwrap_or_default())).collect()
}

pub(super) fn pg_rewrite(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_REWRITE);
    // Postgres stores the query's node tree; pgmem keeps the view's SQL text there.
    let views = rule_relations(&m).into_iter().map(|(o, action)| {
        s.row(vec![("oid", oid(rule_oid(o))), ("rulename", name(RETURN_RULE)), ("ev_class", oid(o)), ("ev_action", txt(action))])
    });
    let rules = m.catalog.rules().map(|r| {
        let (condition, actions) = crate::deparse::deparse_rule_parts(m.catalog, r).unwrap_or_default();
        s.row(vec![
            ("oid", oid(r.oid)),
            ("rulename", name(&r.name)),
            ("ev_class", oid(r.table)),
            ("ev_type", ch(crate::rules::event_code(r.event))),
            ("ev_enabled", ch(r.enabled)),
            ("is_instead", boolean(r.instead)),
            ("ev_qual", txt(condition.unwrap_or_else(|| "<>".to_owned()))),
            ("ev_action", txt(actions)),
        ])
    });
    Ok(views.chain(rules).collect())
}

pub(super) const PG_RULES: &str = "schemaname:name, tablename:name, rulename:name, definition:text";

/// The rules PostgreSQL itself has, as `pg_rules` shows them.
const SYSTEM_RULES: [(&str, &str); 2] = [
    ("pg_settings_u", "\n   WHERE (new.name = old.name) DO  SELECT set_config(old.name, new.setting, false) AS set_config;"),
    ("pg_settings_n", " DO INSTEAD NOTHING;"),
];

pub(super) fn pg_rules(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(PG_RULES);
    let system = SYSTEM_RULES.iter().map(|(rule, rest)| {
        let definition = format!("CREATE RULE {rule} AS\n    ON UPDATE TO pg_catalog.pg_settings{rest}");
        s.row(vec![
            ("schemaname", name("pg_catalog")),
            ("tablename", name("pg_settings")),
            ("rulename", name(rule)),
            ("definition", txt(definition)),
        ])
    });
    let mut rows: Vec<Row> = system.collect();
    for r in m.catalog.rules() {
        let Some(rel) = m.catalog.relation_by_oid(r.table) else { continue };
        rows.push(s.row(vec![
            ("schemaname", name(rel.schema())),
            ("tablename", name(rel.name())),
            ("rulename", name(&r.name)),
            ("definition", txt(crate::deparse::deparse_rule(m.catalog, r, false)?)),
        ]));
    }
    Ok(rows)
}

/// `pg_get_ruledef(oid)` of a user's rule, or of the rule that is a view's query.
pub fn ruledef(catalog: &Catalog, o: Oid, pretty: bool) -> SqlResult<Option<String>> {
    if let Some(r) = catalog.rule_by_oid(o) {
        return crate::deparse::deparse_rule(catalog, r, pretty).map(Some);
    }
    let relation = o.checked_sub(RULE_OID_BASE).and_then(|rel| catalog.relation_by_oid(rel));
    let (schema, relname, query) = match &relation {
        Some(Relation::View(v)) => (&v.schema, &v.name, crate::deparse::deparse_view(catalog, v)?),
        Some(Relation::Table(t)) => match crate::deparse::deparse_matview(catalog, t) {
            Some(query) => (&t.schema, &t.name, query?),
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let on = if pretty { crate::deparse::relation_name(catalog, schema, relname) } else { qualified(schema, relname) };
    Ok(Some(format!("CREATE RULE \"{RETURN_RULE}\" AS\n    ON SELECT TO {on} DO INSTEAD {query}")))
}

// ---------------------------------------------------------------------------------------------
// Object addresses
// ---------------------------------------------------------------------------------------------

/// A relation as the object-address functions name it.
struct Rel {
    schema: String,
    name: String,
    /// `pg_identify_object`'s type: table, view, index, ...
    kind: &'static str,
    visible: bool,
    columns: Vec<String>,
}

fn rel_info(catalog: &Catalog, o: Oid) -> Option<Rel> {
    let rel = |schema: &str, name: &str, kind, columns| Rel {
        schema: schema.to_owned(),
        name: name.to_owned(),
        kind,
        visible: crate::reg::relation_visible(catalog, schema, name),
        columns,
    };
    if let Some(r) = catalog.relation_by_oid(o) {
        return Some(match &r {
            Relation::Table(t) => {
                let kind = if t.matview.is_some() { "materialized view" } else { "table" };
                rel(&t.schema, &t.name, kind, Model::table_atts(t).into_iter().map(|a| a.name).collect())
            }
            Relation::View(v) => rel(&v.schema, &v.name, "view", v.columns.clone()),
            Relation::Sequence(s) => {
                rel(&s.schema, &s.name, "sequence", ["last_value", "log_cnt", "is_called"].map(str::to_owned).to_vec())
            }
            Relation::Index { table, index } => {
                let cols = catalog.table_q(table).map(|t| Model::index_atts(t, index).into_iter().map(|a| a.name).collect());
                rel(&table.schema, &index.name, "index", cols.unwrap_or_default())
            }
        });
    }
    for t in catalog.types() {
        if let TypeDefKind::Composite { relid, .. } = &t.kind
            && *relid == o
        {
            return Some(Rel {
                schema: t.schema.clone(),
                name: t.name.clone(),
                kind: "composite type",
                visible: catalog.type_visible(&t.schema, &t.name),
                columns: t.kind.attributes().into_iter().map(|(f, _)| f.name.clone()).collect(),
            });
        }
    }
    let d = super::system_relation_by_oid(o)?;
    Some(Rel {
        schema: d.schema.to_owned(),
        name: d.name.to_owned(),
        kind: if d.kind == 'v' { "view" } else { "table" },
        visible: d.schema == "pg_catalog",
        columns: Spec::parse(d.spec).columns().into_iter().map(|(n, _)| n).collect(),
    })
}

impl Rel {
    fn description(&self) -> String {
        let name = if self.visible { quote_ident(&self.name) } else { self.identity() };
        format!("{} {name}", self.kind)
    }

    fn column(&self, sub: i32) -> Option<&str> {
        usize::try_from(sub).ok().and_then(|i| i.checked_sub(1)).and_then(|i| self.columns.get(i)).map(String::as_str)
    }

    fn identity(&self) -> String {
        qualified(&self.schema, &self.name)
    }
}

fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// A type: schema, typname, `format_type_be` text and `format_type_be_qualified` text.
struct TypeInfo {
    schema: String,
    typname: String,
    short: String,
    full: String,
}

fn type_info(catalog: &Catalog, o: Oid) -> Option<TypeInfo> {
    for t in catalog.types() {
        if t.oid != o && t.array_oid != o {
            continue;
        }
        let visible = catalog.type_visible(&t.schema, &t.name);
        let short = if visible { quote_ident(&t.name) } else { qualified(&t.schema, &t.name) };
        let full = qualified(&t.schema, &t.name);
        let schema = t.schema.clone();
        return Some(if t.oid == o {
            TypeInfo { schema, typname: t.name.clone(), short, full }
        } else {
            TypeInfo { schema, typname: catalog.array_type_name(t.oid, &t.name), short: format!("{short}[]"), full: format!("{full}[]") }
        });
    }
    if let Some((rel, array)) = rowtype_relation(catalog, o) {
        let r = rel_info(catalog, rel)?;
        let short = if r.visible { quote_ident(&r.name) } else { r.identity() };
        let full = r.identity();
        return Some(if array {
            TypeInfo {
                typname: catalog.array_type_name(rel, &r.name),
                schema: r.schema,
                short: format!("{short}[]"),
                full: format!("{full}[]"),
            }
        } else {
            TypeInfo { schema: r.schema, typname: r.name, short, full }
        });
    }
    if let Some((typname, schema, array)) = crate::extensions::type_by_oid(catalog, o) {
        let suffix = if array { "[]" } else { "" };
        let full = format!("{}{suffix}", qualified(&schema, typname));
        let short = if crate::extensions::schema_visible(catalog, &schema) { format!("{typname}{suffix}") } else { full.clone() };
        let typname = if array { format!("_{typname}") } else { typname.to_owned() };
        return Some(TypeInfo { schema, typname, short, full });
    }
    let (typname, formatted) = builtin_type_names(catalog, o)?;
    // The types of information_schema print qualified already.
    if formatted.starts_with("information_schema.") {
        return Some(TypeInfo { schema: "information_schema".to_owned(), typname, short: formatted.clone(), full: formatted });
    }
    let full = builtin_qualified(&typname, &formatted);
    Some(TypeInfo { schema: "pg_catalog".to_owned(), typname, short: formatted, full })
}

/// (typname, format_type) of a builtin type.
fn builtin_type_names(catalog: &Catalog, o: Oid) -> Option<(String, String)> {
    if let Some((_, n, f)) = super::builtin_type_name(|x, _| x == o) {
        return Some((n.to_owned(), f.to_owned()));
    }
    let row_type = super::system_row_types().iter().find(|t| t.oid == o || t.array_oid == o);
    let typname = match row_type {
        Some(t) if t.oid == o => t.name.clone(),
        Some(t) => pgmem_catalog::default_array_name(&t.name),
        None => (*super::pg_catalog::builtin_type(o)?.fields.get(1)?).to_owned(),
    };
    let formatted = crate::funcs::catalog::format_type(o, -1, catalog).unwrap_or_else(|| typname.clone());
    Some((typname, formatted))
}

/// `format_type_be_qualified` of a builtin type: the types `format_type_extended` names
/// specially (SQL-standard names, and `json`) stay bare, the others get `pg_catalog.`.
fn builtin_qualified(typname: &str, formatted: &str) -> String {
    if let Some(elem) = formatted.strip_suffix("[]") {
        let elem_name = typname.strip_prefix('_').unwrap_or(typname);
        return format!("{}[]", builtin_qualified(elem_name, elem));
    }
    const SPECIAL: [&str; 17] = [
        "bit",
        "bool",
        "bpchar",
        "float4",
        "float8",
        "int2",
        "int4",
        "int8",
        "interval",
        "json",
        "numeric",
        "time",
        "timetz",
        "timestamp",
        "timestamptz",
        "varbit",
        "varchar",
    ];
    if SPECIAL.contains(&typname) { formatted.to_owned() } else { format!("pg_catalog.{}", quote_ident(typname)) }
}

/// A function: schema, name, whether the search path finds it, input argument types, and
/// `pg_identify_object`'s type: function, procedure or aggregate.
struct ProcInfo {
    schema: String,
    name: String,
    visible: bool,
    args: Vec<Oid>,
    kind: &'static str,
}

fn proc_info(m: &Model, o: Oid) -> Option<ProcInfo> {
    if let Some(f) = m.catalog.function_by_oid(o) {
        let args = input_args(f).iter().map(|a| type_oid(m.catalog, &a.ty)).collect();
        return Some(ProcInfo {
            schema: f.schema.clone(),
            name: f.name.clone(),
            visible: m.catalog.function_visible(f, &super::builtin_function_exists),
            args,
            kind: match f.kind() {
                'a' => "aggregate",
                'p' => "procedure",
                _ => "function",
            },
        });
    }
    if let Some(p) = crate::extensions::extension_procs().iter().find(|p| p.oid == o) {
        let schema = m.catalog.extension(p.extension)?.schema.clone();
        let visible = crate::extensions::schema_visible(m.catalog, &schema);
        return Some(ProcInfo {
            schema,
            name: p.name.to_owned(),
            visible,
            args: p.args.clone(),
            kind: if p.kind == 'a' { "aggregate" } else { "function" },
        });
    }
    let p = super::builtin_proc(o)?;
    Some(ProcInfo {
        schema: p.schema().to_owned(),
        name: p.name.to_owned(),
        visible: p.schema() == "pg_catalog",
        args: p.args.clone(),
        kind: if p.is_aggregate() { "aggregate" } else { "function" },
    })
}

pub(crate) fn type_text(catalog: &Catalog, o: Oid, qualified: bool) -> String {
    type_info(catalog, o).map_or_else(|| "???".to_owned(), |t| if qualified { t.full } else { t.short })
}

/// `format_type_be` (or `format_type_be_qualified`) of a resolved type: user types are
/// schema-qualified unless visible on the search path, builtins print bare (or `pg_catalog.`).
pub(crate) fn type_name_text(catalog: &Catalog, ty: &Type, qualified: bool) -> String {
    let o = type_oid(catalog, ty);
    type_text(catalog, o, qualified)
}

fn namespace_name(m: &Model, o: Oid) -> Option<String> {
    match o {
        PG_CATALOG_NAMESPACE_OID => Some("pg_catalog".to_owned()),
        PG_TOAST_NAMESPACE_OID => Some("pg_toast".to_owned()),
        INFORMATION_SCHEMA_NAMESPACE_OID => Some("information_schema".to_owned()),
        _ => m.catalog.schema_by_oid(o).map(|s| s.name.clone()),
    }
}

fn language_name(o: Oid) -> Option<&'static str> {
    Some(match o {
        12 => "internal",
        13 => "c",
        14 => "sql",
        PLPGSQL_LANGUAGE_OID => "plpgsql",
        _ => return None,
    })
}

fn extension_name(m: &Model, o: Oid) -> Option<String> {
    if o == PLPGSQL_EXTENSION_OID {
        return Some("plpgsql".to_owned());
    }
    m.catalog.extensions().find(|e| e.oid == o).map(|e| e.name.clone())
}

/// What a constraint belongs to.
enum ConOwner {
    Table(Oid),
    Domain(Oid),
}

fn constraint_info(m: &Model, o: Oid) -> Option<(String, ConOwner)> {
    if let Some(c) = m.constraint_by_oid(o) {
        return Some((c.name, ConOwner::Table(c.table.oid)));
    }
    if let Some(t) = m.catalog.triggers().find(|t| t.constraint == o) {
        return Some((t.constraint_name.clone(), ConOwner::Table(t.table)));
    }
    m.catalog
        .types()
        .find_map(|t| super::domain_constraints(m.catalog, t).into_iter().find(|c| c.oid == o).map(|c| (c.name, ConOwner::Domain(t.oid))))
}

/// The column a default belongs to: (table OID, attnum).
fn attrdef_info(m: &Model, o: Oid) -> Option<(Oid, i32)> {
    m.tables().into_iter().find_map(|t| {
        t.live_columns().find(|(i, c)| has_attrdef(m.catalog, t, c) && attrdef_oid(t.oid, i + 1) == o).map(|(i, _)| (t.oid, attnum(i)))
    })
}

/// A rule's name and the relation it is on.
fn rule_info(m: &Model, o: Oid) -> Option<(String, Oid)> {
    if let Some(r) = m.catalog.rule_by_oid(o) {
        return Some((r.name.clone(), r.table));
    }
    let views = m.views().into_iter().map(|v| v.oid);
    views
        .chain(m.tables().into_iter().filter(|t| t.matview.is_some()).map(|t| t.oid))
        .find(|v| rule_oid(*v) == o)
        .map(|v| (RETURN_RULE.to_owned(), v))
}

/// A cast's (source, target) type OIDs: builtin, an installed extension's or `CREATE CAST`.
fn cast_info(m: &Model, o: Oid) -> Option<(Oid, Oid)> {
    if let Some(c) = m.catalog.casts().find(|c| c.oid == o) {
        return Some((type_oid(m.catalog, &c.source), type_oid(m.catalog, &c.target)));
    }
    if let Some(c) = crate::extensions::extension_casts().iter().find(|c| c.oid == o) {
        return m.catalog.extension(c.extension).map(|_| (c.source, c.target));
    }
    super::pg_catalog::builtin_cast_by_oid(o)
}

/// A relation's description, or its column's (`objsubid` > 0).
fn rel_description(m: &Model, rel: Oid, sub: i32) -> Option<String> {
    let r = rel_info(m.catalog, rel)?;
    if sub == 0 {
        return Some(r.description());
    }
    Some(format!("column {} of {}", r.column(sub)?, r.description()))
}

/// `pg_describe_object(classid, objid, objsubid)`.
fn describe_object(m: &Model, class: Oid, o: Oid, sub: i32) -> Option<String> {
    let catalog = m.catalog;
    match class {
        CLASS_CLASS_OID => rel_description(m, o, sub),
        TYPE_CLASS_OID => type_info(catalog, o).map(|t| format!("type {}", t.short)),
        PROC_CLASS_OID => {
            let p = proc_info(m, o)?;
            let fname = if p.visible { quote_ident(&p.name) } else { qualified(&p.schema, &p.name) };
            let args: Vec<String> = p.args.iter().map(|a| type_text(catalog, *a, false)).collect();
            Some(format!("function {fname}({})", args.join(",")))
        }
        NAMESPACE_CLASS_OID => namespace_name(m, o).map(|n| format!("schema {n}")),
        LANGUAGE_CLASS_OID => language_name(o).map(|n| format!("language {n}")),
        EXTENSION_CLASS_OID => extension_name(m, o).map(|n| format!("extension {n}")),
        CONSTRAINT_CLASS_OID => {
            let (cname, owner) = constraint_info(m, o)?;
            Some(match owner {
                ConOwner::Table(t) => format!("constraint {cname} on {}", rel_description(m, t, 0)?),
                ConOwner::Domain(_) => format!("constraint {cname}"),
            })
        }
        ATTRDEF_CLASS_OID => {
            let (t, a) = attrdef_info(m, o)?;
            Some(format!("default value for {}", rel_description(m, t, a)?))
        }
        REWRITE_CLASS_OID => {
            let (rule, relation) = rule_info(m, o)?;
            Some(format!("rule {rule} on {}", rel_description(m, relation, 0)?))
        }
        TRIGGER_CLASS_OID => {
            let t = m.catalog.triggers().find(|t| t.oid == o)?;
            Some(format!("trigger {} on {}", t.name, rel_description(m, t.table, 0)?))
        }
        POLICY_CLASS_OID => {
            let p = m.catalog.policy_by_oid(o)?;
            Some(format!("policy {} on {}", p.name, rel_description(m, p.table, 0)?))
        }
        CAST_CLASS_OID => {
            let (s, t) = cast_info(m, o)?;
            Some(format!("cast from {} to {}", type_text(catalog, s, false), type_text(catalog, t, false)))
        }
        COLLATION_CLASS_OID => crate::collation::display(catalog, o).map(|n| format!("collation {n}")),
        OPERATOR_CLASS_OID => {
            operators::by_oid(catalog, o).map(|o| format!("operator {}", crate::reg::operator_signature(catalog, o, false)))
        }
        OPCLASS_CLASS_OID => {
            crate::opclass::class_named(catalog, o).map(|n| format!("operator class {} for access method {}", n.shown(), n.method))
        }
        OPFAMILY_CLASS_OID => {
            crate::opclass::family_named(catalog, o).map(|n| format!("operator family {} for access method {}", n.shown(), n.method))
        }
        EVENT_TRIGGER_CLASS_OID => catalog.event_trigger_by_oid(o).map(|t| crate::event_triggers::describe(t)),
        STATISTIC_EXT_CLASS_OID => {
            let st = catalog.statistics_by_oid(o)?;
            let found = crate::statistics::lookup(catalog, &ir::ObjectName(vec![st.name.clone()])).ok().flatten();
            let visible = found.is_some_and(|f| f.oid == o);
            Some(format!("statistics object {}", if visible { quote_ident(&st.name) } else { qualified(&st.schema, &st.name) }))
        }
        _ => None,
    }
}

/// `pg_identify_object` (type, schema, name, identity) and `pg_identify_object_as_address`
/// (type, object_names, object_args) of an object.
struct Identity {
    kind: String,
    schema: Option<String>,
    name: Option<String>,
    identity: String,
    names: Vec<String>,
    args: Vec<String>,
}

fn class_kind(class: Oid) -> Option<&'static str> {
    Some(match class {
        CLASS_CLASS_OID => "relation",
        TYPE_CLASS_OID => "type",
        PROC_CLASS_OID => "function",
        NAMESPACE_CLASS_OID => "schema",
        LANGUAGE_CLASS_OID => "language",
        EXTENSION_CLASS_OID => "extension",
        CONSTRAINT_CLASS_OID => "constraint",
        ATTRDEF_CLASS_OID => "default value",
        REWRITE_CLASS_OID => "rule",
        TRIGGER_CLASS_OID => "trigger",
        POLICY_CLASS_OID => "policy",
        CAST_CLASS_OID => "cast",
        COLLATION_CLASS_OID => "collation",
        OPERATOR_CLASS_OID => "operator",
        OPCLASS_CLASS_OID => "operator class",
        OPFAMILY_CLASS_OID => "operator family",
        EVENT_TRIGGER_CLASS_OID => "event trigger",
        STATISTIC_EXT_CLASS_OID => "statistics object",
        _ => return None,
    })
}

fn ident(kind: &str, schema: Option<String>, name: Option<String>, identity: String, names: Vec<String>, args: Vec<String>) -> Identity {
    Identity { kind: kind.to_owned(), schema, name, identity, names, args }
}

/// A named object in a schema (collation, statistics object).
fn in_schema(kind: &str, schema: String, n: String) -> Identity {
    ident(kind, Some(quote_ident(&schema)), Some(quote_ident(&n)), qualified(&schema, &n), vec![schema, n], vec![])
}

/// An operator class or family.
fn of_method(kind: &str, n: crate::opclass::Named) -> Identity {
    let identity = format!("{} USING {}", n.qualified(), n.method);
    let (schema, name) = (Some(quote_ident(&n.schema)), Some(quote_ident(n.name)));
    ident(kind, schema, name, identity, vec![n.method.to_owned(), n.schema, n.name.to_owned()], vec![])
}

/// A named object outside any schema (schema, language, extension, event trigger).
fn global(kind: &str, n: String) -> Identity {
    ident(kind, None, Some(quote_ident(&n)), quote_ident(&n), vec![n], vec![])
}

fn identify(m: &Model, class: Oid, o: Oid, sub: i32) -> Option<Identity> {
    let catalog = m.catalog;
    match class {
        CLASS_CLASS_OID => {
            let r = rel_info(catalog, o)?;
            if sub == 0 {
                return Some(ident(r.kind, Some(r.schema.clone()), Some(r.name.clone()), r.identity(), vec![r.schema, r.name], vec![]));
            }
            let col = r.column(sub)?.to_owned();
            let identity = format!("{}.{}", r.identity(), quote_ident(&col));
            let kind = format!("{} column", r.kind);
            Some(ident(&kind, Some(r.schema.clone()), Some(r.name.clone()), identity, vec![r.schema, r.name, col], vec![]))
        }
        TYPE_CLASS_OID => {
            let t = type_info(catalog, o)?;
            Some(ident("type", Some(t.schema), Some(quote_ident(&t.typname)), t.full.clone(), vec![t.full], vec![]))
        }
        PROC_CLASS_OID => {
            let p = proc_info(m, o)?;
            let args: Vec<String> = p.args.iter().map(|a| type_text(catalog, *a, true)).collect();
            let identity = format!("{}({})", qualified(&p.schema, &p.name), args.join(","));
            Some(ident(p.kind, Some(p.schema.clone()), None, identity, vec![p.schema, p.name], args))
        }
        NAMESPACE_CLASS_OID => namespace_name(m, o).map(|n| global("schema", n)),
        LANGUAGE_CLASS_OID => language_name(o).map(|n| global("language", n.to_owned())),
        EXTENSION_CLASS_OID => extension_name(m, o).map(|n| global("extension", n)),
        CONSTRAINT_CLASS_OID => match constraint_info(m, o)? {
            (cname, ConOwner::Table(t)) => {
                let r = rel_info(catalog, t)?;
                let identity = format!("{} on {}", quote_ident(&cname), r.identity());
                Some(ident("table constraint", Some(r.schema.clone()), None, identity, vec![r.schema, r.name, cname], vec![]))
            }
            (cname, ConOwner::Domain(d)) => {
                let t = type_info(catalog, d)?;
                let identity = format!("{} on {}", quote_ident(&cname), t.full);
                Some(ident("domain constraint", Some(t.schema), None, identity, vec![t.full], vec![cname]))
            }
        },
        ATTRDEF_CLASS_OID => {
            let (t, a) = attrdef_info(m, o)?;
            let r = rel_info(catalog, t)?;
            let col = r.column(a)?.to_owned();
            let identity = format!("for {}.{}", r.identity(), quote_ident(&col));
            Some(ident("default value", None, None, identity, vec![r.schema, r.name, col], vec![]))
        }
        REWRITE_CLASS_OID => {
            let (rule, relation) = rule_info(m, o)?;
            let r = rel_info(catalog, relation)?;
            let identity = format!("{} on {}", quote_ident(&rule), r.identity());
            Some(ident("rule", None, None, identity, vec![r.schema, r.name, rule], vec![]))
        }
        TRIGGER_CLASS_OID => {
            let t = m.catalog.triggers().find(|t| t.oid == o)?;
            let r = rel_info(catalog, t.table)?;
            let identity = format!("{} on {}", quote_ident(&t.name), r.identity());
            Some(ident("trigger", None, None, identity, vec![r.schema, r.name, t.name.clone()], vec![]))
        }
        POLICY_CLASS_OID => {
            let p = catalog.policy_by_oid(o)?;
            let r = rel_info(catalog, p.table)?;
            let identity = format!("{} on {}", quote_ident(&p.name), r.identity());
            Some(ident("policy", None, None, identity, vec![r.schema, r.name, p.name.clone()], vec![]))
        }
        CAST_CLASS_OID => {
            let (s, t) = cast_info(m, o)?;
            let (s, t) = (type_text(catalog, s, true), type_text(catalog, t, true));
            Some(ident("cast", None, None, format!("({s} AS {t})"), vec![s], vec![t]))
        }
        OPERATOR_CLASS_OID => {
            let o = operators::by_oid(catalog, o)?;
            let (schema, identity) = (operators::schema(catalog, o).to_owned(), crate::reg::operator_signature(catalog, o, true));
            let names = vec![schema.clone(), o.name.to_owned()];
            // The left operand that a prefix operator lacks is left out here.
            let args = [o.left, o.right].into_iter().filter(|t| *t != 0).map(|t| type_text(catalog, t, true)).collect();
            Some(ident("operator", Some(quote_ident(&schema)), None, identity, names, args))
        }
        OPCLASS_CLASS_OID => crate::opclass::class_named(catalog, o).map(|n| of_method("operator class", n)),
        OPFAMILY_CLASS_OID => crate::opclass::family_named(catalog, o).map(|n| of_method("operator family", n)),
        COLLATION_CLASS_OID => crate::collation::names(catalog, o).map(|(schema, n)| in_schema("collation", schema, n)),
        EVENT_TRIGGER_CLASS_OID => catalog.event_trigger_by_oid(o).map(|t| global("event trigger", t.name.clone())),
        STATISTIC_EXT_CLASS_OID => {
            catalog.statistics_by_oid(o).map(|st| in_schema("statistics object", st.schema.clone(), st.name.clone()))
        }
        _ => None,
    }
}

fn address_args(a: &[Value]) -> Option<(Oid, Oid, i32)> {
    let o = |v: &Value| match v {
        Value::Oid(o) | Value::Reg(_, o, _) => Some(*o),
        other => other.as_i64().and_then(|n| u32::try_from(n).ok()),
    };
    Some((o(a.first()?)?, o(a.get(1)?)?, a.get(2)?.as_i64().and_then(|n| i32::try_from(n).ok())?))
}

fn opt_text(s: Option<String>) -> Value {
    s.map_or(Value::Null, Value::Text)
}

fn text_array(items: Vec<String>) -> Value {
    Value::Array(items.into_iter().map(Value::Text).collect())
}

/// A record of the type whose OID the binder passed after the declared arguments.
fn record(a: &[Value], fields: Row) -> SqlResult<Value> {
    let Some(Value::Oid(record)) = a.get(3) else { return Err(SqlError::internal("a record without its type")) };
    Ok(Value::Record(*record, fields))
}

/// `pg_describe_object(classid oid, objid oid, objsubid int4)`.
pub fn describe_object_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some((class, o, sub)) = address_args(a) else { return Ok(Value::Null) };
    Ok(opt_text(describe_object(&snapshot(ctx), class, o, sub)))
}

/// `pg_identify_object(classid, objid, objsubid)`: a record of the type `a[3]` (type, schema,
/// name, identity).
pub fn identify_object_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some((class, o, sub)) = address_args(a) else { return Ok(Value::Null) };
    let row = match identify(&snapshot(ctx), class, o, sub) {
        Some(i) => vec![Value::Text(i.kind), opt_text(i.schema), opt_text(i.name), Value::Text(i.identity)],
        None => vec![opt_text(class_kind(class).map(str::to_owned)), Value::Null, Value::Null, Value::Null],
    };
    record(a, row)
}

/// `pg_identify_object_as_address(classid, objid, objsubid)`: a record of the type `a[3]` (type,
/// object_names, object_args).
pub fn identify_object_as_address_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some((class, o, sub)) = address_args(a) else { return Ok(Value::Null) };
    let row = match identify(&snapshot(ctx), class, o, sub) {
        Some(i) => vec![Value::Text(i.kind), text_array(i.names), text_array(i.args)],
        None => vec![opt_text(class_kind(class).map(str::to_owned)), Value::Null, Value::Null],
    };
    record(a, row)
}
