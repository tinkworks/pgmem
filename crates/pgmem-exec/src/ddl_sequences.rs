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
    let old = QualName::new(&seq.schema, &seq.name);
    let mut def = (*seq).clone();
    if let Some(new) = rename_to {
        if txn.catalog().relation(&seq.schema, new).is_some() {
            return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{new}\" already exists")));
        }
        new.clone_into(&mut def.name);
        // Defaults name the sequence: follow the rename (Postgres stores its OID).
        for (table, slot) in crate::deps::defaults_using_sequence(txn.catalog(), seq.oid) {
            if let Some(t) = txn.catalog().table_q(&table).cloned() {
                let mut t = (*t).clone();
                t.columns[slot].default = Some(crate::bind::ddl::nextval_default(&def.schema, new));
                txn.catalog_mut().replace_table(&table, t);
            }
        }
        txn.catalog_mut().replace_sequence(&old, def);
        return Ok(tag("ALTER SEQUENCE"));
    }
    let restart = crate::sequences::apply_options(txn.catalog(), &mut def, options, false)?;
    if restart.is_none() {
        crate::sequences::check_restart(&def, txn.database().sequence_state(&seq).0)?;
    }
    match &options.owned_by {
        Some(Some(owner)) => def.owned_by = Some(crate::sequences::resolve_owner(txn.catalog(), &def.schema, owner)?),
        Some(None) => def.owned_by = None,
        None => {}
    }
    if let Some(at) = restart {
        txn.restart_sequence(&def, Some(at));
    }
    txn.catalog_mut().replace_sequence(&old, def);
    Ok(tag("ALTER SEQUENCE"))
}

/// The sequence behind identity column `column` of `table`.
fn identity_sequence_of(txn: &Txn, table: &TableDef, column: &str) -> Option<Arc<SequenceDef>> {
    let owner = Some((table.name.clone(), column.to_owned()));
    txn.catalog().sequences().find(|s| s.schema == table.schema && s.owned_by == owner).cloned()
}

/// The sequence identity column `column` of `table` draws from: a partition's is the one of the
/// partitioned table at the top.
fn shared_identity_sequence(txn: &Txn, table: &TableDef, column: &str) -> Option<Arc<SequenceDef>> {
    let cat = txn.catalog();
    let mut top = Arc::new(table.clone());
    while let Some(parent) = cat.partition_of(top.oid).and_then(|of| cat.table_by_oid(of.parent)) {
        top = Arc::clone(parent);
    }
    identity_sequence_of(txn, &top, column)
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

/// Takes the identity of `column` from table `oid` and its partitions; the sequence stays.
/// A partition whose column has none is an error, as in Postgres (a partitioned table attached
/// to one with an identity column gets the identity, its own partitions do not).
pub(crate) fn remove_identity(txn: &mut Txn, oid: Oid, column: &str) -> SqlResult<()> {
    change_tree(txn, oid, column, &|table, col| {
        check_identity(table, col)?;
        col.identity = None;
        col.default = None;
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
            let default = crate::bind::ddl::nextval_default(&table.schema, &seq.name);
            change_tree(txn, table.oid, column, &|t, c| add_identity(t, c, kind(*always), &default))?;
            seq.oid = txn.catalog_mut().alloc_oid();
            txn.catalog_mut().create_sequence(seq)?;
        }
        ir::AlterTableAction::SetIdentity { column, always, options } => {
            let col = table.column(column).ok_or_else(|| missing_column(table, column))?;
            if col.identity.is_some()
                && let Some(seq) = shared_identity_sequence(txn, table, column)
            {
                let mut new = (*seq).clone();
                let restart = crate::sequences::apply_options(txn.catalog(), &mut new, options, false)?;
                if restart.is_none() {
                    crate::sequences::check_restart(&new, txn.database().sequence_state(&seq).0)?;
                }
                check_whole_tree(txn, table, recurse, "change identity column")?;
                if let Some(at) = restart {
                    txn.restart_sequence(&new, Some(at));
                }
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
/// children and partitions the drop recursed into. Defaults elsewhere drawing from such a sequence
/// block the drop (2BP01) unless CASCADE, which drops those defaults.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drop_orphaned(
    txn: &mut Txn,
    before: &[Arc<SequenceDef>],
    column: &str,
    table: &QualName,
    cascade: bool,
    notices: &mut Vec<Notice>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let gone: Vec<&Arc<SequenceDef>> =
        before.iter().filter(|s| txn.catalog().sequence(&s.schema, &s.name).is_some() && !owner_column_exists(txn.catalog(), s)).collect();
    let describe = |cat: &pgmem_catalog::Catalog, (t, slot): &(QualName, usize)| {
        let col = cat.table_q(t).map(|d| d.columns[*slot].name.clone()).unwrap_or_default();
        format!("default value for column {col} of table {}", crate::ddl::display_name(cat, t))
    };
    let mut users = Vec::new();
    let mut lines = Vec::new();
    for s in &gone {
        let name = crate::ddl::display_name(txn.catalog(), &QualName::new(&s.schema, &s.name));
        for d in crate::deps::defaults_using_sequence(txn.catalog(), s.oid) {
            lines.push(format!("{} depends on sequence {name}", describe(txn.catalog(), &d)));
            if !users.contains(&d) {
                users.push(d);
            }
        }
    }
    let shown = |s: &SequenceDef| crate::ddl::display_name(txn.catalog(), &QualName::new(&s.schema, &s.name));
    let roots: Vec<_> = gone.iter().map(|s| (s.oid, format!("sequence {}", shown(s)))).collect();
    let readers = crate::readers::of_relations(txn.catalog(), &roots, &[]);
    lines.extend(crate::readers::lines(txn.catalog(), &readers, &[]));
    if !lines.is_empty() && !cascade {
        let what = format!("{column} of table {}", crate::ddl::display_name(txn.catalog(), table));
        return Err(crate::ddl::dependents_error("column", &what, lines.join("\n")));
    }
    let mut members: Vec<String> = users.iter().map(|d| describe(txn.catalog(), d)).collect();
    for d in &users {
        if let Some(t) = txn.catalog().table_q(&d.0).cloned() {
            let mut def = (*t).clone();
            def.columns[d.1].default = None;
            txn.catalog_mut().replace_table(&d.0, def);
        }
    }
    crate::readers::drop_all(txn, &readers, &[], &mut members, env, state)?;
    if !members.is_empty() {
        notices.push(crate::ddl::cascade_notice(&members));
    }
    for s in gone {
        txn.catalog_mut().drop_sequence(&QualName::new(&s.schema, &s.name));
    }
    Ok(())
}
