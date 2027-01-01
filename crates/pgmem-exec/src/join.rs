//! Joins and filters that read fewer rows than "every pair, then WHERE".
//!
//! The rows, their order and the errors are those of the plain nested loop: for each left row in
//! order, each right row in order. Two things are done earlier than the query says:
//!
//! - a condition that reads one side of a join is applied to that side before the join;
//! - an equality between the sides finds the right rows through a hash index.
//!
//! Only a condition that is [`Cond::pure`] may be evaluated early or skipped: it cannot fail
//! ([`crate::funcs::cannot_fail`]) and has no side effects, so whether and how often it runs cannot be seen. A condition after one
//! that is not pure stays where it is, because `a AND b` does not evaluate `b` when `a` is false.

use crate::catalog_views::cache::{Index, Relation};
use crate::eval::{EvalCtx, eval, eval_pred};
use crate::keyscan::Scan;
use crate::plan::{Expr, JoinKind, Rel, Row};
use crate::run::run;
use pgmem_types::{SqlResult, Type, Value};
use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

/// The kinds of value whose hash agrees with `=`. Values of two kinds are never matched by hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyClass {
    Bool,
    Int,
    Oid,
    Text,
    Uuid,
}

/// The hash of a value for an equality lookup: values equal under `=` have equal hashes. None for
/// the kinds where that takes more than the value's own bits (numeric, citext, arrays, ...).
pub fn key_of(v: &Value) -> Option<(KeyClass, u64)> {
    let hashed = |x: &[u8]| {
        let mut h = DefaultHasher::new();
        x.hash(&mut h);
        h.finish()
    };
    Some(match v {
        Value::Bool(b) => (KeyClass::Bool, u64::from(*b)),
        Value::Int2(_) | Value::Int4(_) | Value::Int8(_) => (KeyClass::Int, v.as_i64()?.cast_unsigned()),
        Value::Oid(o) | Value::Reg(_, o, _) => (KeyClass::Oid, u64::from(*o)),
        Value::Text(s) => (KeyClass::Text, hashed(s.as_bytes())),
        Value::Uuid(u) => (KeyClass::Uuid, hashed(u)),
        _ => return None,
    })
}

/// One condition of a WHERE or ON clause (the clause holds when all of them are true).
#[derive(Clone)]
pub struct Cond<'p> {
    expr: Cow<'p, Expr>,
    /// Evaluating it cannot fail or have effects, and only reads the row and enclosing rows.
    pure: bool,
}

impl Cond<'_> {
    pub(crate) fn expr(&self) -> &Expr {
        &self.expr
    }

    pub(crate) fn is_pure(&self) -> bool {
        self.pure
    }
}

/// The conditions of a predicate, in order. Constant parts are evaluated once, here.
pub fn conds<'p>(pred: &'p Expr, ctx: &EvalCtx) -> Vec<Cond<'p>> {
    let items = match pred {
        Expr::And(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match pure(item, ctx) {
            Some(Expr::Const(Value::Bool(true))) => {}
            Some(e) => out.push(Cond { expr: Cow::Owned(e), pure: true }),
            None => out.push(Cond { expr: Cow::Borrowed(item), pure: false }),
        }
    }
    out
}

/// `e` with its constant parts evaluated, if it is pure.
fn pure(e: &Expr, ctx: &EvalCtx) -> Option<Expr> {
    let all = |v: &[Expr]| v.iter().map(|x| pure(x, ctx)).collect::<Option<Vec<_>>>();
    let one = |x: &Expr| pure(x, ctx).map(Box::new);
    Some(match e {
        Expr::Const(_) | Expr::Col(_) | Expr::Outer { .. } => e.clone(),
        Expr::Param(i) => Expr::Const(ctx.params.get(*i)?.clone()),
        Expr::Cast { expr, to, typmod, explicit, total, immutable } => {
            let e =
                Expr::Cast { expr: one(expr)?, to: to.clone(), typmod: *typmod, explicit: *explicit, total: *total, immutable: *immutable };
            match &e {
                // `'pg_class'::regclass` may fail; if it does, it fails where the query has it.
                Expr::Cast { expr, .. } if matches!(**expr, Expr::Const(_)) && plain(to) => Expr::Const(eval(&e, &[], ctx).ok()?),
                _ if *total => e,
                _ => return None,
            }
        }
        Expr::Call { func, args } if crate::funcs::cannot_fail(func) || crate::funcs::is_fixed(func) => {
            let args = all(args)?;
            let constant = args.iter().all(|a| matches!(a, Expr::Const(_)));
            let call = Expr::Call { func: *func, args };
            // One value for the whole query (`c.oid = to_regclass('s.t')`), so a lookup can use it
            // as a key (#427). If it fails, it fails where the query has it.
            if constant {
                Expr::Const(eval(&call, &[], ctx).ok()?)
            } else if crate::funcs::cannot_fail(func) {
                call
            } else {
                return None;
            }
        }
        Expr::And(v) => Expr::And(all(v)?),
        Expr::Or(v) => Expr::Or(all(v)?),
        Expr::Coalesce(v) => Expr::Coalesce(all(v)?),
        Expr::Not(x) => Expr::Not(one(x)?),
        Expr::IsNull { expr, negated } => Expr::IsNull { expr: one(expr)?, negated: *negated },
        Expr::IsDistinct { left, right, negated } => Expr::IsDistinct { left: one(left)?, right: one(right)?, negated: *negated },
        // An element or slice out of range is NULL or empty, not an error.
        Expr::Subscript { expr, subs, slice } => {
            let bound = |b: &Option<Expr>| b.as_ref().map_or(Some(None), |x| pure(x, ctx).map(Some));
            let subs = subs
                .iter()
                .map(|s| Some(crate::plan::SubscriptPart { lower: bound(&s.lower)?, upper: bound(&s.upper)?, range: s.range }))
                .collect::<Option<Vec<_>>>()?;
            Expr::Subscript { expr: one(expr)?, subs, slice: *slice }
        }
        Expr::InList { probe, list, cmp, negated } if crate::funcs::cannot_fail(cmp) => {
            Expr::InList { probe: one(probe)?, list: all(list)?, cmp: *cmp, negated: *negated }
        }
        _ => return None,
    })
}

/// A type whose input runs no user code (a domain's checks may) and gives one value per statement.
fn plain(t: &Type) -> bool {
    use Type::*;
    matches!(t, Bool | Int2 | Int4 | Int8 | Oid | Reg(_) | Text | Varchar | Bpchar | Name | Char | Uuid)
}

/// Which sides of a join an expression reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Neither,
    Left,
    Right,
    Both,
}

fn side(e: &Expr, left_width: usize) -> Side {
    let (mut left, mut right) = (false, false);
    e.walk(&mut |x| {
        if let Expr::Col(i) = x {
            if *i < left_width { left = true } else { right = true }
        }
    });
    match (left, right) {
        (false, false) => Side::Neither,
        (true, false) => Side::Left,
        (false, true) => Side::Right,
        (true, true) => Side::Both,
    }
}

/// `e`, which reads the right side of a join, as an expression over the right row alone.
fn on_right(e: &Expr, left_width: usize) -> SqlResult<Expr> {
    e.clone().transform(&mut |x| Ok(if let Expr::Col(i) = x { Expr::Col(i - left_width) } else { x }))
}

pub(crate) fn holds(conds: &[Cond], row: &[Value], ctx: &EvalCtx) -> SqlResult<bool> {
    for c in conds {
        if !eval_pred(&c.expr, row, ctx)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Drops the rows that do not meet every condition.
fn keep_where(rows: &mut Vec<Row>, conds: &[Cond], ctx: &EvalCtx) -> SqlResult<()> {
    if conds.is_empty() {
        return Ok(());
    }
    let mut err = None;
    rows.retain(|r| {
        err.is_none()
            && holds(conds, r, ctx).unwrap_or_else(|e| {
                err = Some(e);
                false
            })
    });
    err.map_or(Ok(()), Err)
}

/// The two operands of an equality whose result is that of comparing the values.
fn equality(e: &Expr) -> Option<(&Expr, &Expr)> {
    match e {
        Expr::Call { func, args } if *func == crate::funcs::EQ => match args.as_slice() {
            [a, b] => Some((a, b)),
            _ => None,
        },
        _ => None,
    }
}

/// Runs `rel` and keeps the rows that meet every condition.
pub fn run_where<'p>(rel: &'p Rel, filters: Vec<Cond<'p>>, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    match rel {
        Rel::Filter { input, pred } => {
            let mut all = conds(pred, ctx);
            all.extend(filters);
            run_where(input, all, ctx)
        }
        Rel::Join { kind, left, right, on, lateral, left_width, right_width } => {
            let join = Join { kind: *kind, left, right, lateral: *lateral, lw: *left_width, rw: *right_width };
            join.run(on.as_ref(), filters, ctx)
        }
        Rel::Virtual { rows } if rows.fixed => {
            if let Some(rows) = keyed(*rows, &filters, ctx)? {
                return Ok(rows);
            }
            let relation = ctx.catalog_cache.relation(*rows, ctx)?;
            matching(&relation, &filters, ctx)
        }
        Rel::Scan { .. } => {
            let scan = Scan::of(rel);
            let mut rows = match scan.and_then(|s| crate::keyscan::rows(&s, &filters, ctx)) {
                Some(rows) => rows,
                None => run(rel, ctx)?,
            };
            keep_where(&mut rows, &filters, ctx)?;
            Ok(rows)
        }
        _ => {
            let mut rows = run(rel, ctx)?;
            keep_where(&mut rows, &filters, ctx)?;
            Ok(rows)
        }
    }
}

/// The rows of a catalog relation that meet every condition. A correlated subquery
/// (`WHERE d.objid = c.oid`) runs once per row of the enclosing query: it goes through an index.
fn matching(relation: &Relation, filters: &[Cond], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let mut picked: Option<(Rc<Index>, Value)> = None;
    for c in filters.iter().take_while(|c| c.pure) {
        let Some((a, b)) = equality(&c.expr) else { continue };
        let (col, key) = match (a, b) {
            (Expr::Col(i), k @ (Expr::Outer { .. } | Expr::Const(_))) | (k @ (Expr::Outer { .. } | Expr::Const(_)), Expr::Col(i)) => {
                (*i, k)
            }
            _ => continue,
        };
        if let Some(index) = relation.index(col)
            && picked.as_ref().is_none_or(|(p, _)| p.distinct() < index.distinct())
        {
            picked = Some((index, eval(key, &[], ctx)?));
        }
    }
    let mut out = Vec::new();
    let mut keep = |row: &Row| -> SqlResult<()> {
        if holds(filters, row, ctx)? {
            out.push(row.clone());
        }
        Ok(())
    };
    match picked.as_ref().and_then(|(index, key)| index.get(key)) {
        Some(rows) => rows.iter().try_for_each(|i| keep(&relation.rows[*i]))?,
        None => relation.rows.iter().try_for_each(keep)?,
    }
    Ok(out)
}

/// The rows of a catalog relation that meet every condition, made only for the OIDs a pure
/// equality on its `oid` column pins (`WHERE c.oid = to_regclass(...)`, or a correlated
/// subquery's `c.oid = x.relid`): those of [`matching`] over the whole relation, without making
/// the rest of it (#427). None when the relation cannot be made by OID, no condition pins one,
/// or the query has made the whole relation or enough rows by OID of it already ([`crate::catalog_views::cache::CatalogCache::by_oid`]).
fn keyed(source: crate::plan::VirtualRows, filters: &[Cond], ctx: &EvalCtx) -> SqlResult<Option<Vec<Row>>> {
    #[cfg(test)]
    if crate::catalog_views::keyed::disabled() {
        return Ok(None);
    }
    let mut oids = None;
    for c in filters.iter().take_while(|c| c.pure) {
        let Some((a, b)) = equality(&c.expr) else { continue };
        let key = match (a, b) {
            (Expr::Col(0), k @ (Expr::Outer { .. } | Expr::Const(_))) | (k @ (Expr::Outer { .. } | Expr::Const(_)), Expr::Col(0)) => k,
            _ => continue,
        };
        // As an index lookup: `=` is never true for NULL, and an OID only equals an OID. `oid` is
        // never NULL, so on a row the lookup leaves out the condition is false and `AND` stops
        // there; with a NULL key it is NULL, and a later condition that could fail is evaluated.
        oids = match eval(key, &[], ctx)? {
            Value::Null if filters.iter().all(|c| c.pure) => Some(Vec::new()),
            Value::Null => return Ok(None),
            Value::Oid(o) | Value::Reg(_, o, _) => Some(vec![o]),
            _ => continue,
        };
        break;
    }
    let Some(oids) = oids else { return Ok(None) };
    if !ctx.catalog_cache.by_oid(source) {
        return Ok(None);
    }
    if oids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let Some(rows) = source.compute_keyed(ctx, &oids) else { return Ok(None) };
    let mut out = Vec::new();
    for row in rows? {
        if holds(filters, &row, ctx)? {
            out.push(row);
        }
    }
    Ok(Some(out))
}

struct Join<'p> {
    kind: JoinKind,
    left: &'p Rel,
    right: &'p Rel,
    lateral: bool,
    lw: usize,
    rw: usize,
}

/// The right rows of a join: computed for it, or a catalog relation's.
enum RightRows {
    Own(Vec<Row>),
    Catalog(Rc<Relation>),
}

impl RightRows {
    fn rows(&self) -> &[Row] {
        match self {
            RightRows::Own(v) => v,
            RightRows::Catalog(r) => &r.rows,
        }
    }
}

impl<'p> Join<'p> {
    fn run(&self, on: Option<&'p Expr>, filters: Vec<Cond<'p>>, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
        let lw = self.lw;
        let on = on.map(|e| conds(e, ctx)).unwrap_or_default();
        let on_pure = on.iter().all(|c| c.pure);
        // The sides every row of which is in the output, matched or not.
        let (keeps_left, keeps_right) =
            (matches!(self.kind, JoinKind::Left | JoinKind::Full), matches!(self.kind, JoinKind::Right | JoinKind::Full));

        let (mut left_where, mut right_where, mut on_kept, mut after) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // ON: a condition on one side alone decides which of its rows take part in the join.
        let mut movable = true;
        for c in on {
            movable &= c.pure;
            match side(&c.expr, lw) {
                Side::Left if movable && !keeps_left && !self.lateral => left_where.push(c),
                Side::Right if movable && !keeps_right && !self.lateral => {
                    right_where.push(Cond { expr: Cow::Owned(on_right(&c.expr, lw)?), pure: true });
                }
                _ => on_kept.push(c),
            }
        }
        // WHERE, unless ON could fail on the rows it would spare it. The right side of a LATERAL
        // join runs once per left row, so a condition must not change how often.
        let mut movable = on_pure && !self.lateral;
        for c in filters {
            movable &= c.pure;
            match side(&c.expr, lw) {
                Side::Left if movable && !keeps_right => left_where.push(c),
                Side::Right if movable && !keeps_left => {
                    right_where.push(Cond { expr: Cow::Owned(on_right(&c.expr, lw)?), pure: true });
                }
                _ if movable && self.kind == JoinKind::Inner => on_kept.push(c),
                _ => after.push(c),
            }
        }

        // Every pair is tried before WHERE runs where that could be seen.
        let (after, at_end) = if on_pure && !self.lateral { (after, Vec::new()) } else { (Vec::new(), after) };
        let mut rows = self.pairs(left_where, right_where, &on_kept, &after, ctx)?;
        keep_where(&mut rows, &at_end, ctx)?;
        Ok(rows)
    }

    /// The joined rows: `left_where` and `right_where` apply to the sides, `on` to each pair and
    /// `after` to each output row.
    fn pairs(
        &self,
        left_where: Vec<Cond<'p>>,
        right_where: Vec<Cond<'p>>,
        on: &[Cond<'p>],
        after: &[Cond<'p>],
        ctx: &EvalCtx,
    ) -> SqlResult<Vec<Row>> {
        let left = run_where(self.left, left_where, ctx)?;
        if self.lateral {
            return self.nested(&left, None, on, after, ctx);
        }
        // A catalog relation is joined in place: its rows are tested as they are found.
        let in_place = match self.right {
            Rel::Virtual { rows } if rows.fixed && matches!(self.kind, JoinKind::Inner | JoinKind::Left) => Some(*rows),
            _ => None,
        };
        // Unless a condition pins the OID of its row.
        let by_oid = match in_place {
            Some(rows) if !left.is_empty() => keyed(rows, &right_where, ctx)?,
            _ => None,
        };
        if in_place.is_none()
            && let Some(found) = self.keyed(&left, &right_where, on, ctx)?
        {
            let (right, found) = found;
            return self.matched(&left, &right, &found, &right_where, on, after, ctx);
        }
        let (right, right_where) = match in_place {
            Some(_) if left.is_empty() => return Ok(Vec::new()),
            _ if let Some(rows) = by_oid => (RightRows::Own(rows), Vec::new()),
            Some(rows) => (RightRows::Catalog(ctx.catalog_cache.relation(rows, ctx)?), right_where),
            None => (RightRows::Own(run_where(self.right, right_where, ctx)?), Vec::new()),
        };
        match self.lookups(&left, &right, on, ctx)? {
            Some(found) => self.matched(&left, right.rows(), &found, &right_where, on, after, ctx),
            None if right_where.is_empty() => self.nested(&left, Some(right.rows()), on, after, ctx),
            None => {
                let mut rows = right.rows().to_vec();
                keep_where(&mut rows, &right_where, ctx)?;
                self.nested(&left, Some(&rows), on, after, ctx)
            }
        }
    }

    /// The right rows of an inner or left join with a table, looked up by key for each left row
    /// (#421) when pure equalities of `on` give the right side's key columns and its own
    /// conditions do not already: the rows [`Join::lookups`] would match, without reading the
    /// rest of the table.
    fn keyed(&self, left: &[Row], right_where: &[Cond], on: &[Cond], ctx: &EvalCtx) -> SqlResult<Option<crate::keyscan::Matches>> {
        let Some(scan) = Scan::of(self.right) else { return Ok(None) };
        if !matches!(self.kind, JoinKind::Inner | JoinKind::Left) || crate::keyscan::keyed_by(&scan, right_where, ctx) {
            return Ok(None);
        }
        let mut keys = Vec::new();
        for c in on.iter().take_while(|c| c.pure) {
            let Some((a, b)) = equality(&c.expr) else { continue };
            match (a, b) {
                (Expr::Col(j), l) | (l, Expr::Col(j)) if *j >= self.lw && side(l, self.lw) == Side::Left => keys.push((j - self.lw, l)),
                _ => {}
            }
        }
        if keys.is_empty() {
            return Ok(None);
        }
        crate::keyscan::joined(&scan, left, &keys, ctx)
    }

    /// For each left row, the right rows an equality in `on` may match; None when there is no
    /// such equality or its values cannot be matched by hash.
    fn lookups(&self, left: &[Row], right: &RightRows, on: &[Cond], ctx: &EvalCtx) -> SqlResult<Option<Vec<Vec<usize>>>> {
        let mut best: Option<(Rc<Index>, &Expr)> = None;
        for c in on.iter().take_while(|c| c.pure) {
            let Some((a, b)) = equality(&c.expr) else { continue };
            let (l, r) = match (side(a, self.lw), side(b, self.lw)) {
                (Side::Left, Side::Right) => (a, b),
                (Side::Right, Side::Left) => (b, a),
                _ => continue,
            };
            let index = match (right, r) {
                (RightRows::Catalog(relation), Expr::Col(i)) => relation.index(i - self.lw),
                _ => {
                    let key = on_right(r, self.lw)?;
                    let keys = right.rows().iter().map(|row| eval(&key, row, ctx)).collect::<SqlResult<Vec<_>>>()?;
                    Index::build(keys.iter().map(Some)).map(Rc::new)
                }
            };
            if let Some(index) = index
                && best.as_ref().is_none_or(|(b, _)| b.distinct() < index.distinct())
            {
                best = Some((index, l));
            }
        }
        let Some((index, key)) = best else { return Ok(None) };
        let mut found = Vec::with_capacity(left.len());
        for l in left {
            let Some(rows) = index.get(&eval(key, l, ctx)?) else { return Ok(None) };
            found.push(rows.to_vec());
        }
        Ok(Some(found))
    }

    /// Joins each left row with the right rows found for it.
    #[allow(clippy::too_many_arguments)]
    fn matched(
        &self,
        left: &[Row],
        right: &[Row],
        found: &[Vec<usize>],
        right_where: &[Cond],
        on: &[Cond],
        after: &[Cond],
        ctx: &EvalCtx,
    ) -> SqlResult<Vec<Row>> {
        let mut out = Output { join: self, rows: Vec::new(), right_matched: vec![false; right.len()], after, ctx };
        for (l, found) in left.iter().zip(found) {
            let mut matched = false;
            for &ri in found {
                if holds(right_where, &right[ri], ctx)? && out.pair(l, &right[ri], on)? {
                    matched = true;
                    out.right_matched[ri] = true;
                }
            }
            out.end_left(l, matched)?;
        }
        out.end(Some(right))
    }

    /// Joins every left row with every right row: those given or, for a LATERAL join, those the
    /// right side has for the left row.
    fn nested(&self, left: &[Row], right: Option<&[Row]>, on: &[Cond], after: &[Cond], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
        let mut out = Output { join: self, rows: Vec::new(), right_matched: vec![false; right.map_or(0, <[Row]>::len)], after, ctx };
        for l in left {
            let lateral;
            let rows = match right {
                Some(r) => r,
                None => {
                    lateral = run(self.right, &ctx.child(l))?;
                    &lateral
                }
            };
            let mut matched = false;
            for (ri, r) in rows.iter().enumerate() {
                if out.pair(l, r, on)? {
                    matched = true;
                    if let Some(m) = out.right_matched.get_mut(ri) {
                        *m = true;
                    }
                }
            }
            out.end_left(l, matched)?;
        }
        out.end(right)
    }
}

/// A join's output rows, after the conditions that apply to them.
struct Output<'j> {
    join: &'j Join<'j>,
    rows: Vec<Row>,
    right_matched: Vec<bool>,
    after: &'j [Cond<'j>],
    ctx: &'j EvalCtx<'j>,
}

impl Output<'_> {
    fn push(&mut self, row: Row) -> SqlResult<()> {
        if holds(self.after, &row, self.ctx)? {
            self.rows.push(row);
        }
        Ok(())
    }

    /// Adds the pair if it meets `on`; says whether it does.
    fn pair(&mut self, l: &Row, r: &Row, on: &[Cond]) -> SqlResult<bool> {
        self.ctx.txn.check_interrupts()?;
        let mut row = Vec::with_capacity(self.join.lw + self.join.rw);
        row.extend_from_slice(l);
        row.extend_from_slice(r);
        let ok = holds(on, &row, self.ctx)?;
        if ok {
            self.push(row)?;
        }
        Ok(ok)
    }

    /// Adds the NULL-extended row of a left row without a match, if the join keeps it.
    fn end_left(&mut self, l: &Row, matched: bool) -> SqlResult<()> {
        if matched || !matches!(self.join.kind, JoinKind::Left | JoinKind::Full) {
            return Ok(());
        }
        let mut row = l.clone();
        row.extend(std::iter::repeat_n(Value::Null, self.join.rw));
        self.push(row)
    }

    /// Adds the NULL-extended rows of the right rows without a match, if the join keeps them.
    fn end(mut self, right: Option<&[Row]>) -> SqlResult<Vec<Row>> {
        if matches!(self.join.kind, JoinKind::Right | JoinKind::Full) {
            for (ri, r) in right.unwrap_or_default().iter().enumerate() {
                if !self.right_matched[ri] {
                    let mut row: Row = std::iter::repeat_n(Value::Null, self.join.lw).collect();
                    row.extend_from_slice(r);
                    self.push(row)?;
                }
            }
        }
        Ok(self.rows)
    }
}
