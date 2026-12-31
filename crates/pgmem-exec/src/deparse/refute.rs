//! `predicate_refuted_by` (predtest.c), as `relation_excluded_by_constraints` uses it on a
//! partition: conditions that contradict each other, or the partition's NOT NULL columns,
//! leave it out of the plan.

use super::node::Node;
use super::plan_filter::negator;
use pgmem_types::{Type, Value, compare_values, text};
use std::cmp::Ordering;

/// `MAX_SAOP_ARRAY_SIZE`: a longer array is not taken apart.
const MAX_ARRAY: usize = 100;

/// What the proofs need to know about the expressions compared.
pub(super) struct Exprs<'a> {
    /// Prints one; two that are equal print the same.
    pub text: &'a dyn Fn(&Node) -> String,
    /// A constant compared with one, as a value in the order of that comparison.
    pub ordered: &'a dyn Fn(&Node, &Type, Value) -> Value,
}

/// A clause as predtest classifies it.
enum Shape {
    And(Vec<Node>),
    Or(Vec<Node>),
    Atom,
}

fn shape(n: &Node) -> Shape {
    match n {
        Node::And(items) => Shape::And(items.clone()),
        Node::Or(items) => Shape::Or(items.clone()),
        Node::ScalarArrayOp { op, any, left, right } => {
            let Node::Const { ty: Type::Array(element), value: Some(v), .. } = &**right else { return Shape::Atom };
            let array = Type::array_of((**element).clone());
            let Ok(Value::Array(items) | Value::BoundedArray(_, items)) = text::decode(v, &array) else { return Shape::Atom };
            if items.len() > MAX_ARRAY {
                return Shape::Atom;
            }
            let compare = |v: &Value| Node::Op {
                op: op.clone(),
                left: Some(left.clone()),
                right: Box::new(Node::Const { ty: (**element).clone(), typmod: -1, value: text::encode(v, element).ok() }),
                ty: Type::Bool,
            };
            let items = items.iter().map(compare).collect();
            if *any { Shape::Or(items) } else { Shape::And(items) }
        }
        _ => Shape::Atom,
    }
}

/// Whether `b` cannot be true where `a` is.
pub(super) fn refutes(a: &Node, b: &Node, exprs: &Exprs) -> bool {
    match (shape(a), shape(b)) {
        (Shape::And(xs), Shape::And(ys)) => ys.iter().any(|y| refutes(a, y, exprs)) || xs.iter().any(|x| refutes(x, b, exprs)),
        (Shape::And(_) | Shape::Or(_) | Shape::Atom, Shape::Or(ys)) => ys.iter().all(|y| refutes(a, y, exprs)),
        (Shape::And(xs), Shape::Atom) => xs.iter().any(|x| refutes(x, b, exprs)),
        (Shape::Or(xs), Shape::And(ys)) => xs.iter().all(|x| ys.iter().any(|y| refutes(x, y, exprs))),
        (Shape::Or(xs), Shape::Atom) => xs.iter().all(|x| refutes(x, b, exprs)),
        (Shape::Atom, Shape::And(ys)) => ys.iter().any(|y| refutes(a, y, exprs)),
        (Shape::Atom, Shape::Atom) => atoms(a, b, exprs),
    }
}

fn atoms(a: &Node, b: &Node, exprs: &Exprs) -> bool {
    match (a, b) {
        (Node::Not(x), y) | (y, Node::Not(x)) if (exprs.text)(x) == (exprs.text)(y) => true,
        (Node::NullTest { arg: x, negated: p, .. }, Node::NullTest { arg: y, negated: q, .. }) => {
            p != q && (exprs.text)(x) == (exprs.text)(y)
        }
        (Node::NullTest { arg, negated: false, .. }, other) | (other, Node::NullTest { arg, negated: false, .. }) => {
            strict_for(other, &(exprs.text)(arg), exprs)
        }
        // An operator and its negator on the same operands.
        (Node::Op { op: p, left: Some(l), right: r, .. }, Node::Op { op: q, left: Some(m), right: s, .. })
            if negator(p) == Some(q.as_str()) && (exprs.text)(l) == (exprs.text)(m) && (exprs.text)(r) == (exprs.text)(s) =>
        {
            true
        }
        // A condition that holds is not false, not unknown, and true; two tests prove nothing.
        (Node::BoolTest { arg, test: "IS FALSE" | "IS NOT TRUE" | "IS UNKNOWN" }, x)
        | (x, Node::BoolTest { arg, test: "IS FALSE" | "IS NOT TRUE" | "IS UNKNOWN" }) => (exprs.text)(arg) == (exprs.text)(x),
        (Node::Op { .. }, Node::Op { .. }) if same_operands(a, b, exprs) => true,
        _ => match (comparison(a, exprs), comparison(b, exprs)) {
            // Nothing compares with NULL; two comparisons with it have the same operands, which
            // decide first (`same_operands`).
            (Some(a), Some(b)) => {
                a.0 == b.0
                    && match (&a.2, &b.2) {
                        (Some(v), Some(w)) => contradict((a.1, v), (b.1, w)),
                        (None, None) => false,
                        _ => true,
                    }
            }
            _ => false,
        },
    }
}

/// Whether two comparisons of the same operands, in either order, exclude each other.
fn same_operands(a: &Node, b: &Node, exprs: &Exprs) -> bool {
    let (Node::Op { op: p, left: Some(l), right: r, .. }, Node::Op { op: q, left: Some(m), right: s, .. }) = (a, b) else {
        return false;
    };
    let (l, r, m, s) = ((exprs.text)(l), (exprs.text)(r), (exprs.text)(m), (exprs.text)(s));
    let swapped = l == s && r == m;
    let (Some(p), Some(q)) = (Op::parse(p, false), Op::parse(q, swapped)) else { return false };
    (swapped || l == m && r == s) && ![Ordering::Less, Ordering::Equal, Ordering::Greater].iter().any(|o| p.holds(*o) && q.holds(*o))
}

/// `clause_is_strict_for`: `n` is NULL (or false) where the expression printed `of` is NULL.
fn strict_for(n: &Node, of: &str, exprs: &Exprs) -> bool {
    (exprs.text)(n) == of
        || match n {
            Node::Op { op, left, right, .. } => {
                op != "||" && (left.as_ref().is_some_and(|l| strict_for(l, of, exprs)) || strict_for(right, of, exprs))
            }
            Node::Func { args, .. } => args.iter().any(|a| strict_for(a, of, exprs)),
            Node::Coerce { arg, .. } => strict_for(arg, of, exprs),
            _ => false,
        }
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
    Ne,
}

impl Op {
    /// The comparison `op`, with its operands `swapped`.
    fn parse(op: &str, swapped: bool) -> Option<Op> {
        Some(match (op, swapped) {
            ("=", _) => Op::Eq,
            ("<>", _) => Op::Ne,
            ("<", false) | (">", true) => Op::Lt,
            ("<=", false) | (">=", true) => Op::Le,
            (">=", false) | ("<=", true) => Op::Ge,
            (">", false) | ("<", true) => Op::Gt,
            _ => return None,
        })
    }

    fn holds(self, o: Ordering) -> bool {
        match self {
            Op::Lt => o == Ordering::Less,
            Op::Le => o != Ordering::Greater,
            Op::Eq => o == Ordering::Equal,
            Op::Ge => o != Ordering::Less,
            Op::Gt => o == Ordering::Greater,
            Op::Ne => o != Ordering::Equal,
        }
    }
}

/// `expression op constant` (None: NULL), with the expression printed; integers of any width
/// as one type, and dates as timestamps, which one operator family compares.
fn comparison(n: &Node, exprs: &Exprs) -> Option<(String, Op, Option<Value>)> {
    let Node::Op { op, left: Some(left), right, .. } = n else { return None };
    let (of, constant, swapped) = match (&**left, &**right) {
        (e, c @ Node::Const { .. }) => (e, c, false),
        (c @ Node::Const { .. }, e) => (e, c, true),
        _ => return None,
    };
    let Node::Const { ty, value, .. } = constant else { return None };
    let op = Op::parse(op, swapped)?;
    let ty = if matches!(ty, Type::Int2 | Type::Int4) { &Type::Int8 } else { ty };
    let value = value.as_ref().map(|v| text::decode(v, ty)).transpose().ok()?;
    let value = match value {
        Some(v @ Value::Date(_)) => Some(crate::cast::cast_value(v, &Type::Timestamp, -1).ok()?),
        v => v.map(|v| (exprs.ordered)(of, ty, v)),
    };
    Some(((exprs.text)(of), op, value))
}

/// `BT_refute_table`: no `x` satisfies both `x a.0 a.1` and `x b.0 b.1`.
fn contradict((op, v): (Op, &Value), (other, w): (Op, &Value)) -> bool {
    let Ok(order) = compare_values(v, w) else { return false };
    match (op, other) {
        (Op::Eq, o) => !o.holds(order),
        (o, Op::Eq) => !o.holds(order.reverse()),
        (Op::Lt, Op::Gt | Op::Ge) | (Op::Le, Op::Gt) => order != Ordering::Greater,
        (Op::Le, Op::Ge) => order == Ordering::Less,
        (Op::Gt, Op::Lt | Op::Le) | (Op::Ge, Op::Lt) => order != Ordering::Less,
        (Op::Ge, Op::Le) => order == Ordering::Greater,
        _ => false,
    }
}
