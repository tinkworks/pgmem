//! Triggers: CREATE / DROP TRIGGER, ENABLE / DISABLE, and firing row- and statement-level
//! triggers around INSERT, UPDATE, DELETE and TRUNCATE (`trigger.c`). Trigger functions see the live
//! columns of the row as NEW / OLD.

use crate::after_triggers::{self, Collected, Origin};
use crate::bind::dml::physical_scope;
use crate::bind::{Binder, Clause, Ctx, Level, Scope, system_scope_cols};
use crate::eval::{EvalCtx, StatementState};
use crate::functions::Exec;
use crate::plan::Row;
use crate::plpgsql::TriggerCall;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, FuncReturn, FunctionDef, Oid, Relation, TableDef, TriggerDef, TriggerTiming};
use pgmem_ir as ir;
use pgmem_storage::{RowId, Txn};
use pgmem_types::{ErrorRef, SqlError, SqlResult, Type, Value, code};
use std::rc::Rc;
use std::sync::Arc;

/// Triggers in firing order, with their functions.
pub(crate) type TriggerList = Vec<(Arc<TriggerDef>, Arc<FunctionDef>)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    Insert,
    Update,
    Delete,
    Truncate,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Event::Insert => "INSERT",
            Event::Update => "UPDATE",
            Event::Delete => "DELETE",
            Event::Truncate => "TRUNCATE",
        }
    }

    /// Whether trigger `t` is one for this event (of any columns).
    pub(crate) fn fires(self, t: &TriggerDef) -> bool {
        match self {
            Event::Insert => t.insert,
            Event::Update => t.update.is_some(),
            Event::Delete => t.delete,
            Event::Truncate => t.truncate,
        }
    }
}

fn timing(t: ir::TriggerTiming) -> TriggerTiming {
    match t {
        ir::TriggerTiming::Before => TriggerTiming::Before,
        ir::TriggerTiming::After => TriggerTiming::After,
        ir::TriggerTiming::InsteadOf => TriggerTiming::InsteadOf,
    }
}

/// CREATE [OR REPLACE] TRIGGER.
pub(crate) fn create_trigger(ct: &ir::CreateTrigger, txn: &mut Txn) -> SqlResult<QueryResult> {
    let catalog = txn.catalog().clone();
    let rel = catalog.lookup_relation(&ct.table)?.ok_or_else(|| catalog.missing_relation(&ct.table))?;
    let base = ct.table.base();
    if !ct.transitions.is_empty() && ct.for_each_row && catalog.is_partitioned(rel.oid()) {
        return Err(SqlError::feature_not_supported(format!("\"{base}\" is a partitioned table"))
            .with_detail("ROW triggers with transition tables are not supported on partitioned tables."));
    }
    match (&rel, ct.timing) {
        (Relation::Table(t), ir::TriggerTiming::InsteadOf) if t.matview.is_none() => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is a table"))
                .with_detail("Tables cannot have INSTEAD OF triggers."));
        }
        (Relation::View(_), ir::TriggerTiming::Before | ir::TriggerTiming::After) if ct.for_each_row => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is a view"))
                .with_detail("Views cannot have row-level BEFORE or AFTER triggers."));
        }
        (Relation::Table(_) | Relation::View(_), _) => {}
        (other, _) => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{base}\" cannot have triggers"))
                .with_detail(format!("This operation is not supported for {}s.", other.kind_name())));
        }
    }
    if ct.truncate && ct.for_each_row {
        return Err(SqlError::feature_not_supported("TRUNCATE FOR EACH ROW triggers are not supported"));
    }
    let (old_table, new_table) = transition_names(ct, &catalog, &rel)?;
    if ct.timing == ir::TriggerTiming::InsteadOf && !ct.for_each_row {
        return Err(SqlError::feature_not_supported("INSTEAD OF triggers must be FOR EACH ROW"));
    }
    if ct.timing == ir::TriggerTiming::InsteadOf && ct.when.is_some() {
        return Err(SqlError::feature_not_supported("INSTEAD OF triggers cannot have WHEN conditions"));
    }
    let func = catalog
        .find_functions(&ct.function)
        .into_iter()
        .find(|f| f.input_types().is_empty())
        .ok_or_else(|| SqlError::undefined_function(format!("function {}() does not exist", ct.function)))?;
    if func.ret != FuncReturn::Scalar(Type::Unknown) {
        return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, format!("function {} must return type trigger", ct.function)));
    }
    let constr_rel = match &ct.constraint_from {
        Some(from) => catalog.lookup_relation(from)?.ok_or_else(|| SqlError::undefined_table(&from.to_string()))?.oid(),
        None => 0,
    };
    let constraint = if ct.constraint { txn.catalog_mut().alloc_oid() } else { 0 };
    let when = match &ct.when {
        Some(text) => Some(new_when(&catalog, catalog.table_by_oid(rel.oid()).map(|t| &**t), text).map_err(|e| at_when(ct, text, e))?),
        None => None,
    };
    let when_functions = when.as_ref().and_then(|w| when_functions(&catalog, rel.oid(), w));
    let def = TriggerDef {
        oid: 0,
        name: ct.name.clone(),
        table: rel.oid(),
        timing: timing(ct.timing),
        insert: ct.insert,
        delete: ct.delete,
        truncate: ct.truncate,
        update: ct.update.clone(),
        for_each_row: ct.for_each_row,
        when,
        when_functions,
        function: func.oid,
        args: ct.args.clone(),
        enabled: 'O',
        parent: 0,
        constraint,
        constr_rel,
        deferrable: ct.deferrable,
        initially_deferred: ct.initially_deferred,
        old_table,
        new_table,
        constraint_name: if ct.constraint { ct.name.clone() } else { String::new() },
    };
    install(txn, def, base, ct.or_replace, false)?;
    Ok(QueryResult { tag: "CREATE TRIGGER".into(), ..Default::default() })
}

/// The transition table names of `REFERENCING`, after `CreateTriggerFiringOn`'s checks.
fn transition_names(ct: &ir::CreateTrigger, catalog: &Catalog, rel: &Relation) -> SqlResult<(Option<String>, Option<String>)> {
    if ct.transitions.is_empty() {
        return Ok((None, None));
    }
    let base = ct.table.base();
    let definition = |m: &str| SqlError::new(code::INVALID_OBJECT_DEFINITION, m);
    if ct.transitions.iter().any(|t| !t.is_table) {
        return Err(SqlError::feature_not_supported("ROW variable naming in the REFERENCING clause is not supported")
            .with_hint("Use OLD TABLE or NEW TABLE for naming transition tables."));
    }
    if matches!(rel, Relation::View(_)) {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is a view"))
            .with_detail("Triggers on views cannot have transition tables."));
    }
    if ct.for_each_row && catalog.partition_of(rel.oid()).is_some() {
        return Err(SqlError::feature_not_supported("ROW triggers with transition tables are not supported on partitions"));
    }
    if ct.for_each_row && !catalog.inherit_parents(rel.oid()).is_empty() {
        return Err(SqlError::feature_not_supported("ROW triggers with transition tables are not supported on inheritance children"));
    }
    if ct.timing != ir::TriggerTiming::After {
        return Err(definition("transition table name can only be specified for an AFTER trigger"));
    }
    if ct.truncate {
        return Err(SqlError::feature_not_supported("TRUNCATE triggers with transition tables are not supported"));
    }
    if usize::from(ct.insert) + usize::from(ct.delete) + usize::from(ct.update.is_some()) > 1 {
        return Err(SqlError::feature_not_supported("transition tables cannot be specified for triggers with more than one event"));
    }
    if ct.update.as_ref().is_some_and(|cols| !cols.is_empty()) {
        return Err(SqlError::feature_not_supported("transition tables cannot be specified for triggers with column lists"));
    }
    let (mut old, mut new): (Option<String>, Option<String>) = (None, None);
    for t in &ct.transitions {
        let (word, allowed, slot) = if t.is_new {
            ("NEW", ct.insert || ct.update.is_some(), &mut new)
        } else {
            ("OLD", ct.delete || ct.update.is_some(), &mut old)
        };
        if !allowed {
            let events = if t.is_new { "an INSERT or UPDATE" } else { "a DELETE or UPDATE" };
            return Err(definition(&format!("{word} TABLE can only be specified for {events} trigger")));
        }
        if slot.replace(t.name.clone()).is_some() {
            return Err(definition(&format!("{word} TABLE cannot be specified multiple times")));
        }
    }
    if old.is_some() && old == new {
        return Err(definition("OLD TABLE name and NEW TABLE name cannot be the same"));
    }
    Ok((old, new))
}

/// What precedes a WHEN condition in the statement it is parsed and checked as.
const WHEN_QUERY: &str = "SELECT ";

/// The WHEN condition `text` of a new trigger on `table`, checked. The position of an error is in the
/// condition's query.
fn new_when(catalog: &Catalog, table: Option<&TableDef>, text: &str) -> SqlResult<ir::Expr> {
    let mut when = parse_when(catalog, text)?;
    if let Some(table) = table {
        // Before the names of functions change: errors are located by what the text says.
        check_when(catalog, table, &when).map_err(|e| pgmem_parse::locate_error(&format!("{WHEN_QUERY}{text}"), 0, e))?;
    }
    crate::usertypes::qualify_expr_functions(&mut when, catalog);
    Ok(when)
}

/// `e`, an error of [`new_when`], about the same place in the statement `ct`.
fn at_when(ct: &ir::CreateTrigger, text: &str, e: SqlError) -> SqlError {
    let lead = u32::try_from(WHEN_QUERY.len()).unwrap_or(0) + 1;
    let offset = e.position().and_then(|p| p.checked_sub(lead));
    let e = e.without_position();
    match offset {
        Some(offset) if usize::try_from(offset).is_ok_and(|o| o < text.chars().count()) => {
            e.about(ErrorRef::trigger_when(&ct.name, ct.table.base(), text, offset))
        }
        _ => e,
    }
}

fn parse_when(catalog: &Catalog, when: &str) -> SqlResult<ir::Expr> {
    let mut stmts = pgmem_parse::parse(&format!("{WHEN_QUERY}{when}"))?;
    if stmts.len() != 1 {
        return Err(SqlError::syntax(format!("syntax error in trigger WHEN condition: {when}")));
    }
    let ir::Statement::Query(query) = stmts.remove(0) else {
        return Err(SqlError::syntax(format!("syntax error in trigger WHEN condition: {when}")));
    };
    let ir::SetExpr::Select(select) = &query.body else {
        return Err(SqlError::syntax(format!("syntax error in trigger WHEN condition: {when}")));
    };
    let mut expr = match select.projection.as_slice() {
        [ir::SelectItem::Expr { expr, .. }] => expr.clone(),
        _ => return Err(SqlError::syntax(format!("syntax error in trigger WHEN condition: {when}"))),
    };
    crate::usertypes::canonicalize_expr_type_names(&mut expr, catalog);
    Ok(expr)
}

/// Checks that the WHEN condition of a new trigger on `table` can be bound.
fn check_when(catalog: &Catalog, table: &TableDef, when: &ir::Expr) -> SqlResult<()> {
    let mut scope = Scope::default();
    for row in ["new", "old"] {
        scope.cols.extend(physical_scope(table, row).cols);
        scope.cols.extend(system_scope_cols(row));
    }
    let level = Level::new(scope);
    let binder = Binder::new(catalog, &[]);
    let bound = binder.deferring_conversions(|| binder.bind_predicate(when, "WHEN", &Ctx::new(&level)));
    match bound {
        // What only pgmem cannot do fails when the trigger fires.
        Err(e) if !matches!(e.code, code::FEATURE_NOT_SUPPORTED | code::INTERNAL_ERROR) => Err(e),
        _ => Ok(()),
    }
}

/// The user functions the WHEN condition of a trigger on relation `rel` calls, each overload chosen
/// by its argument types. None when the condition does not bind.
fn when_functions(catalog: &Catalog, rel: Oid, when: &ir::Expr) -> Option<Vec<Oid>> {
    let mut scope = Scope::default();
    if let Some(table) = catalog.table_by_oid(rel) {
        scope = physical_scope(table, "new");
        scope.cols.extend(physical_scope(table, "old").cols);
    }
    let b = Binder::new(catalog, &[]);
    let level = Level::new(scope);
    b.bind_expr(when, &Ctx::new(&level).with_clause(Clause::Check)).ok()?;
    let mut functions = Vec::new();
    for f in b.functions_called() {
        if !functions.contains(&f) {
            functions.push(f);
        }
    }
    Some(functions)
}

/// The first row trigger of `table`, by name, that has transition tables: it keeps the table from
/// becoming a partition or an inheritance child (`FindTriggerIncompatibleWithInheritance`).
fn incompatible_with_inheritance(catalog: &Catalog, table: Oid) -> Option<Arc<TriggerDef>> {
    catalog.table_triggers(table).into_iter().find(|t| t.for_each_row && (t.old_table.is_some() || t.new_table.is_some()))
}

/// ATTACH PARTITION's check of the triggers of the table being attached.
pub(crate) fn check_attachable(catalog: &Catalog, part: &TableDef) -> SqlResult<()> {
    let Some(t) = incompatible_with_inheritance(catalog, part.oid) else { return Ok(()) };
    Err(SqlError::feature_not_supported(format!("trigger \"{}\" prevents table \"{}\" from becoming a partition", t.name, part.name))
        .with_detail("ROW triggers with transition tables are not supported on partitions."))
}

/// INHERIT's check of the triggers of the new child.
pub(crate) fn check_inheritable(catalog: &Catalog, child: &TableDef) -> SqlResult<()> {
    let Some(t) = incompatible_with_inheritance(catalog, child.oid) else { return Ok(()) };
    Err(SqlError::feature_not_supported(format!(
        "trigger \"{}\" prevents table \"{}\" from becoming an inheritance child",
        t.name, child.name
    ))
    .with_detail("ROW triggers with transition tables are not supported in inheritance hierarchies."))
}

/// Adds `def` to relation `rel_name` (replacing a same-name trigger with OR REPLACE) and, for a
/// row trigger on a partitioned table, clones it to every partition (`CreateTriggerFiringOn`).
/// Clones (`in_partition`) and the partitioned table's trigger share name, function, events and
/// WHEN condition; `UPDATE OF` columns and WHEN refer to columns by name, so they hold whatever
/// the partition's column order.
fn install(txn: &mut Txn, mut def: TriggerDef, rel_name: &str, or_replace: bool, in_partition: bool) -> SqlResult<Oid> {
    let existing = txn.catalog().triggers().find(|t| t.table == def.table && t.name == def.name).cloned();
    def.oid = match existing {
        Some(_) if !or_replace => {
            return Err(SqlError::new(
                code::DUPLICATE_OBJECT,
                format!("trigger \"{}\" for relation \"{rel_name}\" already exists", def.name),
            ));
        }
        // The partitioned table's own trigger was checked for its clones.
        Some(t) if t.parent != 0 && !in_partition => {
            return Err(SqlError::new(
                code::DUPLICATE_OBJECT,
                format!("trigger \"{}\" for relation \"{rel_name}\" is an internal or a child trigger", def.name),
            ));
        }
        Some(t) if t.constraint != 0 => {
            return Err(SqlError::new(
                code::DUPLICATE_OBJECT,
                format!("trigger \"{}\" for relation \"{rel_name}\" is a constraint trigger", def.name),
            ));
        }
        Some(t) => t.oid,
        None => txn.catalog_mut().alloc_oid(),
    };
    // A clone is a constraint trigger of its own, with a `pg_constraint` row of its own, named like
    // the trigger also when the constraint cloned was renamed.
    if in_partition && def.constraint != 0 {
        def.constraint = txn.catalog_mut().alloc_oid();
        def.constraint_name.clone_from(&def.name);
    }
    let oid = def.oid;
    let (table, row) = (def.table, def.for_each_row);
    txn.catalog_mut().put_trigger(def.clone());
    if row && txn.catalog().is_partitioned(table) {
        let parts: Vec<Arc<TableDef>> = txn.catalog().partitions(table).into_iter().map(|(t, _)| t).collect();
        for part in parts {
            install(txn, TriggerDef { table: part.oid, parent: oid, ..def.clone() }, &part.name, or_replace, true)?;
        }
    }
    Ok(oid)
}

/// Clones the row triggers of partitioned table `parent` to its new partition `part` (and on
/// to `part`'s own partitions), with their enabled state (`CloneRowTriggersToPartition`).
pub(crate) fn clone_to_partition(txn: &mut Txn, parent: Oid, part: &TableDef) -> SqlResult<()> {
    for t in txn.catalog().table_triggers(parent) {
        if t.for_each_row {
            install(txn, TriggerDef { oid: 0, table: part.oid, parent: t.oid, ..(*t).clone() }, &part.name, false, true)?;
        }
    }
    Ok(())
}

/// Drops the triggers cloned from `trigger`, at every partition level.
pub(crate) fn drop_clones_of(txn: &mut Txn, trigger: Oid) {
    let clones: Vec<Oid> = txn.catalog().triggers().filter(|t| t.parent == trigger).map(|t| t.oid).collect();
    for c in clones {
        txn.catalog_mut().drop_trigger(c);
        drop_clones_of(txn, c);
    }
}

/// DETACH PARTITION: the partition's cloned triggers (and their clones below it) go
/// (`DropClonedTriggersFromPartition`).
pub(crate) fn drop_partition_clones(txn: &mut Txn, part: Oid) {
    let clones: Vec<Oid> = txn.catalog().triggers().filter(|t| t.table == part && t.parent != 0).map(|t| t.oid).collect();
    for c in clones {
        txn.catalog_mut().drop_trigger(c);
        drop_clones_of(txn, c);
    }
}

/// Whether a trigger's WHEN expression reads `column` of `NEW` / `OLD` (or the table).
fn when_uses_column(when: &ir::Expr, table: &str, column: &str) -> bool {
    let mut found = false;
    when.walk(&mut |e| {
        if let ir::Expr::Column(parts) = e
            && let Some(last) = parts.last()
            && last == column
            && (parts.len() < 2 || matches!(parts[parts.len() - 2].as_str(), "new" | "old") || parts[parts.len() - 2] == table)
        {
            found = true;
        }
    });
    found
}

fn rename_when_column(when: &mut ir::Expr, table: &str, old: &str, new: &str) {
    when.walk_mut(&mut |e| {
        if let ir::Expr::Column(parts) = e
            && let Some(last) = parts.last()
            && last == old
            && (parts.len() < 2 || matches!(parts[parts.len() - 2].as_str(), "new" | "old") || parts[parts.len() - 2] == table)
        {
            let i = parts.len() - 1;
            new.clone_into(&mut parts[i]);
        }
    });
}

/// Triggers whose WHEN expression reads a column, or whose `UPDATE OF` lists it (ALTER TABLE DROP
/// COLUMN's dependents).
pub(crate) fn column_dependents(catalog: &Catalog, table: &TableDef, column: &str) -> Vec<Arc<TriggerDef>> {
    let mut out: Vec<Arc<TriggerDef>> = catalog
        .triggers()
        .filter(|t| t.table == table.oid)
        .filter(|t| {
            t.when.as_ref().is_some_and(|w| when_uses_column(w, &table.name, column))
                || t.update.as_ref().is_some_and(|columns| columns.iter().any(|c| c == column))
        })
        .cloned()
        .collect();
    out.sort_by_key(|t| t.oid);
    out
}

/// Keeps trigger WHEN expressions and `UPDATE OF` lists pointing at a renamed column (Postgres
/// stores attnums).
pub(crate) fn rename_column(catalog: &mut Catalog, table: Oid, table_name: &str, old: &str, new: &str) {
    let triggers: Vec<TriggerDef> = catalog.triggers().filter(|t| t.table == table).map(|t| (**t).clone()).collect();
    for mut def in triggers {
        if let Some(when) = &mut def.when {
            rename_when_column(when, table_name, old, new);
        }
        for column in def.update.iter_mut().flatten().filter(|c| *c == old) {
            new.clone_into(column);
        }
        catalog.put_trigger(def);
    }
}

/// The table of the trigger `t` was cloned from.
fn parent_table_name(txn: &Txn, t: &TriggerDef) -> String {
    let cat = txn.catalog();
    cat.triggers().find(|p| p.oid == t.parent).and_then(|p| cat.table_by_oid(p.table)).map(|p| p.name.clone()).unwrap_or_default()
}

/// DROP TRIGGER [IF EXISTS] name ON table.
pub(crate) fn drop_trigger(name: &str, table: &ir::ObjectName, if_exists: bool, txn: &mut Txn) -> SqlResult<QueryResult> {
    let base = table.base();
    let rel = match txn.catalog().lookup_relation(table) {
        Ok(Some(r)) => r,
        Ok(None) | Err(_) if if_exists => {
            return Ok(QueryResult {
                tag: "DROP TRIGGER".into(),
                notices: vec![Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("relation \"{base}\" does not exist, skipping"),
                }],
                ..Default::default()
            });
        }
        Ok(None) => return Err(SqlError::undefined_table(&table.to_string())),
        Err(e) => return Err(e),
    };
    let found = txn.catalog().triggers().find(|t| t.table == rel.oid() && t.name == name).cloned();
    match found {
        Some(t) if t.parent != 0 => {
            let parent = parent_table_name(txn, &t);
            Err(SqlError::new(
                code::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop trigger {name} on table {base} because trigger {name} on table {parent} requires it"),
            )
            .with_hint(format!("You can drop trigger {name} on table {parent} instead.")))
        }
        Some(t) => {
            txn.catalog_mut().drop_trigger(t.oid);
            drop_clones_of(txn, t.oid);
            Ok(QueryResult { tag: "DROP TRIGGER".into(), ..Default::default() })
        }
        None if if_exists => Ok(QueryResult {
            tag: "DROP TRIGGER".into(),
            notices: vec![Notice {
                severity: "NOTICE",
                code: "00000",
                message: format!("trigger \"{name}\" for relation \"{base}\" does not exist, skipping"),
            }],
            ..Default::default()
        }),
        None => Err(SqlError::new(code::UNDEFINED_OBJECT, format!("trigger \"{name}\" for table \"{base}\" does not exist"))),
    }
}

/// `ALTER TRIGGER name ON table RENAME TO new_name`.
pub(crate) fn rename_trigger(name: &str, table: &ir::ObjectName, new_name: &str, txn: &mut Txn) -> SqlResult<QueryResult> {
    let rel = txn.catalog().lookup_relation(table)?.ok_or_else(|| SqlError::undefined_table(&table.to_string()))?;
    let base = rel.name().to_owned();
    let t = txn
        .catalog()
        .triggers()
        .find(|t| t.table == rel.oid() && t.name == name)
        .cloned()
        .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("trigger \"{name}\" for table \"{base}\" does not exist")))?;
    if t.parent != 0 {
        let parent = parent_table_name(txn, &t);
        return Err(SqlError::feature_not_supported(format!("cannot rename trigger \"{name}\" on table \"{base}\""))
            .with_hint(format!("Rename the trigger on the partitioned table \"{parent}\" instead.")));
    }
    rename_one(txn, &t, &base, new_name)?;
    Ok(QueryResult { tag: "ALTER TRIGGER".into(), ..Default::default() })
}

/// Renames trigger `t` of relation `rel_name`, then its clones on the partitions
/// (`renametrig_partition`).
fn rename_one(txn: &mut Txn, t: &TriggerDef, rel_name: &str, new_name: &str) -> SqlResult<()> {
    if t.name != new_name && txn.catalog().triggers().any(|o| o.table == t.table && o.name == new_name) {
        return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("trigger \"{new_name}\" for relation \"{rel_name}\" already exists")));
    }
    txn.catalog_mut().put_trigger(TriggerDef { name: new_name.to_owned(), ..t.clone() });
    let clones: Vec<Arc<TriggerDef>> = txn.catalog().triggers().filter(|c| c.parent == t.oid).cloned().collect();
    for c in clones {
        let part = txn.catalog().table_by_oid(c.table).map(|p| p.name.clone()).unwrap_or_default();
        rename_one(txn, &c, &part, new_name)?;
    }
    Ok(())
}

/// Sets the enabled state of the clones of `trigger`, at every partition level.
fn set_clones_enabled(txn: &mut Txn, trigger: Oid, enabled: char) {
    let clones: Vec<Arc<TriggerDef>> = txn.catalog().triggers().filter(|c| c.parent == trigger).cloned().collect();
    for c in clones {
        txn.catalog_mut().put_trigger(TriggerDef { enabled, ..(*c).clone() });
        set_clones_enabled(txn, c.oid, enabled);
    }
}

/// `ALTER TABLE [ONLY] ... {ENABLE [REPLICA | ALWAYS] | DISABLE} TRIGGER {name | ALL | USER}`;
/// `recurse` without ONLY.
pub(crate) fn set_enabled(table: &TableDef, name: Option<&str>, enabled: char, recurse: bool, txn: &mut Txn) -> SqlResult<()> {
    let triggers = txn.catalog().table_triggers(table.oid);
    let mut any = false;
    for t in triggers {
        if name.is_none_or(|n| n == t.name) {
            any = true;
            txn.catalog_mut().put_trigger(TriggerDef { enabled, ..(*t).clone() });
            // On a partitioned table the row triggers' clones follow (`EnableDisableTrigger`).
            if t.for_each_row && recurse {
                set_clones_enabled(txn, t.oid, enabled);
            }
        }
    }
    if let Some(n) = name
        && !any
    {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("trigger \"{n}\" for table \"{}\" does not exist", table.name)));
    }
    Ok(())
}

/// The enabled triggers of a table for an event, in firing order, with their functions.
pub(crate) fn load(
    txn: &Txn,
    table: &TableDef,
    event: Event,
    when: TriggerTiming,
    row: bool,
    updated: Option<&[String]>,
    env: &crate::session::SessionEnv,
) -> Vec<(Arc<TriggerDef>, Arc<FunctionDef>)> {
    let cat = txn.catalog();
    // `session_replication_role = replica` fires 'R' and 'A' triggers; origin and local fire
    // 'O' and 'A'; 'D' never fires (`TriggerEnabled`).
    let replica = env.setting("session_replication_role").is_some_and(|r| r.eq_ignore_ascii_case("replica"));
    let fires = |mode: char| mode == 'A' || mode == if replica { 'R' } else { 'O' };
    cat.table_triggers(table.oid)
        .into_iter()
        .filter(|t| fires(t.enabled) && t.timing == when && t.for_each_row == row)
        .filter(|t| event.fires(t))
        // `UPDATE OF cols` fires only when one of them is a SET target.
        .filter(|t| {
            let cols = t.update.as_deref().filter(|cols| event == Event::Update && !cols.is_empty());
            cols.is_none_or(|cols| updated.is_none_or(|u| cols.iter().any(|c| u.contains(c))))
        })
        .filter_map(|t| cat.function_by_oid(t.function).cloned().map(|f| (t, f)))
        .collect()
}

/// Whether a table has a BEFORE INSERT row trigger, enabled or not
/// (`TriggerDesc.trig_insert_before_row`).
pub(crate) fn has_before_insert_row(catalog: &pgmem_catalog::Catalog, table: Oid) -> bool {
    catalog.table_triggers(table).iter().any(|t| t.insert && t.for_each_row && t.timing == TriggerTiming::Before)
}

pub(crate) fn live(table: &TableDef, row: &Row) -> Row {
    table.live_columns().map(|(i, _)| row.get(i).cloned().unwrap_or(Value::Null)).collect()
}

fn to_physical(table: &TableDef, live_row: Row, template: &Row) -> Row {
    let mut out = template.clone();
    for ((i, _), v) in table.live_columns().zip(live_row) {
        if let Some(slot) = out.get_mut(i) {
            *slot = v;
        }
    }
    out
}

fn timing_word(t: TriggerTiming) -> &'static str {
    match t {
        TriggerTiming::Before => "BEFORE",
        TriggerTiming::After => "AFTER",
        TriggerTiming::InsteadOf => "INSTEAD OF",
    }
}

/// Calls trigger function `f`, one level deeper for `pg_trigger_depth()` (`ExecCallTriggerFunc`).
fn call_trigger(f: &FunctionDef, call: &TriggerCall, exec: &mut Exec) -> SqlResult<Option<Row>> {
    let depth = exec.state().trigger_depth.get();
    exec.state().trigger_depth.set(depth + 1);
    let result = crate::functions::in_function_env(f, exec, |exec| crate::plpgsql::run_trigger(f, call, exec));
    exec.state().trigger_depth.set(depth);
    result.map_err(SqlError::without_position)
}

/// What a statement put off to the commit, or to SET CONSTRAINTS ... IMMEDIATE.
#[derive(Clone, Debug, PartialEq)]
pub enum Deferred {
    /// The check of a deferred constraint over the rows the transaction wrote to its table. By OID:
    /// the constraint may be renamed before the check.
    Check { table: Oid, constraint: Oid, stored: Arc<Vec<Stored>> },
    /// The check of a deferred foreign key after a statement on the table it references.
    Referenced(Arc<ReferencedKeys>),
    /// A deferred constraint trigger, for one row.
    Trigger(Arc<DeferredEvent>),
}

/// A row version stored under an exclusion constraint that was deferred then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stored {
    /// It met a conflict, so its check is due (`unique_key_recheck`).
    Conflicting(RowId),
    /// It replaced version `from` and got no index entries of its own (`heap_update`: HOT): it has the
    /// place of that one in the index, and the check due for it.
    InPlace { from: RowId, id: RowId },
}

/// Adds the check of `constraint` to `queue`, or `stored` to the one that is there: one check covers all
/// the rows of its table.
pub(crate) fn queue_check(queue: &mut Vec<Deferred>, table: Oid, constraint: Oid, stored: Arc<Vec<Stored>>) {
    let queued = queue.iter_mut().find_map(|d| match d {
        Deferred::Check { constraint: c, stored, .. } if *c == constraint => Some(stored),
        _ => None,
    });
    match queued {
        Some(_) if stored.is_empty() => {}
        Some(before) => Arc::make_mut(before).extend_from_slice(&stored),
        None => queue.push(Deferred::Check { table, constraint, stored }),
    }
}

/// Keys that a statement took from the table a deferred foreign key references
/// (`RI_FKey_noaction_del`, `RI_FKey_noaction_upd`).
#[derive(Debug, PartialEq)]
pub struct ReferencedKeys {
    /// The referencing table, and the foreign key there.
    pub child: Oid,
    pub constraint: Oid,
    /// The referenced table, and the partition of it that the rows were in, or itself.
    pub table: Oid,
    pub leaf: Oid,
    pub keys: Vec<Vec<Value>>,
}

/// An event of a deferred constraint trigger (`AfterTriggerEventData`). Its WHEN condition held
/// when it was queued.
#[derive(Debug, PartialEq)]
pub struct DeferredEvent {
    trigger: Oid,
    /// The trigger's `pg_constraint` row, which SET CONSTRAINTS names.
    pub constraint: Oid,
    pub table: Oid,
    event: Event,
    /// Physical rows, as the statement left them.
    new: Option<Row>,
    old: Option<Row>,
    /// The current role when the event was queued: the trigger runs as it (`ats_rolid`).
    role: String,
}

/// Fires a deferred constraint trigger for the row it was queued for.
pub(crate) fn fire_deferred(e: &DeferredEvent, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let catalog = txn.catalog();
    let trigger = catalog.triggers().find(|t| t.oid == e.trigger).cloned();
    let function = trigger.as_ref().and_then(|t| catalog.function_by_oid(t.function)).cloned();
    let (Some(table), Some(t), Some(f)) = (catalog.table_by_oid(e.table).cloned(), trigger, function) else {
        // DROP TRIGGER does not look for pending events: those of a dropped trigger are skipped.
        return Ok(());
    };
    let call = row_call(&t, &table, e.event, e.new.as_ref().map(|r| live(&table, r)), e.old.as_ref().map(|r| live(&table, r)));
    as_role(Some(&e.role), txn, env, |txn, env| call_trigger(&f, &call, &mut Exec::Write { txn, env, state }).map(drop))
}

/// Runs `f`, which fires triggers, as `role` (None: as whoever is the current one).
pub(crate) fn as_role<R>(
    role: Option<&str>,
    txn: &mut Txn,
    env: &SessionEnv,
    f: impl FnOnce(&mut Txn, &SessionEnv) -> SqlResult<R>,
) -> SqlResult<R> {
    let Some(role) = role.filter(|r| *r != crate::roles::current_role(env)) else { return f(txn, env) };
    let env = SessionEnv { security_definer: Some(role.to_owned()), ..env.clone() };
    let mut path = pgmem_types::context::search_path();
    path.no_usage = crate::roles::schemas_without_usage(txn.catalog(), &env, role);
    role.clone_into(&mut path.user);
    let _path = pgmem_types::context::enter(pgmem_types::context::Context { search_path: path, ..pgmem_types::context::current() });
    f(txn, &env)
}

/// Refuses `command` on a table that deferred triggers have yet to fire for (`CheckTableNotInUse`).
pub(crate) fn check_no_pending_events(table: &TableDef, command: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let queued = |d: &Deferred| matches!(d, Deferred::Trigger(e) if e.table == table.oid);
    if env.pending_tables.contains(&table.oid) || state.deferred.borrow().iter().any(queued) {
        return Err(pending_events(command, &table.name));
    }
    Ok(())
}

/// Refuses a statement that dropped a table with pending trigger events, or changed its columns,
/// by way of another object: its schema, or a parent.
pub(crate) fn check_pending_kept(pending: &std::collections::HashSet<Oid>, before: &Catalog, after: &Catalog) -> SqlResult<()> {
    for oid in pending {
        let Some(old) = before.table_by_oid(*oid) else { continue };
        let Some(new) = after.table_by_oid(*oid) else { return Err(pending_events("DROP TABLE", &old.name)) };
        let layout = |t: &TableDef| t.live_columns().map(|(i, c)| (i, c.ty.clone())).collect::<Vec<_>>();
        if !Arc::ptr_eq(old, new) && layout(old) != layout(new) {
            return Err(pending_events("ALTER TABLE", &old.name));
        }
    }
    Ok(())
}

fn pending_events(command: &str, table: &str) -> SqlError {
    SqlError::new(code::OBJECT_IN_USE, format!("cannot {command} \"{table}\" because it has pending trigger events"))
}

/// What row trigger `t` of `table` is called with; `new` and `old` hold the live columns.
fn row_call<'t>(t: &'t TriggerDef, table: &'t TableDef, event: Event, new: Option<Row>, old: Option<Row>) -> TriggerCall<'t> {
    TriggerCall {
        name: &t.name,
        table: &table.name,
        schema: &table.schema,
        when: timing_word(t.timing),
        op: event.name(),
        level: "ROW",
        row_type: crate::catalog_views::rowtype_oid_of(table.oid),
        columns: table.live_columns().map(|(_, c)| (c.name.clone(), c.ty.clone())).collect(),
        new,
        old,
        args: &t.args,
        transitions: Rc::new([]),
    }
}

/// Whether the trigger's WHEN condition, if it has one, lets it fire.
fn when_holds(t: &TriggerDef, table: &TableDef, call: &TriggerCall, exec: &mut Exec) -> SqlResult<bool> {
    let Some(cond) = &t.when else { return Ok(true) };
    let sql = crate::deparse::deparse_trigger_when(exec.txn().catalog(), table, cond)?;
    crate::plpgsql::eval_when(&sql, call, exec)
}

/// Fires row-level triggers on one row. For BEFORE (and INSTEAD OF) triggers the result is
/// the row to use (None: the operation is skipped for this row); AFTER triggers' results
/// are ignored, and those of deferred constraint triggers are queued. Rows are physical (dropped
/// column slots included).
pub(crate) fn fire_row(
    triggers: &[(Arc<TriggerDef>, Arc<FunctionDef>)],
    table: &TableDef,
    event: Event,
    new: Option<Row>,
    old: Option<&Row>,
    exec: &mut Exec,
) -> SqlResult<Option<Row>> {
    fire_row_with(&Collected::default(), triggers, table, event, new, old, exec)
}

/// [`fire_row`] with the rows `collected` for the triggers' transition tables.
pub(crate) fn fire_row_with(
    collected: &Collected,
    triggers: &[(Arc<TriggerDef>, Arc<FunctionDef>)],
    table: &TableDef,
    event: Event,
    new: Option<Row>,
    old: Option<&Row>,
    exec: &mut Exec,
) -> SqlResult<Option<Row>> {
    let template = new.clone().or_else(|| old.cloned()).unwrap_or_default();
    let mut current = new.as_ref().map(|r| live(table, r));
    let old_live = old.map(|r| live(table, r));
    for (t, f) in triggers {
        let transitions = collected.of(t, table, event);
        let call = TriggerCall { transitions, ..row_call(t, table, event, current.clone(), old_live.clone()) };
        if !when_holds(t, table, &call, exec)? {
            continue;
        }
        if t.timing == TriggerTiming::After && exec.env().constraint_modes.defers_trigger(t) {
            let role = crate::roles::current_role(exec.env());
            let e = DeferredEvent {
                trigger: t.oid,
                constraint: t.constraint,
                table: table.oid,
                event,
                new: new.clone(),
                old: old.cloned(),
                role,
            };
            exec.state().deferred.borrow_mut().push(Deferred::Trigger(Arc::new(e)));
            continue;
        }
        let result = call_trigger(f, &call, exec)?;
        if t.timing == TriggerTiming::After {
            continue;
        }
        match result {
            // RETURN NULL skips the row (and the remaining triggers).
            None => return Ok(None),
            Some(row) => {
                if event == Event::Delete {
                    continue;
                }
                let changed = current.as_ref() != Some(&row);
                if changed && event == Event::Insert && t.timing == TriggerTiming::Before && t.parent != 0 {
                    check_same_partition(t, table, &to_physical(table, row.clone(), &template), exec)?;
                }
                current = Some(row);
            }
        }
    }
    Ok(match event {
        Event::Delete => old.cloned(),
        _ => current.map(|r| to_physical(table, r, &template)),
    })
}

/// A BEFORE INSERT row trigger cloned from a partitioned table may not change the row so that it
/// belongs to another partition (`ExecBRInsertTriggers`). A trigger of the partition's own fails
/// the partition constraint instead.
fn check_same_partition(t: &TriggerDef, table: &TableDef, row: &Row, exec: &Exec) -> SqlResult<()> {
    let ok = match exec {
        Exec::Read(ctx) | Exec::Volatile(ctx) => crate::partition::satisfies_constraint(ctx.txn.catalog(), table, row, ctx)?,
        Exec::Write { txn, env, state } => {
            let ctx = EvalCtx::new(txn, &[], env, state);
            crate::partition::satisfies_constraint(txn.catalog(), table, row, &ctx)?
        }
    };
    if ok {
        return Ok(());
    }
    Err(SqlError::feature_not_supported("moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported")
        .with_detail(format!(
            "Before executing trigger \"{}\", the row was to be in partition \"{}.{}\".",
            t.name, table.schema, table.name
        )))
}

/// Fires the enabled BEFORE or AFTER TRUNCATE triggers of `tables`, in order.
pub(crate) fn truncate(
    tables: &[Arc<TableDef>],
    when: TriggerTiming,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    for t in tables {
        root_statement(txn, t, Event::Truncate, when, None, env, state)?;
    }
    Ok(())
}

/// Runs `f`, a statement on leaf partition `leaf` that a statement on a partitioned table
/// became, with the leaf's statement-level triggers suppressed: only the partitioned table's
/// fire (`root_statement`).
pub(crate) fn routed<R>(state: &StatementState, leaf: Oid, f: impl FnOnce() -> R) -> R {
    state.routed_leaf.set(Some(leaf));
    let r = f();
    state.routed_leaf.set(None);
    r
}

/// Fires (or queues) the statement-level triggers of the partitioned table a statement targets.
pub(crate) fn root_statement(
    txn: &mut Txn,
    root: &TableDef,
    event: Event,
    when: TriggerTiming,
    updated: Option<&[String]>,
    env: &crate::session::SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let list = load(txn, root, event, when, false, updated, env);
    statement(list, root, event, when, &Origin::default(), txn, env, state)
}

/// Fires the BEFORE STATEMENT triggers `list` of `table`, or queues its AFTER STATEMENT ones.
#[allow(clippy::too_many_arguments)]
pub(crate) fn statement(
    list: TriggerList,
    table: &TableDef,
    event: Event,
    when: TriggerTiming,
    by: &Origin,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    if when == TriggerTiming::After {
        after_triggers::queue_statement(state, list, table, event, by);
        return Ok(());
    }
    if !after_triggers::first_before(state, table.oid, event) || list.is_empty() {
        return Ok(());
    }
    fire_statement(&Collected::default(), &list, table, event, &mut Exec::Write { txn, env, state })
}

/// Fires statement-level triggers, with the rows `collected` for their transition tables.
pub(crate) fn fire_statement(
    collected: &Collected,
    triggers: &[(Arc<TriggerDef>, Arc<FunctionDef>)],
    table: &TableDef,
    event: Event,
    exec: &mut Exec,
) -> SqlResult<()> {
    let columns: Vec<(String, Type)> = table.live_columns().map(|(_, c)| (c.name.clone(), c.ty.clone())).collect();
    for (t, f) in triggers {
        let call = TriggerCall {
            name: &t.name,
            table: &table.name,
            schema: &table.schema,
            when: timing_word(t.timing),
            op: event.name(),
            level: "STATEMENT",
            row_type: crate::catalog_views::rowtype_oid_of(table.oid),
            columns: columns.clone(),
            new: None,
            old: None,
            args: &t.args,
            transitions: collected.of(t, table, event),
        };
        if !when_holds(t, table, &call, exec)? {
            continue;
        }
        call_trigger(f, &call, exec)?;
    }
    Ok(())
}

/// The INSTEAD OF row triggers of view `view` for `event`.
fn instead_of_triggers(
    txn: &Txn,
    view: &pgmem_catalog::ViewDef,
    event: Event,
    env: &crate::session::SessionEnv,
) -> Vec<(Arc<TriggerDef>, Arc<FunctionDef>)> {
    let pseudo = crate::bind::merge_view::view_table(view);
    load(txn, &pseudo, event, TriggerTiming::InsteadOf, true, None, env)
}

fn select_from(view: &ir::ObjectName, alias: Option<&String>, extra: Vec<ir::Expr>, selection: Option<ir::Expr>) -> ir::Query {
    let mut projection = vec![ir::SelectItem::Wildcard];
    projection.extend(extra.into_iter().map(|expr| ir::SelectItem::Expr { expr, alias: None }));
    let alias = alias.map(|a| ir::TableAlias { name: a.clone(), columns: Vec::new(), column_types: Vec::new() });
    ir::Query::from_body(ir::SetExpr::Select(Box::new(ir::Select {
        projection,
        from: vec![ir::TableRef::Table { name: view.clone(), alias, only: false, sample: None }],
        selection,
        ..Default::default()
    })))
}

/// INSERT / UPDATE / DELETE on a view with an INSTEAD OF trigger: the trigger runs for each
/// row instead (Some(result)); None when the statement has no such target. `types` are those of its
/// parameters.
pub(crate) fn instead_of(
    stmt: &ir::Statement,
    types: &[Type],
    txn: &mut Txn,
    params: &[Value],
    env: &crate::session::SessionEnv,
    state: &crate::eval::StatementState,
) -> SqlResult<Option<QueryResult>> {
    let (name, event, selection) = match stmt {
        ir::Statement::Insert(i) => (&i.table, Event::Insert, None),
        ir::Statement::Update(u) => (&u.table, Event::Update, u.selection.as_ref()),
        ir::Statement::Delete(d) => (&d.table, Event::Delete, d.selection.as_ref()),
        _ => return Ok(None),
    };
    let Ok(Some(Relation::View(view))) = txn.catalog().find_relation(name) else { return Ok(None) };
    crate::bind::dml::check_current_of(txn.catalog(), name, selection)?;
    let trigs = instead_of_triggers(txn, &view, event, env);
    if trigs.is_empty() {
        return Ok(None);
    }
    let table = crate::bind::merge_view::view_table(&view);
    let width = table.columns.len();
    let catalog = txn.catalog().clone();
    // With the statement's parameters, so that a function body can name them.
    let binder = crate::bind::Binder::new(&catalog, types);
    // The rows the trigger sees, and what INSERT ... SELECT and subqueries read, go through
    // row-level security like the statement would (the view's owner's policies inside it).
    binder.set_rls(crate::rls::RlsUser::from_env(&catalog, env));
    let top = crate::bind::Level::new(crate::bind::Scope::default());
    let ctx = binder.statement_ctx(&top);
    // The (old, new) row pairs the trigger runs for.
    let pairs: Vec<(Option<Row>, Option<Row>)> = {
        let ectx = crate::eval::EvalCtx::new(txn, params, env, state);
        match stmt {
            ir::Statement::Insert(i) => {
                let slots: Vec<usize> = if i.columns.is_empty() {
                    (0..width).collect()
                } else {
                    i.columns
                        .iter()
                        .map(|c| {
                            table
                                .column_index(c)
                                .ok_or_else(|| SqlError::undefined_column(&format!("\"{c}\" of relation \"{}\"", view.name)))
                        })
                        .collect::<SqlResult<_>>()?
                };
                if let Some(ir::OnConflict { target: ir::ConflictTarget::Constraint(name), .. }) = &i.on_conflict {
                    return Err(crate::bind::dml::undefined_constraint(name, &view.name));
                }
                // By slot: what a row gets that has DEFAULT there or no value, worked out for each row.
                let defaults = table.columns.iter().map(|c| binder.view_default(c)).collect::<SqlResult<Vec<_>>>()?;
                let completed = |given: Row, slots: &[usize]| -> SqlResult<(Option<Row>, Option<Row>)> {
                    let mut row = vec![None; width];
                    for (v, slot) in given.into_iter().zip(slots) {
                        row[*slot] = Some(v);
                    }
                    let value = |(v, d): (Option<Value>, &crate::plan::Expr)| v.map_or_else(|| crate::eval::eval(d, &[], &ectx), Ok);
                    Ok((None, Some(row.into_iter().zip(&defaults).map(value).collect::<SqlResult<_>>()?)))
                };
                // The planner folds the constant ones it uses, also when there is no row.
                let check_defaults = |slots: &[usize]| {
                    let used = defaults.iter().enumerate().filter(|(slot, _)| !slots.contains(slot));
                    used.map(|(_, d)| d).try_for_each(|d| crate::dml::defaults::check_constant(d, &ectx))
                };
                match &i.source {
                    ir::InsertSource::DefaultValues => vec![completed(Vec::new(), &[])?],
                    ir::InsertSource::Values(rows) => {
                        let mut out = Vec::new();
                        for r in rows {
                            let mut vals = Vec::new();
                            for (e, slot) in r.iter().zip(&slots) {
                                if matches!(e, ir::Expr::Default) {
                                    vals.push(crate::eval::eval(&defaults[*slot], &[], &ectx)?);
                                    continue;
                                }
                                let (b, t) = binder.bind_expr(e, &ctx)?;
                                let b = crate::bind::coerce(
                                    &binder,
                                    b,
                                    &t,
                                    &table.columns[*slot].ty,
                                    crate::cast::CoercionContext::Assignment,
                                )?;
                                vals.push(crate::eval::eval(&b, &[], &ectx)?);
                            }
                            out.push(completed(vals, &slots)?);
                        }
                        out
                    }
                    ir::InsertSource::Query(q) => {
                        let bound = binder.bind_query(q, &ctx.with_clause(crate::bind::Clause::InsertSource))?;
                        // Without a column list, the query fills the leading columns.
                        let given = if i.columns.is_empty() { bound.columns.len().min(width) } else { slots.len() };
                        let rel = crate::bind::dml::assign_columns(&binder, bound, &table, &slots[..given], Some((&q.body, &i.columns)))?;
                        check_defaults(&slots[..given])?;
                        crate::run::run_query(rel, &ectx)?.into_iter().map(|r| completed(r, &slots[..given])).collect::<SqlResult<_>>()?
                    }
                }
            }
            ir::Statement::Update(u) => {
                let mut targets = Vec::new();
                let mut exprs = Vec::new();
                // By the position in `targets`: what DEFAULT assigns, worked out for each row.
                let mut defaults = Vec::new();
                for a in &u.assignments {
                    crate::bind::dml::check_assignment_source(a)?;
                    let first = targets.len();
                    for c in &a.columns {
                        let slot = table
                            .column_index(&c[0])
                            .ok_or_else(|| SqlError::undefined_column(&format!("\"{}\" of relation \"{}\"", c[0], view.name)))?;
                        targets.push(slot);
                    }
                    // `SET (a, b) = (x, y)` sets each column; DEFAULT is the default of the view's column.
                    let values = match &a.value {
                        ir::Expr::Row(items) if a.columns.len() > 1 && items.len() == a.columns.len() => items.clone(),
                        v => vec![v.clone()],
                    };
                    for (at, e) in (first..).zip(values) {
                        exprs.push(if matches!(e, ir::Expr::Default) {
                            defaults.push((at, binder.view_default(&table.columns[targets[at]])?));
                            ir::Expr::Literal(ir::Literal::Null)
                        } else {
                            e
                        });
                    }
                }
                let q = select_from(&u.table, u.alias.as_ref(), exprs, u.selection.clone());
                let bound = binder.bind_query(&q, &ctx)?;
                crate::run::run_query(bound.rel, &ectx)?
                    .into_iter()
                    .map(|r| {
                        let old: Row = r[..width].to_vec();
                        let mut new = old.clone();
                        for (slot, v) in targets.iter().zip(r[width..].iter()) {
                            new[*slot] = v.clone();
                        }
                        for (at, default) in &defaults {
                            new[targets[*at]] = crate::eval::eval(default, &[], &ectx)?;
                        }
                        Ok((Some(old), Some(new)))
                    })
                    .collect::<SqlResult<_>>()?
            }
            ir::Statement::Delete(d) => {
                let q = select_from(&d.table, d.alias.as_ref(), Vec::new(), d.selection.clone());
                let bound = binder.bind_query(&q, &ctx)?;
                crate::run::run_query(bound.rel, &ectx)?.into_iter().map(|r| (Some(r), None)).collect()
            }
            _ => Vec::new(),
        }
    };
    let mut count = 0u64;
    for (old, new) in pairs {
        let mut exec = Exec::Write { txn, env, state };
        let result = fire_row(&trigs, &table, event, new, old.as_ref(), &mut exec)?;
        if result.is_some() {
            count += 1;
        }
    }
    let tag = match event {
        Event::Insert => format!("INSERT 0 {count}"),
        Event::Update => format!("UPDATE {count}"),
        Event::Delete | Event::Truncate => format!("DELETE {count}"),
    };
    Ok(Some(QueryResult { tag, ..Default::default() }))
}
