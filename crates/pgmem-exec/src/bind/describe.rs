//! What `RowDescription` says of an expression besides its type: its type modifier (`exprTypmod`) and
//! the table or view column it is (`markTargetListOrigin`), worked out while it is bound.

use super::{Binder, Ctx, ScopeCol};
use crate::plan::{Expr, OutCol};
use pgmem_catalog::{ColumnDef, Oid};
use pgmem_ir as ir;
use pgmem_types::{Type, Value};

/// Whether PostgreSQL has a type modifier where pgmem has none (-1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Doubt {
    /// It has none either.
    #[default]
    None,
    /// Its parser has none, its planner may find one: `COALESCE(k, NULL)` becomes `k`, the call of a SQL
    /// function its body. `CREATE TABLE AS` stores that one.
    Planner,
    /// Its parser may have one: this is a table's column that was stored with the doubt above.
    Parser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Described {
    pub typmod: i32,
    pub doubt: Doubt,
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
        Described { typmod, doubt: Doubt::None, origin: (0, 0) }
    }

    /// The column `c` of a table, without saying which it is.
    pub(crate) fn stored(c: &ColumnDef) -> Described {
        Described { doubt: if c.typmod_unknown { Doubt::Parser } else { Doubt::None }, ..Described::computed(c.typmod) }
    }

    /// The same modifier, of a value that is no column.
    pub(super) fn without_origin(self) -> Described {
        Described { origin: (0, 0), ..self }
    }

    /// The modifier as the parser has it, where the planner looks no further: a function in FROM, `UNION ALL`,
    /// a subscript.
    pub(super) fn as_parsed(self) -> Described {
        Described { doubt: if self.doubt == Doubt::Planner { Doubt::None } else { self.doubt }, ..self }
    }

    /// A value made of `parts`, converted to `ty` where they have another type (`select_common_typmod`).
    pub(super) fn common<'t>(ty: &Type, parts: impl IntoIterator<Item = (&'t Type, Described)>) -> Described {
        let mut known = None;
        let mut doubt = Doubt::None;
        for (t, part) in parts {
            let part = if t == ty { part } else { Described::default() };
            if part.doubt != Doubt::None {
                doubt = doubt.max(part.doubt);
            } else if part.typmod < 0 || known.is_some_and(|k| k != part.typmod) {
                // None in common, whatever the others have.
                return Described::default();
            } else {
                known = Some(part.typmod);
            }
        }
        match doubt {
            Doubt::None => Described::computed(known.unwrap_or(-1)),
            _ => Described { doubt, ..Described::default() },
        }
    }

    /// [`Described::common`] of a `CASE` or `COALESCE`, of which the planner may leave only some of `parts`.
    pub(super) fn simplified<'t>(ty: &Type, parts: impl IntoIterator<Item = (&'t Type, Described)> + Clone) -> Described {
        let all = Described::common(ty, parts.clone());
        let may_find = |(t, part): (&Type, Described)| t == ty && (part.typmod >= 0 || part.doubt != Doubt::None);
        if all == Described::default() && parts.into_iter().any(may_find) {
            return Described { doubt: Doubt::Planner, ..all };
        }
        all
    }

    /// A cast to `to` with `typmod` of a value of type `from`: the value itself when it is that already. If the
    /// parser has a modifier for the value, the cast without one takes it away.
    pub(super) fn cast(self, from: &Type, to: &Type, typmod: i32) -> Described {
        match self.doubt {
            _ if from != to || self.typmod != typmod => Described::computed(typmod),
            Doubt::Parser => Described { doubt: Doubt::None, ..self },
            _ => self,
        }
    }
}

impl ScopeCol {
    /// The column `c` of a subquery or WITH query, read as one of `qualifier`.
    pub(super) fn of_output(qualifier: Option<String>, c: &OutCol) -> ScopeCol {
        ScopeCol {
            typmod: c.typmod,
            doubt: c.doubt,
            collation: c.collation,
            source: (c.table_oid, c.attnum),
            ..ScopeCol::new(qualifier, c.name.clone(), c.ty.clone())
        }
    }

    pub(super) fn described(&self) -> Described {
        // A table or view scan's own column (0: a column of a view's table that the view doesn't show).
        let own = self.perm.filter(|(_, attnum)| *attnum != 0);
        Described { typmod: self.typmod, doubt: self.doubt, origin: own.unwrap_or(self.source) }
    }
}

impl OutCol {
    pub(super) fn described(&self) -> Described {
        Described { typmod: self.typmod, doubt: self.doubt, origin: (self.table_oid, self.attnum) }
    }

    pub(super) fn describe(&mut self, d: Described) {
        (self.typmod, self.doubt) = (d.typmod, d.doubt);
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

impl Binder<'_> {
    /// Keeps what binding the node `e` to `bound` left in `described` if `e` is of a kind that sets it. Any
    /// other has no modifier, and what is there is of one of its parts.
    pub(super) fn leave_described(&self, e: &ir::Expr, bound: Option<&Expr>) {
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
            ir::Expr::Collate { .. } => self.described.get().without_origin(),
            ir::Expr::Function(_) if bound.is_some_and(|b| self.is_inlinable(b)) => {
                Described { doubt: Doubt::Planner, ..Described::default() }
            }
            _ => Described::default(),
        };
        self.described.set(d);
    }

    /// Whether `e` is the call of a user function whose body PostgreSQL's planner may put in its place
    /// (`inline_function`).
    fn is_inlinable(&self, e: &Expr) -> bool {
        let Expr::Call { func, args } = e else { return false };
        // The function's OID is the first argument.
        let Some(Expr::Const(Value::Oid(oid))) = args.first().filter(|_| func.name == super::expr::USER_FUNCTION) else {
            return false;
        };
        self.catalog.function_by_oid(*oid).is_some_and(|f| f.language == "sql" && !f.security_definer && f.config.is_empty())
    }

    /// The field `name` of a value of type `row`, bound to `field`. That of the whole row of the FROM item
    /// `item` (`(t).a`) is the item's column.
    pub(super) fn describe_field(&self, item: Option<&str>, row: &Type, name: &str, field: &Expr, ctx: &Ctx) -> Described {
        if let Type::Composite(oid) = row.base() {
            let fields = crate::usertypes::composite_fields(oid);
            let Some(at) = fields.iter().position(|f| f.name == name) else { return Described::default() };
            // By its place: the item can name its columns otherwise, and a view's can stand for an expression.
            let column = item.and_then(|item| {
                let scope = ctx.levels.iter().rev().map(|l| &l.scope).find(|s| s.has_qualifier(item))?;
                scope.row_of(item).get(at).map(|&i| scope.cols[i].described())
            });
            return column.unwrap_or_else(|| Described::computed(fields[at].typmod));
        }
        let column = match field {
            Expr::Col(i) => ctx.current().scope.cols.get(*i),
            Expr::Outer { depth, idx } => ctx.levels.iter().rev().nth(*depth).and_then(|l| l.scope.cols.get(*idx)),
            _ => None,
        };
        let described = column.map(ScopeCol::described).unwrap_or_default();
        if item.is_some() { described } else { described.without_origin() }
    }
}

/// The FROM item that `e` is the whole row of.
pub(super) fn whole_row_item(e: &Expr) -> Option<String> {
    match e {
        Expr::Row { whole: Some(w), .. } => Some(w.item.clone()),
        _ => None,
    }
}
