//! What `RowDescription` says of an expression besides its type: its type modifier (`exprTypmod`) and
//! the table or view column it is (`markTargetListOrigin`), worked out while it is bound.

use super::{Binder, Ctx, ScopeCol};
use crate::plan::{Expr, OutCol};
use pgmem_catalog::Oid;
use pgmem_ir as ir;
use pgmem_types::Type;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Described {
    pub typmod: i32,
    /// The relation OID and attnum of the column the expression is; zeros when it is none.
    pub origin: (Oid, i16),
}

impl Default for Described {
    fn default() -> Described {
        Described::computed(-1)
    }
}

impl Described {
    /// A value that is no column.
    pub(crate) fn computed(typmod: i32) -> Described {
        Described { typmod, origin: (0, 0) }
    }

    /// A cast to `to` with `typmod` of a value of type `from`: the value itself when it is that already.
    pub(super) fn cast(self, from: &Type, to: &Type, typmod: i32) -> Described {
        if from == to && self.typmod == typmod { self } else { Described::computed(typmod) }
    }
}

impl ScopeCol {
    /// The column `c` of a subquery or WITH query, read as one of `qualifier`.
    pub(super) fn of_output(qualifier: Option<String>, c: &OutCol) -> ScopeCol {
        ScopeCol {
            typmod: c.typmod,
            collation: c.collation,
            source: (c.table_oid, c.attnum),
            ..ScopeCol::new(qualifier, c.name.clone(), c.ty.clone())
        }
    }

    pub(super) fn described(&self) -> Described {
        // A table or view scan's own column (0: a column of a view's table that the view doesn't show).
        let own = self.perm.filter(|(_, attnum)| *attnum != 0);
        Described { typmod: self.typmod, origin: own.unwrap_or(self.source) }
    }
}

impl OutCol {
    pub(super) fn described(&self) -> Described {
        Described { typmod: self.typmod, origin: (self.table_oid, self.attnum) }
    }

    pub(super) fn describe(&mut self, d: Described) {
        self.typmod = d.typmod;
        (self.table_oid, self.attnum) = d.origin;
    }

    /// The column `c` of the FROM clause, as `*` outputs it.
    pub(super) fn of_scope(c: &ScopeCol) -> OutCol {
        let mut out = OutCol::new(c.name.clone(), c.ty.clone());
        out.collation = c.collation;
        out.describe(c.described());
        out
    }
}

/// The type modifier of a column or expression made of expressions of its type with these ones
/// (`select_common_typmod`).
pub(super) fn common_typmod(typmods: impl IntoIterator<Item = i32>) -> i32 {
    let mut typmods = typmods.into_iter();
    let first = typmods.next().unwrap_or(-1);
    if typmods.all(|t| t == first) { first } else { -1 }
}

/// [`common_typmod`] of parts of the types and modifiers `parts`, converted to `ty` where they have another.
pub(super) fn converted_typmod<'t>(ty: &Type, parts: impl IntoIterator<Item = (&'t Type, i32)>) -> i32 {
    common_typmod(parts.into_iter().map(|(t, typmod)| if t == ty { typmod } else { -1 }))
}

impl Binder<'_> {
    /// Keeps what binding the node `e` left in `described` if `e` is of a kind that sets it. Any other has no
    /// modifier, and what is there is of one of its parts.
    pub(super) fn leave_described(&self, e: &ir::Expr) {
        let d = match e {
            ir::Expr::Column(_)
            | ir::Expr::Cast { .. }
            | ir::Expr::TypedString { .. }
            | ir::Expr::FieldAccess { .. }
            | ir::Expr::Subquery(_)
            | ir::Expr::ArraySubquery(_)
            | ir::Expr::Case { .. }
            | ir::Expr::Array(_)
            | ir::Expr::Subscript { .. } => return,
            ir::Expr::Function(f) if matches!(f.name.0.as_slice(), [n] if matches!(n.as_str(), "coalesce" | "greatest" | "least" | "nullif")) =>
            {
                return;
            }
            ir::Expr::Collate { .. } => Described::computed(self.described.get().typmod),
            _ => Described::default(),
        };
        self.described.set(d);
    }

    /// The field `name` of a value of type `row`, bound to `field`. That of a FROM item's whole row
    /// (`(t).a`, `whole`) is the item's column.
    pub(super) fn describe_field(&self, whole: bool, row: &Type, name: &str, field: &Expr, ctx: &Ctx) -> Described {
        let column = match field {
            Expr::Col(i) => ctx.current().scope.cols.get(*i),
            Expr::Outer { depth, idx } => ctx.levels.iter().rev().nth(*depth).and_then(|l| l.scope.cols.get(*idx)),
            _ => None,
        };
        match (column, row.base()) {
            (Some(c), _) if whole => c.described(),
            (_, Type::Composite(oid)) => {
                let field = crate::usertypes::composite_fields(oid).into_iter().find(|f| f.name == name);
                Described::computed(field.map_or(-1, |f| f.typmod))
            }
            (c, _) => Described::computed(c.map_or(-1, |c| c.typmod)),
        }
    }
}

/// Whether `e` is the whole row of a FROM item.
pub(super) fn is_whole_row(e: &Expr) -> bool {
    matches!(e, Expr::Row { whole: Some(_), .. })
}
