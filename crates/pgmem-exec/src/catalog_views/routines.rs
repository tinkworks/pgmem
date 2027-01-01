//! Catalog rows for user functions, procedures and triggers: `pg_proc`, `pg_trigger`,
//! `information_schema.routines` / `parameters` / `triggers`, and the
//! `pg_get_function_arguments` / `pg_get_function_result` / `pg_get_triggerdef` text.

use super::{BuiltinProc, Spec, boolean, ch, int2, int4, name, oid, snapshot, txt};
use crate::eval::EvalCtx;
use crate::plan::Row;
use pgmem_catalog::{ArgMode, Catalog, FuncReturn, FunctionDef, TriggerDef, TriggerTiming};
use pgmem_types::{SqlResult, Type, Value};

const SQL_OID: u32 = 14;
const INTERNAL_OID: u32 = 12;
const C_OID: u32 = 13;
const TRIGGER_TYPE_OID: u32 = 2279;
const EVENT_TRIGGER_TYPE_OID: u32 = 3838;

fn lang_oid(f: &FunctionDef) -> u32 {
    language_oid(&f.language)
}

/// The `pg_language` OID of a language.
pub(super) fn language_oid(language: &str) -> u32 {
    match language {
        "plpgsql" => super::depend::PLPGSQL_LANGUAGE_OID,
        pgmem_catalog::INTERNAL_LANGUAGE => INTERNAL_OID,
        "c" => C_OID,
        _ => SQL_OID,
    }
}

/// `pg_proc.provariadic`: the element type of the VARIADIC parameter, 0 without one.
fn variadic_element(f: &FunctionDef) -> u32 {
    f.args.iter().find(|a| a.mode == ArgMode::Variadic).and_then(|a| a.ty.element()).map_or(0, Type::oid)
}

/// The OID `pg_proc.prorettype` reports.
fn ret_type_oid(f: &FunctionDef) -> u32 {
    match &f.ret {
        FuncReturn::Scalar(Type::Unknown) => TRIGGER_TYPE_OID,
        FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => t.oid(),
        FuncReturn::EventTrigger => EVENT_TRIGGER_TYPE_OID,
        FuncReturn::Table(_) => Type::Record.oid(),
        FuncReturn::None if f.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut)) => Type::Record.oid(),
        FuncReturn::None => Type::Void.oid(),
    }
}

/// A type in a signature: `format_type_be`, which prints `bit` and `character` where a cast
/// without a length prints `"bit"` and `bpchar` (`format_type_with_typemod`).
fn type_text(t: &Type) -> String {
    match t {
        Type::Unknown => "trigger".to_owned(),
        other => other.name(),
    }
}

/// `pg_get_function_arguments`: `a integer, b text DEFAULT 'x'::text` (the identity form
/// leaves out the defaults). Procedures spell out `IN` on plain input parameters, so that the
/// text cannot be mistaken for the SQL syntax of `DROP PROCEDURE` (`print_function_arguments`).
pub fn function_arguments(catalog: &Catalog, f: &FunctionDef, with_defaults: bool) -> String {
    let parts: Vec<String> = f
        .args
        .iter()
        .map(|a| {
            let mut s = String::new();
            match a.mode {
                ArgMode::Out => s.push_str("OUT "),
                ArgMode::InOut => s.push_str("INOUT "),
                ArgMode::Variadic => s.push_str("VARIADIC "),
                ArgMode::In if f.procedure => s.push_str("IN "),
                ArgMode::In => {}
            }
            if let Some(n) = &a.name {
                s.push_str(&crate::funcs::string::quote_ident(n));
                s.push(' ');
            }
            s.push_str(&type_text(&a.ty));
            if with_defaults && let Some(d) = &a.default {
                let text = crate::deparse::deparse_argument_default(catalog, f, &a.ty, d).unwrap_or_default();
                s.push_str(&format!(" DEFAULT {text}"));
            }
            s
        })
        .collect();
    match &f.aggregate {
        Some(a) if a.kind != 'n' => order_by_arguments(&parts, a.direct_args),
        _ => parts.join(", "),
    }
}

/// The arguments of an ordered-set aggregate, the first `direct` of `printed` before `ORDER BY`. A
/// VARIADIC argument stands for the direct and the ordered ones.
fn order_by_arguments(printed: &[String], direct: usize) -> String {
    let ordered = if printed.len() > direct { &printed[direct..] } else { printed };
    let before = printed[..direct].join(", ");
    format!("{before}{}ORDER BY {}", if before.is_empty() { "" } else { " " }, ordered.join(", "))
}

/// `pg_proc.proargdefaults`: the parameters' defaults, NULL without any.
fn argument_defaults(catalog: &Catalog, f: &FunctionDef) -> Value {
    if f.args.iter().all(|a| a.default.is_none()) {
        return Value::Null;
    }
    let text = crate::deparse::deparse_argument_defaults(catalog, f).unwrap_or_default().unwrap_or_default();
    txt(crate::deparse::argument_defaults_tree(f.oid, &text))
}

/// `pg_get_function_arg_default`: the default of the `n`th (1-based, output arguments counted)
/// argument, `None` for an argument without one, an output argument and an `n` out of range.
pub fn function_arg_default(catalog: &Catalog, f: &FunctionDef, n: i32) -> SqlResult<Option<String>> {
    let index = usize::try_from(n).ok().and_then(|n| n.checked_sub(1));
    let arg = index.and_then(|i| f.args.get(i)).filter(|a| a.mode.is_input());
    let Some((ty, default)) = arg.and_then(|a| Some((&a.ty, a.default.as_ref()?))) else { return Ok(None) };
    crate::deparse::deparse_argument_default(catalog, f, ty, default).map(Some)
}

/// `pg_get_function_arg_default` of a builtin function, with [`function_arg_default`]'s numbering.
pub fn builtin_arg_default(p: &BuiltinProc, n: i32) -> Option<String> {
    let index = usize::try_from(n).ok()?.checked_sub(1)?;
    let input = |mode: char| !matches!(mode, 'o' | 't');
    let all = p.all_args();
    if !input(all.get(index)?.0) {
        return None;
    }
    let nth_input = all[..index].iter().filter(|(mode, ..)| input(*mode)).count();
    // The defaults belong to the last input arguments.
    let defaults = p.defaults();
    let first_default = p.args.len().checked_sub(defaults.len())?;
    defaults.get(nth_input.checked_sub(first_default)?).map(ToString::to_string)
}

/// `pg_get_function_result`: `integer`, `SETOF text`, `TABLE(a integer)`, `trigger`.
pub fn function_result(f: &FunctionDef) -> Option<String> {
    Some(match &f.ret {
        FuncReturn::None => return None,
        FuncReturn::Scalar(t) => type_text(t),
        FuncReturn::EventTrigger => "event_trigger".to_owned(),
        FuncReturn::SetOf(t) => format!("SETOF {}", type_text(t)),
        // OUT parameters of a set-returning function: one gives its type, several a record.
        FuncReturn::Table(cols) if has_out_params(f) => match cols.as_slice() {
            [(_, t)] => format!("SETOF {}", type_text(t)),
            _ => "SETOF record".to_owned(),
        },
        FuncReturn::Table(cols) => {
            let cols: Vec<String> =
                cols.iter().map(|(n, t)| format!("{} {}", crate::funcs::string::quote_ident(n), type_text(t))).collect();
            format!("TABLE({})", cols.join(", "))
        }
    })
}

/// `pg_get_function_arguments` of a builtin function (ruleutils' `print_function_arguments`).
pub fn builtin_arguments(catalog: &Catalog, p: &BuiltinProc, with_defaults: bool) -> String {
    let all: Vec<_> = p.all_args().into_iter().filter(|(mode, ..)| *mode != 't').collect();
    let defaults = if with_defaults { p.defaults() } else { Vec::new() };
    let first_default = p.args.len() - defaults.len().min(p.args.len());
    let mut inputs = 0usize;
    let mut printed = Vec::new();
    for (mode, ty, arg_name) in all {
        let mut s = match mode {
            'o' => "OUT ",
            'b' => "INOUT ",
            'v' => "VARIADIC ",
            _ => "",
        }
        .to_owned();
        if !arg_name.is_empty() {
            s.push_str(&crate::funcs::string::quote_ident(arg_name));
            s.push(' ');
        }
        s.push_str(&super::depend::type_text(catalog, ty, false));
        if mode != 'o' {
            if let Some(d) = inputs.checked_sub(first_default).and_then(|i| defaults.get(i)) {
                s.push_str(&format!(" DEFAULT {d}"));
            }
            inputs += 1;
        }
        printed.push(s);
    }
    match super::aggregates::builtin_direct_arguments(p.oid) {
        Some(direct) => order_by_arguments(&printed, direct),
        None => printed.join(", "),
    }
}

/// `pg_get_function_result` of a builtin function.
pub fn builtin_result(catalog: &Catalog, p: &BuiltinProc) -> String {
    let text = |ty: u32| super::depend::type_text(catalog, ty, false);
    let columns: Vec<String> = p
        .all_args()
        .into_iter()
        .filter(|(mode, ..)| *mode == 't')
        .map(|(_, ty, n)| format!("{} {}", crate::funcs::string::quote_ident(n), text(ty)))
        .collect();
    if !columns.is_empty() {
        return format!("TABLE({})", columns.join(", "));
    }
    format!("{}{}", if p.returns_set() { "SETOF " } else { "" }, text(p.ret()))
}

/// Every argument of `f` as (`proargmodes` letter, type, name): its parameters, then the columns
/// of `RETURNS TABLE` with mode 't'. The columns a set-returning function's OUT parameters make
/// are among its parameters already.
fn all_args(f: &FunctionDef) -> Vec<(char, &Type, &str)> {
    let mut all: Vec<(char, &Type, &str)> = f.args.iter().map(|a| (a.mode.code(), &a.ty, a.name.as_deref().unwrap_or_default())).collect();
    if let FuncReturn::Table(cols) = &f.ret
        && !has_out_params(f)
    {
        all.extend(cols.iter().map(|(n, t)| ('t', t, n.as_str())));
    }
    all
}

fn has_out_params(f: &FunctionDef) -> bool {
    f.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
}

fn oid_array(oids: impl Iterator<Item = u32>) -> Value {
    Value::Array(oids.map(Value::Oid).collect())
}

pub(super) fn pg_proc(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(proc_rows(ctx, |_| true))
}

/// The `pg_proc` rows of `oids`: the builtin functions alone are thousands.
pub(super) fn pg_proc_keyed(ctx: &EvalCtx, oids: &[u32]) -> SqlResult<Vec<Row>> {
    Ok(proc_rows(ctx, |o| oids.contains(&o)))
}

/// The rows of `pg_proc` whose OID `want` accepts, in the order of the whole relation.
fn proc_rows(ctx: &EvalCtx, want: impl Fn(u32) -> bool) -> Vec<Row> {
    let m = snapshot(ctx);
    let s = Spec::parse(super::pg_catalog::PG_PROC);
    let mut rows = super::builtin::proc_rows(&crate::rls::bootstrap(m.catalog, ctx.env), &want);
    let user = m.catalog.functions().filter(|f| want(f.oid)).map(|f| {
        let inputs: Vec<&pgmem_catalog::FuncArg> = f.args.iter().filter(|a| a.mode.is_input()).collect();
        let all = all_args(f);
        let has_out = all.iter().any(|(mode, ..)| *mode != 'i');
        let named = all.iter().any(|(_, _, name)| !name.is_empty());
        s.row(vec![
            ("oid", oid(f.oid)),
            ("proname", name(&f.name)),
            ("pronamespace", oid(m.namespace(&f.schema))),
            ("proowner", oid(owner_oid(ctx, m.catalog, f.oid))),
            ("prolang", oid(lang_oid(f))),
            ("procost", Value::Float4(f.cost as f32)),
            ("prorows", Value::Float4(f.rows as f32)),
            ("provariadic", oid(variadic_element(f))),
            ("prosupport", Value::Reg(pgmem_types::RegKind::Proc, 0, "-".into())),
            ("prokind", ch(f.kind())),
            ("prosecdef", boolean(f.security_definer)),
            ("proleakproof", boolean(f.leakproof)),
            ("proisstrict", boolean(f.strict)),
            ("proretset", boolean(f.returns_set())),
            ("provolatile", ch(f.volatility)),
            ("proparallel", ch(f.parallel)),
            ("proacl", crate::roles::acl_value(m.catalog, ctx.env, &pgmem_catalog::GrantObject::Function(f.oid))),
            (
                "proconfig",
                if f.config.is_empty() { Value::Null } else { Value::Array(f.config.iter().cloned().map(Value::Text).collect()) },
            ),
            ("pronargs", int2(inputs.len())),
            ("pronargdefaults", int2(inputs.iter().filter(|a| a.default.is_some()).count())),
            ("prorettype", oid(ret_type_oid(f))),
            ("proargtypes", Value::Array(inputs.iter().map(|a| Value::Oid(a.ty.oid())).collect())),
            ("proallargtypes", if has_out { oid_array(all.iter().map(|(_, ty, _)| ty.oid())) } else { Value::Null }),
            (
                "proargmodes",
                if has_out { Value::Array(all.iter().map(|(mode, ..)| Value::Text(mode.to_string())).collect()) } else { Value::Null },
            ),
            (
                "proargnames",
                if named { Value::Array(all.iter().map(|(_, _, name)| Value::Text((*name).to_owned())).collect()) } else { Value::Null },
            ),
            ("proargdefaults", argument_defaults(m.catalog, f)),
            ("prosrc", txt(f.body.clone())),
            (
                "prosqlbody",
                f.sql_body.as_ref().map_or(Value::Null, |b| txt(crate::deparse::deparse_sql_body(m.catalog, f, b).unwrap_or_default())),
            ),
        ])
    });
    rows.extend(user);
    let extension_rows =
        crate::extensions::extension_procs().iter().filter(|p| want(p.oid) && m.catalog.function_by_oid(p.oid).is_none()).filter_map(|p| {
            let schema = m.catalog.extension(p.extension)?.schema.clone();
            let has_out = !p.all_args.is_empty();
            let chars = |s: &str| Value::Array(s.chars().map(|c| Value::Text(c.to_string())).collect());
            Some(s.row(vec![
                ("oid", oid(p.oid)),
                ("proname", name(p.name)),
                ("pronamespace", oid(m.namespace(&schema))),
                ("proowner", oid(super::model::SUPERUSER_OID)),
                ("prolang", oid(p.language)),
                ("procost", Value::Float4(p.cost)),
                ("prorows", Value::Float4(p.rows)),
                ("provariadic", oid(0)),
                ("prosupport", Value::Reg(pgmem_types::RegKind::Proc, 0, "-".into())),
                ("prokind", ch(p.kind)),
                ("prosecdef", boolean(false)),
                ("proleakproof", boolean(p.leakproof)),
                ("proisstrict", boolean(p.strict)),
                ("proretset", boolean(p.returns_set)),
                ("provolatile", ch(p.volatility)),
                ("proparallel", ch(p.parallel)),
                ("pronargs", int2(p.args.len())),
                ("pronargdefaults", int2(0)),
                ("prorettype", oid(p.ret)),
                ("proargtypes", Value::Array(p.args.iter().map(|a| Value::Oid(*a)).collect())),
                ("proallargtypes", if has_out { oid_array(p.all_args.iter().copied()) } else { Value::Null }),
                ("proargmodes", if has_out { chars(p.modes) } else { Value::Null }),
                (
                    "proargnames",
                    if p.names.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(p.names.iter().map(|n| Value::Text((*n).to_owned())).collect())
                    },
                ),
                ("prosrc", txt(p.src.to_owned())),
                ("probin", if p.bin.is_empty() { Value::Null } else { txt(p.bin.to_owned()) }),
            ]))
        });
    rows.extend(extension_rows);
    rows
}

/// `pg_trigger.tgtype` bits.
fn tgtype(t: &TriggerDef) -> i16 {
    let mut v = 0i16;
    if t.for_each_row {
        v |= 1;
    }
    match t.timing {
        TriggerTiming::Before => v |= 2,
        TriggerTiming::InsteadOf => v |= 64,
        TriggerTiming::After => {}
    }
    if t.insert {
        v |= 4;
    }
    if t.delete {
        v |= 8;
    }
    if t.update.is_some() {
        v |= 16;
    }
    if t.truncate {
        v |= 32;
    }
    v
}

pub(super) fn pg_trigger(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(super::pg_catalog::PG_TRIGGER);
    Ok(m.catalog
        .triggers()
        .map(|t| {
            let mut args = Vec::new();
            for a in &t.args {
                args.extend_from_slice(a.as_bytes());
                args.push(0);
            }
            let attrs: Vec<Value> = match (&t.update, m.catalog.table_by_oid(t.table)) {
                (Some(cols), Some(table)) => {
                    cols.iter().filter_map(|c| table.column_index(c)).map(|i| Value::Int2(i16::try_from(i + 1).unwrap_or(0))).collect()
                }
                _ => Vec::new(),
            };
            s.row(vec![
                ("oid", oid(t.oid)),
                ("tgrelid", oid(t.table)),
                ("tgparentid", oid(t.parent)),
                ("tgname", name(&t.name)),
                ("tgfoid", oid(t.function)),
                ("tgtype", Value::Int2(tgtype(t))),
                ("tgenabled", ch(t.enabled)),
                ("tgisinternal", boolean(false)),
                ("tgconstrrelid", oid(t.constr_rel)),
                ("tgconstrindid", oid(0)),
                ("tgconstraint", oid(t.constraint)),
                ("tgdeferrable", boolean(t.deferrable)),
                ("tginitdeferred", boolean(t.initially_deferred)),
                ("tgnargs", int2(t.args.len())),
                ("tgattr", Value::Array(attrs)),
                ("tgargs", Value::Bytea(args)),
                ("tgoldtable", t.old_table.as_deref().map_or(Value::Null, name)),
                ("tgnewtable", t.new_table.as_deref().map_or(Value::Null, name)),
            ])
        })
        .collect())
}

fn timing_text(t: TriggerTiming) -> &'static str {
    match t {
        TriggerTiming::Before => "BEFORE",
        TriggerTiming::After => "AFTER",
        TriggerTiming::InsteadOf => "INSTEAD OF",
    }
}

/// `pg_get_triggerdef`.
pub fn trigger_def(catalog: &Catalog, t: &TriggerDef, pretty: bool) -> String {
    let mut events = Vec::new();
    if t.insert {
        events.push("INSERT".to_owned());
    }
    if t.delete {
        events.push("DELETE".to_owned());
    }
    if let Some(cols) = &t.update {
        events.push(if cols.is_empty() {
            "UPDATE".to_owned()
        } else {
            format!("UPDATE OF {}", cols.iter().map(|c| crate::funcs::string::quote_ident(c)).collect::<Vec<_>>().join(", "))
        });
    }
    if t.truncate {
        events.push("TRUNCATE".to_owned());
    }
    // Pretty mode leaves out the schema of a relation the search path finds.
    let table = catalog
        .relation_by_oid(t.table)
        .map(|r| {
            if pretty {
                crate::deparse::relation_name(catalog, r.schema(), r.name())
            } else {
                format!("{}.{}", crate::funcs::string::quote_ident(r.schema()), crate::funcs::string::quote_ident(r.name()))
            }
        })
        .unwrap_or_default();
    // ruleutils' `generate_function_name`: schema-qualified unless the search path finds it.
    let func = catalog
        .function_by_oid(t.function)
        .map(|f| {
            let name = crate::funcs::string::quote_ident(&f.name);
            if catalog.function_visible(f, &super::builtin_function_exists) {
                return name;
            }
            // ruleutils' `get_namespace_name_or_temp`: the session's temp schema prints as pg_temp.
            let is_temp = pgmem_types::context::search_path().temp_schema.as_deref() == Some(f.schema.as_str());
            let schema = if is_temp { "pg_temp".to_owned() } else { crate::funcs::string::quote_ident(&f.schema) };
            format!("{schema}.{name}")
        })
        .unwrap_or_default();
    let mut s = format!(
        "CREATE {}TRIGGER {} {} {} ON {table}",
        if t.constraint != 0 { "CONSTRAINT " } else { "" },
        crate::funcs::string::quote_ident(&t.name),
        timing_text(t.timing),
        events.join(" OR "),
    );
    if t.constraint != 0 {
        // `generate_relation_name`: unqualified when the search path finds it, whatever `pretty` says.
        if let Some(from) = catalog.relation_by_oid(t.constr_rel) {
            s.push_str(&format!(" FROM {}", crate::deparse::relation_name(catalog, from.schema(), from.name())));
        }
        s.push_str(&format!(
            "{} DEFERRABLE INITIALLY {}",
            if t.deferrable { "" } else { " NOT" },
            if t.initially_deferred { "DEFERRED" } else { "IMMEDIATE" }
        ));
    }
    if t.old_table.is_some() || t.new_table.is_some() {
        s.push_str(" REFERENCING");
        if let Some(n) = &t.old_table {
            s.push_str(&format!(" OLD TABLE AS {}", crate::funcs::string::quote_ident(n)));
        }
        if let Some(n) = &t.new_table {
            s.push_str(&format!(" NEW TABLE AS {}", crate::funcs::string::quote_ident(n)));
        }
    }
    s.push_str(if t.for_each_row { " FOR EACH ROW" } else { " FOR EACH STATEMENT" });
    if let Some(w) = &t.when
        && let Some(table) = catalog.table_by_oid(t.table)
        && let Ok(w) = crate::deparse::with_pretty(pretty, || crate::deparse::deparse_trigger_when(catalog, table, w))
    {
        s.push_str(&format!(" WHEN ({w})"));
    }
    let args: Vec<String> = t.args.iter().map(|a| crate::deparse::pg::quote_literal(a)).collect();
    s.push_str(&format!(" EXECUTE FUNCTION {func}({})", args.join(", ")));
    s
}

/// The OID of the role that owns function or type `object` (`proowner`, `typowner`).
pub(super) fn owner_oid(ctx: &EvalCtx, catalog: &Catalog, object: u32) -> u32 {
    let owner = crate::roles::owner_of(catalog, ctx.env, object);
    if owner == ctx.env.user {
        return super::model::SUPERUSER_OID;
    }
    catalog.role(&owner).map(|r| r.oid).or_else(|| super::pg_catalog::predefined_role(&owner)).unwrap_or(super::model::SUPERUSER_OID)
}

/// `data_type` of a parameter or result: a domain is `USER-DEFINED`, not its base type.
fn data_type(t: &Type) -> String {
    match t {
        Type::Domain(_) => "USER-DEFINED".to_owned(),
        _ => super::information_schema::data_type_name(t),
    }
}

/// `information_schema.routines`: the routines the current user owns (through membership)
/// or may execute; the definition only to the owner.
pub(super) fn is_routines(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(super::information_schema::ROUTINES);
    let me = crate::roles::current_role(ctx.env);
    let superuser = crate::roles::is_superuser(m.catalog, ctx.env, &me);
    let member_of_owner =
        |f: &FunctionDef| superuser || m.catalog.roles_of(&me).contains(&crate::roles::owner_of(m.catalog, ctx.env, f.oid));
    let yes_no = |b: bool| txt(if b { "YES" } else { "NO" });
    Ok(m.catalog
        .functions()
        .filter(|f| {
            member_of_owner(f) || crate::roles::has_privilege(m.catalog, ctx.env, &me, &pgmem_catalog::GrantObject::Function(f.oid), 'X')
        })
        .map(|f| {
            let specific = format!("{}_{}", f.name, f.oid);
            let ret = match &f.ret {
                FuncReturn::None => None,
                FuncReturn::Scalar(Type::Unknown) => Some((txt("trigger"), "pg_catalog".to_owned(), "trigger".to_owned())),
                FuncReturn::EventTrigger => Some((txt("event_trigger"), "pg_catalog".to_owned(), "event_trigger".to_owned())),
                FuncReturn::Table(_) => Some((txt("record"), "pg_catalog".to_owned(), "record".to_owned())),
                FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => {
                    Some((txt(data_type(t)), super::information_schema::type_schema(t), t.typname()))
                }
            };
            let catalog = super::information_schema::catalog_name(ctx);
            let routine = !f.procedure;
            s.row(vec![
                ("specific_catalog", catalog.clone()),
                ("specific_schema", name(&f.schema)),
                ("specific_name", name(&specific)),
                ("routine_catalog", catalog.clone()),
                ("routine_schema", name(&f.schema)),
                ("routine_name", name(&f.name)),
                (
                    "routine_type",
                    match f.kind() {
                        'f' => txt("FUNCTION"),
                        'p' => txt("PROCEDURE"),
                        _ => Value::Null,
                    },
                ),
                ("data_type", ret.as_ref().map_or(Value::Null, |r| r.0.clone())),
                ("type_udt_catalog", if ret.is_some() { catalog } else { Value::Null }),
                ("type_udt_schema", ret.as_ref().map_or(Value::Null, |r| name(&r.1))),
                ("type_udt_name", ret.as_ref().map_or(Value::Null, |r| name(&r.2))),
                ("dtd_identifier", if routine { name("0") } else { Value::Null }),
                ("routine_body", txt(if f.language == "sql" { "SQL" } else { "EXTERNAL" })),
                ("routine_definition", if member_of_owner(f) { txt(f.body.clone()) } else { Value::Null }),
                ("external_language", txt(f.language.to_uppercase())),
                ("parameter_style", txt("GENERAL")),
                ("is_deterministic", yes_no(f.volatility == 'i')),
                ("sql_data_access", txt("MODIFIES")),
                ("is_null_call", if routine { yes_no(f.strict) } else { Value::Null }),
                ("schema_level_routine", txt("YES")),
                ("max_dynamic_result_sets", int4(0)),
                ("security_type", txt(if f.security_definer { "DEFINER" } else { "INVOKER" })),
                ("as_locator", txt("NO")),
                ("is_udt_dependent", txt("NO")),
            ])
        })
        .collect())
}

pub(super) fn is_parameters(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(super::information_schema::PARAMETERS);
    let me = crate::roles::current_role(ctx.env);
    let superuser = crate::roles::is_superuser(m.catalog, ctx.env, &me);
    let mut out = Vec::new();
    for f in m.catalog.functions() {
        let specific = format!("{}_{}", f.name, f.oid);
        // Only the owner's roles see the defaults.
        let owned = superuser || m.catalog.roles_of(&me).contains(&crate::roles::owner_of(m.catalog, ctx.env, f.oid));
        for (i, (mode, ty, arg_name)) in all_args(f).into_iter().enumerate() {
            let default = match i32::try_from(i + 1) {
                Ok(n) if owned => function_arg_default(m.catalog, f, n)?,
                _ => None,
            };
            out.push(s.row(vec![
                ("specific_catalog", super::information_schema::catalog_name(ctx)),
                ("specific_schema", name(&f.schema)),
                ("specific_name", name(&specific)),
                ("ordinal_position", int4(i64::try_from(i + 1).unwrap_or(0))),
                (
                    "parameter_mode",
                    txt(match mode {
                        'o' | 't' => "OUT",
                        'b' => "INOUT",
                        _ => "IN",
                    }),
                ),
                ("is_result", txt("NO")),
                ("as_locator", txt("NO")),
                ("parameter_name", if arg_name.is_empty() { Value::Null } else { name(arg_name) }),
                ("data_type", txt(data_type(ty))),
                ("udt_catalog", super::information_schema::catalog_name(ctx)),
                ("udt_schema", name(&super::information_schema::type_schema(ty))),
                ("udt_name", name(&ty.typname())),
                ("dtd_identifier", name(&(i + 1).to_string())),
                ("parameter_default", default.map_or(Value::Null, txt)),
            ]));
        }
    }
    Ok(out)
}

pub(super) fn is_triggers(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(super::information_schema::TRIGGERS);
    let mut out = Vec::new();
    for t in m.catalog.triggers() {
        let Some(rel) = m.catalog.relation_by_oid(t.table) else { continue };
        let func = m.catalog.function_by_oid(t.function).map(|f| f.name.clone()).unwrap_or_default();
        let mut events = Vec::new();
        if t.insert {
            events.push("INSERT");
        }
        if t.delete {
            events.push("DELETE");
        }
        if t.update.is_some() {
            events.push("UPDATE");
        }
        for e in events {
            // action_order: position among the table's triggers for the same event and timing.
            let order = m
                .catalog
                .table_triggers(t.table)
                .iter()
                .filter(|o| o.timing == t.timing && o.for_each_row == t.for_each_row)
                .filter(|o| match e {
                    "INSERT" => o.insert,
                    "DELETE" => o.delete,
                    _ => o.update.is_some(),
                })
                .position(|o| o.oid == t.oid)
                .map_or(1, |p| p + 1);
            out.push(s.row(vec![
                ("trigger_catalog", super::information_schema::catalog_name(ctx)),
                ("trigger_schema", name(rel.schema())),
                ("trigger_name", name(&t.name)),
                ("event_manipulation", txt(e)),
                ("event_object_catalog", super::information_schema::catalog_name(ctx)),
                ("event_object_schema", name(rel.schema())),
                ("event_object_table", name(rel.name())),
                ("action_order", int4(i64::try_from(order).unwrap_or(1))),
                (
                    "action_condition",
                    t.when.as_ref().map_or(Value::Null, |w| {
                        m.catalog
                            .table_by_oid(t.table)
                            .map_or(Value::Null, |table| crate::deparse::deparse_trigger_when(m.catalog, table, w).map_or(Value::Null, txt))
                    }),
                ),
                ("action_statement", txt(format!("EXECUTE FUNCTION {func}()"))),
                ("action_orientation", txt(if t.for_each_row { "ROW" } else { "STATEMENT" })),
                ("action_timing", txt(timing_text(t.timing))),
            ]));
        }
    }
    Ok(out)
}
