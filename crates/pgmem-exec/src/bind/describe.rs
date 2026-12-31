//! What `RowDescription` says of an expression besides its type: its type modifier (`exprTypmod`) and
//! the table or view column it is (`markTargetListOrigin`), worked out while it is bound.

use super::collate::Collation;
use super::expr::{Bound, output_name};
use super::select::{bare_name, map_children, ordinal};
use super::{Binder, Clause, Ctx, Scope, ScopeCol, resolve_cast_type};
use crate::plan::{Expr, OutCol, Rel};
use pgmem_catalog::{ColumnDef, FunctionDef, Oid};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, Type, Value};
use std::sync::{Arc, OnceLock};

/// Whether PostgreSQL has a type modifier where pgmem has none (-1), and which, if pgmem can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Doubt {
    /// It has none either.
    #[default]
    None,
    /// Its parser has none, its planner may find one: `COALESCE(k, NULL)` becomes `k`, the call of a SQL
    /// function its body. `CREATE TABLE AS` stores that one.
    Planner(Option<i32>),
    /// Its parser may have one: this is a table's column that was stored without the one above.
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

/// The expression of a query's output column. It is folded when a query above asks for the constant it is.
#[derive(Debug)]
pub(crate) struct Computed {
    expr: Expr,
    /// The columns it reads that may be constants themselves.
    reads: Vec<(usize, Arc<Computed>)>,
    constant: OnceLock<Option<Expr>>,
}

impl PartialEq for Computed {
    fn eq(&self, other: &Computed) -> bool {
        self.expr == other.expr
    }
}

impl Computed {
    /// Of the output `e` of a query whose FROM clause has the columns `cols`. None if it is surely no constant.
    pub(super) fn of(e: &Expr, cols: &[ScopeCol]) -> Option<Arc<Computed>> {
        let computed = |i: usize| cols.get(i).and_then(|c| c.computed.clone());
        if let Expr::Col(i) = e {
            return computed(*i);
        }
        let mut reads: Vec<(usize, Arc<Computed>)> = Vec::new();
        let mut may_fold = false;
        e.walk(&mut |x| match x {
            Expr::Const(_) | Expr::Param(_) => may_fold = true,
            Expr::Col(i) if !reads.iter().any(|(read, _)| read == i) => reads.extend(computed(*i).map(|c| (*i, c))),
            _ => {}
        });
        (may_fold || !reads.is_empty()).then(|| Arc::new(Computed { expr: e.clone(), reads, constant: OnceLock::new() }))
    }

    /// The constant it is; a parameter stands for one that pgmem doesn't compute here ([`Left::Unknown`]).
    fn constant(&self, b: &Binder) -> Option<&Expr> {
        let fold = || {
            pgmem_types::stack::check().ok()?;
            let read = |x: &Expr| match x {
                Expr::Col(i) => self.reads.iter().find(|(read, _)| read == i)?.1.constant(b).cloned(),
                _ => None,
            };
            match crate::fold::check_stored(&put_constants(&self.expr, read)).ok()? {
                e @ Expr::Const(_) => Some(e),
                e => b.may_be_constant(&e).then_some(Expr::Param(0)),
            }
        };
        self.constant.get_or_init(fold).as_ref()
    }
}

/// `e` with what `constant` finds for a part of it in the place of that part.
fn put_constants(e: &Expr, constant: impl Fn(&Expr) -> Option<Expr>) -> Expr {
    let put = e.clone().transform(&mut |x| Ok(constant(&x).unwrap_or(x)));
    put.unwrap_or_else(|_| e.clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Described {
    pub typmod: i32,
    pub doubt: Doubt,
    /// Whether the planner finds the modifier only once it has put a GROUP BY item, folded by itself, in its
    /// place ([`Binder::describe_as_group_item`]).
    pub of_item: bool,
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
        Described { typmod, doubt: Doubt::None, of_item: false, origin: (0, 0) }
    }

    /// The column `c` of a table, without saying which it is.
    pub(crate) fn stored(c: &ColumnDef) -> Described {
        let doubt = if c.typmod_unknown { Doubt::Parser } else { Doubt::None };
        Described { doubt, ..Described::computed(c.typmod) }
    }

    /// The modifier PostgreSQL has (-1: none), its planner if need be. None if pgmem doesn't know.
    pub(crate) fn found(self) -> Option<i32> {
        match self.doubt {
            Doubt::None => Some(self.typmod),
            Doubt::Planner(typmod) => typmod,
            Doubt::Parser => None,
        }
    }

    /// The value where only the planner finds the modifier: the parser sees the call of a function.
    fn planned(self) -> Described {
        match self.found() {
            Some(typmod) if typmod < 0 => Described::default(),
            found => Described { doubt: Doubt::Planner(found), of_item: self.of_item, ..Described::default() },
        }
    }

    /// The column of a subquery or WITH query that PostgreSQL may not pull up: what reads it may see the
    /// modifier that the parser has, not the planner's.
    pub(super) fn not_pulled_up(self) -> Described {
        Described { doubt: if matches!(self.doubt, Doubt::Planner(_)) { Doubt::Planner(None) } else { self.doubt }, ..self }
    }

    /// The same modifier, of a value that is no column.
    pub(super) fn without_origin(self) -> Described {
        Described { origin: (0, 0), ..self }
    }

    /// The modifier as the parser has it, where the planner looks no further: a function in FROM, `UNION ALL`,
    /// a subscript.
    pub(super) fn as_parsed(self) -> Described {
        Described { doubt: if matches!(self.doubt, Doubt::Planner(_)) { Doubt::None } else { self.doubt }, of_item: false, ..self }
    }

    /// A value made of `parts`, converted to `ty` where they have another type (`select_common_typmod`).
    pub(super) fn common<'t>(ty: &Type, parts: impl IntoIterator<Item = (&'t Type, Described)>) -> Described {
        let mut known = None;
        let (mut all_known, mut planner, mut parser, mut of_item) = (true, false, false, false);
        for (t, part) in parts {
            let part = if t == ty { part } else { Described::default() };
            planner |= matches!(part.doubt, Doubt::Planner(_));
            parser |= part.doubt == Doubt::Parser;
            of_item |= part.of_item;
            match part.found() {
                // None in common, whatever the others have.
                Some(typmod) if typmod < 0 || known.is_some_and(|k| k != typmod) => return Described::default(),
                Some(typmod) => known = Some(typmod),
                None => all_known = false,
            }
        }
        let found = known.filter(|_| all_known);
        let doubt = match (parser, planner) {
            (true, false) => Doubt::Parser,
            // The parser has none for one part, so none in common.
            (_, true) => Doubt::Planner(found),
            (false, false) => return Described::computed(known.unwrap_or(-1)),
        };
        Described { doubt, of_item, ..Described::default() }
    }

    /// [`Described::common`] of all `parts` of a `CASE` or `COALESCE`. Where these have no known modifier in
    /// common, the planner finds that of those it leaves: `left` says for each part, in the order the planner
    /// takes them, whether it does.
    pub(super) fn simplified<'t>(
        ty: &Type,
        parts: impl IntoIterator<Item = (&'t Type, Described)> + Clone,
        left: impl Fn(usize) -> Left,
    ) -> Described {
        let all = Described::common(ty, parts.clone());
        let may_find = |(t, part): (&Type, Described)| t == ty && (part.typmod >= 0 || part.doubt != Doubt::None);
        let in_common = all.found().is_some_and(|typmod| typmod >= 0);
        // What it leaves still tells whether the modifier is that of a GROUP BY item.
        if in_common && !all.of_item || !parts.clone().into_iter().any(may_find) {
            return all;
        }
        let common = |parts: &[(&Type, Described)]| Described::common(ty, parts.iter().copied());
        let mut kept = Vec::new();
        let mut certain = true;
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
                    certain = false;
                    kept.push(part);
                    if common(&kept) != Described::default() {
                        break;
                    }
                    kept.pop();
                }
            }
        }
        let kept = common(&kept);
        if in_common {
            return Described { of_item: kept.of_item || !certain, ..all };
        }
        if kept == Described::default() {
            return all;
        }
        let found = kept.found().filter(|_| certain);
        // Where the parser may have one, it need not be the planner's.
        let doubt = if all.doubt == Doubt::Parser { Doubt::Parser } else { Doubt::Planner(found) };
        Described { doubt, of_item: kept.of_item, ..all }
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

/// The conversions of a NULL that is only cast, each to a type with a modifier: `NULL::int::numeric(8,2)` is an
/// `int4`, then a `numeric`, then one of that precision. PostgreSQL's parser keeps them all, pgmem's binder only
/// the NULL.
type NullCasts = Vec<(Type, i32)>;

/// An item of GROUP BY, bound.
pub(crate) struct GroupItem {
    expr: Expr,
    ty: Type,
    /// If it is a NULL, how it is converted.
    casts: Option<NullCasts>,
    /// Tells one with a `COLLATE` clause from one without.
    collation: Collation,
    described: Described,
}

impl GroupItem {
    /// Whether folding it found something that its description has only from there.
    fn is_folded(&self) -> bool {
        matches!(self.described.doubt, Doubt::Planner(_))
    }

    /// Whether it is `e`, of type `ty`, or if `e` is a NULL converted by `casts`, what that is before the last of
    /// them. A NULL is bound to the same constant whatever its type.
    fn is(&self, e: &Expr, ty: &Type, casts: Option<&NullCasts>) -> bool {
        self.expr == *e
            && match (e, &self.casts, casts) {
                (Expr::Const(Value::Null), Some(item), Some(casts)) => casts.starts_with(item),
                (Expr::Const(_), ..) => self.ty == *ty,
                _ => true,
            }
    }
}

impl ScopeCol {
    /// The column `c` of a subquery or WITH query, read as one of `qualifier`.
    pub(super) fn of_output(qualifier: Option<String>, c: &OutCol) -> ScopeCol {
        ScopeCol {
            typmod: c.typmod,
            doubt: c.doubt,
            computed: c.computed.clone(),
            collation: c.collation,
            source: (c.table_oid, c.attnum),
            ..ScopeCol::new(qualifier, c.name.clone(), c.ty.clone())
        }
    }

    pub(super) fn described(&self) -> Described {
        // A table or view scan's own column (0: a column of a view's table that the view doesn't show).
        let own = self.perm.filter(|(_, attnum)| *attnum != 0);
        Described { doubt: self.doubt, origin: own.unwrap_or(self.source), ..Described::computed(self.typmod) }
    }
}

impl OutCol {
    pub(crate) fn described(&self) -> Described {
        Described { doubt: self.doubt, origin: (self.table_oid, self.attnum), ..Described::computed(self.typmod) }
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
            // `bind_user_call` left what the planner finds.
            ir::Expr::Function(_) if bound.is_some_and(|b| self.is_inlinable(b)) => return,
            _ => Described::default(),
        };
        self.described.set(d);
    }

    /// What the planner finds for a call of `def`, of result type `ret`, once its body is in its place: that of
    /// the argument that the body is. `args` are those passed, before they are converted.
    pub(super) fn describe_inlined(def: &FunctionDef, ret: &Type, args: &[(Type, Described)]) -> Described {
        let unknown = Described { doubt: Doubt::Planner(None), ..Described::default() };
        // Without a modifier to keep, the body isn't worth parsing.
        if !args.iter().any(|(ty, arg)| ty == ret && arg.found() != Some(-1)) {
            return unknown;
        }
        match crate::functions::returned_argument(def).and_then(|i| args.get(i)) {
            Some((ty, arg)) if ty == ret => arg.planned(),
            // The conversion to the parameter's type has none.
            Some(_) => Described::default(),
            None => unknown,
        }
    }

    /// Whether `e` is the call of a user function whose body PostgreSQL's planner may put in its place
    /// (`inline_function`).
    pub(super) fn is_inlinable(&self, e: &Expr) -> bool {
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

    /// Whether PostgreSQL's planner surely puts the subquery `q` of a FROM clause, bound to `rel`, in its place
    /// there (`is_simple_subquery`).
    pub(super) fn is_pulled_up(&self, q: &ir::Query, rel: &Rel) -> bool {
        let ir::SetExpr::Select(select) = &q.body else { return false };
        let plain_query = q.with.is_none() && q.order_by.is_empty() && q.limit.is_none() && q.offset.is_none() && q.locking.is_empty();
        let plain_select = select.distinct == ir::Distinct::All
            && select.group_by.is_empty()
            && select.grouping_sets.is_none()
            && select.having.is_none()
            && select.windows.is_empty();
        let Rel::Project { input, exprs } = rel else { return false };
        plain_query
            && plain_select
            && crate::fold::is_flat(input)
            && !exprs.iter().any(|e| crate::fold::calls_any_volatile(self.catalog, e))
    }

    /// `e` with the constants of the subqueries that the planner pulls up in the place of their columns.
    fn pull_up(&self, e: &Expr, ctx: &Ctx) -> Expr {
        put_constants(e, |x| {
            let (depth, idx) = match x {
                Expr::Col(i) => (0, *i),
                Expr::Outer { depth, idx } => (*depth, *idx),
                _ => return None,
            };
            let level = ctx.levels.iter().rev().nth(depth).filter(|l| !l.reads_groups.get())?;
            level.scope.cols.get(idx)?.computed.as_ref()?.constant(self).cloned()
        })
    }

    /// The GROUP BY items of `s`, bound ahead of its select list with what the planner finds for each, to describe
    /// the list. Nothing else is kept of it: an item that doesn't bind is reported in its turn, and a parameter
    /// gets its type then. One with a subquery is left out, so that nested ones aren't bound over and over.
    pub(super) fn describe_group_items(&self, s: &ir::Select, scope: &Scope, sctx: &Ctx) -> Vec<GroupItem> {
        // Nothing else asks what the planner leaves.
        let folds = |item: &ir::SelectItem| {
            let ir::SelectItem::Expr { expr, .. } = item else { return false };
            let mut found = false;
            expr.walk(&mut |x| {
                found |= match x {
                    ir::Expr::Case { .. } => true,
                    ir::Expr::Function(f) => f.name.base() == "coalesce",
                    _ => false,
                }
            });
            found
        };
        if !s.projection.iter().any(folds) {
            return Vec::new();
        }
        let list = listed_items(s, scope);
        let params = self.params.borrow().clone();
        let untyped_args = self.untyped_args.borrow().len();
        let mut items = Vec::new();
        for g in &s.group_by {
            let output = match ordinal(g) {
                Some(n) => Some(n.checked_sub(1).and_then(|i| list.get(i))),
                None => bare_name(g)
                    .filter(|n| !scope.cols.iter().any(|c| c.name == *n))
                    .and_then(|n| list.iter().find(|(name, _)| *name == n))
                    .map(Some),
            };
            let (e, clause) = match output {
                Some(Some((_, Some(e)))) => (*e, Clause::SelectList),
                // A column of a `*`, which is no constant in a grouped query, or no output column.
                Some(_) => continue,
                None => (g, Clause::GroupBy),
            };
            if crate::explain::has_subquery(e) {
                continue;
            }
            let ctx = sctx.with_clause(clause);
            if let Ok(((expr, ty), collation)) = self.quietly(|| self.apart(|| self.bind_with_collation(e, &ctx))) {
                // `GROUP BY NULL` is of a text.
                let ty = if ty == Type::Unknown { Type::Text } else { ty };
                let casts = self.null_casts(e, &ty);
                items.push(GroupItem { expr, ty, casts, collation, described: self.described.get() });
            }
        }
        *self.params.borrow_mut() = params;
        self.untyped_args.borrow_mut().truncate(untyped_args);
        items
    }

    /// Describes `bound`, a part of the select list of a grouped query that `node` was bound to, as the GROUP BY
    /// item that it equals: PostgreSQL's planner folds the item by itself, then puts it there.
    pub(super) fn describe_as_group_item(&self, node: &ir::Expr, bound: &SqlResult<Bound>, ctx: &Ctx) {
        let Ok((e, _)) = bound else { return };
        let (d, collation) = (self.described.get(), self.last_collation.get());
        let items = ctx.current().group_items.borrow();
        let same =
            |item: &&GroupItem| item.is_folded() && item.described.typmod == d.typmod && item.collation == collation && item.expr == *e;
        if let Some(item) = items.iter().find(same) {
            self.described.set(Described { doubt: item.described.doubt, of_item: true, ..d });
        } else if matches!(node, ir::Expr::Collate { .. }) && d.of_item {
            // `COLLATE` keeps the modifier that its operand, folded, has before the item is put there.
            self.described.set(d.as_parsed());
        }
    }

    /// `e` with a column in the place of each part that is a GROUP BY item of the query, if it reads its groups:
    /// PostgreSQL 18 doesn't fold such a part with the rest. In a subquery only columns stand for items.
    /// `written` is what was bound to `e`, its type, and the type it is converted to; None: `e` is the comparison
    /// that a `CASE` with an operand makes of it, which isn't written.
    fn read_groups(&self, e: &Expr, written: Option<(Option<&ir::Expr>, &Type, &Type)>, ctx: &Ctx) -> Expr {
        fn read(e: Expr, items: &[GroupItem]) -> SqlResult<Expr> {
            if items.iter().any(|item| item.expr == e) {
                return Ok(Expr::Col(usize::MAX));
            }
            map_children(e, &mut |part| read(part, items))
        }
        let level = ctx.current();
        let items = level.group_items.borrow();
        if !level.reads_groups.get() || items.is_empty() {
            return e.clone();
        }
        if let Some((node, ty, to)) = written {
            let casts = node.filter(|_| matches!(e, Expr::Const(Value::Null))).and_then(|node| self.null_casts(node, to));
            if items.iter().any(|item| item.is(e, ty, casts.as_ref())) {
                return Expr::Col(usize::MAX);
            }
        }
        let read = map_children(e.clone(), &mut |part| read(part, &items));
        read.unwrap_or_else(|_| e.clone())
    }

    /// The conversions of `node` if it is a NULL that is only cast, up to the implicit one to `to`.
    fn null_casts(&self, node: &ir::Expr, to: &Type) -> Option<NullCasts> {
        fn convert(casts: &mut NullCasts, ty: Type, typmod: i32) {
            // A length or precision is a conversion of its own, after that to the type.
            if casts.last().is_none_or(|(last, _)| *last != ty) {
                casts.push((ty.clone(), -1));
            }
            if casts.last().is_some_and(|(_, last)| *last != typmod) {
                casts.push((ty, typmod));
            }
        }
        let mut written = Vec::new();
        let mut node = node;
        while let ir::Expr::Cast { expr, ty } = node {
            written.push(ty);
            node = expr;
        }
        if !matches!(node, ir::Expr::Literal(ir::Literal::Null)) {
            return None;
        }
        let mut casts = Vec::new();
        for ty in written.into_iter().rev() {
            let (ty, typmod) = resolve_cast_type(self.catalog, ty).ok()?;
            convert(&mut casts, ty, typmod);
        }
        if casts.last().is_none_or(|(last, _)| last != to) {
            convert(&mut casts, to.clone(), -1);
        }
        Some(casts)
    }

    /// What the planner does with the argument `e` of a `COALESCE`, which `node` of type `ty` was bound and
    /// converted to; `to` is the type of the `COALESCE`. No `node`: it is an element of a `VARIADIC` array.
    pub(super) fn argument_left(&self, e: &Expr, node: Option<&ir::Expr>, ty: &Type, to: &Type, ctx: &Ctx) -> Left {
        match crate::fold::check_stored(&self.pull_up(&self.read_groups(e, Some((node, ty, to)), ctx), ctx)) {
            Ok(Expr::Const(Value::Null)) => Left::Out,
            Ok(Expr::Const(_)) => Left::Last,
            Ok(e) if self.may_be_constant(&e) => Left::Unknown,
            _ => Left::In,
        }
    }

    /// What the planner does with the result of a `CASE` for the condition `e`, which `node` was bound to, or
    /// without a `node` for `e`, its operand compared to a value.
    pub(super) fn result_left(&self, e: &Expr, node: Option<&ir::Expr>, ctx: &Ctx) -> Left {
        let written = node.map(|node| (Some(node), &Type::Bool, &Type::Bool));
        match crate::fold::check_stored(&self.pull_up(&self.read_groups(e, written, ctx), ctx)) {
            Ok(Expr::Const(Value::Bool(true))) => Left::Last,
            Ok(Expr::Const(_)) => Left::Out,
            Ok(e) if self.may_be_constant(&e) => Left::Unknown,
            _ => Left::In,
        }
    }

    /// Whether the planner may compute `e`, which folding left: it reads no column, but a parameter or a user
    /// function that is immutable or inlined.
    pub(super) fn may_be_constant(&self, e: &Expr) -> bool {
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

/// The output columns of `s` by name, each with the select-list item it is (None: a column of a `*`), up to a
/// `(row).*`, whose columns aren't known before it is bound.
fn listed_items<'s>(s: &'s ir::Select, scope: &Scope) -> Vec<(String, Option<&'s ir::Expr>)> {
    let mut list = Vec::new();
    let column = |i: usize| (scope.cols[i].name.clone(), None);
    for item in &s.projection {
        match item {
            ir::SelectItem::Wildcard => list.extend(scope.star.iter().copied().map(column)),
            ir::SelectItem::QualifiedWildcard(q) => list.extend(scope.qualified_star(q.base()).into_iter().map(column)),
            ir::SelectItem::FieldStar(_) => break,
            ir::SelectItem::Expr { expr, alias } => list.push((alias.clone().unwrap_or_else(|| output_name(expr)), Some(expr))),
        }
    }
    list
}

/// The FROM item that `e` is the whole row of.
pub(super) fn whole_row_item(e: &Expr) -> Option<String> {
    match e {
        Expr::Row { whole: Some(w), .. } => Some(w.item.clone()),
        _ => None,
    }
}
