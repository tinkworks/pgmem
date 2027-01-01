//! `ALTER {TABLE | INDEX | VIEW | MATERIALIZED VIEW} name action [, ...]`: which relation kinds
//! an action applies to (`ATSimplePermissions`), the order actions run in (`AlterTablePass`) and
//! the actions on indexes. What each action does to a table is in `ddl` and `ddl_attrs`.

use crate::catalog_views::index_column_names;
use crate::eval::StatementState;
use crate::row_checks::RowChecks;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, IndexDef, QualName, Relation, TableDef};
use pgmem_ir::{self as ir, AlterTableAction as A, ObjectType, StatisticsColumn, TableConstraintKind as K};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::borrow::Cow;

pub(crate) fn alter_table(at: &ir::AlterTable, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let tag = crate::reloptions::alter_tag(at.object);
    let name = at.name.base();
    let Some(rel) = txn.catalog().lookup_relation(&at.name)? else {
        if let Some(t) = txn.catalog().find_composite_relation(&at.name)? {
            // Only its columns can be renamed so.
            if let [A::RenameColumn { old, new }] = at.actions.as_slice() {
                let renamed = crate::typeattrs::rename_attribute(&at.name, old, new, false, txn, env, state)?;
                return Ok(QueryResult { tag: tag.to_owned(), ..renamed });
            }
            if matches!(at.object, ObjectType::View | ObjectType::MaterializedView) {
                let what = if at.object == ObjectType::View { "view" } else { "materialized view" };
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not a {what}")));
            }
            return Err(is_composite(&t.name));
        }
        if !at.if_exists {
            return Err(SqlError::undefined_table(&at.name.to_string()));
        }
        let message = format!("relation \"{name}\" does not exist, skipping");
        let notices = vec![Notice { severity: "NOTICE", code: "00000", message }];
        return Ok(QueryResult { tag: tag.to_owned(), notices, ..Default::default() });
    };
    let kind = RelKind::of(txn.catalog(), &rel);
    let expected = match at.object {
        ObjectType::Index => Some(("an index", matches!(kind, RelKind::Index | RelKind::PartitionedIndex))),
        ObjectType::View => Some(("a view", kind == RelKind::View)),
        ObjectType::MaterializedView => Some(("a materialized view", kind == RelKind::MatView)),
        _ => None,
    };
    if let Some((what, false)) = expected {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not {what}")));
    }
    for action in &at.actions {
        kind.check(rel.name(), action)?;
    }
    match &rel {
        Relation::Table(t) => {
            let renames = |a: &A| matches!(a, A::RenameTable { .. } | A::RenameColumn { .. } | A::RenameConstraint { .. });
            if !at.actions.iter().all(renames) {
                crate::triggers::check_no_pending_events(t, "ALTER TABLE", env, state)?;
            }
            at.actions.iter().try_for_each(|a| crate::typed_tables::check_alter(t, a))?;
            alter_columns(&at.actions, at.only, t.qualified(), txn, env, state)?;
        }
        _ => {
            let mut actions: Vec<&A> = at.actions.iter().collect();
            actions.sort_by_key(|a| pass(a));
            for action in actions {
                match (action, &rel) {
                    (A::RelOptions { reset, options }, _) => {
                        crate::reloptions::alter_relation(at.object, &at.name, false, *reset, options, txn)?;
                    }
                    (A::SetStatistics { column, target }, Relation::Index { index, .. }) => {
                        let target = statistics_target(*target, state)?;
                        set_index_statistics(txn, index.oid, column, target, !at.only)?;
                    }
                    (A::RenameTable { new }, Relation::Sequence(seq)) => crate::ddl_sequences::rename_sequence(txn, seq, new)?,
                    (A::SetDefault { .. } | A::DropDefault { .. }, Relation::View(_)) => {
                        return Err(SqlError::feature_not_supported("column defaults of a view are not supported by pgmem"));
                    }
                    _ => {
                        let kind = rel.kind_name();
                        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not a table (it is a {kind})")));
                    }
                }
            }
        }
    }
    Ok(QueryResult { tag: tag.to_owned(), ..Default::default() })
}

/// ALTER TABLE of the composite type `name`.
pub(crate) fn is_composite(name: &str) -> SqlError {
    SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is a composite type")).with_hint("Use ALTER TYPE instead.")
}

#[derive(Clone, Copy, PartialEq)]
enum RelKind {
    Table,
    PartitionedTable,
    View,
    MatView,
    Sequence,
    Index,
    PartitionedIndex,
}

impl RelKind {
    fn of(catalog: &Catalog, rel: &Relation) -> RelKind {
        match rel {
            Relation::Table(t) if t.matview.is_some() => RelKind::MatView,
            Relation::Table(t) if catalog.is_partitioned(t.oid) => RelKind::PartitionedTable,
            Relation::Table(_) => RelKind::Table,
            Relation::View(_) => RelKind::View,
            Relation::Sequence(_) => RelKind::Sequence,
            Relation::Index { table, .. } => {
                let partitioned = catalog.table_q(table).is_some_and(|t| catalog.is_partitioned(t.oid));
                if partitioned { RelKind::PartitionedIndex } else { RelKind::Index }
            }
        }
    }

    /// `errdetail_relkind_not_supported`'s name for the kind.
    fn plural(self) -> &'static str {
        match self {
            RelKind::Table => "tables",
            RelKind::PartitionedTable => "partitioned tables",
            RelKind::View => "views",
            RelKind::MatView => "materialized views",
            RelKind::Sequence => "sequences",
            RelKind::Index => "indexes",
            RelKind::PartitionedIndex => "partitioned indexes",
        }
    }

    /// Whether PostgreSQL has `action` for this kind of relation (`ATPrepCmd`'s
    /// `ATSimplePermissions` masks). The errors of ATTACH / DETACH PARTITION on a plain table
    /// come from `partition`.
    fn allows(self, action: &A) -> bool {
        use RelKind as R;
        match action {
            // Statements of their own, or allowed for every kind.
            A::RenameTable { .. } | A::RenameColumn { .. } | A::RenameConstraint { .. } | A::OwnerTo(_) => true,
            A::SetDefault { .. } | A::DropDefault { .. } | A::AddIdentity { .. } | A::SetIdentity { .. } | A::DropIdentity { .. } => {
                matches!(self, R::Table | R::PartitionedTable | R::View)
            }
            A::SetStatistics { .. } => matches!(self, R::Table | R::PartitionedTable | R::MatView | R::Index | R::PartitionedIndex),
            A::SetStorage { .. } | A::SetCompression { .. } | A::ReplicaIdentity { .. } | A::ClusterOn(_) => {
                matches!(self, R::Table | R::PartitionedTable | R::MatView)
            }
            A::SetUnlogged(_) => matches!(self, R::Table | R::Sequence),
            A::RelOptions { .. } => !matches!(self, R::Sequence | R::PartitionedIndex),
            _ => matches!(self, R::Table | R::PartitionedTable),
        }
    }

    fn check(self, name: &str, action: &A) -> SqlResult<()> {
        if self.allows(action) {
            return Ok(());
        }
        let message = format!("ALTER action {} cannot be performed on relation \"{name}\"", action_name(action));
        Err(SqlError::new(code::WRONG_OBJECT_TYPE, message).with_detail(format!("This operation is not supported for {}.", self.plural())))
    }
}

/// `alter_table_type_to_string`.
fn action_name(action: &A) -> &'static str {
    match action {
        A::AddColumn { .. } => "ADD COLUMN",
        A::DropColumn { .. } => "DROP COLUMN",
        A::SetDefault { .. } | A::DropDefault { .. } => "ALTER COLUMN ... SET DEFAULT",
        A::SetNotNull { .. } => "ALTER COLUMN ... SET NOT NULL",
        A::DropNotNull { .. } => "ALTER COLUMN ... DROP NOT NULL",
        A::SetExpression { .. } => "ALTER COLUMN ... SET EXPRESSION",
        A::DropExpression { .. } => "ALTER COLUMN ... DROP EXPRESSION",
        A::SetStatistics { .. } => "ALTER COLUMN ... SET STATISTICS",
        A::SetStorage { .. } => "ALTER COLUMN ... SET STORAGE",
        A::SetCompression { .. } => "ALTER COLUMN ... SET COMPRESSION",
        A::AlterType { .. } => "ALTER COLUMN ... SET DATA TYPE",
        A::AddIdentity { .. } => "ALTER COLUMN ... ADD IDENTITY",
        A::SetIdentity { .. } => "ALTER COLUMN ... SET",
        A::DropIdentity { .. } => "ALTER COLUMN ... DROP IDENTITY",
        A::AddConstraint(_) => "ADD CONSTRAINT",
        A::AlterConstraint { .. } => "ALTER CONSTRAINT",
        A::ValidateConstraint { .. } => "VALIDATE CONSTRAINT",
        A::DropConstraint { .. } => "DROP CONSTRAINT",
        A::OwnerTo(_) => "OWNER TO",
        A::ClusterOn(Some(_)) => "CLUSTER ON",
        A::ClusterOn(None) => "SET WITHOUT CLUSTER",
        A::SetUnlogged(false) => "SET LOGGED",
        A::SetUnlogged(true) => "SET UNLOGGED",
        A::RelOptions { reset: false, .. } => "SET",
        A::RelOptions { reset: true, .. } => "RESET",
        A::EnableTrigger { name: None, internal: false, mode } => {
            if *mode == 'D' {
                "DISABLE TRIGGER USER"
            } else {
                "ENABLE TRIGGER USER"
            }
        }
        A::EnableTrigger { name, mode, .. } => match (mode, name) {
            ('D', None) => "DISABLE TRIGGER ALL",
            ('D', Some(_)) => "DISABLE TRIGGER",
            ('R', _) => "ENABLE REPLICA TRIGGER",
            ('A', _) => "ENABLE ALWAYS TRIGGER",
            (_, None) => "ENABLE TRIGGER ALL",
            (_, Some(_)) => "ENABLE TRIGGER",
        },
        A::EnableRule { mode, .. } => match mode {
            'D' => "DISABLE RULE",
            'R' => "ENABLE REPLICA RULE",
            'A' => "ENABLE ALWAYS RULE",
            _ => "ENABLE RULE",
        },
        A::Inherit(_) => "INHERIT",
        A::NoInherit(_) => "NO INHERIT",
        A::OfType(Some(_)) => "OF",
        A::OfType(None) => "NOT OF",
        A::ReplicaIdentity { .. } => "REPLICA IDENTITY",
        A::RowSecurity(true) => "ENABLE ROW SECURITY",
        A::RowSecurity(false) => "DISABLE ROW SECURITY",
        A::ForceRowSecurity(true) => "FORCE ROW SECURITY",
        A::ForceRowSecurity(false) => "NO FORCE ROW SECURITY",
        A::AttachPartition { .. } => "ATTACH PARTITION",
        A::DetachPartition { .. } => "DETACH PARTITION",
        A::RenameTable { .. } | A::RenameColumn { .. } | A::RenameConstraint { .. } => "RENAME",
    }
}

/// Runs the actions on table `current` pass by pass, then checks the existing rows.
pub(crate) fn alter_columns(
    actions: &[A],
    only: bool,
    mut current: QualName,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let mut passes: [Vec<Cow<A>>; PASSES] = Default::default();
    for action in actions {
        passes[pass(action)].push(Cow::Borrowed(action));
    }
    *state.row_checks.borrow_mut() = Some(RowChecks::default());
    for i in 0..PASSES {
        if i == INDEXES {
            build_indexes(txn, env, state)?;
        }
        for action in std::mem::take(&mut passes[i]) {
            // A new column's REFERENCES can name a key that a later pass adds, its CHECKs a column.
            let (action, constraints) = match &*action {
                A::AddColumn { if_not_exists, column } => {
                    let exists = txn.catalog().table_q(&current).is_some_and(|t| t.column_index(&column.name).is_some());
                    let (column, constraints) = split_constraints(column);
                    let action = A::AddColumn { if_not_exists: *if_not_exists, column };
                    (Cow::Owned(action), if exists { Vec::new() } else { constraints })
                }
                _ => (action, Vec::new()),
            };
            passes[INLINE_CONSTRAINTS].extend(constraints.into_iter().map(Cow::Owned));
            // DROP COLUMN takes the sequences its column (or a recursed-into child's) owns.
            let owned = matches!(*action, A::DropColumn { .. }).then(|| crate::ddl_sequences::column_owned(txn.catalog()));
            for column in new_key_columns(txn, &current, &action, only) {
                current = crate::inherit::alter(txn, &current, &A::SetNotNull { column }, only, env, state)?;
            }
            current = crate::inherit::alter(txn, &current, &action, only, env, state)?;
            if let Some(owned) = owned {
                crate::ddl_sequences::drop_orphaned(txn, &owned);
            }
            if i == INDEXES {
                build_indexes(txn, env, state)?;
            }
        }
    }
    let checks = state.row_checks.borrow_mut().take().unwrap_or_default();
    // Once, after all actions: the rewrite also stores the columns added with a constant default.
    checks.rewritten_tables().for_each(|t| crate::scan_counts::missing_stored(txn, t));
    checks.finish(txn, env, state)
}

fn build_indexes(txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    state.row_checks.borrow_mut().as_mut().map_or(Ok(()), |checks| checks.build_indexes(txn, env, state))
}

/// The columns to set NOT NULL, on the children too, before `action` adds its primary key
/// (`ATPrepAddPrimaryKey`). With `ONLY` they are left to `add_constraint`.
fn new_key_columns(txn: &Txn, table: &QualName, action: &A, only: bool) -> Vec<String> {
    match (action, txn.catalog().table_q(table)) {
        (A::AddConstraint(c), Some(table)) if !only && table.primary_key().is_none() => nullable_key_columns(table, &c.kind),
        _ => Vec::new(),
    }
}

/// The nullable columns of the primary key that constraint `kind` gives `table`. The key makes
/// them NOT NULL in the children as well, so `ownership` checks those when there are any.
pub(crate) fn nullable_key_columns(table: &TableDef, kind: &K) -> Vec<String> {
    let key: Vec<&String> = match kind {
        K::PrimaryKey(columns) | K::Temporal { primary: true, columns } => columns.iter().collect(),
        K::UsingIndex { primary: true, index } => {
            // An index that can't back the key reaches no children: `add_constraint` reports it.
            let Ok(pos) = crate::bind::ddl::constraint_index(table, index) else { return Vec::new() };
            table.indexes[pos].columns.iter().map(|&c| &table.columns[c].name).collect()
        }
        _ => return Vec::new(),
    };
    key.into_iter().filter(|name| table.column(name).is_some_and(|c| !c.not_null)).cloned().collect()
}

/// A new column without its `CHECK`s and `REFERENCES`, and those as `ADD CONSTRAINT` actions,
/// which reach the children as constraints of the parent do (`transformAlterTableStmt`).
fn split_constraints(column: &ir::ColumnDef) -> (ir::ColumnDef, Vec<A>) {
    let mut column = column.clone();
    let mut checks = Vec::new();
    let mut foreign_keys = Vec::new();
    column.constraints.retain(|c| {
        let (list, kind) = match &c.kind {
            ir::ColumnConstraintKind::Check(expr) => (&mut checks, K::Check(expr.clone())),
            ir::ColumnConstraintKind::References(references) => {
                (&mut foreign_keys, K::ForeignKey { columns: vec![column.name.clone()], references: references.clone() })
            }
            _ => return true,
        };
        list.push(A::AddConstraint(ir::TableConstraint {
            name: c.name.clone(),
            kind,
            timing: c.timing,
            reloptions: Vec::new(),
            include: Vec::new(),
        }));
        false
    });
    checks.append(&mut foreign_keys);
    (column, checks)
}

const PASSES: usize = 11;
/// The pass of constraints with an index. Those written with a new column are built first.
const INDEXES: usize = 6;
/// The pass of the checks and foreign keys written with a new column, ahead of the other constraints.
const INLINE_CONSTRAINTS: usize = 8;

/// The pass an action runs in (`AlterTablePass`): whatever their order in the statement, drops
/// come first, then type changes, new columns, constraints, and the attribute actions last. The
/// rows are checked after all of them (`row_checks`).
fn pass(action: &A) -> usize {
    match action {
        A::DropColumn { .. }
        | A::DropDefault { .. }
        | A::DropNotNull { .. }
        | A::DropExpression { .. }
        | A::DropIdentity { .. }
        | A::DropConstraint { .. } => 0,
        A::AlterType { .. } => 1,
        A::AddColumn { .. } => 2,
        A::SetExpression { .. } => 3,
        A::SetNotNull { .. } => 4,
        A::AddConstraint(c) => match c.kind {
            K::NotNull(_) => 5,
            K::Check(_) | K::ForeignKey { .. } => 9,
            _ => INDEXES,
        },
        A::SetDefault { .. } | A::AddIdentity { .. } => 7,
        _ => 10,
    }
}

/// A `SET STATISTICS` target as stored: None for the default (-1), at most 10000.
pub(crate) fn statistics_target(target: i64, state: &StatementState) -> SqlResult<Option<i16>> {
    const MAX: i16 = 10_000;
    if target == -1 {
        return Ok(None);
    }
    if target < 0 {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("statistics target {target} is too low")));
    }
    Ok(Some(i16::try_from(target).ok().filter(|t| *t <= MAX).unwrap_or_else(|| {
        state.notices.borrow_mut().push(Notice {
            severity: "WARNING",
            code: code::INVALID_PARAMETER_VALUE,
            message: format!("lowering statistics target to {MAX}"),
        });
        MAX
    })))
}

/// `ALTER INDEX ... SET STATISTICS`, which only expression columns take; a partitioned index's
/// partitions get it too.
fn set_index_statistics(txn: &mut Txn, index: u32, column: &StatisticsColumn, target: Option<i16>, recurse: bool) -> SqlResult<()> {
    let Some(Relation::Index { table, index }) = txn.catalog().relation_by_oid(index) else {
        return Err(SqlError::internal("index disappeared"));
    };
    let mut def = txn.catalog().table_q(&table).map(|t| (**t).clone()).ok_or_else(|| SqlError::undefined_table(&table.name))?;
    let names = index_column_names(&def, &index);
    let slot = index_column(&index, &names, column)?;
    let unsupported = |what: &str| {
        SqlError::feature_not_supported(format!("cannot alter statistics on {what} column \"{}\" of index \"{}\"", names[slot], index.name))
    };
    match index.key_attnums(&def).get(slot) {
        None => return Err(unsupported("included")),
        Some(0) => {}
        Some(_) => return Err(unsupported("non-expression").with_hint("Alter statistics on table column instead.")),
    }
    for i in def.indexes.iter_mut().filter(|i| i.oid == index.oid) {
        i.stattargets.resize(names.len(), None);
        i.stattargets[slot] = target;
    }
    replace(txn, &table, def);
    if recurse {
        for child in txn.catalog().index_children(index.oid) {
            set_index_statistics(txn, child, column, target, true)?;
        }
    }
    Ok(())
}

fn index_column(index: &IndexDef, names: &[String], column: &StatisticsColumn) -> SqlResult<usize> {
    let (slot, shown) = match column {
        StatisticsColumn::Name(n) => (names.iter().position(|c| c == n), format!("\"{n}\"")),
        StatisticsColumn::Number(n) => {
            (usize::try_from(*n).ok().and_then(|n| n.checked_sub(1)).filter(|i| *i < names.len()), format!("number {n}"))
        }
    };
    slot.ok_or_else(|| SqlError::undefined_column(&format!("{shown} of relation \"{}\"", index.name)))
}

fn replace(txn: &mut Txn, name: &QualName, def: pgmem_catalog::TableDef) {
    txn.catalog_mut().replace_table(name, def);
}
