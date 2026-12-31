//! Which overload a stored call means. PostgreSQL stores a call with its function's OID. pgmem keeps the
//! name and finds the overload each time the call is bound, which gives another one once a function that
//! fits better is added. So a statement that can add an overload first notes the function in the calls of
//! that name ([`pgmem_ir::FunctionPin`]). Views, policies, rules and function bodies are left out: they are bound
//! with a search path or pins of their own.

use crate::bind::Binder;
use crate::stored_exprs::{Change, Rewriter, Stored};
use pgmem_catalog::{Catalog, ConstraintKind, TableDef};
use pgmem_ir::{AlterFunctionAction, Expr, FunctionPin, Leaf, Statement};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::cell::Cell;

/// Before `stmt` runs: pins the stored calls that a function it creates, renames or moves could take over.
pub(crate) fn pin(stmt: &Statement, txn: &mut Txn) {
    let mut names = Vec::new();
    match stmt {
        Statement::CreateFunction(f) => names.push(f.name.base()),
        Statement::AlterFunction { name, actions, .. } => {
            for a in actions {
                match a {
                    AlterFunctionAction::RenameTo(new) => names.extend([name.base(), new]),
                    AlterFunctionAction::SetSchema(_) => names.push(name.base()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let changes = pinned(txn.catalog(), names);
    if !changes.is_empty() {
        crate::stored_exprs::store(txn, changes);
    }
}

/// `side`, changed since `base`, with pins in the stored calls that a function which `other` created, renamed or
/// moved since `base` could take over once the two are merged. None if there are none. The merge does not see pins
/// (definitions that differ only there are equal), so it may drop the ones a side has: each side gets them again.
pub(crate) fn pin_against(base: &Catalog, side: &Catalog, other: &Catalog) -> Option<Catalog> {
    let mut names = Vec::new();
    for f in other.functions() {
        match base.function_by_oid(f.oid) {
            None => names.push(f.name.as_str()),
            Some(b) if (&b.schema, &b.name) != (&f.schema, &f.name) => names.extend([b.name.as_str(), &f.name]),
            Some(_) => {}
        }
    }
    if names.is_empty() {
        return None;
    }
    // Another transaction's definitions can use types the session has not seen.
    let _types = crate::rebind::enter_types_of(side);
    let changes = pinned(side, names);
    if changes.is_empty() {
        return None;
    }
    let mut out = side.clone();
    crate::stored_exprs::store_in(&mut out, changes);
    Some(out)
}

/// The definitions of `catalog` with a stored call of one of `names` that gets a pin.
fn pinned(catalog: &Catalog, names: Vec<&str>) -> Vec<Change> {
    if !catalog.functions().any(|f| names.contains(&f.name.as_str())) {
        return Vec::new();
    }
    let mut changes = crate::stored_exprs::changes(catalog, &Pin { catalog, names, pinned: Cell::new(false) });
    changes.retain(|c| match c {
        Change::Table(_, def) => def.matview.is_none(),
        Change::PartitionKey(..) | Change::Type(..) | Change::Function(_) | Change::Statistics(_) => true,
        Change::View(..) | Change::Policy(_) | Change::Rule(_) | Change::Trigger(_) => false,
    });
    changes
}

struct Pin<'a> {
    catalog: &'a Catalog,
    names: Vec<&'a str>,
    pinned: Cell<bool>,
}

impl Rewriter for Pin<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let mut holds = false;
        stored.leaves(&mut |leaf| {
            holds |= matches!(leaf, Leaf::Function(name, _, FunctionPin(None)) if self.names.contains(&name.base()));
        });
        if !holds {
            return;
        }
        let b = Binder::new(self.catalog, &[]);
        // What was bound before an error counts.
        let _ = b.deferring_conversions(|| bind(&b, stored));
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, _, pin @ FunctionPin(None)) = leaf
                && self.names.contains(&name.base())
                && let Some(oid) = b.function_called_at(name)
            {
                pin.0 = Some(oid);
                self.pinned.set(true);
            }
        });
    }

    fn changed_unseen(&self) -> bool {
        self.pinned.take()
    }
}

/// `ALTER COLUMN column TYPE` of table `def`: PostgreSQL analyzes the expressions that read the column
/// again, and another overload can fit the new type.
pub(crate) fn unpin_readers(def: &mut TableDef, column: &str) {
    let constraints = def.constraints.iter_mut().flat_map(|c| {
        let (check, elements, predicate) = match &mut c.kind {
            ConstraintKind::Check { expr } => (Some(expr), None, None),
            ConstraintKind::Exclude { elements, predicate, .. } => (None, Some(elements), predicate.as_mut()),
            _ => (None, None, None),
        };
        check.into_iter().chain(elements.into_iter().flatten().map(|(e, _)| e)).chain(predicate)
    });
    let indexes = def.indexes.iter_mut().flat_map(|i| i.exprs.iter_mut().chain(&mut i.predicate));
    let generated = def.columns.iter_mut().filter_map(|c| c.generated.as_mut());
    let reads = |e: &&mut Expr| e.referenced_columns().iter().any(|c| c == column);
    for e in generated.chain(constraints).chain(indexes).filter(reads) {
        e.walk_leaves_mut(&mut |leaf| {
            if let Leaf::Function(_, _, pin) = leaf {
                *pin = FunctionPin(None);
            }
        });
    }
}
