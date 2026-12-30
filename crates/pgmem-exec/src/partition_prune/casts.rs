//! Casts of columns within expressions, as PostgreSQL's parser and planner leave them. A key's
//! expression matches a condition's when their trees are equal, and the trees have the coercions the
//! parser adds: `floor(k)` of a domain over int converts the domain itself, `floor(k::int)` its
//! relabeled value, while `k % 4` relabels `k` just as `k::int % 4` does. So the type that the
//! operator, function or common type takes decides whether a written cast makes a difference.
//! [`Casts::settle`] writes every column with the type it is taken as, where it only is relabeled,
//! which makes equal trees equal expressions.

use super::{Relabel, relabel};
use crate::bind::{Binder, Ctx, Level, Scope, ScopeCol};
use crate::catalog_views::{builtin_implicit_cast, builtin_procs, builtin_type};
use pgmem_catalog::{Catalog, PG_CATALOG};
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::Type;

/// Expressions with more nodes are not bound for their type.
const MAX_NODES: usize = 64;

const UNKNOWN: u32 = 705;
const ANY: u32 = 2276;
const ANYARRAY: u32 = 2277;
const ANYELEMENT: u32 = 2283;
const ANYNONARRAY: u32 = 2776;
const ANYENUM: u32 = 3500;
const ANYCOMPATIBLE: u32 = 5077;
const ANYCOMPATIBLEARRAY: u32 = 5078;
const ANYCOMPATIBLENONARRAY: u32 = 5079;

/// A type and its modifier (-1: none).
type Typed = (Type, i32);

/// A column of the table: its qualifier, name, type and modifier.
pub(super) type Col<'a> = (&'a str, &'a str, &'a Type, i32);

pub(super) struct Casts<'a> {
    pub(super) catalog: &'a Catalog,
    /// The columns whose casts are looked at. Other columns are left as they are.
    pub(super) cols: Vec<Col<'a>>,
}

/// The name of a type without modifiers, for a cast to it.
pub(super) fn type_name(ty: &Type) -> ir::TypeName {
    match ty {
        Type::Array(of) => ir::TypeName { array_dims: 1, ..type_name(of) },
        _ => ir::TypeName::simple(ty.typname()),
    }
}

/// Whether a value of type `from` is only relabeled as `to` (binary coercible, without a function).
fn relabeled(from: &Type, to: &Type) -> bool {
    let text = |t: &Type| matches!(t, Type::Text | Type::Varchar);
    let from = from.base();
    from == *to || (text(&from) && (text(to) || *to == Type::Bpchar))
}

/// `typcategory` and `typispreferred`.
fn category(ty: u32) -> (char, bool) {
    builtin_type(ty).map_or(('U', false), |t| (t.category(), t.is_preferred()))
}

/// `can_coerce_type` in an implicit context, for one argument.
fn coercible(from: &Type, to: u32) -> bool {
    let array = matches!(from, Type::Array(_));
    match to {
        _ if *from == Type::Unknown || from.oid() == to => true,
        ANY | ANYELEMENT | ANYCOMPATIBLE => true,
        ANYNONARRAY | ANYCOMPATIBLENONARRAY => !array,
        ANYARRAY | ANYCOMPATIBLEARRAY => array,
        ANYENUM => matches!(from, Type::Enum(_)),
        _ => builtin_implicit_cast(from.oid(), to),
    }
}

/// `func_match_argtypes` and `func_select_candidate`: the argument types of the overload that takes
/// arguments of the types `args` (base types; `Unknown`: an untyped literal).
fn select_candidate(overloads: impl Iterator<Item = Vec<u32>>, args: &[Type]) -> Option<Vec<u32>> {
    /// Keeps the candidates with the highest score.
    fn best(cands: &mut Vec<Vec<u32>>, score: impl Fn(&[u32]) -> usize) {
        let top = cands.iter().map(|c| score(c)).max().unwrap_or(0);
        cands.retain(|c| score(c) == top);
    }
    let known = |t: &Type| *t != Type::Unknown;
    let mut cands: Vec<Vec<u32>> =
        overloads.filter(|c| c.len() == args.len() && args.iter().zip(c).all(|(a, to)| coercible(a, *to))).collect();
    cands.sort_unstable();
    cands.dedup();
    let exact = |a: &Type, to: u32| known(a) && a.oid() == to;
    best(&mut cands, |c| args.iter().zip(c).filter(|(a, to)| exact(a, **to)).count());
    if cands.len() > 1 {
        let preferred = |a: &Type, to: u32| known(a) && category(to) == (category(a.oid()).0, true);
        best(&mut cands, |c| args.iter().zip(c).filter(|(a, to)| exact(a, **to) || preferred(a, **to)).count());
    }
    if cands.len() > 1 && args.iter().any(|a| !known(a)) {
        // Each untyped literal is of the category all candidates agree on, or else a string.
        let slot = |i: usize| -> Option<(char, bool)> {
            let types: Vec<(char, bool)> = cands.iter().filter_map(|c| c.get(i)).map(|t| category(*t)).collect();
            let first = types.first()?.0;
            let of = if types.iter().any(|(c, _)| *c == 'S') { 'S' } else { first };
            (of == 'S' || types.iter().all(|(c, _)| *c == of)).then(|| (of, types.contains(&(of, true))))
        };
        let slots: Option<Vec<(usize, char, bool)>> =
            args.iter().enumerate().filter(|(_, a)| !known(a)).map(|(i, _)| slot(i).map(|(c, p)| (i, c, p))).collect();
        if let Some(slots) = slots {
            let fits = |c: &Vec<u32>| {
                slots.iter().all(|(i, of, preferred)| {
                    let (category, is_preferred) = c.get(*i).map_or(('U', false), |t| category(*t));
                    category == *of && (is_preferred || !preferred)
                })
            };
            if cands.iter().any(fits) {
                cands.retain(fits);
            }
        }
        // Or of the type of the others, when these are all of one.
        let mut others = args.iter().filter(|a| known(a));
        if cands.len() > 1
            && let Some(one) = others.next()
            && others.all(|t| t == one)
        {
            cands.retain(|c| c.iter().all(|to| coercible(one, *to)));
        }
    }
    if cands.len() == 1 { cands.pop() } else { None }
}

/// The operand types of the operator `op` for operands of the types `args` (one: a prefix operator).
fn operands(op: &str, args: &[Type]) -> Option<Vec<u32>> {
    let args: Vec<Type> = args.iter().map(Type::base).collect();
    let all = || {
        crate::reg::operator_operands(op).filter(|(l, _)| (*l == 0) == (args.len() == 1)).map(|(l, r)| match l {
            0 => vec![r],
            l => vec![l, r],
        })
    };
    // `binary_oper_exact`: an untyped literal is of the other operand's type, if there is such an operator.
    if let [l, r] = args.as_slice() {
        let l = if *l == Type::Unknown { r } else { l };
        let r = if *r == Type::Unknown { l } else { r };
        let want = [l.oid(), r.oid()];
        if want[0] != UNKNOWN
            && let Some(found) = all().find(|c| *c == want)
        {
            return Some(found);
        }
    }
    select_candidate(all(), &args)
}

/// `select_common_type` of values of the types `types`.
fn common_type(types: &[Type]) -> Type {
    if let Some(first) = types.first()
        && *first != Type::Unknown
        && types.iter().all(|t| t == first)
    {
        return first.clone();
    }
    let mut common = Type::Unknown;
    for t in types.iter().map(Type::base).filter(|t| *t != Type::Unknown) {
        let (from, to) = (common.oid(), t.oid());
        let widens = !category(from).1 && builtin_implicit_cast(from, to) && !builtin_implicit_cast(to, from);
        if common == Type::Unknown || widens {
            common = t;
        }
    }
    if common == Type::Unknown { Type::Text } else { common }
}

/// The types a polymorphic overload `declared` takes its arguments of the types `args` as. None: as
/// they are.
fn declared_types(declared: &[u32], args: &[Type]) -> Vec<Option<Type>> {
    let element = |t: &Type| t.base().element().cloned().unwrap_or(Type::Unknown);
    let compatible: Vec<Type> = declared
        .iter()
        .zip(args)
        .filter_map(|(d, a)| match *d {
            ANYCOMPATIBLE | ANYCOMPATIBLENONARRAY => Some(a.clone()),
            ANYCOMPATIBLEARRAY => Some(element(a)),
            _ => None,
        })
        .collect();
    declared
        .iter()
        .zip(args)
        .map(|(d, a)| match *d {
            ANY | ANYELEMENT | ANYNONARRAY => None,
            ANYARRAY | ANYENUM => Some(a.base()),
            ANYCOMPATIBLE | ANYCOMPATIBLENONARRAY => Some(common_type(&compatible)),
            ANYCOMPATIBLEARRAY => Some(Type::Array(Box::new(common_type(&compatible)))),
            d => Type::from_oid(d),
        })
        .collect()
}

impl Casts<'_> {
    fn column(&self, path: &[String]) -> Option<Typed> {
        let is = |c: &&Col| match path {
            [name] => c.1 == name,
            [q, name] => c.0 == q && c.1 == name,
            _ => false,
        };
        self.cols.iter().find(is).map(|c| (c.2.clone(), c.3))
    }

    /// `x`, a column under any number of casts that keep its value: the column, its type and the type
    /// of `x`.
    fn relabeled_column<'x>(&self, x: &'x Expr) -> Option<(&'x Expr, Typed, Typed)> {
        match x {
            Expr::Column(path) => {
                let own = self.column(path)?;
                Some((x, own.clone(), own))
            }
            Expr::Cast { expr, ty } => {
                let (column, own, from) = self.relabeled_column(expr)?;
                let to = crate::bind::resolve_type_name(self.catalog, ty).ok()?;
                let keeps = relabel((&from.0, from.1), (&to.0, to.1)).is_some() || (to.1 == -1 && relabeled(&from.0, &to.0));
                keeps.then_some((column, own, to))
            }
            _ => None,
        }
    }

    /// What the cast `x` is of a column.
    pub(super) fn relabel(&self, x: &Expr) -> Option<Relabel> {
        let Expr::Cast { .. } = x else { return None };
        let (_, own, to) = self.relabeled_column(x)?;
        relabel((&own.0, own.1), (&to.0, to.1))
    }

    /// Writes `x`, when it is a column under casts that keep its value, with one cast or none: the
    /// planner keeps the last `RelabelType` only, and none to the column's own type
    /// (`applyRelabelType`). `taken_as`: the type its operator or function takes it as.
    fn place(&self, x: &mut Expr, taken_as: Option<&Type>) {
        let Some((column, own, written)) = self.relabeled_column(x) else { return };
        let to = match taken_as {
            Some(t) if *t != written.0 && relabeled(&written.0, t) => (t.clone(), -1),
            // Converted from what is written, or taken as it is.
            _ => written,
        };
        let column = column.clone();
        *x = if to == own { column } else { Expr::Cast { expr: Box::new(column), ty: type_name(&to.0) } };
    }

    /// The type of `x` as written; `Unknown` for an untyped literal and what does not bind.
    fn type_of(&self, x: &Expr) -> Type {
        match x {
            Expr::Literal(Literal::String(_) | Literal::Null) | Expr::Param(_) => return Type::Unknown,
            x => {
                if let Some((_, _, (ty, _))) = self.relabeled_column(x) {
                    return ty;
                }
            }
        }
        let mut nodes = 0;
        x.walk(&mut |_| nodes += 1);
        if nodes > MAX_NODES {
            return Type::Unknown;
        }
        let cols = self.cols.iter().map(|(q, name, ty, _)| ScopeCol::new(Some((*q).to_owned()), *name, (*ty).clone())).collect();
        let binder = Binder::new(self.catalog, &[]);
        let level = Level::new(Scope::from_cols(cols));
        binder.bind_expr(x, &Ctx::new(&level)).map_or(Type::Unknown, |(_, ty)| ty)
    }

    /// Whether the type `x` is taken as matters: a column under a cast, or one that may be relabeled.
    fn matters(&self, x: &Expr) -> bool {
        self.relabeled_column(x)
            .is_some_and(|(column, own, _)| !std::ptr::eq(column, x) || own.0.is_domain() || matches!(own.0, Type::Text | Type::Varchar))
    }

    /// The types the function `name` takes arguments of the types `types` as.
    fn arguments(name: &str, types: &[Type]) -> Vec<Option<Type>> {
        let base: Vec<Type> = types.iter().map(Type::base).collect();
        let overloads = builtin_procs().iter().filter(|p| p.name == name).map(|p| p.args_for(types.len()));
        match select_candidate(overloads, &base) {
            Some(declared) => declared_types(&declared, types),
            // An extension's, or one pgmem has for a syntax.
            None => match crate::funcs::resolve_function(name, types) {
                Ok(Some(f)) => f.args.into_iter().map(Some).collect(),
                _ => Vec::new(),
            },
        }
    }

    fn operand_types(op: &str, types: &[Type]) -> Vec<Option<Type>> {
        match (operands(op, types), types) {
            (Some(declared), _) => declared_types(&declared, types),
            (None, [l, r]) => {
                crate::funcs::resolve_binary(op, l, r).map_or_else(|_| Vec::new(), |f| f.args.into_iter().map(Some).collect())
            }
            _ => Vec::new(),
        }
    }

    /// Writes the arguments `args` as what takes them does: `taken` gives their types from those
    /// they have.
    fn place_all(&self, args: &mut [&mut Expr], taken: impl Fn(&[Type]) -> Vec<Option<Type>>) {
        if !args.iter().any(|a| self.matters(a)) {
            return;
        }
        let types: Vec<Type> = args.iter().map(|a| self.type_of(a)).collect();
        let taken = taken(&types);
        for (i, a) in args.iter_mut().enumerate() {
            self.place(a, taken.get(i).and_then(Option::as_ref));
        }
    }

    /// Writes the columns in `e` as the types they are taken as, which makes two expressions equal
    /// when PostgreSQL's trees of them are. What takes no type (`IS NULL`, the whole of `e`) has the
    /// column as it is written.
    pub(super) fn settle(&self, e: &mut Expr) {
        let common = |types: &[Type]| vec![Some(common_type(types)); types.len()];
        e.walk_mut(&mut |x| {
            if self.relabeled_column(x).is_some() {
                return self.place(x, None);
            }
            match x {
                Expr::Unary { op, expr } => self.place_all(&mut [&mut **expr], |t| Self::operand_types(op.name(), t)),
                Expr::Binary { op, left, right } => {
                    self.place_all(&mut [&mut **left, &mut **right], |t| Self::operand_types(op, t));
                }
                Expr::And(a, b) | Expr::Or(a, b) => {
                    self.place(a, Some(&Type::Bool));
                    self.place(b, Some(&Type::Bool));
                }
                Expr::Not(a) => self.place(a, Some(&Type::Bool)),
                Expr::Cast { expr, ty } => {
                    if let Ok((to, _)) = crate::bind::resolve_type_name(self.catalog, ty) {
                        self.place(expr, Some(&to.base()));
                    }
                }
                Expr::Case { operand, whens, else_result } => {
                    let of = operand.as_ref().map(|o| self.type_of(o));
                    for (when, _) in whens.iter_mut() {
                        match &of {
                            None => self.place(when, Some(&Type::Bool)),
                            // `operand = when`, with a placeholder for the operand.
                            Some(of) => {
                                self.place_all(&mut [when], |t| match t {
                                    [t] => Self::operand_types("=", &[of.clone(), t.clone()]).split_off(1),
                                    _ => Vec::new(),
                                });
                            }
                        }
                    }
                    let mut null = Expr::Literal(Literal::Null);
                    let last = else_result.as_deref_mut().unwrap_or(&mut null);
                    let mut results: Vec<&mut Expr> = std::iter::once(last).chain(whens.iter_mut().map(|(_, then)| then)).collect();
                    self.place_all(&mut results, common);
                }
                // The planner makes one relabeling of the collation and the casts below it, which a
                // comparison looks through.
                Expr::Collate { expr, .. } => {
                    if let Some(column) = self.relabeled_column(expr).map(|(column, ..)| column.clone()) {
                        **expr = column;
                    }
                }
                Expr::Function(f) if f.variadic => {}
                Expr::Function(f) if f.name.schema().is_none_or(|s| s == PG_CATALOG) => {
                    let name = f.name.base().to_owned();
                    let mut args: Vec<&mut Expr> = f.args.iter_mut().collect();
                    match name.as_str() {
                        "coalesce" | "greatest" | "least" => self.place_all(&mut args, common),
                        "nullif" => self.place_all(&mut args, |t| Self::operand_types("=", t)),
                        name => self.place_all(&mut args, |t| Self::arguments(name, t)),
                    }
                }
                Expr::Function(f) => {
                    if let Some(def) = super::calls::known(self.catalog, &f.name) {
                        let mut args: Vec<&mut Expr> = f.args.iter_mut().collect();
                        self.place_all(&mut args, |_| def.input_types().into_iter().map(Some).collect());
                    }
                }
                _ => {}
            }
        });
    }
}
