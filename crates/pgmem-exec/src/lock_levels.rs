//! The relation locks each statement takes, after Postgres (`LockTableCommand`, the parser's
//! and planner's relation locks, `AlterTableGetLockLevel` and the DDL commands' own lock
//! levels). A conflicting lock waits for its holder (see `pgmem_storage::locks`); granted
//! ones are listed in `pg_locks`.

use pgmem_catalog::{Catalog, Oid, Relation, TableDef};
use pgmem_ir::{self as ir, AlterTableAction, Statement};
use pgmem_storage::locks::TableLockMode;
use pgmem_types::{SqlError, SqlResult, code};

pub const ACCESS_SHARE: TableLockMode = 1;
pub const ROW_SHARE: TableLockMode = 2;
pub const ROW_EXCLUSIVE: TableLockMode = 3;
pub const SHARE_UPDATE_EXCLUSIVE: TableLockMode = 4;
pub const SHARE: TableLockMode = 5;
pub const SHARE_ROW_EXCLUSIVE: TableLockMode = 6;
pub const EXCLUSIVE: TableLockMode = 7;
pub const ACCESS_EXCLUSIVE: TableLockMode = 8;

/// A table and, as the planner opens them, its indexes; a partitioned table with the
/// partitions below it that `reachable` names (`partition_prune`: those its WHERE clause does
/// not rule out), every one without it.
pub fn table_with_indexes(
    catalog: &Catalog,
    table: &TableDef,
    mode: TableLockMode,
    reachable: Option<&[std::sync::Arc<TableDef>]>,
    out: &mut Vec<(Oid, TableLockMode)>,
) {
    out.push((table.oid, mode));
    out.extend(table.indexes.iter().map(|i| (i.oid, mode)));
    let partitions = reachable.map_or_else(|| catalog.partition_descendants(table.oid), <[_]>::to_vec);
    for part in partitions {
        out.push((part.oid, mode));
        out.extend(part.indexes.iter().map(|i| (i.oid, mode)));
    }
}

/// `table`'s regular-inheritance descendants and their indexes, in `mode`.
pub fn inherit_children(catalog: &Catalog, table: Oid, mode: TableLockMode, out: &mut Vec<(Oid, TableLockMode)>) {
    for child in catalog.inherit_descendants(table) {
        out.push((child.oid, mode));
        out.extend(child.indexes.iter().map(|i| (i.oid, mode)));
    }
}

/// The relations `LOCK TABLE name` locks: the table and (without ONLY) its partitions; a
/// view and, recursively, the relations its query reads.
pub fn lock_statement_targets(catalog: &Catalog, name: &ir::ObjectName, only: bool) -> SqlResult<Vec<(Oid, String)>> {
    let mut out = Vec::new();
    lock_target(catalog, name, only, &mut out, 0)?;
    Ok(out)
}

fn lock_target(catalog: &Catalog, name: &ir::ObjectName, only: bool, out: &mut Vec<(Oid, String)>, depth: usize) -> SqlResult<()> {
    let Some(rel) = catalog.find_relation(name)? else {
        return Err(SqlError::undefined_table(&name.to_string()));
    };
    match &rel {
        Relation::Table(t) => {
            out.push((t.oid, t.name.clone()));
            if !only {
                out.extend(catalog.partition_descendants(t.oid).iter().map(|p| (p.oid, p.name.clone())));
                out.extend(catalog.inherit_descendants(t.oid).iter().map(|c| (c.oid, c.name.clone())));
            }
        }
        Relation::View(v) => {
            out.push((v.oid, v.name.clone()));
            if depth < 32 {
                for base in pgmem_types::context::with_search_path(&v.search_path, || crate::views::referenced_relations(&v.query)) {
                    if catalog.find_relation(&base).ok().flatten().is_some() {
                        lock_target(catalog, &base, false, out, depth + 1)?;
                    }
                }
            }
        }
        Relation::Sequence(s) => return Err(cannot_lock(&s.name, "sequences")),
        Relation::Index { index, .. } => return Err(cannot_lock(&index.name, "indexes")),
    }
    Ok(())
}

fn cannot_lock(name: &str, what: &str) -> SqlError {
    SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot lock relation \"{name}\""))
        .with_detail(format!("This operation is not supported for {what}."))
}

/// Storage parameters that need ACCESS EXCLUSIVE to change (`reloptions.c`, PostgreSQL 18:
/// every other parameter is set at SHARE UPDATE EXCLUSIVE).
const ACCESS_EXCLUSIVE_OPTIONS: [&str; 9] = [
    "autosummarize",
    "user_catalog_table",
    "fastupdate",
    "security_barrier",
    "security_invoker",
    "pages_per_range",
    "gin_pending_list_limit",
    "buffering",
    "check_option",
];

/// The lock level of `SET (...)` / `RESET (...)` (`AlterTableGetRelOptionsLockLevel`): the
/// strongest of the parameters', ACCESS EXCLUSIVE for an empty list.
fn relopts_level(options: &[ir::RelOption]) -> TableLockMode {
    if options.is_empty() || options.iter().any(|o| ACCESS_EXCLUSIVE_OPTIONS.contains(&o.name.as_str())) {
        ACCESS_EXCLUSIVE
    } else {
        SHARE_UPDATE_EXCLUSIVE
    }
}

/// The lock level of one ALTER TABLE subcommand on the altered table (`AlterTableGetLockLevel`
/// of PostgreSQL 18, checked against a running server's `pg_locks`). Subcommands not listed
/// are ACCESS EXCLUSIVE, as in PostgreSQL; the statement's level is the strongest of them,
/// at least SHARE UPDATE EXCLUSIVE.
fn alter_action_level(a: &AlterTableAction) -> TableLockMode {
    match a {
        AlterTableAction::ValidateConstraint { .. }
        | AlterTableAction::AttachPartition { .. }
        | AlterTableAction::SetStatistics { .. }
        | AlterTableAction::ClusterOn(_) => SHARE_UPDATE_EXCLUSIVE,
        AlterTableAction::RelOptions { options, .. } => relopts_level(options),
        AlterTableAction::EnableTrigger { .. } => SHARE_ROW_EXCLUSIVE,
        AlterTableAction::AddConstraint(c) if is_foreign_key(c) => SHARE_ROW_EXCLUSIVE,
        _ => ACCESS_EXCLUSIVE,
    }
}

fn is_foreign_key(c: &ir::TableConstraint) -> bool {
    matches!(c.kind, ir::TableConstraintKind::ForeignKey { .. })
}

fn foreign_table(c: &ir::TableConstraint) -> Option<&ir::ObjectName> {
    match &c.kind {
        ir::TableConstraintKind::ForeignKey { references, .. } => Some(&references.table),
        _ => None,
    }
}

/// The tables a column's `REFERENCES` name.
fn column_references(column: &ir::ColumnDef) -> impl Iterator<Item = &ir::ObjectName> {
    column.constraints.iter().filter_map(|c| match &c.kind {
        ir::ColumnConstraintKind::References(r) => Some(&r.table),
        _ => None,
    })
}

/// The tables below the altered one that an ALTER TABLE subcommand without `ONLY` changes too, and so
/// locks as it locks that one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    Table,
    Partitions,
    /// Partitions and inheritance children.
    Children,
}

/// How far a subcommand reaches (`ATPrepCmd` of PostgreSQL 18, checked against a running server's
/// `pg_locks`). Every ADD CONSTRAINT locks the children, whether they get the constraint or not.
fn reach(catalog: &Catalog, table: &TableDef, a: &AlterTableAction) -> Reach {
    use AlterTableAction as A;
    let children_if = |yes: bool| if yes { Reach::Children } else { Reach::Table };
    match a {
        A::AddColumn { .. }
        | A::DropColumn { .. }
        | A::RenameColumn { .. }
        | A::AddConstraint(_)
        | A::SetDefault { .. }
        | A::DropDefault { .. }
        | A::AlterType { .. }
        | A::SetExpression { .. }
        | A::DropExpression { .. }
        | A::SetStatistics { .. }
        | A::SetStorage { .. } => Reach::Children,
        A::SetNotNull { column } => children_if(!table.column(column).is_some_and(|c| c.not_null && c.not_null_validated)),
        A::DropNotNull { column } => children_if(table.column(column).is_some_and(|c| c.not_null && !c.not_null_no_inherit)),
        A::DropConstraint { name, .. } if !crate::inherit::renames_children(catalog, table, name) => Reach::Partitions,
        A::DropConstraint { .. } => Reach::Children,
        A::RenameConstraint { old, .. } => children_if(crate::inherit::renames_children(catalog, table, old)),
        A::ValidateConstraint { name } if is_validated(table, name) => Reach::Table,
        A::ValidateConstraint { name } if crate::inherit::renames_children(catalog, table, name) => Reach::Children,
        A::ValidateConstraint { .. } => Reach::Partitions,
        A::EnableTrigger { name, internal, .. } if toggles_row_trigger(catalog, table, name.as_deref(), *internal) => Reach::Partitions,
        A::AlterConstraint { .. } | A::AddIdentity { .. } | A::SetIdentity { .. } | A::DropIdentity { .. } => Reach::Partitions,
        _ => Reach::Table,
    }
}

/// Whether `{ENABLE | DISABLE} TRIGGER {name | ALL | USER}` changes a row trigger, whose clones on
/// the partitions follow (`EnableDisableTrigger`). `ALL` (`internal`) includes those of foreign keys,
/// on both tables, and of deferrable unique and exclusion constraints.
fn toggles_row_trigger(catalog: &Catalog, table: &TableDef, name: Option<&str>, internal: bool) -> bool {
    use pgmem_catalog::ConstraintKind as K;
    catalog.table_triggers(table.oid).iter().any(|t| t.for_each_row && name.is_none_or(|n| n == t.name))
        || internal
            && (table.constraints.iter().any(|c| match c.kind {
                K::ForeignKey { .. } => true,
                K::Check { .. } => false,
                _ => c.deferrable,
            }) || is_referenced(catalog, table))
}

/// Whether a foreign key refers to `table`, or to a table it is a partition of (`addFkRecurseReferenced`).
fn is_referenced(catalog: &Catalog, table: &TableDef) -> bool {
    let mut names = vec![table.qualified()];
    names.extend(catalog.partition_ancestors(table.oid).into_iter().filter_map(|a| catalog.table_by_oid(a)).map(|t| t.qualified()));
    names.iter().any(|n| catalog.tables_referring_to(n).next().is_some())
}

/// Whether the constraint `name` of `table` holds for every row already.
fn is_validated(table: &TableDef, name: &str) -> bool {
    match table.constraints.iter().find(|c| c.name == name) {
        Some(c) => c.validated,
        None => table.live_columns().all(|(_, c)| c.not_null_validated || crate::inherit::not_null_name(table, c) != name),
    }
}

fn relation_oid(catalog: &Catalog, name: &ir::ObjectName) -> Option<Oid> {
    catalog.find_relation(name).ok().flatten().map(|r| r.oid())
}

fn table_of(catalog: &Catalog, name: &ir::ObjectName) -> Option<std::sync::Arc<TableDef>> {
    match catalog.find_relation(name).ok().flatten() {
        Some(Relation::Table(t)) => Some(t),
        _ => None,
    }
}

/// Those of [`ddl_locks`] a `CREATE TABLE` has when it waits for its name: the parents' and `LIKE`
/// tables'. Postgres locks the default partition and the tables of foreign keys later.
pub fn locks_before_name(stmt: &Statement, catalog: &Catalog) -> Vec<(Oid, TableLockMode)> {
    let mut l = Locks { catalog, out: Vec::new(), going: Vec::new() };
    if let Statement::CreateTable(ct) = stmt {
        l.parents(ct);
    }
    l.out
}

/// The locks a DDL statement takes on relations that exist before it runs.
pub fn ddl_locks(stmt: &Statement, catalog: &Catalog) -> Vec<(Oid, TableLockMode)> {
    let mut l = Locks { catalog, out: Vec::new(), going: Vec::new() };
    match stmt {
        Statement::AlterTable(at) => l.alter_table(at),
        Statement::CreateTable(ct) => l.create_table(ct),
        Statement::AlterDomain(ad) => l.alter_domain(ad),
        Statement::AlterType(at) => l.alter_type(at),
        Statement::CreateStatistics(cs) => cs.tables.iter().for_each(|t| l.on(t, SHARE_UPDATE_EXCLUSIVE)),
        Statement::CreatePolicy(cp) => l.on(&cp.table, ACCESS_EXCLUSIVE),
        Statement::AlterPolicy(ap) => l.on(&ap.table, ACCESS_EXCLUSIVE),
        Statement::DropPolicy { table, .. } => l.on(table, ACCESS_EXCLUSIVE),
        Statement::CreateIndex(ci) => l.create_index(ci),
        // A row trigger is cloned to the partitions (`CreateTriggerFiringOn`).
        Statement::CreateTrigger(ct) => {
            l.trigger(&ct.table, SHARE_ROW_EXCLUSIVE, ct.for_each_row);
            ct.constraint_from.iter().for_each(|from| l.on(from, ACCESS_SHARE));
        }
        Statement::DropTrigger { name, table, .. } => l.drop_trigger(name, table),
        // `renametrig` locks every partition, also for a statement trigger, which has no clones.
        Statement::RenameTrigger { table, .. } => l.trigger(table, ACCESS_EXCLUSIVE, true),
        Statement::RenameRule { table, .. } | Statement::DropRule { table, .. } => {
            l.on(table, ACCESS_EXCLUSIVE);
        }
        Statement::CreateRule(cr) => l.create_rule(cr),
        Statement::Reindex(r) => l.reindex(r),
        // `ALL TABLES IN SCHEMA` takes none.
        Statement::Grant(g) => {
            if let ir::GrantTarget::Tables(names) | ir::GrantTarget::Sequences(names) = &g.target {
                names.iter().for_each(|n| l.on(n, ACCESS_SHARE));
            }
        }
        Statement::Comment { target, name, .. } => l.comment(target, name),
        Statement::AlterRelOptions { name, options, .. } => l.on(name, relopts_level(options)),
        Statement::RenameIndex { name, .. } => l.on(name, SHARE_UPDATE_EXCLUSIVE),
        Statement::RenameView { name, .. } | Statement::SetSchema { name, .. } => l.on(name, ACCESS_EXCLUSIVE),
        Statement::AlterOwner {
            name,
            object: ir::OwnedObject::View | ir::OwnedObject::Sequence | ir::OwnedObject::MaterializedView,
            ..
        } => l.on(name, ACCESS_EXCLUSIVE),
        Statement::AlterSequence { name, rename_to: Some(_), .. } => l.on(name, ACCESS_EXCLUSIVE),
        Statement::AlterSequence { name, .. } => {
            l.on(name, SHARE_ROW_EXCLUSIVE);
            l.on(name, ROW_EXCLUSIVE);
        }
        Statement::RefreshMatview { name, concurrently, .. } => l.on(name, if *concurrently { EXCLUSIVE } else { ACCESS_EXCLUSIVE }),
        Statement::Truncate(t) => {
            for (i, n) in t.tables.iter().enumerate() {
                if let Some(def) = table_of(catalog, n) {
                    table_with_indexes(catalog, &def, ACCESS_EXCLUSIVE, None, &mut l.out);
                    if !t.only.get(i).copied().unwrap_or(false) {
                        inherit_children(catalog, def.oid, ACCESS_EXCLUSIVE, &mut l.out);
                    }
                }
            }
            if t.cascade {
                for def in crate::ddl::truncate_cascade(catalog, t) {
                    table_with_indexes(catalog, &def, ACCESS_EXCLUSIVE, Some(&[]), &mut l.out);
                }
            }
        }
        Statement::Drop(d) if matches!(d.object_type, ir::ObjectType::Type | ir::ObjectType::Domain) => {
            let types: Vec<Oid> = d.names.iter().filter_map(|n| catalog.lookup_type(n).ok().flatten()).map(|t| t.oid).collect();
            types.iter().for_each(|t| l.composite(*t, ACCESS_EXCLUSIVE));
            if d.cascade {
                l.drop_types(&types);
            }
        }
        Statement::Drop(d) => {
            // A schema's name is no relation's.
            if d.object_type != ir::ObjectType::Schema {
                l.drop(&d.names, d.concurrently);
            }
            if d.cascade && matches!(d.object_type, ir::ObjectType::Table | ir::ObjectType::View | ir::ObjectType::MaterializedView) {
                // What uses the row types goes too.
                let relations = d.names.iter().filter_map(|n| catalog.find_relation(n).ok().flatten());
                let relations = relations.flat_map(|r| {
                    let partitions = crate::readers::partitions(catalog, r.oid());
                    [r.oid()].into_iter().chain(partitions.into_iter().map(|p| p.oid)).collect::<Vec<_>>()
                });
                let relations: Vec<Oid> = relations.collect();
                let rowtypes: Vec<Oid> = relations.iter().copied().map(crate::catalog_views::rowtype_oid_of).collect();
                l.drop_types(&rowtypes);
                l.drop_relations(relations);
            }
        }
        Statement::DropCollation { names, cascade: true, .. } => l.drop_collations(names),
        Statement::DropFunction { items, cascade: true, kind, .. } => {
            let found = |(name, types): &(ir::ObjectName, Option<Vec<ir::TypeName>>)| {
                crate::functions::find_for_drop(catalog, name, types.as_deref(), *kind).ok().flatten()
            };
            l.drop_functions(items.iter().filter_map(found).map(|f| f.oid).collect());
        }
        Statement::Cluster { table, .. } => {
            if let Some(def) = table_of(catalog, table) {
                table_with_indexes(catalog, &def, ACCESS_EXCLUSIVE, None, &mut l.out);
            }
        }
        // Parse analysis of a view's query locks the relations it reads.
        Statement::CreateView(cv) if !cv.materialized => {
            for n in crate::views::referenced_relations(&cv.query) {
                l.on(&n, ACCESS_SHARE);
            }
            if cv.or_replace {
                l.on(&cv.name, ACCESS_EXCLUSIVE);
                if let Some(view) = relation_oid(catalog, &cv.name) {
                    l.stored_rows(view);
                }
            }
        }
        // So does that of a SQL-standard body. One that does not parse is refused later.
        Statement::CreateFunction(cf) => {
            for mut s in cf.standard_body.iter().flat_map(|b| pgmem_parse::parse(b.text()).unwrap_or_default()) {
                crate::usertypes::each_relation(&mut s, |name, written| l.on(name, if written { ROW_EXCLUSIVE } else { ACCESS_SHARE }));
            }
        }
        _ => {}
    }
    l.out
}

struct Locks<'a> {
    catalog: &'a Catalog,
    out: Vec<(Oid, TableLockMode)>,
    /// The functions of a cascade whose users are locked already.
    going: Vec<Oid>,
}

impl Locks<'_> {
    fn on(&mut self, name: &ir::ObjectName, mode: TableLockMode) {
        if let Some(oid) = relation_oid(self.catalog, name) {
            self.out.push((oid, mode));
        }
    }

    /// The table of a trigger, with its partitions when they have clones of the trigger.
    fn trigger(&mut self, table: &ir::ObjectName, mode: TableLockMode, cloned: bool) {
        self.on(table, mode);
        if let (true, Some(t)) = (cloned, table_of(self.catalog, table)) {
            self.partitions(t.oid, mode);
        }
    }

    /// The table is opened to look for the trigger; only one that exists takes the stronger lock.
    fn drop_trigger(&mut self, name: &str, table: &ir::ObjectName) {
        let triggers = relation_oid(self.catalog, table).map(|t| self.catalog.table_triggers(t)).unwrap_or_default();
        if let Some(t) = triggers.iter().find(|t| t.name == name) {
            self.trigger(table, ACCESS_EXCLUSIVE, t.for_each_row);
        }
        self.on(table, ACCESS_SHARE);
    }

    /// The strongest subcommand's level on the table, plus the other tables subcommands lock.
    fn alter_table(&mut self, at: &ir::AlterTable) {
        if let Some(level) = at.actions.iter().map(alter_action_level).max() {
            self.on(&at.name, level);
            if let (false, Some(t)) = (at.only, table_of(self.catalog, &at.name)) {
                self.altered_children(&t, &at.actions, level);
            }
        }
        if at.actions.iter().any(|a| matches!(a, AlterTableAction::AddColumn { .. } | AlterTableAction::DropColumn { .. }))
            && let Some(t) = table_of(self.catalog, &at.name)
        {
            self.stored_rows(t.oid);
            if !at.only {
                self.catalog.inherit_descendants(t.oid).iter().for_each(|c| self.stored_rows(c.oid));
                self.catalog.partition_descendants(t.oid).iter().for_each(|p| self.stored_rows(p.oid));
            }
        }
        for a in &at.actions {
            match a {
                AlterTableAction::DropColumn { name, .. } => {
                    self.owned_sequences(table_of(self.catalog, &at.name), |column| column == name);
                }
                AlterTableAction::AddConstraint(c) => {
                    if let Some(ft) = foreign_table(c) {
                        self.on(&at.name, ACCESS_SHARE);
                        self.referenced(ft);
                    }
                }
                AlterTableAction::AddColumn { column, .. } => {
                    column_references(column).for_each(|ft| self.referenced(ft));
                }
                AlterTableAction::AttachPartition { partition, .. } => {
                    self.on(partition, ACCESS_EXCLUSIVE);
                    // Its partitions' rows are checked against the bound too.
                    if let Some(t) = table_of(self.catalog, partition) {
                        self.out.extend(self.catalog.partition_descendants(t.oid).iter().map(|d| (d.oid, ACCESS_EXCLUSIVE)));
                    }
                    self.default_partition(&at.name);
                    self.foreign_keys_of(&at.name);
                    // Attaching the partition's indexes to the parent's.
                    if let Some(t) = table_of(self.catalog, &at.name) {
                        self.out.extend(t.indexes.iter().map(|i| (i.oid, SHARE_UPDATE_EXCLUSIVE)));
                    }
                }
                AlterTableAction::OfType(Some(ty)) => self.of_type(ty),
                AlterTableAction::DetachPartition { partition } => self.on(partition, ACCESS_EXCLUSIVE),
                _ => {}
            }
        }
    }

    /// The children of `table` that `actions` change too, at the statement's `level`.
    fn altered_children(&mut self, table: &TableDef, actions: &[AlterTableAction], level: TableLockMode) {
        let reach = actions.iter().map(|a| reach(self.catalog, table, a)).max().unwrap_or(Reach::Table);
        if reach == Reach::Children {
            self.out.extend(self.catalog.inherit_descendants(table.oid).iter().map(|c| (c.oid, level)));
        }
        if reach >= Reach::Partitions {
            self.partitions(table.oid, level);
        }
    }

    fn partitions(&mut self, parent: Oid, mode: TableLockMode) {
        self.out.extend(self.catalog.partition_descendants(parent).iter().map(|p| (p.oid, mode)));
    }

    /// The table a new foreign key refers to, with its partitions: their rows must stay.
    fn referenced(&mut self, name: &ir::ObjectName) {
        if let Some(t) = table_of(self.catalog, name) {
            self.out.extend([(t.oid, SHARE_ROW_EXCLUSIVE), (t.oid, ACCESS_SHARE)]);
            self.out.extend(t.indexes.iter().filter(|i| i.primary).map(|i| (i.oid, ACCESS_SHARE)));
            self.partitions(t.oid, SHARE_ROW_EXCLUSIVE);
        }
    }

    /// The tables the foreign keys of `parent` refer to, which a new partition of it gets too
    /// (`CloneFkReferencing`).
    fn foreign_keys_of(&mut self, parent: &ir::ObjectName) {
        let Some(parent) = table_of(self.catalog, parent) else { return };
        for c in &parent.constraints {
            if let pgmem_catalog::ConstraintKind::ForeignKey { ref_table, .. } = &c.kind
                && let Some(t) = self.catalog.table_q(ref_table)
            {
                self.out.push((t.oid, SHARE_ROW_EXCLUSIVE));
                self.partitions(t.oid, SHARE_ROW_EXCLUSIVE);
            }
        }
    }

    /// The tables that store values of a composite or row type whose fields are to change.
    fn stored_values(&mut self, rowtype: Oid) {
        let tables = crate::rowtype_deps::stored_in(self.catalog, rowtype);
        self.out.extend(tables.into_iter().map(|(t, _)| (t, crate::rowtype_deps::REWRITE_LOCK)));
    }

    fn stored_rows(&mut self, relation: Oid) {
        self.stored_values(crate::catalog_views::rowtype_oid_of(relation));
    }

    /// The relation of a composite type.
    fn composite(&mut self, ty: Oid, mode: TableLockMode) {
        if let Some(pgmem_catalog::TypeDefKind::Composite { relid, .. }) = self.catalog.type_by_oid(ty).map(|t| &t.kind) {
            self.out.push((*relid, mode));
        }
    }

    /// The type of a typed table, which keeps its attributes until the table is committed
    /// (`check_of_type`).
    fn of_type(&mut self, ty: &ir::TypeName) {
        if let Ok((oid, _)) = crate::typed_tables::of_type(self.catalog, ty) {
            self.composite(oid, ACCESS_SHARE);
        }
    }

    /// The tables whose values of the type gain or lose an attribute, and its typed tables, which are
    /// altered as well.
    fn alter_type(&mut self, at: &ir::AlterType) {
        let actions: Vec<AlterTableAction> = match &at.action {
            ir::AlterTypeAction::Attributes(actions) => actions.iter().map(crate::typeattrs::table_action).collect(),
            ir::AlterTypeAction::RenameAttribute { from, to, .. } => {
                vec![AlterTableAction::RenameColumn { old: from.clone(), new: to.clone() }]
            }
            // `RenameTypeInternal` renames the relation of a composite type.
            ir::AlterTypeAction::Rename(_) => {
                if let Ok(Some(ty)) = self.catalog.lookup_type(&at.name) {
                    self.composite(ty.oid, ACCESS_EXCLUSIVE);
                }
                return;
            }
            _ => return,
        };
        // `RENAME ATTRIBUTE` of a table is `ALTER TABLE ... RENAME COLUMN`.
        self.on(&at.name, ACCESS_EXCLUSIVE);
        if let Some(t) = table_of(self.catalog, &at.name) {
            self.altered_children(&t, &actions, ACCESS_EXCLUSIVE);
        }
        let Ok(Some(ty)) = self.catalog.lookup_type(&at.name) else { return };
        self.composite(ty.oid, ACCESS_EXCLUSIVE);
        let reshapes = actions.iter().any(|a| matches!(a, AlterTableAction::AddColumn { .. } | AlterTableAction::DropColumn { .. }));
        if reshapes {
            self.stored_values(ty.oid);
        }
        for t in crate::typed_tables::of(self.catalog, ty.oid) {
            self.out.push((t.oid, ACCESS_EXCLUSIVE));
            self.altered_children(&t, &actions, ACCESS_EXCLUSIVE);
            if reshapes {
                self.stored_rows(t.oid);
            }
        }
    }

    /// What `DROP TYPE ... CASCADE` takes columns and attributes from: the tables, and those that store
    /// values of their row types or of the composite types. Typed tables go as a whole.
    fn drop_types(&mut self, types: &[Oid]) {
        let mut listed = Vec::new();
        types.iter().for_each(|t| crate::typeddl::listed_objects(self.catalog, *t, &[], &mut listed));
        let mut functions = Vec::new();
        for (oid, column) in listed {
            if column != 0 {
                self.lose_field(oid);
            } else if self.catalog.table_by_oid(oid).is_some() || self.catalog.views().any(|v| v.oid == oid) {
                self.out.push((oid, ACCESS_EXCLUSIVE));
            } else if self.catalog.function_by_oid(oid).is_some() {
                functions.push(oid);
            }
        }
        self.drop_functions(functions);
    }

    /// The relations that go with `relations`, with the tables of the policies and rules that read them, and what
    /// uses the functions that go.
    fn drop_relations(&mut self, relations: Vec<Oid>) {
        let going = crate::relation_drop::Going::with(self.catalog, relations, Vec::new());
        for oid in going.relations {
            self.out.push((oid, ACCESS_EXCLUSIVE));
            self.out.extend(self.catalog.policies_reading(oid).iter().map(|p| (p.table, ACCESS_EXCLUSIVE)));
            self.out.extend(self.catalog.rules_reading(oid).iter().map(|r| (r.table, ACCESS_EXCLUSIVE)));
        }
        self.drop_functions(going.functions);
    }

    /// The table or composite type's relation `oid` loses a column or attribute.
    fn lose_field(&mut self, oid: Oid) {
        if let Some(ty) = self.catalog.composite_by_relid(oid) {
            self.stored_values(ty.oid);
        } else if self.catalog.table_by_oid(oid).is_some() {
            self.out.push((oid, ACCESS_EXCLUSIVE));
            self.stored_rows(oid);
        }
    }

    /// [`Locks::drop_types`] for `DROP COLLATION ... CASCADE`: columns and attributes with the collation
    /// go, and domains and ranges over it with what uses them.
    fn drop_collations(&mut self, names: &[ir::ObjectName]) {
        use pgmem_catalog::TypeDefKind as K;
        let dropped: Vec<Oid> = names.iter().filter_map(|n| crate::collation::find(self.catalog, n).ok().flatten()).collect();
        let uses = |c: &Oid| dropped.contains(c);
        let tables: Vec<Oid> = self
            .catalog
            .tables()
            .filter(|t| t.live_columns().any(|(_, c)| c.collation.as_ref().is_some_and(uses)))
            .map(|t| t.oid)
            .collect();
        let (mut types, mut composites) = (Vec::new(), Vec::new());
        for t in self.catalog.types() {
            match &t.kind {
                K::Domain { collation, .. } | K::Range { collation, .. } if uses(collation) => types.push(t.oid),
                K::Composite { fields, relid, .. } if fields.iter().any(|f| f.collation.as_ref().is_some_and(uses)) => {
                    composites.push(*relid)
                }
                _ => {}
            }
        }
        self.drop_types(&types);
        tables.into_iter().chain(composites).for_each(|oid| self.lose_field(oid));
        self.drop_constant_users(&dropped);
    }

    /// What a `CASCADE` drops or takes a part from because a definition names one of the schemas or collations
    /// `dropped`.
    fn drop_constant_users(&mut self, dropped: &[Oid]) {
        let users = crate::constant_users::ConstantUsers::of(self.catalog, dropped);
        for oid in users.relations {
            match self.catalog.table_by_oid(oid).cloned() {
                Some(t) => self.lose_part(&t),
                None => self.out.push((oid, ACCESS_EXCLUSIVE)),
            }
        }
        self.drop_types(&users.domains);
        self.drop_functions(users.functions);
    }

    /// A default, generated column, constraint or the like of table `t` goes.
    fn lose_part(&mut self, t: &pgmem_catalog::TableDef) {
        // A generated column may go.
        if t.live_columns().any(|(_, c)| c.generated.is_some()) {
            self.lose_field(t.oid);
        } else {
            self.out.push((t.oid, ACCESS_EXCLUSIVE));
        }
        self.partitions(t.oid, ACCESS_EXCLUSIVE);
        self.out.extend(self.catalog.inherit_descendants(t.oid).iter().map(|c| (c.oid, ACCESS_EXCLUSIVE)));
    }

    /// What `DROP FUNCTION ... CASCADE` drops or takes a part from: views, and the tables of defaults,
    /// constraints, indexes, triggers, policies and rules.
    fn drop_functions(&mut self, mut dropped: Vec<Oid>) {
        use crate::catalog_views as views;
        dropped.retain(|f| !self.going.contains(f));
        if dropped.is_empty() {
            return;
        }
        let catalog = self.catalog;
        // The functions that go too.
        let mut others: Vec<(Oid, Vec<Oid>)> = catalog.functions().map(|f| (f.oid, views::functions_of_function(catalog, f))).collect();
        others.retain(|(oid, uses)| !uses.is_empty() && !dropped.contains(oid));
        while let Some(i) = others.iter().position(|(_, uses)| uses.iter().any(|o| dropped.contains(o))) {
            dropped.push(others.swap_remove(i).0);
        }
        self.going.extend(&dropped);
        let goes = |uses: Vec<Oid>| uses.iter().any(|o| dropped.contains(o));
        for t in catalog.tables() {
            if goes(views::functions_of_table(catalog, t)) {
                self.lose_part(t);
            }
        }
        for v in catalog.views() {
            if goes(views::functions_of_query(catalog, &v.query, &v.search_path, &v.constants)) {
                self.out.push((v.oid, ACCESS_EXCLUSIVE));
            }
        }
        for t in catalog.triggers() {
            if dropped.contains(&t.function) || goes(views::trigger_when_users(catalog, t).0) {
                self.out.push((t.table, ACCESS_EXCLUSIVE));
            }
        }
        for f in &dropped {
            self.out.extend(catalog.policies_calling(*f).iter().map(|p| (p.table, ACCESS_EXCLUSIVE)));
            self.out.extend(catalog.rules_calling(*f).iter().map(|r| (r.table, ACCESS_EXCLUSIVE)));
        }
        let types: Vec<Oid> = catalog
            .types()
            .filter(|t| match &t.kind {
                // A CHECK constraint goes alone.
                pgmem_catalog::TypeDefKind::Domain { default, .. } => default.is_some() && goes(views::functions_of_type(catalog, t)),
                pgmem_catalog::TypeDefKind::Range { subdiff: Some(pgmem_catalog::SubtypeDiff::User(f)), .. } => dropped.contains(f),
                _ => false,
            })
            .map(|t| t.oid)
            .collect();
        self.drop_types(&types);
    }

    /// The table, and what parse analysis of the rule's condition and actions locks.
    fn create_rule(&mut self, cr: &ir::CreateRule) {
        self.on(&cr.table, ACCESS_EXCLUSIVE);
        let Some(table) = relation_oid(self.catalog, &cr.table).and_then(|t| crate::rules::event_table(self.catalog, t)) else { return };
        let body = crate::policy_refs::RuleBody { event: cr.event, condition: cr.condition.clone(), actions: cr.actions.clone() };
        let uses = body.uses(self.catalog, &table);
        self.out.extend(uses.into_iter().map(|(r, written)| (r, if written { ROW_EXCLUSIVE } else { ACCESS_SHARE })));
    }

    /// The table, and the partitions that get an index of their own.
    fn create_index(&mut self, ci: &ir::CreateIndex) {
        let mode = if ci.concurrently { SHARE_UPDATE_EXCLUSIVE } else { SHARE };
        self.on(&ci.table, mode);
        if let (false, Some(t)) = (ci.only, table_of(self.catalog, &ci.table)) {
            self.partitions(t.oid, mode);
        }
    }

    /// The table and the indexes that are built again. Those of a schema or database are done one by one,
    /// each in a transaction of its own.
    fn reindex(&mut self, r: &ir::Reindex) {
        let Some(name) = r.name.as_ref().filter(|_| matches!(r.kind, ir::ReindexKind::Index | ir::ReindexKind::Table)) else { return };
        let modes = if r.concurrently { (SHARE_UPDATE_EXCLUSIVE, SHARE_UPDATE_EXCLUSIVE) } else { (SHARE, ACCESS_EXCLUSIVE) };
        match self.catalog.find_relation(name).ok().flatten() {
            Some(Relation::Index { table, index }) => {
                self.out.extend(self.catalog.table_q(&table).map(|t| (t.oid, modes.0)));
                self.out.push((index.oid, modes.1));
            }
            Some(Relation::Table(t)) => {
                for t in std::iter::once(&t).chain(&self.catalog.partition_descendants(t.oid)) {
                    self.out.push((t.oid, modes.0));
                    self.out.extend(t.indexes.iter().map(|i| (i.oid, modes.1)));
                }
            }
            _ => {}
        }
    }

    /// ACCESS EXCLUSIVE on the default partition of `parent` and what is below it: a new partition
    /// takes over part of its rows, and must find none.
    fn default_partition(&mut self, parent: &ir::ObjectName) {
        let Some(parent) = table_of(self.catalog, parent) else { return };
        for (t, of) in self.catalog.partitions(parent.oid) {
            if of.bound == pgmem_catalog::PartitionBound::Default {
                self.out.push((t.oid, ACCESS_EXCLUSIVE));
                self.out.extend(self.catalog.partition_descendants(t.oid).iter().map(|d| (d.oid, ACCESS_EXCLUSIVE)));
            }
        }
    }

    /// SHARE on the tables whose rows a constraint added to a domain is checked against.
    fn alter_domain(&mut self, ad: &ir::AlterDomain) {
        if !crate::typeddl::checks_values(&ad.action) {
            return;
        }
        if let Ok(Some(domain)) = self.catalog.lookup_type(&ad.name) {
            self.out.extend(crate::typeddl::tables_of_domain(self.catalog, domain.oid).into_iter().map(|t| (t, SHARE)));
        }
    }

    /// The tables a new one refers to: foreign keys, parents, `LIKE` and `OF`.
    fn create_table(&mut self, ct: &ir::CreateTable) {
        for name in ct.columns.iter().flat_map(column_references).chain(ct.constraints.iter().filter_map(foreign_table)) {
            self.on(name, SHARE_ROW_EXCLUSIVE);
            if let Some(t) = table_of(self.catalog, name) {
                self.partitions(t.oid, SHARE_ROW_EXCLUSIVE);
            }
        }
        self.parents(ct);
        if let Some(ty) = &ct.options.of_type {
            self.of_type(ty);
        }
        if let Some((parent, _)) = &ct.options.partition_of {
            self.default_partition(parent);
            self.foreign_keys_of(parent);
        }
    }

    fn parents(&mut self, ct: &ir::CreateTable) {
        for t in &ct.options.inherits {
            self.on(t, SHARE_UPDATE_EXCLUSIVE);
        }
        if let Some((parent, _)) = &ct.options.partition_of {
            self.on(parent, ACCESS_EXCLUSIVE);
        }
        for l in &ct.options.likes {
            self.on(&l.table, ACCESS_SHARE);
        }
    }

    /// COMMENT ON a relation (or column): SHARE UPDATE EXCLUSIVE on it; every COMMENT writes
    /// `pg_description`.
    fn comment(&mut self, target: &ir::CommentTarget, name: &ir::ObjectName) {
        use ir::CommentTarget as T;
        match target {
            T::Column => self.on(&ir::ObjectName(name.0[..name.0.len().saturating_sub(1)].to_vec()), SHARE_UPDATE_EXCLUSIVE),
            T::Table | T::View | T::MaterializedView | T::Sequence | T::Index => self.on(name, SHARE_UPDATE_EXCLUSIVE),
            _ => {}
        }
        if let Some(d) = crate::catalog_views::system_relation(Some("pg_catalog"), "pg_description") {
            self.out.push((d.oid, ROW_EXCLUSIVE));
        }
    }

    /// DROP: ACCESS EXCLUSIVE on each relation, and on an index's table (SHARE UPDATE
    /// EXCLUSIVE for DROP INDEX CONCURRENTLY).
    fn drop(&mut self, names: &[ir::ObjectName], concurrently: bool) {
        for n in names {
            if let Some(Relation::Index { table, .. }) = self.catalog.find_relation(n).ok().flatten()
                && let Some(t) = self.catalog.table_q(&table)
            {
                self.out.push((t.oid, if concurrently { SHARE_UPDATE_EXCLUSIVE } else { ACCESS_EXCLUSIVE }));
            }
            self.on(n, ACCESS_EXCLUSIVE);
            self.owned_sequences(table_of(self.catalog, n), |_| true);
        }
    }

    /// The sequences owned by columns of `table` that go with them, which others may use.
    fn owned_sequences(&mut self, table: Option<std::sync::Arc<pgmem_catalog::TableDef>>, goes: impl Fn(&str) -> bool) {
        let Some(t) = table else { return };
        let owned = self.catalog.owned_sequences(&t).filter(|s| s.owned_by.as_ref().is_some_and(|(_, column)| goes(column)));
        self.out.extend(owned.map(|s| (s.oid, ACCESS_EXCLUSIVE)));
    }
}

/// The schema and name of the relation a `CREATE TABLE`, `CREATE VIEW` or `CREATE SEQUENCE`
/// creates, and whether it also creates a row type: what Postgres' `pg_class` / `pg_type` unique
/// indexes serialize, so a second creator of the same name waits for the first to end.
pub fn created_name(stmt: &Statement, catalog: &Catalog) -> Option<(String, String, bool)> {
    let (name, has_type) = match stmt {
        Statement::CreateTable(ct) => (&ct.name, true),
        Statement::CreateView(cv) => (&cv.name, true),
        Statement::CreateSequence(cs) => (&cs.name, false),
        _ => return None,
    };
    let schema = match name.0.as_slice() {
        [_] => catalog.creation_schema(name).ok()?,
        _ => catalog.target_schema(name.schema()?, name.base()).ok()?,
    };
    Some((schema, name.base().to_owned(), has_type))
}

/// The locks on relations a statement created: ACCESS EXCLUSIVE on each, and an index
/// build's SHARE lock on its table.
pub fn created_locks(stmt: &Statement, before: &Catalog, after: &Catalog) -> Vec<(Oid, TableLockMode)> {
    let mut out = Vec::new();
    let is_new = |oid: Oid| before.relation_by_oid(oid).is_none();
    let new_table = |name: &ir::ObjectName| match after.find_relation(name).ok().flatten() {
        Some(r) if is_new(r.oid()) => Some(r),
        _ => None,
    };
    match stmt {
        Statement::CreateTable(ct) => {
            if let Some(Relation::Table(t)) = new_table(&ct.name) {
                out.push((t.oid, ACCESS_EXCLUSIVE));
                if !t.indexes.is_empty() {
                    out.push((t.oid, SHARE));
                }
                out.extend(t.indexes.iter().map(|i| (i.oid, ACCESS_EXCLUSIVE)));
            }
        }
        Statement::CreateView(cv) => {
            if let Some(r) = new_table(&cv.name).or_else(|| after.find_relation(&cv.name).ok().flatten()) {
                out.push((r.oid(), ACCESS_EXCLUSIVE));
            }
        }
        Statement::CreateSequence(cs) => {
            if let Some(r) = new_table(&cs.name) {
                out.push((r.oid(), ACCESS_EXCLUSIVE));
            }
        }
        Statement::CreateIndex(ci) => out.extend(new_indexes(before, after, &ci.table)),
        Statement::AlterTable(at) => {
            let new = new_indexes(before, after, &at.name);
            if let (false, Some(t)) = (new.is_empty(), table_of(after, &at.name)) {
                out.push((t.oid, SHARE));
            }
            out.extend(new);
        }
        _ => {}
    }
    out
}

/// ACCESS EXCLUSIVE on each index of `table` that `before` did not have.
fn new_indexes(before: &Catalog, after: &Catalog, table: &ir::ObjectName) -> Vec<(Oid, TableLockMode)> {
    let Some(t) = table_of(after, table) else { return Vec::new() };
    t.indexes.iter().filter(|i| before.relation_by_oid(i.oid).is_none()).map(|i| (i.oid, ACCESS_EXCLUSIVE)).collect()
}
