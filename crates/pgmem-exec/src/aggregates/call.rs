//! Calls of user-defined aggregates: which calls are one, and running the transition and the
//! final function over a group.

use crate::bind::Binder;
use crate::bind::collate::Collation;
use crate::bind::expr::{USER_FUNCTION, coerce};
use crate::cast::CoercionContext;
use crate::collation::Linguistic;
use crate::eval::{EvalCtx, eval};
use crate::funcs;
use crate::functions::UserCall;
use crate::plan::{Expr, Row};
use pgmem_catalog::{AggregateDef, FunctionDef, Oid};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Type, Value};
use std::sync::Arc;

/// An expression with its type.
type Bound = (Expr, Type);

/// A user aggregate as a plan calls it.
#[derive(Debug, PartialEq)]
pub struct UserAggregate {
    /// The first state (`initcond`); without one it is NULL.
    initial: Option<Value>,
    /// The transition function, over the row of the state and the arguments.
    transition: Step,
    /// The final function, over the state and what else it takes.
    finish: Option<Step>,
}

#[derive(Debug, PartialEq)]
struct Step {
    call: Expr,
    strict: bool,
}

/// The state that the text `initial` stands for.
pub(super) fn initial_state(b: &Binder, initial: &str, ty: &Type) -> SqlResult<Value> {
    let e = coerce(b, Expr::Const(Value::Text(initial.to_owned())), &Type::Unknown, ty, CoercionContext::Implicit)?;
    match e {
        Expr::Const(v) => Ok(v),
        _ => Err(SqlError::feature_not_supported(format!("pgmem does not support an initial value of type {}", ty.name()))),
    }
}

impl UserAggregate {
    /// The plain implementation of `aggregate`, for arguments of `types` that have `collation`,
    /// which PostgreSQL's functions among its steps get too (a user-defined one does not).
    pub(crate) fn bind(b: &Binder, aggregate: &AggregateDef, types: &[Type], collation: Collation) -> SqlResult<UserAggregate> {
        let steps = &aggregate.plain;
        let row: Vec<Bound> = std::iter::once(&steps.state).chain(types).cloned().enumerate().map(|(i, t)| (Expr::Col(i), t)).collect();
        let initial = steps.initial.as_ref().map(|text| initial_state(b, text, &steps.state)).transpose()?;
        let finish = match steps.finish {
            0 => None,
            f => {
                let mut args = vec![(Expr::Col(0), steps.state.clone())];
                if steps.finish_extra {
                    args.extend(types.iter().map(|t| (Expr::Const(Value::Null), t.clone())));
                }
                Some(step(b, f, args, collation)?)
            }
        };
        Ok(UserAggregate { initial, transition: step(b, steps.transition, row, collation)?, finish })
    }

    /// `advance_transition_function` for each of `inputs`, then `finalize_aggregate`.
    pub(crate) fn run(&self, inputs: Vec<Vec<Value>>, ctx: &EvalCtx) -> SqlResult<Value> {
        let mut state = self.initial.clone().unwrap_or(Value::Null);
        // A strict transition function without an initial state starts with the first input.
        let mut started = self.initial.is_some() || !self.transition.strict;
        for input in inputs {
            if self.transition.strict {
                if input.iter().any(Value::is_null) {
                    continue;
                }
                if !started {
                    started = true;
                    state = input.into_iter().next().unwrap_or(Value::Null);
                    continue;
                }
                if state.is_null() {
                    continue;
                }
            }
            let row: Row = std::iter::once(state).chain(input).collect();
            state = eval(&self.transition.call, &row, ctx)?;
        }
        match &self.finish {
            None => Ok(state),
            Some(f) if f.strict && state.is_null() => Ok(Value::Null),
            Some(f) => eval(&f.call, &[state], ctx),
        }
    }
}

/// A call of the function `oid`, a user function or a builtin one.
fn step(b: &Binder, oid: Oid, args: Vec<Bound>, collation: Collation) -> SqlResult<Step> {
    let convert = |args: Vec<Bound>, to: &[Type]| -> SqlResult<Vec<Expr>> {
        args.into_iter().zip(to).map(|((e, t), to)| coerce(b, e, &t, to, CoercionContext::Implicit)).collect()
    };
    if let Some(f) = b.catalog.function_by_oid(oid) {
        let mut call = vec![Expr::Const(Value::Oid(oid))];
        call.extend(convert(args, &f.input_types())?);
        let func = funcs::lenient(USER_FUNCTION, crate::functions::call_scalar);
        return Ok(Step { call: Expr::Call { func, args: call }, strict: f.strict });
    }
    let p = crate::catalog_views::builtin_proc(oid).ok_or_else(|| SqlError::internal(format!("cache lookup failed for function {oid}")))?;
    let types: Vec<Type> = args.iter().map(|(_, t)| t.clone()).collect();
    if let Some(call) = special(p.name, &args, collation) {
        return Ok(Step { call, strict: p.is_strict() });
    }
    // pgmem has the functions behind operators only as operators.
    let resolved = match (funcs::resolve_function(p.name, &types), crate::reg::operator_calling(p.name), types.as_slice()) {
        (Ok(Some(r)), ..) => r,
        (_, Some(op), [l, r]) => funcs::resolve_binary(op, l, r)?,
        _ => {
            let shown = crate::functions::signature(p.name, &types);
            return Err(SqlError::feature_not_supported(format!("pgmem does not support aggregates that call {shown}")));
        }
    };
    let order = Linguistic::of(collation, &resolved.ret).filter(|_| p.name == "array_sort");
    let args = convert(args, &resolved.args)?;
    let call = match order {
        Some(order) => {
            let func = funcs::strict("array_sort", funcs::array::array_sort_collated);
            Expr::Call { func, args: order.args().into_iter().chain(args).collect() }
        }
        None => Expr::Call { func: resolved.func, args },
    };
    Ok(Step { call, strict: p.is_strict() })
}

/// The functions PostgreSQL has for its own aggregates, which nothing else in pgmem needs.
fn special(name: &str, args: &[Bound], collation: Collation) -> Option<Expr> {
    let exprs = || args.iter().map(|(e, _)| e.clone()).collect::<Vec<_>>();
    let sum = |l: &Bound, r: &Bound| {
        let plus = funcs::resolve_binary("+", &l.1, &r.1).ok()?;
        Some(Expr::Call { func: plus.func, args: vec![l.0.clone(), r.0.clone()] })
    };
    let best = |greatest: bool| {
        let Some(order) = args.first().and_then(|(_, ty)| Linguistic::of(collation, ty)) else {
            return Expr::MinMax { args: exprs(), greatest };
        };
        let func = if greatest {
            funcs::lenient("greatest", funcs::misc::greatest_collated)
        } else {
            funcs::lenient("least", funcs::misc::least_collated)
        };
        Expr::Call { func, args: order.args().into_iter().chain(exprs()).collect() }
    };
    Some(match (name, args) {
        ("int8inc", [state]) => sum(state, &(Expr::Const(Value::Int8(1)), Type::Int8))?,
        ("booland_statefunc", [_, _]) => Expr::And(exprs()),
        ("boolor_statefunc", [_, _]) => Expr::Or(exprs()),
        ("float8_accum", [_, _]) => Expr::Call { func: funcs::lenient("float8_accum", float8_accum), args: exprs() },
        ("float8_avg", [_]) => Expr::Call { func: funcs::lenient("float8_avg", float8_avg), args: exprs() },
        (n, [_, _]) if n.ends_with("larger") => best(true),
        (n, [_, _]) if n.ends_with("smaller") => best(false),
        _ => return None,
    })
}

/// The N, sum and sum of squared differences that `float8_accum` keeps (`check_float8_array`).
fn float8_state(state: &Value, function: &str) -> SqlResult<[f64; 3]> {
    let numbers: Option<Vec<f64>> = match state {
        Value::Array(items) => items.iter().map(Value::as_f64).collect(),
        _ => None,
    };
    numbers
        .and_then(|n| <[f64; 3]>::try_from(n).ok())
        .ok_or_else(|| SqlError::internal(format!("{function}: expected 3-element float8 array")))
}

/// `float8_accum(state, x)`: one step of the Youngs-Cramer algorithm.
fn float8_accum(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let ([n, sx, sxx], Some(x)) = (float8_state(&a[0], "float8_accum")?, a[1].as_f64()) else { return Ok(Value::Null) };
    let (count, sum) = (n + 1.0, sx + x);
    let mut squares = sxx;
    if n > 0.0 {
        let tmp = x * count - sum;
        squares += tmp * tmp / (count * n);
        if sum.is_infinite() || squares.is_infinite() {
            if !sx.is_infinite() && !x.is_infinite() {
                return Err(SqlError::new(pgmem_types::code::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
            }
            squares = f64::NAN;
        }
    } else if !x.is_finite() {
        squares = f64::NAN;
    }
    Ok(Value::Array([count, sum, squares].map(Value::Float8).to_vec()))
}

fn float8_avg(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let [n, sx, _] = float8_state(&a[0], "float8_avg")?;
    Ok(if n == 0.0 { Value::Null } else { Value::Float8(sx / n) })
}

/// The user aggregate that a call of `name` with arguments of `types` (those of `WITHIN GROUP`
/// last) runs. An aggregate or function of PostgreSQL with the name comes first, unless the user's
/// takes exactly these types and it does not.
pub(crate) fn resolve(
    name: &ir::ObjectName,
    candidates: &[Arc<FunctionDef>],
    types: &[Type],
    variadic: bool,
) -> SqlResult<Option<UserCall>> {
    if candidates.iter().all(|f| f.aggregate.is_none()) {
        return Ok(None);
    }
    let base = name.base();
    if shares_name(name) {
        let taken =
            crate::catalog_views::builtin_procs().iter().any(|p| p.name == base && p.args.iter().copied().eq(types.iter().map(Type::oid)));
        if taken || !candidates.iter().any(|f| f.aggregate.is_some() && f.input_types() == types) {
            return Ok(None);
        }
    }
    let found = crate::functions::resolve(base, candidates, types, false, variadic)?;
    Ok(found.filter(|call| call.def.aggregate.is_some()))
}

/// Whether `name` also names a function of PostgreSQL.
pub(crate) fn shares_name(name: &ir::ObjectName) -> bool {
    name.0.len() == 1 && crate::catalog_views::builtin_procs().iter().any(|p| p.name == name.base())
}
