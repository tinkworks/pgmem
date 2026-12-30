//! `ALTER TYPE ... RENAME VALUE` in stored expressions. Postgres stores an enum constant as
//! its label's OID, so a renamed label shows up everywhere at once. Row values and partition
//! bounds do so here too, but a stored expression (a default, a CHECK, a view) keeps the
//! constant's text, which this module rewrites.
//!
//! The text alone does not say whether `'teal'` is the enum's label or just a string, so each
//! expression that contains the label is bound once more with its string constants numbered
//! ([`ConstantTypes`]), and only the ones the binder reads as a type holding the label change.
//!
//! A view's `reg*` constants are found the same way when it is created ([`store_reg_constants`]).

use crate::bind::{Binder, Ctx, Level, Purpose, Scope};
use crate::plan;
use crate::policy_refs::RuleBody;
use crate::stored_exprs::{self, Rewriter, Stored};
use pgmem_catalog::{Catalog, Oid, QualName, TableDef, TypeDef, TypeDefKind};
use pgmem_ir::{Leaf, Query, Statement};
use pgmem_storage::Txn;
use pgmem_types::context;
use pgmem_types::usertype::{EnumLabel, Registry};
use pgmem_types::{RegKind, SqlError, SqlResult, Type, Value, text};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

/// While an expression with numbered string constants binds: each stand-in text with the
/// constant it stands for, and the types those constants were read as.
#[derive(Default)]
pub(crate) struct ConstantTypes {
    originals: HashMap<String, (usize, String)>,
    read_as: RefCell<Vec<(usize, Type)>>,
}

impl ConstantTypes {
    /// The constant `text` stands for, noting that it is read as `ty`; `text` itself when it
    /// is no stand-in.
    pub(crate) fn read<'a>(&'a self, text: &'a str, ty: &Type) -> &'a str {
        let Some((n, original)) = self.originals.get(text) else { return text };
        self.read_as.borrow_mut().push((*n, ty.clone()));
        original
    }
}

impl Binder<'_> {
    /// Notes `e`, a column of the operand of a UNION, as read as `ty` if it is a string constant or `NULL`.
    pub(crate) fn note_constant(&self, e: &plan::Expr, ty: &Type) {
        if matches!(e, plan::Expr::Const(Value::Text(_) | Value::Null)) {
            self.note_constant_read(ty);
        }
        if let plan::Expr::Const(Value::Text(s)) = e {
            self.note_written(ty);
            if let Some(types) = &self.constant_types {
                types.read(s, ty);
            }
        }
    }
}

type Visit<'v> = &'v mut dyn FnMut(&mut String);

fn strings<S: Stored>(stored: &mut S, f: Visit) {
    stored.leaves(&mut |leaf| {
        if let Leaf::String(s) = leaf {
            f(s);
        }
    });
}

/// Replaces the string constants of `stored` that are `wanted` with what `new_text` makes of
/// them and the types the binder reads them as; `bind` binds `stored`, whose parameters have the
/// types `params`, where it is used. False if that fails.
fn rewrite_constants<S: Stored>(
    catalog: &Catalog,
    stored: &mut S,
    params: &[Type],
    wanted: impl Fn(&str) -> bool,
    bind: impl Fn(&Binder, &S) -> SqlResult<()>,
    mut new_text: impl FnMut(&str, &[&Type]) -> Option<String>,
) -> bool {
    let mut holds = false;
    strings(stored, &mut |s| holds = holds || wanted(s));
    if !holds {
        return true;
    }
    // Constants are told apart by their place. An expression that has to equal another
    // one (GROUP BY and the select list) binds only when equal constants stay equal: then
    // they are told apart by their text.
    for by_place in [true, false] {
        let mut types = ConstantTypes::default();
        let mut numbered = stored.clone();
        let mut n = 0;
        let mut texts: Vec<String> = Vec::new();
        strings(&mut numbered, &mut |s| {
            if wanted(s) {
                let id = if by_place { None } else { texts.iter().position(|t| t == s) }.unwrap_or(texts.len());
                if id == texts.len() {
                    texts.push(s.clone());
                }
                let stand_in = format!("\u{1}{id}\u{1}");
                types.originals.insert(stand_in.clone(), (id, std::mem::replace(s, stand_in)));
            }
        });
        let mut b = Binder::new(catalog, params);
        b.constant_types = Some(types);
        if b.quietly(|| b.deferring_conversions(|| bind(&b, &numbered))).is_err() {
            continue;
        }
        let read_as = b.constant_types.take().map(|t| t.read_as.into_inner()).unwrap_or_default();
        strings(stored, &mut |s| {
            if wanted(s) {
                let id = if by_place { n } else { texts.iter().position(|t| t == s).unwrap_or(usize::MAX) };
                n += 1;
                let types: Vec<&Type> = read_as.iter().filter(|(i, _)| *i == id).map(|(_, ty)| ty).collect();
                if let Some(new) = new_text(s, &types) {
                    *s = new;
                }
            }
        });
        return true;
    }
    false
}

/// The labels enum types have in both catalogs, for another value each: one was renamed, and
/// another value got its name.
pub(crate) fn reused_labels(before: &Catalog, now: &Catalog) -> Vec<String> {
    let mut reused = Vec::new();
    for t in before.types() {
        let (TypeDefKind::Enum { labels: had }, Some(TypeDefKind::Enum { labels })) = (&t.kind, now.type_by_oid(t.oid).map(|t| &t.kind))
        else {
            continue;
        };
        let other = |l: &&EnumLabel| labels.iter().any(|n| n.label == l.label && n.oid != l.oid);
        reused.extend(had.iter().filter(other).map(|l| l.label.clone()));
    }
    reused
}

/// Whether the constants of `stored` that hold one of `labels` are the same values with the types
/// `others`. `bind` binds it where it is used, as for [`rewrite_constants`].
pub(crate) fn constants_stay<S: Stored>(
    catalog: &Catalog,
    stored: &S,
    params: &[Type],
    labels: &[String],
    others: &Arc<Registry>,
    bind: impl Fn(&Binder, &S) -> SqlResult<()>,
) -> bool {
    let other = context::Context { types: Arc::clone(others), ..context::current() };
    let stays = |s: &str, ty: &Type| {
        if !holds_labels(ty) {
            return true;
        }
        let before = text::decode(s, ty).ok();
        let _guard = context::enter(other.clone());
        before == text::decode(s, ty).ok()
    };
    let mut all_stay = true;
    let holds_one = |s: &str| labels.iter().any(|l| may_hold(s, l));
    let bound = rewrite_constants(catalog, &mut stored.clone(), params, holds_one, bind, |s, types| {
        all_stay &= types.iter().all(|ty| stays(s, ty));
        None
    });
    bound && all_stay
}

/// Whether the text of a value of `ty` can hold enum labels.
fn holds_labels(ty: &Type) -> bool {
    // `d 'a'` is read as the domain, `'a'::d` as its base type.
    matches!(ty.base(), Type::Enum(_) | Type::Array(_) | Type::Composite(_) | Type::Range(_) | Type::Multirange(_))
}

/// Replaces the `reg*` constants of a view's query, written under the current search path, with
/// the OIDs they name, and returns the user objects among them. Postgres stores OIDs: the view
/// keeps meaning the same objects when the search path changes or they are renamed.
pub(crate) fn store_reg_constants(catalog: &Catalog, q: &mut Query) -> SqlResult<Vec<Oid>> {
    let top = Level::new(Scope::default());
    store_constants(catalog, q, &[], |b: &Binder, q: &Query| b.bind_query(q, &Ctx::new(&top)).map(|_| ()), |_, oids| oids)
}

/// [`store_reg_constants`] for a statement of a function body with these parameters. The function has no list
/// of its constants, so types, collations and schemas are stored as [`stored_object`](crate::reg::stored_object).
pub(crate) fn store_body_constants(catalog: &Catalog, s: &mut Statement, params: &[Type]) -> SqlResult<()> {
    store_constants(catalog, s, params, |b: &Binder, s: &Statement| crate::functions::bind_statement(b, s, Purpose::Read), stored_text)
        .map(drop)
}

/// [`store_reg_constants`] for a rule on `table`.
pub(crate) fn store_rule_constants(catalog: &Catalog, table: &TableDef, body: &mut RuleBody) -> SqlResult<Vec<Oid>> {
    store_constants(catalog, body, &[], |b: &Binder, body: &RuleBody| crate::rules::bind_body(b, table, body), |_, oids| oids)
}

/// The text to store for a constant of type `ty` that is `oids`: the OID of a user type, collation or schema is
/// marked. As in PostgreSQL, nothing depends on the objects in an array.
fn stored_text(ty: &Type, oids: String) -> String {
    match (ty, oids.parse()) {
        (Type::Reg(kind), Ok(oid)) if crate::reg::is_marked(*kind) && crate::reg::is_user_object(oid) => crate::reg::stored_object(oid),
        _ => oids,
    }
}

/// `text` makes what is stored of a constant's type and OIDs.
fn store_constants<S: Stored>(
    catalog: &Catalog,
    stored: &mut S,
    params: &[Type],
    bind: impl Fn(&Binder, &S) -> SqlResult<()>,
    text: impl Fn(&Type, String) -> String,
) -> SqlResult<Vec<Oid>> {
    let user = context::search_path().user;
    let mut constants: Vec<Oid> = Vec::new();
    let mut refused = false;
    rewrite_constants(
        catalog,
        stored,
        params,
        |s| crate::reg::names_object(s, catalog, &user),
        bind,
        |s, types| {
            let (first, rest) = types.split_first()?;
            if rest.iter().any(|t| t != first) {
                return None;
            }
            let oids = crate::reg::const_oids(first, s, catalog, &user)?;
            refused |= **first == Type::Reg(RegKind::Role);
            if let Some(oid) = oids.parse().ok().filter(|o| crate::reg::is_user_object(*o) && !constants.contains(o)) {
                constants.push(oid);
            }
            Some(text(first, oids))
        },
    );
    if refused {
        return Err(regrole_constant());
    }
    Ok(constants)
}

/// Roles belong to the whole cluster, so nothing in a database can depend on one.
fn regrole_constant() -> SqlError {
    SqlError::feature_not_supported("constant of the type regrole cannot be used here")
}

/// Whether `stmt` stores expressions with a string that may be a constant to store as an OID, or a `regrole` one.
pub(crate) fn names_reg_objects(stmt: &Statement, catalog: &Catalog) -> bool {
    let stores = crate::usertypes::stores_expressions(stmt) || matches!(stmt, Statement::CreatePolicy(_) | Statement::AlterPolicy(_));
    // The condition of a trigger is not parsed yet.
    let mut found = matches!(stmt, Statement::CreateTrigger(t) if t.when.as_ref().is_some_and(|w| w.contains('\'')));
    if stores {
        let user = context::search_path().user;
        stmt.clone().walk_leaves_mut(&mut |leaf| {
            if let Leaf::String(s) = leaf {
                found = found || names_stored_object(s, catalog, &user);
            }
        });
    }
    found
}

fn names_stored_object(s: &str, catalog: &Catalog, user: &str) -> bool {
    crate::reg::names_user_function(s, catalog)
        || crate::reg::names_user_relation(s, catalog)
        || crate::reg::names_marked_object(s, catalog, user)
}

/// Replaces the `regclass` (the sequence of a `nextval` too), `regproc`, `regprocedure`, `regtype`,
/// `regcollation` and `regnamespace` constants in the
/// definitions made or changed since `before` with the OIDs of the user objects they name, as
/// [`store_reg_constants`] does for a view: they follow an object that is renamed. A `regrole` constant is refused.
pub(crate) fn store_definition_constants(before: &Catalog, txn: &mut Txn) -> SqlResult<()> {
    use stored_exprs::Change;
    let catalog = txn.catalog().clone();
    let made = catalog.definitions_since(before);
    let constants = RegConstants::new(&catalog);
    let mut changes = stored_exprs::changes_of(&made, &catalog, &constants);
    if constants.names_role.get() {
        return Err(regrole_constant());
    }
    // Views and rules have theirs stored with the search path they were made with.
    changes.retain(|c| match c {
        Change::Table(_, def) => def.matview.is_none(),
        Change::View(..) | Change::Rule(_) => false,
        _ => true,
    });
    stored_exprs::store(txn, changes);
    Ok(())
}

pub(crate) struct RegConstants<'a> {
    catalog: &'a Catalog,
    user: String,
    /// Whether one of type `regrole` was found.
    names_role: std::cell::Cell<bool>,
}

impl RegConstants<'_> {
    pub(crate) fn new(catalog: &Catalog) -> RegConstants<'_> {
        RegConstants { catalog, user: context::search_path().user, names_role: std::cell::Cell::new(false) }
    }
}

impl Rewriter for RegConstants<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let is_stored = |s: &str| s.bytes().all(|b| b.is_ascii_digit()) || crate::reg::stored_oid(s).is_some();
        // One of digits only is stored as it is, unless it is of a role.
        let wanted = |s: &str| {
            crate::reg::names_role(s, self.catalog, &self.user) || (!is_stored(s) && names_stored_object(s, self.catalog, &self.user))
        };
        rewrite_constants(self.catalog, stored, &[], wanted, bind, |s, types| {
            let (first, rest) = types.split_first()?;
            self.names_role.set(self.names_role.get() || types.iter().any(|t| **t == Type::Reg(RegKind::Role)));
            let kept = match first.element().unwrap_or(first) {
                Type::Reg(kind) => matches!(kind, RegKind::Class | RegKind::Proc | RegKind::Procedure) || crate::reg::is_marked(*kind),
                _ => false,
            };
            let same = rest.iter().all(|t| t == first);
            let oids = (kept && same && !is_stored(s)).then(|| crate::reg::const_oids(first, s, self.catalog, ""))??;
            Some(stored_text(first, oids))
        });
    }
}

/// Enum labels that got other names, for the constants written with the old ones.
struct Rename<'a> {
    /// The catalog before the rename.
    catalog: &'a Catalog,
    /// The labels, as they were.
    from: &'a [String],
    /// The session's context with the types as they are after the rename.
    renamed: context::Context,
    /// Whether an expression with such a constant does not bind: it is left as it was.
    failed: Cell<bool>,
}

impl Rewriter for Rename<'_> {
    /// Rewrites the constants of `stored` that hold a label.
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        self.rewrite(stored, &[], bind);
    }

    fn body(&self, s: &mut Statement, params: &[Type], bind: impl Fn(&Binder, &Statement) -> SqlResult<()>) {
        self.rewrite(s, params, bind);
    }
}

impl Rename<'_> {
    fn rewrite<S: Stored>(&self, stored: &mut S, params: &[Type], bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let new_text = |s: &str, types: &[&Type]| types.iter().find_map(|ty| self.renamed_text(s, ty));
        let bound = rewrite_constants(self.catalog, stored, params, |s| self.from.iter().any(|label| may_hold(s, label)), bind, new_text);
        self.failed.set(self.failed.get() || !bound);
    }

    /// The text of constant `s` of type `ty` after the rename, when that changes it: what its value
    /// prints as before and after.
    fn renamed_text(&self, s: &str, ty: &Type) -> Option<String> {
        if !holds_labels(ty) {
            return None;
        }
        let value = text::decode(s, ty).ok()?;
        let before = text::encode(&value, ty).ok()?;
        let after = {
            let _guard = context::enter(self.renamed.clone());
            text::encode(&value, ty).ok()?
        };
        (before != after).then_some(after)
    }
}

/// Whether the constant `s` can have `label` in it. In an array or a row, a label that holds quotes or
/// backslashes has more of them, at each level.
fn may_hold(s: &str, label: &str) -> bool {
    let bare = |s: &str| s.replace(['"', '\\'], "");
    s.contains(label) || bare(s).contains(&bare(label))
}

/// Renames label `from` of an enum in the constants of every stored expression. `renamed` is the registry
/// of types after the rename, which the catalog does not have yet.
pub(crate) fn rename_in_expressions(txn: &mut Txn, from: &str, renamed: Arc<Registry>) {
    let changes = renamed_in_expressions(txn.catalog(), &[from.to_owned()], renamed);
    stored_exprs::store(txn, changes);
}

/// The stored expressions of `catalog` with a constant that holds one of the labels `from`, as they are once the
/// types are those of `renamed`.
pub(crate) fn renamed_in_expressions(catalog: &Catalog, from: &[String], renamed: Arc<Registry>) -> Vec<stored_exprs::Change> {
    let renamed = context::Context { types: renamed, ..context::current() };
    stored_exprs::changes(catalog, &Rename { catalog, from, renamed, failed: Cell::new(false) })
}

/// Whether [`renamed_in_expressions`] finds out what each constant in `defs`, some of the definitions of `catalog`, is.
pub(crate) fn knows_constants_of(defs: &Catalog, catalog: &Catalog, from: &[String], renamed: Arc<Registry>) -> bool {
    let renamed = context::Context { types: renamed, ..context::current() };
    let rename = Rename { catalog, from, renamed, failed: Cell::new(false) };
    stored_exprs::changes_of(defs, catalog, &rename);
    !rename.failed.get()
}

/// The enums of `catalog` with a label that a string constant of `stmt` can hold: a prepared statement
/// keeps them, to know its constants by ([`with_labels_of`]).
pub(crate) fn enums_named(catalog: &Catalog, stmt: &Statement) -> Vec<Arc<TypeDef>> {
    let mut enums = catalog.types().filter(|t| matches!(t.kind, TypeDefKind::Enum { .. })).peekable();
    if enums.peek().is_none() {
        return Vec::new();
    }
    let mut constants = Vec::new();
    strings(&mut stmt.clone(), &mut |s| constants.push(s.clone()));
    let named = |t: &&Arc<TypeDef>| {
        let TypeDefKind::Enum { labels } = &t.kind else { return false };
        labels.iter().any(|l| constants.iter().any(|s| may_hold(s, &l.label)))
    };
    if constants.is_empty() { Vec::new() } else { enums.filter(named).cloned().collect() }
}

/// `stmt`, prepared when its `enums` were as they are given, with the labels they have in `catalog`; None when
/// it has no other ones. PostgreSQL's plan holds the values, whatever they are called by now.
pub(crate) fn with_labels_of(
    catalog: &Catalog,
    enums: &[Arc<TypeDef>],
    stmt: &Statement,
    params: &[Type],
    context: context::Context,
) -> Option<Statement> {
    let mut before = catalog.clone();
    let mut from: Vec<String> = Vec::new();
    for old in enums {
        let Some(now) = catalog.type_by_oid(old.oid) else { continue };
        let (TypeDefKind::Enum { labels: had }, TypeDefKind::Enum { labels }) = (&old.kind, &now.kind) else { continue };
        let renamed = |l: &&EnumLabel| labels.iter().any(|n| n.oid == l.oid && n.label != l.label);
        let old_labels: Vec<String> = had.iter().filter(renamed).map(|l| l.label.clone()).collect();
        if !old_labels.is_empty() {
            from.extend(old_labels);
            before.replace_type(&QualName::new(&now.schema, &now.name), TypeDef { kind: old.kind.clone(), ..TypeDef::clone(now) });
        }
    }
    if from.is_empty() {
        return None;
    }
    let none = std::collections::HashSet::new();
    let types = crate::usertypes::registry(&before, &none);
    let renamed = context::Context { types: crate::usertypes::registry(catalog, &none), ..context.clone() };
    let _guard = context::enter(context::Context { types, ..context });
    let mut stmt = stmt.clone();
    let rename = Rename { catalog: &before, from: &from, renamed, failed: Cell::new(false) };
    rename.rewrite(&mut stmt, params, |b, s| crate::functions::bind_statement(b, s, Purpose::Read));
    Some(stmt)
}
