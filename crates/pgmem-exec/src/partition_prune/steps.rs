//! Pruning one partitioning level the way PostgreSQL 18's planner does: it folds constants,
//! bound parameters (in a custom plan) and immutable arithmetic on them into constants, pushes
//! `NOT` into its argument (`eval_const_expressions`, `negate_clause`), and then
//! `gen_partprune_steps` / `get_matching_partitions` (partprune.c) pick the partitions from the
//! WHERE clause's comparisons with the key.
//!
//! The key space is cut into cells: a list partition's values (one cell each), or the spans
//! between consecutive range bounds, and NULL. A comparison of the key with a value (`=`, `<`,
//! `<=`, `>`, `>=`, `<>` on a list level, `IN`, `NOT IN`, `op ANY / ALL (array)`, `BETWEEN`,
//! `IS [NOT] NULL`) reaches the cells it can match; `AND` intersects the cells, `OR` unites
//! them, a NULL comparison reaches nothing, and anything else reaches every partition. NULL
//! goes to the list partition for NULL, else to the default partition. The default partition
//! is reached by a span no other partition has, by `=` with a value no list partition holds,
//! and by every range or `<>` on list partitions (PostgreSQL lacks proof that a list covers a
//! range). Comparisons are dense, as PostgreSQL's: `k > 9` reaches `FROM (0) TO (10)`.
//!
//! Folding fails as PostgreSQL's does (`integer out of range` for `11 * 2147483647`), before
//! any partition is locked.

use super::fold::unpadded;
use super::{constant, key_value};
use crate::partition::KeyOrder;
use pgmem_catalog::{Catalog, ColumnDef, PartitionBound, PartitionStrategy, RangeDatum};
use pgmem_ir::{AnyAllRight, Expr, Literal};
use pgmem_types::datetime::{DATE_INFINITY, DATE_NEG_INFINITY, TS_INFINITY, TS_NEG_INFINITY, USECS_PER_DAY};
use pgmem_types::{SqlError, SqlResult, Type, Value, compare_values};
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Op {
    pub(super) fn parse(op: &str) -> Option<Op> {
        Some(match op {
            "=" => Op::Eq,
            "<>" | "!=" => Op::Ne,
            "<" => Op::Lt,
            "<=" => Op::Le,
            ">" => Op::Gt,
            ">=" => Op::Ge,
            _ => return None,
        })
    }

    /// The operator with its operands swapped (`2 < k` is `k > 2`).
    pub(super) fn commuted(self) -> Op {
        match self {
            Op::Eq | Op::Ne => self,
            Op::Lt => Op::Gt,
            Op::Le => Op::Ge,
            Op::Gt => Op::Lt,
            Op::Ge => Op::Le,
        }
    }

    /// The negator (`NOT k < 2` is `k >= 2`).
    pub(super) fn negated(self) -> Op {
        match self {
            Op::Eq => Op::Ne,
            Op::Ne => Op::Eq,
            Op::Lt => Op::Ge,
            Op::Le => Op::Gt,
            Op::Gt => Op::Le,
            Op::Ge => Op::Lt,
        }
    }
}

/// The cells of one level and the partition (index into the level's partitions) of each.
enum Cells {
    List {
        values: Vec<(Value, usize)>,
        null: Option<usize>,
    },
    /// `bounds` sorted; cell `i` spans from `bounds[i - 1]` (none: below all) to `bounds[i]`
    /// (none: above all), so there are `bounds.len() + 1` cells.
    Range {
        bounds: Vec<Value>,
        owners: Vec<Option<usize>>,
    },
}

/// What a clause reaches: cells, NULL, and (list levels) the values no list partition holds.
#[derive(Clone)]
struct Hit {
    cells: Vec<bool>,
    null: bool,
    default: bool,
}

/// A value a comparison is made with: known (of the key's type, or a timestamp for a date key),
/// NULL, or not known before the statement runs.
pub(super) enum Operand {
    Value(Value),
    Null,
    Unknown,
}

/// Whether a clause (negated when the flag is set) refutes a partition's constraint.
pub(super) type Refute<'a> = &'a dyn Fn(&Expr, bool) -> SqlResult<bool>;

pub(super) struct Level<'a> {
    fold: Fold<'a>,
    qualifier: &'a str,
    col: &'a ColumnDef,
    /// The order of the key; `cells` hold their values as they compare in it.
    order: KeyOrder,
    cells: Cells,
    default: Option<usize>,
    /// For a partition that is partitioned: whether a clause (negated) refutes its partition
    /// constraint (`predicate_refuted_by`).
    refute: Option<Refute<'a>>,
}

/// Folds constant expressions as the planner does (`eval_const_expressions`), with the values
/// bound for the execution.
#[derive(Clone, Copy)]
pub(super) struct Fold<'a> {
    pub(super) catalog: &'a Catalog,
    pub(super) params: &'a [Value],
    /// Their types, declared by the client or inferred (empty: not known).
    pub(super) types: &'a [Type],
}

/// Whether `e` names column `col` of the table read as `qualifier`.
pub(super) fn names(e: &Expr, qualifier: &str, col: &ColumnDef) -> bool {
    match e {
        Expr::Column(path) => match path.as_slice() {
            [name] => *name == col.name,
            [q, name] => q == qualifier && *name == col.name,
            _ => false,
        },
        _ => false,
    }
}

pub(super) fn cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Date(d), Value::Timestamp(t)) => date_cmp_timestamp(*d, *t),
        (Value::Timestamp(t), Value::Date(d)) => date_cmp_timestamp(*d, *t).reverse(),
        _ => compare_values(a, b).unwrap_or(Ordering::Equal),
    }
}

/// `date_cmp_timestamp_internal`: a date is its midnight, also one past the last timestamp,
/// which is still below infinity.
fn date_cmp_timestamp(d: i32, t: i64) -> Ordering {
    let midnight = match d {
        DATE_INFINITY => i128::MAX,
        DATE_NEG_INFINITY => i128::MIN,
        d => i128::from(d) * i128::from(USECS_PER_DAY),
    };
    let t = match t {
        TS_INFINITY => i128::MAX,
        TS_NEG_INFINITY => i128::MIN,
        t => i128::from(t),
    };
    midnight.cmp(&t)
}

/// The cells of range partitions with one key column; None for several.
fn range_cells(bounds: &[PartitionBound]) -> Option<Cells> {
    let single = |d: &[RangeDatum]| match d {
        [d] => Some(d.clone()),
        _ => None,
    };
    let mut spans = Vec::new();
    for (i, b) in bounds.iter().enumerate() {
        if let PartitionBound::Range { from, to } = b {
            spans.push((single(from)?, single(to)?, i));
        }
    }
    let mut finite: Vec<Value> = spans
        .iter()
        .flat_map(|(f, t, _)| [f, t])
        .filter_map(|d| match d {
            RangeDatum::Value(v) => Some(v.clone()),
            _ => None,
        })
        .collect();
    finite.sort_by(cmp);
    finite.dedup_by(|a, b| cmp(a, b) == Ordering::Equal);
    // A cell belongs to the partition whose span holds its lower end (below every bound for
    // the first cell): from at or below it, to above it.
    let owners = (0..=finite.len())
        .map(|c| {
            let low = c.checked_sub(1).map(|i| &finite[i]);
            spans
                .iter()
                .find(|(f, t, _)| {
                    let from_ok = match (f, low) {
                        (RangeDatum::MinValue, _) => true,
                        (RangeDatum::Value(f), Some(l)) => cmp(f, l) != Ordering::Greater,
                        (RangeDatum::Value(_) | RangeDatum::MaxValue, None) | (RangeDatum::MaxValue, Some(_)) => false,
                    };
                    let to_ok = match (t, low) {
                        (RangeDatum::MaxValue, _) | (RangeDatum::Value(_), None) => true,
                        (RangeDatum::Value(t), Some(l)) => cmp(t, l) == Ordering::Greater,
                        (RangeDatum::MinValue, _) => false,
                    };
                    from_ok && to_ok
                })
                .map(|(_, _, i)| *i)
        })
        .collect();
    Some(Cells::Range { bounds: finite, owners })
}

impl<'a> Level<'a> {
    /// The level of a single-column list or range key `col` over the partitions' bounds; None
    /// for anything else (hash, several columns).
    pub(super) fn new(
        fold: Fold<'a>,
        qualifier: &'a str,
        strategy: PartitionStrategy,
        col: &'a ColumnDef,
        bounds: &[&PartitionBound],
        order: KeyOrder,
    ) -> Option<Level<'a>> {
        let bounds: Vec<PartitionBound> = bounds.iter().map(|b| order.bound(b)).collect();
        let default = bounds.iter().position(|b| *b == PartitionBound::Default);
        let cells = match strategy {
            PartitionStrategy::List => {
                let mut values = Vec::new();
                let mut null = None;
                for (i, b) in bounds.iter().enumerate() {
                    if let PartitionBound::List(items) = b {
                        for v in items {
                            if v.is_null() {
                                null = Some(i);
                            } else {
                                values.push((v.clone(), i));
                            }
                        }
                    }
                }
                Cells::List { values, null }
            }
            PartitionStrategy::Range => range_cells(&bounds)?,
            PartitionStrategy::Hash => return None,
        };
        Some(Level { fold, qualifier, col, order, cells, default, refute: None })
    }

    /// The level of a partition that is itself partitioned, with the refutation of its
    /// partition constraint.
    pub(super) fn with_refute(mut self, refute: Option<Refute<'a>>) -> Self {
        self.refute = refute;
        self
    }

    /// The partitions (indexes) rows satisfying `selection` can be in.
    pub(super) fn reached(&self, selection: &Expr, partitions: usize) -> SqlResult<Vec<usize>> {
        let Some(hit) = self.clause(selection, false)? else { return Ok((0..partitions).collect()) };
        let mut out: Vec<usize> = Vec::new();
        let mut default = hit.default;
        match &self.cells {
            Cells::List { values, null } => {
                out.extend(values.iter().zip(&hit.cells).filter(|(_, on)| **on).map(|((_, p), _)| *p));
                match null {
                    Some(p) if hit.null => out.push(*p),
                    None if hit.null => default = true,
                    _ => {}
                }
            }
            Cells::Range { owners, .. } => {
                default |= hit.null;
                for (owner, on) in owners.iter().zip(&hit.cells) {
                    match (owner, on) {
                        (Some(p), true) => out.push(*p),
                        (None, true) => default = true,
                        _ => {}
                    }
                }
            }
        }
        out.extend(self.default.filter(|_| default));
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    fn cell_count(&self) -> usize {
        match &self.cells {
            Cells::List { values, .. } => values.len(),
            Cells::Range { owners, .. } => owners.len(),
        }
    }

    fn nothing(&self) -> Hit {
        Hit { cells: vec![false; self.cell_count()], null: false, default: false }
    }

    fn is_key(&self, e: &Expr) -> bool {
        names(e, self.qualifier, self.col)
    }

    /// Whether `e` is the key and the key a boolean, so that it is a condition itself.
    fn is_flag(&self, e: &Expr) -> bool {
        self.col.ty.base() == Type::Bool && self.is_key(e)
    }

    /// What a clause reaches (None: every partition), or with `neg` what its negation reaches.
    /// Both sides of `AND` and `OR` are folded, as the planner folds the whole clause.
    fn clause(&self, e: &Expr, neg: bool) -> SqlResult<Option<Hit>> {
        // A constant clause: NULL or false reaches nothing (a contradiction), true everything.
        if let Some(t) = self.fold.truth(e)? {
            return Ok(match t {
                Some(t) if t != neg => None,
                _ => Some(self.nothing()),
            });
        }
        Ok(match e {
            Expr::And(a, b) | Expr::Or(a, b) => {
                if self.fold.stops(a, matches!(e, Expr::And(..)))? {
                    // The planner folds no argument after it, so `b`'s errors do not count.
                    return self.clause(a, neg);
                }
                let (x, y) = (self.clause(a, neg)?, self.clause(b, neg)?);
                if matches!(e, Expr::And(..)) != neg {
                    if self.null_contradiction(e, neg)? {
                        return Ok(Some(self.nothing()));
                    }
                    match (x, y) {
                        (Some(x), Some(y)) => Some(and(x, &y)),
                        (x, None) => x,
                        (None, y) => y,
                    }
                } else {
                    // An argument without a step for the key is left out when it refutes the
                    // partition constraint; with every argument left out the OR prunes nothing.
                    let skip = |arm: &Expr, hit: &Option<Hit>| -> SqlResult<bool> {
                        Ok(hit.is_none() && self.refute.map(|r| r(arm, neg)).transpose()?.unwrap_or(false))
                    };
                    match (skip(a, &x)?, skip(b, &y)?) {
                        (true, true) => None,
                        (true, false) => y,
                        (false, true) => x,
                        (false, false) => x.zip(y).map(|(x, y)| or(x, &y)),
                    }
                }
            }
            Expr::Not(x) => self.clause(x, !neg)?,
            // A key of type boolean: `k`, `NOT k` (`match_boolean_partition_clause`).
            e if self.is_flag(e) => self.compare(Op::Eq, &Operand::Value(Value::Bool(!neg))),
            Expr::IsBool { expr, value: Some(v), negated } if self.is_flag(expr) => {
                let is = |v: bool| self.compare(Op::Eq, &Operand::Value(Value::Bool(v)));
                // `k IS NOT TRUE` is `k = false OR k IS NULL`.
                if *negated == neg { is(*v) } else { is(!*v).map(|h| or(h, &self.null_hit())) }
            }
            Expr::Binary { op, left, right } => match Op::parse(op) {
                Some(op) if self.is_key(left) => {
                    let o = self.operand(right)?;
                    self.compare_one(if neg { op.negated() } else { op }, o)
                }
                Some(op) if self.is_key(right) => {
                    let o = self.operand(left)?;
                    let op = op.commuted();
                    self.compare_one(if neg { op.negated() } else { op }, o)
                }
                _ => None,
            },
            Expr::InList { expr, list, negated } if self.is_key(expr) => {
                let not_in = *negated != neg;
                let mut operands = self.fold.listed(self.col, list)?;
                match operands.as_slice() {
                    // `k IN (x)` is `k = x` (`transformAExprIn`).
                    [_] => operands.pop().and_then(|one| self.compare_one(if not_in { Op::Ne } else { Op::Eq }, one)),
                    _ if not_in => self.any(Op::Ne, operands, true),
                    _ => self.any(Op::Eq, operands, false),
                }
            }
            Expr::AnyAll { left, op, right: AnyAllRight::Array(array), all } if self.is_key(left) => {
                let Some(op) = Op::parse(op) else { return Ok(None) };
                // `NOT (k op ANY (a))` is `k negator ALL (a)`.
                let (op, all) = if neg { (op.negated(), !*all) } else { (op, *all) };
                let operands = match &**array {
                    Expr::Array(items) if Fold::by_element(self.col) => self.fold.elements(self.col, items)?,
                    // An unknown-typed literal takes the array type of the key.
                    Expr::Literal(Literal::String(s)) => {
                        let mut flat = Vec::new();
                        flatten(&pgmem_types::text::parse_array(s, &self.col.ty.base())?, &mut flat);
                        flat.into_iter().map(|v| self.typed(v)).collect()
                    }
                    other => match self.fold.array(self.col, other)? {
                        None => return Ok(None),
                        // `<>` prunes list partitions only, before a NULL counts.
                        Some(Value::Null) if op == Op::Ne && matches!(self.cells, Cells::Range { .. }) => return Ok(None),
                        Some(Value::Null) => return Ok(Some(self.nothing())),
                        Some(Value::Array(items) | Value::BoundedArray(_, items)) => {
                            let mut flat = Vec::new();
                            flatten(&items, &mut flat);
                            flat.into_iter().map(|v| self.typed(v)).collect()
                        }
                        Some(_) => return Ok(None),
                    },
                };
                self.any(op, operands, all)
            }
            Expr::Between { expr, low, high, negated, symmetric } if self.is_key(expr) => {
                let (low, high) = (self.operand(low)?, self.operand(high)?);
                let inside = |l: &Operand, h: &Operand| Some(and(self.compare(Op::Ge, l)?, &self.compare(Op::Le, h)?));
                // `NOT BETWEEN l AND h` is `k < l OR k > h`.
                let outside = |l: &Operand, h: &Operand| Some(or(self.compare(Op::Lt, l)?, &self.compare(Op::Gt, h)?));
                match (*negated != neg, *symmetric) {
                    (false, false) => inside(&low, &high),
                    (false, true) => inside(&low, &high).zip(inside(&high, &low)).map(|(x, y)| or(x, &y)),
                    (true, false) => outside(&low, &high),
                    (true, true) => match (outside(&low, &high), outside(&high, &low)) {
                        (Some(x), Some(y)) => Some(and(x, &y)),
                        (x, None) => x,
                        (None, y) => y,
                    },
                }
            }
            Expr::IsNull { expr, negated } if self.is_key(expr) => {
                Some(if *negated == neg { self.null_hit() } else { self.not_null_hit() })
            }
            _ => None,
        })
    }

    /// Whether an ANDed list (`e`, negated when `neg`) has `key IS NULL` and also `key IS NOT
    /// NULL` or a strict comparison of the key with a constant (`=`, `<`, ..., on a list level
    /// `<>`): `gen_partprune_steps_internal` takes that for a contradiction. Only clauses of
    /// the list itself count, not those inside an OR in it (another call there).
    fn null_contradiction(&self, e: &Expr, neg: bool) -> SqlResult<bool> {
        let mut list = Vec::new();
        and_list(e, neg, &mut list);
        let (mut null, mut other) = (false, false);
        for (c, neg) in list {
            match c {
                Expr::IsNull { expr, negated } if self.is_key(expr) => {
                    if *negated == neg {
                        null = true;
                    } else {
                        other = true;
                    }
                }
                c if self.is_flag(c) => other = true,
                Expr::Binary { op, left, right } if let Some(op) = Op::parse(op) => {
                    let with = if self.is_key(left) {
                        right
                    } else if self.is_key(right) {
                        left
                    } else {
                        continue;
                    };
                    let ne = (op == Op::Ne) != neg;
                    if (!ne || matches!(self.cells, Cells::List { .. })) && matches!(self.operand(with)?, Operand::Value(_)) {
                        other = true;
                    }
                }
                Expr::InList { expr, list, negated } if list.len() == 1 && self.is_key(expr) => {
                    let ne = *negated != neg;
                    if (!ne || matches!(self.cells, Cells::List { .. })) && matches!(self.operand(&list[0])?, Operand::Value(_)) {
                        other = true;
                    }
                }
                _ => {}
            }
        }
        Ok(null && other)
    }

    /// `key IS NULL`: the partition for NULL, else the default partition, which from then on
    /// counts as the default reached (`scan_default`: a later `AND` with `k <> 2`, which
    /// reaches the default partition too, keeps it).
    fn null_hit(&self) -> Hit {
        match &self.cells {
            Cells::List { null: Some(_), .. } => Hit { null: true, ..self.nothing() },
            _ => Hit { default: true, ..self.nothing() },
        }
    }

    /// `key IS NOT NULL`: every partition but the one for NULL (with the default partition, as
    /// `get_matching_list_bounds` / `get_matching_range_bounds` take it for no values).
    fn not_null_hit(&self) -> Hit {
        Hit { cells: vec![true; self.cell_count()], null: false, default: true }
    }

    /// `key op ANY / ALL (operands)`: NULL elements are skipped for ANY and make ALL reach
    /// nothing; no element left reaches every partition (`match_clause_to_partition_key`), nor
    /// does `<>` on a range level prune, whatever the elements.
    fn any(&self, op: Op, operands: Vec<Operand>, all: bool) -> Option<Hit> {
        if op == Op::Ne && matches!(self.cells, Cells::Range { .. }) {
            return None;
        }
        let mut hits = Vec::new();
        for o in operands {
            match o {
                Operand::Null if all => return Some(self.nothing()),
                Operand::Null => {}
                o => hits.push(self.compare(op, &o)?),
            }
        }
        let mut hits = hits.into_iter();
        let first = hits.next()?;
        Some(hits.fold(first, |acc, h| if all { and(acc, &h) } else { or(acc, &h) }))
    }

    /// A comparison that is a clause of its own: `k <> true` is `NOT k` to the planner
    /// (`simplify_boolean_equality`).
    fn compare_one(&self, op: Op, with: Operand) -> Option<Hit> {
        let (op, with) = flag_equality(op, with);
        self.compare(op, &with)
    }

    fn compare(&self, op: Op, with: &Operand) -> Option<Hit> {
        let v = match with {
            Operand::Value(v) => &self.order.value(0, v),
            Operand::Null => return Some(self.nothing()),
            Operand::Unknown => return None,
        };
        let holds = |c: Ordering| match op {
            Op::Eq => c == Ordering::Equal,
            Op::Ne => c != Ordering::Equal,
            Op::Lt => c == Ordering::Less,
            Op::Le => c != Ordering::Greater,
            Op::Gt => c == Ordering::Greater,
            Op::Ge => c != Ordering::Less,
        };
        Some(match &self.cells {
            Cells::List { values, .. } => {
                let cells: Vec<bool> = values.iter().map(|(x, _)| holds(cmp(x, v))).collect();
                let default = op != Op::Eq || !cells.contains(&true);
                Hit { cells, null: false, default }
            }
            // `<>` prunes list partitions only.
            Cells::Range { .. } if op == Op::Ne => return None,
            Cells::Range { bounds, .. } => {
                let cells = (0..=bounds.len())
                    .map(|c| {
                        let low = c.checked_sub(1).map(|i| &bounds[i]);
                        let high = bounds.get(c);
                        // Some x with low <= x < high and x op v (dense, as PostgreSQL compares).
                        let above_low = |strict: bool| {
                            low.is_none_or(|l| if strict { cmp(l, v) == Ordering::Less } else { cmp(l, v) != Ordering::Greater })
                        };
                        let below_high = || high.is_none_or(|h| cmp(h, v) == Ordering::Greater);
                        match op {
                            Op::Eq => above_low(false) && below_high(),
                            Op::Lt => above_low(true),
                            Op::Le => above_low(false),
                            Op::Gt | Op::Ge | Op::Ne => below_high(),
                        }
                    })
                    .collect();
                Hit { cells, null: false, default: false }
            }
        })
    }

    fn operand(&self, e: &Expr) -> SqlResult<Operand> {
        self.fold.operand(self.col, e)
    }

    fn typed(&self, v: Value) -> Operand {
        Fold::typed(self.col, v)
    }
}

/// Whether `e` names a column.
fn names_column(e: &Expr) -> bool {
    let mut column = false;
    e.walk(&mut |x| column |= matches!(x, Expr::Column(_)));
    column
}

impl Fold<'_> {
    /// Whether the arguments of an AND (`and`) or OR that `e` flattens into end the folding
    /// of the ones after it: AND stops at a false argument, OR at a true one
    /// (`simplify_and_arguments`, `simplify_or_arguments`).
    pub(super) fn stops(&self, e: &Expr, and: bool) -> SqlResult<bool> {
        match e {
            Expr::And(a, b) if and => Ok(self.stops(a, and)? || self.stops(b, and)?),
            Expr::Or(a, b) if !and => Ok(self.stops(a, and)? || self.stops(b, and)?),
            _ => Ok(matches!(self.truth(e)?, Some(Some(t)) if t != and)),
        }
    }

    /// The value of a clause that folds to a constant (`NULL`, `1 = 0`, `v > NULL`): Some(None)
    /// for NULL, None when it is not constant.
    pub(super) fn truth(&self, e: &Expr) -> SqlResult<Option<Option<bool>>> {
        if super::joins::folds_to_null(e) {
            return Ok(Some(None));
        }
        let truth = match e {
            Expr::Literal(Literal::Bool(b)) => Some(Some(*b)),
            // Their arguments are folded one by one.
            Expr::And(..) | Expr::Or(..) | Expr::Not(_) => return Ok(None),
            Expr::Binary { op, left, right } => match Op::parse(op) {
                Some(op) => match (self.scalar(left)?, self.scalar(right)?) {
                    (Some(a), Some(b)) if a.is_null() || b.is_null() => Some(None),
                    (Some(a), Some(b)) => compare_values(&a, &b).ok().map(|c| {
                        Some(match op {
                            Op::Eq => c == Ordering::Equal,
                            Op::Ne => c != Ordering::Equal,
                            Op::Lt => c == Ordering::Less,
                            Op::Le => c != Ordering::Greater,
                            Op::Gt => c == Ordering::Greater,
                            Op::Ge => c != Ordering::Less,
                        })
                    }),
                    _ => None,
                },
                None => None,
            },
            _ => None,
        };
        if truth.is_some() {
            return Ok(truth);
        }
        Ok(match self.immutable_value(e)? {
            Some(Value::Bool(b)) => Some(Some(b)),
            Some(Value::Null) => Some(None),
            _ => None,
        })
    }

    /// The value an expression compares key column `col` with.
    pub(super) fn operand(&self, col: &ColumnDef, e: &Expr) -> SqlResult<Operand> {
        if let Some(v) = constant(col, e) {
            return Ok(Operand::Value(v));
        }
        let key = col.ty.base();
        if key == Type::Bpchar {
            return Ok(self.padded_value(e)?.map_or(Operand::Unknown, |v| Self::typed(col, v)));
        }
        if self.padded_param(e) && key.is_string() {
            // `text = character` compares as text, `varchar = character` as character.
            let text = if key == Type::Text { self.padded_as_text(e)? } else { None };
            return Ok(text.map_or(Operand::Unknown, Operand::Value));
        }
        Ok(match self.scalar(e)? {
            // A date is compared with a timestamp as its midnight ([`cmp`]).
            Some(v @ Value::Timestamp(_)) if key == Type::Date => Operand::Value(v),
            Some(v) => Self::typed(col, v),
            None if key == Type::Text => self.padded_as_text(e)?.map_or(Operand::Unknown, Operand::Value),
            None => Operand::Unknown,
        })
    }

    /// The values `col IN (list)` compares key column `col` with. The elements of a list of
    /// several take the type they share with the key (`transformAExprIn`): a `text` among them is
    /// compared with a `character` key as one.
    pub(super) fn listed(&self, col: &ColumnDef, list: &[Expr]) -> SqlResult<Vec<Operand>> {
        if list.len() > 1 && matches!(col.ty.base(), Type::Date | Type::Timestamp | Type::Timestamptz) {
            return self.listed_times(col, list);
        }
        // Several constants compared with a `real` key are made `real`, `0.1` too.
        let real = col.ty.base() == Type::Float4 && list.len() > 1 && !self.doubles(list);
        list.iter()
            .map(|e| match self.operand(col, e)? {
                Operand::Value(v) if real => Ok(Operand::Value(crate::cast::cast_value(v, &Type::Float4, -1)?)),
                Operand::Unknown if list.len() > 1 && col.ty.base() == Type::Bpchar => {
                    Ok(self.scalar(e)?.map_or(Operand::Unknown, |v| Self::typed(col, unpadded(v))))
                }
                o => Ok(o),
            })
            .collect()
    }

    /// [`Fold::listed`] for several values and a date or time key. The untyped literals are read as
    /// the shared type. An element with a column is compared by itself, so it does not count.
    /// Beside a timestamptz the operator depends on the time zone, so the planner prunes by none
    /// of the elements, NULL ones included. Beside a timestamp a date key is compared as one.
    fn listed_times(&self, col: &ColumnDef, items: &[Expr]) -> SqlResult<Vec<Operand>> {
        let key = col.ty.base();
        // Every element is folded, also when none prunes, for its errors.
        let operands = items.iter().map(|e| self.operand(col, e)).collect::<SqlResult<Vec<_>>>()?;
        let listed: Vec<&Expr> = items.iter().filter(|e| !names_column(e)).collect();
        if listed.len() < 2 {
            return Ok(operands);
        }
        if self.not_constant(listed.iter().copied(), Some(&key))? {
            return Ok(items.iter().map(|_| Operand::Unknown).collect());
        }
        if key == Type::Timestamptz {
            return Ok(operands);
        }
        let mut timestamps = false;
        for e in listed.into_iter().filter(|e| !matches!(e, Expr::Literal(_))) {
            let unknown = match self.time_type_of(e)? {
                Some(Type::Timestamptz) => true,
                Some(Type::Timestamp) => {
                    timestamps = true;
                    false
                }
                Some(_) => false,
                // A NULL whose type is not known here may be of a wider one.
                None => matches!(self.scalar(e)?, Some(Value::Null)),
            };
            if unknown {
                return Ok(items.iter().map(|_| Operand::Unknown).collect());
            }
        }
        if timestamps && key == Type::Date { items.iter().map(|e| self.as_timestamp(e)).collect() } else { Ok(operands) }
    }

    /// Whether an array of `items` and type `ty` is no constant to the planner: an element is not
    /// one (`localtimestamp`, a column, a stable cast), or a date or timestamp is made a
    /// timestamptz. None of its elements prunes then, NULL ones and those under ALL included.
    fn not_constant<'e>(&self, items: impl Iterator<Item = &'e Expr>, ty: Option<&Type>) -> SqlResult<bool> {
        for e in items {
            let varies = match self.scalar(e)? {
                None => !self.calls_immutable(e)?,
                Some(Value::Date(_) | Value::Timestamp(_)) => ty == Some(&Type::Timestamptz),
                Some(_) => false,
            };
            if varies {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether `e` calls a user's immutable function with constants. The planner folds that and
    /// [`Fold::scalar`] does not.
    fn calls_immutable(&self, e: &Expr) -> SqlResult<bool> {
        let Expr::Function(f) = e else { return Ok(false) };
        let mut named = self.catalog.functions().filter(|u| u.name == f.name.base()).peekable();
        if named.peek().is_none() || named.any(|u| u.volatility != 'i') {
            return Ok(false);
        }
        for a in &f.args {
            if self.scalar(a)?.is_none() && !self.calls_immutable(a)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// An element of a list or an array of timestamps, for a date key. A date stays one: it
    /// compares as its midnight ([`cmp`]).
    fn as_timestamp(&self, e: &Expr) -> SqlResult<Operand> {
        if matches!(e, Expr::Literal(Literal::String(_))) {
            return Ok(super::constant_as(&Type::Timestamp, e).map_or(Operand::Unknown, Operand::Value));
        }
        Ok(match self.scalar(e)? {
            Some(Value::Null) => Operand::Null,
            Some(v @ (Value::Date(_) | Value::Timestamp(_))) => Operand::Value(v),
            _ => Operand::Unknown,
        })
    }

    /// The values `ARRAY[items]` compares key column `col` with. The array has one type, which
    /// its untyped literals are read as and which picks the operator: beside a date, also
    /// `NULL::date`, `'2024-01-01 13:00'` is a date, whatever the type of the key.
    ///
    /// None, which prunes nothing, when a NULL among them is a sub-array: `ARRAY[NULL::int[]]` is `{}`.
    pub(super) fn elements(&self, col: &ColumnDef, items: &[Expr]) -> SqlResult<Vec<Operand>> {
        let operands = self.typed_elements(col, items)?;
        let null = operands.iter().any(|o| matches!(o, Operand::Null));
        Ok(if null && self.stacks(items) { Vec::new() } else { operands })
    }

    /// [`Fold::elements`] with each item taken as an element of the array.
    fn typed_elements(&self, col: &ColumnDef, items: &[Expr]) -> SqlResult<Vec<Operand>> {
        let key = col.ty.base();
        if !matches!(key, Type::Date | Type::Timestamp | Type::Timestamptz) {
            return items.iter().map(|e| self.operand(col, e)).collect();
        }
        let ty = self.time_type(items)?;
        if self.not_constant(items.iter(), ty.as_ref())? || ty.is_none() && self.untyped_null(items)? {
            return Ok(items.iter().map(|_| Operand::Unknown).collect());
        }
        // The operators between timestamptz and the other two depend on the time zone, so the
        // planner prunes by none of the elements, NULL ones included.
        if ty.as_ref().is_some_and(|ty| (*ty == Type::Timestamptz) != (key == Type::Timestamptz)) {
            return Ok(items.iter().map(|_| Operand::Unknown).collect());
        }
        if key == Type::Date && ty == Some(Type::Timestamp) {
            return items.iter().map(|e| self.as_timestamp(e)).collect();
        }
        items
            .iter()
            .map(|e| match (e, &ty) {
                (Expr::Literal(Literal::String(_)), Some(ty)) => {
                    Ok(super::constant_as(ty, e).map_or(Operand::Unknown, |v| Self::typed(col, v)))
                }
                (Expr::Literal(Literal::String(_)), None) => Ok(Operand::Unknown),
                _ => self.operand(col, e),
            })
            .collect()
    }

    /// Whether an element folds to a NULL whose type is not known here. It may be a timestamptz,
    /// which makes the whole array one.
    fn untyped_null(&self, items: &[Expr]) -> SqlResult<bool> {
        for e in items.iter().filter(|e| !matches!(e, Expr::Literal(_))) {
            if matches!(self.scalar(e)?, Some(Value::Null)) && self.time_type_of(e)?.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The type of `ARRAY[items]` when it is a date or time one (`select_common_type`):
    /// timestamptz when an element is one, else timestamp, else date. Untyped literals do not
    /// count. None when it is another type or an element does not tell (a parameter bound to
    /// NULL).
    pub(super) fn time_type(&self, items: &[Expr]) -> SqlResult<Option<Type>> {
        let mut common = None;
        for e in items {
            if matches!(e, Expr::Literal(Literal::String(_) | Literal::Null)) {
                continue;
            }
            common = match (self.time_type_of(e)?, common) {
                (Some(Type::Timestamptz), _) | (Some(Type::Date | Type::Timestamp), Some(Type::Timestamptz)) => Some(Type::Timestamptz),
                (Some(Type::Timestamp), _) | (Some(Type::Date), Some(Type::Timestamp)) => Some(Type::Timestamp),
                (Some(Type::Date), _) => Some(Type::Date),
                _ => return Ok(None),
            };
        }
        Ok(common)
    }

    /// The date or time type of `e`, or of its elements when it is an array: that of a cast, of
    /// a value, or for a NULL the one the expression is bound with (`NULL::timestamptz + interval
    /// '1 day'`).
    fn time_type_of(&self, e: &Expr) -> SqlResult<Option<Type>> {
        if let Expr::Cast { ty, .. } | Expr::TypedString { ty, .. } = e {
            return Ok(crate::bind::resolve_type_name(self.catalog, ty).ok().and_then(|(t, _)| time_element(&t)));
        }
        Ok(match self.scalar(e)? {
            Some(Value::Date(_)) => Some(Type::Date),
            Some(Value::Timestamp(_)) => Some(Type::Timestamp),
            Some(Value::Timestamptz(_)) => Some(Type::Timestamptz),
            Some(Value::Null | Value::Array(_) | Value::BoundedArray(..)) => self.bound_type(e).and_then(|t| time_element(&t)),
            _ => None,
        })
    }

    /// The value of the array of `col op ANY / ALL (array)`, NULL included (None: not known, or its
    /// comparison with the key is not one the key is pruned by).
    pub(super) fn array(&self, col: &ColumnDef, e: &Expr) -> SqlResult<Option<Value>> {
        match col.ty.base() {
            Type::Bpchar => self.padded_value(e),
            Type::Float4 => self.real_array(e),
            _ if self.padded_param(e) => Ok(None),
            // The operators between timestamptz and the other two are stable: the planner prunes by
            // none of the elements, and not by a NULL array either.
            key @ (Type::Date | Type::Timestamp | Type::Timestamptz) => {
                let value = self.scalar(e)?;
                let ty = if value.is_some() { self.time_type_of(e)? } else { None };
                let stable = ty.is_some_and(|ty| (ty == Type::Timestamptz) != (key == Type::Timestamptz));
                Ok(value.filter(|_| !stable))
            }
            _ => self.scalar(e),
        }
    }

    /// Whether the elements of `ARRAY[...]` compare with key column `col` each on its own: with a
    /// `character` or `real` key the type of the whole array decides ([`Fold::array`]).
    pub(super) fn by_element(col: &ColumnDef) -> bool {
        !matches!(col.ty.base(), Type::Bpchar | Type::Float4)
    }

    /// Whether `ARRAY[items]` is of sub-arrays.
    fn stacks(&self, items: &[Expr]) -> bool {
        items.iter().any(|e| self.is_array(e, Vec::new(), &|_| None))
    }

    pub(super) fn typed(col: &ColumnDef, v: Value) -> Operand {
        if v.is_null() {
            return Operand::Null;
        }
        key_value(col, v).map_or(Operand::Unknown, Operand::Value)
    }

    /// An expression of constants and bound parameters as a value, as the planner folds it (None:
    /// not a constant, or a `character`, whose trailing spaces do not count).
    pub(super) fn scalar(&self, e: &Expr) -> SqlResult<Option<Value>> {
        match self.simple(e)? {
            Some(v) => Ok(Some(v)),
            // The elements of an array have been tried one by one.
            None if matches!(e, Expr::Array(_)) => Ok(None),
            None => Ok(match self.immutable_value(e)? {
                None => self.timestamptz_call(e)?,
                v => v,
            }),
        }
    }

    /// The value of a function of type timestamptz, which `fold` does not take, where its arguments
    /// give it: NULL for a strict one with a NULL argument, whatever its volatility
    /// (`date_trunc('day', NULL::timestamptz)`), and for `coalesce` its first constant that is not
    /// NULL, or NULL when it has nothing else.
    fn timestamptz_call(&self, e: &Expr) -> SqlResult<Option<Value>> {
        let Expr::Function(f) = e else { return Ok(None) };
        let coalesce = matches!(f.name.0.as_slice(), [n] if n == "coalesce");
        if !coalesce && !super::joins::strict_call(self.catalog, f) {
            return Ok(None);
        }
        let mut nulls = 0;
        for a in &f.args {
            match self.scalar(a)? {
                Some(Value::Null) => nulls += 1,
                // The planner evaluates nothing after a constant that is not NULL. An argument not
                // known here may be one: the errors of those after it are left to `fold`. A
                // constant of another type is converted by the time zone, so it is none.
                v if coalesce => return Ok(v.filter(|v| matches!(v, Value::Timestamptz(_)))),
                // Every argument of a strict function is folded, for its errors.
                _ => {}
            }
        }
        let null = (coalesce || nulls > 0) && self.bound_type(e).is_some_and(|t| t.base() == Type::Timestamptz);
        Ok(null.then_some(Value::Null))
    }

    /// [`Fold::scalar`] without the functions and operators of `fold`: literals, casts to
    /// integer, text, date and uuid types and their arrays, `ARRAY[...]`, unary
    /// minus, `+`, `-` and `*` on integers (typed as PostgreSQL types them, with its overflow
    /// errors). NULL propagates (the operators are strict). None for anything else.
    fn simple(&self, e: &Expr) -> SqlResult<Option<Value>> {
        Ok(match e {
            // Its trailing spaces count or not by what is done with it: `immutable` binds that.
            e if self.padded_param(e) => None,
            Expr::Param(n) => n.checked_sub(1).and_then(|i| self.params.get(i)).cloned(),
            Expr::Literal(Literal::Null) => Some(Value::Null),
            Expr::Literal(Literal::Integer(s)) => s.parse::<i64>().ok().map(|n| i32::try_from(n).map_or(Value::Int8(n), Value::Int4)),
            Expr::Literal(Literal::String(s)) => Some(Value::Text(s.clone())),
            Expr::Array(items) => {
                let mut values = Vec::with_capacity(items.len());
                for i in items {
                    match self.scalar(i)? {
                        Some(v) => values.push(v),
                        None => return Ok(None),
                    }
                }
                let nested = values.iter().any(|v| matches!(v, Value::Array(_) | Value::BoundedArray(..)));
                if nested || values.iter().any(Value::is_null) && self.stacks(items) {
                    // Shapes that differ fail when the statement runs.
                    crate::eval::stack_arrays(values).ok()
                } else {
                    Some(Value::Array(values))
                }
            }
            // `date '2024-01-01'` is the cast of the string.
            Expr::TypedString { ty, value } => self.cast(&Expr::Literal(Literal::String(value.clone())), ty)?,
            Expr::Cast { expr, ty } => self.cast(expr, ty)?,
            Expr::Unary { op, expr } if op.name() == "-" => match self.scalar(expr)? {
                Some(Value::Null) => Some(Value::Null),
                Some(v) => arith('-', &int_zero(&v), &v)?,
                None => None,
            },
            Expr::Binary { op, left, right } if matches!(op.as_str(), "+" | "-" | "*") => {
                let (a, b) = (self.scalar(left)?, self.scalar(right)?);
                match (a, b) {
                    (Some(a), Some(b)) if a.is_null() || b.is_null() => Some(Value::Null),
                    (Some(a), Some(b)) => arith(op.chars().next().unwrap_or('+'), &a, &b)?,
                    _ => None,
                }
            }
            _ => None,
        })
    }

    /// The value of `expr` cast to `ty`, a type [`Fold::scalar`] takes.
    fn cast(&self, expr: &Expr, ty: &pgmem_ir::TypeName) -> SqlResult<Option<Value>> {
        let Some(v) = self.scalar(expr)? else { return Ok(None) };
        let Ok((target, typmod)) = crate::bind::resolve_type_name(self.catalog, ty) else { return Ok(None) };
        let base = match &target {
            Type::Array(t) => &**t,
            t => t,
        };
        let folds = match base {
            Type::Int2 | Type::Int4 | Type::Int8 | Type::Uuid => true,
            Type::Text | Type::Varchar => !holds_time(&v),
            Type::Date | Type::Timestamp | Type::Timestamptz => v.is_null() || folds_to_time(expr, &v, base),
            _ => false,
        };
        if !folds || matches!(target, Type::Array(_)) && self.stable_array_cast(expr, base)? {
            return Ok(None);
        }
        if v.is_null() { Ok(Some(Value::Null)) } else { crate::cast::cast_value(v, &target, typmod).map(Some) }
    }

    /// Whether the cast of the array `expr` to one of `to` converts its elements by a cast that
    /// depends on settings. That is not a strict function, so the planner does not fold it for a
    /// NULL array either. The elements of `ARRAY[...]` are cast one by one.
    fn stable_array_cast(&self, expr: &Expr, to: &Type) -> SqlResult<bool> {
        if matches!(expr, Expr::Literal(_) | Expr::Array(_)) {
            return Ok(false);
        }
        let zoned = |t: &Type| *t == Type::Timestamptz;
        Ok(match (self.time_type_of(expr)?, time_element(to)) {
            (Some(from), Some(to)) => zoned(&from) != zoned(&to),
            (None, None) => false,
            // From or to text.
            _ => true,
        })
    }

    /// Whether `expr::ty`, which [`Fold::scalar`] does not take, is a cast of a value it takes that
    /// depends on settings. A cast to another type may be one the planner folds.
    pub(super) fn stable_cast(&self, expr: &Expr, ty: &pgmem_ir::TypeName) -> bool {
        let Ok((target, _)) = crate::bind::resolve_type_name(self.catalog, ty) else { return false };
        let base = match &target {
            Type::Array(t) => &**t,
            t => t,
        };
        matches!(base, Type::Text | Type::Varchar | Type::Date | Type::Timestamp | Type::Timestamptz)
            && matches!(self.scalar(expr), Ok(Some(_)))
    }
}

/// `ty`, or its element type when it is an array, if that is a date or timestamp type.
pub(super) fn time_element(ty: &Type) -> Option<Type> {
    let ty = ty.base();
    let ty = ty.element().map_or_else(|| ty.clone(), Type::base);
    matches!(ty, Type::Date | Type::Timestamp | Type::Timestamptz).then_some(ty)
}

/// Whether the planner folds the cast of `e`, whose value is `v`, to `ty`, a date or timestamp
/// type: an untyped literal (or an array of them) is read as one when the statement is parsed,
/// and the casts between date and timestamp are immutable. A cast from text, or from or to
/// timestamptz, depends on settings, so it is only stable.
fn folds_to_time(e: &Expr, v: &Value, ty: &Type) -> bool {
    match (e, v) {
        (Expr::Literal(Literal::String(_)), _) => true,
        (Expr::Array(items), Value::Array(values)) => items.iter().zip(values).all(|(e, v)| v.is_null() || folds_to_time(e, v, ty)),
        (_, Value::Timestamp(_) | Value::Date(_)) => *ty != Type::Timestamptz,
        (_, Value::Timestamptz(_)) => *ty == Type::Timestamptz,
        (_, Value::Array(values)) => values.iter().all(|v| v.is_null() || folds_to_time(&Expr::Param(0), v, ty)),
        _ => false,
    }
}

/// Whether `v` is a date or timestamp or an array with one: its text depends on `DateStyle`, so
/// the planner does not fold the cast to text.
fn holds_time(v: &Value) -> bool {
    match v {
        Value::Date(_) | Value::Timestamp(_) | Value::Timestamptz(_) => true,
        Value::Array(items) | Value::BoundedArray(_, items) => items.iter().any(holds_time),
        _ => false,
    }
}

/// `k <> b` with a boolean constant as `k = NOT b`; any other comparison as it is.
pub(super) fn flag_equality(op: Op, with: Operand) -> (Op, Operand) {
    match (op, with) {
        (Op::Ne, Operand::Value(Value::Bool(b))) => (Op::Eq, Operand::Value(Value::Bool(!b))),
        other => other,
    }
}

/// Zero of `v`'s integer type, for unary minus (`int4um` overflows like `0 - x`).
fn int_zero(v: &Value) -> Value {
    match v {
        Value::Int2(_) => Value::Int2(0),
        Value::Int8(_) => Value::Int8(0),
        _ => Value::Int4(0),
    }
}

/// `a op b` for integers, in the wider of the two types (`int4pl`, `int48mi`, ...), failing
/// with `22003` on overflow; None for other types.
fn arith(op: char, a: &Value, b: &Value) -> SqlResult<Option<Value>> {
    let width = |v: &Value| match v {
        Value::Int2(n) => Some((0, i64::from(*n))),
        Value::Int4(n) => Some((1, i64::from(*n))),
        Value::Int8(n) => Some((2, *n)),
        _ => None,
    };
    let (Some((wa, x)), Some((wb, y))) = (width(a), width(b)) else { return Ok(None) };
    let r = match op {
        '+' => x.checked_add(y),
        '-' => x.checked_sub(y),
        _ => x.checked_mul(y),
    };
    Ok(Some(match wa.max(wb) {
        0 => Value::Int2(r.and_then(|r| i16::try_from(r).ok()).ok_or_else(|| SqlError::out_of_range("smallint"))?),
        1 => Value::Int4(r.and_then(|r| i32::try_from(r).ok()).ok_or_else(|| SqlError::out_of_range("integer"))?),
        _ => Value::Int8(r.ok_or_else(|| SqlError::out_of_range("bigint"))?),
    }))
}

fn and(mut x: Hit, y: &Hit) -> Hit {
    x.cells.iter_mut().zip(&y.cells).for_each(|(a, b)| *a = *a && *b);
    x.null = x.null && y.null;
    x.default = x.default && y.default;
    x
}

fn or(mut x: Hit, y: &Hit) -> Hit {
    x.cells.iter_mut().zip(&y.cells).for_each(|(a, b)| *a = *a || *b);
    x.null = x.null || y.null;
    x.default = x.default || y.default;
    x
}

pub(super) fn flatten(items: &[Value], out: &mut Vec<Value>) {
    for v in items {
        match v {
            Value::Array(inner) | Value::BoundedArray(_, inner) => flatten(inner, out),
            v => out.push(v.clone()),
        }
    }
}

/// The clauses of an ANDed list (`AND`, or under `NOT` an `OR`), with whether each is negated.
fn and_list<'e>(e: &'e Expr, neg: bool, out: &mut Vec<(&'e Expr, bool)>) {
    match e {
        Expr::And(a, b) if !neg => {
            and_list(a, neg, out);
            and_list(b, neg, out);
        }
        Expr::Or(a, b) if neg => {
            and_list(a, neg, out);
            and_list(b, neg, out);
        }
        Expr::Not(x) => and_list(x, !neg, out),
        e => out.push((e, neg)),
    }
}
