//! Which collation an expression has (Postgres' `parse_collate.c`): derived from its parts while
//! it is bound, for `COLLATION FOR` and for comparison and sorting (`crate::collation`).

use super::ddl::{DEFAULT_COLLATION, collatable, column_collation_oid};
use super::{Binder, ScopeCol, feature};
use crate::plan::{Expr, Func, OutCol};
use pgmem_catalog::Oid;
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Type, Value};

/// `CollateStrength` with its collation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Collation {
    /// Nothing below the node has a collation.
    #[default]
    None,
    Implicit(Oid),
    /// Implicit collations that disagree.
    Conflict,
    /// A `COLLATE` clause.
    Explicit(Oid),
}

impl Collation {
    /// `merge_collation_state`: two siblings' collations as their parent sees them. A
    /// non-default implicit collation beats the default one.
    pub(crate) fn merge(self, other: Collation) -> Collation {
        use Collation::{Conflict, Explicit, Implicit, None};
        match (self, other) {
            (Explicit(_), _) | (_, None) => self,
            (_, Explicit(_)) | (None, _) => other,
            (Conflict, _) | (_, Conflict) => Conflict,
            (Implicit(a), Implicit(b)) if a == b || b == DEFAULT_COLLATION => self,
            (Implicit(DEFAULT_COLLATION), Implicit(_)) => other,
            (Implicit(_), Implicit(_)) => Conflict,
        }
    }

    fn implicit(oid: Oid) -> Collation {
        if oid == 0 { Collation::None } else { Collation::Implicit(oid) }
    }

    /// The collation of a query's output column: 0 when it has none though its type does.
    pub(crate) fn of_output(self) -> Option<Oid> {
        match self {
            Collation::None => None,
            Collation::Implicit(oid) | Collation::Explicit(oid) => Some(oid),
            Collation::Conflict => Some(0),
        }
    }

    /// The collation a query's output column gives the expressions that read it.
    pub(crate) fn of_column(collation: Option<Oid>, ty: &Type) -> Collation {
        Collation::implicit(collation.unwrap_or_else(|| type_collation(ty)))
    }
}

/// `get_typcollation`: 0 for a type without collations.
fn type_collation(ty: &Type) -> Oid {
    match ty {
        Type::Text | Type::Varchar | Type::Bpchar => DEFAULT_COLLATION,
        ty if collatable(ty) => column_collation_oid(ty, None),
        _ => 0,
    }
}

/// The collation of the column two set operation branches or `VALUES` rows share.
pub(crate) fn common(columns: impl IntoIterator<Item = Collation>) -> Option<Oid> {
    columns.into_iter().fold(Collation::None, Collation::merge).of_output()
}

/// The collation of an output column, as a sibling to merge.
pub(crate) fn of_out_col(c: &OutCol) -> Collation {
    Collation::of_column(c.collation, &c.ty)
}

impl Binder<'_> {
    /// `assign_collations_walker` for the bound node `e` of type `ty`: `inner` is what its
    /// children merged to, or for a reference the collation of what it names.
    fn node_collation(&self, e: &ir::Expr, ty: &Type, inner: Collation) -> Collation {
        match e {
            ir::Expr::Collate { collation, .. } => {
                let found = crate::collation::find(self.catalog, collation).ok().flatten();
                Collation::Explicit(found.unwrap_or_else(|| crate::collation::unlisted_oid(collation.base())))
            }
            // A Var, a SubLink or a FieldSelect: the children do not count.
            ir::Expr::Column(_) | ir::Expr::Subquery(_) | ir::Expr::ArraySubquery(_) | ir::Expr::FieldAccess { .. } => {
                if type_collation(ty) == 0 { Collation::None } else { inner }
            }
            // A COLLATE below a cast is put back above it (`coerce_to_target_type`).
            ir::Expr::Cast { expr, .. } if matches!(**expr, ir::Expr::Collate { .. }) && type_collation(ty) != 0 => inner,
            _ => match type_collation(ty) {
                0 => Collation::None,
                // CoerceToDomain: a domain's own COLLATE beats the value's.
                own if ty.is_domain() && own != DEFAULT_COLLATION => Collation::Implicit(own),
                own if inner == Collation::None => Collation::Implicit(own),
                _ => inner,
            },
        }
    }

    /// Merges the collation of the node `e` just bound, of type `ty`, into that of its
    /// `siblings` bound before it.
    pub(super) fn leave_node(&self, e: &ir::Expr, ty: &Type, siblings: Collation) {
        let own = self.node_collation(e, ty, self.collation.get());
        self.last_collation.set(own);
        self.collation.set(siblings.merge(own));
    }

    /// A reference to `field` of a value of type `ty`: its collation is the node's.
    pub(super) fn note_field_collation(&self, ty: &Type, field: &str) {
        let Type::Composite(oid) = ty.base() else { return self.collation.set(Collation::None) };
        let found = crate::usertypes::composite_fields(oid).into_iter().find(|f| f.name == field);
        let own = |f: pgmem_types::usertype::Field| Collation::of_column(f.collation, &f.ty);
        self.collation.set(found.map_or(Collation::None, own));
    }

    /// Runs `f`, which binds parts of an expression that do not affect its collation (a CASE's
    /// operand, an aggregate's ORDER BY).
    pub(super) fn apart<T>(&self, f: impl FnOnce() -> T) -> T {
        let before = self.collation.get();
        let out = f();
        self.collation.set(before);
        out
    }

    /// A reference to `c`: its collation is the node's.
    pub(super) fn note_column_collation(&self, c: &ScopeCol) {
        self.collation.set(Collation::of_column(c.collation, &c.ty));
    }

    /// A reference by name to an argument of type `ty`: its type's collation is the node's.
    pub(super) fn note_argument_collation(&self, ty: &Type) {
        self.collation.set(Collation::of_column(None, ty));
    }

    /// `pg_collation_for(arg)`, whose argument was just bound. The argument stays in the tree
    /// (it may hold an aggregate).
    pub(super) fn bind_collation_for(&self, arg: Expr, ty: &Type) -> SqlResult<super::expr::Bound> {
        let supported = *ty == Type::Unknown || type_collation(ty) != 0;
        let name = match self.collation.get() {
            _ if !supported => Value::Text(ty.name()),
            Collation::Explicit(oid) | Collation::Implicit(oid) if crate::collation::is_unlisted(oid) => {
                return Err(feature("COLLATION FOR a collation that is not in pg_collation"));
            }
            Collation::Implicit(oid) | Collation::Explicit(oid) => {
                crate::collation::display(self.catalog, oid).map_or(Value::Null, Value::Text)
            }
            Collation::None | Collation::Conflict => Value::Null,
        };
        let f = if supported { |a: &[Value], _: &crate::eval::EvalCtx| Ok(a[1].clone()) } else { not_collatable };
        let func = Func { name: "pg_collation_for", f, strict: false, immutable: None };
        Ok((Expr::Call { func, args: vec![arg, Expr::Const(name)] }, Type::Text))
    }
}

/// `pg_collation_for` of a type without collations fails when it runs.
fn not_collatable(args: &[Value], _: &crate::eval::EvalCtx) -> SqlResult<Value> {
    let Value::Text(ty) = &args[1] else { return Ok(Value::Null) };
    Err(SqlError::datatype_mismatch(format!("collations are not supported by type {ty}")))
}

#[cfg(test)]
mod tests {
    use super::Collation::{Conflict, Explicit, Implicit, None};
    use super::DEFAULT_COLLATION;

    #[test]
    fn merging() {
        const C: u32 = 950;
        const POSIX: u32 = 951;
        for (a, b, merged) in [
            (None, None, None),
            (None, Implicit(C), Implicit(C)),
            (Implicit(DEFAULT_COLLATION), Implicit(C), Implicit(C)),
            (Implicit(C), Implicit(POSIX), Conflict),
            (Conflict, Implicit(C), Conflict),
            (Conflict, Explicit(C), Explicit(C)),
            (Implicit(POSIX), Explicit(C), Explicit(C)),
        ] {
            assert_eq!(a.merge(b), merged, "{a:?} {b:?}");
            assert_eq!(b.merge(a), merged, "{b:?} {a:?}");
        }
    }
}
