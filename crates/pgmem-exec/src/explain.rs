//! EXPLAIN. pgmem has no planner and no cost model, so it shows a plan only where PostgreSQL's
//! does not depend on costs: a SELECT, UPDATE or DELETE that scans one table, with the
//! partitions PostgreSQL's planner keeps (`partition_prune`) under an `Append`, less those it
//! leaves out when the plan starts (`startup`), the conditions
//! it checks (`deparse::plan_filter`), and the ORDER BY, LIMIT, row locks and ungrouped
//! aggregates above it (`upper`), with ANALYZE the rows of each node (`analyze`), and with VERBOSE what
//! each returns (`verbose`). Anything else
//! (joins, GROUP BY, subqueries, a condition or an order on an indexed column) is a single `Result`
//! node, and the costs and times are placeholders.

mod analyze;
mod startup;
mod upper;
mod verbose;

use crate::bind::{Binder, Ctx, Level, Scope};
use crate::deparse::plan_filter::{Params, Quals};
use crate::deparse::plan_output::Output;
use crate::deparse::quote_ident;
use crate::partition_prune::{self, PruneHint};
use crate::plan::Rel;
use analyze::Actual;
use pgmem_catalog::{Catalog, GeneratedKind, PartitionBound, PartitionKeyPart, Relation, TableDef};
use pgmem_ir::{self as ir, ExplainFormat, Expr, Statement};
use pgmem_types::{SqlResult, Type, Value};
use std::cmp::Ordering;
use std::fmt::Write;
use std::sync::Arc;
use upper::Upper;
use verbose::Outputs;

/// Longest identifier (`NAMEDATALEN - 1`).
const MAX_NAME: usize = 63;

pub(crate) struct Plan {
    node: Node,
    children: Vec<Plan>,
    /// What it did (ANALYZE).
    actual: Option<Actual>,
    /// The columns it returns (VERBOSE).
    output: Vec<String>,
}

/// A table as a plan names it.
struct Named {
    /// With VERBOSE.
    schema: Option<String>,
    table: String,
    alias: String,
}

enum Node {
    Result {
        never: bool,
    },
    /// `disabled`: under `enable_seqscan` off, which PostgreSQL shows when it scans all the same.
    SeqScan {
        table: Arc<TableDef>,
        on: Named,
        filter: Option<String>,
        disabled: bool,
    },
    Append {
        removed: usize,
    },
    Modify {
        op: &'static str,
        on: Named,
        targets: Vec<Named>,
    },
    /// Without GROUP BY.
    Aggregate,
    /// `disabled`: under `enable_sort` off.
    Sort {
        keys: Vec<String>,
        disabled: bool,
    },
    LockRows,
    Limit {
        offset: usize,
        count: Option<usize>,
    },
}

/// The value of an expression of no columns, with its type.
pub(crate) type Run<'a> = &'a dyn Fn(&Expr) -> SqlResult<(Value, Type)>;

/// How EXPLAIN runs: the parameters of the statement, whether it is a generic plan, what
/// evaluates `now()` and the like, `enable_partition_pruning`, `enable_seqscan` and `enable_sort`, and
/// the option VERBOSE.
pub(crate) struct Context<'a> {
    pub types: &'a [Type],
    pub values: &'a [Value],
    pub generic: bool,
    pub run: Run<'a>,
    pub pruning: bool,
    pub seqscan: bool,
    pub sort: bool,
    pub verbose: bool,
}

impl Plan {
    fn leaf(node: Node) -> Plan {
        Plan::over(node, Vec::new())
    }

    fn over(node: Node, children: Vec<Plan>) -> Plan {
        Plan { node, children, actual: None, output: Vec::new() }
    }

    /// The node standing for a plan pgmem does not know.
    pub(crate) fn unknown() -> Plan {
        Plan::leaf(Node::Result { never: false })
    }

    /// The plan of `stmt`, already analyzed; `None` when its shape is not known.
    pub(crate) fn of(catalog: &Catalog, stmt: &Statement, cx: &Context) -> SqlResult<Option<Plan>> {
        match stmt {
            Statement::Query(q) => select(catalog, q, cx),
            Statement::Update(u) if u.with.is_none() && u.from.is_empty() => {
                if u.assignments.iter().any(|a| has_subquery(&a.value)) || items_have_subquery(&u.returning) {
                    return Ok(None);
                }
                modify(catalog, "Update", (&u.table, u.alias.as_deref(), u.only), u.selection.as_ref(), (&u.assignments, &u.returning), cx)
            }
            Statement::Delete(d) if d.with.is_none() && d.using.is_empty() => {
                if items_have_subquery(&d.returning) {
                    return Ok(None);
                }
                modify(catalog, "Delete", (&d.table, d.alias.as_deref(), d.only), d.selection.as_ref(), (&[], &d.returning), cx)
            }
            _ => Ok(None),
        }
    }
}

pub(crate) fn has_subquery(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        found |= matches!(
            x,
            Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
                | Expr::ArraySubquery(_)
                | Expr::AnyAll { right: ir::AnyAllRight::Subquery(_), .. }
        );
    });
    found
}

fn items_have_subquery(items: &[ir::SelectItem]) -> bool {
    items.iter().any(|i| match i {
        ir::SelectItem::Expr { expr, .. } | ir::SelectItem::FieldStar(expr) => has_subquery(expr),
        ir::SelectItem::Wildcard | ir::SelectItem::QualifiedWildcard(_) => false,
    })
}

fn select(catalog: &Catalog, q: &ir::Query, cx: &Context) -> SqlResult<Option<Plan>> {
    let ir::SetExpr::Select(s) = &q.body else { return Ok(None) };
    let grouped = s.distinct != ir::Distinct::All || s.has_group_by() || s.having.is_some();
    let [ir::TableRef::Table { name, alias, only, sample: None }] = s.from.as_slice() else { return Ok(None) };
    if q.with.is_some() || grouped || items_have_subquery(&s.projection) || alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
        return Ok(None);
    }
    let Some(target) = Target::find(catalog, name, alias.as_ref().map(|a| a.name.as_str()), *only) else { return Ok(None) };
    // Window functions and set-returning functions have nodes of their own.
    let binder = Binder::new(catalog, cx.types);
    let top = Level::new(Scope::default());
    let mut rel = &binder.bind_query(q, &Ctx::new(&top))?.rel;
    let mut aggregates = None;
    loop {
        match rel {
            Rel::Project { input, .. }
            | Rel::Filter { input, .. }
            | Rel::Sort { input, .. }
            | Rel::Limit { input, .. }
            | Rel::LockRows { input, .. } => rel = input,
            Rel::Aggregate { input, aggs, .. } => {
                aggregates = Some(aggs.as_slice());
                rel = input;
            }
            Rel::Window { .. } | Rel::ProjectSet { .. } => return Ok(None),
            _ => break,
        }
    }
    let hint = PruneHint::for_from(catalog, &s.from, s.selection.as_ref(), cx.plan_values(), cx.types)
        .into_iter()
        .find(|h| h.is_for(&target.alias));
    let Some(scans) = target.scans(catalog, s.selection.as_ref(), hint.as_ref(), cx)? else { return Ok(None) };
    let Some(upper) = Upper::of(q, s, aggregates, &target, &scans, cx) else { return Ok(None) };
    let outputs = if cx.verbose {
        let Some(outputs) = Outputs::of_select(catalog, q, s, (aggregates.is_some(), &upper.sorted), (&target, &scans), cx) else {
            return Ok(None);
        };
        outputs
    } else {
        Outputs::default()
    };
    let Some(prefixed) = scans.prefixed.or((!cx.verbose).then_some(false)) else { return Ok(None) };
    let output = |below: bool| verbose::texts(catalog, &outputs.top, prefixed.then_some(target.alias.as_str()), below);
    // One partition alone is read under the name of its table.
    let alone = scans.planned <= 1;
    Ok(Some(upper.over(scans.plan(catalog, &target.alias, !alone, &outputs.scan, cx), &output, cx)))
}

fn modify(
    catalog: &Catalog,
    op: &'static str,
    (name, alias, only): (&ir::ObjectName, Option<&str>, bool),
    selection: Option<&Expr>,
    (set, returning): (&[ir::Assignment], &[ir::SelectItem]),
    cx: &Context,
) -> SqlResult<Option<Plan>> {
    let Some(target) = Target::find(catalog, name, alias, only) else { return Ok(None) };
    let (hint, _) = partition_prune::dml_hints(catalog, name, alias, &[], selection, cx.plan_values(), cx.types);
    let Some(mut scans) = target.scans(catalog, selection, hint.as_ref(), cx)? else { return Ok(None) };
    // The columns of RETURNING are named by the first partition of the plan, which takes a number also
    // when it is left out (`ExplainPreScanNode`).
    if !returning.is_empty() && scans.first_removed {
        scans.scans.iter_mut().for_each(|s| s.number += 1);
    }
    // Below a second level PostgreSQL goes on listing some of those as targets.
    if (scans.excluded || scans.planned == 0) && catalog.partitions(target.table.oid).iter().any(|(t, _)| catalog.is_partitioned(t.oid)) {
        return Ok(None);
    }
    let outputs = if cx.verbose {
        let Some(outputs) = Outputs::of_change(catalog, set, returning, (&target, &scans), cx) else { return Ok(None) };
        outputs
    } else {
        Outputs::default()
    };
    let partitioned = catalog.is_partitioned(target.table.oid);
    let targets = if partitioned { scans.scans.iter().map(|s| s.named(&target.alias, true, cx)).collect() } else { Vec::new() };
    let on = Named::of(&target.table, target.alias.clone(), cx);
    let first = (partitioned && scans.planned > 0).then(|| numbered_name(&target.alias, 1));
    let output = verbose::texts(catalog, &outputs.top, first.as_deref(), false);
    let scan = scans.plan(catalog, &target.alias, partitioned, &outputs.scan, cx);
    Ok(Some(Plan { output, ..Plan::over(Node::Modify { op, on, targets }, vec![scan]) }))
}

impl<'a> Context<'a> {
    /// The parameters' values the planner sees: none in a generic plan.
    fn plan_values(&self) -> &'a [Value] {
        if self.generic { &[] } else { self.values }
    }

    fn params(&self) -> Params<'a> {
        Params { types: self.types, values: (!self.generic).then_some(self.values) }
    }
}

/// The table a statement reads or changes.
struct Target {
    table: Arc<TableDef>,
    name: ir::ObjectName,
    alias: String,
    only: bool,
}

/// The scans of a table's partitions (or of the table).
struct Scans {
    scans: Vec<Scan>,
    /// How many the plan has, with those left out when it starts.
    planned: usize,
    /// Whether the first of them is left out when it starts.
    first_removed: bool,
    /// Whether partitions were left out after pruning, or are when the plan starts.
    excluded: bool,
    /// The conditions on the table, and on each table that is read.
    quals: Quals,
    read: Vec<(Arc<TableDef>, Quals)>,
    /// Whether columns are shown with the table's name, as in a plan that names several tables:
    /// partitions count once the planner opened them. `None` when that is not known.
    prefixed: Option<bool>,
}

struct Scan {
    table: Arc<TableDef>,
    /// Its place among those shown, from 1.
    number: usize,
    quals: Quals,
}

impl Scan {
    fn named(&self, alias: &str, numbered: bool, cx: &Context) -> Named {
        Named::of(&self.table, if numbered { numbered_name(alias, self.number) } else { alias.to_owned() }, cx)
    }
}

impl Named {
    fn of(table: &TableDef, alias: String, cx: &Context) -> Named {
        // `get_namespace_name_or_temp`
        let schema = || if table.schema.starts_with("pg_temp_") { "pg_temp".to_owned() } else { table.schema.clone() };
        Named { schema: cx.verbose.then(schema), table: table.name.clone(), alias }
    }
}

/// `set_rtable_names`: `alias_N`, cut to the length of a name.
fn numbered_name(alias: &str, n: usize) -> String {
    let suffix = format!("_{n}");
    let mut end = alias.len().min(MAX_NAME - suffix.len());
    while !alias.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &alias[..end])
}

impl Scans {
    /// No table is left to read.
    fn none(quals: Quals) -> Scans {
        Scans { scans: Vec::new(), planned: 0, first_removed: false, excluded: false, quals, read: Vec::new(), prefixed: Some(false) }
    }

    /// `output`: what each scan returns, with VERBOSE.
    fn plan(self, catalog: &Catalog, alias: &str, numbered: bool, output: &[Output], cx: &Context) -> Plan {
        let removed = self.planned - self.scans.len();
        let prefixed = self.prefixed == Some(true);
        let output = |alias: &str| verbose::texts(catalog, output, prefixed.then_some(alias), false);
        let scan = |s: Scan| {
            let on = s.named(alias, numbered, cx);
            let filter = s.quals.text(catalog, cx.verbose.then_some(on.alias.as_str()));
            Plan { output: output(&on.alias), ..Plan::leaf(Node::SeqScan { on, table: s.table, filter, disabled: !cx.seqscan }) }
        };
        let mut scans: Vec<Plan> = self.scans.into_iter().map(scan).collect();
        match self.planned {
            0 => Plan { output: output(alias), ..Plan::leaf(Node::Result { never: true }) },
            1 if removed == 0 => scans.remove(0),
            _ => Plan::over(Node::Append { removed }, scans),
        }
    }
}

impl Target {
    /// The table `name` stands for; `None` for a view or a system relation, or when row
    /// security or inheritance children add to the scan.
    fn find(catalog: &Catalog, name: &ir::ObjectName, alias: Option<&str>, only: bool) -> Option<Target> {
        let system = |schema: &str| crate::catalog_views::lookup(schema, name.base()).is_some();
        if name.schema().map_or_else(|| system(pgmem_catalog::PG_CATALOG), system) {
            return None;
        }
        let Ok(Some(Relation::Table(table))) = catalog.find_relation(name) else { return None };
        let children = !only && !catalog.is_partitioned(table.oid) && !catalog.inherit_children(table.oid).is_empty();
        if children || catalog.row_security(table.oid).0 {
            return None;
        }
        Some(Target { table, name: name.clone(), alias: alias.unwrap_or(name.base()).to_owned(), only })
    }

    /// The scans that check `selection`; `None` when PostgreSQL's are not known.
    fn scans(&self, catalog: &Catalog, selection: Option<&Expr>, hint: Option<&PruneHint>, cx: &Context) -> SqlResult<Option<Scans>> {
        let root = &self.table;
        let Some(quals) = Quals::new(catalog, root, &self.alias, selection, cx.params()) else { return Ok(None) };
        if !catalog.is_partitioned(root.oid) {
            if matches!(quals, Quals::Never) {
                return Ok(Some(Scans::none(quals)));
            }
            if !sequential(root, &quals) {
                return Ok(None);
            }
            let scan = Scan { table: Arc::clone(root), number: 1, quals: quals.clone() };
            let read = match quals.on(root) {
                Some(own) => vec![(Arc::clone(root), own)],
                None => return Ok(None),
            };
            return Ok(Some(Scans {
                scans: vec![scan],
                planned: 1,
                first_removed: false,
                excluded: false,
                quals,
                read,
                prefixed: Some(false),
            }));
        }
        if self.only || matches!(quals, Quals::Never) {
            return Ok(Some(Scans::none(quals)));
        }
        if cx.pruning && !prunable(catalog, root, &quals) {
            return Ok(None);
        }
        let reached = |values: &[Value]| match hint {
            Some(h) => partition_prune::reachable(catalog, root, h, values, cx.types).map(Some),
            None => Ok(None),
        };
        // Off, the constants are folded all the same (with their errors).
        let kept = reached(cx.plan_values())?.filter(|_| cx.pruning);
        let open = |kept: &Option<Vec<Arc<TableDef>>>, t: &TableDef| kept.as_ref().is_none_or(|k| k.iter().any(|p| p.oid == t.oid));
        let mut planned = Vec::new();
        let mut excluded = false;
        for leaf in ordered_leaves(catalog, root) {
            if !open(&kept, &leaf) {
                continue;
            }
            let Some(own) = quals.on_partition(catalog, &leaf) else { return Ok(None) };
            if matches!(own, Quals::Never) {
                excluded = true;
                continue;
            }
            if !sequential(&leaf, &own) {
                return Ok(None);
            }
            planned.push((leaf, own));
        }
        // A plan leaves partitions out when it starts, by the values of `now()` and the like
        // and by a generic plan's parameters.
        let mut started = None;
        if cx.pruning && planned.len() > 1 && quals.mutable() {
            if quals.array_param() {
                return Ok(None);
            }
            let Some(open) = self.started(catalog, selection, cx)? else { return Ok(None) };
            started = Some(open);
        } else if cx.generic && cx.pruning && planned.len() > 1 && !cx.values.is_empty() {
            if cx.values.iter().any(Value::is_null) {
                return Ok(None);
            }
            if !quals.array_param() {
                started = reached(cx.values)?;
            }
        }
        let scans: Vec<Scan> = planned
            .iter()
            .filter(|(leaf, _)| open(&started, leaf))
            .enumerate()
            .map(|(i, (leaf, own))| Scan { table: Arc::clone(leaf), number: i + 1, quals: own.clone() })
            .collect();
        excluded |= scans.len() < planned.len();
        let first_removed = planned.first().is_some_and(|(leaf, _)| !open(&started, leaf));
        let nested = || catalog.partitions(root.oid).iter().any(|(t, _)| catalog.is_partitioned(t.oid));
        let prefixed = if excluded || !planned.is_empty() { Some(true) } else { (!nested()).then_some(false) };
        Ok(Some(Scans { scans, planned: planned.len(), first_removed, excluded, quals, read: planned, prefixed }))
    }

    /// The slot of the column a reference names.
    fn column(&self, parts: &[String]) -> Option<usize> {
        let name = match parts {
            [name] => name,
            [table, name] if *table == self.alias => name,
            _ => return None,
        };
        self.table.live_columns().find(|(_, c)| c.name == *name).map(|(slot, _)| slot)
    }
}

/// Whether PostgreSQL reads the table from start to end: no index could serve a condition
/// (it chooses between the two by cost), and none is on a virtual column, whose expression
/// takes its place.
fn sequential(table: &TableDef, quals: &Quals) -> bool {
    let Quals::All(list) = quals else { return true };
    let mentioned = |slot: &usize| table.columns.get(*slot).is_some_and(|c| quals.mention(&c.name));
    list.is_empty()
        || !table.indexes.iter().any(|i| !i.exprs.is_empty() || i.predicate.is_some() || i.columns.iter().any(mentioned))
            && !table
                .live_columns()
                .any(|(_, c)| c.generated.is_some() && c.generated_kind == GeneratedKind::Virtual && quals.mention(&c.name))
}

/// Whether `partition_prune` knows what the conditions leave of every level: a key of
/// another type, an expression, or an integer beyond the key's type prunes partitions in
/// PostgreSQL that it keeps, and below a second level it leaves out partitions an OR cannot
/// reach that PostgreSQL's `predicate_refuted_by` does not prove away.
fn prunable(catalog: &Catalog, root: &TableDef, quals: &Quals) -> bool {
    if matches!(quals, Quals::All(list) if list.is_empty()) {
        return true;
    }
    let level = |t: &TableDef| {
        catalog.partition_key(t.oid).is_none_or(|key| {
            key.parts.iter().all(|part| match part {
                PartitionKeyPart::Column(slot) => t.columns.get(*slot).is_some_and(|c| {
                    let known = matches!(
                        c.ty,
                        Type::Int2
                            | Type::Int4
                            | Type::Int8
                            | Type::Numeric
                            | Type::Text
                            | Type::Varchar
                            | Type::Date
                            | Type::Timestamp
                            | Type::Timestamptz
                    );
                    known && c.collation.is_none() && quals.fit(&c.name, &c.ty) || !quals.mention(&c.name)
                }),
                PartitionKeyPart::Expr(_) => false,
            })
        })
    };
    let nested = || catalog.partitions(root.oid).iter().any(|(t, _)| catalog.is_partitioned(t.oid));
    level(root) && catalog.partition_descendants(root.oid).iter().all(|t| level(t)) && !(quals.alternatives() && nested())
}

/// The leaves below `parent`, each level in the order of its bounds (`PartitionDesc`), the
/// default partition last.
fn ordered_leaves(catalog: &Catalog, parent: &TableDef) -> Vec<Arc<TableDef>> {
    let mut parts = catalog.partitions(parent.oid);
    let binder = crate::bind::Binder::new(catalog, &[]);
    // (The key was bound when the table was created.)
    let order = catalog.partition_key(parent.oid).and_then(|k| crate::partition::KeyOrder::of(&binder, parent, k).ok());
    if let Some(order) = order {
        parts.sort_by(|(_, a), (_, b)| bound_order(&order, &a.bound, &b.bound));
    }
    let mut out = Vec::new();
    for (t, _) in parts {
        if catalog.is_partitioned(t.oid) {
            out.extend(ordered_leaves(catalog, &t));
        } else {
            out.push(t);
        }
    }
    out
}

fn bound_order(order: &crate::partition::KeyOrder, a: &PartitionBound, b: &PartitionBound) -> Ordering {
    use PartitionBound as B;
    let compare = |a: &Value, b: &Value| pgmem_types::compare_values(&order.value(0, a), &order.value(0, b)).unwrap_or(Ordering::Equal);
    match (a, b) {
        (B::Default, B::Default) => Ordering::Equal,
        (B::Default, _) => Ordering::Greater,
        (_, B::Default) => Ordering::Less,
        (B::Range { from: a, .. }, B::Range { from: b, .. }) => order.cmp_bounds(a, b),
        (B::Hash { modulus: m, remainder: r }, B::Hash { modulus: n, remainder: s }) => (m, r).cmp(&(n, s)),
        (B::List(a), B::List(b)) => {
            // By the lowest value; the partition of NULL alone after them.
            let lowest = |items: &[Value]| items.iter().filter(|v| !v.is_null()).cloned().min_by(|a, b| compare(a, b));
            match (lowest(a), lowest(b)) {
                (Some(a), Some(b)) => compare(&a, &b),
                (a, b) => b.is_some().cmp(&a.is_some()),
            }
        }
        _ => Ordering::Equal,
    }
}

// ---- output --------------------------------------------------------------------------------

/// The options that change what each node shows.
#[derive(Clone, Copy)]
pub(crate) struct Show {
    pub costs: bool,
    pub timing: bool,
    pub summary: bool,
    pub analyze: bool,
}

impl Plan {
    /// The rows of EXPLAIN's result.
    pub(crate) fn render(&self, format: ExplainFormat, show: Show) -> Vec<String> {
        match format {
            ExplainFormat::Text => {
                let mut lines = Vec::new();
                self.text(0, show, &mut lines);
                if show.summary {
                    lines.push("Planning Time: 0.000 ms".to_owned());
                    if show.analyze {
                        lines.push("Execution Time: 0.000 ms".to_owned());
                    }
                }
                lines
            }
            ExplainFormat::Json => {
                let mut out = "[\n  {\n".to_owned();
                json(&self.query(show), 4, &mut out);
                out.push_str("\n  }\n]");
                vec![out]
            }
            ExplainFormat::Yaml => {
                let mut out = "- ".to_owned();
                yaml(&self.query(show), 2, true, &mut out);
                vec![out]
            }
            ExplainFormat::Xml => {
                let mut out = "<explain xmlns=\"http://www.postgresql.org/2009/explain\">\n  <Query>\n".to_owned();
                xml(&self.query(show), 4, &mut out);
                out.push_str("  </Query>\n</explain>");
                vec![out]
            }
        }
    }

    /// The properties of the statement for the structured formats.
    fn query(&self, show: Show) -> Properties {
        let mut out = vec![("Plan", Property::Group(self.properties(None, show)))];
        let time = || Property::Word("0.000".to_owned());
        if show.summary {
            out.push(("Planning Time", time()));
        }
        if show.analyze {
            out.push(("Triggers", Property::Groups("Trigger", Vec::new())));
        }
        if show.summary && show.analyze {
            out.push(("Execution Time", time()));
        }
        out
    }

    fn text(&self, depth: usize, show: Show, lines: &mut Vec<String>) {
        let mut head = if depth == 0 { String::new() } else { format!("{}->  ", " ".repeat(6 * depth - 4)) };
        let detail = " ".repeat(6 * depth + 2);
        let mut details = Vec::new();
        let output = (!self.output.is_empty()).then(|| format!("Output: {}", self.output.join(", ")));
        match &self.node {
            Node::Result { never } => {
                head.push_str("Result");
                details.extend(output);
                if *never {
                    details.push("One-Time Filter: false".to_owned());
                }
            }
            Node::SeqScan { on, filter, disabled, .. } => {
                let _ = write!(head, "Seq Scan on {on}");
                if *disabled {
                    details.push("Disabled: true".to_owned());
                }
                details.extend(output);
                details.extend(filter.iter().map(|f| format!("Filter: {f}")));
            }
            Node::Append { removed } => {
                head.push_str("Append");
                if *removed > 0 {
                    details.push(format!("Subplans Removed: {removed}"));
                }
            }
            Node::Modify { op, on, targets } => {
                let _ = write!(head, "{op} on {on}");
                details.extend(output);
                details.extend(targets.iter().map(|t| format!("{op} on {t}")));
            }
            Node::Aggregate => {
                head.push_str("Aggregate");
                details.extend(output);
            }
            Node::Sort { keys, disabled } => {
                head.push_str("Sort");
                if *disabled {
                    details.push("Disabled: true".to_owned());
                }
                details.extend(output);
                details.push(format!("Sort Key: {}", keys.join(", ")));
            }
            Node::LockRows => {
                head.push_str("LockRows");
                details.extend(output);
            }
            Node::Limit { .. } => {
                head.push_str("Limit");
                details.extend(output);
            }
        }
        if show.costs {
            head.push_str("  (cost=0.00..0.01 rows=1 width=0)");
        }
        match self.actual {
            Some(Actual { executed: true, rows, removed }) => {
                let time = if show.timing { "time=0.000..0.000 " } else { "" };
                let _ = write!(head, " (actual {time}rows={rows}.00 loops=1)");
                if removed > 0 {
                    details.push(format!("Rows Removed by Filter: {removed}"));
                }
            }
            Some(_) => head.push_str(" (never executed)"),
            None => {}
        }
        lines.push(head);
        lines.extend(details.into_iter().map(|d| format!("{detail}{d}")));
        for c in &self.children {
            c.text(depth + 1, show, lines);
        }
    }

    /// The node's properties for the structured formats, in PostgreSQL's order.
    fn properties(&self, relationship: Option<&str>, show: Show) -> Vec<(&'static str, Property)> {
        use Property::{Groups, Items, Text, Word};
        let word = |s: &str| Word(s.to_owned());
        let text = |s: &str| Text(s.to_owned());
        let kind = match &self.node {
            Node::Result { .. } => "Result",
            Node::SeqScan { .. } => "Seq Scan",
            Node::Append { .. } => "Append",
            Node::Modify { .. } => "ModifyTable",
            Node::Aggregate => "Aggregate",
            Node::Sort { .. } => "Sort",
            Node::LockRows => "LockRows",
            Node::Limit { .. } => "Limit",
        };
        let mut out = vec![("Node Type", text(kind))];
        if let Node::Modify { op, .. } = &self.node {
            out.push(("Operation", text(op)));
        }
        if matches!(self.node, Node::Aggregate) {
            out.extend([("Strategy", text("Plain")), ("Partial Mode", text("Simple"))]);
        }
        out.extend(relationship.map(|r| ("Parent Relationship", text(r))));
        out.extend([("Parallel Aware", word("false")), ("Async Capable", word("false"))]);
        let named = |n: &Named| {
            let schema = n.schema.as_deref().map(|s| ("Schema", text(s)));
            [Some(("Relation Name", text(&n.table))), schema, Some(("Alias", text(&n.alias)))].into_iter().flatten()
        };
        if let Node::SeqScan { on, .. } | Node::Modify { on, .. } = &self.node {
            out.extend(named(on));
        }
        if show.costs {
            out.extend([("Startup Cost", word("0.00")), ("Total Cost", word("0.01")), ("Plan Rows", word("1")), ("Plan Width", word("0"))]);
        }
        if let Some(a) = self.actual {
            if show.timing {
                out.extend([("Actual Startup Time", word("0.000")), ("Actual Total Time", word("0.000"))]);
            }
            let (rows, loops) = if a.executed { (format!("{}.00", a.rows), "1") } else { ("0".to_owned(), "0") };
            out.extend([("Actual Rows", Word(rows)), ("Actual Loops", word(loops))]);
        }
        let disabled = matches!(self.node, Node::SeqScan { disabled: true, .. } | Node::Sort { disabled: true, .. });
        out.push(("Disabled", word(if disabled { "true" } else { "false" })));
        if !self.output.is_empty() {
            out.push(("Output", Items(self.output.clone())));
        }
        let member = match &self.node {
            Node::Append { .. } => "Member",
            _ => "Outer",
        };
        match &self.node {
            Node::Result { never: true } => out.push(("One-Time Filter", text("false"))),
            Node::Result { never: false } | Node::Aggregate | Node::LockRows | Node::Limit { .. } => {}
            Node::Sort { keys, .. } => out.push(("Sort Key", Items(keys.clone()))),
            Node::SeqScan { filter, .. } => {
                let removed = self.actual.map(|a| ("Rows Removed by Filter", Word(a.removed.to_string())));
                out.extend(filter.iter().flat_map(|f| [Some(("Filter", text(f))), removed.clone()]).flatten());
            }
            Node::Append { removed } => out.push(("Subplans Removed", Word(removed.to_string()))),
            Node::Modify { targets, .. } if targets.is_empty() => {}
            Node::Modify { targets, .. } => {
                out.push(("Target Tables", Groups("Target Table", targets.iter().map(|t| named(t).collect()).collect())));
            }
        }
        if !self.children.is_empty() || matches!(self.node, Node::Append { .. }) {
            out.push(("Plans", Groups("Plan", self.children.iter().map(|c| c.properties(Some(member), show)).collect())));
        }
        out
    }
}

impl std::fmt::Display for Named {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(schema) = &self.schema {
            write!(f, "{}.", quote_ident(schema))?;
        }
        f.write_str(&quote_ident(&self.table))?;
        if self.alias != self.table {
            write!(f, " {}", quote_ident(&self.alias))?;
        }
        Ok(())
    }
}

type Properties = Vec<(&'static str, Property)>;

#[derive(Clone)]
enum Property {
    /// A string, quoted.
    Text(String),
    /// A number or boolean.
    Word(String),
    /// The properties of one.
    Group(Properties),
    /// A list of strings.
    Items(Vec<String>),
    /// A list of groups, and the XML element of each.
    Groups(&'static str, Vec<Properties>),
}

/// `escape_json`.
fn quoted(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json(properties: &Properties, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (i, (label, p)) in properties.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        let _ = write!(out, "{pad}\"{label}\": ");
        match p {
            Property::Text(s) => out.push_str(&quoted(s)),
            Property::Word(s) => out.push_str(s),
            Property::Group(g) => {
                out.push_str("{\n");
                json(g, indent + 2, out);
                let _ = write!(out, "\n{pad}}}");
            }
            Property::Items(items) => {
                let _ = write!(out, "[{}]", items.iter().map(|s| quoted(s)).collect::<Vec<_>>().join(", "));
            }
            Property::Groups(_, groups) => {
                out.push('[');
                for (i, g) in groups.iter().enumerate() {
                    let _ = write!(out, "{}\n{pad}  {{\n", if i > 0 { "," } else { "" });
                    json(g, indent + 4, out);
                    let _ = write!(out, "\n{pad}  }}");
                }
                let _ = write!(out, "\n{pad}]");
            }
        }
    }
}

/// `inline`: the first property follows the `- ` of its list.
fn yaml(properties: &Properties, indent: usize, inline: bool, out: &mut String) {
    let pad = " ".repeat(indent);
    for (i, (label, p)) in properties.iter().enumerate() {
        if i > 0 || !inline {
            let _ = write!(out, "\n{pad}");
        }
        let _ = write!(out, "{label}: ");
        match p {
            Property::Text(s) => out.push_str(&quoted(s)),
            Property::Word(s) => out.push_str(s),
            Property::Group(g) => yaml(g, indent + 2, false, out),
            Property::Items(items) => {
                for s in items {
                    let _ = write!(out, "\n{pad}  - {}", quoted(s));
                }
            }
            Property::Groups(_, groups) => {
                for g in groups {
                    let _ = write!(out, "\n{pad}  - ");
                    yaml(g, indent + 4, true, out);
                }
            }
        }
    }
}

/// `escape_xml`.
fn escaped(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\r', "&#x0d;")
}

fn xml(properties: &Properties, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (label, p) in properties {
        let tag = label.replace(' ', "-");
        match p {
            Property::Text(s) | Property::Word(s) => {
                let _ = writeln!(out, "{pad}<{tag}>{}</{tag}>", escaped(s));
            }
            Property::Group(g) => {
                let _ = writeln!(out, "{pad}<{tag}>");
                xml(g, indent + 2, out);
                let _ = writeln!(out, "{pad}</{tag}>");
            }
            Property::Items(items) => {
                let _ = writeln!(out, "{pad}<{tag}>");
                for s in items {
                    let _ = writeln!(out, "{pad}  <Item>{}</Item>", escaped(s));
                }
                let _ = writeln!(out, "{pad}</{tag}>");
            }
            Property::Groups(element, groups) => {
                let element = element.replace(' ', "-");
                let _ = writeln!(out, "{pad}<{tag}>");
                for g in groups {
                    let _ = writeln!(out, "{pad}  <{element}>");
                    xml(g, indent + 4, out);
                    let _ = writeln!(out, "{pad}  </{element}>");
                }
                let _ = writeln!(out, "{pad}</{tag}>");
            }
        }
    }
}
