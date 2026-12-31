//! What PostgreSQL finds in an expression once it has analyzed it: the columns it reads, in order, and
//! whether it calls a function that is not immutable.

use super::node::Node;
use super::table_analyzer;
use crate::catalog_views::{builtin_call_immutable, cast_immutable_in, operator_immutable};
use pgmem_catalog::{Catalog, TableDef};
use pgmem_ir as ir;
use pgmem_types::Type;

/// `FirstNormalObjectId`: the OIDs below are those of builtin objects.
const FIRST_USER_OID: u32 = 16384;

impl Node {
    /// The nodes below this one in the order `expression_tree_walker` visits them. Those of a
    /// subquery, an aggregate and the like are left out: the expressions stored with a table have none.
    fn children(&self) -> Vec<&Node> {
        fn some(n: &Option<Box<Node>>) -> impl Iterator<Item = &Node> {
            n.iter().map(|n| &**n)
        }
        match self {
            Node::Const { .. }
            | Node::Var { .. }
            | Node::Param { .. }
            | Node::SqlValue { .. }
            | Node::Raw { .. }
            | Node::SubLink { .. }
            | Node::Agg(_) => Vec::new(),
            Node::Op { left, right, .. } => some(left).chain([&**right]).collect(),
            Node::Coerce { arg, .. }
            | Node::Not(arg)
            | Node::NullTest { arg, .. }
            | Node::BoolTest { arg, .. }
            | Node::Field { arg, .. }
            | Node::Named { arg, .. }
            | Node::Collate { arg, .. } => vec![arg],
            Node::Func { args, .. }
            | Node::And(args)
            | Node::Or(args)
            | Node::Coalesce { args, .. }
            | Node::MinMax { args, .. }
            | Node::Array { elems: args, .. }
            | Node::Row(args) => args.iter().collect(),
            Node::Distinct { left, right } | Node::NullIf { left, right, .. } | Node::ScalarArrayOp { left, right, .. } => {
                vec![left, right]
            }
            Node::Case { arg, whens, default, .. } => some(arg).chain(whens.iter().flat_map(|(w, t)| [w, t])).chain([&**default]).collect(),
            Node::Subscript { arg, lower, upper, .. } => some(upper).chain(some(lower)).chain([&**arg]).collect(),
        }
    }

    fn visit(&self, f: &mut dyn FnMut(&Node)) {
        f(self);
        for child in self.children() {
            child.visit(f);
        }
    }

    /// Whether planning turns this node into NULL: a strict function, operator or conversion with a NULL
    /// constant for an argument is not called.
    fn folds_to_null(&self) -> bool {
        match self {
            Node::Const { value: None, .. } => true,
            Node::Coerce { arg, ty, .. } => !ty.is_domain() && arg.folds_to_null(),
            // Appending NULL to an array adds an element.
            Node::Op { op, left, right, .. } if op != "||" || matches!(self.ty().base(), Type::Text) => {
                left.as_ref().is_some_and(|l| l.folds_to_null()) || right.folds_to_null()
            }
            Node::Func { name, user: None, args, .. } => {
                args.iter().any(Node::folds_to_null) && crate::catalog_views::builtin_call_strict(name, args.len())
            }
            _ => false,
        }
    }

    /// Whether it calls a builtin function or a conversion that is not immutable, once planned.
    fn is_mutable(&self, catalog: &Catalog) -> bool {
        !self.folds_to_null() && (self.calls_mutable(catalog) || self.children().into_iter().any(|n| n.is_mutable(catalog)))
    }

    /// Whether this node itself, not one below it, calls a builtin function or a conversion that is not
    /// immutable.
    fn calls_mutable(&self, catalog: &Catalog) -> bool {
        match self {
            Node::SqlValue { .. } => true,
            Node::Func { name, user: None, args, .. } => {
                let types: Vec<Type> = args.iter().map(|a| a.ty().base()).collect();
                builtin_call_immutable(name, &types) == Some(false)
            }
            Node::Coerce { arg, ty, .. } => !cast_immutable_in(catalog, &arg.ty(), ty),
            Node::Op { op, left: Some(left), right, .. } => {
                let (l, r) = (left.ty().base(), right.ty().base());
                match (op.as_str(), l.is_string(), r.is_string()) {
                    // `textanycat` is a SQL function, planned as its body: `$1 || $2::text`.
                    ("||", true, false) if r.element().is_none() => !concatenates_immutably(catalog, &r),
                    ("||", false, true) if l.element().is_none() => !concatenates_immutably(catalog, &l),
                    _ => operator_immutable(op, &l, &r) == Some(false),
                }
            }
            _ => false,
        }
    }
}

/// Whether `text || value` for a value of type `ty` is immutable: the cast to text is. `textanycat` is
/// stable and strict, so it is planned as its body only if the function of a user's cast is strict too.
fn concatenates_immutably(catalog: &Catalog, ty: &Type) -> bool {
    let function = catalog.cast_in_effect(&ty.base(), &Type::Text).and_then(|c| c.function).and_then(|f| catalog.function_by_oid(f));
    function.is_none_or(|f| f.strict) && cast_immutable_in(catalog, ty, &Type::Text)
}

/// The columns of `table` that `e`, stored with it, reads: slots, each where it first appears
/// (`pull_var_clause`).
pub fn columns_read(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> Vec<usize> {
    let mut slots = Vec::new();
    table_analyzer(catalog, table).expr(e).visit(&mut |n| {
        if let Node::Var { name, .. } = n
            && let Some(slot) = table.column_index(name)
            && !slots.contains(&slot)
        {
            slots.push(slot);
        }
    });
    slots
}

/// `e`, stored with `table`, read again from what it prints as. None when it names something of a
/// user's: that is stored by OID, and what prints may not lead back to it.
pub fn reread(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> Option<ir::Expr> {
    let node = table_analyzer(catalog, table).expr(e);
    let mut builtin = true;
    node.visit(&mut |n| {
        builtin &=
            n.ty().oid() < FIRST_USER_OID && !matches!(n, Node::Func { user: Some(_), .. } | Node::Raw { .. } | Node::SubLink { .. });
    });
    if !builtin {
        return None;
    }
    let text = super::deparse_expr(catalog, table, e).ok()?;
    let ir::Statement::Query(q) = pgmem_parse::parse_one(&format!("SELECT {text}")).ok()? else { return None };
    let ir::SetExpr::Select(select) = q.body else { return None };
    match <[ir::SelectItem; 1]>::try_from(select.projection).ok()? {
        [ir::SelectItem::Expr { expr, .. }] => Some(expr),
        _ => None,
    }
}

/// Whether `e`, an expression over the columns of `table`, calls a builtin function, operator or
/// conversion that is not immutable (`contain_mutable_functions`).
pub fn calls_mutable_builtin(catalog: &Catalog, table: &TableDef, e: &ir::Expr) -> bool {
    table_analyzer(catalog, table).expr(e).is_mutable(catalog)
}
