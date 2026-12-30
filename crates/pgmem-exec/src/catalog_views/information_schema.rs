//! `information_schema` views. The specs have the base types of their columns (`sql_identifier` → name,
//! `cardinal_number` → int4, `character_data` / `yes_or_no` → varchar, `time_stamp` → timestamptz), which
//! RowDescription has too; `column_types` gives a query the domains.

use super::builtin::SystemColumn;
use super::model::{self, Att, Con, Model, fk_action_rule};
use super::{Def, Spec, int4, name, snapshot, txt, yes_no};
use crate::eval::EvalCtx;
use crate::funcs::string::quote_ident;
use crate::plan::Row;
use pgmem_catalog::{ConstraintKind, Identity, TableDef, ViewDef};
use pgmem_types::datetime::IntervalRange;
use pgmem_types::usertype::UserKind;
use pgmem_types::{SqlResult, Type, Value};
use std::sync::OnceLock;

const ID: &str = "name";
const CARD: &str = "int4";
const CHARS: &str = "varchar";

const SCHEMATA: &str = "catalog_name:name, schema_name:name, schema_owner:name, default_character_set_catalog:name, \
    default_character_set_schema:name, default_character_set_name:name, sql_path:varchar";
const TABLES: &str = "table_catalog:name, table_schema:name, table_name:name, table_type:varchar, self_referencing_column_name:name, \
    reference_generation:varchar, user_defined_type_catalog:name, user_defined_type_schema:name, user_defined_type_name:name, \
    is_insertable_into:varchar, is_typed:varchar=NO, commit_action:varchar";
const COLUMNS: &str = "table_catalog:name, table_schema:name, table_name:name, column_name:name, ordinal_position:int4, \
    column_default:varchar, is_nullable:varchar, data_type:varchar, character_maximum_length:int4, character_octet_length:int4, \
    numeric_precision:int4, numeric_precision_radix:int4, numeric_scale:int4, datetime_precision:int4, interval_type:varchar, \
    interval_precision:int4, character_set_catalog:name, character_set_schema:name, character_set_name:name, collation_catalog:name, \
    collation_schema:name, collation_name:name, domain_catalog:name, domain_schema:name, domain_name:name, udt_catalog:name, \
    udt_schema:name, udt_name:name, scope_catalog:name, scope_schema:name, scope_name:name, maximum_cardinality:int4, \
    dtd_identifier:name, is_self_referencing:varchar=NO, is_identity:varchar=NO, identity_generation:varchar, identity_start:varchar, \
    identity_increment:varchar, identity_maximum:varchar, identity_minimum:varchar, identity_cycle:varchar=NO, \
    is_generated:varchar=NEVER, generation_expression:varchar, is_updatable:varchar";
const TABLE_CONSTRAINTS: &str = "constraint_catalog:name, constraint_schema:name, constraint_name:name, table_catalog:name, \
    table_schema:name, table_name:name, constraint_type:varchar, is_deferrable:varchar=NO, initially_deferred:varchar=NO, \
    enforced:varchar=YES, nulls_distinct:varchar";
const KEY_COLUMN_USAGE: &str = "constraint_catalog:name, constraint_schema:name, constraint_name:name, table_catalog:name, \
    table_schema:name, table_name:name, column_name:name, ordinal_position:int4, position_in_unique_constraint:int4";
const REFERENTIAL_CONSTRAINTS: &str = "constraint_catalog:name, constraint_schema:name, constraint_name:name, \
    unique_constraint_catalog:name, unique_constraint_schema:name, unique_constraint_name:name, match_option:varchar, \
    update_rule:varchar, delete_rule:varchar";
const CONSTRAINT_COLUMN_USAGE: &str = "table_catalog:name, table_schema:name, table_name:name, column_name:name, \
    constraint_catalog:name, constraint_schema:name, constraint_name:name";
const CHECK_CONSTRAINTS: &str = "constraint_catalog:name, constraint_schema:name, constraint_name:name, check_clause:varchar";
const VIEWS: &str = "table_catalog:name, table_schema:name, table_name:name, view_definition:varchar, check_option:varchar=NONE, \
    is_updatable:varchar, is_insertable_into:varchar, is_trigger_updatable:varchar=NO, is_trigger_deletable:varchar=NO, \
    is_trigger_insertable_into:varchar=NO";
const SEQUENCES: &str = "sequence_catalog:name, sequence_schema:name, sequence_name:name, data_type:varchar, numeric_precision:int4, \
    numeric_precision_radix:int4=2, numeric_scale:int4=0, start_value:varchar, minimum_value:varchar, maximum_value:varchar, \
    increment:varchar, cycle_option:varchar=NO";
const TABLE_PRIVILEGES: &str = "grantor:name, grantee:name, table_catalog:name, table_schema:name, table_name:name, \
    privilege_type:varchar, is_grantable:varchar, with_hierarchy:varchar";
const COLUMN_PRIVILEGES: &str = "grantor:name, grantee:name, table_catalog:name, table_schema:name, table_name:name, column_name:name, \
    privilege_type:varchar, is_grantable:varchar";
const ENABLED_ROLES: &str = "role_name:name";
const APPLICABLE_ROLES: &str = "grantee:name, role_name:name, is_grantable:varchar";
pub(super) const ROUTINES: &str = "specific_catalog:name, specific_schema:name, specific_name:name, routine_catalog:name, routine_schema:name, \
    routine_name:name, routine_type:varchar, module_catalog:name, module_schema:name, module_name:name, udt_catalog:name, \
    udt_schema:name, udt_name:name, data_type:varchar, character_maximum_length:int4, character_octet_length:int4, \
    character_set_catalog:name, character_set_schema:name, character_set_name:name, collation_catalog:name, \
    collation_schema:name, collation_name:name, numeric_precision:int4, numeric_precision_radix:int4, numeric_scale:int4, \
    datetime_precision:int4, interval_type:varchar, interval_precision:int4, type_udt_catalog:name, type_udt_schema:name, \
    type_udt_name:name, scope_catalog:name, scope_schema:name, scope_name:name, maximum_cardinality:int4, \
    dtd_identifier:name, routine_body:varchar, routine_definition:varchar, external_name:varchar, external_language:varchar, \
    parameter_style:varchar, is_deterministic:varchar, sql_data_access:varchar, is_null_call:varchar, sql_path:varchar, \
    schema_level_routine:varchar, max_dynamic_result_sets:int4, is_user_defined_cast:varchar, is_implicitly_invocable:varchar, \
    security_type:varchar, to_sql_specific_catalog:name, to_sql_specific_schema:name, to_sql_specific_name:name, \
    as_locator:varchar, created:timestamptz, last_altered:timestamptz, new_savepoint_level:varchar, is_udt_dependent:varchar, \
    result_cast_from_data_type:varchar, result_cast_as_locator:varchar, result_cast_char_max_length:int4, \
    result_cast_char_octet_length:int4, result_cast_char_set_catalog:name, result_cast_char_set_schema:name, \
    result_cast_char_set_name:name, result_cast_collation_catalog:name, result_cast_collation_schema:name, \
    result_cast_collation_name:name, result_cast_numeric_precision:int4, result_cast_numeric_precision_radix:int4, \
    result_cast_numeric_scale:int4, result_cast_datetime_precision:int4, result_cast_interval_type:varchar, \
    result_cast_interval_precision:int4, result_cast_type_udt_catalog:name, result_cast_type_udt_schema:name, \
    result_cast_type_udt_name:name, result_cast_scope_catalog:name, result_cast_scope_schema:name, \
    result_cast_scope_name:name, result_cast_maximum_cardinality:int4, result_cast_dtd_identifier:name";
pub(super) const PARAMETERS: &str = "specific_catalog:name, specific_schema:name, specific_name:name, ordinal_position:int4, \
    parameter_mode:varchar, is_result:varchar, as_locator:varchar, parameter_name:name, data_type:varchar, \
    character_maximum_length:int4, character_octet_length:int4, character_set_catalog:name, character_set_schema:name, \
    character_set_name:name, collation_catalog:name, collation_schema:name, collation_name:name, numeric_precision:int4, \
    numeric_precision_radix:int4, numeric_scale:int4, datetime_precision:int4, interval_type:varchar, interval_precision:int4, \
    udt_catalog:name, udt_schema:name, udt_name:name, scope_catalog:name, scope_schema:name, scope_name:name, \
    maximum_cardinality:int4, dtd_identifier:name, parameter_default:varchar";
pub(super) const TRIGGERS: &str = "trigger_catalog:name, trigger_schema:name, trigger_name:name, event_manipulation:varchar, \
    event_object_catalog:name, event_object_schema:name, event_object_table:name, action_order:int4, action_condition:varchar, \
    action_statement:varchar, action_orientation:varchar, action_timing:varchar, action_reference_old_table:name, \
    action_reference_new_table:name, action_reference_old_row:name, action_reference_new_row:name, created:timestamptz";
const DOMAINS: &str = "domain_catalog:name, domain_schema:name, domain_name:name, data_type:varchar, character_maximum_length:int4, \
    character_octet_length:int4, character_set_catalog:name, character_set_schema:name, character_set_name:name, \
    collation_catalog:name, collation_schema:name, collation_name:name, numeric_precision:int4, numeric_precision_radix:int4, \
    numeric_scale:int4, datetime_precision:int4, interval_type:varchar, interval_precision:int4, domain_default:varchar, \
    udt_catalog:name, udt_schema:name, udt_name:name, scope_catalog:name, scope_schema:name, scope_name:name, \
    maximum_cardinality:int4, dtd_identifier:name";
const ELEMENT_TYPES: &str = "object_catalog:name, object_schema:name, object_name:name, object_type:varchar, \
    collection_type_identifier:name, data_type:varchar, character_maximum_length:int4, character_octet_length:int4, \
    character_set_catalog:name, character_set_schema:name, character_set_name:name, collation_catalog:name, collation_schema:name, \
    collation_name:name, numeric_precision:int4, numeric_precision_radix:int4, numeric_scale:int4, datetime_precision:int4, \
    interval_type:varchar, interval_precision:int4, udt_catalog:name, udt_schema:name, udt_name:name, scope_catalog:name, \
    scope_schema:name, scope_name:name, maximum_cardinality:int4, dtd_identifier:name";
const DOMAIN_CONSTRAINTS: &str = "constraint_catalog:name, constraint_schema:name, constraint_name:name, domain_catalog:name, \
    domain_schema:name, domain_name:name, is_deferrable:varchar, initially_deferred:varchar";

macro_rules! def {
    ($name:literal, $oid:expr, $spec:expr, $rows:expr) => {
        Def { schema: "information_schema", name: $name, oid: $oid, kind: 'v', spec: $spec, rows: $rows, fixed: true, keyed: None }
    };
}

pub static DEFS: &[Def] = &[
    def!("schemata", 13_447, SCHEMATA, schemata),
    def!("tables", 13_490, TABLES, tables),
    def!("columns", 13_361, COLUMNS, columns),
    def!("table_constraints", 13_476, TABLE_CONSTRAINTS, table_constraints),
    def!("key_column_usage", 13_394, KEY_COLUMN_USAGE, key_column_usage),
    def!("referential_constraints", 13_404, REFERENTIAL_CONSTRAINTS, referential_constraints),
    def!("constraint_column_usage", 13_366, CONSTRAINT_COLUMN_USAGE, constraint_column_usage),
    def!("check_constraints", 13_326, CHECK_CONSTRAINTS, check_constraints),
    def!("views", 13_548, VIEWS, views),
    def!("sequences", 13_451, SEQUENCES, sequences),
    def!("table_privileges", 13_481, TABLE_PRIVILEGES, table_privileges),
    def!("role_table_grants", 13_486, TABLE_PRIVILEGES, role_table_grants),
    def!("column_privileges", 13_351, COLUMN_PRIVILEGES, column_privileges),
    def!("enabled_roles", 13_390, ENABLED_ROLES, enabled_roles),
    def!("applicable_roles", 13_302, APPLICABLE_ROLES, empty),
    def!("routines", 13_442, ROUTINES, super::routines::is_routines),
    def!("parameters", 13_399, PARAMETERS, super::routines::is_parameters),
    def!("triggers", 13_505, TRIGGERS, super::routines::is_triggers),
    def!("domains", 13_385, DOMAINS, domains),
    def!("domain_constraints", 13_376, DOMAIN_CONSTRAINTS, domain_constraints),
    def!("element_types", 13_558, ELEMENT_TYPES, element_types),
    def!("role_column_grants", 13_409, COLUMN_PRIVILEGES, role_column_grants),
];

/// `element_types`: the element type of each array-typed column, domain and routine
/// parameter, keyed like their `dtd_identifier`.
fn element_types(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(ELEMENT_TYPES);
    let cat = catalog_name(ctx);
    let mut objects: Vec<(String, String, &str, usize, Type)> = Vec::new();
    for t in m.tables().into_iter().filter(|t| t.matview.is_none()) {
        for a in Model::table_atts(t).iter().filter(|a| !a.dropped) {
            objects.push((t.schema.clone(), t.name.clone(), "TABLE", a.attnum, a.ty.clone()));
        }
    }
    for v in m.views() {
        for a in &m.view_atts(v) {
            objects.push((v.schema.clone(), v.name.clone(), "TABLE", a.attnum, a.ty.clone()));
        }
    }
    for t in m.catalog.types() {
        if let pgmem_catalog::TypeDefKind::Domain { base, .. } = &t.kind {
            objects.push((t.schema.clone(), t.name.clone(), "DOMAIN", 1, base.clone()));
        }
    }
    for f in m.catalog.functions() {
        for (i, a) in f.args.iter().enumerate() {
            objects.push((f.schema.clone(), format!("{}_{}", f.name, f.oid), "ROUTINE", i + 1, a.ty.clone()));
        }
    }
    let mut rows = Vec::new();
    for (schema, object, kind, n, ty) in objects {
        let Type::Array(elem) = &ty else { continue };
        let user = !matches!(type_schema(elem).as_str(), "pg_catalog");
        let data_type = if user {
            "USER-DEFINED".to_owned()
        } else {
            crate::funcs::catalog::format_type(elem.oid(), -1, m.catalog).unwrap_or_else(|| elem.name())
        };
        rows.push(s.row(vec![
            ("object_catalog", cat.clone()),
            ("object_schema", name(&schema)),
            ("object_name", name(&object)),
            ("object_type", txt(kind)),
            ("collection_type_identifier", name(&n.to_string())),
            ("data_type", txt(data_type)),
            ("udt_catalog", cat.clone()),
            ("udt_schema", name(&type_schema(elem))),
            ("udt_name", name(&elem.typname())),
            ("dtd_identifier", name(&format!("a{n}"))),
        ]));
    }
    Ok(rows)
}

fn domains(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(DOMAINS);
    let cat = catalog_name(ctx);
    let mut rows = Vec::new();
    for t in m.catalog.types() {
        let pgmem_catalog::TypeDefKind::Domain { base, typmod, typdefault, collation, .. } = &t.kind else { continue };
        // A domain over a domain is USER-DEFINED (its immediate base is a user type).
        let mut vals = match base {
            Type::Domain(_) => {
                vec![("data_type", txt("USER-DEFINED")), ("udt_schema", name(&type_schema(base))), ("udt_name", name(&base.typname()))]
            }
            _ => type_columns(base, *typmod, &cat),
        };
        // The view tests the domain's own typelem (always 0), so an array base is named by
        // `format_type(typbasetype, NULL)` (`numeric[]`), not `ARRAY`.
        if let Type::Array(elem) = base {
            let data_type = if type_schema(elem) == "pg_catalog" {
                crate::funcs::catalog::format_type(base.oid(), -1, m.catalog).unwrap_or_else(|| base.name())
            } else {
                "USER-DEFINED".to_owned()
            };
            vals.retain(|(k, _)| *k != "data_type");
            vals.push(("data_type", txt(data_type)));
        }
        vals.extend(collation_columns(m.catalog, &cat, *collation));
        // The view selects `t.typdefault`, the text stored when the default was set (not
        // deparsed under the reading session's search_path).
        vals.extend([
            ("domain_catalog", cat.clone()),
            ("domain_schema", name(&t.schema)),
            ("domain_name", name(&t.name)),
            ("domain_default", typdefault.clone().map_or(Value::Null, txt)),
            ("udt_catalog", cat.clone()),
            ("dtd_identifier", name("1")),
        ]);
        rows.push(s.row(vals));
    }
    Ok(rows)
}

fn domain_constraints(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(DOMAIN_CONSTRAINTS);
    let cat = catalog_name(ctx);
    let mut rows = Vec::new();
    for t in m.catalog.types() {
        for c in crate::catalog_views::domain_constraints(m.catalog, t) {
            rows.push(s.row(vec![
                ("constraint_catalog", cat.clone()),
                ("constraint_schema", name(&t.schema)),
                ("constraint_name", name(&c.name)),
                ("domain_catalog", cat.clone()),
                ("domain_schema", name(&t.schema)),
                ("domain_name", name(&t.name)),
                ("is_deferrable", txt("NO")),
                ("initially_deferred", txt("NO")),
            ]));
        }
    }
    Ok(rows)
}

/// The schema of a user type (or of an array's element type).
pub(super) fn type_schema(t: &Type) -> String {
    match t {
        Type::Array(e) => type_schema(e),
        Type::Range(o) | Type::Multirange(o) if pgmem_types::range::entry(*o).is_some() => "pg_catalog".to_owned(),
        Type::Enum(o) | Type::Domain(o) | Type::Composite(o) | Type::Range(o) | Type::Multirange(o) => {
            pgmem_types::usertype::schema_of(*o).unwrap_or_else(|| "public".to_owned())
        }
        _ => "pg_catalog".to_owned(),
    }
}

fn empty(_: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(Vec::new())
}

pub(super) fn catalog_name(ctx: &EvalCtx) -> Value {
    name(&ctx.env.database)
}

fn schemata(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let s = Spec::parse(SCHEMATA);
    let _ = (ID, CARD, CHARS);
    let m = snapshot(ctx);
    let mut schemas: Vec<(String, String)> =
        ["information_schema", "pg_catalog", "pg_toast"].into_iter().map(|n| (n.to_owned(), ctx.env.user.clone())).collect();
    for sc in m.catalog.schemas() {
        schemas.push((sc.name.clone(), sc.owner.clone()));
    }
    Ok(schemas
        .into_iter()
        .map(|(schema, owner)| {
            s.row(vec![("catalog_name", catalog_name(ctx)), ("schema_name", name(&schema)), ("schema_owner", name(&owner))])
        })
        .collect())
}

/// A view Postgres considers automatically updatable (`crate::views`).
fn view_updatable(catalog: &pgmem_catalog::Catalog, v: &ViewDef) -> bool {
    crate::views::resolve(catalog, v).is_ok_and(|r| r.is_ok())
}

fn tables(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(TABLES);
    let row = |schema: &str, n: &str, kind: &str, insertable: bool, of_type: Option<u32>| {
        let mut vals = vec![
            ("table_catalog", catalog_name(ctx)),
            ("table_schema", name(schema)),
            ("table_name", name(n)),
            ("table_type", txt(kind)),
            ("is_insertable_into", yes_no(insertable)),
        ];
        if let Some(t) = of_type.and_then(|o| m.catalog.type_by_oid(o)) {
            vals.extend([
                ("user_defined_type_catalog", catalog_name(ctx)),
                ("user_defined_type_schema", name(&t.schema)),
                ("user_defined_type_name", name(&t.name)),
                ("is_typed", yes_no(true)),
            ]);
        }
        s.row(vals)
    };
    let mut rows: Vec<Row> = m
        .tables()
        .into_iter()
        .filter(|t| t.matview.is_none())
        .map(|t| row(&t.schema, &t.name, if t.schema.starts_with("pg_temp_") { "LOCAL TEMPORARY" } else { "BASE TABLE" }, true, t.of_type))
        .collect();
    rows.extend(m.views().into_iter().map(|v| {
        row(
            &v.schema,
            &v.name,
            if v.schema.starts_with("pg_temp_") { "LOCAL TEMPORARY" } else { "VIEW" },
            view_updatable(m.catalog, v),
            None,
        )
    }));
    Ok(rows)
}

/// The information_schema type columns of a column type: data_type, character lengths,
/// `information_schema`'s data_type text: the type's name, `ARRAY`, or `USER-DEFINED`.
pub(super) fn data_type_name(ty: &Type) -> String {
    match ty {
        Type::Array(_) => "ARRAY".to_owned(),
        t if user_defined(t) => "USER-DEFINED".to_owned(),
        Type::Domain(_) => ty.base().name(),
        other => other.name(),
    }
}

/// Whether `information_schema` calls the type `USER-DEFINED`.
fn user_defined(t: &Type) -> bool {
    match t {
        Type::Enum(_) | Type::Composite(_) => true,
        Type::Range(o) | Type::Multirange(o) => pgmem_types::range::entry(*o).is_none(),
        _ => false,
    }
}

/// The `collation_*` columns of an object with collation `oid`: none for the database default.
fn collation_columns(catalog: &pgmem_catalog::Catalog, database: &Value, oid: u32) -> Vec<(&'static str, Value)> {
    match crate::collation::names(catalog, oid) {
        Some((schema, coll)) if oid != crate::collation::DEFAULT_COLLATION => {
            vec![("collation_catalog", database.clone()), ("collation_schema", name(&schema)), ("collation_name", name(&coll))]
        }
        _ => Vec::new(),
    }
}

/// numeric precision/radix/scale and datetime precision.
fn type_columns(ty: &Type, typmod: i32, catalog: &Value) -> Vec<(&'static str, Value)> {
    // A domain column is described by its base type (with the domain's typmod) and names the
    // domain in the domain_* columns.
    if let Type::Domain(oid) = ty {
        let (base, dmod) = pgmem_types::usertype::domain_base(*oid).unwrap_or((Type::Unknown, -1));
        let mut out = type_columns(&base, if typmod >= 0 { typmod } else { dmod }, catalog);
        out.extend([("domain_catalog", catalog.clone()), ("domain_schema", name(&type_schema(ty))), ("domain_name", name(&ty.typname()))]);
        return out;
    }
    let user = user_defined;
    let data_type = match ty {
        Type::Array(_) => "ARRAY".to_owned(),
        t if user(t) => "USER-DEFINED".to_owned(),
        other => other.name(),
    };
    let elem_user = matches!(ty, Type::Array(e) if user(e) || e.is_domain());
    let schema = match ty {
        t if user(t) => type_schema(t),
        Type::Array(e) if elem_user => type_schema(e),
        _ => "pg_catalog".to_owned(),
    };
    let mut out = vec![("data_type", txt(data_type)), ("udt_schema", name(&schema)), ("udt_name", name(&ty.typname()))];
    let null = || Value::Null;
    let n = |v: i64| int4(v);
    match ty {
        Type::Varchar | Type::Bpchar | Type::Text => {
            let len = (typmod >= 4).then(|| i64::from(typmod - 4));
            out.push(("character_maximum_length", len.map_or_else(null, n)));
            out.push(("character_octet_length", n(len.map_or(1_073_741_824, |l| l * 4))));
        }
        Type::Int2 | Type::Int4 | Type::Int8 => {
            let bits = match ty {
                Type::Int2 => 16,
                Type::Int4 => 32,
                _ => 64,
            };
            out.extend([("numeric_precision", n(bits)), ("numeric_precision_radix", n(2)), ("numeric_scale", n(0))]);
        }
        Type::Float4 | Type::Float8 => {
            out.extend([("numeric_precision", n(if *ty == Type::Float4 { 24 } else { 53 })), ("numeric_precision_radix", n(2))]);
        }
        Type::Numeric => {
            out.push(("numeric_precision_radix", n(10)));
            if typmod >= 4 {
                let (p, s) = crate::cast::numeric_typmod_parts(typmod);
                out.extend([("numeric_precision", n(i64::from(p))), ("numeric_scale", n(i64::from(s)))]);
            }
        }
        Type::Date => out.push(("datetime_precision", n(0))),
        Type::Interval => {
            let (fields, precision) = IntervalRange::of_typmod(typmod);
            out.push(("datetime_precision", n(if precision == IntervalRange::FULL_PRECISION { 6 } else { i64::from(precision) })));
            let name = crate::funcs::catalog::with_typmod(ty, typmod);
            if fields != IntervalRange::FULL
                && let Some((_, fields)) = name.split_once(' ')
            {
                out.push(("interval_type", txt(fields.to_ascii_uppercase())));
            }
        }
        Type::Time | Type::TimeTz | Type::Timestamp | Type::Timestamptz => {
            out.push(("datetime_precision", n(if typmod >= 0 { i64::from(typmod) } else { 6 })));
        }
        _ => {}
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn column_row(ctx: &EvalCtx, m: &Model, s: &Spec, schema: &str, rel: &str, table: Option<&TableDef>, a: &Att, updatable: bool) -> Row {
    let mut vals = vec![
        ("table_catalog", catalog_name(ctx)),
        ("table_schema", name(schema)),
        ("table_name", name(rel)),
        ("column_name", name(&a.name)),
        ("ordinal_position", int4(i64::try_from(a.attnum).unwrap_or(0))),
        ("is_nullable", yes_no(!a.not_null)),
        ("udt_catalog", catalog_name(ctx)),
        ("dtd_identifier", name(&a.attnum.to_string())),
        ("is_updatable", yes_no(updatable)),
    ];
    vals.extend(type_columns(&a.ty, a.typmod, &catalog_name(ctx)));
    // attcollation: the column's COLLATE, else its type's (a domain's own collation).
    let own = a.column.and_then(|c| c.collation);
    vals.extend(collation_columns(m.catalog, &catalog_name(ctx), crate::bind::ddl::column_collation_oid(&a.ty, own)));
    if let (Some(t), Some(c)) = (table, a.column) {
        if c.generated.is_none()
            && let Ok(Some(d)) = crate::deparse::deparse_default(m.catalog, t, c)
        {
            vals.push(("column_default", txt(d)));
        }
        if c.generated.is_some() {
            vals.push(("is_generated", txt("ALWAYS")));
            let g = crate::deparse::deparse_generated(m.catalog, t, c).ok().flatten();
            vals.push(("generation_expression", g.map_or(Value::Null, txt)));
        }
        if let Some(id) = c.identity {
            vals.push(("is_identity", txt("YES")));
            vals.push(("identity_generation", txt(if id == Identity::Always { "ALWAYS" } else { "BY DEFAULT" })));
            if let Some(seq) = m.catalog.identity_sequence(t, &c.name) {
                vals.extend([
                    ("identity_start", txt(seq.start.to_string())),
                    ("identity_increment", txt(seq.increment.to_string())),
                    ("identity_maximum", txt(seq.max.to_string())),
                    ("identity_minimum", txt(seq.min.to_string())),
                    ("identity_cycle", txt(if seq.cycle { "YES" } else { "NO" })),
                ]);
            }
        }
    }
    s.row(vals)
}

/// The columns of pg_catalog and information_schema, whose rows differ between databases only in the
/// database's name: it goes where the `*_catalog` columns are not NULL.
fn system_column_rows(s: &Spec, database: &Value) -> Vec<Row> {
    static ROWS: OnceLock<(Vec<Row>, Vec<usize>)> = OnceLock::new();
    let (rows, named) = ROWS.get_or_init(|| {
        let mut rows = Vec::new();
        for t in super::system_row_types() {
            let UserKind::Composite { relid, .. } = &t.kind else { continue };
            for (i, c) in super::builtin::system_columns(*relid).iter().enumerate() {
                rows.push(system_column_row(s, &t.schema, &t.name, i + 1, c));
            }
        }
        let catalogs = ["table_catalog", "collation_catalog", "domain_catalog", "udt_catalog"];
        (rows, catalogs.iter().filter_map(|c| s.position(c)).collect())
    });
    let mut rows = rows.clone();
    for row in &mut rows {
        for &i in named {
            if !row[i].is_null() {
                row[i] = database.clone();
            }
        }
    }
    rows
}

/// A row of [`system_column_rows`]: `columns` of the view as PostgreSQL computes it.
fn system_column_row(s: &Spec, schema: &str, relation: &str, attnum: usize, c: &SystemColumn) -> Row {
    let database = name("");
    // The only views that are automatically updatable, and their columns that are.
    let updatable = c.stored
        || matches!((relation, c.name), ("pg_group", "groname" | "grosysid") | ("pg_stat_database_conflicts", "datid" | "datname"));
    let mut vals = vec![
        ("table_catalog", database.clone()),
        ("table_schema", name(schema)),
        ("table_name", name(relation)),
        ("column_name", name(c.name)),
        ("ordinal_position", int4(i64::try_from(attnum).unwrap_or(0))),
        ("is_nullable", yes_no(!c.not_null)),
        ("udt_catalog", database.clone()),
        ("dtd_identifier", name(&attnum.to_string())),
        ("is_updatable", yes_no(updatable)),
    ];
    let declared = super::pg_catalog::builtin_type(c.type_oid);
    let domain = declared.and_then(super::pg_catalog::BuiltinType::domain_base);
    let (ty, typmod) = domain.map_or((declared, -1), |(base, typmod)| (Some(base), typmod));
    let type_oid = ty.map_or(c.type_oid, super::pg_catalog::BuiltinType::oid);
    // The lengths and precisions of the types that have them, which pgmem models.
    if let Some(t) = Type::from_oid(type_oid).filter(|t| t.oid() == type_oid) {
        vals.extend(type_columns(&t, typmod, &database));
    }
    let type_name = |o: u32| super::builtin_type_name(|oid, _| oid == o).map_or(("", ""), |(_, typname, formatted)| (typname, formatted));
    let (typname, formatted) = type_name(type_oid);
    // The array of a row type is the only type without a `BuiltinType`.
    let data_type = if ty.is_none_or(super::pg_catalog::BuiltinType::is_array) { "ARRAY" } else { formatted };
    vals.extend([("data_type", txt(data_type)), ("udt_schema", name("pg_catalog")), ("udt_name", name(typname))]);
    if domain.is_some() {
        vals.extend([
            ("domain_catalog", database.clone()),
            ("domain_schema", name("information_schema")),
            ("domain_name", name(type_name(c.type_oid).0)),
        ]);
    }
    if c.collation == crate::bind::ddl::C_COLLATION {
        vals.extend([("collation_catalog", database), ("collation_schema", name("pg_catalog")), ("collation_name", name("C"))]);
    }
    s.row(vals)
}

fn columns(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(COLUMNS);
    let mut rows = system_column_rows(&s, &catalog_name(ctx));
    for t in m.tables().into_iter().filter(|t| t.matview.is_none()) {
        for a in Model::table_atts(t).iter().filter(|a| !a.dropped) {
            rows.push(column_row(ctx, &m, &s, &t.schema, &t.name, Some(t), a, true));
        }
    }
    for v in m.views() {
        let updatable = view_updatable(m.catalog, v);
        for a in &m.view_atts(v) {
            rows.push(column_row(ctx, &m, &s, &v.schema, &v.name, None, a, updatable));
        }
    }
    Ok(rows)
}

fn constraint_type(c: &Con) -> &'static str {
    match c.contype {
        'p' => "PRIMARY KEY",
        'u' => "UNIQUE",
        'f' => "FOREIGN KEY",
        _ => "CHECK",
    }
}

fn table_constraints(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(TABLE_CONSTRAINTS);
    Ok(m.constraints()
        .iter()
        .map(|c| {
            let nulls_distinct = match c.kind {
                Some(ConstraintKind::Unique { nulls_not_distinct, .. }) => yes_no(!nulls_not_distinct),
                _ => Value::Null,
            };
            s.row(vec![
                ("constraint_catalog", catalog_name(ctx)),
                ("constraint_schema", name(&c.table.schema)),
                ("constraint_name", name(&c.name)),
                ("table_catalog", catalog_name(ctx)),
                ("table_schema", name(&c.table.schema)),
                ("table_name", name(&c.table.name)),
                ("constraint_type", txt(constraint_type(c))),
                ("is_deferrable", yes_no(c.flags().0)),
                ("initially_deferred", yes_no(c.flags().1)),
                ("enforced", txt("YES")),
                ("nulls_distinct", nulls_distinct),
            ])
        })
        .collect())
}

fn column_name(t: &TableDef, attnum: usize) -> String {
    t.columns.get(attnum.saturating_sub(1)).map(|c| c.name.clone()).unwrap_or_default()
}

/// The PRIMARY KEY / UNIQUE constraint a foreign key references.
fn referenced_constraint<'a>(all: &'a [Con<'a>], fk: &Con) -> Option<&'a Con<'a>> {
    all.iter().find(|c| matches!(c.contype, 'p' | 'u') && c.table.oid == fk.confrelid && c.conindid == fk.conindid)
}

fn key_column_usage(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(KEY_COLUMN_USAGE);
    let all = m.constraints();
    let mut rows = Vec::new();
    for c in all.iter().filter(|c| matches!(c.contype, 'p' | 'u' | 'f')) {
        let target = (c.contype == 'f').then(|| referenced_constraint(&all, c)).flatten();
        for (i, attnum) in c.conkey.iter().enumerate() {
            let position = target.and_then(|t| {
                let referenced = c.confkey.get(i)?;
                t.conkey.iter().position(|k| k == referenced).map(|p| int4(i64::try_from(p + 1).unwrap_or(0)))
            });
            rows.push(s.row(vec![
                ("constraint_catalog", catalog_name(ctx)),
                ("constraint_schema", name(&c.table.schema)),
                ("constraint_name", name(&c.name)),
                ("table_catalog", catalog_name(ctx)),
                ("table_schema", name(&c.table.schema)),
                ("table_name", name(&c.table.name)),
                ("column_name", name(&column_name(c.table, *attnum))),
                ("ordinal_position", int4(i64::try_from(i + 1).unwrap_or(0))),
                ("position_in_unique_constraint", position.unwrap_or(Value::Null)),
            ]));
        }
    }
    Ok(rows)
}

fn referential_constraints(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(REFERENTIAL_CONSTRAINTS);
    let all = m.constraints();
    Ok(all
        .iter()
        .filter_map(|c| match c.kind {
            Some(ConstraintKind::ForeignKey { on_delete, on_update, match_full, .. }) => Some((c, *on_delete, *on_update, *match_full)),
            _ => None,
        })
        .map(|(c, on_delete, on_update, match_full)| {
            let unique = referenced_constraint(&all, c);
            s.row(vec![
                ("constraint_catalog", catalog_name(ctx)),
                ("constraint_schema", name(&c.table.schema)),
                ("constraint_name", name(&c.name)),
                ("unique_constraint_catalog", unique.map_or(Value::Null, |_| catalog_name(ctx))),
                ("unique_constraint_schema", unique.map_or(Value::Null, |u| name(&u.table.schema))),
                ("unique_constraint_name", unique.map_or(Value::Null, |u| name(&u.name))),
                ("match_option", txt(if match_full { "FULL" } else { "NONE" })),
                ("update_rule", txt(fk_action_rule(on_update))),
                ("delete_rule", txt(fk_action_rule(on_delete))),
            ])
        })
        .collect())
}

fn constraint_column_usage(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(CONSTRAINT_COLUMN_USAGE);
    let mut rows = Vec::new();
    for c in &m.constraints() {
        // A foreign key "uses" the referenced columns.
        let (table, attnums) = if c.contype == 'f' {
            match m.catalog.tables().find(|t| t.oid == c.confrelid) {
                Some(t) => (t.as_ref(), &c.confkey),
                None => continue,
            }
        } else {
            (c.table, &c.conkey)
        };
        for attnum in attnums {
            rows.push(s.row(vec![
                ("table_catalog", catalog_name(ctx)),
                ("table_schema", name(&table.schema)),
                ("table_name", name(&table.name)),
                ("column_name", name(&column_name(table, *attnum))),
                ("constraint_catalog", catalog_name(ctx)),
                ("constraint_schema", name(&c.table.schema)),
                ("constraint_name", name(&c.name)),
            ]));
        }
    }
    Ok(rows)
}

fn check_constraints(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(CHECK_CONSTRAINTS);
    Ok(m.constraints()
        .iter()
        .filter(|c| matches!(c.contype, 'c' | 'n'))
        .map(|c| {
            let clause = if c.contype == 'n' {
                format!("{} IS NOT NULL", quote_ident(&column_name(c.table, c.conkey.first().copied().unwrap_or(0))))
            } else if let Some(ConstraintKind::Check { expr }) = c.kind {
                crate::deparse::deparse_predicate(m.catalog, c.table, expr).unwrap_or_default()
            } else {
                String::new()
            };
            s.row(vec![
                ("constraint_catalog", catalog_name(ctx)),
                ("constraint_schema", name(&c.table.schema)),
                ("constraint_name", name(&c.name)),
                ("check_clause", txt(clause)),
            ])
        })
        .chain(m.catalog.types().flat_map(|t| crate::catalog_views::domain_constraints(m.catalog, t).into_iter().map(move |c| (t, c))).map(
            |(t, c)| {
                s.row(vec![
                    ("constraint_catalog", catalog_name(ctx)),
                    ("constraint_schema", name(&t.schema)),
                    ("constraint_name", name(&c.name)),
                    ("check_clause", txt(c.check.unwrap_or_else(|| "VALUE IS NOT NULL".to_owned()))),
                ])
            },
        ))
        .collect())
}

/// `information_schema.views.check_option`, read from the view's `reloptions`.
fn check_option(reloptions: &[String]) -> &'static str {
    if reloptions.iter().any(|o| o == "check_option=cascaded") {
        "CASCADED"
    } else if reloptions.iter().any(|o| o == "check_option=local") {
        "LOCAL"
    } else {
        "NONE"
    }
}

fn views(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(VIEWS);
    Ok(m.views()
        .into_iter()
        .map(|v| {
            let updatable = view_updatable(m.catalog, v);
            s.row(vec![
                ("table_catalog", catalog_name(ctx)),
                ("table_schema", name(&v.schema)),
                ("table_name", name(&v.name)),
                ("view_definition", txt(crate::deparse::deparse_view(m.catalog, v).unwrap_or_default())),
                ("check_option", txt(check_option(&v.reloptions))),
                ("is_updatable", yes_no(updatable)),
                ("is_insertable_into", yes_no(updatable)),
            ])
        })
        .collect())
}

fn sequences(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(SEQUENCES);
    // Identity columns' sequences are internal and not listed.
    Ok(m.sequences()
        .into_iter()
        .filter(|seq| !seq.identity)
        .map(|seq| {
            let ty = model::sequence_type(seq);
            let bits = match ty {
                Type::Int2 => 16,
                Type::Int4 => 32,
                _ => 64,
            };
            s.row(vec![
                ("sequence_catalog", catalog_name(ctx)),
                ("sequence_schema", name(&seq.schema)),
                ("sequence_name", name(&seq.name)),
                ("data_type", txt(ty.name())),
                ("numeric_precision", int4(bits)),
                ("start_value", txt(seq.start.to_string())),
                ("minimum_value", txt(seq.min.to_string())),
                ("maximum_value", txt(seq.max.to_string())),
                ("increment", txt(seq.increment.to_string())),
                ("cycle_option", txt(if seq.cycle { "YES" } else { "NO" })),
            ])
        })
        .collect())
}

/// `table_privileges`: each table privilege whose grantor or grantee is a role the current
/// user has the privileges of, or whose grantee is PUBLIC.
fn table_privileges(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    table_privilege_rows(ctx, true)
}

/// `role_table_grants`: [`table_privileges`] whose grantor or grantee is an enabled role.
fn role_table_grants(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    table_privilege_rows(ctx, false)
}

fn table_privilege_rows(ctx: &EvalCtx, public_visible: bool) -> SqlResult<Vec<Row>> {
    let m = snapshot(ctx);
    let s = Spec::parse(TABLE_PRIVILEGES);
    let me = crate::roles::current_role(ctx.env);
    let mine = m.catalog.roles_of(&me);
    let superuser = crate::roles::is_superuser(m.catalog, ctx.env, &me);
    let enabled = |r: &str| superuser || mine.iter().any(|x| x == r);
    let visible = |grantor: &str, grantee: &str| {
        enabled(grantor) || (!grantee.is_empty() && enabled(grantee)) || (public_visible && grantee.is_empty())
    };
    let rels: Vec<(u32, String, String)> = m
        .tables()
        .into_iter()
        .map(|t| (t.oid, t.schema.clone(), t.name.clone()))
        .chain(m.views().into_iter().map(|v| (v.oid, v.schema.clone(), v.name.clone())))
        .collect();
    let row = |grantor: &str, grantee: &str, schema: &str, rel: &str, p: &str, grantable: bool| {
        s.row(vec![
            ("grantor", name(grantor)),
            ("grantee", name(if grantee.is_empty() { "PUBLIC" } else { grantee })),
            ("table_catalog", catalog_name(ctx)),
            ("table_schema", name(schema)),
            ("table_name", name(rel)),
            ("privilege_type", txt(p)),
            ("is_grantable", yes_no(grantable)),
            ("with_hierarchy", yes_no(p == "SELECT")),
        ])
    };
    let mut rows = Vec::new();
    for (oid, schema, rel) in rels {
        // What the owner holds is grantable.
        let owner = crate::roles::owner_of(m.catalog, ctx.env, oid);
        let entries = crate::roles::effective_acl(m.catalog, ctx.env, &pgmem_catalog::GrantObject::Relation(oid));
        for g in entries.iter().filter(|g| visible(&g.grantor, &g.grantee)) {
            for c in "arwdDxt".chars().filter(|c| g.privileges.contains(c)) {
                rows.push(row(
                    &g.grantor,
                    &g.grantee,
                    &schema,
                    &rel,
                    crate::roles::privilege_name(c),
                    g.grantee == owner || g.grantable.contains(&c),
                ));
            }
        }
    }
    Ok(rows)
}

/// `column_privileges`: each column privilege, from the table's ACL (its default, the
/// owner's, while nothing was granted) and from the column's own `attacl`, without
/// duplicates; rows whose grantor and grantee are both roles the current user does not
/// belong to are hidden, unless the grantee is PUBLIC.
fn column_privileges(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    column_privilege_rows(ctx, true)
}

/// `role_column_grants`: [`column_privileges`] whose grantor or grantee is an enabled role.
fn role_column_grants(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    column_privilege_rows(ctx, false)
}

fn column_privilege_rows(ctx: &EvalCtx, public_visible: bool) -> SqlResult<Vec<Row>> {
    use pgmem_catalog::GrantObject;
    let m = snapshot(ctx);
    let s = Spec::parse(COLUMN_PRIVILEGES);
    let me = crate::roles::current_role(ctx.env);
    let mine = m.catalog.roles_of(&me);
    let superuser = crate::roles::is_superuser(m.catalog, ctx.env, &me);
    let enabled = |r: &str| superuser || mine.iter().any(|x| x == r);
    let rels: Vec<(u32, String, String)> = m
        .tables()
        .into_iter()
        .filter(|t| t.matview.is_none())
        .map(|t| (t.oid, t.schema.clone(), t.name.clone()))
        .chain(m.views().into_iter().map(|v| (v.oid, v.schema.clone(), v.name.clone())))
        .collect();
    // (grantor, grantee, column, privilege letter, grantable) per relation.
    let mut rows = Vec::new();
    for (oid, schema, rel) in rels {
        let owner = crate::roles::owner_of(m.catalog, ctx.env, oid);
        let columns = crate::roles::relation_columns(m.catalog, oid);
        let mut entries: Vec<(String, String, String, char, bool)> = Vec::new();
        let mut push = |e: (String, String, String, char, bool)| {
            if !entries.contains(&e) {
                entries.push(e);
            }
        };
        let mut acl = crate::roles::effective_acl(m.catalog, ctx.env, &GrantObject::Relation(oid));
        acl.extend(m.catalog.grants().iter().filter(|g| matches!(g.object, GrantObject::Column(o, _) if o == oid)).cloned());
        for g in &acl {
            let cols: Vec<&String> = match g.object {
                GrantObject::Relation(_) => columns.iter().map(|(_, c)| c).collect(),
                GrantObject::Column(_, attnum) => columns.iter().filter(|(a, _)| *a == attnum).map(|(_, c)| c).collect(),
                _ => Vec::new(),
            };
            for col in cols {
                for p in "arwx".chars().filter(|p| g.privileges.contains(p)) {
                    push((g.grantor.clone(), g.grantee.clone(), col.clone(), p, g.grantee == owner || g.grantable.contains(&p)));
                }
            }
        }
        for (grantor, grantee, col, p, grantable) in entries {
            let visible = enabled(&grantor) || (!grantee.is_empty() && enabled(&grantee)) || (public_visible && grantee.is_empty());
            if !visible {
                continue;
            }
            rows.push(s.row(vec![
                ("grantor", name(&grantor)),
                ("grantee", name(if grantee.is_empty() { "PUBLIC" } else { &grantee })),
                ("table_catalog", catalog_name(ctx)),
                ("table_schema", name(&schema)),
                ("table_name", name(&rel)),
                ("column_name", name(&col)),
                ("privilege_type", txt(crate::roles::privilege_name(p))),
                ("is_grantable", yes_no(grantable)),
            ]));
        }
    }
    Ok(rows)
}

fn enabled_roles(ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    Ok(super::rows_of(ENABLED_ROLES, |s| vec![s.row(vec![("role_name", name(&ctx.env.user))])]))
}
