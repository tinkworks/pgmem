//! INSERT, UPDATE, DELETE and MERGE in SQL-standard function bodies and rules: their analysis, and
//! ruleutils' `get_insert_query_def` and its siblings.

use super::node::{Analyzer, Level, Node, ScopeCol, coerce};
use super::pg::quote_ident;
use super::print::{INDENT_STD, Printer, looks_like_function};
use super::query::{Body, FromItem, OutCol, Query, Target};
use crate::bind::{TargetStep, target_steps};
use pgmem_ir as ir;
use pgmem_types::Type;

/// A data-modifying statement.
#[derive(Clone, Debug)]
pub(super) struct Dml {
    target: TargetTable,
    command: Command,
    returning: Vec<Target>,
    /// The names `RETURNING WITH (OLD AS o, NEW AS n)` gives the old and the new row.
    old_new: (Option<String>, Option<String>),
}

/// The table a statement modifies.
#[derive(Clone, Debug)]
struct TargetTable {
    /// Set when the relation must print qualified.
    schema: Option<String>,
    relname: String,
    refname: String,
    only: bool,
    aliased: bool,
}

#[derive(Clone, Debug)]
enum Command {
    Insert { columns: Vec<String>, overriding: &'static str, source: Source, conflict: Option<Conflict> },
    Update { set: Vec<Set>, from: Vec<FromItem>, selection: Option<Node> },
    Delete { using: Vec<FromItem>, selection: Option<Node> },
    Merge { source: Box<FromItem>, on: Node, whens: Vec<When> },
}

#[derive(Clone, Debug)]
enum Source {
    DefaultValues,
    /// One `VALUES` row.
    Row(Vec<Node>),
    /// Several `VALUES` rows.
    Rows(Vec<Vec<Node>>),
    Query(Box<Query>),
}

#[derive(Clone, Debug)]
struct Conflict {
    target: ConflictTarget,
    /// `DO UPDATE`; `None` is `DO NOTHING`.
    update: Option<(Vec<Set>, Option<Node>)>,
}

#[derive(Clone, Debug)]
enum ConflictTarget {
    None,
    Elements(Vec<Node>, Option<Node>),
    Constraint(String),
}

/// One item of a SET list.
#[derive(Clone, Debug)]
enum Set {
    One {
        column: String,
        path: Vec<Step>,
        value: Node,
    },
    /// `(a, b) = (SELECT ...)`.
    Many {
        columns: Vec<String>,
        value: Node,
    },
}

/// What a SET target names below its column.
#[derive(Clone, Debug)]
enum Step {
    Field(String),
    Index(Node),
    Slice(Option<Node>, Option<Node>),
}

#[derive(Clone, Debug)]
struct When {
    kind: ir::MergeMatch,
    condition: Option<Node>,
    action: Action,
}

#[derive(Clone, Debug)]
enum Action {
    Update(Vec<Set>),
    Delete,
    DoNothing,
    Insert { columns: Vec<String>, overriding: &'static str, values: Option<Vec<Node>> },
}

/// The columns an INSERT without a column list fills with `width` values.
fn insert_columns(named: &[String], cols: &[ScopeCol], width: usize) -> Vec<String> {
    if named.is_empty() { cols.iter().take(width).map(|c| c.name.clone()).collect() } else { named.to_vec() }
}

/// The names that `columns` of the target print with.
fn shown(mut columns: Vec<String>, cols: &[ScopeCol]) -> Vec<String> {
    for name in &mut columns {
        if let Some(c) = cols.iter().find(|c| c.name == *name) {
            name.clone_from(&c.shown);
        }
    }
    columns
}

/// `value` as the value of a column of this type (`transformAssignedExpr`).
pub(super) fn assigned(value: Node, ty: &Type, typmod: i32) -> Node {
    if let (Node::Row(items), Type::Composite(oid)) = (&value, ty) {
        let fields = crate::usertypes::composite_fields(*oid);
        let field = |(i, n): (usize, &Node)| fields.get(i).map_or_else(|| n.clone(), |f| assigned(n.clone(), &f.ty, f.typmod));
        return Node::Row(items.iter().enumerate().map(field).collect());
    }
    if matches!(&value, Node::Raw { .. }) { value } else { coerce(value, ty, typmod, false) }
}

impl Analyzer<'_> {
    /// Analyzes a data-modifying statement: the main one of a function body or that of a CTE.
    pub fn dml(&mut self, stmt: &ir::Statement) -> Query {
        self.levels.push(Level::default());
        let (with, dml) = match stmt {
            ir::Statement::Insert(i) => (i.with.as_ref(), &i.table),
            ir::Statement::Update(u) => (u.with.as_ref(), &u.table),
            ir::Statement::Delete(d) => (d.with.as_ref(), &d.table),
            ir::Statement::Merge(m) => (m.with.as_ref(), &m.table),
            _ => {
                self.levels.pop();
                return self.query(&ir::Query::from_body(ir::SetExpr::Values(Vec::new())), true);
            }
        };
        let (alias, only) = match stmt {
            ir::Statement::Insert(i) => (i.alias.as_ref(), false),
            ir::Statement::Update(u) => (u.alias.as_ref(), u.only),
            ir::Statement::Delete(d) => (d.alias.as_ref(), d.only),
            ir::Statement::Merge(m) => (m.alias.as_ref(), m.only),
            _ => (None, false),
        };
        let relname = self.relation_name(dml);
        let qualifier = alias.map_or_else(|| dml.base().to_owned(), Clone::clone);
        let refname = self.unique_name(alias.unwrap_or(&relname));
        let table = Written { name: dml, cols: self.relation_columns(dml), qualifier, refname: refname.clone() };
        let (command, (returning, old_new), ctes, recursive) = match stmt {
            ir::Statement::Insert(i) => {
                let (ctes, recursive) = self.ctes(with);
                let (command, star) = self.insert(i, &table);
                (command, self.returning(&i.returning, &star, &table), ctes, recursive)
            }
            ir::Statement::Update(u) => {
                let mut names = self.assign_names(&u.from);
                let (ctes, recursive) = self.ctes(with);
                let (from, mut star, _) = self.build_from_items(&u.from, &mut names);
                star.splice(0..0, self.push_target(&table));
                let set = self.set_list(&u.assignments, &table.cols);
                let selection = u.selection.as_ref().map(|w| self.boolean(w));
                (Command::Update { set, from, selection }, self.returning(&u.returning, &star, &table), ctes, recursive)
            }
            ir::Statement::Delete(d) => {
                let mut names = self.assign_names(&d.using);
                let (ctes, recursive) = self.ctes(with);
                let (using, mut star, _) = self.build_from_items(&d.using, &mut names);
                star.splice(0..0, self.push_target(&table));
                let selection = d.selection.as_ref().map(|w| self.boolean(w));
                (Command::Delete { using, selection }, self.returning(&d.returning, &star, &table), ctes, recursive)
            }
            ir::Statement::Merge(m) => {
                let mut names = self.assign_names(std::slice::from_ref(&m.source));
                let (ctes, recursive) = self.ctes(with);
                let (mut source, mut star, _) = self.build_from_items(std::slice::from_ref(&m.source), &mut names);
                star.extend(self.push_target(&table));
                let on = self.boolean(&m.on);
                let whens = m.clauses.iter().map(|c| self.when(c, &table.cols)).collect();
                (
                    Command::Merge { source: Box::new(source.remove(0)), on, whens },
                    self.returning(&m.returning, &star, &table),
                    ctes,
                    recursive,
                )
            }
            _ => unreachable!("matched above"),
        };
        self.levels.pop();
        let columns = returning.iter().map(|t| OutCol { name: t.resname.clone(), ty: t.expr.ty(), typmod: t.expr.typmod() }).collect();
        let target = TargetTable {
            schema: self.relation_schema(dml, false),
            aliased: alias.is_some() || refname != relname,
            relname,
            refname,
            only,
        };
        Query { ctes, recursive, varprefix: true, columns, ..Query::new(Body::Dml(Box::new(Dml { target, command, returning, old_new }))) }
    }

    /// The RETURNING list, and the names it gives the old and the new row, if any.
    #[allow(clippy::type_complexity)]
    fn returning(
        &mut self,
        items: &[ir::SelectItem],
        star: &[(usize, usize)],
        t: &Written,
    ) -> (Vec<Target>, (Option<String>, Option<String>)) {
        let ((old, new), items) = crate::bind::returning_aliases(items);
        for name in [&old, &new] {
            let cols = t.cols.iter().map(|c| ScopeCol { hidden: true, ..c.clone() }).collect();
            let (rte, _) = self.push_rte(name.clone(), name.clone(), cols);
            self.level().rtes[rte].row_type = self.relation_row_type(t.name);
        }
        let targets = self.targets(items, star);
        (targets, (Some(old).filter(|n| n != "old"), Some(new).filter(|n| n != "new")))
    }

    /// Makes the columns of the target table visible.
    fn push_target(&mut self, t: &Written) -> Vec<(usize, usize)> {
        let (rte, star) = self.push_rte(t.qualifier.clone(), t.refname.clone(), t.cols.clone());
        self.level().rtes[rte].row_type = self.relation_row_type(t.name);
        star
    }

    fn insert(&mut self, i: &ir::Insert, t: &Written) -> (Command, Vec<(usize, usize)>) {
        // The values cannot refer to the target.
        let (columns, source) = match &i.source {
            ir::InsertSource::DefaultValues => (Vec::new(), Source::DefaultValues),
            ir::InsertSource::Values(rows) => {
                let columns = insert_columns(&i.columns, &t.cols, rows.first().map_or(0, Vec::len));
                let mut rows: Vec<Vec<Node>> = rows.iter().map(|r| self.values(r, &columns, &t.cols)).collect();
                let source = if rows.len() == 1 { Source::Row(rows.remove(0)) } else { Source::Rows(rows) };
                (columns, source)
            }
            ir::InsertSource::Query(q) => {
                let outer = self.keep_unknown.replace(self.levels.len() + 1);
                let query = self.query(q, true);
                self.keep_unknown = outer;
                (insert_columns(&i.columns, &t.cols, query.columns.len()), Source::Query(Box::new(query)))
            }
        };
        let columns = shown(columns, &t.cols);
        let star = self.push_target(t);
        let conflict = i.on_conflict.as_ref().map(|c| {
            let target = match &c.target {
                ir::ConflictTarget::None => ConflictTarget::None,
                ir::ConflictTarget::Constraint(name) => ConflictTarget::Constraint(name.clone()),
                ir::ConflictTarget::Columns { columns, exprs, selection } => {
                    let mut elements: Vec<Node> = columns.iter().map(|c| self.expr(&ir::Expr::Column(vec![c.clone()]))).collect();
                    elements.extend(exprs.iter().map(|e| self.expr(e)));
                    ConflictTarget::Elements(elements, selection.as_ref().map(|s| self.boolean(s)))
                }
            };
            let update = match &c.action {
                ir::ConflictAction::Nothing => None,
                ir::ConflictAction::Update { assignments, selection } => {
                    let cols = t.cols.iter().map(|c| ScopeCol { hidden: true, ..c.clone() }).collect();
                    self.push_rte("excluded".into(), "excluded".into(), cols);
                    Some((self.set_list(assignments, &t.cols), selection.as_ref().map(|s| self.boolean(s))))
                }
            };
            Conflict { target, update }
        });
        let overriding = match (i.overriding_system_value, i.overriding_user_value) {
            (true, _) => "OVERRIDING SYSTEM VALUE",
            (_, true) => "OVERRIDING USER VALUE",
            _ => "",
        };
        (Command::Insert { columns, overriding, source, conflict }, star)
    }

    /// A row of values for `columns`, converted to their types.
    fn values(&mut self, row: &[ir::Expr], columns: &[String], cols: &[ScopeCol]) -> Vec<Node> {
        let mut out = Vec::with_capacity(row.len());
        for (i, e) in row.iter().enumerate() {
            let value = self.expr(e);
            let col = columns.get(i).and_then(|name| cols.iter().find(|c| c.name == *name));
            out.push(col.map_or_else(|| value.clone(), |c| assigned(value.clone(), &c.ty, c.typmod)));
        }
        out
    }

    fn set_list(&mut self, assignments: &[ir::Assignment], cols: &[ScopeCol]) -> Vec<Set> {
        let mut out = Vec::new();
        for a in assignments {
            match (a.columns.as_slice(), &a.value) {
                (columns @ [_, _, ..], ir::Expr::Row(values)) => {
                    for (target, value) in columns.iter().zip(values) {
                        out.push(self.set(target, value, cols));
                    }
                }
                (columns @ [_, _, ..], value) => {
                    let columns = shown(columns.iter().filter_map(|c| c.first().cloned()).collect(), cols);
                    out.push(Set::Many { columns, value: self.expr(value) });
                }
                ([target], value) => out.push(self.set(target, value, cols)),
                ([], _) => {}
            }
        }
        out
    }

    /// `column = value`, or that of a part of the column (`transformAssignmentIndirection`).
    fn set(&mut self, target: &[String], value: &ir::Expr, cols: &[ScopeCol]) -> Set {
        let column = target.first().cloned().unwrap_or_default();
        let (steps, value) = target_steps(target, value).unwrap_or_else(|_| (Vec::new(), value));
        let (mut ty, mut typmod) = cols.iter().find(|c| c.name == column).map_or((Type::Unknown, -1), |c| (c.ty.clone(), c.typmod));
        let mut path = Vec::new();
        for step in steps {
            match step {
                TargetStep::Field(name) => {
                    let fields = match ty.base() {
                        Type::Composite(oid) => crate::usertypes::composite_fields(oid),
                        _ => Vec::new(),
                    };
                    (ty, typmod) = fields.into_iter().find(|f| f.name == name).map_or((Type::Unknown, -1), |f| (f.ty, f.typmod));
                    path.push(Step::Field(name.to_owned()));
                }
                TargetStep::Subscripts(subs) => {
                    let mut bound = |e: Option<&ir::Expr>| e.map(|e| coerce(self.expr(e), &Type::Int4, -1, false));
                    let slice = subs.iter().any(|(_, _, range)| *range);
                    for (lower, upper, range) in subs {
                        path.push(match (bound(lower), range) {
                            (Some(index), false) => Step::Index(index),
                            (lower, _) => Step::Slice(lower, bound(upper)),
                        });
                    }
                    if !slice && let Type::Array(element) = ty.base() {
                        ty = *element;
                    }
                }
            }
        }
        let value = self.expr(value);
        let column = shown(vec![column], cols).remove(0);
        Set::One { column, path, value: assigned(value, &ty, typmod) }
    }

    fn when(&mut self, c: &ir::MergeWhen, cols: &[ScopeCol]) -> When {
        let condition = c.condition.as_ref().map(|e| self.boolean(e));
        let action = match &c.action {
            ir::MergeAction::Update(set) => Action::Update(self.set_list(set, cols)),
            ir::MergeAction::Delete => Action::Delete,
            ir::MergeAction::DoNothing => Action::DoNothing,
            ir::MergeAction::Insert { columns, values, overriding_system_value } => {
                let columns = insert_columns(columns, cols, values.as_ref().map_or(0, Vec::len));
                let values = values.as_ref().map(|v| self.values(v, &columns, cols));
                let overriding = if *overriding_system_value { " OVERRIDING SYSTEM VALUE" } else { "" };
                Action::Insert { columns: if values.is_some() { shown(columns, cols) } else { Vec::new() }, overriding, values }
            }
        };
        When { kind: c.kind, condition, action }
    }
}

/// The target table while its statement is analyzed.
struct Written<'a> {
    name: &'a ir::ObjectName,
    cols: Vec<ScopeCol>,
    qualifier: String,
    refname: String,
}

impl Printer<'_> {
    pub(super) fn dml(&mut self, d: &Dml, colnames_visible: bool) {
        self.start_clause();
        let t = &d.target;
        self.push(match d.command {
            Command::Insert { .. } => "INSERT INTO ",
            Command::Update { .. } => "UPDATE ",
            Command::Delete { .. } => "DELETE FROM ",
            Command::Merge { .. } => "MERGE INTO ",
        });
        if t.only {
            self.push("ONLY ");
        }
        if let Some(s) = &t.schema {
            self.push(&format!("{}.", quote_ident(s)));
        }
        self.push(&quote_ident(&t.relname));
        if t.aliased {
            self.push(&format!(" AS {}", quote_ident(&t.refname)));
        }
        match &d.command {
            Command::Insert { columns, overriding, source, conflict } => {
                self.push(" ");
                if !columns.is_empty() {
                    self.names(columns);
                    self.push(" ");
                }
                if !overriding.is_empty() {
                    self.push(&format!("{overriding} "));
                }
                self.insert_source(source);
                if let Some(c) = conflict {
                    self.conflict(c);
                }
            }
            Command::Update { set, from, selection } => {
                self.push(" SET ");
                self.set_items(set);
                self.print_from_clause(" FROM ", from);
                self.filter(selection.as_ref());
            }
            Command::Delete { using, selection } => {
                self.print_from_clause(" USING ", using);
                self.filter(selection.as_ref());
            }
            Command::Merge { source, on, whens } => {
                self.print_from_clause(" USING ", std::slice::from_ref(source));
                self.keyword(" ON ", -INDENT_STD, INDENT_STD, 2);
                self.expr(on, false);
                self.whens(whens);
            }
        }
        if !d.returning.is_empty() {
            self.keyword(" RETURNING", -INDENT_STD, INDENT_STD, 1);
            let named = |row: &str, name: &Option<String>| name.as_ref().map(|n| format!("{row} AS {}", quote_ident(n)));
            let names: Vec<String> = [named("OLD", &d.old_new.0), named("NEW", &d.old_new.1)].into_iter().flatten().collect();
            if !names.is_empty() {
                self.push(&format!(" WITH ({})", names.join(", ")));
            }
            self.target_list(&d.returning, None, colnames_visible);
        }
    }

    fn names(&mut self, names: &[String]) {
        let names: Vec<String> = names.iter().map(|c| quote_ident(c)).collect();
        self.push(&format!("({})", names.join(", ")));
    }

    fn filter(&mut self, selection: Option<&Node>) {
        if let Some(w) = selection {
            self.keyword(" WHERE ", -INDENT_STD, INDENT_STD, 1);
            self.expr(w, false);
        }
    }

    fn insert_source(&mut self, source: &Source) {
        match source {
            Source::DefaultValues => self.push("DEFAULT VALUES"),
            Source::Row(values) => {
                self.keyword("VALUES (", -INDENT_STD, INDENT_STD, 2);
                self.list_toplevel(values, false);
                self.push(")");
            }
            Source::Rows(rows) => self.values(rows),
            Source::Query(q) => self.nested_query(q),
        }
    }

    fn conflict(&mut self, c: &Conflict) {
        self.push(" ON CONFLICT");
        match &c.target {
            ConflictTarget::None => {}
            ConflictTarget::Constraint(name) => self.push(&format!(" ON CONSTRAINT {}", quote_ident(name))),
            ConflictTarget::Elements(elements, selection) => self.unqualified(|p| {
                p.push("(");
                for (i, e) in elements.iter().enumerate() {
                    if i > 0 {
                        p.push(", ");
                    }
                    let parens = !matches!(e, Node::Var { .. }) && !looks_like_function(e);
                    p.push(if parens { "(" } else { "" });
                    p.expr(e, false);
                    p.push(if parens { ")" } else { "" });
                }
                p.push(")");
                p.filter(selection.as_ref());
            }),
        }
        match &c.update {
            None => self.push(" DO NOTHING"),
            Some((set, selection)) => {
                self.push(" DO UPDATE SET ");
                self.set_items(set);
                self.filter(selection.as_ref());
            }
        }
    }

    /// `get_update_query_targetlist_def`.
    fn set_items(&mut self, set: &[Set]) {
        for (i, s) in set.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            let value = match s {
                Set::Many { columns, value } => {
                    self.names(columns);
                    value
                }
                Set::One { column, path, value } => {
                    self.push(&quote_ident(column));
                    for step in path {
                        self.step(step);
                    }
                    value
                }
            };
            self.push(" = ");
            self.expr(value, false);
        }
    }

    fn step(&mut self, step: &Step) {
        match step {
            Step::Field(name) => self.push(&format!(".{}", quote_ident(name))),
            Step::Index(index) => {
                self.push("[");
                self.expr(index, false);
                self.push("]");
            }
            Step::Slice(lower, upper) => {
                self.push("[");
                if let Some(l) = lower {
                    self.expr(l, false);
                }
                self.push(":");
                if let Some(u) = upper {
                    self.expr(u, false);
                }
                self.push("]");
            }
        }
    }

    fn whens(&mut self, whens: &[When]) {
        // `BY TARGET` is only spelled out next to `BY SOURCE`.
        let by_source = whens.iter().any(|w| w.kind == ir::MergeMatch::NotMatchedBySource);
        for w in whens {
            self.keyword(" WHEN ", -INDENT_STD, INDENT_STD, 2);
            self.push(match w.kind {
                ir::MergeMatch::Matched => "MATCHED",
                ir::MergeMatch::NotMatchedBySource => "NOT MATCHED BY SOURCE",
                ir::MergeMatch::NotMatchedByTarget if by_source => "NOT MATCHED BY TARGET",
                ir::MergeMatch::NotMatchedByTarget => "NOT MATCHED",
            });
            if let Some(c) = &w.condition {
                self.keyword(" AND ", -INDENT_STD, INDENT_STD, 3);
                self.expr(c, false);
            }
            self.keyword(" THEN ", -INDENT_STD, INDENT_STD, 3);
            match &w.action {
                Action::Update(set) => {
                    self.push("UPDATE SET ");
                    self.set_items(set);
                }
                Action::Delete => self.push("DELETE"),
                Action::DoNothing => self.push("DO NOTHING"),
                Action::Insert { columns, overriding, values } => {
                    self.push("INSERT");
                    if !columns.is_empty() {
                        self.push(" ");
                        self.names(columns);
                    }
                    self.push(overriding);
                    match values {
                        Some(values) => {
                            self.keyword(" VALUES (", -INDENT_STD, INDENT_STD, 4);
                            self.list_toplevel(values, false);
                            self.push(")");
                        }
                        None => self.push(" DEFAULT VALUES"),
                    }
                }
            }
        }
    }
}
