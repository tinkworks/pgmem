//! The `Output` EXPLAIN VERBOSE shows for a node: the columns of a select list, a SET list or
//! RETURNING after the planner's simplifications, printed by ruleutils.
//!
//! As in `plan_filter`, an expression whose planned form is not known here gives `None`.

use super::dml::assigned;
use super::node::{AggCall, Node};
use super::plan_filter::{Params, Planner, analyzer};
use super::print::plan_text;
use pgmem_catalog::{Catalog, ColumnDef, TableDef};
use pgmem_ir as ir;
use pgmem_types::Type;

/// One column of what a node returns.
#[derive(Clone)]
pub(crate) struct Output(Node);

impl Output {
    pub(crate) fn column(c: &ColumnDef) -> Output {
        Output(Node::Var { refname: String::new(), name: c.name.clone(), ty: c.ty.clone(), typmod: c.typmod })
    }

    /// The system column `name`, which finds the row again.
    pub(crate) fn system(name: &str, ty: Type) -> Output {
        Output(Node::Var { refname: String::new(), name: name.to_owned(), ty, typmod: -1 })
    }

    /// The columns of the select or RETURNING list `items` on `table` read as `qualifier`.
    pub(crate) fn list(
        catalog: &Catalog,
        table: &TableDef,
        qualifier: &str,
        items: &[ir::SelectItem],
        params: Params,
    ) -> Option<Vec<Output>> {
        let star: Vec<_> = (0..table.live_columns().count()).map(|col| (0, col)).collect();
        let planner = Planner { catalog, values: params.values };
        let targets = analyzer(catalog, table, qualifier, params).targets(items, &star);
        targets.into_iter().map(|t| planned(&planner, table, t.expr).map(Output)).collect()
    }

    /// The values an UPDATE of `table` read as `qualifier` computes, in the order of the columns.
    pub(crate) fn assigned(
        catalog: &Catalog,
        table: &TableDef,
        qualifier: &str,
        assignments: &[ir::Assignment],
        params: Params,
    ) -> Option<Vec<Output>> {
        let planner = Planner { catalog, values: params.values };
        let mut analyzer = analyzer(catalog, table, qualifier, params);
        let mut out = Vec::new();
        for a in assignments {
            let values = match (a.columns.as_slice(), &a.value) {
                ([_], value) if !a.parenthesized => std::slice::from_ref(value),
                ([_, _, ..], ir::Expr::Row(values)) if values.len() == a.columns.len() => values.as_slice(),
                _ => return None,
            };
            for (target, value) in a.columns.iter().zip(values) {
                // Not a part of a column.
                let [name] = target.as_slice() else { return None };
                let slot = table.column_index(name)?;
                let column = table.columns.get(slot)?;
                let value = assigned(analyzer.expr(value), &column.ty, column.typmod);
                out.push((slot, Output(planned(&planner, table, value)?)));
            }
        }
        out.sort_by_key(|(slot, _)| *slot);
        Some(out.into_iter().map(|(_, o)| o).collect())
    }

    /// Whether it is the column `name` itself.
    pub(crate) fn is_column(&self, name: &str) -> bool {
        matches!(&self.0, Node::Var { name: n, .. } if n == name)
    }

    /// The columns `list` is computed from, each once, in the order they are met (`pull_var_clause`).
    pub(crate) fn columns_of(list: &[Output]) -> Vec<Output> {
        let mut out = Vec::new();
        list.iter().for_each(|o| columns(&o.0, &mut out));
        out
    }

    /// Its text, with the name `scan` for the table, if any. `below`: a node below computed it, which
    /// shows as parentheses (`get_special_variable`).
    pub(crate) fn text(&self, catalog: &Catalog, scan: Option<&str>, below: bool) -> String {
        if below && !matches!(self.0, Node::Var { .. } | Node::Const { .. }) {
            return format!("({})", plan_text(catalog, &self.0, scan, true));
        }
        plan_text(catalog, &self.0, scan, false)
    }
}

/// `n` with its constants folded: a column of any type, an expression `plan_filter` knows, or an
/// aggregate of those.
fn planned(planner: &Planner, table: &TableDef, n: Node) -> Option<Node> {
    let mut known = Vec::new();
    columns(&n, &mut known);
    // A row as a whole, system columns, and the columns of `old` and `new` are not.
    let own = |o: &Output| matches!(&o.0, Node::Var { name, ty, .. } if *ty != Type::Unknown && table.column_index(name).is_some());
    if !known.iter().all(own) {
        return None;
    }
    if matches!(n, Node::Var { .. }) { Some(n) } else { planner.scalar(n) }
}

fn columns(n: &Node, out: &mut Vec<Output>) {
    let mut all = |items: &[Node]| items.iter().for_each(|n| columns(n, out));
    match n {
        Node::Var { name, .. } => {
            if !out.iter().any(|o| o.is_column(name)) {
                out.push(Output(n.clone()));
            }
        }
        Node::Op { left, right, .. } => {
            if let Some(left) = left {
                columns(left, out);
            }
            columns(right, out);
        }
        Node::Distinct { left, right } | Node::ScalarArrayOp { left, right, .. } => {
            columns(left, out);
            columns(right, out);
        }
        Node::Coerce { arg, .. } | Node::Not(arg) | Node::NullTest { arg, .. } | Node::BoolTest { arg, .. } => columns(arg, out),
        Node::Func { args: items, .. } | Node::And(items) | Node::Or(items) | Node::Coalesce { args: items, .. } => all(items),
        Node::Agg(a) => all(&a.args),
        _ => {}
    }
}

/// An aggregate with its arguments folded; `None` for more than plain arguments.
pub(super) fn aggregate(planner: &Planner, a: AggCall) -> Option<Node> {
    let plain = a.user.is_none() && !a.variadic && !a.distinct && a.filter.is_none() && a.over.is_none();
    if !plain || !a.order_by.is_empty() || !a.within_group.is_empty() {
        return None;
    }
    let args = a.args.into_iter().map(|n| if matches!(n, Node::Var { .. }) { Some(n) } else { planner.scalar(n) });
    let args = args.collect::<Option<Vec<_>>>()?;
    Some(Node::Agg(Box::new(AggCall { args, ..a })))
}
