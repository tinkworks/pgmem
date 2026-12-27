//! `ALTER ... SET SCHEMA`, SQL-standard function bodies and the functions that stored expressions
//! call. PostgreSQL stores the OIDs of what they use; pgmem stores schema-qualified names, which have
//! to follow a moved object.

use crate::bind::{Binder, Purpose, in_body};
use crate::stored_exprs::{self, Change, Rewriter, Stored};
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

/// Makes the expressions of tables, indexes, domains, statistics objects, triggers and argument
/// defaults that call function `moved`, given as it was before, call it by its name now, `new`.
pub(crate) fn follow_in_expressions(txn: &mut Txn, moved: &FunctionDef, new: &QualName) {
    let catalog = txn.catalog().clone();
    let old = QualName::new(&moved.schema, &moved.name);
    let staying = catalog.functions().filter(|f| f.oid != moved.oid && f.schema == old.schema && f.name == old.name);
    let staying: Vec<Oid> = staying.map(|f| f.oid).collect();
    let mut changes = stored_exprs::changes(&catalog, &Follow { catalog: &catalog, oid: moved.oid, old: &old, new, staying: &staying });
    changes.retain(|c| match c {
        Change::Table(old, _) => old.matview.is_none(),
        Change::PartitionKey(..) | Change::Type(..) | Change::Function(_) | Change::Statistics(_) | Change::Trigger(_) => true,
        // Their names are looked up with the search path or the OIDs stored with them.
        Change::View(..) | Change::Policy(_) | Change::Rule(_) => false,
    });
    stored_exprs::store(txn, changes);
}

/// Renames the calls of function `oid`, written `old`, to `new`, but not those of `staying`, the
/// others of that name.
struct Follow<'a> {
    catalog: &'a Catalog,
    oid: Oid,
    old: &'a QualName,
    new: &'a QualName,
    staying: &'a [Oid],
}

impl Rewriter for Follow<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let is_old = |name: &ObjectName| matches!(name.0.as_slice(), [s, base] if *s == self.old.schema && *base == self.old.name);
        // Each call is bound under a name of its own that stands for all of them.
        let mut numbered = stored.clone();
        let mut stand_ins: Vec<Vec<String>> = Vec::new();
        numbered.leaves(&mut |leaf| {
            if let Leaf::Function(name, _) = leaf
                && is_old(name)
            {
                name.0[0] = format!("\u{1}{}", stand_ins.len());
                stand_ins.push(name.0.clone());
            }
        });
        if stand_ins.is_empty() {
            return;
        }
        let called = (!self.staying.is_empty()).then(|| {
            let overloads = || self.staying.iter().copied().chain([self.oid]);
            let functions = stand_ins.iter().flat_map(|n| overloads().map(|oid| (n.clone(), oid))).collect();
            let pins = Arc::new(Pins { relations: Vec::new(), functions });
            context::with_pins(&context::search_path().entries, &pins, || {
                let b = Binder::new(self.catalog, &[]);
                // What was bound before an error counts.
                let _ = b.deferring_conversions(|| bind(&b, &numbered));
                b.function_names()
            })
        });
        let mut n = 0;
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, added) = leaf
                && is_old(name)
            {
                if called.as_ref().is_none_or(|c| c.iter().any(|(s, oid)| *s == stand_ins[n] && *oid == self.oid)) {
                    *name = ObjectName(vec![self.new.schema.clone(), self.new.name.clone()]);
                    // PostgreSQL may have the new name too: the call is no longer bound without its schema.
                    added.0 = false;
                }
                n += 1;
            }
        });
    }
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

/// The functions with a body that calls `f`.
pub(crate) fn calling(catalog: &Catalog, f: &FunctionDef) -> Vec<Oid> {
    let name = QualName::new(&f.schema, &f.name);
    let others: Vec<Oid> =
        catalog.functions().filter(|o| o.oid != f.oid && o.schema == f.schema && o.name == f.name).map(|o| o.oid).collect();
    let calls = |def: &FunctionDef| {
        def.sql_body.as_ref().is_some_and(|body| {
            body.statements.iter().any(|s| !calls_of(catalog, def, s, &body.search_path, &name, f.oid, &others).is_empty())
        })
    };
    catalog.functions().filter(|def| def.oid != f.oid && calls(def)).map(|def| def.oid).collect()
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
        if let Leaf::Function(name, _) = leaf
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
