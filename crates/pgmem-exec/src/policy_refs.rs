//! Names in stored policy expressions. Postgres stores a policy as an analyzed tree of OIDs and
//! column numbers; pgmem stores the expression as written, so its names are made unambiguous
//! when the policy is created ([`resolve`]: columns get their table, relations their schema,
//! `*` its columns) and follow the objects they name when those are renamed
//! ([`rename_column`], [`rename_relation`]).

use crate::bind::output_name;
use pgmem_catalog::{ArgMode, Catalog, FuncReturn, FunctionDef, Oid, Relation, TableDef};
use pgmem_ir as ir;
use pgmem_types::Type;
use pgmem_types::context::Pins;

/// What the walk changes.
enum Change<'a> {
    Resolve,
    Column { rel: Oid, old: &'a str, new: &'a str },
    Relation { rel: Oid, new: &'a str },
}

/// A range-table entry: what qualifies its columns, and their names.
#[derive(Clone)]
struct Item {
    name: String,
    aliased: bool,
    rel: Option<Oid>,
    /// (name, whether it is the relation's own name for the column, not an alias).
    cols: Vec<(String, bool)>,
    /// It may have columns that are not listed.
    open: bool,
}

/// The columns of a query or function.
#[derive(Clone, Default)]
struct Columns {
    names: Vec<String>,
    /// It may have others.
    open: bool,
}

impl Columns {
    fn known(names: Vec<String>) -> Columns {
        Columns { names, open: false }
    }

    fn unknown() -> Columns {
        Columns { names: Vec::new(), open: true }
    }

    /// Adds the columns of `items`.
    fn extend<'i>(&mut self, items: impl IntoIterator<Item = &'i Item>) {
        for i in items {
            self.names.extend(i.cols.iter().map(|(n, _)| n.clone()));
            self.open |= i.open;
        }
    }
}

struct Walk<'a> {
    catalog: &'a Catalog,
    change: Change<'a>,
    /// CTEs in scope with their columns, innermost last.
    ctes: Vec<(String, Columns)>,
    /// The relations read (`Change::Resolve`).
    relations: Vec<(Vec<String>, Oid)>,
}

fn table_item(table: &TableDef) -> Item {
    Item {
        name: table.name.clone(),
        aliased: false,
        rel: Some(table.oid),
        cols: table.live_columns().map(|(_, c)| (c.name.clone(), true)).collect(),
        open: false,
    }
}

/// Rewrites `e`, an expression over `table`'s columns, so that what its names mean no longer
/// depends on the search path or on columns added later; returns the relations it reads.
pub(crate) fn resolve(catalog: &Catalog, table: &TableDef, e: &mut ir::Expr) -> Vec<(Vec<String>, Oid)> {
    let mut w = Walk { catalog, change: Change::Resolve, ctes: Vec::new(), relations: Vec::new() };
    w.expr(e, &[vec![table_item(table)]]);
    w.relations
}

/// Column `old` of `rel` becomes `new`. `catalog` is the one before the change, and the names
/// of `e` resolve in the current context (the policy's).
pub(crate) fn rename_column(catalog: &Catalog, table: &TableDef, e: &mut ir::Expr, (rel, old, new): (Oid, &str, &str)) {
    let change = Change::Column { rel, old, new };
    Walk { catalog, change, ctes: Vec::new(), relations: Vec::new() }.expr(e, &[vec![table_item(table)]]);
}

/// Relation `rel` becomes `new`, in `e` and in the relations pinned for it.
pub(crate) fn rename_relation(catalog: &Catalog, table: &TableDef, e: &mut ir::Expr, pins: &mut Pins, (rel, new): (Oid, &str)) {
    let change = Change::Relation { rel, new };
    Walk { catalog, change, ctes: Vec::new(), relations: Vec::new() }.expr(e, &[vec![table_item(table)]]);
    for (name, oid) in &mut pins.relations {
        if *oid == rel
            && let Some(base) = name.last_mut()
        {
            new.clone_into(base);
        }
    }
}

/// The entry a (possibly qualified) column belongs to, innermost query first, and whether it
/// is a column of its relation.
fn find<'i>(levels: &'i [Vec<Item>], parts: &[String]) -> Option<(&'i Item, bool)> {
    let (qualifier, column) = match parts {
        [c] => (None, c),
        [.., t, c] => (Some(t), c),
        [] => return None,
    };
    for items in levels.iter().rev() {
        let mut with = items.iter().filter(|i| qualifier.is_none_or(|q| i.name == *q)).filter_map(|i| {
            let own = i.cols.iter().find(|(n, _)| n == column)?.1;
            Some((i, own))
        });
        if let Some(found) = with.next() {
            // Both sides of a USING join have the column: which one it is depends on the join.
            return if with.next().is_none() { Some(found) } else { None };
        }
        if items.iter().any(|i| qualifier.map_or(i.open, |q| i.name == *q)) {
            return None;
        }
    }
    None
}

impl Walk<'_> {
    /// Changes a column reference; true when the column itself was renamed.
    fn column(&self, parts: &mut Vec<String>, levels: &[Vec<Item>]) -> bool {
        let Some((item, own)) = find(levels, parts) else {
            // A whole-row reference by the relation's name.
            if let (Change::Relation { rel, new }, [name]) = (&self.change, parts.as_mut_slice())
                && levels.iter().rev().flatten().find(|i| i.name == *name).is_some_and(|i| i.rel == Some(*rel) && !i.aliased)
            {
                (*new).clone_into(name);
            }
            return false;
        };
        let n = parts.len();
        match &self.change {
            Change::Resolve => {
                let qualified = vec![item.name.clone(), parts[n - 1].clone()];
                if !item.name.is_empty() && find(levels, &qualified).is_some_and(|(i, _)| std::ptr::eq(i, item)) {
                    *parts = qualified;
                }
                false
            }
            Change::Column { rel, old, new } => {
                let renamed = own && item.rel == Some(*rel) && parts[n - 1] == *old;
                if renamed {
                    (*new).clone_into(&mut parts[n - 1]);
                }
                renamed
            }
            Change::Relation { rel, new } => {
                if n > 1 && !item.aliased && item.rel == Some(*rel) {
                    (*new).clone_into(&mut parts[n - 2]);
                }
                false
            }
        }
    }

    fn expr(&mut self, e: &mut ir::Expr, levels: &[Vec<Item>]) {
        e.walk_mut(&mut |x| match x {
            ir::Expr::Column(parts) => {
                self.column(parts, levels);
            }
            ir::Expr::Subquery(q) | ir::Expr::ArraySubquery(q) => {
                self.query(q, levels);
            }
            ir::Expr::Exists { query, .. } | ir::Expr::InSubquery { query, .. } => {
                self.query(query, levels);
            }
            ir::Expr::AnyAll { right: ir::AnyAllRight::Subquery(q), .. } => {
                self.query(q, levels);
            }
            ir::Expr::Function(call) => self.call_clauses(call, levels),
            _ => {}
        });
    }

    /// The ordering and window clauses of a call (`Expr::walk_mut` visits its arguments).
    fn call_clauses(&mut self, call: &mut ir::FunctionCall, levels: &[Vec<Item>]) {
        call.order_by.iter_mut().chain(&mut call.within_group).for_each(|o| self.expr(&mut o.expr, levels));
        if let Some(over) = &mut call.over {
            self.window(over, levels);
        }
    }

    fn window(&mut self, w: &mut ir::WindowSpec, levels: &[Vec<Item>]) {
        w.partition_by.iter_mut().for_each(|e| self.expr(e, levels));
        w.order_by.iter_mut().for_each(|o| self.expr(&mut o.expr, levels));
    }

    /// The columns of a recursive CTE without a column list, as its own body sees them: those of
    /// its non-recursive term.
    fn recursive_columns(&mut self, q: &ir::Query, outer: &[Vec<Item>]) -> Columns {
        match &q.body {
            ir::SetExpr::SetOp { left, .. } if q.with.is_none() => self.set(&mut left.clone(), outer, &mut []),
            _ => Columns::unknown(),
        }
    }

    /// Rewrites a query; returns its columns.
    fn query(&mut self, q: &mut ir::Query, outer: &[Vec<Item>]) -> Columns {
        let depth = self.ctes.len();
        if let Some(with) = &mut q.with {
            for c in &mut with.ctes {
                // A column list may be shorter than the columns.
                let listed = |mut columns: Columns| {
                    columns.names.iter_mut().zip(&c.columns).for_each(|(n, a)| n.clone_from(a));
                    let more = c.columns.iter().skip(columns.names.len()).cloned();
                    columns.names.extend(more.collect::<Vec<_>>());
                    columns
                };
                if with.recursive {
                    let columns = listed(self.recursive_columns(&c.query, outer));
                    self.ctes.push((c.name.clone(), columns));
                }
                let columns = listed(self.query(&mut c.query, outer));
                if with.recursive {
                    self.ctes.pop();
                }
                self.ctes.push((c.name.clone(), columns));
            }
        }
        let columns = self.set(&mut q.body, outer, &mut q.order_by);
        q.limit.iter_mut().chain(&mut q.offset).for_each(|e| self.expr(e, outer));
        self.ctes.truncate(depth);
        columns
    }

    fn set(&mut self, s: &mut ir::SetExpr, outer: &[Vec<Item>], order_by: &mut [ir::OrderByExpr]) -> Columns {
        match s {
            ir::SetExpr::Select(sel) => self.select(sel, outer, order_by),
            ir::SetExpr::Values(rows) => {
                rows.iter_mut().flatten().for_each(|e| self.expr(e, outer));
                Columns::known((1..=rows.first().map_or(0, Vec::len)).map(|i| format!("column{i}")).collect())
            }
            ir::SetExpr::SetOp { left, right, .. } => {
                let columns = self.set(left, outer, &mut []);
                self.set(right, outer, &mut []);
                columns
            }
            ir::SetExpr::Query(q) => self.query(q, outer),
            ir::SetExpr::Dml(_) => Columns::unknown(),
        }
    }

    fn select(&mut self, sel: &mut ir::Select, outer: &[Vec<Item>], order_by: &mut [ir::OrderByExpr]) -> Columns {
        let mut items = Vec::new();
        for t in &mut sel.from {
            self.table_ref(t, outer, &mut items);
        }
        if matches!(self.change, Change::Resolve) {
            let merged = sel.from.iter().any(merges_columns);
            sel.projection = std::mem::take(&mut sel.projection).into_iter().flat_map(|p| expand_star(p, &items, merged)).collect();
        }
        let mut levels = outer.to_vec();
        levels.push(items);
        let mut out = Columns::default();
        for p in &mut sel.projection {
            match p {
                ir::SelectItem::Expr { expr, alias } => {
                    let name = alias.clone().unwrap_or_else(|| output_name(expr));
                    self.expr(expr, &levels);
                    // The output column keeps its name.
                    if alias.is_none() && output_name(expr) != name && matches!(self.change, Change::Column { .. }) {
                        *alias = Some(name.clone());
                    }
                    out.names.push(name);
                }
                ir::SelectItem::FieldStar(e) => {
                    self.expr(e, &levels);
                    out.open = true;
                }
                ir::SelectItem::Wildcard => out.extend(&levels[levels.len() - 1]),
                ir::SelectItem::QualifiedWildcard(n) => {
                    let item = levels[levels.len() - 1].iter().find(|i| i.name == n.base());
                    out.open |= item.is_none();
                    out.extend(item);
                }
            }
        }
        if let ir::Distinct::On(on) = &mut sel.distinct {
            on.iter_mut().for_each(|e| self.expr(e, &levels));
        }
        sel.selection.iter_mut().chain(&mut sel.having).for_each(|e| self.expr(e, &levels));
        for e in &mut sel.group_by {
            // A bare output name comes before a column of an outer query, not before one of FROM.
            let own = |c: &String| levels.last().is_some_and(|items| items.iter().any(|i| i.cols.iter().any(|(n, _)| n == c)));
            if !matches!(e, ir::Expr::Column(parts) if matches!(parts.as_slice(), [c] if out.names.contains(c) && !own(c))) {
                self.expr(e, &levels);
            }
        }
        sel.windows.iter_mut().for_each(|w| self.window(&mut w.spec, &levels));
        for o in order_by {
            // A bare output name comes before an input column.
            if !matches!(&o.expr, ir::Expr::Column(parts) if parts.len() == 1 && (out.open || out.names.contains(&parts[0]))) {
                self.expr(&mut o.expr, &levels);
            }
        }
        out
    }

    /// The columns the binder gives a function in FROM, when it is certain which they are. A
    /// name taken for an outer column although the function has it would change what the
    /// policy means.
    fn function_columns(&self, call: &ir::FunctionCall, alias: Option<&ir::TableAlias>, ordinality: bool, levels: &[Vec<Item>]) -> Columns {
        let base = call.name.base();
        let scalar = || Some(vec![base.to_owned()]);
        // The columns, and whether an alias names a single one: not when an OUT parameter does.
        let of_user = |def: &FunctionDef| match &def.ret {
            FuncReturn::Table(cols) => Some((cols.iter().map(|(n, _)| n.clone()).collect(), true)),
            FuncReturn::Scalar(t) if !is_row(t) => {
                let out = def.args.iter().find(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut)).and_then(|a| a.name.clone());
                let renamed = out.is_none();
                Some((vec![out.unwrap_or_else(|| base.to_owned())], renamed))
            }
            FuncReturn::SetOf(t) if !is_row(t) => Some((vec![base.to_owned()], true)),
            _ => None,
        };
        let of_builtin = || match base {
            "unnest" if !matches!(call.args.as_slice(), [a] if self.has_scalar_elements(a, levels)) => None,
            "unnest" | "generate_series" | "generate_subscripts" | "regexp_split_to_table" | "string_to_table" => scalar(),
            _ => crate::funcs::json::resolve_srf(base, &[Type::Unknown])
                .map(|(cols, _)| cols.into_iter().map(|(n, _)| n.to_owned()).collect()),
        };
        let overloads = self.catalog.find_functions(&call.name);
        let names: Option<(Vec<String>, bool)> = match alias {
            // A column definition list names them all.
            Some(a) if !a.column_types.is_empty() => Some((a.columns.clone(), false)),
            _ if overloads.is_empty() => of_builtin().map(|names| (names, true)),
            _ => {
                let mut each = overloads.iter().map(|f| of_user(f));
                let first = each.next().flatten();
                if each.all(|o| o == first) { first } else { None }
            }
        };
        let renamed = names.as_ref().is_some_and(|(_, renamed)| *renamed);
        let mut columns = names.map_or_else(Columns::unknown, |(names, _)| Columns::known(names));
        // A single column is named after the alias.
        if let (Some(a), [name]) = (alias, columns.names.as_mut_slice())
            && renamed
        {
            name.clone_from(&a.name);
        }
        if ordinality && !columns.open {
            columns.names.push("ordinality".to_owned());
        }
        // Column aliases beyond the columns known here still name columns.
        let listed = alias.map_or(0, |a| a.columns.len());
        columns.names.resize(columns.names.len().max(listed), String::new());
        columns
    }

    /// Whether `e` is certainly an array whose elements are not rows (`unnest` makes a column
    /// of each field of a row).
    fn has_scalar_elements(&self, e: &ir::Expr, levels: &[Vec<Item>]) -> bool {
        let builtin = |t: &ir::TypeName| t.schema.is_none() && Type::from_sql_name(&t.name).is_some_and(|t| !is_row(&t));
        match e {
            ir::Expr::Array(items) => items.iter().all(|i| match i {
                ir::Expr::Literal(_) => true,
                ir::Expr::Cast { ty, .. } => builtin(ty),
                _ => self.has_scalar_elements(i, levels),
            }),
            ir::Expr::Cast { ty, .. } => ty.array_dims > 0 && builtin(ty),
            ir::Expr::Function(f) => f.name.base() == "string_to_array" && self.catalog.find_functions(&f.name).is_empty(),
            ir::Expr::Column(parts) => {
                let table = find(levels, parts).filter(|(_, own)| *own).and_then(|(i, _)| self.catalog.table_by_oid(i.rel?));
                let column = table.and_then(|t| t.live_columns().map(|(_, c)| c).find(|c| Some(&c.name) == parts.last()));
                column.is_some_and(|c| matches!(&c.ty, Type::Array(t) if !is_row(t)))
            }
            _ => false,
        }
    }

    fn table_ref(&mut self, t: &mut ir::TableRef, outer: &[Vec<Item>], items: &mut Vec<Item>) {
        let item = |name: String, rel: Option<Oid>, columns: Columns, alias: Option<&ir::TableAlias>| {
            let open = columns.open;
            let mut cols: Vec<(String, bool)> = columns.names.into_iter().map(|c| (c, true)).collect();
            for (c, a) in cols.iter_mut().zip(alias.iter().flat_map(|a| &a.columns)) {
                *c = (a.clone(), false);
            }
            Item { name: alias.map_or(name, |a| a.name.clone()), aliased: alias.is_some(), rel, cols, open }
        };
        match t {
            ir::TableRef::Table { name, alias, .. } => {
                let base = name.base().to_owned();
                if name.0.len() == 1
                    && let Some((_, cols)) = self.ctes.iter().rev().find(|(n, _)| *n == base)
                {
                    items.push(item(base, None, cols.clone(), alias.as_ref()));
                    return;
                }
                let rel = self.catalog.find_relation(name).ok().flatten();
                let cols: Vec<String> = match &rel {
                    Some(Relation::Table(t)) => t.live_columns().map(|(_, c)| c.name.clone()).collect(),
                    Some(Relation::View(v)) => v.columns.clone(),
                    Some(_) => Vec::new(),
                    None => {
                        let system = crate::catalog_views::lookup(name.schema().unwrap_or(pgmem_catalog::PG_CATALOG), &base);
                        system.map(|v| v.columns.into_iter().map(|(n, _)| n).collect()).unwrap_or_default()
                    }
                };
                let open = cols.is_empty();
                let oid = rel.as_ref().map(Relation::oid);
                items.push(item(base, oid, Columns { names: cols, open }, alias.as_ref()));
                let Some(rel) = rel else { return };
                match &self.change {
                    Change::Resolve => {
                        *name = ir::ObjectName(vec![rel.schema().to_owned(), rel.name().to_owned()]);
                        let pin = (name.0.clone(), rel.oid());
                        if !self.relations.contains(&pin) {
                            self.relations.push(pin);
                        }
                    }
                    Change::Relation { rel: renamed, new } if *renamed == rel.oid() => {
                        if let Some(base) = name.0.last_mut() {
                            (*new).clone_into(base);
                        }
                    }
                    _ => {}
                }
            }
            ir::TableRef::Subquery { query, alias, lateral } => {
                let mut levels = outer.to_vec();
                if *lateral {
                    levels.push(items.clone());
                }
                let columns = self.query(query, &levels);
                items.push(item(String::new(), None, columns, alias.as_ref()));
            }
            ir::TableRef::Function { call, alias, with_ordinality, .. } => {
                let mut levels = outer.to_vec();
                levels.push(items.clone());
                call.args.iter_mut().for_each(|a| self.expr(a, &levels));
                let columns = self.function_columns(call, alias.as_ref(), *with_ordinality, &levels);
                items.push(item(call.name.base().to_owned(), None, columns, alias.as_ref()));
            }
            ir::TableRef::Join { left, right, constraint, alias, .. } => {
                let start = items.len();
                self.table_ref(left, outer, items);
                self.table_ref(right, outer, items);
                if let ir::JoinConstraint::On(e) = constraint {
                    let mut levels = outer.to_vec();
                    levels.push(items.clone());
                    self.expr(e, &levels);
                }
                if let Some(a) = alias {
                    // `(a JOIN b) AS j`: the inputs are hidden behind the alias.
                    let mut columns = Columns::default();
                    columns.extend(&items[start..]);
                    items.truncate(start);
                    items.push(item(String::new(), None, columns, Some(a)));
                }
            }
        }
    }
}

/// Whether values of the type may be rows.
fn is_row(t: &Type) -> bool {
    match t {
        Type::Array(t) => is_row(t),
        t => matches!(t, Type::Composite(_) | Type::Record),
    }
}

/// Whether the FROM item has a join that merges columns (`USING`, `NATURAL`).
fn merges_columns(t: &ir::TableRef) -> bool {
    match t {
        ir::TableRef::Join { left, right, constraint, .. } => {
            matches!(constraint, ir::JoinConstraint::Using(_) | ir::JoinConstraint::Natural)
                || merges_columns(left)
                || merges_columns(right)
        }
        _ => false,
    }
}

/// `*` and `t.*` over relations as the columns they stand for now.
fn expand_star(p: ir::SelectItem, items: &[Item], merged: bool) -> Vec<ir::SelectItem> {
    let over: Vec<&Item> = match &p {
        ir::SelectItem::Wildcard if !merged => items.iter().collect(),
        ir::SelectItem::QualifiedWildcard(n) => items.iter().filter(|i| i.name == n.base()).collect(),
        _ => return vec![p],
    };
    if over.is_empty() || over.iter().any(|i| i.rel.is_none() || i.open) {
        return vec![p];
    }
    let column = |i: &Item, c: &String| ir::SelectItem::Expr { expr: ir::Expr::Column(vec![i.name.clone(), c.clone()]), alias: None };
    over.into_iter().flat_map(|i| i.cols.iter().map(|(c, _)| column(i, c))).collect()
}
