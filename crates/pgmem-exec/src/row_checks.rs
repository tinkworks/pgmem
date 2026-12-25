//! The checks `ALTER TABLE` runs on existing rows. As in PostgreSQL, the actions only queue them
//! (`AlteredTableInfo`): new indexes are built right after the action that adds them, one scan per table
//! later checks NOT NULL and CHECK row by row, and foreign keys come last. So with rows that break
//! several constraints, the one reported does not depend on the order the actions were written in.

use crate::bind::{self, Binder, Ctx, Level};
use crate::ddl::{fk_orphan, padded_rows, validate_unique};
use crate::eval::{EvalCtx, StatementState, eval};
use crate::session::SessionEnv;
use pgmem_catalog::{ConstraintKind, Oid, TableDef};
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
        return queue.constraint(def, name);
    }
    let mut checks = RowChecks::default();
    checks.constraint(def, name)?;
    checks.finish(txn, env, state)
}

impl RowChecks {
    fn table(&mut self, table: Oid) -> &mut TableChecks {
        let at = self.0.iter().position(|t| t.table == table).unwrap_or_else(|| {
            self.0.push(TableChecks {
                table,
                rewritten: false,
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

    pub(crate) fn not_null(&mut self, table: Oid, slot: usize) {
        self.table(table).not_null.insert(slot);
    }

    /// Every row of `def` must satisfy its constraint `name`.
    pub(crate) fn constraint(&mut self, def: &TableDef, name: &str) -> SqlResult<()> {
        let con = def.constraints.iter().find(|c| c.name == name).ok_or_else(|| SqlError::internal("constraint vanished"))?;
        let checks = self.table(def.oid);
        match &con.kind {
            ConstraintKind::Check { .. } => checks.checks.push(name.to_owned()),
            ConstraintKind::ForeignKey { .. } => checks.foreign_keys.push(name.to_owned()),
            ConstraintKind::Unique { .. } => checks.indexes.push(name.to_owned()),
            ConstraintKind::PrimaryKey { columns } => {
                checks.not_null.extend(columns);
                checks.indexes.push(name.to_owned());
            }
            ConstraintKind::Exclude { temporal, .. } => {
                if *temporal == Some(true)
                    && let Some(index) = def.indexes.iter().find(|i| i.name == name)
                {
                    checks.not_null.extend(&index.columns);
                }
                checks.indexes.push(name.to_owned());
            }
        }
        Ok(())
    }

    /// Builds the indexes queued so far, except those of rewritten tables.
    pub(crate) fn build_indexes(&mut self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        self.0.iter_mut().filter(|t| !t.rewritten).try_for_each(|t| t.build_indexes(txn, env, state))
    }

    /// Runs everything still queued, once the statement's actions have all run.
    pub(crate) fn finish(mut self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        self.build_indexes(txn, env, state)?;
        for t in &mut self.0 {
            t.scan(txn, env, state)?;
            t.build_indexes(txn, env, state)?;
        }
        for t in &self.0 {
            let Some(def) = txn.catalog().table_by_oid(t.table) else { continue };
            for con in t.foreign_keys.iter().filter_map(|n| def.constraints.iter().find(|c| c.name == *n)) {
                if let Some((_, violation)) = fk_orphan(txn, def, con)? {
                    return Err(violation);
                }
            }
        }
        Ok(())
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
                crate::dml::validate_exclusion(&rules, &name, &padded_rows(txn, def), &EvalCtx::new(txn, &[], env, state))?;
            } else {
                validate_unique(txn, def, &name, env, state)?;
            }
        }
        Ok(())
    }

    /// Checks each row for NOT NULL, virtual generated columns after the stored ones, then CHECK.
    fn scan(&self, txn: &Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        if self.not_null.is_empty() && self.checks.is_empty() {
            return Ok(());
        }
        let Some(def) = txn.catalog().table_by_oid(self.table) else { return Ok(()) };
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
                checks.push((name, b.binding_stored_rules(|| b.bind_predicate(expr, "CHECK", &Ctx::new(&level)))?));
            }
        }
        let has_nulls = |slot: usize| {
            let message = format!("column \"{}\" of relation \"{}\" contains null values", def.columns[slot].name, def.name);
            SqlError::new(code::NOT_NULL_VIOLATION, message)
        };
        let ctx = EvalCtx::new(txn, &[], env, state);
        for (_, row) in padded_rows(txn, def) {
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
