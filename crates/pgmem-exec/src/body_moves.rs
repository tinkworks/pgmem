//! `ALTER ... SET SCHEMA` and SQL-standard function bodies. PostgreSQL stores a body with the OIDs
//! of what it uses; pgmem stores schema-qualified names, which have to follow a moved object.

use crate::bind::{Binder, Purpose, in_body};
use crate::stored_exprs::{Change, Rewriter, Stored};
use pgmem_catalog::{Catalog, FunctionDef, Oid, QualName, SqlBody};
use pgmem_ir::{Leaf, ObjectName, Statement};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use pgmem_types::context::{self, Pins};
use std::rc::Rc;
use std::sync::Arc;

/// Makes the bodies that use relation `old` name it in `schema`.
pub(crate) fn follow_relation(txn: &mut Txn, old: &QualName, schema: &str) {
    rewrite_bodies(txn, |_, body| {
        for s in &mut body.statements {
            s.walk_leaves_mut(&mut |leaf| match leaf {
                Leaf::Relation(ObjectName(parts)) | Leaf::Target(ObjectName(parts)) => move_name(parts, old, schema),
                Leaf::ColumnTable(parts) => move_name(parts, old, schema),
                _ => {}
            });
        }
    });
}

/// Makes the calls of function `moved`, given as it was before, name it in `schema`. Calls of other
/// functions of its name that stay in the old schema are left as they are.
pub(crate) fn follow_function(txn: &mut Txn, moved: &FunctionDef, schema: &str) {
    let old = QualName::new(&moved.schema, &moved.name);
    let catalog = txn.catalog().clone();
    let staying: Vec<Oid> =
        catalog.functions().filter(|f| f.oid != moved.oid && f.schema == old.schema && f.name == old.name).map(|f| f.oid).collect();
    let mut before = catalog.clone();
    before.put_function(moved.clone());
    let calls = MoveCalls { before: &before, old: &old, schema, moved: moved.oid, staying: &staying };
    let mut changes = crate::stored_exprs::changes(&before, &calls);
    // Views and conditions hold the functions themselves.
    changes.retain(|c| !matches!(c, Change::View(..) | Change::Policy(_) | Change::Rule(_) | Change::Trigger(_)));
    changes.retain(|c| !matches!(c, Change::Table(old, _) if old.matview.is_some()));
    crate::stored_exprs::store(txn, changes);
    rewrite_bodies(txn, |def, body| {
        let path = body.search_path.clone();
        for s in &mut body.statements {
            let calls = if staying.is_empty() { None } else { Some(calls_of(&catalog, def, s, &path, &old, moved.oid, &staying)) };
            let mut n = 0;
            each_call(s, &old, |name| {
                if calls.as_ref().is_none_or(|c| c.contains(&n)) {
                    move_name(&mut name.0, &old, schema);
                }
                n += 1;
            });
        }
    });
}

/// The user functions the SQL-standard body of `def` calls.
pub(crate) fn functions_called(catalog: &Catalog, def: &FunctionDef) -> Vec<Oid> {
    let Some(body) = &def.sql_body else { return Vec::new() };
    let (arguments, types) = crate::functions::standard_arguments(def);
    let mut out: Vec<Oid> = Vec::new();
    in_body(Some(arguments), || {
        context::with_search_path(&body.search_path, || {
            let binder = Binder::new(catalog, &types);
            for s in &body.statements {
                // What was bound before an error counts, as in `calls_of`.
                let _ = crate::functions::bind_statement(&binder, s, Purpose::Read);
            }
            out.extend(binder.functions_called());
        });
    });
    out.sort_unstable();
    out.dedup();
    out
}

/// Renames the calls of `moved` in stored expressions, by binding them when other functions share its name.
struct MoveCalls<'a> {
    /// The catalog before the move.
    before: &'a Catalog,
    old: &'a QualName,
    schema: &'a str,
    moved: Oid,
    staying: &'a [Oid],
}

impl Rewriter for MoveCalls<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let is_old = |name: &ObjectName| matches!(name.0.as_slice(), [s, base] if *s == self.old.schema && *base == self.old.name);
        let mut calls = false;
        stored.leaves(&mut |leaf| calls |= matches!(leaf, Leaf::Function(name) if is_old(name)));
        if !calls {
            return;
        }
        if !self.staying.is_empty() {
            let b = Binder::new(self.before, &[]);
            let _ = bind(&b, stored);
            let called = b.functions_called();
            if !called.contains(&self.moved) || called.iter().any(|f| self.staying.contains(f)) {
                return;
            }
        }
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name) = leaf
                && is_old(name)
            {
                move_name(&mut name.0, self.old, self.schema);
            }
        });
    }
}

fn rewrite_bodies(txn: &mut Txn, rewrite: impl Fn(&FunctionDef, &mut SqlBody)) {
    let snapshot = txn.catalog().clone();
    for def in snapshot.functions() {
        let Some(body) = &def.sql_body else { continue };
        let mut new = SqlBody::clone(body);
        rewrite(def, &mut new);
        if new != **body {
            txn.catalog_mut().put_function(FunctionDef { sql_body: Some(Arc::new(new)), ..FunctionDef::clone(def) });
        }
    }
}

fn move_name(parts: &mut [String], old: &QualName, schema: &str) {
    if let [s, name] = parts
        && *s == old.schema
        && *name == old.name
    {
        schema.clone_into(s);
    }
}

/// Visits the names of the calls in `s` that are written `function`.
fn each_call(s: &mut Statement, function: &QualName, mut f: impl FnMut(&mut ObjectName)) {
    s.walk_leaves_mut(&mut |leaf| {
        if let Leaf::Function(name) = leaf
            && matches!(name.0.as_slice(), [s, base] if *s == function.schema && *base == function.name)
        {
            f(name);
        }
    });
}

/// Which of the calls written `name` in statement `s` of the body of `def`, counted from 0, are
/// calls of function `moved` and not of one of `staying`, the others of that name. Each call is
/// bound under a name of its own that stands for all of them.
fn calls_of(
    catalog: &Catalog,
    def: &FunctionDef,
    s: &Statement,
    path: &[String],
    name: &QualName,
    moved: Oid,
    staying: &[Oid],
) -> Vec<usize> {
    let mut numbered = s.clone();
    let mut stand_ins: Vec<Vec<String>> = Vec::new();
    each_call(&mut numbered, name, |call| {
        call.0[0] = format!("\u{1}{}", stand_ins.len());
        stand_ins.push(call.0.clone());
    });
    if stand_ins.is_empty() {
        return Vec::new();
    }
    let overloads = || staying.iter().copied().chain([moved]);
    let functions = stand_ins.iter().flat_map(|n| overloads().map(|oid| (n.clone(), oid))).collect();
    let pins = Arc::new(Pins { relations: Vec::new(), functions });
    let (arguments, types) = crate::functions::standard_arguments(def);
    let called = in_body(Some(Rc::clone(&arguments)), || {
        context::with_pins(path, &pins, || {
            let binder = Binder::new(catalog, &types);
            // What was bound before an error counts: the body may use something dropped since.
            let _ = crate::functions::bind_statement(&binder, &numbered, Purpose::Read);
            binder.function_names()
        })
    });
    (0..stand_ins.len()).filter(|i| called.iter().any(|(n, oid)| *n == stand_ins[*i] && *oid == moved)).collect()
}
