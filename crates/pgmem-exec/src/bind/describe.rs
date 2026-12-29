//! What `RowDescription` says of an expression besides its type: its type modifier (`exprTypmod`) and
//! the table or view column it is (`markTargetListOrigin`), worked out while it is bound.

use super::{Binder, Ctx, ScopeCol};
use crate::plan::{Expr, OutCol};
use pgmem_catalog::{ColumnDef, FunctionDef, Oid};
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

/// What PostgreSQL's planner does with a part of a `CASE` or `COALESCE` (`eval_const_expressions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Left {
    /// Leaves it out: a NULL in a `COALESCE`, a result whose condition is never true.
    Out,
    In,
    /// Leaves out what follows it: another constant in a `COALESCE`, a result whose condition is always true.
    Last,
    /// One of these, by a constant that pgmem doesn't compute here: the call of a user function.
    Unknown,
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

    /// [`Described::common`] of all `parts` of a `CASE` or `COALESCE`. Where these have no modifier in common,
    /// the planner finds one if those it leaves do: `left` says for each part, in the order the planner takes
    /// them, whether it does.
    pub(super) fn simplified<'t>(
        ty: &Type,
        parts: impl IntoIterator<Item = (&'t Type, Described)> + Clone,
        left: impl Fn(usize) -> Left,
    ) -> Described {
        let all = Described::common(ty, parts.clone());
        let may_find = |(t, part): (&Type, Described)| t == ty && (part.typmod >= 0 || part.doubt != Doubt::None);
        if all != Described::default() || !parts.clone().into_iter().any(may_find) {
            return all;
        }
        let found = |parts: &[(&Type, Described)]| Described::common(ty, parts.iter().copied()) != Described::default();
        let mut kept = Vec::new();
        for (i, part) in parts.into_iter().enumerate() {
            match left(i) {
                Left::Out => continue,
                Left::In => kept.push(part),
                Left::Last => {
                    kept.push(part);
                    break;
                }
                Left::Unknown => {
                    // The last one if the condition is true, none if it is false.
                    kept.push(part);
                    if found(&kept) {
                        break;
                    }
                    kept.pop();
                }
            }
        }
        if found(&kept) { Described { doubt: Doubt::Planner, ..all } } else { all }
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
            ir::Expr::Function(f) if matches!(f.name.0.as_slice(), [n] if matches!(n.as_str(), "coalesce" | "greatest" | "least" | "nullif" | "__pgmem_json_value" | "__pgmem_json_query")) =>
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
        self.user_function(e).is_some_and(|f| f.language == "sql" && !f.security_definer && f.config.is_empty())
    }

    /// The user function that `e` calls.
    fn user_function(&self, e: &Expr) -> Option<&FunctionDef> {
        let Expr::Call { func, args } = e else { return None };
        // The function's OID is the first argument.
        let Some(Expr::Const(Value::Oid(oid))) = args.first().filter(|_| func.name == super::expr::USER_FUNCTION) else {
            return None;
        };
        self.catalog.function_by_oid(*oid).map(|f| &**f)
    }

    /// What the planner does with the argument `e` of a `COALESCE`.
    pub(super) fn argument_left(e: &Expr) -> Left {
        match crate::fold::check_stored(e) {
            Ok(Expr::Const(Value::Null)) => Left::Out,
            Ok(Expr::Const(_)) => Left::Last,
            _ => Left::In,
        }
    }

    /// What the planner does with the result of a `CASE` for the condition `e`.
    pub(super) fn result_left(&self, e: &Expr) -> Left {
        match crate::fold::check_stored(e) {
            Ok(Expr::Const(Value::Bool(true))) => Left::Last,
            Ok(Expr::Const(_)) => Left::Out,
            Ok(e) if self.may_be_constant(&e) => Left::Unknown,
            _ => Left::In,
        }
    }

    /// Whether the planner may compute `e`, which folding left: it reads no column, but a parameter or a user
    /// function that is immutable or inlined.
    fn may_be_constant(&self, e: &Expr) -> bool {
        let mut found = false;
        e.walk(&mut |x| {
            found |= match x {
                Expr::Param(_) => true,
                Expr::Call { .. } => self.user_function(x).is_some_and(|f| f.volatility == 'i') || self.is_inlinable(x),
                _ => false,
            };
        });
        found && e.is_constant()
    }

    /// The field `name` of `e`, the expression bound last: a value of type `row`. The field is bound to `field`.
    /// That of the whole row of the FROM item `item` (`(t).a`) is the item's column.
    pub(super) fn describe_field(&self, e: &ir::Expr, item: Option<&str>, row: &Type, name: &str, field: &Expr, ctx: &Ctx) -> Described {
        if matches!(e, ir::Expr::Row(_)) {
            // f1, f2, ...: the modifier that the parser has for the item, which the planner doesn't change.
            let at = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok()?.checked_sub(1));
            let part = at.and_then(|i| self.row_items.borrow().get(i).copied());
            return part.unwrap_or_default().without_origin().as_parsed();
        }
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
