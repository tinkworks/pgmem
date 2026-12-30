//! Which parameters of a function's statement the planner knows the values of. A PL/pgSQL expression
//! runs from a generic plan (`exec_simple_check_plan`), and a SQL function that is one simple `SELECT`
//! becomes part of the query that calls it (`inline_function`, `inline_set_returning_function`), so
//! neither knows an argument that is no constant there. Every other statement is planned for the values.
//!
//! pgmem still calls such a SQL function. The call is only checked for constants that fail once the
//! function is part of the query, and replaced if all of it is one constant.

use super::{Folder, constant, is_null};
use crate::bind::expr::USER_FUNCTION;
use crate::eval::EvalCtx;
use crate::functions::USER_SRF;
use crate::plan::{Expr, Func, Rel, Srf};
use pgmem_catalog::{FuncReturn, FunctionDef};
use pgmem_types::{SqlError, SqlResult, Type, Value};
use std::sync::Arc;

/// What a statement is that runs with parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Body {
    /// Planned for the values of its parameters.
    #[default]
    Statement,
    /// An expression of a PL/pgSQL function.
    Expression,
    /// The body of a SQL function PostgreSQL may inline as an expression.
    Scalar { volatility: char, strict: bool, args: usize },
    /// The body of a SQL function PostgreSQL inlines as a subquery in FROM.
    Set,
}

impl Body {
    /// The body of the SQL function `def`, as far as its declaration says.
    pub(crate) fn of(def: &FunctionDef) -> Body {
        if def.language != "sql" || def.kind() != 'f' || def.security_definer || !def.config.is_empty() {
            return Body::Statement;
        }
        match &def.ret {
            FuncReturn::Scalar(Type::Record | Type::Void) | FuncReturn::EventTrigger | FuncReturn::None => Body::Statement,
            FuncReturn::Scalar(_) => Body::Scalar { volatility: def.volatility, strict: def.strict, args: def.input_types().len() },
            FuncReturn::SetOf(_) | FuncReturn::Table(_) if def.strict || def.volatility == 'v' => Body::Statement,
            FuncReturn::SetOf(_) | FuncReturn::Table(_) => Body::Set,
        }
    }
}

/// What PostgreSQL does with a call, by its arguments.
enum Call {
    Inlined,
    /// The function runs as statements planned for its arguments.
    Planned,
}

/// The expression of a `SELECT` that is nothing but one expression.
fn simple_expression(rel: &Rel) -> Option<&Expr> {
    let Rel::Project { input, exprs } = rel else { return None };
    let (Rel::Values { rows }, [e]) = (&**input, exprs.as_slice()) else { return None };
    if !matches!(rows.as_slice(), [row] if row.is_empty()) {
        return None;
    }
    let mut simple = true;
    e.walk(&mut |x| simple &= !matches!(x, Expr::Subquery { .. } | Expr::SrfCall { .. } | Expr::AggCall(_) | Expr::WindowCall(_)));
    simple.then_some(e)
}

/// Whether `e` can be other than NULL for a NULL in it (`contain_nonstrict_functions`).
fn nonstrict(e: &Expr, ctx: &EvalCtx) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        found |= match x {
            Expr::Const(_) | Expr::Param(_) | Expr::Cast { .. } | Expr::Not(_) | Expr::Field { .. } | Expr::CoerceToDomain(_) => false,
            Expr::ArrayCoerce(_) | Expr::Element => false,
            Expr::Subscript { .. } => false,
            Expr::Call { func, args } if func.name == USER_FUNCTION => !function(ctx, args).is_some_and(|f| f.strict),
            Expr::Call { func, .. } => !func.strict,
            Expr::InList { list, .. } => list.is_empty() || list.iter().any(|e| constant(e).is_none()),
            _ => true,
        };
    });
    found
}

/// The user function that is called with `args`, the first of which is its OID.
fn function<'t>(ctx: &EvalCtx<'t>, args: &[Expr]) -> Option<&'t Arc<FunctionDef>> {
    let Some(Expr::Const(Value::Oid(oid))) = args.first() else { return None };
    ctx.txn.catalog().function_by_oid(*oid)
}

/// The constant that each argument is, if it is one.
fn known(args: &[Expr]) -> Vec<Option<Value>> {
    args.iter().skip(1).map(|e| constant(e).cloned()).collect()
}

impl<'c> Folder<'_, 'c> {
    /// Whether the planner does not know the parameters of `rel`, a whole statement.
    pub(super) fn is_generic(&self, rel: &Rel) -> bool {
        match self.ctx.state.body.get() {
            Body::Statement => false,
            Body::Expression => simple_expression(rel).is_some(),
            Body::Scalar { volatility, strict, args } => {
                simple_expression(rel).is_some_and(|e| self.can_inline(e, volatility, strict, args))
            }
            Body::Set => true,
        }
    }

    /// Whether a function declared so can be replaced by its body `e`: that must not change how
    /// volatile the query is, nor what a strict function returns for a NULL.
    fn can_inline(&self, e: &Expr, volatility: char, strict: bool, args: usize) -> bool {
        let volatile = match volatility {
            'i' => self.calls_mutable(e),
            's' => self.calls_any_volatile(e),
            _ => false,
        };
        !volatile && !(strict && (nonstrict(e, self.ctx) || (0..args).any(|i| uses(e, i) == 0)))
    }

    fn calls_mutable(&self, e: &Expr) -> bool {
        let mut mutable = false;
        e.walk(&mut |x| {
            mutable |= match x {
                Expr::Call { func, args } if func.name == USER_FUNCTION => super::user_volatility(self.ctx.txn.catalog(), args) != 'i',
                Expr::Call { func, .. } => !crate::funcs::is_immutable(func),
                _ => false,
            };
        });
        mutable
    }

    /// Whether PostgreSQL would compute `e` once for each place that uses it: it has no subquery, calls
    /// nothing volatile and costs no more than ten operators.
    fn is_cheap(&self, e: &Expr) -> bool {
        let mut cost = 0.0;
        let mut subquery = false;
        e.walk(&mut |x| {
            subquery |= matches!(x, Expr::Subquery { .. });
            cost += match x {
                Expr::Call { func, args } if func.name == USER_FUNCTION => function(self.ctx, args).map_or(100.0, |f| f.cost),
                Expr::Call { .. } | Expr::Cast { .. } | Expr::IsDistinct { .. } | Expr::NullIf(..) => 1.0,
                _ => 0.0,
            };
        });
        !subquery && cost <= 10.0 && !self.calls_any_volatile(e)
    }

    /// A folder for the body of the function `def`, called with `args`.
    fn within(&self, def: &FunctionDef, args: &[Expr]) -> Folder<'_, 'c> {
        let mut inlined = self.inlined.clone();
        inlined.push(def.oid);
        Folder { params: Some(known(args)), inlined, ..Folder::new(self.ctx) }
    }

    /// A call of a user function, whose arguments are folded.
    pub(super) fn user_call(&self, func: Func, args: Vec<Expr>) -> SqlResult<Expr> {
        let Some(def) = function(self.ctx, &args) else { return Ok(Expr::Call { func, args }) };
        if def.strict && args.iter().skip(1).any(is_null) {
            return Ok(Expr::null());
        }
        if def.volatility == 'i' && args.iter().all(|a| constant(a).is_some()) {
            return self.evaluate(Expr::Call { func, args });
        }
        let Body::Scalar { volatility, strict, args: count } = Body::of(def) else { return Ok(Expr::Call { func, args }) };
        // What fails to bind fails when it is called.
        if self.inlined.contains(&def.oid) {
            return Ok(Expr::Call { func, args });
        }
        let Some((rel, _)) = crate::functions::bind_body(def, self.ctx) else { return Ok(Expr::Call { func, args }) };
        let Some(e) = simple_expression(&rel).filter(|e| self.can_inline(e, volatility, strict, count)) else {
            return Ok(Expr::Call { func, args });
        };
        if let Call::Planned = self.scalar_call(e, &args) {
            return Ok(Expr::Call { func: Func { f: crate::functions::call_scalar_planned, ..func }, args });
        }
        let inlined = self.within(def, &args).simplify(e.clone()).map_err(SqlError::without_position)?;
        // A constant that is not of the composite result type can be its only attribute: the call tells.
        let is_value = |v: &Value, t: &Type| !matches!(t.base(), Type::Composite(oid) if !matches!(v, Value::Record(o, _) if *o == oid));
        Ok(match (inlined, &def.ret) {
            (Expr::Const(v), FuncReturn::Scalar(t)) if is_value(&v, t) => match crate::cast::cast_value(v, t, -1) {
                Ok(v) => Expr::Const(v),
                Err(_) => Expr::Call { func, args },
            },
            _ => Expr::Call { func, args },
        })
    }

    fn scalar_call(&self, body: &Expr, args: &[Expr]) -> Call {
        let repeated = |i: usize, a: &Expr| uses(body, i) > 1 && !self.is_cheap(a);
        if args.iter().skip(1).enumerate().any(|(i, a)| repeated(i, a)) { Call::Planned } else { Call::Inlined }
    }

    /// A set-returning function in FROM, whose arguments are folded and of whose columns `live` are read.
    pub(super) fn set_call(&mut self, srf: Srf, args: &[Expr], ordinality: bool, live: super::Live) -> SqlResult<Srf> {
        if srf.name != USER_SRF.name {
            return Ok(srf);
        }
        let Some(def) = function(self.ctx, args).filter(|f| Body::of(f) == Body::Set) else { return Ok(srf) };
        if self.inlined.contains(&def.oid) {
            return Ok(srf);
        }
        let mut subquery = false;
        args.iter().for_each(|e| e.walk(&mut |x| subquery |= matches!(x, Expr::Subquery { .. })));
        if ordinality || subquery || args.iter().any(|e| self.calls_any_volatile(e)) {
            return Ok(Srf { f: crate::functions::call_set_planned, ..srf });
        }
        if let Some((rel, width)) = crate::functions::bind_body(def, self.ctx) {
            let live = live.filter(|_| crate::functions::result_columns(def, &def.name).len() == width);
            self.within(def, args).rel(rel, live).map_err(SqlError::without_position)?;
        }
        Ok(srf)
    }
}

/// How often `e` uses the parameter `i`.
fn uses(e: &Expr, i: usize) -> usize {
    let mut n = 0;
    e.walk(&mut |x| n += usize::from(matches!(x, Expr::Param(p) if *p == i)));
    n
}
