//! What depends on a user-defined function that goes with a type it uses, when the type goes with a schema, role or
//! extension: what keeps the drop from taking the function, and what goes along with CASCADE. A `DROP`
//! of the function or type itself follows `pg_depend` instead (`catalog_views::Dependencies`).

use crate::catalog_views::attrdef_oid;
use crate::column_drop::{self, Column, Node};
use crate::eval::StatementState;
use crate::fielddeps::{self, FieldUser};
use crate::session::SessionEnv;
use crate::typeddl::{Dependent, Visit};
use pgmem_catalog::{Catalog, FunctionDef, Oid, QualName, SubtypeDiff, TypeDef, TypeDefKind};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::sync::Arc;

/// What a drop reports or takes otherwise, so that no function's dependents repeat it.
#[derive(Default)]
pub(crate) struct Known {
    /// OIDs and column numbers.
    pub objects: Vec<(Oid, i32)>,
    pub columns: Vec<Column>,
    pub tables: Vec<Oid>,
    /// The relations, types and functions (`functions::dropped_name`) that go anyway, and the views listed so far.
    pub dropping: Vec<QualName>,
    /// The policies, rules and triggers listed so far, as messages name them.
    pub labels: Vec<String>,
}

impl Known {
    fn has(&self, cat: &Catalog, user: &FieldUser) -> bool {
        self.objects.contains(&user.object(cat))
            || user.table(cat).is_some_and(|t| self.tables.contains(&t))
            || user.container(cat).is_some_and(|c| self.dropping.contains(&c))
            || matches!(user, FieldUser::Statistics { name, .. } if self.dropping.contains(name))
    }

    /// Whether `user` goes silently with a column.
    fn goes_with_column(&self, cat: &Catalog, user: &FieldUser) -> bool {
        match user {
            FieldUser::Object(Node::Default(column)) => self.columns.contains(column),
            user => self.columns.iter().any(|c| user.goes_with(cat, *c)),
        }
    }

    /// Adds a table that goes, with its partitions.
    pub(crate) fn add_table(&mut self, cat: &Catalog, oid: Oid) {
        self.tables.push(oid);
        self.tables.extend(cat.partition_descendants(oid).iter().map(|p| p.oid));
    }

    /// Whether DETAIL `line` is about a policy, rule or trigger that is listed already.
    pub(crate) fn repeats(&self, line: &str) -> bool {
        self.labels.iter().any(|l| line.strip_prefix(l.as_str()).is_some_and(|rest| rest.starts_with(" depends on ")))
    }
}

enum Part {
    User(FieldUser),
    /// A function that calls it, or an aggregate over it.
    Function(Oid),
    /// A range type whose `subtype_diff` it is, or a domain with a default calling it.
    Type(Arc<TypeDef>),
    /// A cast or an event trigger, which `drop_function` removes.
    WithFunction,
}

struct Found {
    part: Part,
    label: String,
    /// DETAIL lines: its own and those of what depends on it, but for functions, whose dependents
    /// are found on their own.
    lines: Vec<String>,
}

/// The dependents of one or more functions, each after what depends on it.
#[derive(Default)]
pub(crate) struct FunctionDependents {
    found: Vec<Found>,
    dropping: Vec<QualName>,
}

impl FunctionDependents {
    /// Those not in `known`, which gets them.
    pub(crate) fn of_known(cat: &Catalog, f: &FunctionDef, known: &mut Known) -> FunctionDependents {
        let mut out = FunctionDependents { found: Vec::new(), dropping: known.dropping.clone() };
        known.objects.push((f.oid, 0));
        out.collect(cat, f, known);
        out
    }

    /// Adds the dependents of `f`, the newest first (`findDependentObjects`).
    fn collect(&mut self, cat: &Catalog, f: &FunctionDef, known: &mut Known) {
        let on = format!("function {}", crate::functions::qualified_signature(cat, f));
        let mut direct = direct_dependents(cat, f, known);
        direct.sort_by_key(|(order, ..)| *order);
        for (_, part, label) in direct.into_iter().rev() {
            // Something newer that depends on the function too can have listed it.
            let object = match &part {
                Part::User(user) if known.has(cat, user) => continue,
                Part::User(user) => user.object(cat),
                Part::Function(oid) => (*oid, 0),
                Part::Type(t) => (t.oid, 0),
                Part::WithFunction => (0, 0),
            };
            if known.objects.contains(&object) {
                continue;
            }
            if object.0 != 0 {
                known.objects.push(object);
            }
            let mut lines = vec![format!("{label} depends on {on}")];
            match &part {
                Part::User(user) => lines.extend(lines_below(cat, user, known)),
                Part::Function(oid) => {
                    if let Some(caller) = cat.function_by_oid(*oid) {
                        let _visit = Visit::new(*oid);
                        self.collect(cat, caller, known);
                    }
                }
                Part::Type(t) => crate::typeddl::dependent_lines(cat, t.oid, &t.as_type().name(), &known.dropping, &mut lines),
                Part::WithFunction => {}
            }
            if matches!(part, Part::User(FieldUser::Object(Node::Policy(_) | Node::Rule(_) | Node::Trigger(_)))) {
                known.labels.push(label.clone());
            }
            self.found.push(Found { part, label, lines });
        }
    }

    /// The DETAIL lines (`default value for column c of table t depends on function f()`).
    pub(crate) fn into_lines(self) -> Vec<String> {
        self.found.into_iter().rev().flat_map(|f| f.lines).collect()
    }

    /// DROP ... CASCADE: drops them, but for casts and event triggers, which are removed with the
    /// function. Returns what went, for the notice.
    pub(crate) fn drop(self, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<Vec<String>> {
        let mut groups = Vec::new();
        for Found { part, label, .. } in self.found {
            let mut dropped = Vec::new();
            match part {
                // Something that went before can have taken it along.
                Part::User(user) if !user.exists(txn.catalog()) => {}
                Part::User(FieldUser::Object(Node::Trigger(oid))) => {
                    dropped.push(label);
                    txn.catalog_mut().drop_trigger(oid);
                    crate::triggers::drop_clones_of(txn, oid);
                }
                Part::User(user) => dropped.extend(fielddeps::drop_user(txn, user, &self.dropping, env, state)?),
                Part::Function(oid) => {
                    dropped.push(label);
                    txn.catalog_mut().drop_comments(oid);
                    txn.catalog_mut().drop_function(oid);
                }
                Part::Type(t) => {
                    if txn.catalog().type_by_oid(t.oid).is_some() {
                        dropped.push(label);
                        crate::typeddl::drop_one(txn, &t, true, &self.dropping, &mut dropped, env, state)?;
                    }
                }
                Part::WithFunction => dropped.push(label),
            }
            groups.push(dropped);
        }
        Ok(groups.into_iter().rev().flatten().collect())
    }
}

/// The DETAIL lines for what depends on `user`, a dependent of a function.
fn lines_below(cat: &Catalog, user: &FieldUser, known: &mut Known) -> Vec<String> {
    match user {
        FieldUser::Object(node @ (Node::View(_) | Node::MatView(_))) => {
            let mut listed = Vec::new();
            // The first line is the view's own.
            let mut lines = column_drop::object_lines(cat, *node, "", &known.dropping, &mut listed);
            known.dropping.extend(column_drop::views(cat, &listed));
            known.objects.extend(listed.iter().map(|n| (n.order().0, 0)));
            lines.drain(..lines.len().min(1));
            lines.retain(|l| !known.repeats(l));
            lines
        }
        FieldUser::Generated { table_oid, column, .. } => {
            let (mut lines, views) = column_drop::lines(cat, *table_oid, column, &known.columns, &known.dropping);
            known.dropping.extend(views);
            lines.retain(|l| !known.repeats(l));
            lines
        }
        FieldUser::Partitioned { oid, .. } => crate::readers::user_lines(cat, *oid, &known.dropping),
        _ => Vec::new(),
    }
}

/// What uses `f` itself, without what goes with something in `known`, each with its place in
/// creation order and its description.
fn direct_dependents(cat: &Catalog, f: &FunctionDef, known: &mut Known) -> Vec<((Oid, usize), Part, String)> {
    let fielddeps::Users { mut users, domains, functions } = fielddeps::callers(cat, f);
    // Those of the kinds that record the functions they call, or run one.
    users.retain(|u| !matches!(u, FieldUser::Object(Node::Policy(_) | Node::Rule(_) | Node::Trigger(_))));
    let constant = cat.views().filter(|v| v.constants.contains(&f.oid)).map(|v| FieldUser::Object(Node::View(v.oid)));
    users.extend(constant);
    users.extend(cat.policies_calling(f.oid).iter().map(|p| FieldUser::Object(Node::Policy(p.oid))));
    users.extend(cat.rules_calling(f.oid).iter().map(|r| FieldUser::Object(Node::Rule(r.oid))));
    // A partition's clone goes with the trigger it was cloned from.
    let runs = |t: &pgmem_catalog::TriggerDef| t.function == f.oid || crate::catalog_views::trigger_when_users(cat, t).0.contains(&f.oid);
    users.extend(cat.triggers().filter(|t| t.parent == 0 && runs(t)).map(|t| FieldUser::Object(Node::Trigger(t.oid))));
    let with_domain = |u: &FieldUser| matches!(u, FieldUser::DomainCheck { domain, .. } if domains.iter().any(|d| d.schema == domain.schema && d.name == domain.name));
    users.retain(|u| !known.has(cat, u) && !with_domain(u) && !Visit::has_user(cat, u));
    for user in &users {
        match user {
            FieldUser::Generated { table_oid, column, .. } => {
                known.columns.extend(cat.table_by_oid(*table_oid).and_then(|t| t.column_index(column)).map(|slot| (*table_oid, slot)));
            }
            FieldUser::Partitioned { oid, .. } => known.add_table(cat, *oid),
            _ => {}
        }
    }
    users.retain(|u| !known.goes_with_column(cat, u) && u.table(cat).is_none_or(|t| !known.tables.contains(&t)));

    let mut out = Vec::new();
    for user in users {
        let order = match &user {
            FieldUser::Object(node) => node.order(),
            FieldUser::Generated { table_oid, .. } => (*table_oid, usize::try_from(user.object(cat).1).unwrap_or_default()),
            user => (user.order(), 0),
        };
        let label = if let FieldUser::Object(node) = &user { node.describe(cat) } else { user.describe(cat) };
        out.push((order, Part::User(user), label));
    }
    let callers = functions.into_iter().chain(crate::body_moves::calling(cat, f));
    for g in callers.chain(crate::aggregates::using(cat, f.oid).map(|g| g.oid)).filter_map(|oid| cat.function_by_oid(oid)) {
        if !Visit::has(g.oid) && !known.dropping.contains(&crate::functions::dropped_name(g)) {
            out.push(((g.oid, 0), Part::Function(g.oid), format!("function {}", crate::functions::qualified_signature(cat, g))));
        }
    }
    for c in cat.casts().filter(|c| c.function == Some(f.oid) && !known.objects.contains(&(c.oid, 0))) {
        out.push(((c.oid, 0), Part::WithFunction, crate::usercast::describe(cat, c)));
    }
    for t in cat.event_triggers().filter(|t| t.function == f.oid) {
        out.push(((t.oid, 0), Part::WithFunction, crate::event_triggers::describe(t)));
    }
    let uses = |t: &TypeDef| matches!(&t.kind, TypeDefKind::Range { subdiff: Some(SubtypeDiff::User(o)), .. } if *o == f.oid);
    for t in domains.iter().chain(cat.types().filter(|t| uses(t))) {
        if !Visit::has(t.oid) && !known.dropping.contains(&QualName::new(&t.schema, &t.name)) {
            out.push(((t.oid, 0), Part::Type(Arc::clone(t)), format!("type {}", t.as_type().name())));
        }
    }
    out
}

/// What uses `f`, a constructor of a range type, and goes with the type, in creation order. What is in
/// `known`, which gets them, or goes with that is left out.
pub(crate) fn type_dependents(cat: &Catalog, f: &FunctionDef, known: &mut Known) -> Vec<Dependent> {
    let mut direct = direct_dependents(cat, f, known);
    direct.sort_by_key(|(order, ..)| *order);
    let mut users: Vec<Dependent> = direct.into_iter().filter_map(|(_, part, label)| type_dependent(cat, part, label)).collect();
    users.retain(|d| d.object(cat).is_none_or(|o| !known.objects.contains(&o)));
    known.objects.extend(users.iter().filter_map(|d| d.object(cat)));
    users
}

fn type_dependent(cat: &Catalog, part: Part, label: String) -> Option<Dependent> {
    let relation = |oid: Oid| cat.relation_by_oid(oid).map(|r| QualName::new(r.schema(), r.name()));
    Some(match part {
        Part::User(user) => match user {
            FieldUser::Object(Node::Default((table_oid, slot))) => {
                let table = cat.table_by_oid(table_oid)?;
                Dependent::Default { table: table.qualified(), table_oid, slot, column: table.columns.get(slot)?.name.clone() }
            }
            FieldUser::Object(node @ (Node::View(oid) | Node::MatView(oid))) => Dependent::View { name: relation(oid)?, node },
            FieldUser::Object(Node::Rule(oid)) => Dependent::Rule { relation: relation(cat.rule_by_oid(oid)?.table)?, oid, label },
            FieldUser::Object(Node::Trigger(oid)) => {
                Dependent::Trigger { relation: relation(cat.triggers().find(|t| t.oid == oid)?.table)?, oid, label }
            }
            FieldUser::Generated { table, column, table_oid } => {
                Dependent::Column { slot: cat.table_by_oid(table_oid)?.column_index(&column)?, table, table_oid, column }
            }
            FieldUser::Partitioned { table, oid } => Dependent::Table { name: table, oid },
            user => Dependent::Expression { relation: user.owner(cat)?, user, label },
        },
        Part::Function(oid) => Dependent::Function { name: crate::functions::dropped_name(cat.function_by_oid(oid)?), oid, label },
        Part::Type(t) => Dependent::Type { name: QualName::new(&t.schema, &t.name), oid: t.oid },
        // The cast of a range type to its multirange type goes with the types.
        Part::WithFunction => return None,
    })
}

/// The `pg_attrdef` row of the default of `column`, as [`Known::objects`] has it.
pub(crate) fn default_object((table, slot): Column) -> (Oid, i32) {
    (attrdef_oid(table, slot + 1), 0)
}
