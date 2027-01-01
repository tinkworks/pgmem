//! Table scans that read only the rows a condition can accept (#421): `WHERE id = $1`,
//! `id IN (...)`, `id = ANY ($1)` and the inner side of a join on a key find their rows through
//! the storage hash indexes, as UPDATE and DELETE do (`dml::indexed::probe`), instead of reading
//! every row of the table.
//!
//! The answer is the scan's: the rows looked up are a superset of the rows the condition accepts
//! (an index lookup finds every row `=` accepts, [`keyed_alike`]), they come out in the scan's
//! order (table by table, as the scan reads a partitioned table's leaves or an inheritance
//! parent's children, and by row id within a table), and the whole condition is then evaluated
//! on them as the scan would. A row the lookup leaves out is one the condition rejects, and only
//! where nothing the scan evaluates on it could fail or be seen: every condition before the key
//! ones is pure ([`crate::join::Cond`]), and when a later one is not, the key columns are NOT
//! NULL and the key values are not NULL, so the key condition is false (not NULL) on that row and
//! `AND` stops there.
//!
//! Lookups go through the columns of a declared index (a prefix of its columns, or all of them)
//! so the hash indexes the storage keeps current stay those of the table's own indexes. A
//! partitioned table is looked up leaf by leaf: a leaf the planner prunes holds no row the key
//! accepts, so its lookup finds nothing.

use crate::eval::{EvalCtx, eval};
use crate::join::Cond;
use crate::plan::{Expr, Rel, Row};
use pgmem_catalog::{ColumnDef, Oid, TableDef};
use pgmem_ir::GeneratedKind;
use pgmem_storage::RowId;
use pgmem_types::{SqlResult, Type, Value};
use std::collections::HashMap;

/// At most this many keys are looked up for one scan when the key has several columns (a list
/// on each multiplies them); past it the later columns are left to the condition.
const MAX_KEYS: usize = 256;

/// Whether every stored value of `col` equal (by `=`) to `v` has `v`'s group key, so an
/// index lookup finds every row `col = v` accepts. A numeric's group key leaves out trailing zeros
/// (`1.0 = 1.00`), and `=` on text compares bytes whatever the collation ([`crate::collation`]).
pub(crate) fn keyed_alike(col: &ColumnDef, v: &Value) -> bool {
    matches!(
        (&col.ty, v),
        (Type::Int2 | Type::Int4 | Type::Int8, Value::Int2(_) | Value::Int4(_) | Value::Int8(_))
            | (Type::Uuid, Value::Uuid(_))
            | (Type::Bool, Value::Bool(_))
            | (Type::Date, Value::Date(_))
            | (Type::Timestamp, Value::Timestamp(_))
            | (Type::Timestamptz, Value::Timestamptz(_))
            | (Type::Bytea, Value::Bytea(_))
            | (Type::Numeric, Value::Numeric(_))
            | (Type::Text | Type::Varchar, Value::Text(_))
    )
}

/// A [`Rel::Scan`].
#[derive(Clone, Copy)]
pub(crate) struct Scan<'a> {
    table: Oid,
    slots: &'a [usize],
    missing: &'a [Value],
    system: bool,
    inherit: bool,
}

/// A stored row: its table (a leaf or child for a partitioned or inheritance parent), id, and
/// values in the scanned table's layout.
type Stored = (Oid, RowId, Row);

/// A join's right rows and, for each left row, the indexes of the right rows it may match.
pub(crate) type Matches = (Vec<Row>, Vec<Vec<usize>>);

impl<'a> Scan<'a> {
    pub(crate) fn of(rel: &'a Rel) -> Option<Scan<'a>> {
        match rel {
            Rel::Scan { table, slots, missing, system, inherit } => {
                Some(Scan { table: *table, slots, missing, system: *system, inherit: *inherit })
            }
            _ => None,
        }
    }

    /// Whether this reads `ONLY` a partitioned table, which stores no rows itself.
    fn is_empty(&self, catalog: &pgmem_catalog::Catalog) -> bool {
        !self.inherit && catalog.is_partitioned(self.table)
    }

    /// Every row the scan reads.
    pub(crate) fn all(&self, ctx: &EvalCtx) -> Vec<Row> {
        ctx.txn.note_read(self.table);
        if self.is_empty(ctx.txn.catalog()) {
            return Vec::new();
        }
        // A partitioned table's rows are its leaf partitions' (each row's tableoid is its
        // partition's); an inheritance parent's are its own and its children's.
        let stored = crate::partition::scan(ctx.txn, self.table)
            .or_else(|| if self.inherit { crate::inherit::scan(ctx.txn, self.table) } else { None })
            .unwrap_or_else(|| {
                let rows = ctx.txn.scan(self.table);
                ctx.txn.count_seq_scan(self.table, rows.len());
                rows.into_iter().map(|(id, r)| (self.table, id, r)).collect()
            });
        self.output(stored)
    }

    /// The rows of the table itself, not noted as read.
    pub(crate) fn peek(&self, ctx: &EvalCtx) -> Vec<Row> {
        self.output(ctx.txn.scan(self.table).into_iter().map(|(id, r)| (self.table, id, r)).collect())
    }

    /// The scan's output rows for stored rows: the scanned columns, then the system columns.
    fn output(&self, stored: Vec<Stored>) -> Vec<Row> {
        #[cfg(test)]
        tests::count(stored.len());
        stored
            .into_iter()
            .map(|(oid, id, stored)| {
                let mut row: Row =
                    self.slots.iter().zip(self.missing).map(|(s, m)| stored.get(*s).cloned().unwrap_or_else(|| m.clone())).collect();
                if self.system {
                    row.extend(crate::dml::system_values(oid, Some(id), 0));
                }
                row
            })
            .collect()
    }

    /// Notes the reads of every table the scan reads, as [`Scan::all`] does.
    fn note_reads(&self, ctx: &EvalCtx) {
        let catalog = ctx.txn.catalog();
        ctx.txn.note_read(self.table);
        if self.is_empty(catalog) {
            return;
        }
        if catalog.is_partitioned(self.table) {
            catalog.partition_leaves(self.table).iter().for_each(|t| ctx.txn.note_read(t.oid));
        } else if self.inherit {
            catalog.inherit_descendants(self.table).iter().for_each(|t| ctx.txn.note_read(t.oid));
        }
    }

    /// A key column of the scanned table: (stored slot, its definition), for output column `col`.
    fn column<'d>(&self, def: &'d TableDef, col: usize) -> Option<(usize, &'d ColumnDef)> {
        let slot = *self.slots.get(col)?;
        let c = def.columns.get(slot)?;
        let virtual_column = c.generated.is_some() && c.generated_kind == GeneratedKind::Virtual;
        (!c.dropped && !virtual_column).then_some((slot, c))
    }

    /// The output columns to look rows up by: the longest prefix of an index's columns that
    /// `pinned` accepts (a whole unique index first).
    fn key_columns(&self, def: &TableDef, pinned: impl Fn(usize, &ColumnDef) -> bool) -> Option<Vec<usize>> {
        let by_slot: HashMap<usize, usize> = (0..self.slots.len())
            .filter_map(|col| {
                let (slot, c) = self.column(def, col)?;
                pinned(col, c).then_some((slot, col))
            })
            .collect();
        let mut best: Option<((bool, usize), Vec<usize>)> = None;
        for index in def.indexes.iter().filter(|i| i.exprs.is_empty()) {
            let cols: Vec<usize> = index.columns.iter().map_while(|s| by_slot.get(s).copied()).collect();
            let score = (index.unique && cols.len() == index.columns.len(), cols.len());
            if !cols.is_empty() && best.as_ref().is_none_or(|(b, _)| *b < score) {
                best = Some((score, cols));
            }
        }
        best.map(|(_, cols)| cols)
    }

    /// The stored rows whose `cols` (output columns) hold one of `keys`, in the scan's order.
    /// None when a table the scan reads has no such columns (its rows are then scanned).
    fn lookup(&self, cols: &[usize], keys: &[Vec<Value>], ctx: &EvalCtx) -> Option<Vec<Stored>> {
        let txn = ctx.txn;
        let catalog = txn.catalog();
        if self.is_empty(catalog) {
            return Some(Vec::new());
        }
        let root = catalog.table_by_oid(self.table)?;
        let slots: Vec<usize> = cols.iter().map(|c| self.slots.get(*c).copied()).collect::<Option<_>>()?;
        let partitioned = catalog.is_partitioned(self.table);
        let rows_of = |def: &TableDef, slots: &[usize]| {
            let mut rows: Vec<(RowId, Row)> = keys.iter().flat_map(|k| txn.lookup(def, slots, k)).collect();
            if keys.len() > 1 {
                rows.sort_by_key(|(id, _)| *id);
                rows.dedup_by_key(|(id, _)| *id);
            }
            if def.oid == root.oid || self.inherit && !partitioned || txn.has_lock_on(def.oid) {
                crate::scan_counts::count_lookups(txn, def, slots, 1, rows.len());
            }
            rows
        };
        let mut out: Vec<Stored> = Vec::new();
        let below = |tables: Vec<std::sync::Arc<TableDef>>, out: &mut Vec<Stored>| -> Option<()> {
            for t in tables {
                let own = same_columns(root, &t, &slots)?;
                for (id, mut row) in rows_of(&t, &own) {
                    crate::dml::pad(&mut row, &t);
                    out.push((t.oid, id, crate::partition::remap(&row, &t, root)));
                }
            }
            Some(())
        };
        if partitioned {
            below(catalog.partition_leaves(self.table), &mut out)?;
        } else {
            out.extend(rows_of(root, &slots).into_iter().map(|(id, r)| (self.table, id, r)));
            if self.inherit {
                below(catalog.inherit_descendants(self.table), &mut out)?;
            }
        }
        Some(out)
    }
}

/// The slots in `table` of the columns `slots` of its parent `root`, when they hold the same
/// values the same way (type and collation).
fn same_columns(root: &TableDef, table: &TableDef, slots: &[usize]) -> Option<Vec<usize>> {
    slots
        .iter()
        .map(|s| {
            let rc = root.columns.get(*s)?;
            let (i, c) = table.live_columns().find(|(_, c)| c.name == rc.name)?;
            (c.ty == rc.ty && c.collation == rc.collation && c.generated_kind == rc.generated_kind).then_some(i)
        })
        .collect()
}

/// A value the condition compares a column with, the same for every row: a constant, a
/// parameter, an enclosing query's column, or a cast of one. None when it is not one or its
/// evaluation fails (the scan then evaluates it, and fails, where it would).
fn constant(e: &Expr, ctx: &EvalCtx) -> Option<Value> {
    fn fixed(e: &Expr) -> bool {
        match e {
            Expr::Const(_) | Expr::Param(_) | Expr::Outer { .. } => true,
            Expr::Cast { expr, .. } => fixed(expr),
            _ => false,
        }
    }
    fixed(e).then(|| eval(e, &[], ctx).ok()).flatten()
}

/// A condition that holds only on rows whose column `col` (of the scan's output) holds one of
/// `values`; `null` when it is NULL, not false, on a row whose column is not NULL (a NULL among
/// the values).
struct Pin {
    col: usize,
    values: Vec<Value>,
    null: bool,
}

fn pin(e: &Expr, ctx: &EvalCtx) -> Option<Pin> {
    let eq = |f: &crate::plan::Func| *f == crate::funcs::EQ;
    let (col, values) = match e {
        Expr::Call { func, args } if eq(func) => match args.as_slice() {
            [Expr::Col(i), v] | [v, Expr::Col(i)] => (*i, vec![constant(v, ctx)?]),
            _ => return None,
        },
        Expr::InList { probe, list, cmp, negated: false } if eq(cmp) => {
            let Expr::Col(i) = **probe else { return None };
            (i, list.iter().map(|v| constant(v, ctx)).collect::<Option<Vec<_>>>()?)
        }
        Expr::AnyAll { left, array, cmp, all: false } if eq(cmp) => {
            let Expr::Col(i) = **left else { return None };
            match constant(array, ctx)? {
                Value::Null => (i, vec![Value::Null]),
                Value::Array(items) => (i, pgmem_types::binary::array_flatten(&items).into_iter().cloned().map(Value::into_item).collect()),
                _ => return None,
            }
        }
        _ => return None,
    };
    let null = values.iter().any(Value::is_null);
    Some(Pin { col, values: values.into_iter().filter(|v| !v.is_null()).collect(), null })
}

/// The columns (of the scan's output) and keys to look up the rows of `scan` that can meet
/// `conds` (the conditions of one WHERE, in order); None when no index of the table is keyed by
/// them. `null_stops`: a condition that is NULL on a row ends its evaluation (as in
/// [`crate::join`]), not only a false one (as in `AND`).
fn keys(scan: &Scan, conds: &[Cond], null_stops: bool, ctx: &EvalCtx) -> Option<(Vec<usize>, Vec<Vec<Value>>)> {
    #[cfg(test)]
    if tests::disabled() {
        return None;
    }
    let mut pins = Vec::new();
    for c in conds {
        match pin(c.expr(), ctx) {
            Some(p) => pins.push(p),
            None if c.is_pure() => {}
            None => break,
        }
    }
    if pins.is_empty() {
        return None;
    }
    // A later condition that could fail runs on a row whose key condition is NULL.
    let strict = !null_stops && conds.iter().any(|c| !c.is_pure());
    let catalog = ctx.txn.catalog();
    let def = catalog.table_by_oid(scan.table)?;
    let usable = |p: &Pin, c: &ColumnDef| (!strict || (c.not_null && !p.null)) && p.values.iter().all(|v| keyed_alike(c, v));
    let pin_of = |col: usize, c: &ColumnDef| pins.iter().find(|p| p.col == col).filter(|p| usable(p, c));
    let cols = scan.key_columns(def, |col, c| pin_of(col, c).is_some())?;
    let mut keys: Vec<Vec<Value>> = vec![Vec::new()];
    let mut used = Vec::new();
    for col in cols {
        let (_, c) = scan.column(def, col)?;
        let p = pin_of(col, c)?;
        if !used.is_empty() && keys.len().saturating_mul(p.values.len()) > MAX_KEYS {
            break;
        }
        keys = keys.iter().flat_map(|k| p.values.iter().map(move |v| [k.as_slice(), std::slice::from_ref(v)].concat())).collect();
        used.push(col);
    }
    Some((used, keys))
}

/// The rows of `scan` that can meet `conds`, looked up by [`keys`].
fn candidates(scan: &Scan, conds: &[Cond], null_stops: bool, ctx: &EvalCtx) -> Option<Vec<Row>> {
    let (cols, keys) = keys(scan, conds, null_stops, ctx)?;
    let stored = scan.lookup(&cols, &keys, ctx)?;
    scan.note_reads(ctx);
    Some(scan.output(stored))
}

/// Whether [`rows`] looks the rows of `scan` up by key for `conds`.
pub(crate) fn keyed_by(scan: &Scan, conds: &[Cond], ctx: &EvalCtx) -> bool {
    keys(scan, conds, true, ctx).is_some()
}

/// The rows of `scan` that can meet `conds` (a WHERE evaluated as the join module does), or
/// None to scan them all.
pub(crate) fn rows(scan: &Scan, conds: &[Cond], ctx: &EvalCtx) -> Option<Vec<Row>> {
    candidates(scan, conds, true, ctx)
}

/// `Rel::Filter`s over a scan, evaluated as [`crate::run::run`] evaluates them (each filter's
/// `AND` over the rows the one below it kept), reading only the rows a key condition can
/// accept; None when no condition keys a lookup.
pub(crate) fn filtered(rel: &Rel, ctx: &EvalCtx) -> SqlResult<Option<Vec<Row>>> {
    let mut preds = Vec::new();
    let mut r = rel;
    while let Rel::Filter { input, pred } = r {
        preds.push(pred);
        r = input;
    }
    let Some(scan) = Scan::of(r) else { return Ok(None) };
    preds.reverse();
    let mut found = None;
    for pred in &preds {
        let conds = crate::join::conds(pred, ctx);
        found = candidates(&scan, &conds, false, ctx);
        // A filter below the one a lookup comes from runs on every row: it must not be seen.
        if found.is_some() || !conds.iter().all(Cond::is_pure) {
            break;
        }
    }
    let Some(mut rows) = found else { return Ok(None) };
    for pred in preds {
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            if crate::eval::eval_pred(pred, &row, ctx)? {
                kept.push(row);
            }
        }
        rows = kept;
    }
    Ok(Some(rows))
}

/// The inner side of a join looked up by key for each outer row: `keys` gives, for each column
/// of the scan's output, the expression over the outer row it must equal (pure equalities of
/// the join's ON). Returns the right rows found and, for each left row, the indexes of its
/// rows in the scan's order; None to join them as before.
pub(crate) fn joined(scan: &Scan, left: &[Row], keys: &[(usize, &Expr)], ctx: &EvalCtx) -> SqlResult<Option<Matches>> {
    #[cfg(test)]
    if tests::disabled() {
        return Ok(None);
    }
    let catalog = ctx.txn.catalog();
    let Some(def) = catalog.table_by_oid(scan.table) else { return Ok(None) };
    let Some(cols) = scan.key_columns(def, |col, _| keys.iter().any(|(k, _)| *k == col)) else { return Ok(None) };
    let mut exprs = Vec::with_capacity(cols.len());
    for col in &cols {
        let (Some((_, c)), Some((_, e))) = (scan.column(def, *col), keys.iter().find(|(k, _)| k == col)) else { return Ok(None) };
        exprs.push((c, *e));
    }
    let mut key_list = Vec::with_capacity(left.len());
    for l in left {
        let mut key = Vec::with_capacity(exprs.len());
        for (c, e) in &exprs {
            let v = eval(e, l, ctx)?;
            if !v.is_null() && !keyed_alike(c, &v) {
                return Ok(None);
            }
            key.push(v);
        }
        key_list.push(key);
    }
    scan.note_reads(ctx);
    let mut rows = Vec::new();
    let mut at: HashMap<(Oid, RowId), usize> = HashMap::new();
    let mut found = Vec::with_capacity(left.len());
    for key in key_list {
        // `=` with NULL holds for no row.
        if key.iter().any(Value::is_null) {
            found.push(Vec::new());
            continue;
        }
        let Some(stored) = scan.lookup(&cols, &[key], ctx) else { return Ok(None) };
        let ids: Vec<(Oid, RowId)> = stored.iter().map(|(oid, id, _)| (*oid, *id)).collect();
        let mut out = scan.output(stored).into_iter();
        let mut mine = Vec::with_capacity(ids.len());
        for id in ids {
            let row = out.next();
            let i = *at.entry(id).or_insert_with(|| {
                rows.push(row.unwrap_or_default());
                rows.len() - 1
            });
            mine.push(i);
        }
        found.push(mine);
    }
    Ok(Some((rows, found)))
}

#[cfg(test)]
pub(crate) mod tests;
