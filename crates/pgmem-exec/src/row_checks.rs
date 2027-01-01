//! The checks `ALTER TABLE` runs on existing rows. As in PostgreSQL, the actions only queue them
//! (`AlteredTableInfo`): new indexes are built right after the action that adds them, one scan per table
//! later checks NOT NULL and CHECK row by row, and foreign keys come last. So with rows that break
//! several constraints, the one reported does not depend on the order the actions were written in.

use crate::bind::ddl::index_uses;
use crate::bind::{self, Binder, Clause, Ctx, Level};
use crate::catalog_views::reads_column;
use crate::ddl::{fk_orphan, newest_rows, rows_to_check, validate_index_build};
use crate::eval::{EvalCtx, StatementState, eval};
use crate::scan_counts::count_table_scan;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, ConstraintKind, Oid, TableDef};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The checks queued by a statement's actions, by table in the order first altered.
#[derive(Default, Debug)]
pub struct RowChecks(Vec<TableChecks>);

#[derive(Debug)]
struct TableChecks {
    table: Oid,
    /// PostgreSQL rewrites the table, and builds its new indexes only after the scan.
    rewritten: bool,
    /// Columns added without a default: NULL in every row, so a foreign key on them holds.
    unfilled: BTreeSet<usize>,
    not_null: BTreeSet<usize>,
    /// Constraints by name: CHECK, those with an index, and foreign keys.
    checks: Vec<String>,
    indexes: Vec<String>,
    foreign_keys: Vec<String>,
}

/// Queues the check of `def`'s rows against its constraint `name`; outside ALTER TABLE, where there
/// is no queue, runs it at once.
pub(crate) fn check_constraint(txn: &Txn, def: &TableDef, name: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    if let Some(queue) = state.row_checks.borrow_mut().as_mut() {
        return queue.constraint(def, name, None);
    }
    let mut checks = RowChecks::default();
    checks.constraint(def, name, None)?;
    checks.finish(txn, env, state)
}

impl RowChecks {
    fn table(&mut self, table: Oid) -> &mut TableChecks {
        let at = self.0.iter().position(|t| t.table == table).unwrap_or_else(|| {
            self.0.push(TableChecks {
                table,
                rewritten: false,
                unfilled: BTreeSet::new(),
                not_null: BTreeSet::new(),
                checks: Vec::new(),
                indexes: Vec::new(),
                foreign_keys: Vec::new(),
            });
            self.0.len() - 1
        });
        &mut self.0[at]
    }

    pub(crate) fn rewritten(&mut self, table: Oid) {
        self.table(table).rewritten = true;
    }

    /// The tables that PostgreSQL rewrites.
    pub(crate) fn rewritten_tables(&self) -> impl Iterator<Item = Oid> {
        self.0.iter().filter(|t| t.rewritten).map(|t| t.table)
    }

    pub(crate) fn unfilled(&mut self, table: Oid, slot: usize) {
        self.table(table).unfilled.insert(slot);
    }

    pub(crate) fn not_null(&mut self, table: Oid, slot: usize) {
        self.table(table).not_null.insert(slot);
    }

    /// Every row of `def` must satisfy its constraint `name`. `old`: the table before it was added, whose
    /// valid index need not be built again when the constraint takes it over (`USING INDEX`).
    pub(crate) fn constraint(&mut self, def: &TableDef, name: &str, old: Option<&TableDef>) -> SqlResult<()> {
        let con = def.constraints.iter().find(|c| c.name == name).ok_or_else(|| SqlError::internal("constraint vanished"))?;
        let index = def.indexes.iter().find(|i| i.name == name);
        let built = old.is_some_and(|old| old.indexes.iter().any(|o| o.valid && index.is_some_and(|i| i.oid == o.oid)));
        let nullable = |slot: &&usize| old.and_then(|o| o.columns.get(**slot)).is_none_or(|c| !c.not_null || !c.not_null_validated);
        let checks = self.table(def.oid);
        match &con.kind {
            ConstraintKind::Check { .. } => checks.checks.push(name.to_owned()),
            ConstraintKind::ForeignKey { .. } => checks.foreign_keys.push(name.to_owned()),
            ConstraintKind::Unique { .. } if built => {}
            ConstraintKind::Unique { .. } => checks.indexes.push(name.to_owned()),
            ConstraintKind::PrimaryKey { columns } => {
                checks.not_null.extend(columns.iter().filter(nullable));
                if built {
                    return Ok(());
                }
                checks.indexes.push(name.to_owned());
            }
            ConstraintKind::Exclude { temporal, .. } => {
                if *temporal == Some(true)
                    && let Some(index) = index
                {
                    checks.not_null.extend(&index.columns);
                }
                checks.indexes.push(name.to_owned());
            }
        }
        Ok(())
    }

    /// The column in `slot` of `def` has new values: queues what depends on them, as PostgreSQL makes it anew
    /// (`RememberAllDependentForRebuilding`). That is the indexes and constraints that read the column, and the foreign
    /// keys that reference it. A constraint that is `NOT VALID` stays so, unchecked.
    pub(crate) fn dependents(&mut self, catalog: &Catalog, def: &TableDef, slot: usize) {
        let name = &def.columns[slot].name;
        for index in def.indexes.iter().filter(|i| i.valid && index_uses(i, slot, name)) {
            push_new(&mut self.table(def.oid).indexes, &index.name);
        }
        for con in def.constraints.iter().filter(|c| c.validated) {
            let checks = self.table(def.oid);
            match &con.kind {
                ConstraintKind::Check { expr } if reads_column(catalog, def, expr, slot) => push_new(&mut checks.checks, &con.name),
                ConstraintKind::ForeignKey { columns, .. } if columns.contains(&slot) => push_new(&mut checks.foreign_keys, &con.name),
                // The others have an index.
                _ => {}
            }
        }
        let this = def.qualified();
        for table in catalog.tables() {
            for con in table.constraints.iter().filter(|c| c.validated) {
                if matches!(&con.kind, ConstraintKind::ForeignKey { ref_table, ref_columns, .. } if *ref_table == this && ref_columns.contains(&slot))
                {
                    push_new(&mut self.table(table.oid).foreign_keys, &con.name);
                }
            }
        }
    }

    /// Builds the indexes queued so far, except those of rewritten tables.
    pub(crate) fn build_indexes(&mut self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        self.0.iter_mut().filter(|t| !t.rewritten).try_for_each(|t| t.build_indexes(txn, env, state))
    }

    /// Runs everything still queued, once the statement's actions have all run.
    pub(crate) fn finish(mut self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        self.build_indexes(txn, env, state)?;
        for t in &mut self.0 {
            t.count_rewrite(txn);
            t.scan(txn, env, state)?;
            t.build_indexes(txn, env, state)?;
        }
        for t in &self.0 {
            let Some(def) = txn.catalog().table_by_oid(t.table) else { continue };
            for con in t.foreign_keys.iter().filter_map(|n| def.constraints.iter().find(|c| c.name == *n)) {
                let ConstraintKind::ForeignKey { columns, .. } = &con.kind else { continue };
                if columns.iter().all(|c| t.unfilled.contains(c)) {
                    continue;
                }
                if let Some(violation) = fk_orphan(txn, def, con)? {
                    return Err(violation);
                }
            }
        }
        Ok(())
    }
}

/// Queues `name`, unless another action did.
fn push_new(names: &mut Vec<String>, name: &str) {
    if names.iter().all(|n| n != name) {
        names.push(name.to_owned());
    }
}

/// The conditions that `AND` joins in `e`.
pub(crate) fn conjuncts(e: &ir::Expr) -> Vec<&ir::Expr> {
    match e {
        ir::Expr::And(a, b) => [conjuncts(a), conjuncts(b)].concat(),
        e => vec![e],
    }
}

impl TableChecks {
    fn build_indexes(&mut self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        let names = std::mem::take(&mut self.indexes);
        let Some(def) = txn.catalog().table_by_oid(self.table) else { return Ok(()) };
        for name in names {
            let exclude = def.constraints.iter().any(|c| c.name == name && matches!(c.kind, ConstraintKind::Exclude { .. }));
            if exclude {
                let rules = Binder::new(txn.catalog(), &[]).bind_row_rules(def)?;
                let rows = rows_to_check(txn, def);
                crate::dml::validate_exclusion(&rules, &name, &rows, &EvalCtx::new(txn, &[], env, state))?;
                // PostgreSQL builds the index first, then looks each row's conflicts up in it.
                if let Some(index) = def.indexes.iter().find(|i| i.name == name).filter(|_| !txn.catalog().is_partitioned(def.oid)) {
                    count_table_scan(txn, def.oid);
                    txn.count_index_scans(def.oid, index.oid, rows.len(), rows.len());
                }
            } else {
                validate_index_build(txn, def, &name, env, state)?;
            }
        }
        Ok(())
    }

    /// Counts the scan that rewrites the table, and one for each index built again on the new rows. Those
    /// of new indexes count when they are built.
    fn count_rewrite(&self, txn: &Txn) {
        let Some(def) = txn.catalog().table_by_oid(self.table).filter(|_| self.rewritten) else { return };
        let kept = def.indexes.iter().filter(|i| !self.indexes.contains(&i.name)).count();
        (0..=kept).for_each(|_| count_table_scan(txn, def.oid));
    }

    /// Whether a CHECK constraint that held before the statement keeps NULL out of the column
    /// (`NotNullImpliedByRelConstraints`).
    fn implied_not_null(&self, def: &TableDef, slot: usize) -> bool {
        let is_not_null = |e: &ir::Expr| match e {
            ir::Expr::IsNull { expr, negated: true } => matches!(&**expr, ir::Expr::Column(c) if c.last() == Some(&def.columns[slot].name)),
            _ => false,
        };
        let held = def.constraints.iter().filter(|c| c.validated && !self.checks.contains(&c.name));
        held.into_iter().any(|c| matches!(&c.kind, ConstraintKind::Check { expr } if conjuncts(expr).into_iter().any(is_not_null)))
    }

    /// Checks each row for NOT NULL, virtual generated columns after the stored ones, then CHECK.
    fn scan(&self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        let Some(def) = txn.catalog().table_by_oid(self.table) else { return Ok(()) };
        // Rewritten rows are new values: what held for the old ones says nothing of them.
        let implied = || !self.rewritten && self.not_null.iter().all(|slot| self.implied_not_null(def, *slot));
        if self.checks.is_empty() && (self.not_null.is_empty() || implied()) {
            return Ok(());
        }
        let b = Binder::new(txn.catalog(), &[]);
        let is_virtual =
            |slot: usize| def.columns[slot].generated.is_some() && def.columns[slot].generated_kind == pgmem_ir::GeneratedKind::Virtual;
        let (computed, stored): (Vec<usize>, Vec<usize>) = self.not_null.iter().partition(|slot| is_virtual(**slot));
        let rules = if computed.is_empty() { None } else { Some(b.bind_row_rules(&Arc::clone(def))?) };
        let computed: Vec<_> = computed.into_iter().filter_map(|slot| Some((slot, rules.as_ref()?.generated[slot].as_ref()?))).collect();
        let level = Level::new(bind::dml::physical_scope(def, &def.name));
        let mut checks = Vec::new();
        for name in &self.checks {
            if let Some(ConstraintKind::Check { expr }) = def.constraints.iter().find(|c| c.name == *name).map(|c| &c.kind) {
                checks.push((name, b.bind_predicate(expr, "CHECK", &Ctx::new(&level).with_clause(Clause::Check))?));
            }
        }
        let has_nulls = |slot: usize| {
            let message = format!("column \"{}\" of relation \"{}\" contains null values", def.columns[slot].name, def.name);
            SqlError::new(code::NOT_NULL_VIOLATION, message)
        };
        let ctx = EvalCtx::new(txn, &[], env, state);
        // The scan that rewrites a table checks its rows.
        let rows = if self.rewritten { newest_rows(txn, def) } else { rows_to_check(txn, def) };
        for (_, row) in rows {
            if let Some(slot) = stored.iter().find(|slot| row[**slot].is_null()) {
                return Err(has_nulls(*slot));
            }
            for (slot, expr) in &computed {
                if eval(expr, &row, &ctx)?.is_null() {
                    return Err(has_nulls(*slot));
                }
            }
            for (name, predicate) in &checks {
                if matches!(eval(predicate, &row, &ctx)?, Value::Bool(false)) {
                    let message = format!("check constraint \"{name}\" of relation \"{}\" is violated by some row", def.name);
                    return Err(SqlError::new(code::CHECK_VIOLATION, message));
                }
            }
        }
        Ok(())
    }
}
