//! Operators named with a schema: `a OPERATOR(pg_catalog.+) b` finds only the operators of that schema
//! (`LookupOperName`). pgmem has no user-defined operators, so they are PostgreSQL's own, in `pg_catalog`,
//! and those of the installed extensions, each in the schema of its extension.

use super::Binder;
use crate::extensions::{extensions_with_operator, operator_from};
use crate::funcs::{self, Resolved, trgm};
use crate::operators;
use pgmem_catalog::{ExtensionDef, PG_CATALOG};
use pgmem_ir::{OperatorName, UnaryOp};
use pgmem_types::{SqlError, SqlResult, Type, code};

/// Whether an error of a named operator is about its place in the text. One about the name itself has none.
pub(super) fn is_located(e: &SqlError) -> bool {
    !matches!(e.code, code::FEATURE_NOT_SUPPORTED | code::SYNTAX_ERROR)
}

impl Binder<'_> {
    /// The schema that `op` names, when it does: it must exist and the role may use it
    /// (`LookupExplicitNamespace`).
    fn operator_schema(&self, op: &OperatorName) -> SqlResult<Option<String>> {
        if op.qualifier.is_empty() {
            return Ok(None);
        }
        let mut parts = op.qualifier.clone();
        parts.push(op.as_str().to_owned());
        let schema = crate::reg::schema_and_name(parts)?.swap_remove(0);
        if !self.catalog.schema_exists(&schema) {
            return Err(pgmem_catalog::undefined_schema(&schema));
        }
        if pgmem_types::context::search_path().no_usage.contains(&schema) {
            return Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for schema {schema}")));
        }
        Ok(Some(schema))
    }

    /// The types that `l op r` is looked up with: those of the operands, or what they are converted to
    /// for an operator of the schema that `op` names.
    pub(super) fn operand_types(&self, op: &OperatorName, l: &Type, r: &Type) -> SqlResult<(Type, Type)> {
        let missing = || funcs::no_operator(&op.written(), Some(l), r);
        if !op.extensions.is_empty() {
            return operator_from(self.catalog, |e| op.extensions.contains(&e.name), op, l, r).ok_or_else(missing);
        }
        match self.operator_schema(op)?.as_deref() {
            None => Ok((l.clone(), r.clone())),
            Some(PG_CATALOG) => builtin_operands(op, l, r).ok_or_else(missing),
            Some(schema) => operator_from(self.catalog, |e| e.schema == schema, op, l, r).ok_or_else(missing),
        }
    }

    /// Notes the operator of an extension that `l op r` uses, if it is one: what is stored depends on it.
    pub(super) fn note_operator(&self, op: &OperatorName, l: &Type, r: &Type) {
        if !self.is_noting() {
            return;
        }
        let chosen = |from: &dyn Fn(&ExtensionDef) -> bool| operators::chosen(self.catalog, from, op, l, r);
        let used = match op.qualifier.last() {
            _ if !op.extensions.is_empty() => chosen(&|e| op.extensions.contains(&e.name)),
            Some(schema) => chosen(&|e| e.schema == *schema),
            None => operators::meant(self.catalog, op, l, r),
        };
        used.into_iter().for_each(|o| self.note_unnamed_function(o.oid));
    }

    /// Notes the function of an extension that a call of `name` with arguments of these types is of, if it is one.
    pub(super) fn note_extension_call(&self, name: &pgmem_ir::ObjectName, args: &[Type]) {
        if self.is_noting()
            && name.schema() != Some(PG_CATALOG)
            && let Some(p) = crate::extensions::function_meant(self.catalog, name, args)
        {
            self.note_unnamed_function(p.oid);
        }
    }

    /// Notes the `=` that values of type `ty` are compared with.
    pub(super) fn note_equality(&self, ty: &Type) {
        self.note_operator(&"=".into(), ty, ty);
    }

    /// Notes the operators that values of type `ty` are sorted or grouped with.
    pub(super) fn note_sorting(&self, ty: &Type, desc: bool) {
        if self.is_noting() {
            operators::sorting(self.catalog, ty, desc).for_each(|o| self.note_unnamed_function(o.oid));
        }
    }

    /// Notes the operators that `DISTINCT` in the aggregate call `f` tells its arguments apart with, which are of
    /// these types once converted. Those that are also sorted by have the operators of `ORDER BY`.
    pub(super) fn note_distinct(&self, f: &pgmem_ir::FunctionCall, types: &[Type]) {
        if f.distinct {
            let unsorted = f.args.iter().zip(types).filter(|(arg, _)| !f.order_by.iter().any(|o| o.expr == **arg));
            unsorted.for_each(|(_, ty)| self.note_sorting(ty, false));
        }
    }

    /// [`funcs::resolve_binary`] of an operator that may name its schema. Notes it.
    pub(super) fn resolve_operator(&self, op: &OperatorName, l: &Type, r: &Type) -> SqlResult<Resolved> {
        let resolved = self.find_operator(op, l, r)?;
        self.note_operator(op, l, r);
        Ok(resolved)
    }

    fn find_operator(&self, op: &OperatorName, l: &Type, r: &Type) -> SqlResult<Resolved> {
        if op.qualifier.is_empty() {
            return funcs::resolve_binary(op, l, r);
        }
        let (lt, rt) = self.operand_types(op, l, r)?;
        if op.as_str() == "%" && (&lt, &rt) == (&Type::Unknown, &Type::Unknown) {
            return Err(funcs::ambiguous_operator(&op.written(), Some(l), r));
        }
        funcs::resolve_binary(op, &lt, &rt).map_err(|e| match e.code {
            code::UNDEFINED_FUNCTION => funcs::no_operator(&op.written(), Some(l), r),
            code::AMBIGUOUS_FUNCTION => funcs::ambiguous_operator(&op.written(), Some(l), r),
            _ => e,
        })
    }

    /// [`funcs::resolve_unary`] of an operator that may name its schema.
    pub(super) fn resolve_prefix_operator(&self, op: &UnaryOp, t: &Type) -> SqlResult<Resolved> {
        let UnaryOp::Named(name) = op else { return funcs::resolve_unary(op.name(), t) };
        let missing = || funcs::no_operator(&name.written(), None, t);
        // pgmem has no prefix operator of an extension.
        if !name.extensions.is_empty() || self.operator_schema(name)?.is_some_and(|s| s != PG_CATALOG) {
            return Err(missing());
        }
        funcs::resolve_unary(name, t).map_err(|e| match e.code {
            code::UNDEFINED_FUNCTION => missing(),
            code::AMBIGUOUS_FUNCTION => funcs::ambiguous_operator(&name.written(), None, t),
            _ => e,
        })
    }
}

/// The operand types for one of PostgreSQL's own operators, which take a `citext` as the `text` it converts
/// to and know no `hstore`. `None` for an operator that only an extension has.
pub(crate) fn builtin_operands(op: &str, l: &Type, r: &Type) -> Option<(Type, Type)> {
    let (lb, rb) = (l.base(), r.base());
    let untyped = lb == Type::Unknown && rb == Type::Unknown;
    if !untyped && matches!(trgm::resolve_operator(op, &lb, &rb), Ok(Some(_))) {
        return None;
    }
    let array = matches!(lb, Type::Array(_)) || matches!(rb, Type::Array(_));
    let own = |given: &Type, base: Type, other: &Type| match base {
        Type::CiText if !array => Some(Type::Text),
        // `textanycat`, `anytextcat`: any type next to a string.
        Type::HStore if op == "||" && (other.is_string() || matches!(other, Type::Unknown | Type::CiText)) => Some(Type::Text),
        Type::HStore if !array => None,
        _ => Some(given.clone()),
    };
    Some((own(l, lb.clone(), &rb)?, own(r, rb, &lb)?))
}

/// Notes the extensions of an operator that names their schema: a stored expression keeps their operator
/// wherever they are moved, and whoever reads it needs no right to the schema. Without that right the name stays
/// as it is, which the binder refuses.
pub(crate) fn canonicalize_operator(catalog: &pgmem_catalog::Catalog, op: &mut OperatorName) {
    if let [schema] = op.qualifier.as_slice()
        && op.extensions.is_empty()
        && !pgmem_types::context::search_path().no_usage.contains(schema)
    {
        op.extensions = extensions_with_operator(catalog, schema, op);
    }
}

/// Takes the schema off the operators in `e`, a stored expression that is read again, of an extension on the
/// search path: they print without it, so any operator of that name can be found for operands of a new type.
/// Those of other extensions print with their schema and stay theirs.
pub(super) fn look_up_again(catalog: &pgmem_catalog::Catalog, e: &mut pgmem_ir::Expr) {
    let path = catalog.resolved_search_path();
    e.walk_leaves_mut(&mut |leaf| {
        if let pgmem_ir::Leaf::Operator(op) = leaf
            && op.extensions.iter().any(|name| catalog.extension(name).is_some_and(|e| path.contains(&e.schema)))
        {
            op.qualifier.clear();
            op.extensions.clear();
        }
    });
}
