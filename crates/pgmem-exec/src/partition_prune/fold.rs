//! Constant folding of what [`Fold::scalar`] does not compute itself: calls of immutable
//! builtin functions and operators on constants and bound parameters (`lower('A')`, `7 / 2`,
//! `coalesce($1, 'a')`), which the planner evaluates before it prunes (`evaluate_function`,
//! `ece_evaluate_expr`). They are bound and run like any other expression.
//!
//! Only what is certainly immutable folds, for a partition left out by a value the planner does
//! not have yet would not be locked where PostgreSQL locks it. A user's function never folds.

use super::joins::maybe_array;
use super::steps::Fold;
use crate::bind::{Binder, Ctx, Level, Scope, ScopeCol};
use crate::eval::{EvalCtx, StatementState, eval};
use crate::plan;
use pgmem_ir::{AnyAllRight, Expr, Literal};
use pgmem_storage::{Database, Isolation, Txn};
use pgmem_types::{SqlResult, Type, Value, code};
use std::sync::Arc;

/// Expressions with more nodes are not folded, so that a long one costs no time on every bind.
const MAX_NODES: usize = 64;

thread_local! {
    /// What [`eval`] asks for and an immutable expression does not read: an empty database.
    static NOWHERE: (Txn, crate::session::SessionEnv) =
        (Arc::new(Database::new()).begin(Isolation::ReadCommitted), crate::session::SessionEnv::detached());
}

fn temporal(ty: &Type) -> bool {
    matches!(ty, Type::Date | Type::Timestamp | Type::Interval)
}

/// The types whose input, output, casts and operators depend on no setting, with the [`temporal`]
/// ones, whose text does (`DateStyle`, `IntervalStyle`: see [`Fold::settled`]).
fn plain(ty: &Type) -> bool {
    let ty = ty.base();
    let ty = ty.element().map_or_else(|| ty.clone(), Type::base);
    let number = matches!(ty, Type::Int2 | Type::Int4 | Type::Int8 | Type::Numeric | Type::Float4 | Type::Float8);
    number || temporal(&ty) || matches!(ty, Type::Bool | Type::Text | Type::Varchar | Type::Bpchar | Type::Uuid | Type::Unknown)
}

/// `character` or an array of it.
fn padded(ty: &Type) -> bool {
    let ty = ty.base();
    ty.element().map_or_else(|| ty.clone(), Type::base) == Type::Bpchar
}

/// A `character` value as it compares: without its trailing spaces.
pub(super) fn unpadded(v: Value) -> Value {
    match v {
        Value::Text(s) => Value::Text(s.trim_end_matches(' ').to_owned()),
        v => v,
    }
}

impl Fold<'_> {
    /// The value and type of an expression of constants, bound parameters and immutable builtin
    /// functions and operators, with the error its evaluation raises; None for anything else.
    pub(super) fn immutable(&self, e: &Expr) -> SqlResult<Option<(Value, Type)>> {
        if !self.may_fold(e) {
            return Ok(None);
        }
        // A `character` value is told from a text by its parameter's type only.
        if self.types.len() < self.params.len() {
            return Ok(None);
        }
        let binder = Binder::new(self.catalog, self.types);
        let level = Level::new(Scope::default());
        let ctx = Ctx::new(&level);
        // An error of the binding is raised when the statement itself is bound.
        let Ok((bound, ty)) = binder.bind_expr(e, &ctx) else { return Ok(None) };
        if !plain(&ty) || !self.settled(e, &binder, &ctx) || !immutable_plan(&bound, &immutable_calls(e, &binder, &ctx)) {
            return Ok(None);
        }
        let value = NOWHERE.with(|(txn, env)| eval(&bound, &[], &EvalCtx::new(txn, self.params, env, &StatementState::default())));
        match value {
            Ok(v) => Ok(Some((v, ty))),
            Err(e) if e.code == code::FEATURE_NOT_SUPPORTED => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The type of an immutable expression of a table's columns (qualifier, name and type) and
    /// constants; None when it is not certainly one.
    pub(super) fn immutable_type<'c>(&self, e: &Expr, cols: impl Iterator<Item = (&'c str, &'c str, &'c Type)>) -> Option<Type> {
        let mut nodes = 0;
        e.walk(&mut |_| nodes += 1);
        if nodes > MAX_NODES {
            return None;
        }
        let cols = cols.map(|(q, name, ty)| ScopeCol::new(Some(q.to_owned()), name, ty.clone())).collect();
        let binder = Binder::new(self.catalog, &[]);
        let level = Level::new(Scope::from_cols(cols));
        let ctx = Ctx::new(&level);
        let (bound, ty) = binder.bind_expr(e, &ctx).ok()?;
        (plain(&ty) && immutable_plan(&bound, &immutable_calls(e, &binder, &ctx))).then_some(ty)
    }

    /// The type of an expression of constants and parameters; None when it does not bind.
    pub(super) fn bound_type(&self, e: &Expr) -> Option<Type> {
        let binder = Binder::new(self.catalog, self.types);
        let level = Level::new(Scope::default());
        binder.bind_expr(e, &Ctx::new(&level)).ok().map(|(_, ty)| ty)
    }

    /// Whether `e` is made of nodes that fold when their arguments do, and is no constant already.
    fn may_fold(&self, e: &Expr) -> bool {
        let (mut nodes, mut ok) = (0, !matches!(e, Expr::Literal(_) | Expr::Param(_) | Expr::Column(_)));
        if !ok {
            return false;
        }
        e.walk(&mut |x| {
            nodes += 1;
            ok = ok
                && match x {
                    Expr::Param(n) => n.checked_sub(1).is_some_and(|i| i < self.params.len()),
                    Expr::Function(f) => {
                        let aggregate = f.star || f.distinct || f.filter.is_some() || f.over.is_some();
                        !aggregate && f.order_by.is_empty() && f.within_group.is_empty()
                    }
                    Expr::AnyAll { right, .. } => matches!(right, AnyAllRight::Array(_)),
                    Expr::Literal(_) | Expr::TypedString { .. } | Expr::Cast { .. } | Expr::Unary { .. } | Expr::Binary { .. } => true,
                    Expr::And(..) | Expr::Or(..) | Expr::Not(_) | Expr::IsNull { .. } | Expr::IsBool { .. } => true,
                    Expr::IsDistinctFrom { .. } | Expr::Between { .. } | Expr::InList { .. } | Expr::Case { .. } => true,
                    Expr::Like { .. } | Expr::Array(_) | Expr::Subscript { .. } => true,
                    _ => false,
                };
        });
        ok && nodes <= MAX_NODES
    }

    /// Whether no part of `e` depends on a setting: every part is of a [`plain`] type, and none
    /// turns text into a date or a date into text (an untyped literal is read when the statement is
    /// parsed).
    fn settled(&self, e: &Expr, binder: &Binder, ctx: &Ctx) -> bool {
        let untyped = |x: &Expr| matches!(x, Expr::Literal(Literal::String(_) | Literal::Null));
        let ty = |x: &Expr| binder.bind_expr(x, ctx).ok().map(|(_, t)| t.base()).filter(plain);
        let has_date = |t: &Type| temporal(t) || t.element().is_some_and(|t| temporal(&t.base()));
        let mut ok = true;
        e.walk(&mut |x| {
            ok = ok
                && match x {
                    x if untyped(x) => true,
                    Expr::Cast { expr, .. } if untyped(expr) => ty(x).is_some(),
                    Expr::Cast { expr, .. } => ty(expr).zip(ty(x)).is_some_and(|(from, to)| has_date(&from) == has_date(&to)),
                    Expr::Binary { op, left, right } if op == "||" => {
                        [left, right].iter().all(|s| untyped(s) || ty(s).is_some_and(|t| !has_date(&t)))
                    }
                    x => ty(x).is_some(),
                };
        });
        ok
    }

    /// The value of a parameter or of an [`Fold::immutable`] expression, with its type.
    fn typed_value(&self, e: &Expr) -> SqlResult<Option<(Value, Type)>> {
        Ok(match e {
            Expr::Param(n) => n.checked_sub(1).and_then(|i| {
                let v = self.params.get(i)?.clone();
                let ty = self.types.get(i).cloned().unwrap_or_else(|| v.natural_type());
                Some((v, ty))
            }),
            e => self.immutable(e)?,
        })
    }

    /// The value a key of type `character` is compared with as such: another `character` or a
    /// `varchar`. A `text` value makes PostgreSQL compare the key as text, which prunes nothing.
    pub(super) fn padded_value(&self, e: &Expr) -> SqlResult<Option<Value>> {
        let same = |t: &Type| {
            let t = t.base();
            let t = t.element().map_or_else(|| t.clone(), Type::base);
            matches!(t, Type::Bpchar | Type::Varchar | Type::Unknown)
        };
        Ok(self.typed_value(e)?.filter(|(v, t)| v.is_null() || same(t)).map(|(v, _)| unpadded(v)))
    }

    /// The value of a parameter or folded expression of type `text`.
    pub(super) fn text_value(&self, e: &Expr) -> SqlResult<Option<Value>> {
        Ok(self.typed_value(e)?.filter(|(v, t)| t.base() == Type::Text && !v.is_null()).map(|(v, _)| v))
    }

    /// The value of an array compared with a `real` key: typed as a whole, `ARRAY[0.1, 1]` is of
    /// numerics, which compare as double precision.
    pub(super) fn real_array(&self, e: &Expr) -> SqlResult<Option<Value>> {
        Ok(self.typed_value(e)?.map(|(v, _)| v))
    }

    /// Whether `col IN (list)` with a `real` column compares as double precision: an element of the
    /// list is of that type. The others are of types `real` takes (`select_common_type`).
    pub(super) fn doubles(&self, list: &[Expr]) -> bool {
        let binder = Binder::new(self.catalog, self.types);
        let level = Level::new(Scope::default());
        let ctx = Ctx::new(&level);
        list.iter().any(|e| !matches!(e, Expr::Literal(_)) && binder.bind_expr(e, &ctx).is_ok_and(|(_, t)| t.base() == Type::Float8))
    }

    /// Whether `e`, an item of `ARRAY[...]`, is an array, which makes the others its sub-arrays too: by the type
    /// it is bound with next to columns `cols`, or, when it does not bind, as [`maybe_array`] finds.
    pub(super) fn is_array(&self, e: &Expr, cols: Vec<ScopeCol>, column_type: &dyn Fn(&[String]) -> Option<Option<Type>>) -> bool {
        if matches!(e, Expr::Literal(_)) {
            return false;
        }
        let binder = Binder::new(self.catalog, self.types);
        let level = Level::new(Scope::from_cols(cols));
        match binder.bind_expr(e, &Ctx::new(&level)) {
            Ok((_, ty)) => matches!(ty, Type::Array(_)),
            Err(_) => maybe_array(e, column_type),
        }
    }

    /// Whether `e` is a parameter of type `character` or an array of it. Its trailing spaces do not
    /// count in a comparison, which is then not one by the operators of a text or varchar key.
    pub(super) fn padded_param(&self, e: &Expr) -> bool {
        matches!(e, Expr::Param(n) if n.checked_sub(1).and_then(|i| self.types.get(i)).is_some_and(padded))
    }

    /// [`Fold::immutable`] for a value that compares as its Rust value does: not a `character`.
    pub(super) fn immutable_value(&self, e: &Expr) -> SqlResult<Option<Value>> {
        Ok(self.immutable(e)?.filter(|(v, t)| v.is_null() || !padded(t)).map(|(v, _)| v))
    }

    /// The text a `character` constant is when it is compared with a text key.
    pub(super) fn padded_as_text(&self, e: &Expr) -> SqlResult<Option<Value>> {
        Ok(self.typed_value(e)?.filter(|(v, t)| t.base() == Type::Bpchar && !v.is_null()).map(|(v, _)| unpadded(v)))
    }
}

/// The builtin functions `e` calls by overloads that are immutable (`length(text)`), where others of
/// the name are not.
fn immutable_calls(e: &Expr, binder: &Binder, ctx: &Ctx) -> Vec<String> {
    let ty = |x: &Expr| match x {
        Expr::Literal(Literal::String(_) | Literal::Null) => Type::Unknown,
        x => binder.bind_expr(x, ctx).map_or(Type::Unknown, |(_, t)| t.base()),
    };
    let mut verdicts: Vec<(String, bool)> = Vec::new();
    e.walk(&mut |x| {
        if let Expr::Function(f) = x {
            let args: Vec<Type> = f.args.iter().map(ty).collect();
            let immutable = crate::catalog_views::builtin_call_immutable(f.name.base(), &args) == Some(true);
            verdicts.push((f.name.base().to_owned(), immutable));
        }
    });
    let every = |name: &str| verdicts.iter().all(|(n, immutable)| n != name || *immutable);
    verdicts.iter().map(|(n, _)| n.clone()).filter(|n| every(n)).collect()
}

/// Whether a bound expression calls immutable builtins only (or those of `vetted`), and has no part
/// that is not one value.
fn immutable_plan(e: &plan::Expr, vetted: &[String]) -> bool {
    let mut ok = true;
    e.walk(&mut |x| {
        ok &= match x {
            plan::Expr::Call { func, .. } => crate::funcs::is_immutable(func) || vetted.iter().any(|n| n == func.name),
            plan::Expr::Cast { to, .. } => plain(to),
            plan::Expr::Const(_)
            | plan::Expr::Param(_)
            | plan::Expr::Col(_)
            | plan::Expr::And(_)
            | plan::Expr::Or(_)
            | plan::Expr::Not(_) => true,
            plan::Expr::IsNull { .. } | plan::Expr::IsDistinct { .. } | plan::Expr::Case { .. } | plan::Expr::Coalesce(_) => true,
            plan::Expr::MinMax { .. } | plan::Expr::NullIf(..) | plan::Expr::InList { .. } | plan::Expr::AnyAll { .. } => true,
            plan::Expr::Array { .. } | plan::Expr::Subscript { .. } => true,
            _ => false,
        };
    });
    ok
}
