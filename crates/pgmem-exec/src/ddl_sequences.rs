//! ALTER SEQUENCE and the identity column actions of ALTER TABLE (ADD / SET / DROP IDENTITY,
//! RESTART), which change the column's sequence.

use crate::eval::StatementState;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{ColumnDef, Identity, Oid, QualName, Relation, SequenceDef, TableDef};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::sync::Arc;

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

/// ALTER SEQUENCE [IF EXISTS] name {options | RENAME TO new_name}.
pub(crate) fn alter_sequence(
    name: &ir::ObjectName,
    if_exists: bool,
    options: &ir::SequenceOptions,
    rename_to: Option<&str>,
    txn: &mut Txn,
) -> SqlResult<QueryResult> {
    let seq = match txn.catalog().find_relation(name)? {
        Some(Relation::Sequence(s)) => s,
        Some(r) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a sequence", r.name()))),
        None if if_exists => {
            return Ok(QueryResult {
                tag: "ALTER SEQUENCE".into(),
                notices: vec![Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("relation \"{}\" does not exist, skipping", name.base()),
                }],
                ..Default::default()
            });
        }
        None => return Err(SqlError::undefined_table(&name.to_string())),
    };
    if let Some(new) = rename_to {
        rename_sequence(txn, &seq, new)?;
        return Ok(tag("ALTER SEQUENCE"));
    }
    let old = QualName::new(&seq.schema, &seq.name);
    let mut def = (*seq).clone();
    let restart = crate::sequences::apply_options(txn.catalog(), &mut def, options, false)?;
    if restart.is_none() {
        crate::sequences::check_restart(&def, txn.database().sequence_state(&seq).0)?;
    }
    if let Some(owner) = &options.owned_by {
        let owner = owner.as_ref().map(|o| crate::sequences::resolve_owner(txn.catalog(), &def.schema, o)).transpose()?;
        if let Some((table, _)) = def.owned_by.as_ref().filter(|_| def.identity) {
            return Err(SqlError::feature_not_supported("cannot change ownership of identity sequence")
                .with_detail(format!("Sequence \"{}\" is linked to table \"{table}\".", def.name)));
        }
        def.owned_by = owner;
    }
    alter_state(txn, &seq, options, restart);
    txn.catalog_mut().replace_sequence(&old, def);
    Ok(tag("ALTER SEQUENCE"))
}

/// `ALTER {SEQUENCE | TABLE} seq RENAME TO new`. What draws from it holds its OID.
pub(crate) fn rename_sequence(txn: &mut Txn, seq: &SequenceDef, new: &str) -> SqlResult<()> {
    if txn.catalog().relation(&seq.schema, new).is_some() {
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{new}\" already exists")));
    }
    let def = SequenceDef { name: new.to_owned(), ..seq.clone() };
    txn.catalog_mut().replace_sequence(&QualName::new(&seq.schema, &seq.name), def);
    Ok(())
}

/// What ALTER SEQUENCE `options` do to the state of `seq` (its definition before them):
/// `AlterSequence` rewrites it for any option but OWNED BY, and only START keeps `log_cnt`.
fn alter_state(txn: &mut Txn, seq: &SequenceDef, options: &ir::SequenceOptions, restart: Option<i64>) {
    let ir::SequenceOptions { data_type, start, increment, min, max, cycle, cache, restart: _, owned_by: _ } = options;
    let relog = data_type.is_some() || increment.is_some() || min.is_some() || max.is_some() || cycle.is_some() || cache.is_some();
    if restart.is_some() {
        txn.restart_sequence(seq, restart);
    } else if relog || start.is_some() {
        txn.alter_sequence(seq, relog);
    }
}

/// The sequence behind identity column `column` of `table`.
fn identity_sequence_of(txn: &Txn, table: &TableDef, column: &str) -> Option<Arc<SequenceDef>> {
    txn.catalog().identity_sequence(table, column).cloned()
}

/// The sequence identity column `column` of `table` draws from: a partition's is the one of the
/// partitioned table at the top.
pub(crate) fn shared_identity_sequence(cat: &pgmem_catalog::Catalog, table: &TableDef, column: &str) -> Option<Arc<SequenceDef>> {
    let mut top = Arc::new(table.clone());
    while let Some(parent) = cat.partition_of(top.oid).and_then(|of| cat.table_by_oid(of.parent)) {
        top = Arc::clone(parent);
    }
    cat.identity_sequence(&top, column).cloned()
}

fn not_ready(message: String) -> SqlError {
    SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, message)
}

fn missing_column(table: &TableDef, column: &str) -> SqlError {
    SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", table.name))
}

/// Identity belongs to a whole partition tree: an action names the table at its top, and not
/// with ONLY.
fn check_whole_tree(txn: &Txn, table: &TableDef, recurse: bool, action: &str) -> SqlResult<()> {
    let refused = |what: &str| SqlError::new(code::INVALID_TABLE_DEFINITION, format!("cannot {action} {what}"));
    if !recurse && txn.catalog().is_partitioned(table.oid) {
        return Err(refused("of only the partitioned table").with_hint("Do not specify the ONLY keyword."));
    }
    if txn.catalog().partition_of(table.oid).is_some() {
        return Err(refused("of a partition"));
    }
    Ok(())
}

/// Applies `change` to column `column` of table `oid`, then to that of its partitions, and
/// theirs.
fn change_tree(txn: &mut Txn, oid: Oid, column: &str, change: &dyn Fn(&TableDef, &mut ColumnDef) -> SqlResult<()>) -> SqlResult<()> {
    let mut todo = vec![oid];
    while let Some(oid) = todo.pop() {
        let Some(table) = txn.catalog().table_by_oid(oid).cloned() else { continue };
        let slot = table.column_index(column).ok_or_else(|| missing_column(&table, column))?;
        let mut def = (*table).clone();
        change(&table, &mut def.columns[slot])?;
        txn.catalog_mut().replace_table(&table.qualified(), def);
        // Popped in the order Postgres visits them.
        todo.extend(txn.catalog().partitions(oid).iter().rev().map(|(t, _)| t.oid));
    }
    Ok(())
}

fn add_identity(table: &TableDef, col: &mut ColumnDef, identity: Identity, default: &ir::Expr) -> SqlResult<()> {
    let of = format!("column \"{}\" of relation \"{}\"", col.name, table.name);
    if !col.not_null {
        return Err(not_ready(format!("{of} must be declared NOT NULL before identity can be added")));
    }
    if !col.not_null_validated {
        let name = crate::inherit::not_null_name(table, col);
        return Err(not_ready(format!("incompatible NOT VALID constraint \"{name}\" on relation \"{}\"", table.name))
            .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."));
    }
    if col.identity.is_some() {
        return Err(not_ready(format!("{of} is already an identity column")));
    }
    if col.generated.is_some() || col.default.as_ref().is_some_and(|d| *d != ir::Expr::Literal(ir::Literal::Null)) {
        return Err(not_ready(format!("{of} already has a default value")));
    }
    col.identity = Some(identity);
    col.default = Some(default.clone());
    Ok(())
}

fn check_identity(table: &TableDef, col: &ColumnDef) -> SqlResult<()> {
    if col.identity.is_some() {
        return Ok(());
    }
    Err(not_ready(format!("column \"{}\" of relation \"{}\" is not an identity column", col.name, table.name)))
}

/// Takes the identity of `column` from table `oid` and its partitions; the sequence stays, and a
/// partition's own default is used again.
/// A partition whose column has none is an error, as in Postgres (a partitioned table attached
/// to one with an identity column gets the identity, its own partitions do not).
pub(crate) fn remove_identity(txn: &mut Txn, oid: Oid, column: &str) -> SqlResult<()> {
    change_tree(txn, oid, column, &|table, col| {
        check_identity(table, col)?;
        col.identity = None;
        col.default = col.own_default.take();
        Ok(())
    })
}

/// After ALTER TABLE ... ADD COLUMN on partitioned table `oid`: its partitions' new column,
/// which already draws from the same sequence, is an identity column like the table's.
pub(crate) fn share_new_identity(txn: &mut Txn, oid: Oid, column: &str) {
    let Some(identity) = txn.catalog().table_by_oid(oid).and_then(|t| t.column(column)?.identity) else { return };
    for part in txn.catalog().partition_descendants(oid) {
        let mut def = (*part).clone();
        if let Some(slot) = def.column_index(column) {
            def.columns[slot].identity = Some(identity);
            txn.catalog_mut().replace_table(&part.qualified(), def);
        }
    }
}

/// Runs an identity action of ALTER TABLE, on the table and its partitions; false for any
/// other action. `recurse`: without ONLY.
pub(crate) fn alter_identity(
    txn: &mut Txn,
    table: &TableDef,
    action: &ir::AlterTableAction,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<bool> {
    let kind = |always: bool| if always { Identity::Always } else { Identity::ByDefault };
    match action {
        // The sequence is made or changed first, so its errors come first.
        ir::AlterTableAction::AddIdentity { column, always, options } => {
            let col = table.column(column).ok_or_else(|| missing_column(table, column))?;
            let mut taken = Vec::new();
            let mut seq =
                crate::bind::ddl::identity_sequence(txn.catalog(), &table.schema, &table.name, column, &col.ty, options, &mut taken)?;
            check_whole_tree(txn, table, recurse, "add identity to a column")?;
            seq.oid = txn.catalog_mut().alloc_oid();
            let default = crate::bind::ddl::nextval_of(seq.oid);
            change_tree(txn, table.oid, column, &|t, c| add_identity(t, c, kind(*always), &default))?;
            txn.catalog_mut().create_sequence(seq)?;
        }
        ir::AlterTableAction::SetIdentity { column, always, options } => {
            let col = table.column(column).ok_or_else(|| missing_column(table, column))?;
            if col.identity.is_some()
                && let Some(seq) = shared_identity_sequence(txn.catalog(), table, column)
            {
                let mut new = (*seq).clone();
                let restart = crate::sequences::apply_options(txn.catalog(), &mut new, options, false)?;
                if restart.is_none() {
                    crate::sequences::check_restart(&new, txn.database().sequence_state(&seq).0)?;
                }
                check_whole_tree(txn, table, recurse, "change identity column")?;
                alter_state(txn, &seq, options, restart);
                txn.catalog_mut().replace_sequence(&QualName::new(&seq.schema, &seq.name), new);
            }
            check_whole_tree(txn, table, recurse, "change identity column")?;
            check_identity(table, col)?;
            if let Some(a) = always {
                change_tree(txn, table.oid, column, &|t, c| {
                    check_identity(t, c)?;
                    c.identity = Some(kind(*a));
                    Ok(())
                })?;
            }
        }
        ir::AlterTableAction::DropIdentity { column, if_exists } => {
            check_whole_tree(txn, table, recurse, "drop identity from a column")?;
            let col = table.column(column).ok_or_else(|| missing_column(table, column))?;
            if col.identity.is_none() && *if_exists {
                state.notices.borrow_mut().push(Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("column \"{column}\" of relation \"{}\" is not an identity column, skipping", table.name),
                });
                return Ok(true);
            }
            let seq = identity_sequence_of(txn, table, column);
            remove_identity(txn, table.oid, column)?;
            if let Some(seq) = seq {
                let users = crate::relation_drop::users(txn.catalog(), env, &[(seq.oid, 0)]);
                if !users.is_empty() {
                    let name = crate::deparse::relation_name(txn.catalog(), &seq.schema, &seq.name);
                    return Err(crate::functions::still_used(&format!("sequence {name}"), &users));
                }
                txn.catalog_mut().drop_sequence(&QualName::new(&seq.schema, &seq.name));
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// After ALTER COLUMN TYPE on identity column `column` of `table`: its sequence takes the
/// column's new type (a serial column's sequence keeps its type, as in Postgres).
pub(crate) fn retype_identity(txn: &mut Txn, table: &TableDef, column: &str) -> SqlResult<()> {
    let Some(col) = table.column_index(column).map(|i| &table.columns[i]) else { return Ok(()) };
    if col.identity.is_none() {
        return Ok(());
    }
    let Some(seq) = identity_sequence_of(txn, table, column) else { return Ok(()) };
    if seq.data_type == col.ty {
        return Ok(());
    }
    let mut new = (*seq).clone();
    crate::sequences::retype(&mut new, col.ty.clone(), txn.database().sequence_state(&seq).0)?;
    txn.alter_sequence(&seq, true);
    txn.catalog_mut().replace_sequence(&QualName::new(&seq.schema, &seq.name), new);
    Ok(())
}

/// Sequences OWNED BY a column that currently exists (serial, identity, `OWNED BY t.c`).
pub(crate) fn column_owned(catalog: &pgmem_catalog::Catalog) -> Vec<Arc<SequenceDef>> {
    catalog.sequences().filter(|s| owner_column_exists(catalog, s)).cloned().collect()
}

fn owner_column_exists(catalog: &pgmem_catalog::Catalog, s: &SequenceDef) -> bool {
    s.owned_by.as_ref().is_some_and(|(t, c)| catalog.table(&s.schema, t).is_some_and(|t| t.column_index(c).is_some()))
}

/// After ALTER TABLE ... DROP COLUMN: drops the sequences in `before` whose owning column is gone
/// (Postgres' auto dependency of an owned sequence on its column), including those of inheritance
/// children and partitions the drop recursed into. `column_drop` has seen to the defaults elsewhere
/// drawing from them.
pub(crate) fn drop_orphaned(txn: &mut Txn, before: &[Arc<SequenceDef>]) {
    let gone: Vec<&Arc<SequenceDef>> =
        before.iter().filter(|s| txn.catalog().sequence(&s.schema, &s.name).is_some() && !owner_column_exists(txn.catalog(), s)).collect();
    for s in gone {
        txn.catalog_mut().drop_sequence(&QualName::new(&s.schema, &s.name));
    }
}
