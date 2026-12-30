//! User functions in the conditions the planner prunes by and in partition keys.
//!
//! An immutable function of constants is run once at plan time (`evaluate_function`), and a SQL
//! function whose body is one expression is replaced by it (`inline_function`), in a partition key
//! too (`RelationBuildPartitionKey`). pgmem runs the call again with the statement, so a value found
//! here must be the one found there: a function runs here only on what its arguments decide
//! ([`Pure`]). One that reads a table, or calls anything volatile, folds to nothing, and the
//! statement locks every partition its value would tell apart.

use super::steps::Fold;
use crate::bind::expr::USER_FUNCTION;
use crate::bind::{Binder, Ctx, Level, Scope};
use crate::eval::{EvalCtx, StatementState, eval};
use crate::plan;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, FuncReturn, FunctionDef, PartitionKey, PartitionKeyPart, TableDef};
use pgmem_ir::{self as ir, Expr, Statement};
use pgmem_storage::{Database, Isolation};
use pgmem_types::context::Context;
use pgmem_types::{SqlError, SqlResult, Type, Value};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// How deep inlined functions may call others.
const MAX_INLINED: usize = 8;

/// The values found so far of the statement's calls (None: not known before it runs). They are kept by
/// the bound expression: the same text calls another function in a view, which has a `search_path` of
/// its own.
pub(crate) type Memo = RefCell<Vec<(plan::Expr, Option<(Value, Type)>)>>;

/// What running a user function needs. Its value is asked for by every part of the planner that
/// looks at the condition: `memo` keeps it.
#[derive(Clone, Copy)]
pub(crate) struct Calls<'a> {
    pub(crate) env: &'a SessionEnv,
    /// What the names in the functions' bodies are resolved by when the statement runs, also those of
    /// functions a view calls.
    pub(crate) context: &'a Context,
    pub(crate) memo: &'a Memo,
}

thread_local! {
    /// While a function runs for its value at plan time: whether it is still [`Pure`].
    static PURE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// A function being run for its value at plan time.
struct Pure(Option<bool>);

impl Pure {
    fn enter() -> Pure {
        Pure(PURE.replace(Some(true)))
    }

    /// Whether nothing it did depends on more than its arguments and the session's settings.
    fn held() -> bool {
        PURE.get() == Some(true)
    }
}

impl Drop for Pure {
    fn drop(&mut self) {
        PURE.set(self.0);
    }
}

fn impure() -> SqlError {
    PURE.set(Some(false));
    SqlError::feature_not_supported("not known before the statement runs")
}

/// Fails for the query of a function body run at plan time that reads a table or calls a function
/// whose value may be another when the statement runs.
pub(crate) fn check_query(stmt: &Statement, catalog: &Catalog) -> SqlResult<()> {
    if PURE.get().is_none() {
        return Ok(());
    }
    let mut pure = true;
    stmt.clone().walk_leaves_mut(&mut |leaf| match leaf {
        ir::Leaf::Relation(_) | ir::Leaf::Target(_) => pure = false,
        ir::Leaf::Function(name, _) => pure &= fixed_function(catalog, name),
        _ => {}
    });
    if pure { Ok(()) } else { Err(impure()) }
}

/// [`check_query`] for a user function that is called.
pub(crate) fn check_call(def: &FunctionDef) -> SqlResult<()> {
    if PURE.get().is_some() && def.volatility == 'v' { Err(impure()) } else { Ok(()) }
}

/// Whether a function called `name` has one value in a statement. One of a user's is looked at when
/// it is called.
fn fixed_function(catalog: &Catalog, name: &ir::ObjectName) -> bool {
    let builtin = name.schema().is_none_or(|s| s == pgmem_catalog::PG_CATALOG);
    if !builtin || matches!(name.base(), "coalesce" | "greatest" | "least" | "nullif") {
        return true;
    }
    match crate::catalog_views::builtin_volatilities(name.base()).as_slice() {
        [] => catalog.functions().any(|f| f.name == name.base()),
        all => all.contains(&'i') && !all.contains(&'v'),
    }
}

/// The one function `name` can stand for, whatever the `search_path`: no other function has it.
pub(super) fn known(catalog: &Catalog, name: &ir::ObjectName) -> Option<Arc<FunctionDef>> {
    let mut named = catalog.functions().filter(|f| f.name == name.base());
    let def = named.next()?;
    let only = named.next().is_none() && crate::catalog_views::builtin_volatilities(name.base()).is_empty();
    (only && name.schema().is_none_or(|s| s == def.schema)).then(|| Arc::clone(def))
}

/// The function a bound expression calls.
pub(crate) fn called<'c>(catalog: &'c Catalog, func: &plan::Func, args: &[plan::Expr]) -> Option<&'c Arc<FunctionDef>> {
    match args.first() {
        Some(plan::Expr::Const(Value::Oid(oid))) if func.name == USER_FUNCTION => catalog.function_by_oid(*oid),
        _ => None,
    }
}

/// Whether a bound call is one of an immutable user function.
pub(super) fn immutable_call(catalog: &Catalog, func: &plan::Func, args: &[plan::Expr]) -> bool {
    called(catalog, func, args).is_some_and(|f| f.volatility == 'i')
}

pub(super) fn calls_user_function(e: &plan::Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| found |= matches!(x, plan::Expr::Call { func, .. } if func.name == USER_FUNCTION));
    found
}

/// Whether two bound calls have the same value. `==` is not enough: `-0` equals `0`, also inside an array
/// or a row, and a function can tell them apart. They are written differently.
fn same_call(a: &plan::Expr, b: &plan::Expr) -> bool {
    a == b && format!("{a:?}") == format!("{b:?}")
}

impl Fold<'_> {
    /// The value of `bound`, an expression of type `ty` which calls immutable user functions.
    pub(super) fn run_calls(&self, bound: &plan::Expr, ty: Type) -> Option<(Value, Type)> {
        let calls = self.calls?;
        if let Some((_, known)) = calls.memo.borrow().iter().find(|(x, _)| same_call(x, bound)) {
            return known.clone();
        }
        let _context = pgmem_types::context::enter(calls.context.clone());
        let mut txn = Arc::new(Database::new()).begin(Isolation::ReadCommitted);
        *txn.catalog_mut() = self.catalog.clone();
        let (value, pure) = {
            let _running = Pure::enter();
            let value = eval(bound, &[], &EvalCtx::new(&txn, self.params, calls.env, &StatementState::default()));
            (value, Pure::held())
        };
        let known = match value {
            Ok(v) if pure => Some((v, ty)),
            // Not raised here: a `CASE`, `coalesce` or parameter may keep the statement from the call.
            _ => None,
        };
        calls.memo.borrow_mut().push((bound.clone(), known.clone()));
        known
    }

    /// `e` with the calls of SQL functions PostgreSQL inlines replaced by their bodies.
    /// `column`: the type of a column reference.
    pub(super) fn inlined<'e>(&self, e: &'e Expr, column: &dyn Fn(&[String]) -> Option<Type>) -> Cow<'e, Expr> {
        if !names_user_function(self.catalog, e) {
            return Cow::Borrowed(e);
        }
        let mut out = e.clone();
        self.inline(&mut out, column, &mut Vec::new());
        Cow::Owned(out)
    }

    /// Inlines the calls in `e`, arguments first. `active`: the functions whose bodies `e` is in. As in
    /// PostgreSQL (`active_fns`) a function is not inlined in its own body, which would never end.
    fn inline(&self, e: &mut Expr, column: &dyn Fn(&[String]) -> Option<Type>, active: &mut Vec<u32>) {
        e.children_mut(&mut |x| self.inline(x, column, active));
        if active.len() < MAX_INLINED
            && let Expr::Function(f) = &*e
            && let Some(def) = known(self.catalog, &f.name).filter(|d| !active.contains(&d.oid))
            && let Some(body) = self.body(f, &def, column)
        {
            *e = body;
            active.push(def.oid);
            self.inline(e, column, active);
            active.pop();
        }
    }

    /// The expression that `inline_function` (clauses.c) puts in the place of the call `f` of `def`.
    fn body(&self, f: &ir::FunctionCall, def: &FunctionDef, column: &dyn Fn(&[String]) -> Option<Type>) -> Option<Expr> {
        let bare = !f.star && !f.distinct && !f.variadic && f.filter.is_none() && f.over.is_none();
        if !bare || !f.order_by.is_empty() || !f.within_group.is_empty() {
            return None;
        }
        let FuncReturn::Scalar(ret) = &def.ret else { return None };
        let types = def.input_types();
        let plain = def.language == "sql" && !def.procedure && def.aggregate.is_none() && !def.security_definer && def.config.is_empty();
        if !plain || def.args.len() != types.len() || f.args.len() != types.len() || self.catalog.find_functions(&f.name).is_empty() {
            return None;
        }
        let mut body = single_expression(def)?;
        numbered(def, &mut body)?;
        // What it calls is the same function here and when the statement runs, whatever the path.
        let mut fixed = true;
        body.walk(&mut |x| {
            if let Expr::Function(g) = x {
                fixed &= known(self.catalog, &g.name).is_some() || !self.catalog.functions().any(|u| u.name == g.name.base());
            }
        });
        if !fixed {
            return None;
        }
        // Its type is the function's, and it is immutable: else PostgreSQL may leave the call.
        let binder = Binder::new(self.catalog, &types);
        let level = Level::new(Scope::default());
        let ctx = Ctx::new(&level);
        let (bound, ty) = binder.bind_expr(&body, &ctx).ok()?;
        if ty != *ret || !super::fold::immutable_plan(self.catalog, &bound, &super::fold::immutable_calls(&body, &binder, &ctx)) {
            return None;
        }
        let used = |n: usize| {
            let mut times = 0;
            body.walk(&mut |x| times += usize::from(matches!(x, Expr::Param(p) if *p == n + 1)));
            times
        };
        if def.strict && !(super::joins::strict_expression(self.catalog, &body) && (0..types.len()).all(|n| used(n) > 0)) {
            return None;
        }
        // An argument is computed once, as in the call.
        let simple = |a: &Expr| matches!(a, Expr::Column(_) | Expr::Literal(_) | Expr::Param(_));
        if f.args.iter().enumerate().any(|(n, a)| used(n) != 1 && !simple(a)) {
            return None;
        }
        let args: Vec<Expr> = f.args.iter().zip(&types).map(|(a, ty)| argument(a, ty, column)).collect::<Option<_>>()?;
        // In two steps: `walk_mut` goes into what replaces a node, and the arguments may have
        // parameters of the statement.
        let place = |n: usize| Expr::Column(vec!["\0argument".to_owned(), n.to_string()]);
        body.walk_mut(&mut |x| {
            if let Expr::Param(n) = x {
                *x = place(*n);
            }
        });
        body.walk_mut(&mut |x| {
            if let Some(n) = (1..=args.len()).find(|n| *x == place(*n)) {
                *x = args[n - 1].clone();
            }
        });
        Some(body)
    }
}

/// The argument `a` as a value of the parameter's type `ty`.
fn argument(a: &Expr, ty: &Type, column: &dyn Fn(&[String]) -> Option<Type>) -> Option<Expr> {
    if let Expr::Column(path) = a {
        let own = column(path)?.base();
        if own == *ty || (own == Type::Varchar && *ty == Type::Text) {
            return Some(a.clone());
        }
    }
    let name = match ty {
        Type::Int2 => "int2",
        Type::Int4 => "int4",
        Type::Int8 => "int8",
        Type::Numeric => "numeric",
        Type::Float4 => "float4",
        Type::Float8 => "float8",
        Type::Text => "text",
        Type::Bool => "bool",
        Type::Date => "date",
        Type::Uuid => "uuid",
        _ => return None,
    };
    Some(Expr::Cast { expr: Box::new(a.clone()), ty: ir::TypeName::simple(name) })
}

/// The body of a SQL function that is one `SELECT` of one expression without subqueries.
fn single_expression(def: &FunctionDef) -> Option<Expr> {
    let parsed;
    let stmts = match &def.sql_body {
        Some(b) => &b.statements,
        None => {
            parsed = pgmem_parse::parse(&def.body).ok()?;
            &parsed
        }
    };
    let mut stmts = stmts.iter().filter(|s| !matches!(s, Statement::Empty));
    let (Some(Statement::Query(q)), None) = (stmts.next(), stmts.next()) else { return None };
    let ir::SetExpr::Select(s) = &q.body else { return None };
    let [ir::SelectItem::Expr { expr, alias }] = s.projection.as_slice() else { return None };
    let select =
        ir::Select { projection: vec![ir::SelectItem::Expr { expr: expr.clone(), alias: alias.clone() }], ..ir::Select::default() };
    let whole = **q == ir::Query::from_body(ir::SetExpr::Select(Box::new(select)));
    let mut simple = whole;
    expr.walk(&mut |x| {
        simple &= !matches!(x, Expr::Collate { .. }) && !super::joins::is_subquery(x);
    });
    simple.then(|| expr.clone())
}

/// Turns the names of the function's arguments in `body` into their numbers.
fn numbered(def: &FunctionDef, body: &mut Expr) -> Option<()> {
    // A SQL-standard body goes on calling a renamed function what it was called.
    let function = def.sql_body.as_ref().map_or(&def.name, |b| &b.function);
    let number = |name: &str| def.args.iter().position(|a| a.name.as_deref() == Some(name)).map(|i| i + 1);
    let mut known = true;
    body.walk_mut(&mut |x| {
        if let Expr::Column(path) = x {
            let n = match path.as_slice() {
                [name] => number(name),
                [f, name] if f == function => number(name),
                _ => None,
            };
            match n {
                Some(n) => *x = Expr::Param(n),
                None => known = false,
            }
        }
    });
    known.then_some(())
}

/// The key of partitioned `parent` as every statement sees it, whatever its `search_path`: the
/// functions it calls go by their full names, and those PostgreSQL inlines are.
pub(super) fn level_key<'c>(fold: Fold<'c>, parent: &TableDef) -> Option<Cow<'c, PartitionKey>> {
    let key = fold.catalog.partition_key(parent.oid)?;
    if !key.parts.iter().any(|p| matches!(p, PartitionKeyPart::Expr(e) if names_user_function(fold.catalog, e))) {
        return Some(Cow::Borrowed(key));
    }
    let mut key = key.clone();
    let column = |path: &[String]| {
        let [name] = path else { return None };
        parent.columns.iter().find(|c| !c.dropped && c.name == *name).map(|c| c.ty.clone())
    };
    for part in &mut key.parts {
        if let PartitionKeyPart::Expr(e) = part {
            // Another one took the name of the key's function, which was dropped.
            let mut own = true;
            e.walk(&mut |x| {
                own &= !matches!(x, Expr::Function(f) if known(fold.catalog, &f.name).is_some_and(|d| !key.functions.contains(&d.oid)));
            });
            if own {
                qualify_calls(fold.catalog, e);
                *e = fold.inlined(e, &column).into_owned();
                // What an inlined body calls is found by its name whenever it runs.
                e.walk(&mut |x| {
                    if let Expr::Function(f) = x {
                        key.functions.extend(known(fold.catalog, &f.name).map(|d| d.oid));
                    }
                });
            }
        }
    }
    Some(Cow::Owned(key))
}

pub(super) fn names_user_function(catalog: &Catalog, e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| found |= matches!(x, Expr::Function(f) if catalog.functions().any(|u| u.name == f.name.base())));
    found
}

/// Gives the user functions `e` calls their full names, where the name says which one it is.
pub(super) fn qualify_calls(catalog: &Catalog, e: &mut Expr) {
    e.walk_mut(&mut |x| {
        if let Expr::Function(f) = x
            && let Some(def) = known(catalog, &f.name)
        {
            f.name = ir::ObjectName(vec![def.schema.clone(), def.name.clone()]);
        }
    });
}
