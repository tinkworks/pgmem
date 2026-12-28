//! What stored expressions, queries and SQL-standard function bodies call, and how they follow a function
//! that is renamed or a relation or function that moves to another schema. PostgreSQL stores the OIDs of
//! what they use; pgmem stores names, which have to follow the object.

use crate::bind::{Binder, Purpose, in_body};
use crate::fielddeps::{keep_output_names, output_names};
use crate::stored_exprs::{self, Change, Rewriter, Stored};
use pgmem_catalog::{Catalog, FunctionDef, Oid, QualName, SqlBody};
use pgmem_ir::{Leaf, ObjectName, Statement, TableAlias};
use pgmem_storage::Txn;
use pgmem_types::context::{self, Pins};
use pgmem_types::{SqlResult, Type};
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

/// Gives functions the names that come with them. What calls them keeps doing so, as PostgreSQL's objects do,
/// which hold a function's OID. Also run on the catalog of a transaction that goes on next to the rename
/// (`Database::set_function_rename`).
pub(crate) fn rename_functions(catalog: &mut Catalog, renamed: &[(Oid, QualName)]) {
    let before = catalog.clone();
    let old: Vec<QualName> =
        renamed.iter().filter_map(|(oid, _)| before.function_by_oid(*oid)).map(|f| QualName::new(&f.schema, &f.name)).collect();
    if old.is_empty() {
        return;
    }
    // Another transaction's definitions can use types the session has not seen.
    let _types = crate::rebind::enter_types_of(&before);
    let calls = Calls { catalog: &before, renamed, old };
    let mut changes = stored_exprs::changes(&before, &calls);
    // Policies and rules keep the OIDs of the functions they call.
    changes.retain(|c| !matches!(c, Change::Policy(_) | Change::Rule(_)));
    stored_exprs::store_in(catalog, changes);
    for def in before.functions() {
        let Some(body) = &def.sql_body else { continue };
        let mut new = SqlBody::clone(body);
        let (arguments, types) = crate::functions::standard_arguments(def);
        in_body(Some(arguments), || {
            for s in &mut new.statements {
                calls.rewrite(s, &types, |b, s| {
                    context::with_search_path(&body.search_path, || crate::functions::bind_statement(b, s, Purpose::Read))
                });
            }
        });
        if new != **body
            && let Some(def) = catalog.function_by_oid(def.oid).cloned()
        {
            catalog.put_function(FunctionDef { sql_body: Some(Arc::new(new)), ..FunctionDef::clone(&def) });
        }
    }
    for (oid, name) in renamed {
        if let Some(def) = catalog.function_by_oid(*oid).cloned() {
            catalog.put_function(FunctionDef { schema: name.schema.clone(), name: name.name.clone(), ..FunctionDef::clone(&def) });
        }
    }
}

/// Renames the calls of functions in stored expressions.
struct Calls<'a> {
    /// The catalog in which the functions have their old names.
    catalog: &'a Catalog,
    renamed: &'a [(Oid, QualName)],
    old: Vec<QualName>,
}

impl Rewriter for Calls<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        self.rewrite(stored, &[], bind);
    }
}

impl Calls<'_> {
    fn new_name(&self, oid: Oid) -> Option<&QualName> {
        self.renamed.iter().find(|(o, _)| *o == oid).map(|(_, new)| new)
    }

    /// Whether a call written `name` can be one of a renamed function.
    fn may_call(&self, name: &ObjectName) -> bool {
        match name.0.as_slice() {
            [base] => self.old.iter().any(|o| o.name == *base),
            [schema, base] => self.old.iter().any(|o| o.schema == *schema && o.name == *base),
            _ => false,
        }
    }

    /// Rewrites `stored`, which `bind` binds with parameters of the types `params`.
    fn rewrite<S: Stored>(&self, stored: &mut S, params: &[Type], bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let mut may_call = false;
        stored.leaves(&mut |leaf| may_call |= matches!(leaf, Leaf::Function(name, _) if self.may_call(name)));
        if !may_call {
            return;
        }
        let called = self.called(stored, params, &bind);
        if called.iter().all(|oid| oid.and_then(|o| self.new_name(o)).is_none()) {
            return;
        }
        // An item without an alias is called like the function it calls, and stays so.
        let shown = output_names(stored);
        let mut n = 0;
        // A function in FROM comes right before the leaf with its name.
        stored.leaves(&mut |leaf| match leaf {
            Leaf::FromFunction(call, alias) if self.may_call(&call.name) => {
                let new = called[n].and_then(|oid| self.new_name(oid));
                if alias.is_none() && new.is_some_and(|new| new.name != call.name.base()) {
                    *alias = Some(TableAlias { name: call.name.base().to_owned(), columns: Vec::new(), column_types: Vec::new() });
                }
            }
            Leaf::Function(name, added) if self.may_call(name) => {
                if let Some(new) = called[n].and_then(|oid| self.new_name(oid)) {
                    *name = ObjectName(vec![new.schema.clone(), new.name.clone()]);
                    // PostgreSQL may have the new name too: the call is no longer bound without its schema.
                    added.0 = false;
                }
                n += 1;
            }
            _ => {}
        });
        keep_output_names(stored, &shown);
    }

    /// The user function each of the calls in `stored` that [`Calls::may_call`] is of, in the order of its leaves.
    fn called<S: Stored>(&self, stored: &mut S, params: &[Type], bind: &impl Fn(&Binder, &S) -> SqlResult<()>) -> Vec<Option<Oid>> {
        let named = |name: &ObjectName| -> Vec<Oid> {
            let [schema, base] = name.0.as_slice() else { return Vec::new() };
            self.catalog.functions().filter(|f| f.schema == *schema && f.name == *base).map(|f| f.oid).collect()
        };
        let mut out = Vec::new();
        let mut settled = true;
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, _) = leaf
                && self.may_call(name)
            {
                let only = if let [oid] = named(name).as_slice() { Some(*oid) } else { None };
                settled &= only.is_some();
                out.push(only);
            }
        });
        if settled {
            return out;
        }
        // What was bound before an error counts, here and below.
        let b = Binder::new(self.catalog, params);
        let _ = b.deferring_conversions(|| bind(&b, stored));
        let found = b.function_names();
        // Each call is bound under a name of its own that stands for all functions of its name. Without a
        // schema it may also be a function of PostgreSQL, which only the call itself tells.
        let mut numbered = stored.clone();
        let (mut stand_ins, mut functions) = (Vec::new(), Vec::new());
        let mut n = 0;
        let mut sites = Vec::new();
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, _) = leaf
                && self.may_call(name)
            {
                sites.push(b.function_called_at(name));
            }
        });
        numbered.leaves(&mut |leaf| {
            let Leaf::Function(name, _) = leaf else { return };
            if !self.may_call(name) {
                return;
            }
            if out[n].is_none() {
                let qualified = name.0.len() == 2;
                let overloads: Vec<Oid> =
                    if qualified { named(name) } else { found.iter().filter(|(f, _)| *f == name.0).map(|(_, oid)| *oid).collect() };
                if !qualified && crate::usertypes::is_shared(name.base()) {
                    out[n] = sites[n];
                } else if let [oid] = overloads.as_slice() {
                    out[n] = Some(*oid);
                } else {
                    *name = ObjectName(vec![format!("\u{1}{n}"), name.base().to_owned()]);
                    functions.extend(overloads.into_iter().map(|oid| (name.0.clone(), oid)));
                    stand_ins.push((n, name.0.clone()));
                }
            }
            n += 1;
        });
        if !stand_ins.is_empty() {
            let b = Binder::new(self.catalog, params);
            let _ = context::with_stand_ins(functions, || b.deferring_conversions(|| bind(&b, &numbered)));
            let names = b.function_names();
            for (n, stand_in) in stand_ins {
                out[n] = names.iter().find(|(name, _)| *name == stand_in).map(|(_, oid)| *oid);
            }
        }
        out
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
