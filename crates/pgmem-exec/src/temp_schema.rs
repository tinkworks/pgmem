//! The session's temporary schema (`pg_temp_N`): which statements create in it, and its creation on first use.

use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, SchemaDef};
use pgmem_ir::{self as ir, Statement};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::borrow::Cow;

/// `stmt` as it runs: an unqualified table, view or sequence that is temporary is named in the session's
/// temporary schema. That schema is created if `stmt` creates anything in it.
pub(crate) fn place<'a>(stmt: &'a Statement, txn: &mut Txn, user: &str) -> SqlResult<Cow<'a, Statement>> {
    let Some(temp) = pgmem_types::context::search_path().temp_schema else { return Ok(Cow::Borrowed(stmt)) };
    let temporary = match stmt {
        Statement::CreateTable(ct) => ct.temporary,
        Statement::CreateView(cv) => cv.temporary || (!cv.materialized && reads_temporary(&cv.query, txn.catalog())),
        Statement::CreateSequence(cs) => cs.temporary,
        _ => false,
    };
    let mut stmt = Cow::Borrowed(stmt);
    if temporary {
        let name = match stmt.to_mut() {
            Statement::CreateTable(ct) => &mut ct.name,
            Statement::CreateView(cv) => &mut cv.name,
            Statement::CreateSequence(cs) => &mut cs.name,
            _ => return Err(SqlError::internal("not a relation")),
        };
        if name.schema().is_none() {
            *name = ir::ObjectName(vec![temp.clone(), name.base().to_owned()]);
        }
        // A view or sequence is checked when it is bound: what is wrong with a view's query comes first.
        if let Statement::CreateTable(ct) = &*stmt
            && ct.name.schema().is_some_and(|s| s != "pg_temp" && s != temp)
        {
            return Err(table_in_permanent_schema());
        }
    }
    if creates_in(&stmt, &temp) {
        ensure(txn, &temp, user);
    }
    Ok(stmt)
}

/// Whether `stmt` creates an object in the session's temporary schema (named `pg_temp` or
/// `temp`), which Postgres creates on demand.
fn creates_in(stmt: &Statement, temp: &str) -> bool {
    let name = match stmt {
        Statement::CreateTable(ct) => &ct.name,
        Statement::CreateView(cv) => &cv.name,
        Statement::CreateSequence(cs) => &cs.name,
        Statement::CreateFunction(cf) => &cf.name,
        Statement::CreateType(ct) => &ct.name,
        Statement::CreateDomain(cd) => &cd.name,
        _ => return false,
    };
    name.schema().is_some_and(|schema| schema == "pg_temp" || schema == temp)
}

fn ensure(txn: &mut Txn, temp: &str, user: &str) {
    if txn.catalog().schema(temp).is_none() {
        let cat = txn.catalog_mut();
        let oid = cat.alloc_oid();
        let _ = cat.create_schema(SchemaDef { oid, name: temp.to_owned(), owner: user.to_owned() });
    }
}

/// Whether `query` reads a temporary table or view (`isQueryUsingTempRelation`).
pub(crate) fn reads_temporary(query: &ir::Query, catalog: &Catalog) -> bool {
    let mut found = false;
    crate::usertypes::each_relation(&mut query.clone(), |name, _| {
        found |= matches!(catalog.lookup_relation(name), Ok(Some(r)) if r.schema().starts_with("pg_temp_"));
    });
    found
}

/// Drops the temporary schema `temp` with everything in it and, as `CASCADE` does, what depends on that: a
/// permanent table's default that calls a temporary sequence goes, and a permanent view that does.
pub(crate) fn drop_with_users(temp: &str, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(schema) = txn.catalog().schema(temp).cloned() else { return Ok(()) };
    let users = crate::ddl::schema_users(txn.catalog(), env, &[schema]);
    crate::ddl::drop_schemas_with(&[temp], users, txn, env, state)
}

/// Locks what [`drop_with_users`] drops, as `DROP SCHEMA ... CASCADE` does. A statement that waited is restarted.
pub(crate) fn lock_with_users(temp: &str, txn: &Txn, env: &SessionEnv) -> SqlResult<()> {
    let drop = Statement::Drop(Box::new(ir::Drop {
        object_type: ir::ObjectType::Schema,
        names: vec![ir::ObjectName(vec![temp.to_owned()])],
        if_exists: true,
        cascade: true,
        concurrently: false,
        arrays: Vec::new(),
    }));
    let locker = txn.locker();
    crate::cascade_locks::locks(&drop, txn.catalog(), env).into_iter().try_for_each(|(oid, mode)| locker.lock(oid, mode))
}

/// Refuses a temporary view or sequence in `schema` unless that is the session's temporary schema.
pub(crate) fn check_schema(temporary: bool, schema: &str) -> SqlResult<()> {
    if temporary && pgmem_types::context::search_path().temp_schema.as_deref() != Some(schema) {
        return Err(in_permanent_schema());
    }
    Ok(())
}

/// [`in_permanent_schema`] for a table: PostgreSQL points at its name, unless a query makes it.
pub(crate) fn table_in_permanent_schema() -> SqlError {
    in_permanent_schema().about(pgmem_types::ErrorRef::TemporaryTable)
}

fn in_permanent_schema() -> SqlError {
    SqlError::new(code::INVALID_TABLE_DEFINITION, "cannot create temporary relation in non-temporary schema")
}
