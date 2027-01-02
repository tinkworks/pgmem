//! Rewrite rules: `CREATE / ALTER / DROP RULE` (`rewriteDefine.c`, `transformRuleStmt`) and
//! `ALTER TABLE ... ENABLE / DISABLE RULE`. pgmem keeps the catalog entry and does not rewrite
//! statements: of the rules a statement would fire it can only apply those that do nothing, and it
//! refuses the statement for any other ([`apply`]).

use crate::bind::dml::physical_scope;
use crate::bind::{self, Binder, Clause, Ctx, Level, Scope};
use crate::eval::StatementState;
use crate::plan::OutCol;
use crate::policy_refs::{self, RuleBody, RuleRow};
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, Oid, Relation, RuleDef, TableDef, ViewDef};
use pgmem_ir as ir;
use pgmem_ir::RuleEvent;
use pgmem_storage::Txn;
use pgmem_types::context::Pins;
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// `ViewSelectRuleName`: the rule that is a view's query.
pub(crate) const RETURN_RULE: &str = "_RETURN";

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_OBJECT_DEFINITION, message)
}

pub(crate) fn event_name(event: RuleEvent) -> &'static str {
    match event {
        RuleEvent::Select => "SELECT",
        RuleEvent::Update => "UPDATE",
        RuleEvent::Insert => "INSERT",
        RuleEvent::Delete => "DELETE",
    }
}

/// `ev_type`: the event's `CmdType`.
pub(crate) fn event_code(event: RuleEvent) -> char {
    match event {
        RuleEvent::Select => '1',
        RuleEvent::Update => '2',
        RuleEvent::Insert => '3',
        RuleEvent::Delete => '4',
    }
}

fn missing(name: &str, relation: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("rule \"{name}\" for relation \"{relation}\" does not exist"))
}

fn taken(name: &str, relation: &str) -> SqlError {
    SqlError::new(code::DUPLICATE_OBJECT, format!("rule \"{name}\" for relation \"{relation}\" already exists"))
}

fn is_matview(rel: &Relation) -> bool {
    matches!(rel, Relation::Table(t) if t.matview.is_some())
}

/// How messages name a table, view or materialized view.
pub(crate) fn describe_relation(cat: &Catalog, rel: &Relation) -> String {
    let kind = if is_matview(rel) { "materialized view" } else { rel.kind_name() };
    format!("{kind} {}", crate::ddl::display_name(cat, &pgmem_catalog::QualName::new(rel.schema(), rel.name())))
}

/// How dependency messages name a rule.
pub(crate) fn describe(cat: &Catalog, r: &RuleDef) -> String {
    let on = cat.relation_by_oid(r.table).map(|rel| describe_relation(cat, &rel)).unwrap_or_default();
    format!("rule {} on {on}", r.name)
}

/// The table or view `oid` as a table definition: the columns of a rule's `old` and `new` rows.
pub(crate) fn event_table(cat: &Catalog, oid: Oid) -> Option<Arc<TableDef>> {
    match cat.relation_by_oid(oid)? {
        Relation::Table(t) => Some(t),
        Relation::View(v) => Some(Arc::new(bind::merge_view::view_table(&v))),
        _ => None,
    }
}

/// The relation a rule statement names.
fn relation(cat: &Catalog, name: &ir::ObjectName) -> SqlResult<Relation> {
    match crate::catalog_views::from_relation(cat, name)? {
        Some(crate::catalog_views::FromRelation::User(rel)) => Ok(rel),
        Some(crate::catalog_views::FromRelation::System(_)) => {
            Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied: \"{}\" is a system catalog", name.base())))
        }
        None => Err(match cat.find_composite_relation(name)? {
            Some(t) => cannot("open relation", &t.name, "composite types"),
            None => SqlError::undefined_table(&name.to_string()),
        }),
    }
}

fn cannot(what: &str, name: &str, kinds: &str) -> SqlError {
    let message = if what == "open relation" { format!("cannot {what} \"{name}\"") } else { format!("relation \"{name}\" cannot {what}") };
    SqlError::new(code::WRONG_OBJECT_TYPE, message).with_detail(format!("This operation is not supported for {kinds}."))
}

/// Refuses relations that have no rules.
fn check_kind(rel: &Relation) -> SqlResult<()> {
    match rel {
        Relation::Sequence(_) => Err(cannot("have rules", rel.name(), "sequences")),
        Relation::Index { .. } => Err(cannot("open relation", rel.name(), "indexes")),
        Relation::Table(_) | Relation::View(_) => Ok(()),
    }
}

/// The result columns of an action (`old` and `new` already parameters).
fn action_columns(b: &Binder, action: &mut ir::Statement) -> SqlResult<Vec<OutCol>> {
    b.rule_action.set(true);
    let top = Level::new(Scope::default());
    let ctx = Ctx::new(&top);
    if let Some(columns) = crate::statement::describe_in_place(action, b, &ctx)? {
        return Ok(columns);
    }
    Ok(match action {
        ir::Statement::Query(q) => b.bind_query(q, &ctx)?.columns,
        ir::Statement::Insert(i) if i.with.is_none() => bind::bind_insert(b, i, &ctx)?.returning_cols,
        ir::Statement::Update(u) if u.with.is_none() => bind::bind_update(b, u, &ctx)?.returning_cols,
        ir::Statement::Delete(d) if d.with.is_none() => bind::bind_delete(b, d, &ctx)?.returning_cols,
        _ => Vec::new(),
    })
}

/// The rows a rule's condition can name.
fn condition_scope(table: &TableDef, event: RuleEvent) -> Scope {
    let mut cols = Vec::new();
    if matches!(event, RuleEvent::Insert | RuleEvent::Update) {
        cols.extend(physical_scope(table, "new").cols);
    }
    if event != RuleEvent::Insert {
        cols.extend(physical_scope(table, "old").cols);
    }
    Scope::from_cols(cols)
}

fn bind_condition(b: &Binder, table: &TableDef, event: RuleEvent, e: &ir::Expr) -> SqlResult<()> {
    let level = Level::new(condition_scope(table, event));
    b.bind_predicate(e, "WHERE", &Ctx::new(&level).with_clause(Clause::Where)).map(drop)
}

/// Binds the condition and actions of a rule on `table`.
pub(crate) fn bind_body(b: &Binder, table: &TableDef, body: &RuleBody) -> SqlResult<()> {
    bind_body_noting(b, table, body, &[])
}

/// [`bind_body`]; what the binder notes by its address in an action, of which it binds a copy, it
/// notes at the action's own, listed in `keys` ([`action_keys`]).
pub(crate) fn bind_body_noting(b: &Binder, table: &TableDef, body: &RuleBody, keys: &[usize]) -> SqlResult<()> {
    if let Some(e) = &body.condition {
        bind_condition(b, table, body.event, e)?;
    }
    let mut copies: Vec<ir::Statement> = body.actions.iter().map(|a| policy_refs::row_params(b.catalog, table, a).0).collect();
    let bound = copies.iter_mut().try_for_each(|action| {
        *b.params.borrow_mut() = policy_refs::row_param_types(table);
        action_columns(b, action).map(drop)
    });
    for (copy, own) in action_keys(&mut copies).iter().zip(keys) {
        move_note(&b.field_reads, copy, own);
        move_note(&b.function_items, copy, own);
    }
    bound
}

fn move_note<T>(notes: &RefCell<Option<HashMap<usize, T>>>, from: &usize, to: &usize) {
    if let Some(notes) = notes.borrow_mut().as_mut()
        && let Some(note) = notes.remove(from)
    {
        notes.insert(*to, note);
    }
}

/// The keys of the field names, `(expr).*` items, rows compared with subqueries and functions in FROM of a rule's
/// actions, in an order that putting in parameters for the rule's rows ([`policy_refs::row_params`]) keeps.
pub(crate) fn action_keys(actions: &mut [ir::Statement]) -> Vec<usize> {
    let mut keys = Vec::new();
    for action in actions {
        action.walk_leaves_mut(&mut |leaf| match leaf {
            ir::Leaf::Field(name) | ir::Leaf::String(name) => keys.push(bind::name_key(name)),
            ir::Leaf::SetTarget(path) => keys.extend(path.iter().map(|name| bind::name_key(name))),
            ir::Leaf::FromFunction(call, ..) => keys.push(bind::function_item_key(call)),
            ir::Leaf::Compared(row) => {
                keys.push(bind::expr_key(row));
                if let ir::Expr::Row(items) = bind::uncast(row) {
                    keys.extend(items.iter().filter_map(bind::field_star).map(bind::expr_key));
                }
            }
            ir::Leaf::Projection(items) => keys.extend(items.iter().filter_map(|i| match i {
                ir::SelectItem::FieldStar(e) => Some(bind::expr_key(e)),
                _ => None,
            })),
            _ => {}
        });
    }
    keys
}

/// Calls `f` with each value that an INSERT or UPDATE among `actions` assigns to a whole column, and
/// the column's type.
pub(crate) fn assigned_values(cat: &Catalog, actions: &mut [ir::Statement], f: &mut dyn FnMut(&mut ir::Expr, &Type)) {
    for action in actions {
        let with = match action {
            ir::Statement::Query(q) => &mut q.with,
            ir::Statement::Insert(i) => &mut i.with,
            ir::Statement::Update(u) => &mut u.with,
            ir::Statement::Delete(d) => &mut d.with,
            _ => continue,
        };
        for cte in with.iter_mut().flat_map(|w| &mut w.ctes) {
            if let ir::SetExpr::Dml(inner) = &mut cte.query.body {
                assigned_values(cat, std::slice::from_mut(&mut **inner), f);
            }
        }
        let table = match action {
            ir::Statement::Insert(i) => &i.table,
            ir::Statement::Update(u) => &u.table,
            _ => continue,
        };
        let Some(table) = cat.find_relation(table).ok().flatten().and_then(|r| event_table(cat, r.oid())) else { continue };
        match action {
            ir::Statement::Insert(i) => {
                let columns: Vec<&str> = match i.columns.as_slice() {
                    [] => table.live_columns().map(|(_, c)| c.name.as_str()).collect(),
                    listed => listed.iter().map(String::as_str).collect(),
                };
                if let ir::InsertSource::Values(rows) = &mut i.source {
                    for (e, column) in rows.iter_mut().flat_map(|row| row.iter_mut().zip(&columns)) {
                        assigned_value(&table, e, column, f);
                    }
                }
                if let Some(ir::OnConflict { action: ir::ConflictAction::Update { assignments, .. }, .. }) = &mut i.on_conflict {
                    set_values(&table, assignments, f);
                }
            }
            ir::Statement::Update(u) => set_values(&table, &mut u.assignments, f),
            _ => {}
        }
    }
}

fn set_values(table: &TableDef, assignments: &mut [ir::Assignment], f: &mut dyn FnMut(&mut ir::Expr, &Type)) {
    for a in assignments {
        match (a.columns.as_slice(), &mut a.value) {
            ([path], e) => {
                if let [column] = path.as_slice() {
                    assigned_value(table, e, column, f);
                }
            }
            (paths, ir::Expr::Row(values)) => {
                for (path, e) in paths.iter().zip(values) {
                    if let [column] = path.as_slice() {
                        assigned_value(table, e, column, f);
                    }
                }
            }
            _ => {}
        }
    }
}

fn assigned_value(table: &TableDef, e: &mut ir::Expr, column: &str, f: &mut dyn FnMut(&mut ir::Expr, &Type)) {
    if let Some(slot) = table.column_index(column) {
        f(e, &table.columns[slot].ty);
    }
}

/// `transformRuleStmt` on the condition.
fn check_condition(b: &Binder, table: &TableDef, event: RuleEvent, e: &ir::Expr) -> SqlResult<()> {
    let uses = policy_refs::condition_rows(b.catalog, table, None, e);
    let hidden = match event {
        RuleEvent::Insert if uses.old => Some("old"),
        RuleEvent::Delete if uses.new => Some("new"),
        _ => None,
    };
    if let Some(row) = hidden {
        return Err(SqlError::new(code::UNDEFINED_TABLE, format!("invalid reference to FROM-clause entry for table \"{row}\""))
            .with_detail(format!("There is an entry for table \"{row}\", but it cannot be referenced from this part of the query.")));
    }
    bind_condition(b, table, event, e)
}

/// The query whose set operation the rule's rows would have to be joined to.
fn has_set_operation(action: &ir::Statement) -> bool {
    let query = match action {
        ir::Statement::Query(q) => q,
        ir::Statement::Insert(i) => match &i.source {
            ir::InsertSource::Query(q) => q,
            _ => return false,
        },
        _ => return false,
    };
    matches!(query.body, ir::SetExpr::SetOp { .. })
}

/// `transformRuleStmt` on one action; returns its result columns.
fn check_action(b: &Binder, table: &TableDef, cr: &ir::CreateRule, action: &ir::Statement) -> SqlResult<Vec<OutCol>> {
    let (mut bindable, uses) = policy_refs::row_params(b.catalog, table, action);
    if let Some(n) = uses.param {
        return Err(SqlError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${n}")));
    }
    if let Some(column) = &uses.missing {
        return Err(SqlError::undefined_column(column).about(pgmem_types::ErrorRef::Column(column.clone())));
    }
    if has_set_operation(action) && (uses.old || uses.new) {
        return Err(SqlError::new(
            code::INVALID_COLUMN_REFERENCE,
            "UNION/INTERSECT/EXCEPT member statement cannot refer to other relations of same query level",
        ));
    }
    *b.params.borrow_mut() = policy_refs::row_param_types(table);
    let columns = action_columns(b, &mut bindable)?;
    if cr.condition.is_some() {
        if matches!(action, ir::Statement::Notify { .. }) {
            return Err(invalid("rules with WHERE conditions can only have SELECT, INSERT, UPDATE, or DELETE actions"));
        }
        if has_set_operation(action) {
            return Err(SqlError::feature_not_supported("conditional UNION/INTERSECT/EXCEPT statements are not implemented"));
        }
    }
    let event = event_name(cr.event);
    if uses.old && matches!(cr.event, RuleEvent::Select | RuleEvent::Insert) {
        return Err(invalid(format!("ON {event} rule cannot use OLD")));
    }
    if uses.new && matches!(cr.event, RuleEvent::Select | RuleEvent::Delete) {
        return Err(invalid(format!("ON {event} rule cannot use NEW")));
    }
    if let Some(row) = uses.in_with {
        let row = if row == RuleRow::Old { "OLD" } else { "NEW" };
        return Err(SqlError::feature_not_supported(format!("cannot refer to {row} within WITH query")));
    }
    Ok(columns)
}

/// `checkRuleResultList`: whether a RETURNING list, or the query of an ON SELECT rule, has the
/// columns of `table`.
fn check_result_list(columns: &[OutCol], table: &TableDef, select: bool) -> SqlResult<()> {
    let (list, entry, given) = if select {
        ("SELECT rule's target list", "SELECT rule's target entry", "SELECT target entry")
    } else {
        ("RETURNING list", "RETURNING list's entry", "RETURNING list entry")
    };
    if !select && table.columns.iter().any(|c| c.dropped) {
        return Err(SqlError::feature_not_supported("cannot create a RETURNING list for a relation containing dropped columns"));
    }
    let mut attributes = table.live_columns().map(|(_, c)| c);
    for (i, column) in columns.iter().enumerate() {
        let n = i + 1;
        let Some(c) = attributes.next() else { return Err(invalid(format!("{list} has too many entries"))) };
        if select && column.name != c.name {
            return Err(invalid(format!("{entry} {n} has different column name from column \"{}\"", c.name))
                .with_detail(format!("{given} is named \"{}\".", column.name)));
        }
        let ty = if column.ty == Type::Unknown { &Type::Text } else { &column.ty };
        if *ty != c.ty {
            return Err(invalid(format!("{entry} {n} has different type from column \"{}\"", c.name)).with_detail(format!(
                "{given} has type {}, but column has type {}.",
                ty.name(),
                c.ty.name()
            )));
        }
        if c.typmod != -1 && column.typmod != -1 && c.typmod != column.typmod {
            let shown = |typmod| crate::deparse::format_type(&c.ty, typmod);
            return Err(invalid(format!("{entry} {n} has different size from column \"{}\"", c.name)).with_detail(format!(
                "{given} has type {}, but column has type {}.",
                shown(column.typmod),
                shown(c.typmod)
            )));
        }
    }
    if attributes.next().is_some() { Err(invalid(format!("{list} has too few entries"))) } else { Ok(()) }
}

/// `DefineQueryRewrite` for an ON SELECT rule: only a view has one, which `CREATE VIEW` makes.
fn check_select_rule(cr: &ir::CreateRule, rel: &Relation, table: &TableDef, columns: &[Vec<OutCol>]) -> SqlResult<()> {
    let Relation::View(view) = rel else { return Err(cannot("have ON SELECT rules", rel.name(), "tables")) };
    let refused = |message: &str| Err(SqlError::feature_not_supported(message));
    let query = match cr.actions.as_slice() {
        [_, _, ..] => return refused("multiple actions for rules on SELECT are not implemented"),
        [ir::Statement::Query(q)] if cr.instead => q,
        _ => return refused("rules on SELECT must have action INSTEAD SELECT"),
    };
    if query.with.iter().flat_map(|w| &w.ctes).any(|c| matches!(c.query.body, ir::SetExpr::Dml(_))) {
        return refused("rules on SELECT must not contain data-modifying statements in WITH");
    }
    if cr.condition.is_some() {
        return refused("event qualifications are not implemented for rules on SELECT");
    }
    check_result_list(columns.first().map_or(&[], Vec::as_slice), table, true)?;
    if !cr.or_replace {
        return Err(SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("\"{}\" is already a view", view.name)));
    }
    if cr.name != RETURN_RULE {
        return Err(invalid(format!("view rule for \"{}\" must be named \"{RETURN_RULE}\"", view.name)));
    }
    Err(SqlError::feature_not_supported(format!("replacing the ON SELECT rule of view \"{}\" is not supported by pgmem", view.name))
        .with_hint("Use CREATE OR REPLACE VIEW instead."))
}

/// `DefineQueryRewrite` for the other rules: their RETURNING lists and name.
fn check_other_rule(cr: &ir::CreateRule, table: &TableDef, columns: &[Vec<OutCol>]) -> SqlResult<()> {
    let mut have_returning = false;
    for (action, columns) in cr.actions.iter().zip(columns) {
        if columns.is_empty() || matches!(action, ir::Statement::Query(_)) {
            continue;
        }
        if have_returning {
            return Err(SqlError::feature_not_supported("cannot have multiple RETURNING lists in a rule"));
        }
        have_returning = true;
        if cr.condition.is_some() {
            return Err(SqlError::feature_not_supported("RETURNING lists are not supported in conditional rules"));
        }
        if !cr.instead {
            return Err(SqlError::feature_not_supported("RETURNING lists are not supported in non-INSTEAD rules"));
        }
        check_result_list(columns, table, false)?;
    }
    if cr.name == RETURN_RULE {
        return Err(not_for_select(&table.name));
    }
    Ok(())
}

fn not_for_select(relation: &str) -> SqlError {
    invalid(format!("non-view rule for \"{relation}\" must not be named \"{RETURN_RULE}\""))
}

/// CREATE [OR REPLACE] RULE.
pub(crate) fn create_rule(cr: &ir::CreateRule, txn: &mut Txn) -> SqlResult<QueryResult> {
    let cat = txn.catalog().clone();
    let rel = relation(&cat, &cr.table)?;
    if is_matview(&rel) {
        return Err(SqlError::feature_not_supported("rules on materialized views are not supported"));
    }
    check_kind(&rel)?;
    let table = event_table(&cat, rel.oid()).ok_or_else(|| SqlError::undefined_table(&cr.table.to_string()))?;
    let mut b = Binder::new(&cat, &[]);
    b.checks_constants = true;
    if let Some(e) = &cr.condition {
        check_condition(&b, &table, cr.event, e)?;
    }
    let columns = cr.actions.iter().map(|a| check_action(&b, &table, cr, a)).collect::<SqlResult<Vec<_>>>()?;
    if cr.event == RuleEvent::Select {
        let named = cr.condition.as_ref().is_some_and(|e| policy_refs::condition_rows(&cat, &table, Some(cr.event), e).old);
        if named {
            return Err(invalid("ON SELECT rule cannot use OLD"));
        }
        check_select_rule(cr, &rel, &table, &columns)?;
    }
    check_other_rule(cr, &table, &columns)?;
    let existing = cat.table_rules(rel.oid()).into_iter().find(|r| r.name == cr.name);
    if existing.is_some() && !cr.or_replace {
        return Err(taken(&cr.name, rel.name()));
    }
    let mut written = RuleBody { event: cr.event, condition: cr.condition.clone(), actions: cr.actions.clone() };
    crate::fielddeps::expand_rule_stars(&cat, &table, &mut written);
    let constants = crate::enum_labels::store_rule_constants(&cat, &table, &mut written)?;
    let mut body = written.clone();
    let relations = body.resolve(&cat, &table);
    let search_path = cat.resolved_search_path();
    let pins = Arc::new(Pins { relations, functions: b.function_pins(), casts: None });
    let binds = pgmem_types::context::with_pins(&search_path, &pins, || bind_body(&b, &table, &body).is_ok());
    // A form the walk does not follow: the names stay as written.
    let RuleBody { condition, actions, .. } = if binds { body } else { written };
    let oid = existing.as_ref().map_or_else(|| txn.catalog_mut().alloc_oid(), |r| r.oid);
    txn.catalog_mut().put_rule(RuleDef {
        oid,
        name: cr.name.clone(),
        table: rel.oid(),
        event: cr.event,
        instead: cr.instead,
        enabled: existing.map_or('O', |r| r.enabled),
        condition,
        actions,
        search_path,
        pins,
        constants,
    });
    Ok(tag("CREATE RULE"))
}

/// Whether `rel` is a view or materialized view, whose query is the rule `name`.
fn is_return_rule(rel: &Relation, name: &str) -> bool {
    name == RETURN_RULE && (matches!(rel, Relation::View(_)) || is_matview(rel))
}

/// The OID of rule `name` of a table or view (`get_rewrite_oid`).
fn find(cat: &Catalog, rel: &Relation, name: &str) -> SqlResult<Oid> {
    if is_return_rule(rel, name) {
        return Ok(crate::catalog_views::rule_oid(rel.oid()));
    }
    cat.table_rules(rel.oid()).iter().find(|r| r.name == name).map(|r| r.oid).ok_or_else(|| missing(name, rel.name()))
}

/// The rule `COMMENT ON RULE name ON table` is about.
pub(crate) fn lookup(cat: &Catalog, name: &str, table: &ir::ObjectName) -> SqlResult<Oid> {
    find(cat, &relation(cat, table)?, name)
}

/// ALTER RULE ... RENAME TO.
pub(crate) fn rename_rule(name: &str, table: &ir::ObjectName, new: &str, txn: &mut Txn) -> SqlResult<QueryResult> {
    let cat = txn.catalog().clone();
    let rel = relation(&cat, table)?;
    check_kind(&rel)?;
    let oid = find(&cat, &rel, name)?;
    let rules = cat.table_rules(rel.oid());
    if rules.iter().any(|r| r.name == new) || is_return_rule(&rel, new) {
        return Err(taken(new, rel.name()));
    }
    let Some(rule) = cat.rule_by_oid(oid) else { return Err(invalid("renaming an ON SELECT rule is not allowed")) };
    if new == RETURN_RULE {
        return Err(not_for_select(rel.name()));
    }
    txn.catalog_mut().put_rule(RuleDef { name: new.to_owned(), ..(**rule).clone() });
    Ok(tag("ALTER RULE"))
}

/// DROP RULE [IF EXISTS] name ON table. Nothing depends on a rule but a view on its own.
pub(crate) fn drop_rule(name: &str, table: &ir::ObjectName, if_exists: bool, txn: &mut Txn) -> SqlResult<QueryResult> {
    let skip = |message: String| {
        let notices = vec![Notice { severity: "NOTICE", code: "00000", message: format!("{message}, skipping") }];
        Ok(QueryResult { notices, ..tag("DROP RULE") })
    };
    let cat = txn.catalog().clone();
    let rel = match relation(&cat, table) {
        Err(e) if if_exists && matches!(e.code, code::UNDEFINED_TABLE | code::INVALID_SCHEMA_NAME) => {
            return match table.schema().filter(|s| !cat.schema_exists(s)) {
                Some(s) => skip(format!("schema \"{s}\" does not exist")),
                None => skip(format!("relation \"{}\" does not exist", table.base())),
            };
        }
        other => other?,
    };
    let oid = match find(&cat, &rel, name) {
        Err(e) if if_exists => return skip(e.message),
        other => other?,
    };
    if is_return_rule(&rel, name) {
        let on = describe_relation(&cat, &rel);
        return Err(SqlError::new(
            code::DEPENDENT_OBJECTS_STILL_EXIST,
            format!("cannot drop rule {name} on {on} because {on} requires it"),
        )
        .with_hint(format!("You can drop {on} instead.")));
    }
    txn.catalog_mut().drop_rule(oid);
    Ok(tag("DROP RULE"))
}

/// `ALTER TABLE ... {ENABLE [REPLICA | ALWAYS] | DISABLE} RULE name`.
pub(crate) fn set_enabled(table: &TableDef, name: &str, mode: char, txn: &mut Txn) -> SqlResult<()> {
    let rules = txn.catalog().table_rules(table.oid);
    let rule = rules.iter().find(|r| r.name == name).ok_or_else(|| missing(name, &table.name))?;
    txn.catalog_mut().put_rule(RuleDef { enabled: mode, ..(**rule).clone() });
    Ok(())
}

/// The body of a stored rule.
pub(crate) fn body(r: &RuleDef) -> RuleBody {
    RuleBody { event: r.event, condition: r.condition.clone(), actions: r.actions.clone() }
}

/// Applies `change` to the bodies of the rules `users` picks, with their names resolved as when
/// they were stored. `change` gets the catalog as it is now and the relation the rule is on.
pub(crate) fn update(cat: &mut Catalog, users: impl Fn(&RuleDef) -> bool, change: impl Fn(&Catalog, &TableDef, &mut RuleBody, &mut Pins)) {
    let rules: Vec<Arc<RuleDef>> = cat.rules().filter(|r| users(r)).cloned().collect();
    if rules.is_empty() {
        return;
    }
    let before = cat.clone();
    for r in rules {
        let Some(table) = event_table(&before, r.table) else { continue };
        let (mut changed, mut pins) = (body(&r), (*r.pins).clone());
        r.in_context(|| change(&before, &table, &mut changed, &mut pins));
        let def = RuleDef { condition: changed.condition, actions: changed.actions, pins: Arc::new(pins), ..(*r).clone() };
        if def != *r {
            cat.put_rule(def);
        }
    }
}

/// Keeps rules pointing at a renamed column of `table` (`cat` still has the old name).
pub(crate) fn rename_column(cat: &mut Catalog, table: Oid, old: &str, new: &str) {
    let users = |r: &RuleDef| r.table == table || r.reads(table);
    update(cat, users, |before, t, body, _| body.rename_column(before, t, (table, old, new)));
}

/// Keeps rules pointing at a renamed relation (`cat` still has the old name).
pub(crate) fn rename_relation(cat: &mut Catalog, oid: Oid, new: &str) {
    update(cat, |r| r.reads(oid), |before, t, body, pins| body.rename_relation(before, t, pins, (oid, new)));
}

/// The rules that read the column in `slot` of relation `rel`, by OID.
pub(crate) fn column_dependents(cat: &Catalog, rel: Oid, slot: usize) -> Vec<Arc<RuleDef>> {
    let reads = |r: &RuleDef| (r.table == rel || r.reads(rel)) && crate::catalog_views::rule_reads_column(cat, r, rel, slot);
    cat.rules().filter(|r| reads(r)).cloned().collect()
}

/// `view_has_instead_trigger`, which does not ask whether the trigger is enabled.
pub(crate) fn has_instead_trigger(cat: &Catalog, view: Oid, event: RuleEvent) -> bool {
    cat.table_triggers(view).iter().any(|t| {
        t.timing == pgmem_catalog::TriggerTiming::InsteadOf
            && match event {
                RuleEvent::Insert => t.insert,
                RuleEvent::Update => t.update.is_some(),
                _ => t.delete,
            }
    })
}

/// The relation whose rules apply to a statement on `rel`: an updatable view without rules or
/// INSTEAD OF triggers for the command stands for the relation it reads.
fn written_relation(cat: &Catalog, mut rel: Relation, event: RuleEvent) -> Relation {
    while let Relation::View(v) = &rel {
        if has_instead_trigger(cat, v.oid, event) || cat.table_rules(v.oid).iter().any(|r| r.event == event) {
            break;
        }
        if crate::views::not_updatable_reason(v).is_some() {
            break;
        }
        let Some(base) = relation_below(cat, v) else { break };
        rel = base;
    }
    rel
}

/// The relation a view of a single one reads.
pub(crate) fn relation_below(cat: &Catalog, view: &ViewDef) -> Option<Relation> {
    let ir::SetExpr::Select(s) = &view.query.body else { return None };
    let [ir::TableRef::Table { name, .. }] = s.from.as_slice() else { return None };
    view.context.enter(|| cat.find_relation(name)).ok()?
}

/// Whether an unconditional INSTEAD rule of view `oid` replaces a statement of the kind `event` on it.
pub(crate) fn is_replaced(cat: &Catalog, oid: Oid, event: RuleEvent) -> bool {
    cat.table_rules(oid).iter().any(|r| r.event == event && r.instead && r.condition.is_none() && r.enabled != 'D')
}

/// Whether an INSTEAD OF trigger or an unconditional INSTEAD rule takes the `event` on view `rel`, or
/// on a view below that it is automatically updatable onto: then that one need not be updatable.
pub(crate) fn takes_over(cat: &Catalog, mut rel: Relation, event: RuleEvent) -> bool {
    while let Relation::View(v) = &rel {
        if has_instead_trigger(cat, v.oid, event) || is_replaced(cat, v.oid, event) {
            return true;
        }
        if crate::views::not_updatable_reason(v).is_some() {
            return false;
        }
        let Some(base) = relation_below(cat, v) else { return false };
        rel = base;
    }
    false
}

thread_local! {
    /// The next statement fires no rules.
    static IGNORED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f`, which runs a statement that fires no rules itself: the INSERT that stands for
/// COPY FROM. Those its triggers run do, and so do the thread's later ones if `f` panics.
pub(crate) fn ignoring<T>(f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            IGNORED.set(false);
        }
    }
    IGNORED.set(true);
    let _reset = Reset;
    f()
}

/// Binds an INSERT, UPDATE, DELETE or MERGE (without its WITH) that is not run from this: its
/// RETURNING columns, none for another statement. A view that a trigger or rule makes writable need
/// not be updatable on its own: it is analyzed as a table.
pub(crate) fn analyze(stmt: &ir::Statement, b: &Binder, ctx: &Ctx) -> SqlResult<Vec<OutCol>> {
    b.analyzing(|| {
        Ok(match stmt {
            ir::Statement::Insert(i) => bind::bind_insert(b, i, ctx)?.returning_cols,
            ir::Statement::Update(u) => bind::bind_update(b, u, ctx)?.returning_cols,
            ir::Statement::Delete(d) => bind::bind_delete(b, d, ctx)?.returning_cols,
            ir::Statement::Merge(m) => bind::merge::bind_merge(b, m, ctx)?.returning_cols,
            _ => Vec::new(),
        })
    })
}

/// What the rules on the target of an INSERT, UPDATE, DELETE or MERGE do to it (`RewriteQuery`). None
/// when no rule fires, or only ones that add nothing. A statement whose rules replace it by nothing
/// is analyzed, but does not run. Any other rule would have to rewrite the statement: refused.
pub(crate) fn apply(
    stmt: &ir::Statement,
    binder: &Binder,
    ctx: &Ctx,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Option<QueryResult>> {
    let (target, event) = match stmt {
        ir::Statement::Insert(i) => (&i.table, RuleEvent::Insert),
        ir::Statement::Update(u) => (&u.table, RuleEvent::Update),
        ir::Statement::Delete(d) => (&d.table, RuleEvent::Delete),
        ir::Statement::Merge(m) => (&m.table, RuleEvent::Select),
        _ => return Ok(None),
    };
    let cat = binder.catalog;
    if IGNORED.with(std::cell::Cell::take) || cat.rules().next().is_none() {
        return Ok(None);
    }
    let Some(rel) = cat.find_relation(target)? else { return Ok(None) };
    // Its part of a statement on the partitioned table: only the rules of the relation named apply.
    if state.routed_leaf.get() == Some(rel.oid()) {
        return Ok(None);
    }
    let rel = if matches!(stmt, ir::Statement::Merge(_)) { rel } else { written_relation(cat, rel, event) };
    let replica = env.setting("session_replication_role").is_some_and(|r| r.eq_ignore_ascii_case("replica"));
    let mut enabled = cat.table_rules(rel.oid());
    // An ON UPDATE rule, enabled or not, is reason enough to refuse ON CONFLICT (`matchLocks`).
    let updates = enabled.iter().any(|r| r.event == RuleEvent::Update);
    enabled.retain(|r| r.enabled == 'A' || r.enabled == if replica { 'R' } else { 'O' });
    if matches!(stmt, ir::Statement::Merge(_)) && !enabled.is_empty() {
        return Err(SqlError::feature_not_supported(format!("cannot execute MERGE on relation \"{}\"", rel.name()))
            .with_detail("MERGE is not supported for relations with rules."));
    }
    enabled.retain(|r| r.event == event);
    let name = event_name(event);
    let acts = |r: &Arc<RuleDef>| !r.actions.is_empty();
    if matches!(stmt, ir::Statement::Insert(i) if i.on_conflict.is_some()) && (updates || enabled.iter().any(acts)) {
        return Err(SqlError::feature_not_supported(
            "INSERT with ON CONFLICT clause cannot be used with table that has INSERT or UPDATE rules",
        ));
    }
    if let Some(r) = enabled.iter().find(|r| acts(r) || (r.instead && r.condition.is_some())) {
        return Err(SqlError::feature_not_supported(format!(
            "{name} on \"{}\" fires rule \"{}\", which is not supported by pgmem",
            rel.name(),
            r.name
        ))
        .with_detail("pgmem stores rules but does not rewrite statements with them."));
    }
    if !enabled.iter().any(|r| r.instead) {
        return Ok(None);
    }
    let returning = match stmt {
        ir::Statement::Insert(i) => &i.returning,
        ir::Statement::Update(u) => &u.returning,
        ir::Statement::Delete(d) => &d.returning,
        _ => return Ok(None),
    };
    if !returning.is_empty() {
        return Err(SqlError::feature_not_supported(format!("cannot perform {name} RETURNING on relation \"{}\"", rel.name()))
            .with_hint(format!("You need an unconditional ON {name} DO INSTEAD rule with a RETURNING clause.")));
    }
    analyze(stmt, binder, ctx)?;
    Ok(Some(tag(match event {
        RuleEvent::Insert => "INSERT 0 0",
        RuleEvent::Update => "UPDATE 0",
        _ => "DELETE 0",
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The thread's next statement, maybe another session's, fired no rules.
    #[test]
    fn regression_a_panic_in_a_copy_does_not_exempt_the_next_statement() {
        std::panic::catch_unwind(|| ignoring(|| panic!("boom"))).expect_err("a panic");
        assert!(!IGNORED.get());
    }
}
