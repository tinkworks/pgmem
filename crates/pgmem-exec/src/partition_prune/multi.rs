//! Pruning a hash level or a range level with several key columns as PostgreSQL 18 does:
//! `gen_partprune_steps_internal` and `gen_prune_steps_from_opexps` (partprune.c) turn the
//! WHERE clause into steps, `get_matching_hash_bounds` / `get_matching_range_bounds` pick
//! bound offsets for each, and the steps of a clause list intersect while `OR` arms unite.
//!
//! A hash level needs `=` or `IS NULL` on every key column within one list of ANDed clauses;
//! inequalities, `<>` and `NOT IN` prune nothing there. A range level uses a prefix of its
//! key columns: `=` on the leading ones, then one comparison (`<`, `<=`, `>`, `>=`, `=`), and
//! compares a bound with as many values as it has (`partition_rbound_datum_cmp`). The steps
//! keep PostgreSQL's quirks: a prefix shorter than the key also scans the default partition,
//! `IS NULL` on a range level scans the default partition only.

use super::steps::{Fold, Op, Operand, cmp, flag_equality, flatten, names};
use crate::partition::KeyOrder;
use pgmem_catalog::{ColumnDef, PartitionBound, PartitionStrategy, RangeDatum};
use pgmem_ir::{AnyAllRight, Expr, Literal};
use pgmem_types::{SqlResult, Type, Value};
use std::cmp::Ordering;

/// What a step reaches: bound offsets (range: into the sorted bounds, each the upper bound of
/// the partition it maps to; hash: partition indexes) and whether the default partition is
/// scanned.
#[derive(Clone, PartialEq, Debug)]
struct Reach {
    offsets: Vec<bool>,
    default: bool,
}

impl Reach {
    fn and(mut self, other: &Reach) -> Reach {
        self.offsets.iter_mut().zip(&other.offsets).for_each(|(a, b)| *a = *a && *b);
        self.default = self.default && other.default;
        self
    }

    fn or(mut self, other: &Reach) -> Reach {
        self.offsets.iter_mut().zip(&other.offsets).for_each(|(a, b)| *a = *a || *b);
        self.default = self.default || other.default;
        self
    }
}

/// The sorted distinct range bounds of a level (`PartitionBoundInfo`): datums, and for each
/// offset the partition whose upper bound it is (None: a gap, or past the last bound).
struct RangeInfo {
    datums: Vec<Vec<RangeDatum>>,
    indexes: Vec<Option<usize>>,
}

fn datum_cmp(a: &RangeDatum, b: &RangeDatum) -> Ordering {
    let rank = |d: &RangeDatum| match d {
        RangeDatum::MinValue => 0,
        RangeDatum::Value(_) => 1,
        RangeDatum::MaxValue => 2,
    };
    match (a, b) {
        (RangeDatum::Value(x), RangeDatum::Value(y)) => cmp(x, y),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// `partition_rbound_cmp` for two bounds of the same kind of tuple (after a MINVALUE or
/// MAXVALUE the remaining columns do not count).
fn bound_cmp(a: &[RangeDatum], b: &[RangeDatum]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let c = datum_cmp(x, y);
        if c != Ordering::Equal || !matches!(x, RangeDatum::Value(_)) {
            return c;
        }
    }
    Ordering::Equal
}

impl RangeInfo {
    /// `bounds` have their values as they compare (`KeyOrder::bound`).
    fn new(bounds: &[PartitionBound]) -> Option<RangeInfo> {
        // (datums, upper bound of partition)
        let mut all: Vec<(Vec<RangeDatum>, Option<usize>)> = Vec::new();
        for (i, b) in bounds.iter().enumerate() {
            match b {
                PartitionBound::Range { from, to } => {
                    all.push((from.clone(), None));
                    all.push((to.clone(), Some(i)));
                }
                PartitionBound::Default => {}
                _ => return None,
            }
        }
        all.sort_by(|a, b| bound_cmp(&a.0, &b.0).then_with(|| a.1.is_some().cmp(&b.1.is_some())));
        let mut datums: Vec<Vec<RangeDatum>> = Vec::new();
        let mut indexes: Vec<Option<usize>> = Vec::new();
        for (d, upper) in all {
            match datums.last() {
                Some(last) if bound_cmp(last, &d) == Ordering::Equal => {
                    if let (Some(u), Some(slot)) = (upper, indexes.last_mut()) {
                        *slot = Some(u);
                    }
                }
                _ => {
                    datums.push(d);
                    indexes.push(upper);
                }
            }
        }
        indexes.push(None);
        Some(RangeInfo { datums, indexes })
    }

    fn offsets(&self) -> usize {
        self.indexes.len()
    }

    /// `partition_rbound_datum_cmp`: bound `i` against a prefix of key values.
    fn cmp_values(&self, i: usize, values: &[Value]) -> Ordering {
        for (d, v) in self.datums[i].iter().zip(values) {
            match d {
                RangeDatum::MinValue => return Ordering::Less,
                RangeDatum::MaxValue => return Ordering::Greater,
                RangeDatum::Value(x) => {
                    let c = cmp(x, v);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
            }
        }
        Ordering::Equal
    }

    /// `partition_range_datum_bsearch`: the greatest bound <= the values (None: all greater),
    /// and whether it is equal.
    fn bsearch(&self, values: &[Value]) -> (Option<usize>, bool) {
        let (mut lo, mut hi): (isize, isize) = (-1, isize::try_from(self.datums.len()).unwrap_or(isize::MAX) - 1);
        let mut equal = false;
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let c = self.cmp_values(usize::try_from(mid).unwrap_or(0), values);
            if c != Ordering::Greater {
                lo = mid;
                equal = c == Ordering::Equal;
                if equal {
                    break;
                }
            } else {
                hi = mid - 1;
            }
        }
        (usize::try_from(lo).ok(), equal)
    }

    fn kind_at(&self, i: usize, col: usize) -> Option<&RangeDatum> {
        self.datums.get(i).and_then(|d| d.get(col))
    }

    /// The `=` case of `get_matching_range_bounds`: the bounds a prefix of the key matches.
    fn matching_eq(&self, values: &[Value], natts: usize, reach: &mut Reach) {
        let (nvalues, ndatums) = (values.len(), self.datums.len());
        let eq_at = |i: usize| self.cmp_values(i, values) == Ordering::Equal;
        let (off, equal) = self.bsearch(values);
        match off {
            Some(off) if equal && nvalues == natts => reach.offsets[off + 1] = true,
            Some(mut off) if equal => {
                let saved = off;
                while off >= 1 && eq_at(off - 1) {
                    off -= 1;
                }
                if matches!(self.kind_at(off, nvalues), Some(RangeDatum::MinValue)) {
                    off += 1;
                }
                let minoff = off;
                off = saved;
                while off + 1 < ndatums && eq_at(off + 1) {
                    off += 1;
                }
                let maxoff = if matches!(self.kind_at(off, nvalues), Some(RangeDatum::MaxValue)) { off } else { off + 1 };
                (minoff..=maxoff).for_each(|i| reach.offsets[i] = true);
            }
            _ => reach.offsets[off.map_or(0, |o| o + 1)] = true,
        }
    }

    /// `get_matching_range_bounds` for `op` and a prefix of `values` (empty: every non-null
    /// key), of a key with `natts` columns.
    fn matching(&self, op: Op, values: &[Value], natts: usize, has_default: bool) -> Reach {
        let n = self.offsets();
        let mut reach = Reach { offsets: vec![false; n], default: false };
        let ndatums = self.datums.len();
        if ndatums == 0 {
            reach.default = has_default;
            return reach;
        }
        if values.is_empty() {
            reach.default = has_default;
            reach.offsets.iter_mut().for_each(|o| *o = true);
            return reach;
        }
        let nvalues = values.len();
        if nvalues < natts {
            reach.default = has_default;
        }
        let eq_at = |i: usize| self.cmp_values(i, values) == Ordering::Equal;
        let (mut minoff, mut maxoff) = (0usize, ndatums);
        match op {
            Op::Eq => {
                self.matching_eq(values, natts, &mut reach);
                return reach;
            }
            Op::Gt | Op::Ge => {
                let inclusive = op == Op::Ge;
                let (off, equal) = self.bsearch(values);
                minoff = match off {
                    None => 0,
                    Some(mut off) if equal && nvalues < natts => {
                        loop {
                            let next = if inclusive { off.checked_sub(1) } else { Some(off + 1).filter(|n| *n < ndatums) };
                            match next {
                                Some(next) if eq_at(next) => off = next,
                                _ => break,
                            }
                        }
                        if inclusive { off } else { off + 1 }
                    }
                    Some(off) => off + 1,
                };
            }
            Op::Lt | Op::Le => {
                let inclusive = op == Op::Le;
                let (off, equal) = self.bsearch(values);
                maxoff = match off {
                    None => 0,
                    Some(mut off) if equal && nvalues < natts => {
                        loop {
                            let next = if inclusive { Some(off + 1).filter(|n| *n < ndatums) } else { off.checked_sub(1) };
                            match next {
                                Some(next) if eq_at(next) => off = next,
                                _ => break,
                            }
                        }
                        if inclusive { off + 1 } else { off }
                    }
                    Some(off) if !equal || inclusive => off + 1,
                    Some(off) => off,
                };
            }
            Op::Ne => {
                reach.offsets.iter_mut().for_each(|o| *o = true);
                reach.default = has_default;
                return reach;
            }
        }
        if nvalues == 1 {
            if minoff < ndatums && self.indexes[minoff].is_none() && matches!(self.kind_at(minoff, 0), Some(RangeDatum::MinValue)) {
                minoff += 1;
            }
            if maxoff >= 1 && self.indexes[maxoff].is_none() && matches!(self.kind_at(maxoff - 1, 0), Some(RangeDatum::MaxValue)) {
                maxoff -= 1;
            }
        }
        if minoff <= maxoff {
            (minoff..=maxoff).for_each(|i| reach.offsets[i] = true);
        }
        reach
    }
}

enum Info {
    Hash(Vec<PartitionBound>),
    Range(RangeInfo),
}

/// A hash level, or a range level with several key columns.
pub(super) struct Multi<'a> {
    fold: Fold<'a>,
    qualifier: &'a str,
    keys: Vec<&'a ColumnDef>,
    /// The order of the key; the bounds and `Keyed::clauses` hold their values as they compare
    /// in it.
    order: KeyOrder,
    info: Info,
    default: Option<usize>,
}

/// One clause of an ANDed list, with whether it is negated (`NOT` is pushed in as
/// `negate_clause` does).
type Clause<'e> = (&'e Expr, bool);

/// The clauses of an ANDed list (`AND`, or under `NOT` an `OR`), flattened.
fn and_list<'e>(e: &'e Expr, neg: bool, out: &mut Vec<Clause<'e>>) {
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

fn or_list<'e>(e: &'e Expr, neg: bool, out: &mut Vec<Clause<'e>>) {
    match e {
        Expr::Or(a, b) if !neg => {
            or_list(a, neg, out);
            or_list(b, neg, out);
        }
        Expr::And(a, b) if neg => {
            or_list(a, neg, out);
            or_list(b, neg, out);
        }
        Expr::Not(x) => or_list(x, !neg, out),
        e => out.push((e, neg)),
    }
}

/// The key clauses of one ANDed list: per key column its comparisons, and its NULL tests.
struct Keyed {
    clauses: Vec<Vec<(Op, Value)>>,
    null: Vec<bool>,
    not_null: Vec<bool>,
    steps: Vec<Reach>,
    contradictory: bool,
}

enum Synth<'e> {
    /// `k op v` from the clause, for key column `i`.
    Compare(usize, Op, Operand),
    Null(usize, bool),
    /// The clause is a list of ORed (`any`) or ANDed alternatives built here (a `= ANY`
    /// array, `BETWEEN SYMMETRIC`, `NOT BETWEEN`).
    Or(Vec<Vec<Synth<'e>>>),
    And(Vec<Synth<'e>>),
    /// A whole sub-list processed on its own (`op ALL (array)`).
    Group(Vec<Synth<'e>>),
    Contradiction,
    /// A conjunct that folds to false: the planner folds no conjunct after it
    /// (`simplify_and_arguments`).
    False,
    Nothing,
    Expr(Clause<'e>),
}

impl<'a> Multi<'a> {
    pub(super) fn new(
        fold: Fold<'a>,
        qualifier: &'a str,
        strategy: PartitionStrategy,
        keys: Vec<&'a ColumnDef>,
        bounds: &[&PartitionBound],
        order: KeyOrder,
    ) -> Option<Multi<'a>> {
        let bounds: Vec<PartitionBound> = bounds.iter().map(|b| order.bound(b)).collect();
        let default = bounds.iter().position(|b| *b == PartitionBound::Default);
        let info = match strategy {
            PartitionStrategy::Hash => Info::Hash(bounds),
            PartitionStrategy::Range => Info::Range(RangeInfo::new(&bounds)?),
            PartitionStrategy::List => return None,
        };
        Some(Multi { fold, qualifier, keys, order, info, default })
    }

    fn offsets(&self) -> usize {
        match &self.info {
            Info::Hash(b) => b.len(),
            Info::Range(r) => r.offsets(),
        }
    }

    fn empty(&self) -> Reach {
        Reach { offsets: vec![false; self.offsets()], default: false }
    }

    fn all(&self) -> Reach {
        Reach { offsets: vec![true; self.offsets()], default: self.default.is_some() }
    }

    /// The partitions (indexes) rows satisfying `selection` can be in.
    pub(super) fn reached(&self, selection: &Expr, partitions: usize) -> SqlResult<Vec<usize>> {
        let mut list = Vec::new();
        and_list(selection, false, &mut list);
        let synth = self.synth_list(list)?;
        let Some(reach) = self.group(synth)? else { return Ok((0..partitions).collect()) };
        let mut out = Vec::new();
        let mut default = reach.default;
        match &self.info {
            Info::Hash(_) => out.extend(reach.offsets.iter().enumerate().filter(|(_, on)| **on).map(|(i, _)| i)),
            Info::Range(r) => {
                for (i, on) in reach.offsets.iter().enumerate() {
                    if *on {
                        match r.indexes[i] {
                            Some(p) => out.push(p),
                            None => default = true,
                        }
                    }
                }
            }
        }
        out.extend(self.default.filter(|_| default));
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    fn key_of(&self, e: &Expr) -> Option<usize> {
        self.keys.iter().position(|k| names(e, self.qualifier, k))
    }

    /// The key column `e` is when that is a boolean, and so a condition itself.
    fn flag_of(&self, e: &Expr) -> Option<usize> {
        self.key_of(e).filter(|i| self.keys[*i].ty.base() == Type::Bool)
    }

    /// The conjuncts of an ANDed list, folded in order up to one that folds to false.
    fn synth_list<'e>(&self, list: Vec<Clause<'e>>) -> SqlResult<Vec<Synth<'e>>> {
        let mut out = Vec::new();
        for c in list {
            let s = self.synth(c)?;
            let stop = matches!(s, Synth::False);
            out.push(s);
            if stop {
                break;
            }
        }
        Ok(out)
    }

    /// A clause as key comparisons, folding its values.
    fn synth<'e>(&self, (e, neg): Clause<'e>) -> SqlResult<Synth<'e>> {
        if let Some(t) = self.fold.truth(e)? {
            return Ok(match t {
                Some(t) if t != neg => Synth::Nothing,
                Some(_) => Synth::False,
                None => Synth::Contradiction,
            });
        }
        Ok(match e {
            Expr::Binary { op, left, right } => {
                // Another operator (`~`, `@>`) is in no partition operator class.
                let Some(op) = Op::parse(op) else { return Ok(Synth::Nothing) };
                let op = if neg { op.negated() } else { op };
                let (i, other, op) = match (self.key_of(left), self.key_of(right)) {
                    (Some(i), _) => (i, right, op),
                    (None, Some(i)) => (i, left, op.commuted()),
                    _ => return Ok(Synth::Nothing),
                };
                if self.no_hash_operator(i, std::slice::from_ref(other))? {
                    return Ok(Synth::Nothing);
                }
                let (op, o) = flag_equality(op, self.fold.operand(self.keys[i], other)?);
                Synth::Compare(i, op, o)
            }
            e if let Some(i) = self.flag_of(e) => Synth::Compare(i, Op::Eq, Operand::Value(Value::Bool(!neg))),
            Expr::IsBool { expr, value: Some(v), negated } => {
                let Some(i) = self.flag_of(expr) else { return Ok(Synth::Nothing) };
                let is = |v: bool| Synth::Compare(i, Op::Eq, Operand::Value(Value::Bool(v)));
                if *negated == neg { is(*v) } else { Synth::Or(vec![vec![is(!*v)], vec![Synth::Null(i, true)]]) }
            }
            Expr::IsNull { expr, negated } => match self.key_of(expr) {
                Some(i) => Synth::Null(i, *negated == neg),
                None => Synth::Nothing,
            },
            Expr::InList { expr, list, negated } => {
                let Some(i) = self.key_of(expr) else { return Ok(Synth::Nothing) };
                let not_in = *negated != neg;
                // `k IN (x)` is `k = x`; a longer list is cast to the type it shares with the key.
                let no_operator = if list.len() == 1 { self.no_hash_operator(i, list)? } else { self.date_as_timestamp(i, list)? };
                if no_operator {
                    return Ok(Synth::Nothing);
                }
                let operands = self.fold.listed(self.keys[i], list)?;
                match (operands.len(), not_in) {
                    (1, _) => {
                        let o = operands.into_iter().next().unwrap_or(Operand::Unknown);
                        let (op, o) = flag_equality(if not_in { Op::Ne } else { Op::Eq }, o);
                        Synth::Compare(i, op, o)
                    }
                    (_, true) => Synth::Nothing,
                    _ => any(i, Op::Eq, operands, false),
                }
            }
            Expr::AnyAll { left, op, right: AnyAllRight::Array(array), all } => {
                let Some(i) = self.key_of(left) else { return Ok(Synth::Nothing) };
                let Some(op) = Op::parse(op) else { return Ok(Synth::Nothing) };
                let (op, all) = if neg { (op.negated(), !*all) } else { (op, *all) };
                let col = self.keys[i];
                let elements = if let Expr::Array(items) = &**array { items.as_slice() } else { std::slice::from_ref(&**array) };
                if self.no_hash_operator(i, elements)? || self.date_as_timestamp(i, elements)? {
                    return Ok(Synth::Nothing);
                }
                // An operator the strategy does not prune by, before a NULL counts.
                let no_strategy = op == Op::Ne || op != Op::Eq && matches!(self.info, Info::Hash(_));
                let operands: Vec<Operand> = match &**array {
                    Expr::Array(items) if Fold::by_element(col) => {
                        let operands = self.fold.elements(col, items)?;
                        // One element's collation orders every comparison, and one that is not
                        // folded may have another than the key's (`'d' COLLATE unicode`).
                        let ordered = !matches!(op, Op::Eq | Op::Ne) && crate::bind::ddl::collatable(&col.ty);
                        if ordered && operands.iter().any(|o| matches!(o, Operand::Unknown)) {
                            return Ok(Synth::Nothing);
                        }
                        operands
                    }
                    Expr::Literal(Literal::String(s)) => {
                        let mut flat = Vec::new();
                        flatten(&pgmem_types::text::parse_array(s, &col.ty.base())?, &mut flat);
                        flat.into_iter().map(|v| Fold::typed(col, v)).collect()
                    }
                    other => match self.fold.array(col, other)? {
                        None => return Ok(Synth::Nothing),
                        Some(Value::Null) if no_strategy => return Ok(Synth::Nothing),
                        Some(Value::Null) => return Ok(Synth::Contradiction),
                        Some(Value::Array(items) | Value::BoundedArray(_, items)) => {
                            let mut flat = Vec::new();
                            flatten(&items, &mut flat);
                            flat.into_iter().map(|v| Fold::typed(col, v)).collect()
                        }
                        Some(_) => return Ok(Synth::Nothing),
                    },
                };
                if no_strategy {
                    return Ok(Synth::Nothing);
                }
                any(i, op, operands, all)
            }
            Expr::Between { expr, low, high, negated, symmetric } => {
                let Some(i) = self.key_of(expr) else { return Ok(Synth::Nothing) };
                let col = self.keys[i];
                let (l, h) = (self.fold.operand(col, low)?, self.fold.operand(col, high)?);
                let (l2, h2) = (self.fold.operand(col, low)?, self.fold.operand(col, high)?);
                let inside = |l, h| vec![Synth::Compare(i, Op::Ge, l), Synth::Compare(i, Op::Le, h)];
                let outside = |l, h| Synth::Or(vec![vec![Synth::Compare(i, Op::Lt, l)], vec![Synth::Compare(i, Op::Gt, h)]]);
                match (*negated != neg, *symmetric) {
                    (false, false) => Synth::And(inside(l, h)),
                    (false, true) => Synth::Or(vec![inside(l, h), inside(h2, l2)]),
                    (true, false) => outside(l, h),
                    (true, true) => Synth::And(vec![outside(l, h), outside(h2, l2)]),
                }
            }
            Expr::And(..) | Expr::Or(..) | Expr::Not(..) => Synth::Expr((e, neg)),
            _ => Synth::Nothing,
        })
    }

    /// Whether hash key `i`, a date, is compared with the elements of a list or an array as
    /// timestamps, whose `=` with a date prunes no hash level either.
    fn date_as_timestamp(&self, i: usize, items: &[Expr]) -> SqlResult<bool> {
        Ok(matches!(self.info, Info::Hash(_))
            && self.keys[i].ty.base() == Type::Date
            && self.fold.time_type(items)? == Some(Type::Timestamp))
    }

    /// Whether hash key `i`, a date, is compared with a timestamp, or a timestamp with a date
    /// (`with`: the value, or the elements of an array, which are timestamps when one is): that
    /// `=` is in the btree operator family only, so it prunes no hash level.
    fn no_hash_operator(&self, i: usize, with: &[Expr]) -> SqlResult<bool> {
        let key = self.keys[i].ty.base();
        if matches!(self.info, Info::Hash(_))
            && key == Type::Date
            && let [one] = with
        {
            return Ok(matches!(self.fold.scalar(one)?, Some(Value::Timestamp(_))));
        }
        if !matches!(self.info, Info::Hash(_)) || key != Type::Timestamp {
            return Ok(false);
        }
        let mut dates = self.fold.time_type(with)? == Some(Type::Date);
        for e in with {
            match self.fold.scalar(e)? {
                Some(Value::Timestamp(_)) => return Ok(false),
                Some(Value::Date(_)) => dates = true,
                Some(Value::Array(items) | Value::BoundedArray(_, items)) => {
                    let mut flat = Vec::new();
                    flatten(&items, &mut flat);
                    dates |= flat.iter().any(|v| matches!(v, Value::Date(_)));
                }
                _ => {}
            }
        }
        Ok(dates)
    }

    /// The steps of one ANDed list, intersected (None: no step, every partition).
    fn group(&self, list: Vec<Synth<'_>>) -> SqlResult<Option<Reach>> {
        let n = self.keys.len();
        let mut k =
            Keyed { clauses: vec![Vec::new(); n], null: vec![false; n], not_null: vec![false; n], steps: Vec::new(), contradictory: false };
        // Every clause is folded, also after a contradiction: the planner folds the whole
        // clause, so a constant's error comes first.
        for s in list {
            self.add(&mut k, s)?;
        }
        if k.contradictory {
            return Ok(Some(self.empty()));
        }
        let hash = matches!(self.info, Info::Hash(_));
        let nulls = k.null.iter().filter(|b| **b).count();
        if nulls > 0 && (!hash || nulls == n) {
            // Strategy 1: IS NULL.
            k.steps.push(match &self.info {
                Info::Hash(_) => self.hash_step(&vec![Value::Null; n]),
                Info::Range(_) => Reach { default: self.default.is_some(), ..self.empty() },
            });
        } else if k.clauses.iter().any(|c| !c.is_empty()) {
            // Strategy 2: comparisons.
            k.steps.extend(self.opsteps(&k));
        } else if k.not_null.iter().all(|b| *b) {
            // Strategy 3: IS NOT NULL on every key column.
            k.steps.push(self.all());
        }
        let mut steps = k.steps.into_iter();
        let Some(first) = steps.next() else { return Ok(None) };
        Ok(Some(steps.fold(first, |acc, s| acc.and(&s))))
    }

    fn add(&self, k: &mut Keyed, s: Synth<'_>) -> SqlResult<()> {
        match s {
            Synth::Compare(i, op, o) => match o {
                Operand::Null => k.contradictory = true,
                Operand::Unknown => {}
                Operand::Value(v) => {
                    let usable = match self.info {
                        Info::Hash(_) => op == Op::Eq,
                        Info::Range(_) => op != Op::Ne,
                    };
                    if usable {
                        if k.null[i] {
                            k.contradictory = true;
                        }
                        k.clauses[i].push((op, self.order.value(i, &v)));
                    }
                }
            },
            Synth::Null(i, true) => {
                if k.not_null[i] || !k.clauses[i].is_empty() {
                    k.contradictory = true;
                }
                k.null[i] = true;
            }
            Synth::Null(i, false) => {
                if k.null[i] {
                    k.contradictory = true;
                }
                k.not_null[i] = true;
            }
            Synth::And(items) => {
                for s in items {
                    self.add(k, s)?;
                }
            }
            Synth::Group(items) => {
                if let Some(r) = self.group(items)? {
                    if r == self.empty() {
                        k.contradictory = true;
                    }
                    k.steps.push(r);
                }
            }
            Synth::Or(arms) => {
                let mut union: Option<Reach> = Some(self.empty());
                for arm in arms {
                    match self.group(arm)? {
                        Some(r) => union = union.map(|u| u.or(&r)),
                        None => union = None,
                    }
                }
                if let Some(u) = union {
                    if u == self.empty() {
                        k.contradictory = true;
                    }
                    k.steps.push(u);
                }
            }
            Synth::Contradiction | Synth::False => k.contradictory = true,
            Synth::Nothing => {}
            Synth::Expr((e, neg)) => {
                // An OR (or a negated AND): its arms are lists of their own.
                let mut arms = Vec::new();
                or_list(e, neg, &mut arms);
                let mut synth = Vec::new();
                for (a, an) in arms {
                    // An arm that folds to true ends the folding of the arms after it.
                    let stop = matches!(self.fold.truth(a)?, Some(Some(t)) if t != an);
                    let mut list = Vec::new();
                    and_list(a, an, &mut list);
                    synth.push(self.synth_list(list)?);
                    if stop {
                        break;
                    }
                }
                self.add(k, Synth::Or(synth))?;
            }
        }
        Ok(())
    }

    /// The hash partition (index) `values` go to: none when no partition has its remainder.
    fn hash_step(&self, values: &[Value]) -> Reach {
        let mut r = self.empty();
        if let Info::Hash(bounds) = &self.info
            && let Some(i) = bounds.iter().position(|b| crate::partition::accepts(b, values))
        {
            r.offsets[i] = true;
        }
        r
    }

    /// `gen_prune_steps_from_opexps` and `get_steps_using_prefix`.
    fn opsteps(&self, k: &Keyed) -> Vec<Reach> {
        let n = self.keys.len();
        let mut out = Vec::new();
        match &self.info {
            Info::Hash(_) => {
                // Every key column needs `=` or IS NULL; one step per combination.
                let mut combos: Vec<Vec<Value>> = vec![Vec::new()];
                for i in 0..n {
                    let values: Vec<Value> = if k.clauses[i].is_empty() {
                        if !k.null[i] {
                            return Vec::new();
                        }
                        vec![Value::Null]
                    } else {
                        k.clauses[i].iter().map(|(_, v)| v.clone()).collect()
                    };
                    if combos.len().saturating_mul(values.len()) > super::MAX_COMBINATIONS {
                        return Vec::new();
                    }
                    combos =
                        combos.iter().flat_map(|c| values.iter().map(move |v| c.iter().cloned().chain([v.clone()]).collect())).collect();
                }
                out.extend(combos.iter().map(|c| self.hash_step(c)));
            }
            Info::Range(r) => {
                // The clauses considered: stop at a column without any, and after one with
                // only `<` or `>`.
                let mut considered: Vec<Vec<(Op, Value)>> = Vec::new();
                for clauses in &k.clauses {
                    if clauses.is_empty() {
                        break;
                    }
                    considered.push(clauses.clone());
                    if clauses.iter().any(|(op, _)| matches!(op, Op::Lt | Op::Gt)) {
                        break;
                    }
                }
                for strategy in [Op::Lt, Op::Le, Op::Eq, Op::Ge, Op::Gt] {
                    for (keyno, clauses) in considered.iter().enumerate() {
                        for (_, v) in clauses.iter().filter(|(op, _)| *op == strategy) {
                            // The prefix: for each earlier column its `=` clauses, and its
                            // `<=` (for `<` / `<=`) or `>=` (for `>` / `>=`) clauses.
                            let mut prefix: Vec<Vec<Value>> = Vec::new();
                            for earlier in &considered[..keyno] {
                                let values: Vec<Value> = earlier
                                    .iter()
                                    .filter(|(op, _)| {
                                        *op == Op::Eq
                                            || (matches!(strategy, Op::Lt | Op::Le) && *op == Op::Le)
                                            || (matches!(strategy, Op::Gt | Op::Ge) && *op == Op::Ge)
                                    })
                                    .map(|(_, v)| v.clone())
                                    .collect();
                                prefix.push(values);
                            }
                            if prefix.iter().any(Vec::is_empty) {
                                continue;
                            }
                            let mut combos: Vec<Vec<Value>> = vec![Vec::new()];
                            for values in &prefix {
                                if combos.len().saturating_mul(values.len()) > super::MAX_COMBINATIONS {
                                    return Vec::new();
                                }
                                combos = combos
                                    .iter()
                                    .flat_map(|c| values.iter().map(move |v| c.iter().cloned().chain([v.clone()]).collect()))
                                    .collect();
                            }
                            for mut c in combos {
                                c.push(v.clone());
                                out.push(r.matching(strategy, &c, n, self.default.is_some()));
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

/// `col op ANY / ALL (operands)`: an OR (ANY) of the comparisons, NULL elements skipped, or a
/// list of its own (ALL) where a NULL element contradicts; no element prunes nothing.
fn any<'e>(i: usize, op: Op, operands: Vec<Operand>, all: bool) -> Synth<'e> {
    if operands.is_empty() {
        return Synth::Nothing;
    }
    if all {
        Synth::Group(operands.into_iter().map(|o| Synth::Compare(i, op, o)).collect())
    } else {
        let arms: Vec<Vec<Synth<'e>>> =
            operands.into_iter().filter(|o| !matches!(o, Operand::Null)).map(|o| vec![Synth::Compare(i, op, o)]).collect();
        if arms.is_empty() { Synth::Nothing } else { Synth::Or(arms) }
    }
}
