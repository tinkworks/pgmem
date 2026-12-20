//! Pruning one partitioning level with the values bound for an execution, the way PostgreSQL
//! 18's custom plans do: the planner folds the parameters (and immutable arithmetic on them)
//! into constants, and `gen_partprune_steps` / `get_matching_partitions` (partprune.c) pick
//! the partitions from the WHERE clause's comparisons with the key.
//!
//! The key space is cut into cells: a list partition's values (one cell each), or the spans
//! between consecutive range bounds. A comparison of the key with a value (`=`, `<`, `<=`,
//! `>`, `>=`, `IN`, `= ANY(array)`, `BETWEEN`) reaches the cells it can match; `AND`
//! intersects the cells, `OR` unites them, a NULL comparison reaches nothing, and anything
//! else reaches every partition. The default partition is reached by a span no other partition
//! has, by `=` with a value no list partition holds, and by every range on list partitions
//! (PostgreSQL lacks proof that a list covers a range). Comparisons are dense, as PostgreSQL's:
//! `k > 9` reaches the range partition `FROM (0) TO (10)`.

use super::{cast, constant, integer, key_value};
use pgmem_catalog::{ColumnDef, PartitionBound, PartitionStrategy, RangeDatum};
use pgmem_ir::{Expr, Literal, UnaryOp};
use pgmem_types::{Value, compare_values};
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Op {
    fn parse(op: &str) -> Option<Op> {
        Some(match op {
            "=" => Op::Eq,
            "<" => Op::Lt,
            "<=" => Op::Le,
            ">" => Op::Gt,
            ">=" => Op::Ge,
            _ => return None,
        })
    }

    /// The operator with its operands swapped (`2 < k` is `k > 2`).
    fn commuted(self) -> Op {
        match self {
            Op::Eq => Op::Eq,
            Op::Lt => Op::Gt,
            Op::Le => Op::Ge,
            Op::Gt => Op::Lt,
            Op::Ge => Op::Le,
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

/// What a clause reaches: None for every partition.
#[derive(Clone)]
struct Hit {
    cells: Vec<bool>,
    null: bool,
    default: bool,
}

/// A value a comparison is made with: known (of the key's type), NULL, or not known before the
/// statement runs.
enum Operand {
    Value(Value),
    Null,
    Unknown,
}

pub(super) struct Level<'a> {
    qualifier: &'a str,
    col: &'a ColumnDef,
    params: &'a [Value],
    cells: Cells,
    default: Option<usize>,
}

fn cmp(a: &Value, b: &Value) -> Ordering {
    compare_values(a, b).unwrap_or(Ordering::Equal)
}

impl<'a> Level<'a> {
    /// The level of a single-column list or range key `col` over the partitions' bounds; None
    /// for anything else (hash, several columns).
    pub(super) fn new(
        qualifier: &'a str,
        strategy: PartitionStrategy,
        col: &'a ColumnDef,
        bounds: &[&PartitionBound],
        params: &'a [Value],
    ) -> Option<Level<'a>> {
        let default = bounds.iter().position(|b| **b == PartitionBound::Default);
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
            PartitionStrategy::Range => {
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
                // A cell belongs to the partition whose span holds its lower end.
                let owners = (0..=finite.len())
                    .map(|c| {
                        let low = c.checked_sub(1).map(|i| &finite[i]);
                        spans
                            .iter()
                            .find(|(f, t, _)| {
                                let from_ok = match (f, low) {
                                    (RangeDatum::MinValue, _) => true,
                                    (RangeDatum::Value(f), Some(l)) => cmp(f, l) != Ordering::Greater,
                                    _ => false,
                                };
                                let to_ok = match (t, low) {
                                    (RangeDatum::MaxValue, _) => true,
                                    (RangeDatum::Value(t), Some(l)) => cmp(t, l) == Ordering::Greater,
                                    _ => false,
                                };
                                from_ok && to_ok
                            })
                            .map(|(_, _, i)| *i)
                    })
                    .collect();
                Cells::Range { bounds: finite, owners }
            }
            PartitionStrategy::Hash => return None,
        };
        Some(Level { qualifier, col, params, cells, default })
    }

    /// The partitions (indexes) rows satisfying `selection` can be in.
    pub(super) fn reached(&self, selection: &Expr, partitions: usize) -> Vec<usize> {
        let Some(hit) = self.clause(selection) else { return (0..partitions).collect() };
        let mut out: Vec<usize> = Vec::new();
        let mut default = hit.default;
        match &self.cells {
            Cells::List { values, null } => {
                out.extend(values.iter().zip(&hit.cells).filter(|(_, on)| **on).map(|((_, p), _)| *p));
                out.extend(null.filter(|_| hit.null));
            }
            Cells::Range { owners, .. } => {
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
        out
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
        match e {
            Expr::Column(path) => match path.as_slice() {
                [name] => *name == self.col.name,
                [q, name] => q == self.qualifier && *name == self.col.name,
                _ => false,
            },
            _ => false,
        }
    }

    /// What a clause reaches (None: every partition).
    fn clause(&self, e: &Expr) -> Option<Hit> {
        match e {
            Expr::And(a, b) => match (self.clause(a), self.clause(b)) {
                (Some(x), Some(y)) => Some(and(x, &y)),
                (x, None) => x,
                (None, y) => y,
            },
            Expr::Or(a, b) => Some(or(self.clause(a)?, &self.clause(b)?)),
            Expr::Binary { op, left, right } => {
                let op = Op::parse(op)?;
                if self.is_key(left) {
                    self.compare(op, &self.operand(right))
                } else if self.is_key(right) {
                    self.compare(op.commuted(), &self.operand(left))
                } else {
                    None
                }
            }
            Expr::InList { expr, list, negated: false } if self.is_key(expr) => match list.as_slice() {
                [one] => self.compare(Op::Eq, &self.operand(one)),
                _ => {
                    let operands: Vec<Operand> = list.iter().map(|e| self.operand(e)).collect();
                    self.any(Op::Eq, operands, false)
                }
            },
            Expr::AnyAll { left, op, right: pgmem_ir::AnyAllRight::Array(array), all } if self.is_key(left) => {
                let op = Op::parse(op)?;
                let operands = match &**array {
                    Expr::Array(items) => items.iter().map(|e| self.operand(e)).collect(),
                    // An unknown-typed literal takes the array type of the key.
                    Expr::Literal(Literal::String(s)) => match pgmem_types::text::parse_array(s, &self.col.ty) {
                        Ok(items) => {
                            let mut flat = Vec::new();
                            flatten(&items, &mut flat);
                            flat.into_iter().map(|v| self.typed(v)).collect()
                        }
                        Err(_) => return None,
                    },
                    other => match scalar(other, self.params)? {
                        Value::Null => return Some(self.nothing()),
                        Value::Array(items) | Value::BoundedArray(_, items) => {
                            let mut flat = Vec::new();
                            flatten(&items, &mut flat);
                            flat.into_iter().map(|v| self.typed(v)).collect()
                        }
                        _ => return None,
                    },
                };
                self.any(op, operands, *all)
            }
            Expr::Between { expr, low, high, negated: false, symmetric } if self.is_key(expr) => {
                let (low, high) = (self.operand(low), self.operand(high));
                let span = |l: &Operand, h: &Operand| Some(and(self.compare(Op::Ge, l)?, &self.compare(Op::Le, h)?));
                if *symmetric { Some(or(span(&low, &high)?, &span(&high, &low)?)) } else { span(&low, &high) }
            }
            _ => None,
        }
    }

    /// `key op ANY / ALL (operands)`: NULL elements are skipped for ANY and make ALL reach
    /// nothing; no element left reaches every partition (`match_clause_to_partition_key`).
    fn any(&self, op: Op, operands: Vec<Operand>, all: bool) -> Option<Hit> {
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

    fn compare(&self, op: Op, with: &Operand) -> Option<Hit> {
        let v = match with {
            Operand::Value(v) => v,
            Operand::Null => return Some(self.nothing()),
            Operand::Unknown => return None,
        };
        let holds = |c: Ordering| match op {
            Op::Eq => c == Ordering::Equal,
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
                            Op::Gt | Op::Ge => below_high(),
                        }
                    })
                    .collect();
                Hit { cells, null: false, default: false }
            }
        })
    }

    /// The value an expression compares the key with.
    fn operand(&self, e: &Expr) -> Operand {
        if let Some(v) = constant(self.col, e) {
            return Operand::Value(v);
        }
        match scalar(e, self.params) {
            Some(v) => self.typed(v),
            None => Operand::Unknown,
        }
    }

    fn typed(&self, v: Value) -> Operand {
        if v.is_null() {
            return Operand::Null;
        }
        key_value(self.col, v).map_or(Operand::Unknown, Operand::Value)
    }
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

fn flatten(items: &[Value], out: &mut Vec<Value>) {
    for v in items {
        match v {
            Value::Array(inner) | Value::BoundedArray(_, inner) => flatten(inner, out),
            v => out.push(v.clone()),
        }
    }
}

/// An expression of bound parameters and constants as a value, as the planner folds it: casts
/// to integer, text, date and their arrays, unary minus, `+`, `-` and `*` on integers. NULL
/// propagates (the operators are strict). None for anything else.
fn scalar(e: &Expr, params: &[Value]) -> Option<Value> {
    match e {
        Expr::Param(n) => params.get(n.checked_sub(1)?).cloned(),
        Expr::Literal(Literal::Null) => Some(Value::Null),
        Expr::Literal(Literal::Integer(s)) => {
            let n: i64 = s.parse().ok()?;
            Some(i32::try_from(n).map_or(Value::Int8(n), Value::Int4))
        }
        Expr::Literal(Literal::String(s)) => Some(Value::Text(s.clone())),
        Expr::Cast { expr, ty } if ty.modifiers.is_empty() && ty.schema.is_none() && ty.array_dims <= 1 => {
            let v = scalar(expr, params)?;
            match (&v, ty.array_dims) {
                (Value::Null, _) => Some(Value::Null),
                (Value::Text(s), 1) => {
                    let elem = match ty.name.as_str() {
                        "int2" | "smallint" => pgmem_types::Type::Int2,
                        "int4" | "int" | "integer" => pgmem_types::Type::Int4,
                        "int8" | "bigint" => pgmem_types::Type::Int8,
                        "text" | "varchar" | "character varying" => pgmem_types::Type::Text,
                        "date" => pgmem_types::Type::Date,
                        _ => return None,
                    };
                    pgmem_types::text::parse_array(s, &elem).ok().map(Value::Array)
                }
                (Value::Array(items) | Value::BoundedArray(_, items), 1) => {
                    let mut flat = Vec::new();
                    flatten(items, &mut flat);
                    let cast_items: Option<Vec<Value>> =
                        flat.iter().map(|i| if i.is_null() { Some(Value::Null) } else { cast(i, &ty.name) }).collect();
                    cast_items.map(Value::Array)
                }
                (_, 0) => cast(&v, &ty.name),
                _ => None,
            }
        }
        Expr::Unary { op: UnaryOp::Minus, expr } => match scalar(expr, params)? {
            Value::Null => Some(Value::Null),
            v => integer(&v)?.checked_neg().map(Value::Int8),
        },
        Expr::Binary { op, left, right } if matches!(op.as_str(), "+" | "-" | "*") => {
            let (a, b) = (scalar(left, params)?, scalar(right, params)?);
            if a.is_null() || b.is_null() {
                return Some(Value::Null);
            }
            let (a, b) = (integer(&a)?, integer(&b)?);
            match op.as_str() {
                "+" => a.checked_add(b),
                "-" => a.checked_sub(b),
                _ => a.checked_mul(b),
            }
            .map(Value::Int8)
        }
        _ => None,
    }
}
