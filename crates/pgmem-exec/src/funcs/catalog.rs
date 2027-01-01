//! System information and catalog functions: `format_type`, `pg_get_*def`, `obj_description`,
//! `to_regclass`, privilege checks (always granted: pgmem sessions are superusers), and the
//! relation-size functions.

use super::{Resolved, lenient, resolved, strict};
use crate::catalog_views::{CLASS_CLASS_OID, CONSTRAINT_CLASS_OID, Model, NAMESPACE_CLASS_OID, constraint_def, index_def};
use crate::eval::EvalCtx;
use crate::funcs::string::{quote_ident, quote_literal};
use pgmem_types::datetime::IntervalRange;
use pgmem_types::{RegKind, SqlError, SqlResult, Type, Value, code};

fn oid_arg(v: &Value) -> Option<u32> {
    match v {
        Value::Oid(o) | Value::Reg(_, o, _) => Some(*o),
        other => other.as_i64().and_then(|n| u32::try_from(n).ok()),
    }
}

fn text_arg(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// `format_type(type_oid, typmod)`: the SQL spelling of a type with its modifier.
pub fn format_type(type_oid: u32, typmod: i32, catalog: &pgmem_catalog::Catalog) -> Option<String> {
    let Some(ty) = Type::from_oid(type_oid) else {
        // A table's row type is named after the table.
        if let Some(t) = catalog.tables().find(|t| crate::catalog_views::rowtype_oid_of(t.oid) == type_oid) {
            return Some(quote_ident(&t.name));
        }
        // Other builtin types (pseudo-types such as "any" or anyelement, tsvector, ...).
        return crate::catalog_views::builtin_type_name(|o, _| o == type_oid).map(|(_, _, f)| f.to_owned());
    };
    let (elem, array) = match &ty {
        Type::Array(e) => ((**e).clone(), "[]"),
        other => (other.clone(), ""),
    };
    Some(format!("{}{array}", with_typmod(&elem, typmod)))
}

/// The name of a type that is not an array, with its modifier (none when negative).
pub(crate) fn with_typmod(ty: &Type, typmod: i32) -> String {
    if typmod < 0 {
        return ty.name();
    }
    match ty {
        Type::Varchar => format!("character varying({})", typmod - 4),
        Type::Bpchar => format!("character({})", typmod - 4),
        Type::Numeric => {
            let (p, s) = crate::cast::numeric_typmod_parts(typmod);
            format!("numeric({p},{s})")
        }
        Type::Timestamp => format!("timestamp({typmod}) without time zone"),
        Type::Timestamptz => format!("timestamp({typmod}) with time zone"),
        Type::Time => format!("time({typmod}) without time zone"),
        Type::TimeTz => format!("time({typmod}) with time zone"),
        Type::Interval => interval_name(typmod),
        Type::Bit | Type::VarBit => format!("{}({typmod})", ty.name()),
        other => other.name(),
    }
}

/// `interval day to second(2)` (`intervaltypmodout`).
fn interval_name(typmod: i32) -> String {
    let (fields, precision) = IntervalRange::of_typmod(typmod);
    let fields = match fields.name() {
        name if name.is_empty() => name,
        name => format!(" {name}"),
    };
    if precision == IntervalRange::FULL_PRECISION { format!("interval{fields}") } else { format!("interval{fields}({precision})") }
}

fn format_type_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let typmod = a.get(1).and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok()).unwrap_or(-1);
    Ok(Value::Text(format_type(o, typmod, ctx.txn.catalog()).unwrap_or_else(|| "???".to_owned())))
}

fn model<'a>(ctx: &'a EvalCtx) -> Model<'a> {
    Model::new(ctx.txn.catalog(), ctx.env)
}

/// The OUT parameters of a builtin that returns one record. The binder gives its calls a record
/// type with these fields, whose OID the implementation gets after the declared arguments.
pub fn record_fields(name: &str) -> Option<Vec<(&'static str, Type)>> {
    let names = || Type::array_of(Type::Text);
    match name {
        "pg_identify_object" => Some(["type", "schema", "name", "identity"].map(|n| (n, Type::Text)).to_vec()),
        "pg_identify_object_as_address" => Some(vec![("type", Type::Text), ("object_names", names()), ("object_args", names())]),
        _ => None,
    }
}

/// The functions of an object address (classid, objid, objsubid): `pg_describe_object`, and
/// `pg_identify_object` / `pg_identify_object_as_address`, which return [`record_fields`].
fn address_function(name: &str) -> SqlResult<Option<Resolved>> {
    let (f, ret) = match name {
        "pg_describe_object" => (strict("pg_describe_object", crate::catalog_views::describe_object_fn), Type::Text),
        "pg_identify_object" => (strict("pg_identify_object", crate::catalog_views::identify_object_fn), Type::Record),
        _ => (strict("pg_identify_object_as_address", crate::catalog_views::identify_object_as_address_fn), Type::Record),
    };
    resolved(f, vec![Type::Oid, Type::Oid, Type::Int4], ret)
}

/// `pg_get_ruledef` / `pg_get_viewdef`.
fn query_text_function(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    let n = args.len();
    if !matches!(n, 1 | 2) {
        return Ok(None);
    }
    let by_name = args[0] == Type::Unknown || args[0].is_string();
    let (f, first) = match name {
        "pg_get_ruledef" => (strict("pg_get_ruledef", ruledef_fn), Type::Oid),
        _ => (strict("pg_get_viewdef", viewdef_fn), if by_name { Type::Text } else { Type::Oid }),
    };
    resolved(f, [first, Type::Bool][..n].to_vec(), Type::Text)
}

/// `pg_get_function_*` / `pg_get_functiondef` / `pg_get_triggerdef`.
fn routine_text_function(name: &str, n: usize) -> SqlResult<Option<Resolved>> {
    use Type::{Bool, Oid, Text};
    match name {
        "pg_get_triggerdef" if n == 1 || n == 2 => resolved(
            strict("pg_get_triggerdef", |a, c| {
                let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
                let cat = c.txn.catalog();
                crate::deparse::checked(|| {
                    cat.triggers().find(|t| t.oid == o).map_or(Value::Null, |t| {
                        let pretty = a.get(1).and_then(Value::as_bool) == Some(true);
                        Value::Text(crate::catalog_views::routines::trigger_def(cat, t, pretty))
                    })
                })
            }),
            [Oid, Bool][..n].to_vec(),
            Text,
        ),
        "pg_get_triggerdef" => Ok(None),
        "pg_get_function_arg_default" if n == 2 => resolved(
            strict("pg_get_function_arg_default", |a, c| {
                let cat = c.txn.catalog();
                let (Some(o), Value::Int4(nth)) = (oid_arg(&a[0]), &a[1]) else { return Ok(Value::Null) };
                if let Some(p) = crate::catalog_views::builtin_proc(o) {
                    return Ok(crate::catalog_views::routines::builtin_arg_default(p, *nth).map_or(Value::Null, Value::Text));
                }
                let Some(f) = cat.function_by_oid(o) else { return Ok(Value::Null) };
                Ok(crate::catalog_views::routines::function_arg_default(cat, f, *nth)?.map_or(Value::Null, Value::Text))
            }),
            vec![Oid, Type::Int4],
            Text,
        ),
        "pg_get_function_arg_default" => Ok(None),
        _ if n != 1 => Ok(None),
        _ => {
            let f = match name {
                "pg_get_function_arguments" => strict("pg_get_function_arguments", |a, c| function_text(a, c, FnText::Arguments)),
                "pg_get_function_identity_arguments" => {
                    strict("pg_get_function_identity_arguments", |a, c| function_text(a, c, FnText::Identity))
                }
                "pg_get_function_result" => strict("pg_get_function_result", |a, c| function_text(a, c, FnText::Result)),
                "pg_get_function_sqlbody" => strict("pg_get_function_sqlbody", |a, c| function_text(a, c, FnText::SqlBody)),
                _ => strict("pg_get_functiondef", |a, c| function_text(a, c, FnText::Definition)),
            };
            resolved(f, vec![Oid], Text)
        }
    }
}

/// Whether `name` is one of the implemented privilege functions called with a supported
/// argument count (otherwise it falls through to the generic always-true arm).
fn privilege_arity(name: &str, n: usize) -> bool {
    match name {
        "has_table_privilege"
        | "has_schema_privilege"
        | "has_sequence_privilege"
        | "has_function_privilege"
        | "has_type_privilege"
        | "has_parameter_privilege"
        | "pg_has_role" => n == 2 || n == 3,
        "has_column_privilege" => n == 3 || n == 4,
        "has_any_column_privilege" => n == 2 || n == 3,
        _ => false,
    }
}

fn privilege_function(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    let targets = args.iter().map(|t| if *t == Type::Unknown { Type::Text } else { t.clone() }).collect();
    let f = match name {
        "has_table_privilege" => strict("has_table_privilege", |a, c| privilege_check(a, c, PrivKind::Table)),
        "has_sequence_privilege" => strict("has_sequence_privilege", |a, c| privilege_check(a, c, PrivKind::Sequence)),
        "has_schema_privilege" => strict("has_schema_privilege", |a, c| privilege_check(a, c, PrivKind::Schema)),
        "has_function_privilege" => strict("has_function_privilege", |a, c| privilege_check(a, c, PrivKind::Function)),
        "has_type_privilege" => strict("has_type_privilege", |a, c| privilege_check(a, c, PrivKind::Type)),
        "has_parameter_privilege" => strict("has_parameter_privilege", |a, c| privilege_check(a, c, PrivKind::Parameter)),
        "has_column_privilege" => strict("has_column_privilege", |a, c| column_privilege_check(a, c, false)),
        "has_any_column_privilege" => strict("has_any_column_privilege", |a, c| column_privilege_check(a, c, true)),
        _ => strict("pg_has_role", |a, c| privilege_check(a, c, PrivKind::Role)),
    };
    resolved(f, targets, Type::Bool)
}

/// `has_column_privilege([user,] table, column, privileges)` (the column by name or attnum)
/// and `has_any_column_privilege([user,] table, privileges)`: the table-level privilege, else
/// one on the column (on any column). NULL for a table OID or an attnum that does not exist.
fn column_privilege_check(a: &[Value], ctx: &EvalCtx, any: bool) -> SqlResult<Value> {
    let fixed = if any { 2 } else { 3 };
    let (user, rest) = match a.len() {
        n if n == fixed => (crate::roles::current_role(ctx.env), a),
        n if n == fixed + 1 => (role_arg(&a[0], ctx)?, &a[1..]),
        _ => return Ok(Value::Null),
    };
    let cat = ctx.txn.catalog();
    let (object, privs) = (&rest[0], &rest[rest.len() - 1]);
    let raw: Vec<String> = text_arg(privs).split(',').map(|w| w.trim().to_owned()).collect();
    // (letter, WITH GRANT OPTION)
    let mut letters = Vec::new();
    for w in &raw {
        let word = w.to_lowercase();
        let bare = word.trim_end_matches(" with grant option").trim();
        let letter = match bare {
            "select" => 'r',
            "insert" => 'a',
            "update" => 'w',
            "references" => 'x',
            _ => return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized privilege type: \"{w}\""))),
        };
        letters.push((letter, bare.len() < word.trim().len()));
    }
    let holds = |object: &pgmem_catalog::GrantObject, (p, grant): (char, bool)| {
        if grant {
            crate::roles::has_grant_option(cat, ctx.env, &user, object, p)
        } else {
            crate::roles::has_privilege(cat, ctx.env, &user, object, p)
        }
    };
    let rel = match object {
        Value::Text(t) => match crate::reg::relation_from_text(t, cat)? {
            Some(r) => r,
            None if crate::catalog_views::system_relation(None, &crate::funcs::misc::parse_qualified(t)).is_some() => {
                return Ok(Value::Bool(letters.iter().all(|(c, _)| *c == 'r')));
            }
            None => return Err(SqlError::undefined_table(t)),
        },
        other => match cat.relation_by_oid(oid_arg(other).unwrap_or(0)) {
            Some(r) => r,
            None => {
                let system = crate::catalog_views::system_relation_by_oid(oid_arg(other).unwrap_or(0)).is_some();
                return Ok(if system { Value::Bool(letters.iter().all(|(c, _)| *c == 'r')) } else { Value::Null });
            }
        },
    };
    let rel_oid = rel.oid();
    if any {
        let columns = crate::roles::relation_columns(cat, rel_oid);
        let any_column = |l: (char, bool)| {
            holds(&pgmem_catalog::GrantObject::Relation(rel_oid), l)
                || columns.iter().any(|(a, _)| holds(&pgmem_catalog::GrantObject::Column(rel_oid, *a), l))
        };
        return Ok(Value::Bool(letters.iter().any(|&l| any_column(l))));
    }
    let columns = crate::roles::relation_columns(cat, rel_oid);
    let attnum = match &rest[1] {
        Value::Text(n) => match columns.iter().find(|(_, c)| c == n) {
            Some((a, _)) => *a,
            None => {
                return Err(SqlError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" of relation \"{}\" does not exist", rel.name())));
            }
        },
        other => match other.as_i64().and_then(|n| i16::try_from(n).ok()).filter(|n| columns.iter().any(|(a, _)| a == n)) {
            Some(a) => a,
            None => return Ok(Value::Null),
        },
    };
    let object = pgmem_catalog::GrantObject::Column(rel_oid, attnum);
    Ok(Value::Bool(letters.iter().any(|&l| holds(&object, l))))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrivKind {
    Table,
    Sequence,
    Schema,
    Role,
    Function,
    Type,
    Parameter,
}

/// A role argument: a name, or an OID of the session user / a created role.
fn role_arg(v: &Value, ctx: &EvalCtx) -> SqlResult<String> {
    let cat = ctx.txn.catalog();
    if let Some(o) = oid_arg(v).filter(|_| !matches!(v, Value::Text(_))) {
        if o == 10 {
            return Ok(ctx.env.user.clone());
        }
        return cat
            .roles()
            .find(|r| r.oid == o)
            .map(|r| r.name.clone())
            .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("role with OID {o} does not exist")));
    }
    let name = text_arg(v).to_owned();
    if !crate::roles::role_exists(cat, ctx.env, &name) && name != "public" {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist")));
    }
    Ok(name)
}

/// `has_table_privilege([user,] table, 'SELECT, INSERT [WITH GRANT OPTION]')` and its
/// schema / sequence / role siblings: true if any listed privilege is held.
fn privilege_check(a: &[Value], ctx: &EvalCtx, kind: PrivKind) -> SqlResult<Value> {
    let (user, object, privs) = match a {
        [o, p] => (crate::roles::current_role(ctx.env), o, p),
        [u, o, p] => (role_arg(u, ctx)?, o, p),
        _ => return Ok(Value::Null),
    };
    let cat = ctx.txn.catalog();
    let raw: Vec<String> = text_arg(privs).split(',').map(|w| w.trim().to_owned()).collect();
    let words: Vec<String> = raw
        .iter()
        .map(|w| w.to_lowercase().trim_end_matches(" with grant option").trim_end_matches(" with admin option").trim().to_owned())
        .collect();
    let unrecognized = |i: usize| SqlError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized privilege type: \"{}\"", raw[i]));
    if kind == PrivKind::Role {
        let role = role_arg(object, ctx)?;
        for (i, w) in words.iter().enumerate() {
            if !matches!(w.as_str(), "member" | "usage" | "set") {
                return Err(unrecognized(i));
            }
        }
        let member = crate::roles::is_superuser(cat, ctx.env, &user) || cat.roles_of(&user).contains(&role);
        return Ok(Value::Bool(member));
    }
    let (object, valid) = match kind {
        PrivKind::Schema => {
            let s = text_arg(object).to_owned();
            let s = match oid_arg(object).filter(|_| !matches!(object, Value::Text(_))) {
                Some(o) => cat.schema_by_oid(o).map(|sc| sc.name.clone()).unwrap_or(s),
                None => s,
            };
            if cat.schema(&s).is_none() && !pgmem_catalog::is_system_schema(&s) {
                return Err(pgmem_catalog::undefined_schema(&s));
            }
            (pgmem_catalog::GrantObject::Schema(s), "usage create")
        }
        PrivKind::Function => {
            // A function by `name(types)` (42883 when there is none) or OID (NULL when unknown).
            let oid = match object {
                Value::Text(t) => match crate::reg::to_reg(Value::Text(t.clone()), RegKind::Procedure, cat, &ctx.env.user)? {
                    Value::Reg(_, o, _) => o,
                    _ => 0,
                },
                other => {
                    let o = oid_arg(other).unwrap_or(0);
                    if cat.function_by_oid(o).is_none() && crate::catalog_views::builtin_proc(o).is_none() {
                        return Ok(Value::Null);
                    }
                    o
                }
            };
            (pgmem_catalog::GrantObject::Function(oid), "execute")
        }
        PrivKind::Parameter => (pgmem_catalog::GrantObject::Parameter(text_arg(object).to_lowercase()), "set,alter system"),
        PrivKind::Type => {
            // A type by name (42704 when there is none) or OID (NULL when unknown); an array
            // type has its element type's privileges.
            let oid = match object {
                Value::Text(t) => oid_arg(&crate::reg::to_reg(Value::Text(t.clone()), RegKind::Type, cat, &ctx.env.user)?).unwrap_or(0),
                other => oid_arg(other).unwrap_or(0),
            };
            match Type::from_oid(oid) {
                Some(Type::Array(e)) => (pgmem_catalog::GrantObject::Type(e.oid()), "usage"),
                Some(_) => (pgmem_catalog::GrantObject::Type(oid), "usage"),
                None if crate::catalog_views::builtin_type_name(|o, _| o == oid).is_some() => {
                    (pgmem_catalog::GrantObject::Type(oid), "usage")
                }
                None => return Ok(Value::Null),
            }
        }
        _ => {
            let rel = match object {
                Value::Text(t) => crate::reg::relation_from_text(t, cat)?,
                other => cat.relation_by_oid(oid_arg(other).unwrap_or(0)),
            };
            let Some(rel) = rel else {
                // System catalogs are readable by everyone.
                let system = match object {
                    Value::Text(t) => crate::catalog_views::system_relation(None, &crate::funcs::misc::parse_qualified(t)).is_some(),
                    other => crate::catalog_views::system_relation_by_oid(oid_arg(other).unwrap_or(0)).is_some(),
                };
                if system {
                    return Ok(Value::Bool(words.iter().all(|w| w == "select")));
                }
                return Err(match object {
                    Value::Text(t) => SqlError::undefined_table(t),
                    other => {
                        SqlError::new(code::UNDEFINED_TABLE, format!("relation with OID {} does not exist", oid_arg(other).unwrap_or(0)))
                    }
                });
            };
            let valid = if kind == PrivKind::Sequence {
                "usage select update"
            } else {
                "select insert update delete truncate references trigger maintain"
            };
            (pgmem_catalog::GrantObject::Relation(rel.oid()), valid)
        }
    };
    let mut held = false;
    for (i, w) in words.iter().enumerate() {
        if !valid.split(if kind == PrivKind::Parameter { ',' } else { ' ' }).any(|v| v == w) {
            return Err(unrecognized(i));
        }
        let letter = match w.as_str() {
            "select" => 'r',
            "insert" => 'a',
            "update" => 'w',
            "delete" => 'd',
            "truncate" => 'D',
            "references" => 'x',
            "trigger" => 't',
            "maintain" => 'm',
            "usage" => 'U',
            "execute" => 'X',
            "set" => 's',
            "alter system" => 'A',
            _ => 'C',
        };
        held |= crate::roles::has_privilege(cat, ctx.env, &user, &object, letter);
    }
    Ok(Value::Bool(held))
}

#[derive(Clone, Copy)]
enum FnText {
    Arguments,
    Identity,
    Result,
    Definition,
    SqlBody,
}

/// `pg_get_function_arguments` and friends (NULL for unknown OIDs, and for the definition of a
/// builtin function).
fn function_text(a: &[Value], ctx: &EvalCtx, what: FnText) -> SqlResult<Value> {
    use crate::catalog_views::routines::{builtin_arguments, builtin_result, function_arguments, function_result};
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let cat = ctx.txn.catalog();
    if let Some(p) = crate::catalog_views::builtin_proc(o) {
        return Ok(match what {
            FnText::Arguments => Value::Text(builtin_arguments(cat, p, true)),
            FnText::Identity => Value::Text(builtin_arguments(cat, p, false)),
            FnText::Result => Value::Text(builtin_result(cat, p)),
            FnText::Definition if p.is_aggregate() => {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is an aggregate function", p.name)));
            }
            FnText::Definition => Value::Null,
            FnText::SqlBody => p.sql_body().map_or(Value::Null, Value::Text),
        });
    }
    let Some(f) = cat.function_by_oid(o) else { return Ok(Value::Null) };
    Ok(match what {
        FnText::Arguments => Value::Text(function_arguments(cat, f, true)),
        FnText::Identity => Value::Text(function_arguments(cat, f, false)),
        FnText::Result => function_result(f).map_or(Value::Null, Value::Text),
        FnText::Definition if f.aggregate.is_some() => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is an aggregate function", f.name)));
        }
        FnText::Definition => {
            let kind = if f.procedure { "PROCEDURE" } else { "FUNCTION" };
            let mut s = format!(
                "CREATE OR REPLACE {kind} {}.{}({})\n",
                quote_ident(&f.schema),
                quote_ident(&f.name),
                function_arguments(cat, f, true)
            );
            if let Some(r) = function_result(f) {
                s.push_str(&format!(" RETURNS {r}\n"));
            }
            s.push_str(&format!(" LANGUAGE {}\n", f.language));
            let mut attrs = String::new();
            match f.volatility {
                'i' => attrs.push_str(" IMMUTABLE"),
                's' => attrs.push_str(" STABLE"),
                _ => {}
            }
            match f.parallel {
                's' => attrs.push_str(" PARALLEL SAFE"),
                'r' => attrs.push_str(" PARALLEL RESTRICTED"),
                _ => {}
            }
            if f.strict {
                attrs.push_str(" STRICT");
            }
            if f.security_definer {
                attrs.push_str(" SECURITY DEFINER");
            }
            if f.leakproof {
                attrs.push_str(" LEAKPROOF");
            }
            let default_cost = if f.language == pgmem_catalog::INTERNAL_LANGUAGE { 1.0 } else { 100.0 };
            if f.cost != default_cost {
                attrs.push_str(&format!(" COST {}", format_g(f.cost)));
            }
            if f.rows > 0.0 && f.rows != 1000.0 {
                attrs.push_str(&format!(" ROWS {}", format_g(f.rows)));
            }
            if !attrs.is_empty() {
                s.push_str(&attrs);
                s.push('\n');
            }
            for entry in &f.config {
                let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
                let shown = if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "search_path"
                        | "temp_tablespaces"
                        | "session_preload_libraries"
                        | "shared_preload_libraries"
                        | "local_preload_libraries"
                ) {
                    crate::functions::split_guc_list(value).iter().map(|v| quote_literal(v)).collect::<Vec<_>>().join(", ")
                } else {
                    quote_literal(value)
                };
                s.push_str(&format!(" SET {} TO {shown}\n", quote_ident(name)));
            }
            if let Some(body) = &f.sql_body {
                s.push_str(&format!("{}\n", crate::deparse::deparse_sql_body(cat, f, body)?));
            } else {
                let dq = if f.procedure { "$procedure$" } else { "$function$" };
                s.push_str(&format!("AS {dq}{}{dq}\n", f.body));
            }
            Value::Text(s)
        }
        FnText::SqlBody => match &f.sql_body {
            Some(body) => Value::Text(crate::deparse::deparse_sql_body(cat, f, body)?),
            None => Value::Null,
        },
    })
}

/// C's `%g`: six significant digits, no trailing zeros, exponent form past 1e6.
fn format_g(v: f64) -> String {
    if v != 0.0 && !(1e-4..1e6).contains(&v.abs()) {
        let e = format!("{v:.5e}");
        let (m, exp) = e.split_once('e').unwrap_or((&e, "0"));
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        let exp: i32 = exp.parse().unwrap_or(0);
        return format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let digits = 5 - v.abs().log10().floor().max(-4.0) as i32;
    let t = format!("{v:.*}", digits.max(0) as usize);
    if t.contains('.') { t.trim_end_matches('0').trim_end_matches('.').to_owned() } else { t }
}

fn constraintdef_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    crate::deparse::guarded(|| constraintdef(a, ctx))
}

fn constraintdef(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let m = model(ctx);
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let pretty = a.get(1).and_then(Value::as_bool) == Some(true);
    if let Some(c) = m.constraint_by_oid(o) {
        return Ok(Value::Text(crate::deparse::with_pretty(pretty, || constraint_def(&m, &c))));
    }
    // A constraint trigger: ruleutils prints just `TRIGGER` and its timing.
    if let Some(t) = m.catalog.triggers().find(|t| t.constraint == o) {
        let mut def = "TRIGGER".to_owned();
        if t.deferrable {
            def.push_str(" DEFERRABLE");
        }
        if t.initially_deferred {
            def.push_str(" INITIALLY DEFERRED");
        }
        return Ok(Value::Text(def));
    }
    // A domain CHECK, deparsed in pretty mode when asked (psql's \\dD).
    let def = crate::deparse::with_pretty(pretty, || {
        m.catalog.types().flat_map(|t| crate::catalog_views::domain_constraints(m.catalog, t)).find(|c| c.oid == o).map(|c| c.def())
    });
    Ok(def.map_or(Value::Null, Value::Text))
}

/// `pg_get_expr`: pgmem stores the deparsed expression as the node tree, so printing it is the
/// identity except in pretty mode. `pg_attrdef.adbin` also has the number of its column, and
/// `pg_proc.proargdefaults` the OID of its function.
fn get_expr_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    if let Value::Text(tree) = &a[0]
        && let Some((attnum, text)) = crate::deparse::parse_column_expr_tree(tree)
    {
        if a.get(2).and_then(Value::as_bool) == Some(true) {
            let m = model(ctx);
            if let Some(t) = oid_arg(&a[1]).and_then(|o| m.catalog.table_by_oid(o))
                && let Some(pretty) = crate::deparse::pretty_column_expr(m.catalog, t, attnum)?
            {
                return Ok(Value::Text(pretty));
            }
        }
        return Ok(Value::Text(text.to_owned()));
    }
    if let Value::Text(tree) = &a[0]
        && let Some((function, text)) = crate::deparse::parse_argument_defaults_tree(tree)
    {
        let catalog = ctx.txn.catalog();
        if a.get(2).and_then(Value::as_bool) == Some(true)
            && let Some(f) = catalog.function_by_oid(function)
            && let Some(pretty) = crate::deparse::with_pretty(true, || crate::deparse::deparse_argument_defaults(catalog, f))?
        {
            return Ok(Value::Text(pretty));
        }
        return Ok(Value::Text(text.to_owned()));
    }
    if let (Value::Text(text), Some(true)) = (&a[0], a.get(2).and_then(Value::as_bool)) {
        let m = model(ctx);
        if let Some(t) = oid_arg(&a[1]).and_then(|o| m.catalog.table_by_oid(o))
            && let Some(pretty) = crate::deparse::pretty_expr(m.catalog, t, text)?
        {
            return Ok(Value::Text(pretty));
        }
    }
    Ok(a[0].clone())
}

/// `pg_get_indexdef`: 54001 when a key expression is too deep to deparse.
fn indexdef_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    crate::deparse::guarded(|| indexdef(a, ctx))
}

fn indexdef(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let m = model(ctx);
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let Some((t, idx)) = m.indexes().into_iter().find(|(_, i)| i.oid == o) else { return Ok(Value::Null) };
    let column = a.get(1).and_then(Value::as_i64).unwrap_or(0);
    let pretty = a.get(2).and_then(Value::as_bool) == Some(true);
    if column != 0 {
        // Just the key expression of one column.
        let column = usize::try_from(column).unwrap_or(usize::MAX);
        let key = crate::deparse::with_pretty(pretty, || crate::deparse::deparse_index_column(m.catalog, t, idx, column));
        return Ok(Value::Text(key.unwrap_or_default()));
    }
    let def = crate::deparse::with_pretty(pretty, || index_def(&m, t, idx));
    // Pretty mode prints the table name alone when it is visible.
    let pretty_def = || -> Option<String> {
        let start = def.find(" ON ")? + 4;
        let end = start + def[start..].find(" USING ")?;
        let parts = crate::reg::parse_qualified(&def[start..end]).ok()?;
        let [schema, name] = parts.as_slice() else { return None };
        crate::reg::relation_visible(m.catalog, schema, name).then(|| format!("{}{}{}", &def[..start], quote_ident(name), &def[end..]))
    };
    Ok(Value::Text(if pretty { pretty_def().unwrap_or(def) } else { def }))
}

/// A view's or materialized view's definition, for `pg_get_viewdef`; other relations have none.
/// The query is borrowed, not cloned: cloning a deep query recurses as deeply as it nests.
fn view_definition(catalog: &pgmem_catalog::Catalog, rel: &pgmem_catalog::Relation) -> Option<SqlResult<String>> {
    match rel {
        pgmem_catalog::Relation::View(v) => Some(crate::deparse::deparse_view(catalog, v)),
        pgmem_catalog::Relation::Table(t) => crate::deparse::deparse_matview(catalog, t),
        _ => None,
    }
}

fn ruledef_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let pretty = a.get(1).and_then(Value::as_bool) == Some(true);
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    // It finds the rule with a query, which reads the snapshot.
    let (catalog, seen) = (ctx.txn.catalog(), ctx.txn.catalog_rows());
    if !std::ptr::eq(catalog, seen) && crate::catalog_views::ruledef(seen, o, pretty)?.is_none() {
        return Ok(Value::Null);
    }
    Ok(crate::catalog_views::ruledef(catalog, o, pretty)?.map_or(Value::Null, Value::Text))
}

fn viewdef_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let catalog = ctx.txn.catalog();
    let pretty = a.get(1).and_then(Value::as_bool) == Some(true);
    // It finds the definition with a query, which reads the snapshot.
    let view_definition = |catalog: &_, rel: &pgmem_catalog::Relation| {
        ctx.txn.catalog_rows().relation_by_oid(rel.oid()).and_then(|_| view_definition(catalog, rel))
    };
    let view = match &a[0] {
        Value::Text(s) => match crate::reg::relation_from_text(s, catalog)? {
            Some(rel) => crate::deparse::with_pretty(pretty, || view_definition(catalog, &rel)),
            None => {
                let (schema, name) = s.rsplit_once('.').map_or((None, s.as_str()), |(sc, n)| (Some(sc), n));
                if let Some(d) = crate::catalog_views::system_relation(schema, name) {
                    return Ok(crate::catalog_views::system_viewdef(d.oid, pretty).map_or(Value::Null, Value::Text));
                }
                return Err(SqlError::undefined_table(s));
            }
        },
        other => match oid_arg(other) {
            Some(o) if crate::catalog_views::system_relation_by_oid(o).is_some() => {
                return Ok(crate::catalog_views::system_viewdef(o, pretty).map_or(Value::Null, Value::Text));
            }
            Some(o) => catalog.relation_by_oid(o).and_then(|rel| crate::deparse::with_pretty(pretty, || view_definition(catalog, &rel))),
            None => None,
        },
    };
    view.map_or(Ok(Value::Null), |text| text.map(Value::Text))
}

/// `pg_get_serial_sequence('table', 'column')`: the sequence a serial or identity column
/// draws from, schema-qualified.
fn serial_sequence_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let catalog = ctx.txn.catalog();
    let table = match crate::reg::relation_from_text(text_arg(&a[0]), catalog)? {
        Some(pgmem_catalog::Relation::Table(t)) => t,
        _ => return Err(SqlError::undefined_table(text_arg(&a[0]))),
    };
    let column = text_arg(&a[1]);
    if table.column(column).is_none() {
        return Err(SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", table.name)));
    }
    let seq = catalog.owned_sequences(&table).find(|s| s.owned_by.as_ref().is_some_and(|(_, c)| c == column));
    Ok(seq.map_or(Value::Null, |s| Value::Text(format!("{}.{}", quote_ident(&s.schema), quote_ident(&s.name)))))
}

/// The `classoid` a catalog name in `obj_description(oid, 'pg_class')` stands for.
fn catalog_class(name: &str) -> Option<u32> {
    Some(match name {
        "pg_class" => CLASS_CLASS_OID,
        "pg_constraint" => CONSTRAINT_CLASS_OID,
        "pg_namespace" => NAMESPACE_CLASS_OID,
        _ => return crate::catalog_views::system_relation(None, name).map(|d| d.oid),
    })
}

fn obj_description_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let catalog = ctx.txn.catalog();
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let text = match a.get(1) {
        Some(class) => catalog_class(text_arg(class)).and_then(|c| catalog.comment(c, o, 0)),
        None => catalog.comments().find(|((_, obj, sub), _)| *obj == o && *sub == 0).map(|(_, t)| t.as_str()),
    };
    Ok(text.map_or(Value::Null, |t| Value::Text(t.to_owned())))
}

fn col_description_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let (Some(o), Some(n)) = (oid_arg(&a[0]), a[1].as_i64()) else { return Ok(Value::Null) };
    let sub = i32::try_from(n).unwrap_or(-1);
    Ok(ctx.txn.catalog().comment(CLASS_CLASS_OID, o, sub).map_or(Value::Null, |t| Value::Text(t.to_owned())))
}

fn userbyid_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let bootstrap = (o == 10).then(|| ctx.env.user.clone());
    let name = crate::acl::role_by_oid(ctx, o).or(bootstrap).unwrap_or_else(|| format!("unknown (OID={o})"));
    Ok(Value::Text(name))
}

fn to_reg_fn(kind: RegKind) -> crate::plan::ScalarFn {
    macro_rules! by_name {
        ($($kind:ident),*) => {
            match kind {
                $(RegKind::$kind => |a, ctx| {
                    crate::reg::to_reg_or_null(a[0].clone(), RegKind::$kind, ctx.txn.catalog(), &ctx.env.user)
                },)*
            }
        };
    }
    by_name!(Class, Type, Namespace, Role, Proc, Procedure, Oper, Operator, Collation, Config, Dictionary)
}

/// Relation sizes: pgmem keeps no pages, so tables report one 8 kB page once they have rows.
fn relation_size_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let size = match ctx.txn.catalog().relation_by_oid(o) {
        Some(pgmem_catalog::Relation::Table(t)) if !ctx.txn.scan(t.oid).is_empty() => 8192,
        Some(_) => 0,
        None => return Ok(Value::Null),
    };
    Ok(Value::Int8(size))
}

fn always_true(_: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(true))
}

fn always_false(_: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(false))
}

/// Partitioning, publication and statistics-object functions psql's \\d uses.
fn partition_function(name: &str, n: usize) -> SqlResult<Option<Resolved>> {
    match name {
        "pg_get_partkeydef" if n == 1 => resolved(
            strict("pg_get_partkeydef", |a, c| {
                let catalog = c.txn.catalog();
                let t = oid_arg(&a[0]).and_then(|o| catalog.table_by_oid(o));
                crate::deparse::checked(|| t.and_then(|t| crate::partition::key_definition(catalog, t)).map_or(Value::Null, Value::Text))
            }),
            vec![Type::Oid],
            Type::Text,
        ),
        // Tables (not partitioned ones, temporary or system relations) can be published.
        "pg_relation_is_publishable" if n == 1 => resolved(
            strict("pg_relation_is_publishable", |a, c| {
                let catalog = c.txn.catalog();
                let t = oid_arg(&a[0]).and_then(|o| catalog.table_by_oid(o));
                Ok(Value::Bool(t.is_some_and(|t| t.matview.is_none() && !t.schema.starts_with("pg_temp_"))))
            }),
            vec![Type::Reg(RegKind::Class)],
            Type::Bool,
        ),
        "pg_get_statisticsobjdef" if n == 1 => resolved(
            strict("pg_get_statisticsobjdef", |a, c| {
                crate::deparse::checked(|| {
                    oid_arg(&a[0]).and_then(|o| crate::statistics::definition(c.txn.catalog(), o)).map_or(Value::Null, Value::Text)
                })
            }),
            vec![Type::Oid],
            Type::Text,
        ),
        "pg_get_statisticsobjdef_columns" if n == 1 => resolved(
            strict("pg_get_statisticsobjdef_columns", |a, c| {
                Ok(oid_arg(&a[0]).and_then(|o| crate::statistics::columns_text(c.txn.catalog(), o)).map_or(Value::Null, Value::Text))
            }),
            vec![Type::Oid],
            Type::Text,
        ),
        "pg_get_statisticsobjdef_expressions" if n == 1 => resolved(
            strict("pg_get_statisticsobjdef_expressions", |a, c| {
                crate::deparse::checked(|| {
                    oid_arg(&a[0])
                        .and_then(|o| crate::statistics::expressions(c.txn.catalog(), o))
                        .map_or(Value::Null, |v| Value::Array(v.into_iter().map(Value::Text).collect()))
                })
            }),
            vec![Type::Oid],
            Type::Array(Box::new(Type::Text)),
        ),
        "pg_partition_root" if n == 1 => {
            resolved(strict("pg_partition_root", crate::partition::root_fn), vec![Type::Reg(RegKind::Class)], Type::Reg(RegKind::Class))
        }
        _ => Ok(None),
    }
}

fn table_or_rls_fn(name: &str) -> SqlResult<Option<Resolved>> {
    if name == "row_security_active" { row_security_active_fn() } else { table_is_visible_fn() }
}

fn table_is_visible_fn() -> SqlResult<Option<Resolved>> {
    resolved(
        strict("pg_table_is_visible", |a, c| {
            let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
            let cat = c.txn.catalog();
            Ok(match (cat.relation_by_oid(o), cat.composite_by_relid(o)) {
                (Some(r), _) => Value::Bool(crate::reg::relation_visible(cat, r.schema(), r.name())),
                (None, Some(t)) => Value::Bool(crate::reg::relation_visible(cat, &t.schema, &t.name)),
                (None, None) => Value::Null,
            })
        }),
        vec![Type::Oid],
        Type::Bool,
    )
}

/// `pg_type_is_visible`: whether the search path finds the type by its bare name. NULL when no
/// type has the OID.
fn type_is_visible(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let cat = c.txn.catalog();
    if let Some(t) = cat.type_by_oid(o) {
        return Ok(Value::Bool(pgmem_types::usertype::lookup(t.oid).is_some_and(|t| pgmem_types::usertype::type_visible(&t))));
    }
    // A table's or view's row type has the relation's name and schema.
    let row_type = |r: u32| [crate::catalog_views::rowtype_oid_of(r), crate::catalog_views::rowtype_array_oid_of(r)].contains(&o);
    let tables = cat.tables().map(|t| (t.oid, &t.schema, &t.name));
    if let Some((_, schema, name)) = tables.chain(cat.views().map(|v| (v.oid, &v.schema, &v.name))).find(|(r, ..)| row_type(*r)) {
        return Ok(Value::Bool(crate::reg::relation_visible(cat, schema, name)));
    }
    // The types of information_schema print qualified.
    Ok(format_type(o, -1, cat).map_or(Value::Null, |t| Value::Bool(!t.starts_with("information_schema."))))
}

/// `pg_function_is_visible`: whether the search path finds the function by its bare name and
/// argument types. NULL when no function has the OID.
fn function_is_visible(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    Ok(crate::reg::function_visible(c.txn.catalog(), o).map_or(Value::Null, Value::Bool))
}

/// `pg_collation_is_visible`: NULL when no collation has the OID.
fn collation_is_visible(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    Ok(crate::collation::visible(c.txn.catalog(), o).map_or(Value::Null, Value::Bool))
}

/// `pg_operator_is_visible`: NULL when no operator has the OID.
fn operator_is_visible(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    let catalog = c.txn.catalog();
    Ok(crate::operators::by_oid(catalog, o).map_or(Value::Null, |o| Value::Bool(crate::operators::visible(catalog, o))))
}

/// `pg_opclass_is_visible`: NULL when no operator class has the OID.
fn opclass_is_visible(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    Ok(crate::opclass::class_named(c.txn.catalog(), o).map_or(Value::Null, |n| Value::Bool(n.visible)))
}

/// `pg_opfamily_is_visible`: NULL when no operator family has the OID.
fn opfamily_is_visible(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    Ok(crate::opclass::family_named(c.txn.catalog(), o).map_or(Value::Null, |n| Value::Bool(n.visible)))
}

fn collation_actual_version(a: &[Value], c: &EvalCtx) -> SqlResult<Value> {
    let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
    Ok(crate::collation::actual_version_by_oid(c.txn.catalog(), o)?.map_or(Value::Null, Value::Text))
}

/// The number of an encoding, by its name or alias (case and punctuation ignored): those a
/// client asks for; -1 for others.
fn encoding_number(name: &str) -> i32 {
    match name.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase().as_str() {
        "sqlascii" => 0,
        "utf8" | "unicode" => 6,
        "latin1" | "iso88591" => 8,
        _ => -1,
    }
}

fn row_security_active_fn() -> SqlResult<Option<Resolved>> {
    resolved(
        strict("row_security_active", |a, c| {
            let Some(o) = oid_arg(&a[0]) else { return Ok(Value::Null) };
            crate::rls::row_security_active(c, o).map(Value::Bool)
        }),
        vec![Type::Reg(RegKind::Class)],
        Type::Bool,
    )
}

/// The `to_reg*` family: text name to reg* object, NULL when it does not exist.
fn reg_function(name: &str, n: usize) -> SqlResult<Option<Resolved>> {
    let (fname, kind) = match name {
        "to_regclass" => ("to_regclass", RegKind::Class),
        "to_regtype" => ("to_regtype", RegKind::Type),
        "to_regnamespace" => ("to_regnamespace", RegKind::Namespace),
        "to_regrole" => ("to_regrole", RegKind::Role),
        "to_regproc" => ("to_regproc", RegKind::Proc),
        "to_regprocedure" => ("to_regprocedure", RegKind::Procedure),
        "to_regoper" => ("to_regoper", RegKind::Oper),
        "to_regoperator" => ("to_regoperator", RegKind::Operator),
        "to_regcollation" => ("to_regcollation", RegKind::Collation),
        _ => return Ok(None),
    };
    if n != 1 {
        return Ok(None);
    }
    resolved(strict(fname, to_reg_fn(kind)), vec![Type::Text], Type::Reg(kind))
}

/// Collations and encodings.
fn collation_function(name: &str, n: usize) -> SqlResult<Option<Resolved>> {
    use Type::{Bool, Int4, Oid, Text};
    match name {
        "pg_collation_is_visible" if n == 1 => resolved(strict("pg_collation_is_visible", collation_is_visible), vec![Oid], Bool),
        "pg_operator_is_visible" if n == 1 => resolved(strict("pg_operator_is_visible", operator_is_visible), vec![Oid], Bool),
        "pg_opclass_is_visible" if n == 1 => resolved(strict("pg_opclass_is_visible", opclass_is_visible), vec![Oid], Bool),
        "pg_opfamily_is_visible" if n == 1 => resolved(strict("pg_opfamily_is_visible", opfamily_is_visible), vec![Oid], Bool),
        "pg_collation_actual_version" if n == 1 => {
            resolved(strict("pg_collation_actual_version", collation_actual_version), vec![Oid], Text)
        }
        "getdatabaseencoding" if n == 0 => {
            resolved(strict("getdatabaseencoding", |_, _| Ok(Value::Text("UTF8".to_owned()))), vec![], Type::Name)
        }
        "pg_char_to_encoding" if n == 1 => {
            resolved(strict("pg_char_to_encoding", |a, _| Ok(Value::Int4(encoding_number(text_arg(&a[0]))))), vec![Type::Name], Int4)
        }
        _ => Ok(None),
    }
}

pub fn resolve(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    use Type::{Bool, Int4, Oid, Text};
    let n = args.len();
    let name_arg = Type::Name;
    if let Some(r) = partition_function(name, n)? {
        return Ok(Some(r));
    }
    if let Some(r) = reg_function(name, n)? {
        return Ok(Some(r));
    }
    if let Some(r) = collation_function(name, n)? {
        return Ok(Some(r));
    }
    match name {
        "format_type" if n == 2 => resolved(lenient("format_type", format_type_fn), vec![Oid, Int4], Text),
        "pg_describe_object" | "pg_identify_object" | "pg_identify_object_as_address" if n == 3 => address_function(name),
        "pg_get_function_arguments"
        | "pg_get_function_identity_arguments"
        | "pg_get_function_result"
        | "pg_get_function_arg_default"
        | "pg_get_function_sqlbody"
        | "pg_get_functiondef"
        | "pg_get_triggerdef" => routine_text_function(name, n),
        "pg_get_constraintdef" if n == 1 || n == 2 => {
            resolved(strict("pg_get_constraintdef", constraintdef_fn), [Oid, Bool][..n].to_vec(), Text)
        }
        "pg_get_indexdef" if n == 1 || n == 3 => resolved(strict("pg_get_indexdef", indexdef_fn), [Oid, Int4, Bool][..n].to_vec(), Text),
        "pg_get_ruledef" | "pg_get_viewdef" => query_text_function(name, args),
        "pg_get_expr" if n == 2 || n == 3 => resolved(strict("pg_get_expr", get_expr_fn), [Text, Oid, Bool][..n].to_vec(), Text),
        "pg_get_serial_sequence" if n == 2 => resolved(strict("pg_get_serial_sequence", serial_sequence_fn), vec![Text, Text], Text),
        "obj_description" if n == 1 || n == 2 => {
            resolved(strict("obj_description", obj_description_fn), [Oid, name_arg][..n].to_vec(), Text)
        }
        "col_description" if n == 2 => resolved(strict("col_description", col_description_fn), vec![Oid, Int4], Text),
        "shobj_description" if n == 2 => resolved(strict("shobj_description", |_, _| Ok(Value::Null)), vec![Oid, name_arg], Text),
        "pg_get_userbyid" if n == 1 => resolved(strict("pg_get_userbyid", userbyid_fn), vec![Oid], Type::Name),
        "pg_table_is_visible" | "row_security_active" if n == 1 => table_or_rls_fn(name),
        "acldefault" | "makeaclitem" | "aclcontains" | "pg_get_acl" => crate::acl::function(name, n),
        "pg_type_is_visible" if n == 1 => resolved(strict("pg_type_is_visible", type_is_visible), vec![Oid], Bool),
        "pg_function_is_visible" if n == 1 => resolved(strict("pg_function_is_visible", function_is_visible), vec![Oid], Bool),
        _ if privilege_arity(name, n) => privilege_function(name, args),
        "has_table_privilege"
        | "has_schema_privilege"
        | "has_database_privilege"
        | "has_column_privilege"
        | "has_sequence_privilege"
        | "has_function_privilege"
        | "has_type_privilege"
        | "has_any_column_privilege"
        | "pg_has_role"
            if (2..=4).contains(&n) =>
        {
            let targets = args.iter().map(|t| if *t == Type::Unknown { Text } else { t.clone() }).collect();
            resolved(strict("has_privilege", always_true), targets, Bool)
        }
        "pg_relation_size" | "pg_total_relation_size" | "pg_table_size" | "pg_indexes_size" if n == 1 => {
            resolved(strict("pg_relation_size", relation_size_fn), vec![Type::Reg(RegKind::Class)], Type::Int8)
        }
        "pg_is_in_recovery" if n == 0 => resolved(lenient("pg_is_in_recovery", always_false), vec![], Bool),
        "pg_encoding_to_char" if n == 1 => resolved(
            strict("pg_encoding_to_char", |a, _| Ok(Value::Text(if a[0].as_i64() == Some(6) { "UTF8" } else { "" }.to_owned()))),
            vec![Int4],
            Type::Name,
        ),
        "pg_char_to_encoding" if n == 1 => resolved(
            strict("pg_char_to_encoding", |a, _| Ok(Value::Int4(if text_arg(&a[0]).eq_ignore_ascii_case("utf8") { 6 } else { -1 }))),
            vec![Type::Name],
            Int4,
        ),
        "pg_postmaster_start_time" | "pg_conf_load_time" if n == 0 => {
            resolved(lenient("pg_postmaster_start_time", |_, ctx| Ok(Value::Timestamptz(ctx.env.txn_start))), vec![], Type::Timestamptz)
        }
        "inet_server_addr" if n == 0 => resolved(lenient("inet_server_addr", |_, c| Ok(socket_ip(c.env.server_addr))), vec![], Type::Inet),
        "inet_client_addr" if n == 0 => resolved(lenient("inet_client_addr", |_, c| Ok(socket_ip(c.env.client_addr))), vec![], Type::Inet),
        "inet_server_port" if n == 0 => resolved(lenient("inet_server_port", |_, c| Ok(socket_port(c.env.server_addr))), vec![], Int4),
        "inet_client_port" if n == 0 => resolved(lenient("inet_client_port", |_, c| Ok(socket_port(c.env.client_addr))), vec![], Int4),
        "pg_cancel_backend" if n == 1 => resolved(strict("pg_cancel_backend", super::signals::cancel), vec![Int4], Bool),
        "pg_terminate_backend" if n == 1 || n == 2 => {
            resolved(strict("pg_terminate_backend", super::signals::terminate), [Int4, Type::Int8][..n].to_vec(), Bool)
        }
        _ => {
            let _ = code::UNDEFINED_FUNCTION;
            Ok(None)
        }
    }
}

/// A connection address as `inet` (a host address: /32 or /128), NULL without a TCP socket.
fn socket_ip(addr: Option<std::net::SocketAddr>) -> Value {
    addr.map_or(Value::Null, |a| {
        let ip = a.ip();
        Value::Inet(ip, if ip.is_ipv4() { 32 } else { 128 })
    })
}

/// A connection port as `int4`, NULL without a TCP socket.
fn socket_port(addr: Option<std::net::SocketAddr>) -> Value {
    addr.map_or(Value::Null, |a| Value::Int4(i32::from(a.port())))
}
