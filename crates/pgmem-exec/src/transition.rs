//! Transition tables (`REFERENCING OLD TABLE AS ... NEW TABLE AS ...`): the rows a statement
//! changed, which the queries of the trigger function read by name. PostgreSQL keeps them in the
//! query environment of the function's own statements (`SPI_register_trigger_data`): neither the
//! functions those statements call nor views see them.

use crate::bind::describe::Described;
use crate::bind::{Binder, CteBinding, Ctx, Level};
use crate::plan::{BindId, Row};
use pgmem_catalog::{Oid, TableDef, TriggerDef};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Type};
use std::cell::RefCell;
use std::rc::Rc;

/// A transition table as one trigger names it.
#[derive(Clone, Debug)]
pub struct TransitionTable {
    name: String,
    /// The live columns of the trigger's table: name, type, modifier and collation.
    columns: Vec<(String, Type, Described, Option<Oid>)>,
    rows: Rc<Vec<Row>>,
}

/// The transition tables a trigger function sees (none for most).
pub type TransitionTables = Rc<[TransitionTable]>;

impl TransitionTable {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The name, type and typmod of each column.
    pub(crate) fn columns(&self) -> impl Iterator<Item = (&str, &Type, i32)> {
        self.columns.iter().map(|(name, ty, described, _)| (name.as_str(), ty, described.typmod))
    }
}

/// The tables `trigger` of `table` names, with the rows (of live columns) collected for them.
pub(crate) fn tables_of(trigger: &TriggerDef, table: &TableDef, old: &Rc<Vec<Row>>, new: &Rc<Vec<Row>>) -> TransitionTables {
    let named = |name: &Option<String>, rows: &Rc<Vec<Row>>| {
        name.as_ref().map(|name| TransitionTable {
            name: name.clone(),
            columns: table.live_columns().map(|(_, c)| (c.name.clone(), c.ty.clone(), Described::stored(c), c.collation)).collect(),
            rows: Rc::clone(rows),
        })
    };
    named(&trigger.old_table, old).into_iter().chain(named(&trigger.new_table, new)).collect()
}

thread_local! {
    /// The transition tables of the trigger function whose statement is being bound or run.
    static VISIBLE: RefCell<TransitionTables> = RefCell::new(Rc::new([]));
}

/// Runs `f`, a statement of a function body, with `tables` visible to it and no others.
pub(crate) fn with_tables<T>(tables: TransitionTables, f: impl FnOnce() -> T) -> T {
    struct Restore(TransitionTables);
    impl Drop for Restore {
        fn drop(&mut self) {
            VISIBLE.set(Rc::clone(&self.0));
        }
    }
    let _restore = Restore(VISIBLE.replace(tables));
    f()
}

/// The transition tables the statement being bound may read.
pub(crate) fn visible() -> TransitionTables {
    VISIBLE.with_borrow(Rc::clone)
}

/// The id scans of the transition table at `index` have: a binder counts its own up from 1.
fn scan_id(index: usize) -> BindId {
    BindId(usize::MAX - index)
}

/// The rows of the transition table that scan `id` reads.
pub(crate) fn rows(id: BindId) -> Option<Rc<Vec<Row>>> {
    VISIBLE.with_borrow(|tables| tables.get(usize::MAX - id.0).map(|t| Rc::clone(&t.rows)))
}

/// Whether `name` stands for a transition table (`scanNameSpaceForENR`): one hides a table of the
/// same name, as a WITH query does.
pub(crate) fn is_visible(name: &ir::ObjectName) -> bool {
    matches!(name.0.as_slice(), [name] if VISIBLE.with_borrow(|tables| tables.iter().any(|t| t.name == *name)))
}

/// Refuses a transition table as the target of a data-modifying statement (`setTargetTable`).
pub(crate) fn check_target(name: &ir::ObjectName) -> SqlResult<()> {
    if is_visible(name) {
        return Err(SqlError::feature_not_supported(format!("relation \"{}\" cannot be the target of a modifying statement", name.base())));
    }
    Ok(())
}

impl Binder<'_> {
    /// The context a whole statement binds in: the transition tables its function sees come before
    /// its own WITH queries, which hide them.
    pub(crate) fn statement_ctx<'l>(&self, top: &'l Level) -> Ctx<'l> {
        let mut ctx = Ctx::new(top);
        ctx.ctes = self
            .transitions
            .iter()
            .enumerate()
            .map(|(i, t)| CteBinding {
                name: t.name.clone(),
                id: scan_id(i),
                columns: t.columns.iter().map(|(n, ty, ..)| (n.clone(), ty.clone())).collect(),
                collations: t.columns.iter().map(|c| c.3).collect(),
                described: t.columns.iter().map(|c| c.2).collect(),
                no_returning: false,
                transition: true,
            })
            .collect();
        ctx
    }
}
