//! EXPLAIN VERBOSE: what each node returns (`Output`). A scan computes the select list, with the
//! columns only a sort needs and those that find locked rows again, and the nodes above pass it on;
//! an aggregate takes the columns it needs.

use super::{Context, Scans, Target};
use crate::deparse::plan_output::Output;
use pgmem_catalog::{Catalog, ColumnDef, GeneratedKind, TableDef};
use pgmem_ir as ir;
use pgmem_types::Type;

/// What the nodes of a plan return.
#[derive(Default)]
pub(super) struct Outputs {
    /// The scans.
    pub scan: Vec<Output>,
    /// The nodes above them, or the UPDATE or DELETE.
    pub top: Vec<Output>,
}

impl Outputs {
    /// Those of a SELECT that sorts by the columns in `sorted` and whose aggregates, if any, are all in
    /// its select list; `None` when they are not known.
    pub(super) fn of_select(
        catalog: &Catalog,
        q: &ir::Query,
        s: &ir::Select,
        (aggregate, sorted): (bool, &[usize]),
        (target, scans): (&Target, &Scans),
        cx: &Context,
    ) -> Option<Outputs> {
        let table = &target.table;
        if has_virtual(table) {
            return None;
        }
        let mut top = Output::list(catalog, table, &target.alias, &s.projection, cx.params())?;
        if aggregate {
            // `use_physical_tlist`: a table read by itself gives the columns it has, unless one was dropped or
            // has a value for the rows from before it was added (`build_physical_tlist`).
            let whole = scans.planned == 1
                && !catalog.is_partitioned(table.oid)
                && !table.columns.iter().any(|c| c.dropped || !c.missing.is_null());
            let scan = if whole { table.live_columns().map(|(_, c)| Output::column(c)).collect() } else { Output::columns_of(&top) };
            return Some(Outputs { scan, top });
        }
        for c in sorted.iter().filter_map(|slot| table.columns.get(*slot)) {
            if !top.iter().any(|o| o.is_column(&c.name)) {
                top.push(Output::column(c));
            }
        }
        if !q.locking.is_empty() {
            top.push(row_id());
            if catalog.is_partitioned(table.oid) && !target.only {
                top.push(table_id());
            }
        }
        Some(Outputs { scan: top.clone(), top })
    }

    /// Those of an UPDATE (`set`) or DELETE with this RETURNING list.
    pub(super) fn of_change(
        catalog: &Catalog,
        set: &[ir::Assignment],
        returning: &[ir::SelectItem],
        (target, scans): (&Target, &Scans),
        cx: &Context,
    ) -> Option<Outputs> {
        let table = &target.table;
        // Whether a plan for no partition has the partitions' names is not known here.
        if has_virtual(table) || scans.planned == 0 && scans.excluded {
            return None;
        }
        let mut scan = Output::assigned(catalog, table, &target.alias, set, cx.params())?;
        if catalog.is_partitioned(table.oid) && scans.planned > 0 {
            scan.push(table_id());
        }
        scan.push(row_id());
        let (_, returning) = crate::bind::returning_aliases(returning);
        Some(Outputs { scan, top: Output::list(catalog, table, &target.alias, returning, cx.params())? })
    }
}

/// The texts of `list`, with the name `scan` for the table, if any.
pub(super) fn texts(catalog: &Catalog, list: &[Output], scan: Option<&str>, below: bool) -> Vec<String> {
    list.iter().map(|o| o.text(catalog, scan, below)).collect()
}

fn row_id() -> Output {
    Output::system("ctid", Type::Tid)
}

fn table_id() -> Output {
    Output::system("tableoid", Type::Oid)
}

/// The expression of a virtual column takes its place.
fn has_virtual(table: &TableDef) -> bool {
    let is_virtual = |c: &ColumnDef| c.generated.is_some() && c.generated_kind == GeneratedKind::Virtual;
    table.live_columns().any(|(_, c)| is_virtual(c))
}
