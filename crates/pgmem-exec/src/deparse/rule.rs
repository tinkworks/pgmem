//! Rules (`make_ruledef`): their conditions and actions, with the analysis and printing of INSERT,
//! UPDATE, DELETE (`get_insert_query_def` and its siblings), data-modifying WITH queries included, and
//! NOTIFY.

use super::node::{Analyzer, CteScope, Level, Node, Rte, ScopeCol, coerce};
use super::pg::{quote_ident, quote_literal};
use super::print::{INDENT_STD, Printer, expr_text};
use super::query::{Body, FromItem, OutCol, Query, Target, base_refname};
use pgmem_catalog::{Catalog, RuleDef, TableDef};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, Type};
use std::cell::OnceCell;

/// The relation an INSERT, UPDATE or DELETE writes to.
#[derive(Clone, Debug)]
pub(super) struct Written {
    schema: Option<String>,
    relname: String,
    refname: String,
    print_alias: bool,
    only: bool,
}

#[derive(Clone, Debug)]
pub(super) enum Source {
    Default,
    Values(Vec<Vec<Node>>),
    Query(Box<Query>),
}

#[derive(Clone, Debug)]
pub(super) struct Conflict {
    /// `(a, lower(b))`, ` ON CONSTRAINT c` or nothing.
    target: String,
    target_where: Option<String>,
    /// `DO UPDATE SET` and its WHERE; None for `DO NOTHING`.
    update: Option<(Vec<Set>, Option<Node>)>,
}

/// `target = value` of SET.
type Set = (String, Node);

#[derive(Clone, Debug)]
pub(super) enum DmlKind {
    Insert { columns: Vec<String>, overriding: &'static str, source: Source, conflict: Option<Conflict> },
    Update { set: Vec<Set>, from: Vec<FromItem>, selection: Option<Node> },
    Delete { using: Vec<FromItem>, selection: Option<Node> },
}

#[derive(Clone, Debug)]
pub(super) struct Dml {
    target: Written,
    kind: DmlKind,
    returning: Vec<Target>,
}

fn scope_cols(table: &TableDef, hidden: bool) -> Vec<ScopeCol> {
    table.live_columns().map(|(_, c)| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), typmod: c.typmod, hidden }).collect()
}

/// What `steps` of a subscripted SET target (`ir::STORE_FUNCTION`) print as, and the type stored there.
fn store_target(a: &mut Analyzer, steps: &[ir::Expr], mut ty: Type) -> (String, Type) {
    let mut text = String::new();
    let mut steps = steps.iter();
    let bound = |a: &mut Analyzer, e: Option<&ir::Expr>| match e {
        None | Some(ir::Expr::Literal(ir::Literal::Null)) => String::new(),
        Some(e) => expr_text(a.catalog, &a.expr(e)),
    };
    while let Some(ir::Expr::Literal(ir::Literal::String(kind))) = steps.next() {
        match (kind.as_str(), steps.next()) {
            (".", Some(ir::Expr::Literal(ir::Literal::String(field)))) => {
                text.push_str(&format!(".{}", quote_ident(field)));
                ty = field_type(&ty, field);
            }
            ("r", lower) => text.push_str(&format!("[{}:{}]", bound(a, lower), bound(a, steps.next()))),
            (_, index) => {
                text.push_str(&format!("[{}]", bound(a, index)));
                if let Type::Array(element) = ty {
                    ty = *element;
                }
            }
        }
    }
    (text, ty)
}

fn field_type(ty: &Type, field: &str) -> Type {
    let Type::Composite(oid) = ty.base() else { return Type::Unknown };
    crate::usertypes::composite_fields(oid).iter().find(|f| f.name == field).map_or(Type::Unknown, |f| f.ty.clone())
}

impl Analyzer<'_> {
    /// An action that is a query or modifies data.
    pub(super) fn statement(&mut self, s: &ir::Statement) -> Option<Query> {
        let (with, name, alias, only, from) = match s {
            ir::Statement::Query(q) => return Some(self.query(q, true)),
            ir::Statement::Insert(i) => (&i.with, &i.table, &i.alias, false, &[][..]),
            ir::Statement::Update(u) => (&u.with, &u.table, &u.alias, u.only, u.from.as_slice()),
            ir::Statement::Delete(d) => (&d.with, &d.table, &d.alias, d.only, d.using.as_slice()),
            _ => return None,
        };
        self.levels.push(Level::default());
        let target_ref = ir::TableRef::Table {
            name: name.clone(),
            alias: alias.as_ref().map(|a| ir::TableAlias { name: a.clone(), columns: Vec::new(), column_types: Vec::new() }),
            only,
        };
        let refs: Vec<ir::TableRef> = std::iter::once(target_ref).chain(from.iter().cloned()).collect();
        let mut names = self.assign_names(&refs);
        let (ctes, recursive) = self.ctes(with.as_ref());
        let mut items = Vec::new();
        let mut star = Vec::new();
        for r in &refs {
            let (item, columns) = self.analyze_from_item(r, &mut names);
            items.push(item);
            star.extend(columns);
        }
        let FromItem::Rel { schema, relname, refname, print_alias, .. } = items.remove(0) else {
            self.levels.pop();
            return None;
        };
        let columns = self.levels.last().and_then(|l| l.rtes.first()).map(|r| r.cols.clone()).unwrap_or_default();
        let (kind, returning) = match s {
            ir::Statement::Insert(i) => (self.insert(i, &columns), &i.returning),
            ir::Statement::Update(u) => {
                let set = self.set_list(&u.assignments, &columns);
                (DmlKind::Update { set, from: items, selection: u.selection.as_ref().map(|e| self.boolean(e)) }, &u.returning)
            }
            ir::Statement::Delete(d) => {
                (DmlKind::Delete { using: items, selection: d.selection.as_ref().map(|e| self.boolean(e)) }, &d.returning)
            }
            _ => return None,
        };
        let returning = self.targets(returning, &star);
        self.levels.pop();
        let out = |t: &Target| OutCol { name: t.resname.clone(), ty: t.expr.ty(), typmod: t.expr.typmod() };
        let columns = returning.iter().map(out).collect();
        let dml = Dml { target: Written { schema, relname, refname, print_alias, only }, kind, returning };
        Some(Query {
            ctes,
            recursive,
            body: Body::Dml(Box::new(dml)),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            varprefix: true,
            columns,
        })
    }

    fn insert(&mut self, i: &ir::Insert, columns: &[ScopeCol]) -> DmlKind {
        let written: Vec<Option<&ScopeCol>> = i.columns.iter().map(|n| columns.iter().find(|c| c.name == *n)).collect();
        let source = match &i.source {
            ir::InsertSource::DefaultValues => Source::Default,
            ir::InsertSource::Values(rows) => {
                let row = |a: &mut Self, r: &Vec<ir::Expr>| {
                    r.iter().enumerate().map(|(n, e)| a.stored(e, written.get(n).copied().flatten())).collect::<Vec<_>>()
                };
                Source::Values(rows.iter().map(|r| row(self, r)).collect())
            }
            ir::InsertSource::Query(q) => {
                // The query is not analyzed inside the INSERT's level: it cannot refer to the target.
                let rtes = self.levels.last_mut().map(|l| std::mem::take(&mut l.rtes)).unwrap_or_default();
                self.keep_unknown = Some(self.levels.len() + 1);
                let query = self.query(q, true);
                self.keep_unknown = None;
                if let Some(level) = self.levels.last_mut() {
                    level.rtes = rtes;
                }
                Source::Query(Box::new(query))
            }
        };
        let overriding = match (i.overriding_system_value, i.overriding_user_value) {
            (true, _) => "OVERRIDING SYSTEM VALUE ",
            (_, true) => "OVERRIDING USER VALUE ",
            _ => "",
        };
        let conflict = i.on_conflict.as_ref().map(|c| self.conflict(c, columns));
        DmlKind::Insert { columns: i.columns.clone(), overriding, source, conflict }
    }

    fn conflict(&mut self, c: &ir::OnConflict, columns: &[ScopeCol]) -> Conflict {
        let (target, target_where) = match &c.target {
            ir::ConflictTarget::None => (String::new(), None),
            ir::ConflictTarget::Constraint(name) => (format!(" ON CONSTRAINT {}", quote_ident(name)), None),
            ir::ConflictTarget::Columns { columns, exprs, selection } => {
                let mut elements: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                for e in exprs {
                    let node = self.expr(e);
                    let text = expr_text(self.catalog, &node);
                    elements.push(if super::looks_like_function(&node) { text } else { format!("({text})") });
                }
                let selection = selection.as_ref().map(|e| {
                    let node = self.boolean(e);
                    expr_text(self.catalog, &node)
                });
                (format!("({})", elements.join(", ")), selection)
            }
        };
        let update = match &c.action {
            ir::ConflictAction::Nothing => None,
            ir::ConflictAction::Update { assignments, selection } => {
                let excluded = Rte {
                    qualifier: "excluded".to_owned(),
                    refname: "excluded".to_owned(),
                    cols: columns.iter().map(|c| ScopeCol { hidden: true, ..c.clone() }).collect(),
                    row_type: Type::Record,
                    is_value: false,
                };
                if let Some(level) = self.levels.last_mut() {
                    level.rtes.push(excluded);
                }
                let set = self.set_list(assignments, columns);
                let selection = selection.as_ref().map(|e| self.boolean(e));
                if let Some(level) = self.levels.last_mut() {
                    level.rtes.pop();
                }
                Some((set, selection))
            }
        };
        Conflict { target, target_where, update }
    }

    /// A value stored in `column`, converted as an assignment does.
    fn stored(&mut self, e: &ir::Expr, column: Option<&ScopeCol>) -> Node {
        let node = self.expr(e);
        match column {
            Some(c) if !matches!(e, ir::Expr::Default) => coerce(node, &c.ty, c.typmod, false),
            _ => node,
        }
    }

    /// `get_update_query_targetlist_def`.
    fn set_list(&mut self, list: &[ir::Assignment], columns: &[ScopeCol]) -> Vec<Set> {
        let mut out = Vec::new();
        for a in list {
            let column = |path: &[String]| columns.iter().find(|c| Some(&c.name) == path.first());
            let path_text = |path: &[String]| path.iter().map(|p| quote_ident(p)).collect::<Vec<_>>().join(".");
            match (a.columns.as_slice(), &a.value) {
                ([path], ir::Expr::Function(f)) if f.name.base() == ir::STORE_FUNCTION => {
                    let ty = path.iter().skip(1).fold(column(path).map_or(Type::Unknown, |c| c.ty.clone()), |t, f| field_type(&t, f));
                    let Some((value, steps)) = f.args.split_last() else { continue };
                    let (rest, ty) = store_target(self, steps, ty);
                    let node = self.expr(value);
                    out.push((path_text(path) + &rest, coerce(node, &ty, -1, false)));
                }
                ([path], value) if path.len() > 1 => {
                    let ty = path.iter().skip(1).fold(column(path).map_or(Type::Unknown, |c| c.ty.clone()), |t, f| field_type(&t, f));
                    let node = self.expr(value);
                    out.push((path_text(path), coerce(node, &ty, -1, false)));
                }
                ([path], value) => out.push((path_text(path), self.stored(value, column(path)))),
                (paths, ir::Expr::Row(values)) => {
                    for (path, value) in paths.iter().zip(values) {
                        out.push((path_text(path), self.stored(value, column(path))));
                    }
                }
                (paths, value) => {
                    let targets: Vec<String> = paths.iter().map(|p| path_text(p)).collect();
                    out.push((format!("({})", targets.join(", ")), self.expr(value)));
                }
            }
        }
        out
    }
}

impl Printer<'_> {
    pub(super) fn dml(&mut self, d: &Dml) {
        self.shift(INDENT_STD);
        match &d.kind {
            DmlKind::Insert { columns, overriding, source, conflict } => {
                self.push(" INSERT INTO ");
                self.written(&d.target);
                self.push(" ");
                if !columns.is_empty() {
                    let names: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                    self.push(&format!("({}) ", names.join(", ")));
                }
                self.push(overriding);
                self.source(source);
                if let Some(c) = conflict {
                    self.conflict(c);
                }
            }
            DmlKind::Update { set, from, selection } => {
                self.push(" UPDATE ");
                self.written(&d.target);
                self.push(" SET ");
                self.set_list(set);
                self.print_from(" FROM ", from);
                self.where_clause(selection.as_ref());
            }
            DmlKind::Delete { using, selection } => {
                self.push(" DELETE FROM ");
                self.written(&d.target);
                self.print_from(" USING ", using);
                self.where_clause(selection.as_ref());
            }
        }
        if !d.returning.is_empty() {
            self.keyword(" RETURNING", -INDENT_STD, INDENT_STD, 1);
            self.target_list(&d.returning, None, true);
        }
    }

    fn written(&mut self, t: &Written) {
        if t.only {
            self.push("ONLY ");
        }
        if let Some(s) = &t.schema {
            self.push(&format!("{}.", quote_ident(s)));
        }
        self.push(&quote_ident(&t.relname));
        if t.print_alias {
            self.push(&format!(" AS {}", quote_ident(&t.refname)));
        }
    }

    fn source(&mut self, source: &Source) {
        match source {
            Source::Default => self.push("DEFAULT VALUES"),
            Source::Values(rows) => match rows.as_slice() {
                [row] => {
                    self.keyword("VALUES (", -INDENT_STD, INDENT_STD, 2);
                    self.list_toplevel(row, false);
                    self.push(")");
                }
                rows => self.values(rows),
            },
            Source::Query(q) => self.nested_query(q),
        }
    }

    fn conflict(&mut self, c: &Conflict) {
        self.push(" ON CONFLICT");
        self.push(&c.target);
        if let Some(w) = &c.target_where {
            self.keyword(" WHERE ", -INDENT_STD, INDENT_STD, 1);
            self.push(w);
        }
        match &c.update {
            None => self.push(" DO NOTHING"),
            Some((set, selection)) => {
                self.push(" DO UPDATE SET ");
                self.set_list(set);
                self.where_clause(selection.as_ref());
            }
        }
    }

    fn set_list(&mut self, set: &[Set]) {
        for (i, (target, value)) in set.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.push(&format!("{target} = "));
            self.expr(value, false);
        }
    }

    fn where_clause(&mut self, selection: Option<&Node>) {
        if let Some(e) = selection {
            self.keyword(" WHERE ", -INDENT_STD, INDENT_STD, 1);
            self.expr(e, false);
        }
    }
}

/// The FROM names of the query a rule's condition prints with (`getInsertSelectQuery`).
fn action_names(action: Option<&ir::Statement>) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = |refs: &[ir::TableRef]| refs.iter().for_each(|t| base_refname(t, &mut out));
    let mut target = None;
    let mut of_query = |q: &ir::Query| {
        if let ir::SetExpr::Select(s) = &q.body {
            from(&s.from);
        }
    };
    match action {
        Some(ir::Statement::Query(q)) => of_query(q),
        Some(ir::Statement::Insert(i)) => match &i.source {
            ir::InsertSource::Query(q) => of_query(q),
            _ => target = Some((&i.table, &i.alias)),
        },
        Some(ir::Statement::Update(u)) => {
            from(&u.from);
            target = Some((&u.table, &u.alias));
        }
        Some(ir::Statement::Delete(d)) => {
            from(&d.using);
            target = Some((&d.table, &d.alias));
        }
        _ => {}
    }
    out.extend(target.map(|(name, alias)| alias.clone().unwrap_or_else(|| name.base().to_owned())));
    out
}

/// An analyzer whose outermost level is the rows of a rule on `table`.
fn rule_analyzer<'a>(catalog: &'a Catalog, table: &TableDef, more: Vec<String>, display_path: Vec<String>) -> Analyzer<'a> {
    let row = |name: &str| Rte {
        qualifier: name.to_owned(),
        refname: name.to_owned(),
        cols: scope_cols(table, true),
        row_type: Type::Composite(crate::catalog_views::rowtype_oid_of(table.oid)),
        is_value: false,
    };
    let names = ["new".to_owned(), "old".to_owned()].into_iter().chain(more).collect();
    Analyzer {
        catalog,
        levels: vec![Level { rtes: vec![row("new"), row("old")], names, ctes: Vec::<CteScope>::new(), ..Level::default() }],
        display_path: Some(display_path),
        function_path: None,
        root: None,
        function_items: OnceCell::new(),
        param_types: Vec::new(),
        keep_unknown: None,
    }
}

/// The condition of a rule and its actions, as `pg_get_ruledef` prints them after `WHERE` and
/// `DO [INSTEAD]`.
pub fn deparse_rule_parts(catalog: &Catalog, rule: &RuleDef) -> SqlResult<(Option<String>, String)> {
    let Some(table) = crate::rules::event_table(catalog, rule.table) else { return Ok((None, String::new())) };
    super::guarded(|| {
        let path = pgmem_types::context::search_path().entries;
        let printer = || Printer::new(true, catalog, Some(&rule.search_path));
        let condition = rule.condition.as_ref().map(|e| {
            let mut a = rule_analyzer(catalog, &table, action_names(rule.actions.first()), path.clone());
            let node = rule.in_context(|| a.boolean(e));
            let mut p = printer();
            p.shift(INDENT_STD);
            p.expr(&node, false);
            p.buf
        });
        let mut actions = Vec::new();
        for action in &rule.actions {
            if let ir::Statement::Notify { channel, payload } = action {
                let payload = payload.as_ref().map(|p| format!(", {}", quote_literal(p))).unwrap_or_default();
                actions.push(format!("\n NOTIFY {}{payload}", quote_ident(channel)));
                continue;
            }
            let mut a = rule_analyzer(catalog, &table, Vec::new(), path.clone());
            if let Some(q) = rule.in_context(|| a.statement(action)) {
                let mut p = printer();
                p.query_def(&q, None, true, 0);
                actions.push(p.buf);
            }
        }
        let actions = match actions.as_slice() {
            [] => "NOTHING".to_owned(),
            [one] => one.clone(),
            several => format!("({}\n)", several.join(";\n") + ";"),
        };
        Ok((condition, actions))
    })
}

/// A rule as `pg_get_ruledef(oid, pretty)` prints it.
pub fn deparse_rule(catalog: &Catalog, rule: &RuleDef, pretty: bool) -> SqlResult<String> {
    let (condition, actions) = super::with_pretty(pretty, || deparse_rule_parts(catalog, rule))?;
    let on = catalog.relation_by_oid(rule.table).map(|r| {
        if pretty {
            super::relation_name(catalog, r.schema(), r.name())
        } else {
            format!("{}.{}", quote_ident(r.schema()), quote_ident(r.name()))
        }
    });
    Ok(format!(
        "CREATE RULE {} AS\n    ON {} TO {}{} DO {}{actions};",
        quote_ident(&rule.name),
        crate::rules::event_name(rule.event),
        on.unwrap_or_default(),
        condition.map(|c| format!("\n   WHERE {c}")).unwrap_or_default(),
        if rule.instead { "INSTEAD " } else { "" },
    )
    // A line break takes the spaces before it.
    .replace(" \n NOTIFY", "\n NOTIFY"))
}
