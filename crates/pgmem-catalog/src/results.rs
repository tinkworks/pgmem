//! Which results of an expression or query may be a constant without a type of its own: a string or a
//! `ROW`. It gets the type of what stands next to it (`COALESCE(x, '(1,2)')`), and no name says which.
//! Constants that are only compared, and those with a cast, are none of these.

use pgmem_ir::{Expr, FunctionCall, JoinConstraint, Literal, Query, Select, SelectItem, SetExpr, Statement, TableAlias, TableRef, With};

/// An output column: its name, if it has one that is known here, and whether it may be such a constant.
#[derive(Clone)]
struct Out {
    name: Option<String>,
    constant: bool,
    /// One of those of a `*`, which stands for others too.
    star: bool,
}

/// The output columns of a query, or of what a FROM clause lists.
#[derive(Clone, Default)]
struct Outs(Vec<Out>);

/// The columns of the WITH queries and FROM lists in scope.
#[derive(Clone, Default)]
struct Scope {
    ctes: Vec<(String, Outs)>,
    from: Vec<Source>,
}

/// What a FROM clause lists under one name.
#[derive(Clone)]
struct Source {
    name: Option<String>,
    outs: Outs,
}

/// Whether the expression, outside of a query, may be one.
pub(crate) fn is_constant(e: &Expr) -> bool {
    constant(e, &Scope::default())
}

/// Whether each of the query's `n` output columns may be one.
pub(crate) fn constant_columns(q: &Query, n: usize) -> Vec<bool> {
    let Outs(outs) = query(q, &Scope::default());
    // Those before the first `*` and after the last have a known place.
    let before = outs.iter().take_while(|o| !o.star).count();
    let after = outs.iter().rev().take_while(|o| !o.star).count();
    let known = |outs: &[Out]| outs.iter().map(|o| o.constant).collect::<Vec<_>>();
    if before == outs.len() && before == n {
        return known(&outs);
    }
    if before == outs.len() || before + after > n {
        return vec![outs.iter().any(|o| o.constant); n];
    }
    let (first, rest) = outs.split_at(before);
    let (stars, last) = rest.split_at(rest.len() - after);
    [known(first), vec![stars.iter().any(|o| o.constant); n - before - after], known(last)].concat()
}

/// Whether a result of the statement may be one.
pub(crate) fn statement_has_constant(s: &Statement) -> bool {
    statement(s, &Scope::default()).any()
}

impl Out {
    fn new(name: Option<String>, constant: bool) -> Out {
        Out { name, constant, star: false }
    }
}

impl Outs {
    /// A column that may be any number of them.
    fn unknown(constant: bool) -> Outs {
        Outs(vec![Out { name: None, constant, star: true }])
    }

    fn any(&self) -> bool {
        self.0.iter().any(|o| o.constant)
    }

    /// Whether a column of this name may be one.
    fn named(&self, name: &str) -> bool {
        self.0.iter().any(|o| o.constant && o.name.as_deref().is_none_or(|n| n == name))
    }

    fn has_star(&self) -> bool {
        self.0.iter().any(|o| o.star)
    }

    /// With the names of a column list. After a `*` it is not known which column gets which.
    fn renamed(mut self, names: &[String]) -> Outs {
        if self.has_star() && !names.is_empty() {
            self.0.iter_mut().for_each(|o| o.name = None);
        } else {
            self.0.iter_mut().zip(names).for_each(|(o, n)| o.name = Some(n.clone()));
        }
        self
    }

    /// The columns of a set operation, by position.
    fn or(self, other: Outs) -> Outs {
        if self.has_star() || other.has_star() || self.0.len() != other.0.len() {
            return Outs::unknown(self.any() || other.any());
        }
        // The names are those of the left side.
        Outs(self.0.into_iter().zip(other.0).map(|(a, b)| Out::new(a.name, a.constant || b.constant)).collect())
    }
}

fn query(q: &Query, outer: &Scope) -> Outs {
    let mut scope = outer.clone();
    if let Some(with) = &q.with {
        add_ctes(with, &mut scope);
    }
    set_expr(&q.body, &scope)
}

fn add_ctes(with: &With, scope: &mut Scope) {
    for cte in &with.ctes {
        // A recursive query passes on what it starts with: its own columns are looked at once more with
        // those of the first look in scope.
        let mut outs = query(&cte.query, scope).renamed(&cte.columns);
        if with.recursive {
            for _ in 0..=outs.0.len() {
                let mut again = scope.clone();
                again.ctes.push((cte.name.clone(), outs));
                outs = query(&cte.query, &again).renamed(&cte.columns);
            }
        }
        scope.ctes.push((cte.name.clone(), outs));
    }
}

fn set_expr(e: &SetExpr, scope: &Scope) -> Outs {
    match e {
        SetExpr::Select(s) => select(s, scope),
        SetExpr::Values(rows) => {
            let row = |r: &Vec<Expr>| {
                let out = |(i, e): (usize, &Expr)| Out::new(Some(format!("column{}", i + 1)), constant(e, scope));
                Outs(r.iter().enumerate().map(out).collect())
            };
            rows.iter().map(row).reduce(Outs::or).unwrap_or_default()
        }
        SetExpr::SetOp { left, right, .. } => set_expr(left, scope).or(set_expr(right, scope)),
        SetExpr::Query(q) => query(q, scope),
        SetExpr::Dml(s) => statement(s, scope),
    }
}

fn statement(s: &Statement, scope: &Scope) -> Outs {
    if let Statement::Query(q) = s {
        return query(q, scope);
    }
    // What `RETURNING` returns may come from anywhere in it.
    let shown = format!("{s:?}");
    Outs::unknown(shown.contains("String(") || shown.contains("Row("))
}

fn select(s: &Select, outer: &Scope) -> Outs {
    let mut scope = outer.clone();
    let own = scope.from.len();
    s.from.iter().for_each(|t| from_item(t, &mut scope));
    let merged = s.from.iter().any(merges_columns);
    let mut out = Outs::default();
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().or_else(|| match expr {
                    Expr::Column(parts) => parts.last().cloned(),
                    Expr::Literal(_) => Some("?column?".to_owned()),
                    _ => None,
                });
                out.0.push(Out::new(name, constant(expr, &scope)));
            }
            SelectItem::Wildcard => {
                let columns = scope.from[own..].iter().flat_map(|source| source.outs.0.iter().cloned());
                out.0.extend(columns.map(|o| Out { star: o.star || merged, ..o }));
            }
            SelectItem::QualifiedWildcard(table) => {
                // The innermost of that name.
                match scope.from.iter().rev().find(|source| source.name.as_deref() == Some(table.base())) {
                    Some(source) => out.0.extend(source.outs.0.iter().cloned()),
                    None => out.0.extend(Outs::unknown(scope.from.iter().any(|source| source.outs.any())).0),
                }
            }
            SelectItem::FieldStar(e) => out.0.extend(Outs::unknown(constant(e, &scope)).0),
        }
    }
    out
}

/// Whether `*` shows some of the columns once for both sides of a join.
fn merges_columns(t: &TableRef) -> bool {
    match t {
        TableRef::Join { left, right, constraint, .. } => {
            matches!(constraint, JoinConstraint::Using(_) | JoinConstraint::Natural) || merges_columns(left) || merges_columns(right)
        }
        _ => false,
    }
}

fn from_item(t: &TableRef, scope: &mut Scope) {
    let source = |alias: &Option<TableAlias>, name: Option<&str>, outs: Outs| match alias {
        Some(a) => Source { name: Some(a.name.clone()), outs: outs.renamed(&a.columns) },
        None => Source { name: name.map(str::to_owned), outs },
    };
    match t {
        TableRef::Table { name, alias, .. } => {
            let cte = scope.ctes.iter().rev().find(|(n, _)| name.schema().is_none() && n == name.base());
            let table = || Outs(vec![Out { name: Some("*".to_owned()), constant: false, star: true }]);
            let outs = cte.map_or_else(table, |(_, outs)| outs.clone());
            scope.from.push(source(alias, Some(name.base()), outs));
        }
        TableRef::Subquery { query: q, alias, .. } => {
            let outs = query(q, scope);
            scope.from.push(source(alias, None, outs));
        }
        TableRef::Function { call, alias, .. } => {
            let constant = function(call, scope);
            let name = alias.as_ref().map_or(call.name.base(), |a| a.name.as_str()).to_owned();
            // `unnest` also has the attributes of a composite type as columns.
            let outs = if call.name.base() == "unnest" {
                Outs::unknown(constant)
            } else {
                let columns = alias.iter().flat_map(|a| a.columns.iter().cloned()).chain([name.clone()]);
                Outs(columns.map(|n| Out { name: Some(n), constant, star: true }).collect())
            };
            scope.from.push(Source { name: Some(name), outs });
        }
        TableRef::Join { left, right, alias, .. } => {
            let own = scope.from.len();
            from_item(left, scope);
            from_item(right, scope);
            if let Some(a) = alias {
                // It hides the names of the two sides, and may give their columns others.
                let mut outs = Outs(scope.from.drain(own..).flat_map(|source| source.outs.0).collect());
                if merges_columns(t) {
                    outs.0.iter_mut().for_each(|o| o.star = true);
                }
                scope.from.push(Source { name: Some(a.name.clone()), outs: outs.renamed(&a.columns) });
            }
        }
    }
}

fn constant(e: &Expr, scope: &Scope) -> bool {
    let any = |items: &[Expr]| items.iter().any(|e| constant(e, scope));
    match e {
        Expr::Literal(Literal::String(_)) | Expr::Row(_) => true,
        Expr::Column(parts) => parts.last().is_some_and(|name| scope.from.iter().any(|source| source.outs.named(name))),
        Expr::Function(call) => function(call, scope),
        Expr::Array(items) => any(items),
        Expr::Case { whens, else_result, .. } => {
            whens.iter().any(|(_, then)| constant(then, scope)) || else_result.as_ref().is_some_and(|e| constant(e, scope))
        }
        Expr::Subquery(q) | Expr::ArraySubquery(q) => query(q, scope).any(),
        Expr::Binary { left, right, .. } => constant(left, scope) || constant(right, scope),
        Expr::FieldAccess { expr, .. } | Expr::Subscript { expr, .. } | Expr::Collate { expr, .. } => constant(expr, scope),
        // A cast names the type.
        Expr::Cast { .. } | Expr::TypedString { .. } | Expr::Literal(_) | Expr::Param(_) | Expr::Default => false,
        // Booleans, numbers and times.
        Expr::Unary { .. }
        | Expr::And(..)
        | Expr::Or(..)
        | Expr::Not(_)
        | Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::AtTimeZone { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::Exists { .. }
        | Expr::AnyAll { .. }
        | Expr::Like { .. }
        | Expr::SimilarTo { .. } => false,
    }
}

/// Whether the function may pass on an argument that is one (`COALESCE`, `unnest`, `lag`).
fn function(call: &FunctionCall, scope: &Scope) -> bool {
    // The strings these take are JSON and paths.
    let json = ["json_populate_record", "json_populate_recordset", "jsonb_populate_record", "jsonb_populate_recordset"];
    !json.contains(&call.name.base()) && call.args.iter().any(|a| constant(a, scope))
}
