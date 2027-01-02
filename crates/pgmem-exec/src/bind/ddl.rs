//! DDL analysis: turns CREATE / ALTER statements into catalog definitions, validating them
//! the way Postgres does (types exist, referenced columns exist, foreign keys target a unique
//! key, expressions bind) and naming constraints with Postgres' defaults.

use super::dml::physical_scope;
use super::{Binder, Clause, Ctx, Level, Scope, resolve_type_name};
use pgmem_catalog::{
    Catalog, ColumnDef, Constraint, ConstraintKind, FkAction, Identity, IndexDef, IndexKeyOptions, QualName, QueryContext, SequenceDef,
    TableDef, ViewDef,
};
use pgmem_ir as ir;
use pgmem_types::{RegKind, SqlError, SqlResult, Type, Value, code};

fn fk_action(a: ir::ReferentialAction) -> FkAction {
    match a {
        ir::ReferentialAction::NoAction => FkAction::NoAction,
        ir::ReferentialAction::Restrict => FkAction::Restrict,
        ir::ReferentialAction::Cascade => FkAction::Cascade,
        ir::ReferentialAction::SetNull => FkAction::SetNull,
        ir::ReferentialAction::SetDefault => FkAction::SetDefault,
    }
}

/// Serial pseudo-types: (column type, sequence max).
pub(crate) fn serial_type(name: &str) -> Option<(Type, i64)> {
    match name {
        "serial" | "serial4" => Some((Type::Int4, i64::from(i32::MAX))),
        "bigserial" | "serial8" => Some((Type::Int8, i64::MAX)),
        "smallserial" | "serial2" => Some((Type::Int2, i64::from(i16::MAX))),
        _ => None,
    }
}

/// `nextval` of a sequence that is still to be created. [`own_sequences`] replaces the name with the OID.
pub fn nextval_default(schema: &str, seq: &str) -> ir::Expr {
    ir::Expr::Function(Box::new(nextval_call(schema, seq)))
}

/// `nextval` of sequence `oid`, as definitions store it.
pub(crate) fn nextval_of(oid: pgmem_catalog::Oid) -> ir::Expr {
    ir::Expr::Function(Box::new(ir::FunctionCall::new("nextval", vec![ir::Expr::Literal(ir::Literal::String(oid.to_string()))])))
}

/// A stored expression with its `regclass` constants, the sequences of `nextval` / `currval` / `setval`
/// among them, resolved as Postgres does when it stores one: to the relation's OID (`'16384'::regclass`),
/// which prints as the name it has when read.
///
/// `column` is the type the default is coerced to: a bare string literal read as a `regclass`
/// column's value is one of those constants too.
pub(crate) fn store_regclass_literals(catalog: &Catalog, column: &Type, e: &mut ir::Expr) {
    each_regclass_literal(column, e, &mut |s| {
        if let Some(oid) = crate::reg::const_oids(&Type::Reg(RegKind::Class), s, catalog, "") {
            *s = oid;
        }
    });
}

/// Makes the expressions of `table` refer to its new `sequences`, which have their OIDs by now, by OID.
pub(crate) fn own_sequences(catalog: &Catalog, table: &mut TableDef, sequences: &[SequenceDef]) {
    if sequences.is_empty() {
        return;
    }
    let new = sequence_names(sequences);
    let mut store = |s: &mut String| {
        if let Some(i) = new_sequence(s, catalog, &new) {
            *s = sequences[i].oid.to_string();
        }
    };
    for c in &mut table.columns {
        if let Some(e) = &mut c.default {
            each_regclass_literal(&c.ty, e, &mut store);
        }
    }
    for c in &mut table.constraints {
        if let ConstraintKind::Check { expr } = &mut c.kind {
            each_regclass_literal(&Type::Bool, expr, &mut store);
        }
    }
}

fn sequence_names(sequences: &[SequenceDef]) -> Vec<QualName> {
    sequences.iter().map(|s| QualName::new(&s.schema, &s.name)).collect()
}

/// Which of the sequences `new`, which the statement creates, `text` names as a `regclass`.
pub(super) fn new_sequence(text: &str, catalog: &Catalog, new: &[QualName]) -> Option<usize> {
    let name = ir::ObjectName(crate::reg::parse_qualified(text).ok()?);
    catalog.resolve(&name, |schema, name| new.iter().position(|s| s.name == name && s.schema == schema)).ok()?
}

/// Visits the string constants in `e`, a value for a `column` of that type, that are written as a `regclass`.
fn each_regclass_literal(column: &Type, e: &mut ir::Expr, f: &mut dyn FnMut(&mut String)) {
    let is_regclass = |ty: &ir::TypeName| ty.array_dims == 0 && ty.name == "regclass";
    if let (Type::Reg(RegKind::Class), ir::Expr::Literal(ir::Literal::String(s))) = (column, &mut *e) {
        f(s);
    }
    e.walk_mut(&mut |x| match x {
        ir::Expr::Cast { expr, ty } if is_regclass(ty) => {
            if let ir::Expr::Literal(ir::Literal::String(s)) = expr.as_mut() {
                f(s);
            }
        }
        ir::Expr::TypedString { ty, value } if is_regclass(ty) => f(value),
        ir::Expr::Function(c) if matches!(c.name.base(), "nextval" | "currval" | "setval") => {
            let Some(arg) = c.args.first_mut() else { return };
            let name = match arg {
                ir::Expr::Literal(ir::Literal::String(s)) => Some(s.clone()),
                ir::Expr::TypedString { ty, value } if is_regclass(ty) => Some(value.clone()),
                ir::Expr::Cast { expr, ty } if is_regclass(ty) => match expr.as_ref() {
                    ir::Expr::Literal(ir::Literal::String(s)) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(mut s) = name {
                f(&mut s);
                *arg = ir::Expr::Literal(ir::Literal::String(s));
            }
        }
        _ => {}
    });
}

fn nextval_call(schema: &str, seq: &str) -> ir::FunctionCall {
    let qualified = format!("{}.{}", crate::funcs::string::quote_ident(schema), crate::funcs::string::quote_ident(seq));
    ir::FunctionCall::new("nextval", vec![ir::Expr::Literal(ir::Literal::String(qualified))])
}

/// Picks a constraint/index name not used in the table or its schema, the way
/// `ChooseRelationName` does: `table_columns_label`, then `label1`, `label2`, ...
fn choose_name(catalog: &Catalog, schema: &str, taken: &[String], table: &str, columns: &[&str], label: &str) -> String {
    catalog.choose_relation_name(schema, table, columns, label, taken)
}

/// The result of analyzing CREATE TABLE: the table and the sequences it owns.
pub struct CreateTablePlan {
    pub table: TableDef,
    pub sequences: Vec<SequenceDef>,
    /// Column comments copied by `LIKE ... INCLUDING COMMENTS`: (column, text).
    pub comments: Vec<(String, String)>,
    /// Statistics objects copied by `LIKE ... INCLUDING STATISTICS`.
    pub statistics: Vec<super::like::ClonedStatistics>,
    /// `INHERITS` parents and what the table inherits; `NO INHERIT` constraints.
    pub inherit: crate::inherit::InheritPlan,
}

/// Validates an expression stored in the catalog by binding it against the table row.
fn check_expr_binds(b: &Binder, table: &TableDef, e: &ir::Expr, clause: Clause) -> SqlResult<()> {
    let level = Level::new(physical_scope(table, &table.name));
    let ctx = Ctx::new(&level).with_clause(clause);
    let (bound, ty) = b.bind_expr(e, &ctx)?;
    if super::expr::contains_agg(&bound) {
        return Err(super::agg_misuse(clause, "aggregate functions"));
    }
    if clause == Clause::Check && ty != Type::Bool && ty != Type::Unknown {
        return Err(SqlError::datatype_mismatch(format!("argument of CHECK must be type boolean, not type {}", ty.name())));
    }
    Ok(())
}

/// Binds `e` against the row of `table` (an expression stored in the catalog) and returns its
/// type; `what` names aggregates in the error (`statistics expressions`).
pub(crate) fn bind_catalog_expr(b: &Binder, table: &TableDef, e: &ir::Expr, what: &str) -> SqlResult<Type> {
    let level = Level::new(physical_scope(table, &table.name));
    let ctx = Ctx::new(&level).with_clause(Clause::Other);
    let (bound, ty) = b.bind_expr(e, &ctx)?;
    if super::expr::contains_agg(&bound) {
        return Err(SqlError::new(code::GROUPING_ERROR, format!("aggregate functions are not allowed in {what}")));
    }
    Ok(ty)
}

pub(crate) fn check_default_binds(b: &Binder, col: &ColumnDef, e: &ir::Expr) -> SqlResult<()> {
    b.deferring_conversions(|| check_default_binds_inner(b, col, e))
}

fn check_default_binds_inner(b: &Binder, col: &ColumnDef, e: &ir::Expr) -> SqlResult<()> {
    let empty = Level::new(Scope::default());
    let ctx = Ctx::new(&empty).with_clause(Clause::Default);
    let (bound, t) = b.bind_expr(e, &ctx).map_err(|err| {
        if err.code == code::UNDEFINED_COLUMN {
            SqlError::feature_not_supported("cannot use column reference in DEFAULT expression").subject_of(&err)
        } else {
            err
        }
    })?;
    super::coerce_assignment(b, bound, &t, &col.ty, col.typmod, &col.name)?;
    Ok(())
}

/// Checks the default `e` of a function's argument of type `ty` (`interpret_function_parameter_list`).
pub(crate) fn check_argument_default(b: &Binder, e: &ir::Expr, ty: &Type) -> SqlResult<()> {
    let empty = Level::new(Scope::default());
    b.deferring_conversions(|| {
        let (bound, from) = b.bind_expr(e, &Ctx::new(&empty).with_clause(Clause::Default))?;
        super::coerce_assignment(b, bound, &from, ty, -1, "").map(drop).map_err(|err| {
            if err.code != code::DATATYPE_MISMATCH {
                return err;
            }
            let message = format!("argument of DEFAULT must be type {}, not type {}", ty.name(), from.name());
            super::at_expr(SqlError::datatype_mismatch(message), e)
        })
    })
}

/// Merges one NOT NULL declaration into a column's NOT NULL constraint, with Postgres 18's
/// conflicts: different NO INHERIT status or two different explicit names.
fn merge_not_null_decl(col: &mut ColumnDef, name: Option<String>, no_inherit: bool) -> SqlResult<()> {
    if col.not_null {
        if col.not_null_no_inherit != no_inherit {
            return Err(SqlError::syntax(format!("conflicting NO INHERIT declaration for not-null constraint on column \"{}\"", col.name)));
        }
        if let (Some(old), Some(new)) = (&col.not_null_name, &name)
            && old != new
        {
            return Err(SqlError::syntax(format!("conflicting not-null constraint names \"{old}\" and \"{new}\"")));
        }
        if col.not_null_name.is_none() && name.is_some() {
            col.not_null_name = name;
        }
    } else {
        col.not_null = true;
        col.not_null_name = name;
        col.not_null_no_inherit = no_inherit;
        col.not_null_validated = true;
    }
    Ok(())
}

/// Whether a constraint name is used anywhere in `schema`: `ChooseConstraintName` avoids
/// every name in the schema's `pg_constraint` namespace, not just the relation's own.
pub(crate) fn constraint_name_in_schema(catalog: &Catalog, schema: &str, name: &str) -> bool {
    catalog.has_constraint_named(schema, name)
}

/// Postgres' `ChooseConstraintName` for a CHECK or a foreign key of `table`: a name that is not
/// in `used` and that no constraint of the schema has.
fn choose_constraint_name(catalog: &Catalog, table: &TableDef, columns: &[&str], label: &str, used: &[String]) -> String {
    pgmem_catalog::choose_object_name(&table.name, columns, label, |n| {
        !used.iter().any(|u| u == n) && !constraint_name_in_schema(catalog, &table.schema, n)
    })
}

/// Postgres' `ChooseConstraintName(table, column, "not_null", schema, others)` for an
/// auto-generated NOT NULL constraint name; `occupied` collects names already reserved in
/// this statement and receives the chosen one.
pub(crate) fn choose_not_null_name(catalog: &Catalog, schema: &str, table: &str, column: &str, occupied: &mut Vec<String>) -> String {
    let name = pgmem_catalog::choose_object_name(table, &[column], "not_null", |n| {
        !occupied.iter().any(|x| x == n) && !constraint_name_in_schema(catalog, schema, n)
    });
    occupied.push(name.clone());
    name
}

/// Postgres 18 keeps constraint names unique per relation for explicit CHECK, key, foreign key
/// and named NOT NULL constraints, and auto-generated NOT NULL names avoid schema-wide clashes.
pub(crate) fn check_not_null_names(table: &TableDef) -> SqlResult<()> {
    let mut seen: Vec<String> = Vec::new();
    for (_, col) in table.live_columns() {
        if !col.not_null {
            continue;
        }
        let name = crate::inherit::not_null_name(table, col);
        if seen.contains(&name) || table.constraints.iter().any(|c| c.name == name) {
            return Err(SqlError::new(
                code::DUPLICATE_OBJECT,
                format!("constraint \"{name}\" for relation \"{}\" already exists", table.name),
            ));
        }
        seen.push(name);
    }
    Ok(())
}

/// Gives unnamed NOT NULL constraints on `table` auto-generated names, avoiding names already
/// in `occupied` and existing schema constraints.
fn resolve_not_null_names(catalog: &Catalog, table: &mut TableDef, occupied: &mut Vec<String>) {
    let slots: Vec<usize> =
        table.columns.iter().enumerate().filter(|(_, c)| !c.dropped && c.not_null && c.not_null_name.is_none()).map(|(i, _)| i).collect();
    for slot in slots {
        let column = table.columns[slot].name.clone();
        let name = choose_not_null_name(catalog, &table.schema, &table.name, &column, occupied);
        table.columns[slot].not_null_name = Some(name);
    }
}

pub fn bind_create_table(
    b: &Binder,
    ct: &ir::CreateTable,
    state: &crate::eval::StatementState,
    resolve_not_null: bool,
) -> SqlResult<Option<CreateTablePlan>> {
    let catalog = b.catalog;
    let schema = catalog.creation_schema(&ct.name)?;
    let name = ct.name.base().to_owned();
    if catalog.relation(&schema, &name).is_some() {
        if ct.if_not_exists {
            return Ok(None);
        }
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists")));
    }
    let typed = crate::typed_tables::expand(catalog, ct)?;
    let (ct, of_type, fields) = typed.as_ref().map_or((ct, None, &[][..]), |(ct, oid, fields)| (ct, Some(*oid), fields.as_slice()));
    let (reloptions, toast_reloptions) = crate::reloptions::table(&ct.options.reloptions, ct.options.partition_by.is_some())?;
    let mut table = TableDef {
        oid: 0,
        schema: schema.clone(),
        name: name.clone(),
        columns: Vec::new(),
        constraints: Vec::new(),
        indexes: Vec::new(),
        matview: None,
        of_type,
        unlogged: ct.options.unlogged,
        replident: 'd',
        reloptions,
        toast_reloptions,
        has_toast_relation: false,
    };
    let mut sequences = Vec::new();
    let mut taken: Vec<String> = vec![name.clone()];
    // Columns.
    for c in &ct.columns {
        if table.columns.iter().any(|x| x.name == c.name) {
            return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{}\" specified more than once", c.name)));
        }
        let mut col = if let Some(f) = fields.iter().find(|f| f.name == c.name) {
            let mut col = ColumnDef::new(c.name.clone(), f.ty.clone());
            col.typmod = f.typmod;
            col.collation.clone_from(&f.collation);
            col
        } else if let Some((ty, _)) = serial_type(&c.ty.name).filter(|_| c.ty.array_dims == 0) {
            let seq = choose_name(catalog, &schema, &taken, &name, &[&c.name], "seq");
            taken.push(seq.clone());
            let mut def = SequenceDef::new(schema.clone(), seq.clone(), ty.clone());
            def.owned_by = Some((name.clone(), c.name.clone()));
            sequences.push(def);
            let mut col = ColumnDef::new(c.name.clone(), ty);
            col.not_null = true;
            col.default = Some(nextval_default(&schema, &seq));
            col
        } else {
            let (ty, typmod) = resolve_type_name(catalog, &c.ty).map_err(|e| pseudo_type_column(&c.name, &c.ty, e))?;
            let mut col = ColumnDef::new(c.name.clone(), ty);
            col.typmod = typmod;
            col.ndims = c.ty.attndims();
            col
        };
        let mut saw_null = false;
        let mut saw_not_null = false;
        for con in &c.constraints {
            match &con.kind {
                ir::ColumnConstraintKind::NotNull => {
                    if saw_null {
                        return Err(SqlError::syntax(format!(
                            "conflicting NULL/NOT NULL declarations for column \"{}\" of table \"{name}\"",
                            c.name
                        )));
                    }
                    if ct.options.partition_by.is_some() && con.timing.no_inherit {
                        return Err(SqlError::feature_not_supported("not-null constraints on partitioned tables cannot be NO INHERIT"));
                    }
                    merge_not_null_decl(&mut col, con.name.clone(), con.timing.no_inherit)?;
                    saw_not_null = true;
                }
                ir::ColumnConstraintKind::Null => {
                    if saw_not_null {
                        return Err(SqlError::syntax(format!(
                            "conflicting NULL/NOT NULL declarations for column \"{}\" of table \"{name}\"",
                            c.name
                        )));
                    }
                    saw_null = true;
                }
                ir::ColumnConstraintKind::Default(e) => {
                    let mut e = e.clone();
                    store_regclass_literals(catalog, &col.ty, &mut e);
                    col.default = Some(e);
                }
                ir::ColumnConstraintKind::Generated { expr, kind } => {
                    let mut expr = expr.clone();
                    normalize_generated_expr(&name, &mut expr);
                    col.generated = Some(expr);
                    col.generated_kind = *kind;
                }
                ir::ColumnConstraintKind::Storage(storage) => {
                    col.storage = crate::ddl_attrs::storage_code(&col.ty, col.typmod, storage)?;
                }
                ir::ColumnConstraintKind::Compression(method) => {
                    col.compression = crate::ddl_attrs::compression_code(&col.ty, col.typmod, method)?;
                }
                ir::ColumnConstraintKind::Collate(n) => {
                    col.collation = crate::collation::resolve_for_column(catalog, &col.ty, n)
                        .map_err(|e| super::at_part(e, "collate", &(&c.name, n)))?;
                }
                ir::ColumnConstraintKind::Identity { always, options } => {
                    if col.default.is_some() && serial_type(&c.ty.name).is_some() {
                        return Err(SqlError::syntax(format!(
                            "both default and identity specified for column \"{}\" of table \"{name}\"",
                            c.name
                        )));
                    }
                    let seq = identity_sequence(catalog, &schema, &name, &c.name, &col.ty, options, &mut taken)?;
                    let seq_name = seq.name.clone();
                    sequences.push(seq);
                    let seq = seq_name;
                    col.identity = Some(if *always { Identity::Always } else { Identity::ByDefault });
                    col.not_null = true;
                    col.default = Some(nextval_default(&schema, &seq));
                }
                // Key, check and reference constraints are table constraints in disguise.
                _ => {}
            }
        }
        if col.generated.is_some() && col.default.is_some() && col.identity.is_none() {
            return Err(SqlError::syntax(format!(
                "both default and generation expression specified for column \"{}\" of table \"{name}\"",
                c.name
            )));
        }
        table.columns.push(col);
    }
    // Table-level NOT NULL constraints (Postgres 18): merge them into the columns' NOT NULL
    // constraints before inheriting, as Postgres' MergeAttributes sees them as constraints.
    for con in &ct.constraints {
        if let ir::TableConstraintKind::NotNull(column) = &con.kind {
            let Some(slot) = table.column_index(column) else {
                return Err(SqlError::undefined_column(&format!("\"{column}\" of relation \"{name}\"")));
            };
            if ct.options.partition_by.is_some() && con.timing.no_inherit {
                return Err(SqlError::feature_not_supported("not-null constraints on partitioned tables cannot be NO INHERIT"));
            }
            let col = &mut table.columns[slot];
            merge_not_null_decl(col, con.name.clone(), con.timing.no_inherit)?;
        }
    }
    let mut inherit = crate::inherit::InheritPlan::default();
    if !ct.options.inherits.is_empty() {
        inherit = crate::inherit::merge_columns(b, ct, &mut table, state)?;
    }
    let likes = super::like::expand(b, ct, &mut table, &mut sequences, &mut taken)?;
    if !ct.options.likes.is_empty() {
        for (i, c) in table.columns.iter().enumerate() {
            if table.columns[..i].iter().any(|x| x.name == c.name) {
                return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{}\" specified more than once", c.name)));
            }
        }
    }
    // The columns' sequences are created before the table: any of its expressions can name them.
    b.new_sequences.replace(sequence_names(&sequences));
    // Constraints, column-level first (in column order), then table-level.
    let mut pending: Vec<ir::TableConstraint> = Vec::new();
    for c in &ct.columns {
        for con in &c.constraints {
            let kind = match &con.kind {
                ir::ColumnConstraintKind::PrimaryKey => ir::TableConstraintKind::PrimaryKey(vec![c.name.clone()]),
                ir::ColumnConstraintKind::Unique { nulls_not_distinct } => {
                    ir::TableConstraintKind::Unique { columns: vec![c.name.clone()], nulls_not_distinct: *nulls_not_distinct }
                }
                ir::ColumnConstraintKind::Check(e) => ir::TableConstraintKind::Check(e.clone()),
                ir::ColumnConstraintKind::References(r) => {
                    ir::TableConstraintKind::ForeignKey { columns: vec![c.name.clone()], references: r.clone() }
                }
                _ => continue,
            };
            pending.push(column_constraint(con, kind));
        }
    }
    for con in &ct.constraints {
        if matches!(con.kind, ir::TableConstraintKind::NotNull(_)) {
            continue;
        }
        pending.push(con.clone());
    }
    // LIKE adds its keys after the statement's own, whatever those are.
    let liked = |(name, kind, timing)| ir::TableConstraint { name, kind, timing, reloptions: Vec::new(), include: Vec::new() };
    let (like_checks, like_keys): (Vec<_>, Vec<_>) =
        likes.constraints.into_iter().map(liked).partition(|c| matches!(c.kind, ir::TableConstraintKind::Check(_)));
    pending.extend(like_checks);
    let mut pending = super::keys::merge_keys(pending);
    let foreign_keys = pending.iter().position(|c| matches!(c.kind, ir::TableConstraintKind::ForeignKey { .. })).unwrap_or(pending.len());
    pending.splice(foreign_keys..foreign_keys, like_keys);
    if resolve_not_null {
        let mut occupied: Vec<String> = table.constraints.iter().map(|c| c.name.clone()).collect();
        occupied.extend(table.live_columns().filter(|(_, c)| c.not_null).filter_map(|(_, c)| c.not_null_name.clone()));
        occupied.extend(pending.iter().filter_map(|c| c.name.clone()));
        resolve_not_null_names(catalog, &mut table, &mut occupied);
    } else {
        check_not_null_names(&table)?;
    }
    // Validate expressions now that every column is known.
    let own_type = super::own_type::enter(ct, catalog, &mut table)?;
    let with_own_type = own_type.as_ref().map(|(catalog, _)| Binder::new(catalog, &[]));
    if let Some(own) = &with_own_type {
        own.ddl_role.replace(b.ddl_role.borrow().clone());
        own.new_sequences.replace(b.new_sequences.borrow().clone());
    }
    let b = with_own_type.as_ref().unwrap_or(b);
    for (slot, col) in table.columns.iter().enumerate() {
        if col.generated.is_some() {
            check_generated(b, &table, slot)?;
        }
        if let Some(d) = &col.default
            && col.identity.is_none()
        {
            check_default_binds(b, col, d)?;
        }
    }
    for ir::TableConstraint { name: cname, kind, timing, reloptions, include } in pending {
        if crate::inherit::merge_local_check(b.catalog, &table, &mut inherit, cname.as_deref(), &kind, timing.no_inherit, state)? {
            continue;
        }
        let n = table.constraints.len();
        add_constraint(b, &mut table, cname, &kind, false, &mut taken, (timing, &reloptions, &include))?;
        if timing.no_inherit && table.constraints.len() > n {
            if ct.options.partition_by.is_some() {
                return Err(crate::inherit::no_inherit_on_partitioned(&table.name));
            }
            inherit.no_inherit.extend(table.constraints.last().map(|c| c.name.clone()));
        }
    }
    if resolve_not_null {
        let mut occupied: Vec<String> = table.constraints.iter().map(|c| c.name.clone()).collect();
        occupied.extend(table.live_columns().filter(|(_, c)| c.not_null).filter_map(|(_, c)| c.not_null_name.clone()));
        resolve_not_null_names(catalog, &mut table, &mut occupied);
    }
    check_not_null_names(&table)?;
    for li in &likes.indexes {
        let idx = super::like::build_index(b, &table, li, &mut taken)?;
        table.indexes.push(idx);
    }
    table.has_toast_relation = ct.options.partition_by.is_none() && crate::reloptions::table_needs_toast(&table);
    if !table.has_toast_relation {
        table.toast_reloptions.clear();
    }
    Ok(Some(CreateTablePlan { table, sequences, comments: likes.comments, statistics: likes.statistics, inherit }))
}

/// A column constraint of kind `kind`, as a table constraint.
fn column_constraint(con: &ir::ColumnConstraint, kind: ir::TableConstraintKind) -> ir::TableConstraint {
    ir::TableConstraint { name: con.name.clone(), kind, timing: con.timing, reloptions: con.reloptions.clone(), include: Vec::new() }
}

/// Functions whose result is not immutable: a generation expression may not call them.
const NOT_IMMUTABLE: &[&str] = &[
    "now",
    "current_timestamp",
    "current_date",
    "current_time",
    "localtime",
    "localtimestamp",
    "clock_timestamp",
    "statement_timestamp",
    "transaction_timestamp",
    "timeofday",
    "random",
    "random_normal",
    "gen_random_uuid",
    "uuidv4",
    "uuidv7",
    "nextval",
    "currval",
    "lastval",
    "setval",
    "current_setting",
    "current_user",
    "session_user",
    "current_schema",
    "txid_current",
    "pg_backend_pid",
    "inet_server_addr",
    "inet_server_port",
    "inet_client_addr",
    "inet_client_port",
    "get_current_ts_config",
];

/// Whether an expression over the columns of `table`, bound in `ctx` as `bound`, is not immutable
/// once planned (`contain_mutable_functions_after_planning`), or the error of a constant in it. A
/// call that folding drops does not count: of the whole expression, or of an arm of its `AND`, `OR`
/// and `NOT`.
fn is_mutable_once_planned(b: &Binder, table: &TableDef, expr: &ir::Expr, bound: &crate::plan::Expr, ctx: &Ctx) -> SqlResult<bool> {
    if matches!(crate::fold::check_stored(bound)?, crate::plan::Expr::Const(_)) || !is_not_immutable(b, table, expr, bound, ctx) {
        return Ok(false);
    }
    let arm = |e: &ir::Expr| {
        let (bound, _) = b.quietly(|| b.bind_expr(e, ctx))?;
        is_mutable_once_planned(b, table, e, &bound, ctx)
    };
    match expr {
        ir::Expr::And(left, right) | ir::Expr::Or(left, right) => Ok(arm(left)? || arm(right)?),
        ir::Expr::Not(e) => arm(e),
        _ => Ok(true),
    }
}

/// Whether an expression over the columns of `table`, bound in `ctx` as `bound`, is not immutable
/// as it is written.
fn is_not_immutable(b: &Binder, table: &TableDef, expr: &ir::Expr, bound: &crate::plan::Expr, ctx: &Ctx) -> bool {
    crate::deparse::calls_mutable_builtin(b.catalog, table, expr)
        || expr_calls_non_immutable_builtin(expr)
        || bound_expr_calls_non_immutable(b, bound)
        || casts_text_to_reg(b, expr, ctx)
}

/// Whether an expression casts text to a `reg*` type, which looks the name up when it runs. A
/// constant is looked up once, and an OID needs no lookup.
fn casts_text_to_reg(b: &Binder, expr: &ir::Expr, ctx: &Ctx) -> bool {
    let element = |t: Type| t.element().cloned().unwrap_or(t);
    let mut found = false;
    expr.walk(&mut |e| {
        let ir::Expr::Cast { expr: inner, ty } = e else { return };
        let to_reg = super::resolve_cast_type(b.catalog, ty).is_ok_and(|(t, _)| matches!(element(t.base()), Type::Reg(_)));
        if found || !to_reg {
            return;
        }
        let Ok((value, from)) = b.quietly(|| b.bind_expr(inner, ctx)) else { return };
        found = !matches!(value, crate::plan::Expr::Const(_)) && element(from.base()).category() == 'S';
    });
    found
}

fn expr_calls_non_immutable_builtin(expr: &ir::Expr) -> bool {
    let mut non_immutable = false;
    expr.walk(&mut |e| {
        let ir::Expr::Function(f) = e else { return };
        if NOT_IMMUTABLE.contains(&f.name.base()) {
            non_immutable = true;
        }
    });
    non_immutable
}

/// Resolved user functions must be IMMUTABLE, and so must the builtin ones that only some
/// arguments make so: `to_tsvector(text)` reads a setting. PostgreSQL checks after inlining simple SQL functions;
/// pgmem does not inline here, so it rejects inlinable STABLE SQL functions PostgreSQL accepts.
fn bound_expr_calls_non_immutable(b: &Binder, expr: &crate::plan::Expr) -> bool {
    let call_scalar: crate::plan::ScalarFn = crate::functions::call_scalar;
    let mut non_immutable = false;
    expr.walk(&mut |e| {
        let crate::plan::Expr::Call { func, args } = e else { return };
        non_immutable |= crate::funcs::tsearch::uses_default_config(func);
        if func.name != "user function" || !std::ptr::fn_addr_eq(func.f, call_scalar) {
            return;
        }
        let Some(crate::plan::Expr::Const(Value::Oid(oid))) = args.first() else { return };
        if b.catalog.function_by_oid(*oid).is_some_and(|def| def.volatility != 'i') {
            non_immutable = true;
        }
    });
    non_immutable
}

/// A generation expression's rules: it binds against the row, reads no other generated
/// column and is immutable.
pub(crate) fn check_generated(b: &Binder, table: &TableDef, slot: usize) -> SqlResult<()> {
    let col = &table.columns[slot];
    let Some(g) = &col.generated else { return Ok(()) };
    let level = Level::new(physical_scope(table, &table.name));
    let ctx = Ctx::new(&level).with_clause(Clause::Check);
    let (bound, _) = b.bind_expr(g, &ctx).map_err(|mut e| {
        let column = e.message.strip_prefix("system column ").and_then(|m| m.strip_suffix(" reference in check constraint is invalid"));
        if let Some(column) = column {
            e.message = format!("cannot use system column {column} in column generation expression");
        }
        e
    })?;
    if super::expr::contains_agg(&bound) {
        return Err(super::agg_misuse(Clause::Check, "aggregate functions"));
    }
    for other in &table.columns {
        if other.generated.is_some() && !other.dropped && other.name != col.name && expr_mentions(g, &other.name) {
            return Err(SqlError::new(
                code::INVALID_OBJECT_DEFINITION,
                format!("cannot use generated column \"{}\" in column generation expression", other.name),
            )
            .with_detail("A generated column cannot reference another generated column."));
        }
    }
    if is_mutable_once_planned(b, table, g, &bound, &ctx)? {
        return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, "generation expression is not immutable"));
    }
    Ok(())
}

/// Whether a column definition is a virtual generated column.
fn is_virtual_generated(c: &ColumnDef) -> bool {
    c.generated.is_some() && c.generated_kind == pgmem_ir::GeneratedKind::Virtual
}

/// Whether an expression reads a virtual generated column of `table`.
fn references_virtual(table: &TableDef, e: &ir::Expr) -> bool {
    e.referenced_columns().iter().any(|name| table.columns.iter().any(|c| !c.dropped && c.name == *name && is_virtual_generated(c)))
}

/// Postgres stores generation expressions bound by attribute number and prints them with
/// unqualified column names; strip this table's qualifier so aliases and renames cannot break
/// resolution.
pub(crate) fn normalize_generated_expr(table: &str, e: &mut ir::Expr) {
    e.walk_mut(&mut |x| {
        if let ir::Expr::Column(parts) = x
            && parts.len() >= 2
            && parts[parts.len() - 2] == table
        {
            let last = parts.last().cloned().unwrap_or_default();
            *parts = vec![last];
        }
    });
}

fn expr_mentions(e: &ir::Expr, column: &str) -> bool {
    e.referenced_columns().iter().any(|c| c == column)
}

/// The position in `table.indexes` of the index that `USING INDEX` names, or the error when it
/// can't back a primary key or unique constraint (`transformIndexConstraint`).
pub(crate) fn constraint_index(table: &TableDef, index: &str) -> SqlResult<usize> {
    let pos = table
        .indexes
        .iter()
        .position(|i| i.name == index)
        .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("index \"{index}\" does not exist")))?;
    if table.index_constraint(index).is_some() {
        return Err(SqlError::new(
            code::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("index \"{index}\" is already associated with a constraint"),
        ));
    }
    let idx = &table.indexes[pos];
    if !idx.valid {
        return Err(SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("index \"{index}\" is not valid")));
    }
    let unusable = if !idx.unique {
        Some(format!("\"{index}\" is not a unique index"))
    } else if idx.predicate.is_some() {
        Some(format!("\"{index}\" is a partial index"))
    } else if !idx.exprs.is_empty() {
        Some(format!("index \"{index}\" contains expressions"))
    } else {
        None
    };
    if let Some(msg) = unusable {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, msg)
            .with_detail("Cannot create a primary key or unique constraint using such an index."));
    }
    Ok(pos)
}

/// Adds one constraint (and its backing index) to `table`. `rows` lets ALTER TABLE validate
/// existing data.
pub fn add_constraint(
    b: &Binder,
    table: &mut TableDef,
    cname: Option<String>,
    kind: &ir::TableConstraintKind,
    column_level: bool,
    taken: &mut Vec<String>,
    (timing, reloptions, include): (ir::ConstraintTiming, &[ir::RelOption], &[String]),
) -> SqlResult<()> {
    let catalog = b.catalog;
    let tname = table.name.clone();
    let schema = table.schema.clone();
    let col_index = |t: &TableDef, n: &str| -> SqlResult<usize> { t.column_index(n).ok_or_else(|| key_column_missing(n)) };
    // The names a CHECK or a foreign key avoids: an index that backs no constraint isn't among them.
    let mut constraint_names: Vec<String> = taken.clone();
    constraint_names.extend(table.constraints.iter().map(|c| c.name.clone()));
    constraint_names.extend(table.live_columns().filter(|(_, c)| c.not_null).map(|(_, c)| crate::inherit::not_null_name(table, c)));
    // A key's name is its index's too, so it avoids every index.
    let mut used = constraint_names.clone();
    used.extend(table.indexes.iter().map(|i| i.name.clone()));
    // A key constraint's index is a relation: its name clashes with any relation first.
    if let Some(n) = &cname
        && matches!(kind, ir::TableConstraintKind::PrimaryKey(_) | ir::TableConstraintKind::Unique { .. })
        && (table.indexes.iter().any(|i| &i.name == n) || catalog.relation(&schema, n).is_some())
    {
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{n}\" already exists")));
    }
    if let Some(n) = &cname
        && (table.has_constraint(n) || table.live_columns().any(|(_, c)| c.not_null && crate::inherit::not_null_name(table, c) == *n))
    {
        return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("constraint \"{n}\" for relation \"{tname}\" already exists")));
    }
    match kind {
        ir::TableConstraintKind::Exclude { method, elements, opclasses, predicate } => {
            let method = method.clone().unwrap_or_else(|| "btree".into());
            add_exclusion(
                b,
                table,
                cname,
                &method,
                (elements.clone(), opclasses),
                predicate.clone(),
                None,
                taken,
                &used,
                (timing, reloptions, include),
            )?;
        }
        ir::TableConstraintKind::Temporal { primary, columns } => {
            let n = columns.len();
            let elements: Vec<(ir::Expr, String)> = columns
                .iter()
                .enumerate()
                .map(|(i, c)| (ir::Expr::Column(vec![c.clone()]), if i + 1 == n { "&&" } else { "=" }.to_owned()))
                .collect();
            for c in columns {
                col_index(table, c)?;
            }
            if *primary {
                if table.primary_key().is_some() || table.constraints.iter().any(|c| c.contype() == 'p') {
                    return Err(SqlError::new(
                        code::INVALID_TABLE_DEFINITION,
                        format!("multiple primary keys for table \"{tname}\" are not allowed"),
                    ));
                }
                for c in columns {
                    let slot = col_index(table, c)?;
                    table.columns[slot].not_null = true;
                }
            }
            add_exclusion(b, table, cname, "gist", (elements, &[]), None, Some(*primary), taken, &used, (timing, reloptions, include))?;
        }
        ir::TableConstraintKind::NotNull(_) => {
            return Err(SqlError::internal("NOT NULL constraints are handled before add_constraint"));
        }
        ir::TableConstraintKind::UsingIndex { primary, index } => {
            let pos = constraint_index(table, index)?;
            let idx = &table.indexes[pos];
            if *primary && table.primary_key().is_some() {
                return Err(SqlError::new(
                    code::INVALID_TABLE_DEFINITION,
                    format!("multiple primary keys for table \"{tname}\" are not allowed"),
                ));
            }
            let name = cname.unwrap_or_else(|| index.clone());
            // The index's own name isn't compared with the constraints' until `pg_constraint` gets its row.
            if constraint_names.contains(&name) {
                return Err(SqlError::new(
                    code::UNIQUE_VIOLATION,
                    "duplicate key value violates unique constraint \"pg_constraint_conrelid_contypid_conname_index\"",
                )
                .with_detail(format!("Key (conrelid, contypid, conname)=({}, 0, {name}) already exists.", table.oid)));
            }
            let columns = idx.columns.clone();
            let nulls_not_distinct = idx.nulls_not_distinct;
            if *primary {
                for &i in &columns {
                    table.columns[i].not_null = true;
                }
            }
            table.indexes[pos].name.clone_from(&name);
            table.indexes[pos].primary = *primary;
            taken.push(name.clone());
            let ckind =
                if *primary { ConstraintKind::PrimaryKey { columns } } else { ConstraintKind::Unique { columns, nulls_not_distinct } };
            table.constraints.push(Constraint {
                oid: 0,
                name,
                kind: ckind,
                deferrable: timing.deferrable,
                initially_deferred: timing.initially_deferred,
                validated: true,
            });
        }
        ir::TableConstraintKind::PrimaryKey(cols) | ir::TableConstraintKind::Unique { columns: cols, .. } => {
            let primary = matches!(kind, ir::TableConstraintKind::PrimaryKey(_));
            if primary && table.primary_key().is_some() {
                return Err(SqlError::new(
                    code::INVALID_TABLE_DEFINITION,
                    format!("multiple primary keys for table \"{tname}\" are not allowed"),
                ));
            }
            let idx_cols = cols.iter().map(|c| col_index(table, c)).collect::<SqlResult<Vec<_>>>()?;
            if idx_cols.iter().any(|&i| is_virtual_generated(&table.columns[i])) {
                let what = if primary { "primary keys" } else { "unique constraints" };
                return Err(SqlError::feature_not_supported(format!("{what} on virtual generated columns are not supported")));
            }
            let include_cols = include.iter().map(|c| col_index(table, c)).collect::<SqlResult<Vec<_>>>()?;
            let nulls_not_distinct = matches!(kind, ir::TableConstraintKind::Unique { nulls_not_distinct: true, .. });
            if primary {
                for &i in &idx_cols {
                    table.columns[i].not_null = true;
                }
            }
            // The default name lists the INCLUDE columns after the key columns.
            let names = index_name_columns(cols.iter().cloned(), include);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let name = cname.unwrap_or_else(|| {
                choose_name(catalog, &schema, &used, &tname, if primary { &[] } else { &names }, if primary { "pkey" } else { "key" })
            });
            taken.push(name.clone());
            table.indexes.push(IndexDef {
                method: "btree".into(),
                opclasses: Vec::new(),
                key_options: Vec::new(),
                oid: 0,
                name: name.clone(),
                columns: idx_cols.clone(),
                exprs: Vec::new(),
                include: include_cols,
                unique: true,
                primary,
                nulls_not_distinct,
                predicate: None,
                clustered: false,
                stattargets: Vec::new(),
                replica: false,
                reloptions: crate::reloptions::create(crate::reloptions::Target::Index(Some("btree")), reloptions)?,
                valid: true,
                ready: true,
            });
            let ckind = if primary {
                ConstraintKind::PrimaryKey { columns: idx_cols }
            } else {
                ConstraintKind::Unique { columns: idx_cols, nulls_not_distinct }
            };
            table.constraints.push(Constraint {
                oid: 0,
                name,
                kind: ckind,
                deferrable: timing.deferrable,
                initially_deferred: timing.initially_deferred,
                validated: true,
            });
        }
        ir::TableConstraintKind::Check(e) => {
            check_expr_binds(b, table, e, Clause::Check)?;
            // Postgres names a CHECK after its column when the expression references exactly one
            // column of the table, wherever the constraint was written.
            let _ = column_level;
            let cols: Vec<String> =
                e.referenced_columns().into_iter().filter(|c| c == "tableoid" || table.column_index(c).is_some()).collect();
            let only: Vec<&str> = match cols.as_slice() {
                [only] => vec![only.as_str()],
                _ => Vec::new(),
            };
            let name = cname.unwrap_or_else(|| choose_constraint_name(catalog, table, &only, "check", &constraint_names));
            taken.push(name.clone());
            let mut expr = e.clone();
            store_regclass_literals(catalog, &Type::Bool, &mut expr);
            table.constraints.push(Constraint {
                oid: 0,
                name,
                kind: ConstraintKind::Check { expr },
                deferrable: false,
                initially_deferred: false,
                validated: !timing.not_valid,
            });
        }
        ir::TableConstraintKind::ForeignKey { columns, references } => {
            let missing = |c: &str| {
                SqlError::undefined_column(&format!("\"{c}\" referenced in foreign key constraint"))
                    .about(pgmem_types::ErrorRef::Target(c.to_owned()))
            };
            let local = columns.iter().map(|c| table.column_index(c).ok_or_else(|| missing(c))).collect::<SqlResult<Vec<_>>>()?;
            // A reference to the table itself (which isn't in the catalog yet when creating).
            let self_ref = references.table.base() == tname
                && match references.table.0.as_slice() {
                    [_] => catalog.lookup_relation(&references.table)?.is_none_or(|r| r.oid() == table.oid && table.oid != 0),
                    [s, _] | [_, s, _] => catalog.resolve_schema_name(s) == schema,
                    _ => false,
                };
            let parent: TableDef = if self_ref { table.clone() } else { (*catalog.lookup_table(&references.table)?).clone() };
            let delete_set_columns = references
                .delete_set_columns
                .iter()
                .map(|c| {
                    table.column_index(c).filter(|i| local.contains(i)).ok_or_else(|| {
                        SqlError::new(
                            code::INVALID_COLUMN_REFERENCE,
                            format!("column \"{c}\" referenced in ON DELETE SET action must be part of foreign key"),
                        )
                    })
                })
                .collect::<SqlResult<Vec<_>>>()?;
            let ref_name = parent.name.clone();
            let ref_q = QualName::new(&parent.schema, &parent.name);
            let ref_cols = if references.columns.is_empty() {
                // Not that of a partitioned table with partitions that lack it.
                let unusable = parent.indexes.iter().any(|i| i.primary && !i.valid);
                parent.primary_key().filter(|_| !unusable).map(<[usize]>::to_vec).ok_or_else(|| {
                    SqlError::new(code::UNDEFINED_OBJECT, format!("there is no primary key for referenced table \"{ref_name}\""))
                })?
            } else {
                references
                    .columns
                    .iter()
                    .map(|c| {
                        parent
                            .column_index(c)
                            .ok_or_else(|| SqlError::undefined_column(&format!("\"{c}\" referenced in foreign key constraint")))
                    })
                    .collect::<SqlResult<Vec<_>>>()?
            };
            if ref_cols.iter().enumerate().any(|(i, c)| ref_cols[..i].contains(c)) {
                return Err(SqlError::new(code::INVALID_FOREIGN_KEY, "foreign key referenced-columns list must not contain duplicates"));
            }
            let primary = references.columns.is_empty();
            if parent.fk_key_deferrable(&ref_cols, primary) {
                let what = if primary { "primary key" } else { "unique constraint" };
                return Err(SqlError::new(
                    code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("cannot use a deferrable {what} for referenced table \"{ref_name}\""),
                ));
            }
            let Some(ref_index) = parent.fk_index(&ref_cols, primary).map(|i| i.oid) else {
                return Err(SqlError::new(
                    code::INVALID_FOREIGN_KEY,
                    format!("there is no unique constraint matching given keys for referenced table \"{ref_name}\""),
                ));
            };
            // Not for a table that is being created, which has no owner yet: it will be the current role's.
            if let Some(env) = &*b.ddl_role.borrow()
                && !(self_ref && catalog.owner(parent.oid).is_none())
            {
                crate::roles::check_references(catalog, env, &parent, &ref_cols)?;
            }
            if local.iter().any(|&i| is_virtual_generated(&table.columns[i])) {
                return Err(SqlError::feature_not_supported("foreign key constraints on virtual generated columns are not supported"));
            }
            if ref_cols.len() != local.len() {
                return Err(SqlError::new(
                    code::INVALID_FOREIGN_KEY,
                    "number of referencing and referenced columns for foreign key disagree",
                ));
            }
            let names: Vec<&str> = columns.iter().map(String::as_str).collect();
            let name = cname.unwrap_or_else(|| choose_constraint_name(catalog, table, &names, "fkey", &constraint_names));
            for (l, r) in local.iter().zip(&ref_cols) {
                let (lt, rt) = (&table.columns[*l].ty, &parent.columns[*r].ty);
                if !crate::funcs::key_comparable(lt, rt) {
                    return Err(incompatible_keys(&name, &table.columns[*l], &parent.columns[*r]));
                }
                let collation = |t: &TableDef, slot: usize| column_collation_oid(&t.columns[slot].ty, t.columns[slot].collation);
                let (lc, rc) = (collation(table, *l), collation(&parent, *r));
                if lc != rc && [lc, rc].iter().any(|c| catalog.collation_by_oid(*c).is_some_and(|c| !c.deterministic)) {
                    let shown = |oid| crate::collation::names(catalog, oid).map(|(_, n)| n).unwrap_or_default();
                    return Err(SqlError::new(
                        code::COLLATION_MISMATCH,
                        format!("foreign key constraint \"{name}\" cannot be implemented"),
                    )
                    .with_detail(format!(
                        "Key columns \"{}\" of the referencing table and \"{}\" of the referenced table have incompatible collations: \
                         \"{}\" and \"{}\".  If either collation is nondeterministic, then both collations have to be the same.",
                        table.columns[*l].name,
                        parent.columns[*r].name,
                        shown(lc),
                        shown(rc)
                    )));
                }
            }
            taken.push(name.clone());
            table.constraints.push(Constraint {
                oid: 0,
                name,
                kind: ConstraintKind::ForeignKey {
                    columns: local,
                    ref_table: ref_q,
                    ref_columns: ref_cols,
                    on_delete: fk_action(references.on_delete),
                    on_update: fk_action(references.on_update),
                    match_full: references.match_full,
                    delete_set_columns,
                    ref_index,
                },
                deferrable: timing.deferrable,
                initially_deferred: timing.initially_deferred,
                validated: !timing.not_valid,
            });
        }
    }
    Ok(())
}

/// Whether a new NOT NULL constraint can merge with the one `column` has
/// (`AdjustNotNullInheritance`), also when a parent's reaches a child.
pub(crate) fn check_not_null_merge(table: &TableDef, column: &ColumnDef, new: ir::ConstraintTiming) -> SqlResult<()> {
    let (name, table) = (crate::inherit::not_null_name(table, column), &table.name);
    let refused = |message: String, hint: &str| Err(SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, message).with_hint(hint));
    if column.not_null_no_inherit != new.no_inherit {
        return refused(
            format!("cannot change NO INHERIT status of NOT NULL constraint \"{name}\" on relation \"{table}\""),
            "You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.",
        );
    }
    if !new.not_valid && !column.not_null_validated {
        return refused(
            format!("incompatible NOT VALID constraint \"{name}\" on relation \"{table}\""),
            "You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.",
        );
    }
    Ok(())
}

/// The error for a foreign key `name` from column `from` to `to`, whose types have no `=`.
pub(crate) fn incompatible_keys(name: &str, from: &ColumnDef, to: &ColumnDef) -> SqlError {
    SqlError::datatype_mismatch(format!("foreign key constraint \"{name}\" cannot be implemented")).with_detail(format!(
        "Key columns \"{}\" of the referencing table and \"{}\" of the referenced table are of incompatible types: {} and {}.",
        from.name,
        to.name,
        from.ty.name(),
        to.ty.name()
    ))
}

/// Checks the foreign keys that use column `slot` of `def`, which has a new type: Postgres makes
/// them again.
fn check_retyped_keys(catalog: &Catalog, def: &TableDef, slot: usize) -> SqlResult<()> {
    let own = def.qualified();
    for table in catalog.tables() {
        let table: &TableDef = if table.oid == def.oid { def } else { table };
        for con in &table.constraints {
            let ConstraintKind::ForeignKey { columns, ref_table, ref_columns, .. } = &con.kind else { continue };
            let Some(parent) = (if *ref_table == own { Some(def) } else { catalog.table_q(ref_table).map(|t| &**t) }) else { continue };
            // Between two columns of one table both may be about to change.
            if (table.oid == def.oid) == (parent.oid == def.oid) {
                continue;
            }
            for (l, r) in columns.iter().zip(ref_columns) {
                let changed = if table.oid == def.oid { l } else { r };
                let (from, to) = (&table.columns[*l], &parent.columns[*r]);
                if *changed == slot && !crate::funcs::key_comparable(&from.ty, &to.ty) {
                    return Err(incompatible_keys(&con.name, from, to));
                }
            }
        }
    }
    Ok(())
}

/// Reads the CHECK constraints and index expressions of `def` that use column `slot`, whose type
/// changed, again from what they print as with the table as it was, `old`, as Postgres makes them again: the
/// conversions the old type needed stay (`x >= 0` of a numeric becomes `x >= (0)::numeric`). One that lost none
/// stays as it is written, which is what a child's constraint of the same name is compared with. A `reg*`
/// constant prints as the name of its object on the current search path; `qualify_shared_in_table` stores its
/// OID again.
fn reread_expressions(catalog: &Catalog, old: &TableDef, def: &mut TableDef, slot: usize) {
    let new = def.clone();
    let reread = |e: &mut ir::Expr| {
        let prints = |e: &ir::Expr| crate::deparse::deparse_expr(catalog, &new, e).ok();
        if !crate::deparse::columns_read(catalog, old, e).contains(&slot) {
            return;
        }
        super::operator::look_up_again(catalog, e);
        if let Some(read) = crate::deparse::reread(catalog, old, e)
            && prints(&read).is_none_or(|text| prints(e) != Some(text))
        {
            *e = read;
        }
    };
    for con in &mut def.constraints {
        if let ConstraintKind::Check { expr } = &mut con.kind {
            reread(expr);
        }
    }
    for index in &mut def.indexes {
        index.exprs.iter_mut().chain(&mut index.predicate).for_each(reread);
    }
}

/// The types and type modifiers a view, materialized view or `CREATE TABLE AS` stores for the columns of
/// `query`, which bound to `bound` and has its `(expr).*` expanded. The deparser's analysis knows the
/// modifiers the binder doesn't (`COALESCE`, `CASE`, subqueries); the binder's stay where the two type a
/// column differently. `transitions` are the transition tables the query may read.
pub(crate) fn stored_column_types(
    catalog: &Catalog,
    query: &ir::Query,
    context: &QueryContext,
    bound: &[crate::plan::OutCol],
    transitions: &[crate::transition::TransitionTable],
) -> Vec<(Type, i32)> {
    let analyzed = crate::deparse::view_column_types(catalog, query, context, transitions);
    let column_type = |(i, c): (usize, &crate::plan::OutCol)| {
        let ty = if c.ty == Type::Unknown { Type::Text } else { c.ty.clone() };
        let typmod = analyzed.get(i).filter(|(t, _)| *t == ty && analyzed.len() == bound.len()).map_or(c.typmod, |(_, m)| *m);
        (ty, typmod)
    };
    bound.iter().enumerate().map(column_type).collect()
}

pub fn bind_create_view(b: &Binder, cv: &ir::CreateView) -> SqlResult<ViewDef> {
    let schema = b.catalog.creation_schema(&cv.name)?;
    let name = cv.name.base().to_owned();
    let top = Level::new(Scope::default());
    let ctx = Ctx::new(&top);
    let bound = b.bind_query(&cv.query, &ctx)?;
    let mut columns: Vec<String> = bound.columns.iter().map(|c| c.name.clone()).collect();
    if cv.columns.len() > columns.len() {
        return Err(SqlError::syntax("CREATE VIEW specifies more column names than columns"));
    }
    for (c, n) in columns.iter_mut().zip(&cv.columns) {
        *c = n.clone();
    }
    if b.params.borrow().iter().any(|_| true) {
        return Err(SqlError::new(code::UNDEFINED_PARAMETER, "there is no parameter $1"));
    }
    let context = QueryContext::new(b.catalog);
    // `WITH [LOCAL | CASCADED] CHECK OPTION` is the `check_option` option appended last.
    let mut opts = cv.reloptions.clone();
    if cv.check_option {
        let value = if cv.check_local { "local" } else { "cascaded" };
        opts.push(ir::RelOption { namespace: None, name: "check_option".into(), value: Some(value.into()) });
    }
    let reloptions = crate::reloptions::create(crate::reloptions::Target::View, &opts)?;
    let check_option = reloptions.iter().any(|o| o.starts_with("check_option="));
    let mut query = (*cv.query).clone();
    crate::fielddeps::expand_stars(b.catalog, &mut query);
    crate::usertypes::store_relations(&mut query, b.catalog);
    let column_types = stored_column_types(b.catalog, &query, &context, &bound.columns, &[]);
    let constants = crate::enum_labels::store_reg_constants(b.catalog, &mut query)?;
    let def = ViewDef { oid: 0, schema, name, columns, column_types, query, constants, context, check_option, reloptions };
    if check_option {
        crate::views::check_option_allowed(b.catalog, &def)?;
    }
    Ok(def)
}

pub fn bind_create_index(b: &Binder, ci: &ir::CreateIndex) -> SqlResult<Option<(QualName, IndexDef)>> {
    let catalog = b.catalog;
    let table = catalog.lookup_table(&ci.table)?;
    let tname = table.name.clone();
    let method = ci.method.as_deref().unwrap_or("btree");
    if crate::opclass::method_oid(method).is_none() {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("access method \"{method}\" does not exist")));
    }
    let (can_unique, can_multi, can_include) = crate::opclass::capabilities(method);
    if ci.unique && !can_unique {
        return Err(SqlError::feature_not_supported(format!("access method \"{method}\" does not support unique indexes")));
    }
    if ci.columns.len() > 1 && !can_multi {
        return Err(SqlError::feature_not_supported(format!("access method \"{method}\" does not support multicolumn indexes")));
    }
    if !ci.include.is_empty() && !can_include {
        return Err(SqlError::feature_not_supported(format!("access method \"{method}\" does not support included columns")));
    }
    let mut columns = Vec::new();
    let mut exprs = Vec::new();
    let mut names = Vec::new();
    let mut key_types = Vec::new();
    let mut key_options = Vec::new();
    let mut keys = Vec::new();
    let mut immutable = true;
    for key in &ci.columns {
        // `key COLLATE name` is not part of the key: it sets the index's collation for it.
        let (inner, explicit) = split_collate(&key.expr);
        keys.push(inner.clone());
        let ty = match inner {
            ir::Expr::Column(parts) if parts.len() == 1 => {
                let idx = table.column_index(&parts[0]).ok_or_else(|| SqlError::undefined_column(&format!("\"{}\"", parts[0])))?;
                columns.push(idx);
                names.push(parts[0].clone());
                table.columns[idx].ty.clone()
            }
            e => {
                let level = Level::new(physical_scope(&table, &table.name));
                let ctx = Ctx::new(&level).with_clause(Clause::IndexKey);
                let (bound, ty) = b.bind_expr(e, &ctx)?;
                immutable &= !is_mutable_once_planned(b, &table, e, &bound, &ctx)?;
                exprs.push(e.clone());
                names.push(super::like::index_key_name(e));
                ty
            }
        };
        let inherent = key_collation(b.catalog, &table, &ty, inner);
        let (collation, shown_collation) = match explicit {
            Some(name) => {
                crate::collation::resolve_for_column(b.catalog, &ty, name)?;
                let oid = crate::collation::lookup(b.catalog, name)?;
                (oid, oid != inherent)
            }
            None => (inherent, false),
        };
        key_options.push(IndexKeyOptions { desc: key.desc, nulls_first: key.nulls_first.unwrap_or(key.desc), collation, shown_collation });
        key_types.push(ty);
    }
    if !immutable {
        return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, "functions in index expression must be marked IMMUTABLE"));
    }
    let include = ci
        .include
        .iter()
        .map(|n| table.column_index(n).ok_or_else(|| SqlError::undefined_column(&format!("\"{n}\""))))
        .collect::<SqlResult<Vec<_>>>()?;
    if keys.iter().any(|e| references_virtual(&table, e))
        || include.iter().any(|&i| is_virtual_generated(&table.columns[i]))
        || ci.predicate.as_ref().is_some_and(|p| references_virtual(&table, p))
    {
        return Err(SqlError::feature_not_supported("indexes on virtual generated columns are not supported"));
    }
    if !exprs.is_empty() {
        // Mixed column/expression keys: treat all keys as expressions.
        exprs = keys;
        columns.clear();
    }
    if let Some(p) = &ci.predicate {
        let level = Level::new(physical_scope(&table, &table.name));
        let ctx = Ctx::new(&level).with_clause(Clause::IndexPredicate);
        let (bound, _) = b.bind_expr(p, &ctx)?;
        if is_mutable_once_planned(b, &table, p, &bound, &ctx)? {
            return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, "functions in index predicate must be marked IMMUTABLE"));
        }
    }
    let opclasses = key_types
        .iter()
        .zip(&ci.opclasses)
        .map(|(ty, oc)| crate::opclass::resolve(catalog, method, ty, oc.as_ref()))
        .collect::<SqlResult<Vec<_>>>()?;
    // Like Postgres, the sort options are checked once the operator classes are known.
    for key in &ci.columns {
        if key.desc && method != "btree" {
            return Err(SqlError::feature_not_supported(format!("access method \"{method}\" does not support ASC/DESC options")));
        }
        if key.nulls_first.is_some() && method != "btree" {
            return Err(SqlError::feature_not_supported(format!("access method \"{method}\" does not support NULLS FIRST/LAST options")));
        }
    }
    let reloptions = crate::reloptions::create(crate::reloptions::Target::Index(Some(method)), &ci.reloptions)?;
    let name = match &ci.name {
        Some(n) => {
            if catalog.relation(&table.schema, n).is_some() {
                if ci.if_not_exists {
                    return Ok(None);
                }
                return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{n}\" already exists")));
            }
            n.clone()
        }
        None => {
            let names = index_name_columns(names, &ci.include);
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            catalog.choose_relation_name(&table.schema, &tname, &refs, "idx", &[])
        }
    };
    Ok(Some((
        table.qualified(),
        IndexDef {
            method: method.to_owned(),
            opclasses,
            key_options,
            oid: 0,
            name,
            columns,
            exprs,
            include,
            unique: ci.unique,
            primary: false,
            nulls_not_distinct: ci.nulls_not_distinct,
            predicate: ci.predicate.clone(),
            clustered: false,
            stattargets: Vec::new(),
            replica: false,
            reloptions,
            valid: true,
            ready: true,
        },
    )))
}

pub fn bind_create_sequence(b: &Binder, cs: &ir::CreateSequence) -> SqlResult<Option<SequenceDef>> {
    let schema = b.catalog.creation_schema(&cs.name)?;
    crate::temp_schema::check_schema(cs.temporary, &schema)?;
    let name = cs.name.base().to_owned();
    if b.catalog.relation(&schema, &name).is_some() {
        if cs.if_not_exists {
            return Ok(None);
        }
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists")));
    }
    let mut seq = SequenceDef::new(schema.clone(), name, Type::Int8);
    crate::sequences::apply_options(b.catalog, &mut seq, &cs.options, true)?;
    if let Some(Some(owner)) = &cs.options.owned_by {
        seq.owned_by = Some(crate::sequences::resolve_owner(b.catalog, &schema, owner)?);
    }
    Ok(Some(seq))
}

/// The sequence behind identity column `column` of `table` (of type `ty`), named like
/// Postgres does (`table_column_seq`).
pub fn identity_sequence(
    catalog: &Catalog,
    schema: &str,
    table: &str,
    column: &str,
    ty: &Type,
    options: &ir::SequenceOptions,
    taken: &mut Vec<String>,
) -> SqlResult<SequenceDef> {
    if !matches!(ty, Type::Int2 | Type::Int4 | Type::Int8) {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "identity column type must be smallint, integer, or bigint"));
    }
    let name = choose_name(catalog, schema, taken, table, &[column], "seq");
    taken.push(name.clone());
    let mut seq = SequenceDef::new(schema, name, ty.clone());
    crate::sequences::apply_options(catalog, &mut seq, options, true)?;
    seq.owned_by = Some((table.to_owned(), column.to_owned()));
    seq.identity = true;
    Ok(seq)
}

/// Result of analyzing one ALTER TABLE action.
pub enum AlterOutcome {
    /// Replace the table definition; optionally append a slot initialized to the value per
    /// existing row, or check existing rows against new rules.
    Replace {
        def: Box<TableDef>,
        rename_from: Option<QualName>,
        sequences: Vec<SequenceDef>,
        validate: Validation,
    },
    Nothing,
}

/// Data checks ALTER TABLE must run against existing rows.
pub enum Validation {
    None,
    /// Every row must be non-NULL in this slot.
    NotNull(usize),
    /// Every row must satisfy the named CHECK / be unique / have parents.
    Constraint(String),
    /// ALTER COLUMN TYPE: convert this slot.
    ConvertColumn {
        slot: usize,
        using: Option<Box<ir::Expr>>,
    },
}

/// An action its `IF [NOT] EXISTS` turns into a NOTICE (none in a CASCADE's own drops).
fn skip_action(state: &crate::eval::StatementState, code: &'static str, message: String) -> AlterOutcome {
    if !state.quiet_skips.get() {
        state.notices.borrow_mut().push(crate::session::Notice { severity: "NOTICE", code, message });
    }
    AlterOutcome::Nothing
}

/// `ALTER TABLE ... ADD COLUMN`.
fn add_column_action(
    b: &Binder,
    table: &TableDef,
    mut def: TableDef,
    if_not_exists: bool,
    column: &ir::ColumnDef,
    state: &crate::eval::StatementState,
) -> SqlResult<AlterOutcome> {
    let tname = table.name.clone();
    if def.column_index(&column.name).is_some() {
        if if_not_exists {
            let message = format!("column \"{}\" of relation \"{tname}\" already exists, skipping", column.name);
            return Ok(skip_action(state, code::DUPLICATE_COLUMN, message));
        }
        return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{}\" of relation \"{tname}\" already exists", column.name)));
    }
    // Analyze the column through a one-column CREATE TABLE to reuse all the rules (a
    // generation expression and CHECKs are checked against the whole table afterwards).
    let mut probe_column = column.clone();
    let generated = probe_column.constraints.iter().find_map(|c| match &c.kind {
        ir::ColumnConstraintKind::Generated { expr, kind } => {
            let mut expr = expr.clone();
            normalize_generated_expr(&tname, &mut expr);
            Some((expr, *kind))
        }
        _ => None,
    });
    probe_column.constraints.retain(|c| !matches!(c.kind, ir::ColumnConstraintKind::Generated { .. } | ir::ColumnConstraintKind::Check(_)));
    let ct = ir::CreateTable {
        name: ir::ObjectName(vec![table.schema.clone(), format!("{tname}__pgmem_add")]),
        if_not_exists: false,
        temporary: false,
        columns: vec![probe_column],
        constraints: vec![],
        as_query: None,
        options: ir::CreateTableOptions::default(),
    };
    let probe = bind_create_table(b, &ct, state, false)?.ok_or_else(|| SqlError::internal("ALTER TABLE ADD COLUMN analysis"))?;
    let mut col = probe.table.columns.into_iter().next().ok_or_else(|| SqlError::internal("no column"))?;
    if crate::rowtype_deps::contains_rowtype(b.catalog, &col.ty, crate::catalog_views::rowtype_oid_of(def.oid)) {
        return Err(crate::rowtype_deps::self_member(&tname));
    }
    if col.not_null && col.not_null_no_inherit && b.catalog.is_partitioned(def.oid) {
        return Err(SqlError::feature_not_supported("not-null constraints on partitioned tables cannot be NO INHERIT"));
    }
    let column_extra: Vec<String> = column.constraints.iter().filter_map(|c| c.name.clone()).collect();
    if col.not_null {
        if let Some(name) = &col.not_null_name {
            let mut collisions = column_extra.iter().filter(|n| *n != name).cloned().collect::<Vec<_>>();
            collisions.extend(def.constraints.iter().map(|c| c.name.clone()));
            collisions.extend(def.live_columns().filter(|(_, c)| c.not_null).map(|(_, c)| crate::inherit::not_null_name(&def, c)));
            if collisions.contains(name) {
                return Err(SqlError::new(
                    code::DUPLICATE_OBJECT,
                    format!("constraint \"{name}\" for relation \"{tname}\" already exists"),
                ));
            }
        } else {
            let mut occupied: Vec<String> = column_extra;
            occupied.extend(def.constraints.iter().map(|c| c.name.clone()));
            occupied.extend(def.live_columns().filter(|(_, c)| c.not_null).map(|(_, c)| crate::inherit::not_null_name(&def, c)));
            let name = choose_not_null_name(b.catalog, &def.schema, &def.name, &col.name, &mut occupied);
            col.not_null_name = Some(name);
        }
    }
    if generated.is_some() && col.default.is_some() {
        return Err(SqlError::syntax(format!(
            "both default and generation expression specified for column \"{}\" of table \"{tname}\"",
            col.name
        )));
    }
    if let Some((expr, kind)) = &generated {
        col.generated = Some(expr.clone());
        col.generated_kind = *kind;
    }
    let mut sequences = probe.sequences;
    for s in &mut sequences {
        s.name = s.name.replacen(&format!("{tname}__pgmem_add"), &tname, 1);
        s.owned_by = Some((tname.clone(), col.name.clone()));
        if let Some(ir::Expr::Function(f)) = &mut col.default
            && f.name.base() == "nextval"
        {
            **f = nextval_call(&s.schema, &s.name);
        }
    }
    // The column's CHECKs can name its sequence.
    b.new_sequences.replace(sequence_names(&sequences));
    // Existing rows read the new column as its default when the default is a constant
    // (Postgres' fast default); volatile defaults force a rewrite. A virtual generated
    // column is evaluated when read, unless NOT NULL must be checked on existing rows.
    let generated_needs_rewrite = generated.as_ref().is_some_and(|(_, kind)| *kind == pgmem_ir::GeneratedKind::Stored || col.not_null);
    // A domain's constraints are checked on the value of each row.
    let checked = generated.is_none() && crate::rowtype_deps::domain_has_constraints(b.catalog, &col.ty);
    let mut needs_rewrite = col.default.as_ref().is_some_and(|d| !is_constant_expr(d)) || generated_needs_rewrite || checked;
    if !needs_rewrite && let Some(d) = &col.default {
        let empty = Level::new(Scope::default());
        let ctx = Ctx::new(&empty);
        let (e, t) = b.bind_expr(d, &ctx)?;
        let e = super::expr::convert_constants(super::coerce_assignment(b, e, &t, &col.ty, col.typmod, &col.name)?)?;
        // A partitioned table holds no rows of its own: only its partitions get the fast
        // default (the ALTER recurses into them).
        match e {
            crate::plan::Expr::Const(v) if !b.catalog.is_partitioned(def.oid) => col.missing = v,
            crate::plan::Expr::Const(_) => {}
            // Literals that bind to more than a constant (a domain's check): evaluated once, when the action runs.
            _ => needs_rewrite = true,
        }
    }
    if crate::reloptions::column_needs_toast(&col) && !b.catalog.is_partitioned(def.oid) {
        def.has_toast_relation = true;
    }
    def.columns.push(col);
    let slot = def.columns.len() - 1;
    check_generated(b, &def, slot)?;
    let mut taken = Vec::new();
    let mut constraints = Vec::new();
    for con in &column.constraints {
        let kind = match &con.kind {
            ir::ColumnConstraintKind::PrimaryKey => ir::TableConstraintKind::PrimaryKey(vec![column.name.clone()]),
            ir::ColumnConstraintKind::Unique { nulls_not_distinct } => {
                ir::TableConstraintKind::Unique { columns: vec![column.name.clone()], nulls_not_distinct: *nulls_not_distinct }
            }
            ir::ColumnConstraintKind::Check(e) => ir::TableConstraintKind::Check(e.clone()),
            ir::ColumnConstraintKind::References(r) => {
                ir::TableConstraintKind::ForeignKey { columns: vec![column.name.clone()], references: r.clone() }
            }
            _ => continue,
        };
        constraints.push(column_constraint(con, kind));
    }
    for con in super::keys::merge_keys(constraints) {
        add_constraint(b, &mut def, con.name, &con.kind, true, &mut taken, (con.timing, &con.reloptions, &con.include))?;
    }
    let validate = if needs_rewrite {
        Validation::ConvertColumn { slot, using: generated.map(|(expr, _)| Box::new(expr)) }
    } else if def.columns[slot].not_null && def.columns[slot].missing.is_null() {
        Validation::NotNull(slot)
    } else {
        Validation::None
    };
    Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences, validate })
}

/// SET / DROP DEFAULT are not for a column whose value comes from elsewhere (`ATExecColumnDefault`).
fn check_no_other_default(column: &pgmem_catalog::ColumnDef, table: &str, set: bool) -> SqlResult<()> {
    let refuse = |what: &str| SqlError::syntax(format!("column \"{}\" of relation \"{table}\" is {what} column", column.name));
    let hint = |e: SqlError, action: &str| e.with_hint(format!("Use ALTER TABLE ... ALTER COLUMN ... {action} instead."));
    if column.identity.is_some() {
        let e = refuse("an identity");
        return Err(if set { e } else { hint(e, "DROP IDENTITY") });
    }
    if column.generated.is_some() {
        let e = refuse("a generated");
        return Err(match column.generated_kind {
            // A virtual column cannot become a plain one.
            pgmem_ir::GeneratedKind::Virtual if !set => e,
            _ => hint(e, if set { "SET EXPRESSION" } else { "DROP EXPRESSION" }),
        });
    }
    Ok(())
}

/// What `ALTER COLUMN ... TYPE` gives the column.
pub(crate) struct NewColumnType {
    slot: usize,
    ty: Type,
    typmod: i32,
    collation: Option<pgmem_catalog::Oid>,
}

/// Whether only an explicit cast, if any, converts `from` to `to`.
fn explicit_only(from: &Type, to: &Type) -> bool {
    matches!(crate::cast::cast_context(from, to), None | Some(crate::cast::CoercionContext::Explicit))
}

fn no_generated_cast(what: &str, column: &str, ty: &Type) -> SqlError {
    SqlError::datatype_mismatch(format!("{what}column \"{column}\" cannot be cast automatically to type {}", ty.name()))
}

/// Checks the column, type, collation and `USING` of `ALTER COLUMN ... TYPE`: what PostgreSQL does
/// while it prepares the statement (`ATPrepAlterColumnType`), before it looks at the tables below.
pub(crate) fn bind_new_type(
    b: &Binder,
    table: &TableDef,
    column: &str,
    ty: &ir::TypeName,
    collation: Option<&ir::ObjectName>,
    using: Option<&ir::Expr>,
) -> SqlResult<NewColumnType> {
    let tname = &table.name;
    let slot = table.column_index(column).ok_or_else(|| SqlError::undefined_column(&format!("\"{column}\" of relation \"{tname}\"")))?;
    if crate::column_drop::in_partition_key(b.catalog, table, slot) {
        return Err(SqlError::new(
            code::INVALID_TABLE_DEFINITION,
            format!("cannot alter column \"{column}\" because it is part of the partition key of relation \"{tname}\""),
        ));
    }
    let (t, typmod) = resolve_type_name(b.catalog, ty).map_err(|e| pseudo_type_column(column, ty, e))?;
    if table.columns[slot].identity.is_some() && !matches!(t, Type::Int2 | Type::Int4 | Type::Int8) {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "identity column type must be smallint, integer, or bigint"));
    }
    if table.columns[slot].generated.is_some() && using.is_some() {
        return Err(SqlError::new(code::INVALID_COLUMN_DEFINITION, "cannot specify USING when altering type of generated column"));
    }
    let collation = match collation {
        Some(c) => crate::collation::resolve_for_column(b.catalog, &t, c).map_err(|e| super::at_part(e, "collate", &(column, c)))?,
        None => None,
    };
    // A stored column's values are converted; a virtual one has none, only its expression.
    if table.columns[slot].generated.is_some()
        && table.columns[slot].generated_kind != pgmem_ir::GeneratedKind::Virtual
        && explicit_only(&table.columns[slot].ty, &t)
    {
        return Err(no_generated_cast("", column, &t));
    }
    let old = &table.columns[slot].ty;
    if using.is_none() && table.columns[slot].generated.is_none() && explicit_only(old, &t) {
        return Err(SqlError::datatype_mismatch(format!("column \"{column}\" cannot be cast automatically to type {}", t.name()))
            .with_hint(format!("You might need to specify \"USING {column}::{}\".", t.name())));
    }
    // Postgres transforms and coerces the USING expression during parse analysis,
    // even when the table has no rows. Subqueries are not allowed in transform
    // expressions.
    if let Some(u) = using {
        let mut subquery: Option<String> = None;
        u.walk(&mut |node| {
            if subquery.is_none() && node.is_sublink() {
                subquery = Some(format!("{node:?}"));
            }
        });
        if let Some(key) = subquery {
            return Err(
                SqlError::feature_not_supported("cannot use subquery in transform expression").about(pgmem_types::ErrorRef::Subquery(key))
            );
        }
        let level = Level::new(physical_scope(table, &table.name));
        let ctx = Ctx::new(&level);
        let (e, ut) = b.bind_expr(u, &ctx)?;
        if crate::cast::cast_context(&ut, &t).is_none_or(|c| c > crate::cast::CoercionContext::Assignment)
            && !crate::usercast::converts(b.catalog, &ut, &t, crate::cast::CoercionContext::Assignment)
        {
            return Err(SqlError::datatype_mismatch(format!(
                "result of USING clause for column \"{column}\" cannot be cast automatically to type {}",
                t.name()
            ))
            .with_hint("You might need to add an explicit cast."));
        }
        super::coerce_assignment(b, e, &ut, &t, typmod, column)?;
    }
    Ok(NewColumnType { slot, ty: t, typmod, collation })
}

pub fn bind_alter_table(
    b: &Binder,
    table: &TableDef,
    action: &ir::AlterTableAction,
    state: &crate::eval::StatementState,
) -> SqlResult<AlterOutcome> {
    let tname = table.name.clone();
    let mut def = table.clone();
    let not_found = |c: &str| SqlError::undefined_column(&format!("\"{c}\" of relation \"{tname}\""));
    match action {
        ir::AlterTableAction::AttachPartition { .. }
        | ir::AlterTableAction::DetachPartition { .. }
        | ir::AlterTableAction::Inherit(_)
        | ir::AlterTableAction::OfType(_)
        | ir::AlterTableAction::NoInherit(_)
        | ir::AlterTableAction::RelOptions { .. } => {
            Err(SqlError::internal("ATTACH / DETACH PARTITION, [NO] INHERIT and SET / RESET are applied by the executor"))
        }
        ir::AlterTableAction::AddColumn { if_not_exists, column } => add_column_action(b, table, def, *if_not_exists, column, state),
        ir::AlterTableAction::DropColumn { name, if_exists, cascade } => {
            let Some(slot) = def.column_index(name) else {
                if super::SYSTEM_COLUMNS.iter().any(|(n, _)| n == name) {
                    return Err(SqlError::feature_not_supported(format!("cannot drop system column \"{name}\"")));
                }
                if *if_exists {
                    let message = format!("column \"{name}\" of relation \"{tname}\" does not exist, skipping");
                    return Ok(skip_action(state, "00000", message));
                }
                return Err(not_found(name));
            };
            // Constraints and indexes over the column go with it (Postgres requires CASCADE
            // only for objects in other tables, e.g. views; those are not tracked here).
            let _ = cascade;
            def.constraints.retain(|c| !constraint_uses(c, slot, name));
            def.indexes.retain(|i| !index_uses(i, slot, name));
            let col = &mut def.columns[slot];
            col.dropped = true;
            col.name = format!("........pg.dropped.{}........", slot + 1);
            col.not_null = false;
            col.not_null_name = None;
            col.not_null_no_inherit = false;
            col.not_null_validated = true;
            col.default = None;
            col.own_default = None;
            col.generated = None;
            col.generated_kind = pgmem_ir::GeneratedKind::Stored;
            col.identity = None;
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::RenameColumn { old, new } => {
            let slot = def.column_index(old).ok_or_else(|| SqlError::undefined_column(&format!("\"{old}\"")))?;
            if def.column_index(new).is_some() {
                return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{new}\" of relation \"{tname}\" already exists")));
            }
            def.columns[slot].name = new.clone();
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::AddIdentity { .. }
        | ir::AlterTableAction::SetIdentity { .. }
        | ir::AlterTableAction::DropIdentity { .. }
        | ir::AlterTableAction::EnableTrigger { .. }
        | ir::AlterTableAction::EnableRule { .. }
        | ir::AlterTableAction::OwnerTo(_)
        | ir::AlterTableAction::SetStatistics { .. }
        | ir::AlterTableAction::SetStorage { .. }
        | ir::AlterTableAction::SetCompression { .. }
        | ir::AlterTableAction::ReplicaIdentity { .. }
        | ir::AlterTableAction::ClusterOn(_)
        | ir::AlterTableAction::SetUnlogged(_)
        | ir::AlterTableAction::RowSecurity(_)
        | ir::AlterTableAction::ForceRowSecurity(_) => {
            Err(SqlError::internal("identity, trigger, owner and attribute actions run in ddl::alter_table_action"))
        }
        ir::AlterTableAction::SetExpression { column, expr } => {
            let slot = def.column_index(column).ok_or_else(|| not_found(column))?;
            if def.columns[slot].generated.is_none() {
                return Err(SqlError::new(
                    code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("column \"{column}\" of relation \"{tname}\" is not a generated column"),
                ));
            }
            if is_virtual_generated(&def.columns[slot]) && def.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::Check { .. })) {
                return Err(SqlError::feature_not_supported(
                    "ALTER TABLE / SET EXPRESSION is not supported for virtual generated columns in tables with check constraints",
                )
                .with_detail(format!("Column \"{column}\" of relation \"{tname}\" is a virtual generated column.")));
            }
            let mut expr = expr.clone();
            normalize_generated_expr(&tname, &mut expr);
            def.columns[slot].generated = Some(expr.clone());
            check_generated(b, &def, slot)?;
            let validate = if def.columns[slot].generated_kind == pgmem_ir::GeneratedKind::Virtual && !def.columns[slot].not_null {
                Validation::None
            } else {
                Validation::ConvertColumn { slot, using: Some(Box::new(expr.clone())) }
            };
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate })
        }
        ir::AlterTableAction::DropExpression { column, if_exists } => {
            let slot = def.column_index(column).ok_or_else(|| not_found(column))?;
            if def.columns[slot].generated.is_none() {
                if *if_exists {
                    let message = format!("column \"{column}\" of relation \"{tname}\" is not a generated column, skipping");
                    return Ok(skip_action(state, "00000", message));
                }
                return Err(SqlError::new(
                    code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("column \"{column}\" of relation \"{tname}\" is not a generated column"),
                ));
            }
            if def.columns[slot].generated_kind == pgmem_ir::GeneratedKind::Virtual {
                return Err(SqlError::feature_not_supported(
                    "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns",
                )
                .with_detail(format!("Column \"{column}\" of relation \"{tname}\" is a virtual generated column.")));
            }
            def.columns[slot].generated = None;
            def.columns[slot].generated_kind = pgmem_ir::GeneratedKind::Stored;
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::RenameConstraint { old, new } => {
            let nn_name =
                |c: &ColumnDef| c.not_null_name.clone().unwrap_or_else(|| crate::catalog_views::not_null_constraint_name(&tname, &c.name));
            if !def.constraint_name_is_used(old) {
                return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{old}\" for table \"{tname}\" does not exist")));
            }
            // The constraint's index gets the name first: a relation with it is found before a constraint.
            if def.index_constraint(old).is_some() {
                b.catalog.ensure_relation_name_free(&def.schema, new)?;
            }
            b.catalog.ensure_constraint_name_free(&def, new)?;
            if let Some(c) = def.constraints.iter_mut().find(|c| &c.name == old) {
                c.name.clone_from(new);
                if c.is_index_backed()
                    && let Some(i) = def.indexes.iter_mut().find(|i| &i.name == old)
                {
                    i.name.clone_from(new);
                }
            } else if let Some(c) = def.columns.iter_mut().find(|c| !c.dropped && c.not_null && nn_name(c) == *old) {
                c.not_null_name = Some(new.clone());
            }
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::RenameTable { new } => {
            if b.catalog.relation(&table.schema, new).is_some() {
                return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{new}\" already exists")));
            }
            b.catalog.ensure_type_name_free(&table.schema, new)?;
            def.name = new.clone();
            Ok(AlterOutcome::Replace {
                def: Box::new(def),
                rename_from: Some(table.qualified()),
                sequences: vec![],
                validate: Validation::None,
            })
        }
        ir::AlterTableAction::SetNotNull { column } => {
            let slot = def.column_index(column).ok_or_else(|| not_found(column))?;
            if def.columns[slot].not_null && def.columns[slot].not_null_no_inherit {
                let name = crate::inherit::not_null_name(&def, &def.columns[slot]);
                return Err(SqlError::feature_not_supported(format!(
                    "cannot change NO INHERIT status of NOT NULL constraint \"{name}\" on relation \"{tname}\""
                )));
            }
            if !def.columns[slot].not_null {
                let mut occupied = Vec::new();
                let column = def.columns[slot].name.clone();
                let name = choose_not_null_name(b.catalog, &def.schema, &def.name, &column, &mut occupied);
                def.columns[slot].not_null_name = Some(name);
            }
            let known = def.columns[slot].not_null && def.columns[slot].not_null_validated;
            def.columns[slot].not_null = true;
            def.columns[slot].not_null_validated = true;
            let validate = if known { Validation::None } else { Validation::NotNull(slot) };
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate })
        }
        ir::AlterTableAction::DropNotNull { column } => {
            let slot = def.column_index(column).ok_or_else(|| not_found(column))?;
            if def.columns[slot].identity.is_some() {
                return Err(SqlError::syntax(format!("column \"{column}\" of relation \"{tname}\" is an identity column")));
            }
            if def.primary_key().is_some_and(|pk| pk.contains(&slot)) {
                return Err(SqlError::new(code::INVALID_TABLE_DEFINITION, format!("column \"{column}\" is in a primary key")));
            }
            def.columns[slot].not_null = false;
            def.columns[slot].not_null_name = None;
            def.columns[slot].not_null_no_inherit = false;
            def.columns[slot].not_null_validated = true;
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::SetDefault { column, expr } => {
            let slot = def.column_index(column).ok_or_else(|| not_found(column))?;
            check_no_other_default(&def.columns[slot], &tname, true)?;
            check_default_binds(b, &def.columns[slot], expr)?;
            let mut expr = expr.clone();
            store_regclass_literals(b.catalog, &def.columns[slot].ty, &mut expr);
            def.columns[slot].default = Some(expr);
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::DropDefault { column } => {
            let slot = def.column_index(column).ok_or_else(|| not_found(column))?;
            check_no_other_default(&def.columns[slot], &tname, false)?;
            def.columns[slot].default = None;
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::AlterType { column, ty, collation, using } => {
            let NewColumnType { slot, ty: t, typmod, collation } = bind_new_type(b, table, column, ty, collation.as_ref(), using.as_ref())?;
            if let Some(g) = &def.columns[slot].generated {
                let level = Level::new(physical_scope(&def, &def.name));
                let ctx = Ctx::new(&level).with_clause(Clause::Check);
                let (_, gty) = b.bind_expr(g, &ctx)?;
                if explicit_only(&gty, &t) {
                    return Err(no_generated_cast("generation expression for ", column, &t));
                }
            }
            convert_column_default(b, &mut def.columns[slot], &t)?;
            let old = def.clone();
            def.columns[slot].ty = t;
            def.columns[slot].typmod = typmod;
            def.columns[slot].typmod_unknown = false;
            def.columns[slot].ndims = ty.attndims();
            def.columns[slot].collation = collation;
            reread_expressions(b.catalog, &old, &mut def, slot);
            // The column takes the new type's storage and compression defaults.
            def.columns[slot].storage = None;
            def.columns[slot].compression = None;
            def.has_toast_relation = !b.catalog.is_partitioned(def.oid) && crate::reloptions::table_needs_toast(&def);
            if !def.has_toast_relation {
                def.toast_reloptions.clear();
            }
            let keys = retyped_keys(b, &def, slot)?;
            update_index_collations(&mut def, &keys)?;
            check_retyped_keys(b.catalog, &def, slot)?;
            for RetypedKey { index, key, ty, .. } in &keys {
                let IndexDef { method, opclasses, .. } = &mut def.indexes[*index];
                if let Some(class) = opclasses.get_mut(*key) {
                    *class = crate::opclass::retyped(b.catalog, method, ty, class)?;
                }
            }
            // Postgres rebuilds the column's indexes from their definitions, which do not
            // include statistics targets.
            for i in def.indexes.iter_mut().filter(|i| index_uses(i, slot, column)) {
                i.stattargets.clear();
            }
            let validate = if def.columns[slot].generated_kind == pgmem_ir::GeneratedKind::Virtual {
                Validation::None
            } else {
                Validation::ConvertColumn { slot, using: using.clone().map(Box::new) }
            };
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate })
        }
        ir::AlterTableAction::AddConstraint(con) => {
            if let ir::TableConstraintKind::NotNull(column) = &con.kind {
                let slot =
                    def.column_index(column).ok_or_else(|| SqlError::undefined_column(&format!("\"{column}\" of relation \"{tname}\"")))?;
                if con.timing.no_inherit && b.catalog.is_partitioned(def.oid) {
                    return Err(SqlError::feature_not_supported("not-null constraints on partitioned tables cannot be NO INHERIT"));
                }
                if def.columns[slot].not_null {
                    let existing_name = crate::inherit::not_null_name(&def, &def.columns[slot]);
                    check_not_null_merge(&def, &def.columns[slot], con.timing)?;
                    if let Some(new_name) = &con.name
                        && new_name != &existing_name
                    {
                        return Err(SqlError::new(
                            code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!("cannot create not-null constraint \"{new_name}\" on column \"{column}\" of table \"{tname}\""),
                        )
                        .with_detail(format!("A not-null constraint named \"{existing_name}\" already exists for this column.")));
                    }
                    return Ok(AlterOutcome::Replace {
                        def: Box::new(def),
                        rename_from: None,
                        sequences: vec![],
                        validate: Validation::None,
                    });
                }
                if let Some(new_name) = &con.name
                    && (def.has_constraint(new_name)
                        || def.live_columns().any(|(_, c)| c.not_null && crate::inherit::not_null_name(&def, c) == *new_name))
                {
                    return Err(SqlError::new(
                        code::DUPLICATE_OBJECT,
                        format!("constraint \"{new_name}\" for relation \"{tname}\" already exists"),
                    ));
                }
                let auto_name = if con.name.is_some() {
                    None
                } else {
                    let mut occupied = Vec::new();
                    Some(choose_not_null_name(b.catalog, &def.schema, &def.name, column, &mut occupied))
                };
                def.columns[slot].not_null = true;
                def.columns[slot].not_null_name = con.name.clone().or(auto_name);
                def.columns[slot].not_null_no_inherit = con.timing.no_inherit;
                def.columns[slot].not_null_validated = !con.timing.not_valid;
                let validate = if con.timing.not_valid { Validation::None } else { Validation::NotNull(slot) };
                return Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate });
            }
            if con.timing.not_valid {
                let what = match con.kind {
                    ir::TableConstraintKind::PrimaryKey(_) => Some("PRIMARY KEY"),
                    ir::TableConstraintKind::Unique { .. } => Some("UNIQUE"),
                    _ => None,
                };
                if let Some(what) = what {
                    return Err(SqlError::feature_not_supported(format!("{what} constraints cannot be marked NOT VALID")));
                }
            }
            let mut taken = Vec::new();
            let before = def.constraints.len();
            add_constraint(b, &mut def, con.name.clone(), &con.kind, false, &mut taken, (con.timing, &con.reloptions, &con.include))?;
            // The columns of `ADD PRIMARY KEY` that were nullable (only with ONLY: see `alter_table`).
            let mut occupied: Vec<String> = def.constraints.iter().map(|c| c.name.clone()).collect();
            for (slot, old) in table.columns.iter().enumerate() {
                if def.columns[slot].not_null && !old.not_null {
                    let name = choose_not_null_name(b.catalog, &def.schema, &def.name, &old.name, &mut occupied);
                    def.columns[slot].not_null_name = Some(name);
                }
            }
            // NOT VALID skips the existing rows (new ones are checked).
            let validate = match def.constraints.get(before) {
                Some(c) if !con.timing.not_valid => Validation::Constraint(c.name.clone()),
                _ => Validation::None,
            };
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate })
        }
        ir::AlterTableAction::ValidateConstraint { name } => {
            // Postgres 18 names NOT NULL constraints too.
            let not_null =
                def.live_columns().find_map(|(slot, c)| (c.not_null && crate::inherit::not_null_name(&def, c) == *name).then_some(slot));
            if let Some(slot) = not_null {
                if def.columns[slot].not_null_validated {
                    return Ok(AlterOutcome::Nothing);
                }
                def.columns[slot].not_null_validated = true;
                return Ok(AlterOutcome::Replace {
                    def: Box::new(def),
                    rename_from: None,
                    sequences: vec![],
                    validate: Validation::NotNull(slot),
                });
            }
            let con = def.constraints.iter_mut().find(|c| &c.name == name).ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{name}\" of relation \"{tname}\" does not exist"))
            })?;
            if con.validated {
                return Ok(AlterOutcome::Nothing);
            }
            con.validated = true;
            Ok(AlterOutcome::Replace {
                def: Box::new(def),
                rename_from: None,
                sequences: vec![],
                validate: Validation::Constraint(name.clone()),
            })
        }
        ir::AlterTableAction::AlterConstraint { name, timing } => {
            let con = def.constraints.iter_mut().find(|c| &c.name == name).ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{name}\" of relation \"{tname}\" does not exist"))
            })?;
            if !matches!(con.kind, ConstraintKind::ForeignKey { .. }) {
                return Err(SqlError::new(
                    code::WRONG_OBJECT_TYPE,
                    format!("constraint \"{name}\" of relation \"{tname}\" is not a foreign key constraint"),
                ));
            }
            if timing.initially_deferred && !timing.deferrable {
                return Err(SqlError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE"));
            }
            con.deferrable = timing.deferrable;
            con.initially_deferred = timing.initially_deferred;
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
        ir::AlterTableAction::DropConstraint { name, if_exists, .. } => {
            // A NOT NULL constraint (Postgres 18 names them).
            let not_null = def.columns.iter().position(|c| {
                c.not_null
                    && !c.dropped
                    && c.not_null_name.clone().unwrap_or_else(|| crate::catalog_views::not_null_constraint_name(&tname, &c.name)) == *name
            });
            if let Some(slot) = not_null
                && !def.has_constraint(name)
            {
                if def.primary_key().is_some_and(|pk| pk.contains(&slot)) {
                    return Err(SqlError::new(
                        code::INVALID_TABLE_DEFINITION,
                        format!("column \"{}\" is in a primary key", def.columns[slot].name),
                    ));
                }
                def.columns[slot].not_null = false;
                def.columns[slot].not_null_name = None;
                def.columns[slot].not_null_no_inherit = false;
                def.columns[slot].not_null_validated = true;
                return Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None });
            }
            if !def.has_constraint(name) {
                if *if_exists {
                    let message = format!("constraint \"{name}\" of relation \"{tname}\" does not exist, skipping");
                    return Ok(skip_action(state, "00000", message));
                }
                return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{name}\" of relation \"{tname}\" does not exist")));
            }
            if def.index_constraint(name).is_some() {
                def.indexes.retain(|i| &i.name != name);
            }
            def.constraints.retain(|c| &c.name != name);
            Ok(AlterOutcome::Replace { def: Box::new(def), rename_from: None, sequences: vec![], validate: Validation::None })
        }
    }
}

/// Whether an index reads the column: as a key, an INCLUDE column, inside a key expression
/// or in its partial-index predicate. Postgres drops such an index with the column.
pub(crate) fn index_uses(i: &IndexDef, slot: usize, name: &str) -> bool {
    i.columns.contains(&slot) || i.include.contains(&slot) || i.exprs.iter().chain(i.predicate.iter()).any(|e| expr_mentions(e, name))
}

/// Whether a constraint reads the column.
pub(crate) fn constraint_uses(c: &Constraint, slot: usize, name: &str) -> bool {
    match &c.kind {
        ConstraintKind::PrimaryKey { columns } | ConstraintKind::Unique { columns, .. } | ConstraintKind::ForeignKey { columns, .. } => {
            columns.contains(&slot)
        }
        // Postgres drops table constraints involving a dropped column, CHECKs included.
        ConstraintKind::Check { expr } => expr_mentions(expr, name),
        ConstraintKind::Exclude { elements, predicate, .. } => {
            elements.iter().map(|(e, _)| e).chain(predicate.iter()).any(|e| expr_mentions(e, name))
        }
    }
}

/// Adds an exclusion constraint (and the index Postgres builds for it) to `table`, after
/// checking the access method has an operator class for every key and the operators exist.
#[allow(clippy::too_many_arguments)]
fn add_exclusion(
    b: &Binder,
    table: &mut TableDef,
    cname: Option<String>,
    method: &str,
    (elements, written): (Vec<(ir::Expr, String)>, &[Option<ir::ObjectName>]),
    predicate: Option<ir::Expr>,
    temporal: Option<bool>,
    taken: &mut Vec<String>,
    used: &[String],
    (timing, reloptions, include): (ir::ConstraintTiming, &[ir::RelOption], &[String]),
) -> SqlResult<()> {
    if elements.iter().any(|(e, _)| references_virtual(table, e))
        || include.iter().any(|c| table.column(c).is_some_and(is_virtual_generated))
        || predicate.as_ref().is_some_and(|p| references_virtual(table, p))
    {
        return Err(SqlError::feature_not_supported("unique constraints on virtual generated columns are not supported"));
    }
    if !["btree", "hash", "gist", "spgist", "gin", "brin"].contains(&method) {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("access method \"{method}\" does not exist")));
    }
    if !include.is_empty() && !crate::opclass::capabilities(method).2 {
        return Err(SqlError::feature_not_supported(format!("access method \"{method}\" does not support included columns")));
    }
    let system = |e: &ir::Expr| e.referenced_columns().iter().any(|c| crate::bind::SYSTEM_COLUMNS.iter().any(|(n, _)| n == c));
    if elements.iter().map(|(e, _)| e).chain(&predicate).any(system) {
        return Err(SqlError::feature_not_supported("index creation on system columns is not supported"));
    }
    let level = Level::new(physical_scope(table, &table.name));
    let ctx = Ctx::new(&level).with_clause(Clause::Check);
    let mut opclasses = Vec::new();
    for (i, (e, op)) in elements.iter().enumerate() {
        let (_, ty) = b.bind_expr(e, &ctx)?;
        opclasses.push(crate::opclass::resolve(b.catalog, method, &ty, written.get(i).and_then(Option::as_ref))?);
        crate::funcs::resolve_binary(op, &ty, &ty)?;
    }
    if let Some(p) = &predicate {
        check_expr_binds(b, table, p, Clause::Where)?;
    }
    let tname = table.name.clone();
    let key_names = index_name_columns(elements.iter().map(|(e, _)| super::like::index_key_name(e)), include);
    let refs: Vec<&str> = key_names.iter().map(String::as_str).collect();
    let suffix = match temporal {
        Some(true) => "pkey",
        Some(false) => "key",
        None => "excl",
    };
    let mut all_used = used.to_vec();
    all_used.extend(taken.iter().cloned());
    let name = cname.unwrap_or_else(|| {
        choose_name(b.catalog, &table.schema, &all_used, &tname, if temporal == Some(true) { &[] } else { &refs }, suffix)
    });
    if table.indexes.iter().any(|i| i.name == name) || b.catalog.relation(&table.schema, &name).is_some() {
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists")));
    }
    let index_reloptions = crate::reloptions::create(crate::reloptions::Target::Index(Some(method)), reloptions)?;
    let include_cols = include.iter().map(|n| table.column_index(n).ok_or_else(|| key_column_missing(n))).collect::<SqlResult<Vec<_>>>()?;
    taken.push(name.clone());
    let plain: Option<Vec<usize>> = elements
        .iter()
        .map(|(e, _)| match e {
            ir::Expr::Column(p) if p.len() == 1 => table.column_index(&p[0]),
            _ => None,
        })
        .collect();
    table.indexes.push(IndexDef {
        method: method.to_owned(),
        opclasses,
        key_options: Vec::new(),
        oid: 0,
        name: name.clone(),
        columns: plain.clone().unwrap_or_default(),
        exprs: if plain.is_some() { Vec::new() } else { elements.iter().map(|(e, _)| e.clone()).collect() },
        include: include_cols,
        unique: false,
        primary: false,
        nulls_not_distinct: false,
        predicate: predicate.clone(),
        clustered: false,
        stattargets: Vec::new(),
        replica: false,
        reloptions: index_reloptions,
        valid: true,
        ready: true,
    });
    table.constraints.push(Constraint {
        oid: 0,
        name,
        kind: ConstraintKind::Exclude { method: method.to_owned(), elements, predicate, temporal },
        deferrable: timing.deferrable,
        initially_deferred: timing.initially_deferred,
        validated: true,
    });
    Ok(())
}

/// Before `ALTER COLUMN ... TYPE new`: Postgres keeps the column's default (or generation
/// expression) as an expression of the old type, without the coercion to it, and has it
/// converted to the new one as an assignment converts it. Only a bare string constant took its
/// type from the column, so it gets the old type written on it.
fn convert_column_default(b: &Binder, col: &mut ColumnDef, new: &Type) -> SqlResult<()> {
    let old = col.ty.base();
    if col.identity.is_some() || old == new.base() {
        return Ok(());
    }
    if let Some(d) = &col.default {
        let from = match d {
            ir::Expr::Literal(ir::Literal::Null) => return Ok(()),
            ir::Expr::Literal(ir::Literal::String(_)) => old.clone(),
            _ => {
                let empty = Level::new(Scope::default());
                b.deferring_conversions(|| b.bind_expr(d, &Ctx::new(&empty).with_clause(Clause::Default)))?.1
            }
        };
        if crate::cast::cast_context(&from, new).is_none_or(|c| c > crate::cast::CoercionContext::Assignment)
            && !crate::usercast::converts(b.catalog, &from, new, crate::cast::CoercionContext::Assignment)
        {
            return Err(SqlError::datatype_mismatch(format!(
                "default for column \"{}\" cannot be cast automatically to type {}",
                col.name,
                new.name()
            )));
        }
    }
    for e in [&mut col.default, &mut col.generated].into_iter().flatten() {
        if let ir::Expr::Literal(ir::Literal::String(_)) = e
            && let Some(mut ty) = crate::usertypes::type_name_of(b.catalog, &old)
        {
            // The input function of interval alone also applies the modifier.
            if old == Type::Interval && col.typmod >= 0 {
                let (fields, precision) = pgmem_types::datetime::IntervalRange::of_typmod(col.typmod);
                ty.modifiers = vec![i64::from(fields.0), i64::from(precision)];
            }
            *e = ir::Expr::Cast { expr: Box::new(std::mem::replace(e, ir::Expr::Default)), ty };
        }
    }
    Ok(())
}

/// Whether a default calls a volatile function (`contain_volatile_functions`).
pub(crate) fn expr_is_volatile(catalog: &Catalog, e: &ir::Expr) -> bool {
    calls_volatile(catalog, e, |_| true)
}

/// Whether it calls a volatile function other than `nextval`
/// (`contain_volatile_functions_not_nextval`).
pub(crate) fn expr_is_volatile_not_nextval(catalog: &Catalog, e: &ir::Expr) -> bool {
    calls_volatile(catalog, e, |name| name != "nextval")
}

fn calls_volatile(catalog: &Catalog, e: &ir::Expr, counts: impl Fn(&str) -> bool) -> bool {
    let mut volatile = false;
    e.walk(&mut |e| {
        if let ir::Expr::Function(f) = e {
            let name = f.name.base();
            volatile |= counts(name)
                && (crate::catalog_views::builtin_function_volatile(name)
                    || catalog.functions().any(|def| def.name == name && def.volatility == 'v'));
        }
    });
    volatile
}

/// True for literal-only expressions (no function calls), which can serve as fast defaults.
fn is_constant_expr(e: &ir::Expr) -> bool {
    match e {
        ir::Expr::Literal(_) | ir::Expr::TypedString { .. } => true,
        ir::Expr::Cast { expr, .. } | ir::Expr::Unary { expr, .. } => is_constant_expr(expr),
        ir::Expr::Binary { left, right, .. } => is_constant_expr(left) && is_constant_expr(right),
        ir::Expr::Array(items) => items.iter().all(is_constant_expr),
        _ => false,
    }
}

/// The error for column `column` of a type pgmem does not find: `CheckAttributeType`'s when the
/// name is a trigger pseudo-type.
fn pseudo_type_column(column: &str, ty: &ir::TypeName, e: SqlError) -> SqlError {
    if e.code != code::UNDEFINED_OBJECT
        || ty.schema.is_some()
        || ty.array_dims != 0
        || !matches!(ty.name.as_str(), "trigger" | "event_trigger")
    {
        return e;
    }
    SqlError::new(code::INVALID_TABLE_DEFINITION, format!("column \"{column}\" has pseudo-type {}", ty.name))
}

/// The collations pgmem knows (Postgres' builtin ones): name and OID.
pub(crate) const DEFAULT_COLLATION: u32 = 100;
pub(crate) const C_COLLATION: u32 = 950;
pub const COLLATIONS: &[(&str, u32)] =
    &[("default", 100), ("C", 950), ("POSIX", 951), ("ucs_basic", 962), ("pg_c_utf8", 811), ("unicode", 963), ("pg_unicode_fast", 6411)];

fn key_column_missing(name: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_COLUMN, format!("column \"{name}\" named in key does not exist"))
        .about(pgmem_types::ErrorRef::Target(name.to_owned()))
}

/// The column names of an index's default name (`ChooseIndexColumnNames`): the key columns,
/// then the `INCLUDE` ones, each repeat of a name getting a number (`a`, `a1`).
pub fn index_name_columns(keys: impl IntoIterator<Item = String>, include: &[String]) -> Vec<String> {
    pgmem_catalog::choose_index_column_names(keys.into_iter().chain(include.iter().cloned()))
}

/// Whether values of `ty` have a collation (strings, `citext`, and arrays of them).
pub(crate) fn collatable(ty: &Type) -> bool {
    let base = ty.base();
    let elem = base.element().map_or_else(|| base.clone(), Type::base);
    elem.is_string() || elem == Type::CiText || elem == Type::Name
}

/// A column's effective collation OID: its own `COLLATE`, else its type's (a domain's
/// `typcollation`, 100 for plain strings, 0 when the type has none).
pub fn column_collation_oid(ty: &Type, own: Option<u32>) -> u32 {
    own.unwrap_or_else(|| crate::catalog_views::type_storage(ty).4)
}

/// The collation an index key sorts with when it has no `COLLATE` of its own
/// (`exprCollation`): one a `COLLATE` inside the expression gives, else that of the column it is,
/// or of the first column with a collation that an expression reads; 0 for a type without
/// collations.
pub(crate) fn key_collation(cat: &Catalog, table: &TableDef, ty: &Type, key: &ir::Expr) -> u32 {
    if !collatable(ty) {
        return 0;
    }
    let mut explicit = None;
    key.walk(&mut |e| {
        if let ir::Expr::Collate { collation, .. } = e {
            explicit = explicit.or_else(|| crate::collation::find(cat, collation).ok().flatten());
        }
    });
    if let Some(oid) = explicit {
        return oid;
    }
    let column = key.referenced_columns().into_iter().find_map(|n| {
        table.column_index(&n).and_then(|i| {
            let col = &table.columns[i];
            let oid = column_collation_oid(&col.ty, col.collation);
            (oid != 0).then_some(oid)
        })
    });
    column.unwrap_or(crate::collation::DEFAULT_COLLATION)
}

/// The key and collation of `expr COLLATE name` (the outermost `COLLATE` wins); `expr` itself
/// when there is none.
fn split_collate(expr: &ir::Expr) -> (&ir::Expr, Option<&ir::ObjectName>) {
    match expr {
        ir::Expr::Collate { expr: inner, collation } => {
            let (inner, _) = split_collate(inner);
            (inner, Some(collation))
        }
        e => (e, None),
    }
}

/// An index key that reads a column whose type or collation changed.
struct RetypedKey {
    /// Where the index is in the table's, and the key in the index.
    index: usize,
    key: usize,
    /// The collation it has when none is written.
    inherent: u32,
    ty: Type,
}

/// The index keys of `def` that read the column in `slot`, as they are now.
fn retyped_keys(b: &Binder, def: &TableDef, slot: usize) -> SqlResult<Vec<RetypedKey>> {
    let name = def.columns[slot].name.clone();
    let mut keys = Vec::new();
    let mut cat: Option<Catalog> = None;
    for (i, idx) in def.indexes.iter().enumerate() {
        if idx.exprs.is_empty() {
            for (k, &c) in idx.columns.iter().enumerate() {
                if c == slot {
                    let col = &def.columns[slot];
                    keys.push(RetypedKey { index: i, key: k, inherent: column_collation_oid(&col.ty, col.collation), ty: col.ty.clone() });
                }
            }
            continue;
        }
        for (k, key) in idx.exprs.iter().enumerate() {
            if !key.referenced_columns().iter().any(|c| c == &name) {
                continue;
            }
            let key_ty = if matches!(key, ir::Expr::Column(parts) if parts.len() == 1 && parts[0] == name) {
                def.columns[slot].ty.clone()
            } else {
                let catalog = cat.get_or_insert_with(|| {
                    let mut c = b.catalog.clone();
                    c.replace_table(&def.qualified(), def.clone());
                    c
                });
                let b2 = Binder::new(catalog, &[]);
                let level = Level::new(physical_scope(def, &def.name));
                let (_, ty) = b2.bind_expr(key, &Ctx::new(&level).with_clause(Clause::IndexKey))?;
                ty
            };
            let inherent = key_collation(b.catalog, def, &key_ty, key);
            keys.push(RetypedKey { index: i, key: k, inherent, ty: key_ty });
        }
    }
    Ok(keys)
}

/// After a column's type or collation changed, its indexes are rebuilt by the type change:
/// keys without an explicit collation follow the column's new collation, and an explicit
/// collation that now matches it is folded away (Postgres' `transformCollateClause`). A key
/// that became non-collatable loses any collation.
fn update_index_collations(def: &mut TableDef, keys: &[RetypedKey]) -> SqlResult<()> {
    for RetypedKey { index, key, inherent, ty } in keys {
        let inherent = *inherent;
        let Some(options) = def.indexes[*index].key_options.get_mut(*key) else { continue };
        if inherent == 0 {
            if options.shown_collation {
                return Err(SqlError::datatype_mismatch(format!("collations are not supported by type {}", ty.name())));
            }
            options.collation = 0;
            options.shown_collation = false;
        } else if options.shown_collation && options.collation == inherent {
            options.shown_collation = false;
        } else if !options.shown_collation {
            options.collation = inherent;
        }
    }
    Ok(())
}
