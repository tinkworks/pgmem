//! What stored queries and SQL-standard bodies call the columns of the relations they read and write. PostgreSQL
//! stores attribute numbers, and next to them the names the columns had, as the range table entry shows them.
//! pgmem's queries name columns, and hold what each relation's were called when they were stored
//! ([`ObjectName::stored_relation`]): a column that is renamed is still found, and one added later is not taken
//! for another of its name, nor for part of a `*`.

use crate::bind::{Scope, ScopeCol};
use pgmem_catalog::{Catalog, Relation, TableDef, ViewDef};
use pgmem_ir::{self as ir, ItemColumns, ObjectName};
use std::borrow::Cow;

/// Starts the name of a column that the query being bound does not know.
const UNSEEN: char = '\u{1}';

pub(crate) fn is_unseen(name: &str) -> bool {
    name.starts_with(UNSEEN)
}

/// The columns of `rel` by attribute number, as [`ObjectName::stored_relation`] takes them. One without columns has
/// a column that cannot be named: without a list, the query would know those added later.
pub(crate) fn columns_of(rel: &Relation) -> Vec<String> {
    let mut names = match rel {
        Relation::Table(t) => t.columns.iter().map(|c| if c.dropped { String::new() } else { c.name.clone() }).collect(),
        Relation::View(v) => v.columns.clone(),
        Relation::Sequence(_) | Relation::Index { .. } => return Vec::new(),
    };
    if names.is_empty() {
        names.push(String::new());
    }
    names
}

/// What a FROM item calls the columns of its relation, by attribute number: `aliases` are those of its alias.
/// `None` when it calls them what they are called now, but for the aliases.
pub(crate) fn of_item(name: &ObjectName, aliases: &[String]) -> Option<Vec<String>> {
    let mut names = name.stored_columns()?.to_vec();
    names.iter_mut().filter(|n| !n.is_empty()).zip(aliases).for_each(|(n, alias)| n.clone_from(alias));
    Some(names)
}

/// What a query being stored calls the columns of a function in FROM, `cols`. `None` if its result is not composite.
pub(crate) fn of_function(cols: &[ScopeCol]) -> Option<ItemColumns> {
    let ty = cols.iter().find_map(|c| c.attribute)?.0;
    let attributes = cols.iter().filter_map(|c| Some((c.attribute?.1, c.name.clone()))).collect();
    let ordinality = cols.iter().find(|c| c.attribute.is_none() && !c.dropped).map(|c| c.name.clone());
    Some(ItemColumns { ty, attributes, ordinality })
}

/// The scope of a function in FROM for the stored query that calls its columns `names`.
pub(crate) fn name_function(mut scope: Scope, names: &ItemColumns) -> Scope {
    for c in scope.cols.iter_mut().filter(|c| !c.dropped) {
        match c.attribute {
            Some((_, id)) => {
                let known = names.attributes.iter().find(|(n, _)| *n == id);
                c.name = known.map_or_else(|| format!("{UNSEEN}{id}"), |(_, name)| name.clone());
            }
            None => {
                if let Some(name) = &names.ordinality {
                    c.name.clone_from(name);
                }
            }
        }
    }
    Scope::from_cols(scope.cols)
}

/// The name in `names` of the column in `slot`.
pub(crate) fn name_in(names: &[String], slot: usize) -> String {
    names.get(slot).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| format!("{UNSEEN}{slot}"))
}

/// [`of_item`] for the live columns of the table, in order.
pub(crate) fn of_live_columns(catalog: &Catalog, name: &ObjectName, aliases: &[String]) -> Option<Vec<String>> {
    let names = of_item(name, aliases)?;
    let Some(Relation::Table(t)) = catalog.pinned_relation(name) else { return None };
    Some(t.live_columns().map(|(slot, _)| name_in(&names, slot)).collect())
}

/// What the statement with target `name`, which is `named`, calls the columns of `table`: `named` itself, or a
/// partition, child or parent of it that the statement runs on.
fn of_target(name: &ObjectName, named: &TableDef, table: &TableDef) -> Option<Vec<String>> {
    let names = name.stored_columns()?;
    if named.oid == table.oid {
        return Some(names.to_vec());
    }
    let same = |c: &str| named.column_index(c).and_then(|slot| names.get(slot)).cloned();
    Some(table.columns.iter().map(|c| if c.dropped { None } else { same(&c.name) }.unwrap_or_default()).collect())
}

/// `scope`, which starts with the row of `table`, for the expressions of the statement with target `name`, which
/// is `named`.
pub(crate) fn name_target(mut scope: Scope, name: &ObjectName, named: &TableDef, table: &TableDef) -> Scope {
    if let Some(names) = of_target(name, named, table) {
        name_row(&mut scope.cols[..table.columns.len()], &names);
        scope.star.retain(|i| !is_unseen(&scope.cols[*i].name));
    }
    scope
}

/// Gives the columns of a row, in the order of their attribute numbers, their `names`.
pub(crate) fn name_row(cols: &mut [ScopeCol], names: &[String]) {
    for (slot, c) in cols.iter_mut().enumerate().filter(|(_, c)| !c.dropped) {
        c.name = name_in(names, slot);
    }
}

/// The target `name`, which is `named`, for the statement run on `child` instead.
pub(crate) fn child_target(name: &ObjectName, named: &TableDef, child: &TableDef) -> ObjectName {
    match of_target(name, named, child) {
        Some(names) => ObjectName::stored_relation(child.oid, name.base(), names).with_current_lists(),
        None => ObjectName(vec![child.schema.clone(), child.name.clone()]),
    }
}

/// The slot of the column that a column list of the statement with target `name`, which is `table`, calls
/// `column`.
pub(crate) fn listed_slot(name: &ObjectName, table: &TableDef, column: &str) -> Option<usize> {
    match name.listed_columns() {
        Some(names) => {
            let live = |slot: &usize| table.columns.get(*slot).is_some_and(|c| !c.dropped);
            names.iter().position(|n| !n.is_empty() && n == column).filter(live)
        }
        None => table.column_index(column),
    }
}

/// `stmt` of a SQL-standard body to be run: the columns that it and its WITH queries write to are listed under
/// the names they have now, which is what rules, triggers and the errors about them go by.
pub(crate) fn to_run<'a>(stmt: &'a ir::Statement, catalog: &Catalog) -> Cow<'a, ir::Statement> {
    if !writes_renamed(stmt, catalog) {
        return Cow::Borrowed(stmt);
    }
    let mut stmt = stmt.clone();
    list_current(&mut stmt, catalog);
    Cow::Owned(stmt)
}

fn with_queries(stmt: &ir::Statement) -> impl Iterator<Item = &ir::Statement> {
    let with = match stmt {
        ir::Statement::Query(q) => q.with.as_ref(),
        ir::Statement::Insert(i) => i.with.as_ref(),
        ir::Statement::Update(u) => u.with.as_ref(),
        ir::Statement::Delete(d) => d.with.as_ref(),
        ir::Statement::Merge(m) => m.with.as_ref(),
        _ => None,
    };
    with.into_iter().flat_map(|w| &w.ctes).filter_map(|c| match &c.query.body {
        ir::SetExpr::Dml(s) => Some(&**s),
        _ => None,
    })
}

fn writes_renamed(stmt: &ir::Statement, catalog: &Catalog) -> bool {
    let target = match stmt {
        ir::Statement::Insert(i) => Some(&i.table),
        ir::Statement::Update(u) => Some(&u.table),
        ir::Statement::Delete(d) => Some(&d.table),
        ir::Statement::Merge(m) => Some(&m.table),
        _ => None,
    };
    let renamed = |name: &ObjectName| {
        let now = catalog.pinned_relation(name).map(|r| columns_of(&r));
        name.stored_columns().zip(now).is_some_and(|(stored, now)| stored != now)
    };
    target.is_some_and(renamed) || with_queries(stmt).any(|s| writes_renamed(s, catalog))
}

fn list_current(stmt: &mut ir::Statement, catalog: &Catalog) {
    let with = match stmt {
        ir::Statement::Query(q) => &mut q.with,
        ir::Statement::Insert(i) => &mut i.with,
        ir::Statement::Update(u) => &mut u.with,
        ir::Statement::Delete(d) => &mut d.with,
        ir::Statement::Merge(m) => &mut m.with,
        _ => return,
    };
    for cte in with.iter_mut().flat_map(|w| &mut w.ctes) {
        if let ir::SetExpr::Dml(s) = &mut cte.query.body {
            list_current(s, catalog);
        }
    }
    let (table, mut lists) = match stmt {
        ir::Statement::Insert(i) => {
            let mut lists: Vec<&mut String> = i.columns.iter_mut().collect();
            if let Some(conflict) = &mut i.on_conflict {
                if let ir::ConflictTarget::Columns { columns, .. } = &mut conflict.target {
                    lists.extend(columns);
                }
                if let ir::ConflictAction::Update { assignments, .. } = &mut conflict.action {
                    lists.extend(assigned(assignments));
                }
            }
            (&mut i.table, lists)
        }
        ir::Statement::Update(u) => (&mut u.table, assigned(&mut u.assignments).collect()),
        ir::Statement::Delete(d) => (&mut d.table, Vec::new()),
        ir::Statement::Merge(m) => {
            let mut lists: Vec<&mut String> = Vec::new();
            for clause in &mut m.clauses {
                match &mut clause.action {
                    ir::MergeAction::Update(assignments) => lists.extend(assigned(assignments)),
                    ir::MergeAction::Insert { columns, .. } => lists.extend(columns),
                    ir::MergeAction::Delete | ir::MergeAction::DoNothing => {}
                }
            }
            (&mut m.table, lists)
        }
        _ => return,
    };
    let (Some(stored), Some(rel)) = (table.listed_columns(), catalog.pinned_relation(table)) else { return };
    let now = columns_of(&rel);
    for column in &mut lists {
        if let Some(name) = stored.iter().position(|n| n == *column).and_then(|slot| now.get(slot)) {
            column.clone_from(name);
        }
    }
    *table = std::mem::take(table).with_current_lists();
}

/// The columns that `SET` items name.
fn assigned(assignments: &mut [ir::Assignment]) -> impl Iterator<Item = &mut String> {
    assignments.iter_mut().flat_map(|a| &mut a.columns).filter_map(|path| path.first_mut())
}

/// What a statement or view calls the columns of `base`, which it reaches through a view: `columns` has the column
/// of `base` that each of the view's is, and `called` what the one in that place is called. A column that the view
/// does not show cannot be named; of one that it shows twice, only one name is known.
pub(crate) fn of_base(base: &TableDef, columns: &[(String, Option<String>)], called: impl Fn(usize) -> String) -> Vec<String> {
    let name = |column: &str| {
        let shows = |(_, of): &(String, Option<String>)| of.as_deref() == Some(column);
        let same = columns.iter().position(|c| shows(c) && c.0 == column);
        same.or_else(|| columns.iter().position(shows)).map(&called)
    };
    base.columns.iter().map(|c| if c.dropped { None } else { name(&c.name) }.unwrap_or_default()).collect()
}

/// The target `base` of a statement that names `view`, through which it is written, as `name`. `columns` as in
/// [`of_base`].
pub(crate) fn through_view(name: &ObjectName, view: &ViewDef, columns: &[(String, Option<String>)], base: &TableDef) -> ObjectName {
    let written = name.stored_columns().unwrap_or(&view.columns);
    let names = of_base(base, columns, |i| name_in(written, i));
    ObjectName::stored_relation(base.oid, name.base(), names).with_current_lists()
}
