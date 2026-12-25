//! `CREATE / ALTER / DROP EVENT TRIGGER` (`event_trigger.c`). pgmem keeps the catalog entry
//! only: event triggers never fire.

use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, EventTriggerDef, FuncReturn};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::sync::Arc;

const EVENTS: [&str; 5] = ["ddl_command_start", "ddl_command_end", "sql_drop", "login", "table_rewrite"];

/// PostgreSQL 18's command tags (`cmdtaglist.h`): the tag, whether event triggers support it,
/// and whether `table_rewrite` ones do.
const COMMAND_TAGS: &str = include_str!("command_tags.tsv");

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

pub(crate) fn lookup(cat: &Catalog, name: &str) -> SqlResult<Arc<EventTriggerDef>> {
    cat.find_event_trigger(name).cloned().ok_or_else(|| missing(name))
}

fn missing(name: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("event trigger \"{name}\" does not exist"))
}

fn taken(name: &str) -> SqlError {
    SqlError::new(code::DUPLICATE_OBJECT, format!("event trigger \"{name}\" already exists"))
}

/// The error for `CREATE EVENT TRIGGER` by a role that is not a superuser.
pub(crate) fn create_denied(name: &str) -> SqlError {
    SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to create event trigger \"{name}\""))
        .with_hint("Must be superuser to create an event trigger.")
}

/// `validate_ddl_tags` and `validate_table_rewrite_tags`.
fn check_tag(event: &str, given: &str) -> SqlResult<()> {
    let known = COMMAND_TAGS.lines().map(|l| l.split('\t')).find_map(|mut f| {
        let name = f.next()?;
        name.eq_ignore_ascii_case(given).then(|| (f.next() == Some("t"), f.next() == Some("t")))
    });
    let unsupported = || SqlError::feature_not_supported(format!("event triggers are not supported for {given}"));
    match (event, known) {
        ("table_rewrite", Some((_, true))) => Ok(()),
        ("table_rewrite", _) => Err(unsupported()),
        (_, Some((true, _))) => Ok(()),
        (_, Some(_)) => Err(unsupported()),
        (_, None) => Err(SqlError::syntax(format!("filter value \"{given}\" not recognized for filter variable \"tag\""))),
    }
}

/// The tags of the `WHEN` clause.
fn check_filters(event: &str, filters: &[(String, Vec<String>)]) -> SqlResult<Vec<String>> {
    let mut tags: Option<&Vec<String>> = None;
    for (variable, values) in filters {
        if variable != "tag" {
            return Err(SqlError::syntax(format!("unrecognized filter variable \"{variable}\"")));
        }
        if tags.replace(values).is_some() {
            return Err(SqlError::syntax("filter variable \"tag\" specified more than once"));
        }
    }
    let Some(tags) = tags else { return Ok(Vec::new()) };
    if event == "login" {
        return Err(SqlError::feature_not_supported("tag filtering is not supported for login event triggers"));
    }
    tags.iter().try_for_each(|t| check_tag(event, t))?;
    Ok(tags.iter().map(|t| t.to_ascii_uppercase()).collect())
}

pub(crate) fn create_event_trigger(ct: &ir::CreateEventTrigger, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let cat = txn.catalog().clone();
    if !EVENTS.contains(&ct.event.as_str()) {
        return Err(SqlError::syntax(format!("unrecognized event name \"{}\"", ct.event)));
    }
    let tags = check_filters(&ct.event, &ct.filters)?;
    if cat.find_event_trigger(&ct.name).is_some() {
        return Err(taken(&ct.name));
    }
    if let Some(schema) = ct.function.schema()
        && !cat.schema_exists(&cat.resolve_schema_name(schema))
    {
        return Err(pgmem_catalog::undefined_schema(schema));
    }
    let function = cat
        .find_functions(&ct.function)
        .into_iter()
        .find(|f| f.input_types().is_empty())
        .ok_or_else(|| SqlError::undefined_function(format!("function {}() does not exist", ct.function)))?;
    if function.ret != FuncReturn::EventTrigger {
        return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, format!("function {} must return type event_trigger", ct.function)));
    }
    let oid = txn.catalog_mut().alloc_oid();
    let (name, event) = (ct.name.clone(), ct.event.clone());
    txn.catalog_mut().put_event_trigger(EventTriggerDef { oid, name, event, function: function.oid, enabled: 'O', tags });
    crate::roles::own_new(txn, env, oid);
    Ok(tag("CREATE EVENT TRIGGER"))
}

pub(crate) fn alter_event_trigger(
    name: &str,
    action: &ir::AlterEventTriggerAction,
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    let mut def = (*lookup(txn.catalog(), name)?).clone();
    match action {
        ir::AlterEventTriggerAction::SetEnabled(mode) => def.enabled = *mode,
        ir::AlterEventTriggerAction::RenameTo(new) => {
            if txn.catalog().find_event_trigger(new).is_some() {
                return Err(taken(new));
            }
            def.name.clone_from(new);
        }
        ir::AlterEventTriggerAction::OwnerTo(owner) => {
            let owner = crate::roles::resolve_role(txn.catalog(), env, owner)?;
            if !crate::roles::is_superuser(txn.catalog(), env, &owner) {
                return Err(SqlError::new(
                    code::INSUFFICIENT_PRIVILEGE,
                    format!("permission denied to change owner of event trigger \"{name}\""),
                )
                .with_hint("The owner of an event trigger must be a superuser."));
            }
            crate::roles::set_owner(txn, env, def.oid, &owner)?;
            return Ok(tag("ALTER EVENT TRIGGER"));
        }
    }
    txn.catalog_mut().put_event_trigger(def);
    Ok(tag("ALTER EVENT TRIGGER"))
}

pub(crate) fn drop_event_triggers(names: &[String], if_exists: bool, txn: &mut Txn) -> SqlResult<QueryResult> {
    let mut result = tag("DROP EVENT TRIGGER");
    let mut found = Vec::new();
    for name in names {
        match txn.catalog().find_event_trigger(name) {
            Some(t) => found.push(t.oid),
            None if if_exists => {
                let message = format!("event trigger \"{name}\" does not exist, skipping");
                result.notices.push(Notice { severity: "NOTICE", code: "00000", message });
            }
            None => return Err(missing(name)),
        }
    }
    for oid in found {
        txn.catalog_mut().drop_event_trigger(oid);
    }
    Ok(result)
}

/// The event triggers that run `function`, as dependency messages name them.
pub(crate) fn running(cat: &Catalog, function: u32) -> impl Iterator<Item = String> {
    cat.event_triggers().filter(move |t| t.function == function).map(|t| describe(t))
}

pub(crate) fn describe(t: &EventTriggerDef) -> String {
    format!("event trigger {}", t.name)
}
