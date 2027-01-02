//! Expression binding.

use super::collate::Collation;
use super::describe::{Described, Left, whole_row_item};
use super::operator::is_located;
use super::{Binder, Clause, Ctx, Level, agg_misuse, resolve_cast_type, resolve_type_name, window_misuse};
use crate::cast::{CoercionContext, cast_context, cast_operand, cast_value, cast_value_ctx, is_operand_cast};
use crate::collation::{self, Linguistic};
use crate::funcs::{self, EQ, ROW_EQ, common_type, comparison, resolve_function};
use crate::plan::{AggCall, AggKind, Expr, Frame, FrameBound, FrameUnits, OutCol, SortKey, SubqueryKind, WinCall, WinKind, padded_columns};
use crate::system_domains::domain_def;
use pgmem_ir as ir;
use pgmem_types::usertype::RECORD_OID;
use pgmem_types::{ErrorRef, Numeric, RegKind, SqlError, SqlResult, Type, Value, code};

pub type Bound = (Expr, Type);

/// Converts a bound expression to `to`. Untyped string literals are parsed directly into the
/// target type (so `'abc'::int` fails at bind time, like Postgres), untyped parameters take
/// the target type, and constants are folded.
pub fn coerce(b: &Binder, e: Expr, from: &Type, to: &Type, context: CoercionContext) -> SqlResult<Expr> {
    coerce_inner(b, e, from, to, -1, context, true)
}

/// The coercion of an operand of a comparison as `t` (`funcs::comparison_type`). A `varchar` read as
/// `text` keeps its value: without a cast around it, a column is still found by its index.
fn coerce_operand(b: &Binder, e: Expr, from: &Type, t: &Type) -> SqlResult<Expr> {
    if *from == Type::Unknown {
        // Composite values are compared as `record`: a `NULL` next to one doesn't have its type.
        if matches!(t.base(), Type::Composite(_)) && matches!(e, Expr::Const(Value::Null)) {
            return Ok(e);
        }
        return coerce(b, e, from, &funcs::untyped_operand(t), CoercionContext::Implicit);
    }
    if from.base() != *t && funcs::untyped_operand(from) == *t {
        return Ok(e);
    }
    if is_operand_cast(from, t) && !matches!(e, Expr::Const(Value::Null)) {
        let immutable = crate::catalog_views::cast_immutable(from, t);
        return Ok(Expr::Cast { expr: Box::new(e), to: t.base(), typmod: -1, explicit: true, total: true, immutable });
    }
    coerce(b, e, from, t, CoercionContext::Implicit)
}

/// Whether an assignment cast, builtin or a user's, converts `from` to `to`.
pub fn assignable(b: &Binder, from: &Type, to: &Type) -> bool {
    cast_context(from, to).is_some_and(|c| c <= CoercionContext::Assignment)
        || crate::usercast::converts(b.catalog, from, to, CoercionContext::Assignment)
}

/// Assignment coercion into a column of type `to` with modifier `typmod` (INSERT / UPDATE).
pub fn coerce_assignment(b: &Binder, e: Expr, from: &Type, to: &Type, typmod: i32, column: &str) -> SqlResult<Expr> {
    if !assignable(b, from, to) {
        return Err(SqlError::datatype_mismatch(format!(
            "column \"{column}\" is of type {} but expression is of type {}",
            to.name(),
            from.name()
        ))
        .with_hint("You will need to rewrite or cast the expression."));
    }
    coerce_inner(b, e, from, to, typmod, CoercionContext::Assignment, false)
}

/// Assignment coercion of a partition bound to the key part's type `to` with modifier `typmod`
/// (`transformPartitionBoundValue`), which is [`assignable`] from `from`.
pub fn coerce_bound(b: &Binder, e: Expr, from: &Type, to: &Type, typmod: i32) -> SqlResult<Expr> {
    coerce_inner(b, e, from, to, typmod, CoercionContext::Assignment, false)
}

/// A `DEFAULT` expression of an SQL/JSON call that returns `to`, or of a `JSON_TABLE` column of that type
/// (`transformJsonBehavior`). A `jsonb` one is left as it is, marked: its value is read as JSON when a row needs
/// it. Any other is cast, but into a string or bit string it is assigned: what is too long is an error, which an
/// explicit cast would cut.
pub(super) fn coerce_json_default(b: &Binder, e: Expr, from: &Type, to: &Type, typmod: i32) -> SqlResult<Expr> {
    // PostgreSQL takes any boolean for a constant one, and that for FALSE unless ON EMPTY or ON ERROR says TRUE
    // itself: `DEFAULT true` gives `false`. Only to an integer it is cast, unless it is a NULL.
    if *from == Type::Bool && *to != Type::Bool && (to.base() != Type::Int4 || matches!(e, Expr::Const(Value::Null))) {
        let json = pgmem_types::Jsonb::from_value(pgmem_types::jsonval::J::Bool(false))?;
        return Ok(funcs::sqljson::json_default(Expr::Const(Value::Jsonb(json))));
    }
    // Whether a domain takes a NULL is found when a row needs it.
    if matches!(e, Expr::Const(Value::Null)) {
        return Ok(e);
    }
    if *from == Type::Jsonb && *to != Type::Jsonb {
        return Ok(funcs::sqljson::json_default(e));
    }
    let explicit = !matches!(to.base().category(), 'S' | 'V');
    let context = if explicit { CoercionContext::Explicit } else { CoercionContext::Assignment };
    if *from != Type::Unknown
        && cast_context(from, to).is_none_or(|c| c > context)
        && !crate::usercast::converts(b.catalog, from, to, context)
    {
        return Err(SqlError::new(
            code::CANNOT_COERCE,
            format!("cannot cast behavior expression of type {} to {}", from.name(), to.name()),
        )
        .with_hint(format!("You will need to explicitly cast the expression to type {}.", to.name())));
    }
    coerce_inner(b, e, from, to, typmod, context, explicit)
}

/// Types whose input names catalog objects: `reg*`, and `aclitem` (roles).
fn resolved_at_run_time(t: &Type) -> bool {
    match t {
        Type::Array(e) => matches!(**e, Type::AclItem | Type::Reg(_)),
        t => matches!(t, Type::Reg(_) | Type::AclItem),
    }
}

/// A `reg*` constant that names nothing fails when the statement is analyzed, whether or not a
/// row needs it, and the error points at it.
fn check_reg_constant(b: &Binder, s: &str, to: &Type) -> SqlResult<()> {
    // As in Postgres, nothing depends on the functions in an array.
    if matches!(to, Type::Reg(RegKind::Proc | RegKind::Procedure)) {
        crate::reg::user_functions(to, s, b.catalog).into_iter().for_each(|f| b.note_unnamed_function(f));
    }
    // Postgres looks relations up also when the expression is only stored. Stored ones hold OIDs, which
    // need not name anything any more.
    let relation = *to == Type::Reg(RegKind::Class);
    let later = if relation { &b.relations_to_come } else { &b.defer_conversions };
    if later.get() {
        return Ok(());
    }
    let v = Value::Text(s.to_owned());
    // Role names depend on the session user, which only the running statement knows.
    let read = |kind: RegKind| kind != RegKind::Role;
    match to {
        Type::Reg(kind) if read(*kind) => crate::reg::to_reg(v, *kind, b.catalog, ""),
        Type::Array(e)
            if let Type::Reg(kind) = **e
                && read(kind) =>
        {
            crate::reg::to_reg_array(v, kind, b.catalog, "")
        }
        _ => return Ok(()),
    }
    .map(|_| ())
    .or_else(|e| if relation && super::ddl::new_sequence(s, b.catalog, &b.new_sequences.borrow()).is_some() { Ok(()) } else { Err(e) })
    .map_err(|e| e.about(ErrorRef::Literal(s.to_owned())))
}

/// `variable_coerce_param_hook`: parameter `i`, bound while it had no type, is read as `to`. What was
/// bound since may have read it as another type.
fn deduce_param(b: &Binder, i: usize, to: &Type) -> SqlResult<()> {
    b.set_param_type(i, to);
    let known = b.param_type(i);
    if known == *to {
        return Ok(());
    }
    let e = SqlError::new(code::AMBIGUOUS_PARAMETER, format!("inconsistent types deduced for parameter ${}", i + 1)).with_detail(format!(
        "{} versus {}",
        known.name(),
        to.name()
    ));
    Err(super::at_expr(e, &ir::Expr::Param(i + 1)))
}

fn coerce_inner(b: &Binder, mut e: Expr, from: &Type, to: &Type, typmod: i32, context: CoercionContext, explicit: bool) -> SqlResult<Expr> {
    if *to == Type::Unknown {
        return Ok(e);
    }
    if from == to && typmod < 0 {
        return Ok(e);
    }
    // Out of int2vector / oidvector: text is space-separated, arrays start at subscript 0.
    let string = to.is_string() || *to == Type::CiText;
    if matches!(from, Type::Int2Vector | Type::OidVector) && (string || matches!(to, Type::Array(_))) {
        let (func, mid) = if string {
            (crate::funcs::strict("vector_text", crate::cast::vector_text_fn), Type::Text)
        } else {
            (
                crate::funcs::strict("vector_array", crate::cast::vector_array_fn),
                Type::Array(Box::new(from.element().cloned().unwrap_or(Type::Int2))),
            )
        };
        let call = Expr::Call { func, args: vec![e] };
        return coerce_inner(b, call, &mid, to, typmod, context, explicit);
    }
    // Into a domain: convert to its base type, then check its constraints.
    if let Type::Domain(oid) = to {
        // A parameter's value is one of the domain already: `Session::check_domain_params` (Bind) and
        // EXECUTE's coercion of its arguments check it.
        if let (Expr::Param(i), Type::Unknown) = (&e, from) {
            deduce_param(b, *i, to)?;
            return Ok(e);
        }
        // A row does not become its parent's on the way to a domain, but a user's cast does count.
        if crate::cast::converts_row(&from.base(), &to.base()) && crate::usercast::find(b.catalog, from, to, context).is_none() {
            return Err(SqlError::cannot_coerce(&from.name(), &to.name()));
        }
        return b.coerce_to_domain(e, from, *oid, typmod, context, explicit);
    }
    // Out of a domain: the value already is a value of the base type.
    if from.is_domain() {
        return coerce_inner(b, e, &from.base(), to, typmod, context, explicit);
    }
    // A CREATE CAST conversion takes precedence over the builtin rules.
    if let Some(cast) = crate::usercast::find(b.catalog, from, to, context) {
        b.note_cast(&cast);
        e = apply_user_cast(e, &cast, to, typmod, context);
        // A function with a second argument gets the length or precision; after any other conversion it
        // is applied to the result (`coerce_type_typmod`).
        if typmod >= 0 && (cast.function.is_none() || cast.function_args < 2) {
            e = Expr::Cast { expr: Box::new(e), to: to.clone(), typmod, explicit, total: false, immutable: true };
        }
        return Ok(e);
    }
    // Between arrays, one between the elements does (`ArrayCoerceExpr`). It gets the array's typmod.
    if let Some((a, z)) = crate::usercast::elements(b.catalog, from, to, context) {
        let element = coerce_inner(b, Expr::Element, a, z, typmod, context, explicit)?;
        if matches!(e, Expr::Const(Value::Null)) {
            return Ok(e);
        }
        return Ok(Expr::ArrayCoerce(Box::new(crate::plan::ArrayCoercion { expr: e, element })));
    }
    if let Type::Composite(oid) = to
        && *from == Type::Record
    {
        b.note_written(to);
        return b.coerce_record(e, *oid, context, explicit);
    }
    // Any composite is a `record`.
    if *to == Type::Record && from.is_composite() {
        return Ok(e);
    }
    // bpchar → another string type drops the padding (`rtrim1`), as Postgres' cast does; between arrays,
    // each element's. The cast to "char" of an element takes the first character, also a space.
    let unpadded = match (from, to) {
        (Type::Bpchar, _) if string && *to != Type::Bpchar => Some(Type::Text),
        (Type::Array(a), Type::Array(z)) if z.base() != Type::Char && drops_padding(a, &z.base()) => Some(Type::array_of(Type::Text)),
        _ => None,
    };
    if let Some(unpadded) = unpadded {
        let trimmed = match e {
            Expr::Const(v) => Expr::Const(crate::cast::bpchar_trim(v)),
            other => Expr::Call { func: crate::funcs::strict("rtrim", crate::cast::bpchar_trim_fn), args: vec![other] },
        };
        return coerce_inner(b, trimmed, &unpadded, to, typmod, context, explicit);
    }
    // reg* values are resolved against the catalog when the statement runs.
    if resolved_at_run_time(to) {
        if *from != Type::Unknown && cast_context(from, to).is_none_or(|c| c > context) {
            return Err(SqlError::cannot_coerce(&from.name(), &to.name()));
        }
        if let (Expr::Param(i), Type::Unknown) = (&e, from) {
            deduce_param(b, *i, to)?;
            return Ok(e);
        }
        if let (Expr::Const(Value::Text(s)), Type::Unknown) = (&e, from) {
            let s = b.constant_text(s, to).to_owned();
            check_reg_constant(b, &s, to)?;
            e = Expr::Const(Value::Text(s));
        }
        let immutable = crate::catalog_views::cast_immutable(from, to);
        return Ok(Expr::Cast { expr: Box::new(e), to: to.clone(), typmod: -1, explicit: true, total: false, immutable });
    }
    match (&e, from) {
        (Expr::Param(i), Type::Unknown) => {
            deduce_param(b, *i, to)?;
            return Ok(if typmod >= 0 {
                Expr::Cast { expr: Box::new(e), to: to.clone(), typmod, explicit, total: false, immutable: true }
            } else {
                e
            });
        }
        (Expr::Const(Value::Text(s)), Type::Unknown) => {
            // Postgres points at the literal when its input function fails.
            let s = b.constant_text(s, to);
            let v = crate::cast::decode(s, to, typmod).map_err(|e| e.about(ErrorRef::Literal(s.to_owned())))?;
            return Ok(convert_const(v, to, typmod, explicit));
        }
        (Expr::Const(Value::Null), _) => {
            if *from == Type::Unknown {
                b.note_constant_read(to);
            }
            return Ok(Expr::Const(Value::Null));
        }
        _ => {}
    }
    if *from != Type::Unknown && cast_context(from, to).is_none_or(|c| c > context) {
        return Err(SqlError::cannot_coerce(&from.name(), &to.name()));
    }
    let immutable = crate::catalog_views::cast_immutable(from, to);
    // One that reads a setting (a date's text) is made when the statement runs.
    if let Expr::Const(v) = e {
        if from == to || from.oid() == 0 || immutable {
            return Ok(convert_const(v, to, typmod, explicit));
        }
        e = Expr::Const(v);
    }
    let total = typmod < 0 && crate::cast::is_total(from, to);
    Ok(Expr::Cast { expr: Box::new(e), to: to.clone(), typmod, explicit, total, immutable })
}

/// `e`, of type `ty` with a length or precision, without that (`applyRelabelType`): the same value, but not
/// the same expression.
pub(super) fn without_typmod(e: Expr, ty: &Type) -> Expr {
    Expr::Cast { expr: Box::new(e), to: ty.clone(), typmod: -1, explicit: true, total: true, immutable: true }
}

/// System column `name` in a CHECK constraint or generation expression over a table's row, which has none of them.
/// `tableoid` is that table's own: the expressions of a partition or child are bound to its own row.
fn stored_system_column(scope: &super::Scope, name: &str) -> Option<SqlResult<Bound>> {
    let table = scope.cols.iter().find(|c| c.attnum > 0 && !c.dropped)?.table_oid;
    let (name, ty) = super::SYSTEM_COLUMNS.iter().find(|(n, _)| *n == name)?;
    Some(if *name == "tableoid" {
        Ok((Expr::Const(Value::Oid(table)), ty.clone()))
    } else {
        Err(SqlError::new(code::INVALID_COLUMN_REFERENCE, format!("system column \"{name}\" reference in check constraint is invalid")))
    })
}

/// What a written cast to `ty` bound to, `e`, or the merged USING column that is this cast of one side's
/// column: a query grouped by the one may read the other. A cast that only takes the length or precision
/// away has bound to its operand, which is another expression than the cast.
fn merged_column(e: Expr, ty: &Type, ctx: &Ctx) -> Expr {
    let is_cast = |merged: &Expr| match merged {
        Expr::Col(_) | Expr::Const(_) => false,
        Expr::Cast { expr, to, typmod: -1, .. } if to == ty && **expr == e => true,
        _ => *merged == e,
    };
    let cols = &ctx.current().scope.cols;
    if let Some(i) = cols.iter().position(|c| c.ty == *ty && c.merged.as_deref().is_some_and(is_cast)) {
        return Expr::Col(i);
    }
    // Grouping by the cast is not grouping by the column, which another merged column may read.
    match e {
        Expr::Col(i) if cols[i].typmod >= 0 && cols.iter().any(|c| c.merged.is_some()) => without_typmod(e, ty),
        e => e,
    }
}

/// The constant `v` converted. A conversion that fails stays in the expression, for the planner to
/// find ([`crate::fold`]): `100000::smallint` is no error where PostgreSQL only analyzes a statement.
fn convert_const(v: Value, to: &Type, typmod: i32, explicit: bool) -> Expr {
    match cast_value_ctx(v.clone(), to, typmod, explicit) {
        Ok(v) => Expr::Const(v),
        Err(_) => Expr::Cast { expr: Box::new(Expr::Const(v)), to: to.clone(), typmod, explicit, total: false, immutable: true },
    }
}

/// `e` with the conversions of constants that wait for the statement to run made now.
pub(super) fn convert_constants(e: Expr) -> SqlResult<Expr> {
    e.transform(&mut |x| match x {
        Expr::Cast { expr, to, typmod, explicit, total, .. } if !resolved_at_run_time(&to) && matches!(*expr, Expr::Const(_)) => {
            let Expr::Const(v) = *expr else { return Ok(Expr::null()) };
            let cast = if total { cast_operand } else { cast_value_ctx };
            Ok(Expr::Const(cast(v, &to, typmod, explicit)?))
        }
        x => Ok(x),
    })
}

/// Applies a `CREATE CAST` conversion to `e`: its function, the value through text (`WITH
/// INOUT`), or unchanged (binary-coercible).
fn apply_user_cast(e: Expr, cast: &pgmem_catalog::CastDef, to: &Type, typmod: i32, context: CoercionContext) -> Expr {
    match cast.function {
        Some(oid) => {
            let mut args = vec![Expr::Const(Value::Oid(oid)), e];
            let n = cast.function_args;
            if n > 1 {
                args.push(Expr::Const(Value::Int4(typmod)));
            }
            if n > 2 {
                args.push(Expr::Const(Value::Bool(context == CoercionContext::Explicit)));
            }
            Expr::Call { func: funcs::lenient(USER_FUNCTION, crate::functions::call_scalar), args }
        }
        None if cast.method == 'i' => {
            let text = Expr::Cast { expr: Box::new(e), to: Type::Text, typmod: -1, explicit: true, total: false, immutable: false };
            Expr::Cast { expr: Box::new(text), to: to.clone(), typmod: -1, explicit: true, total: false, immutable: false }
        }
        None => e,
    }
}

impl Binder<'_> {
    /// `CoerceToDomain`: the conversion to the domain's base type (with the domain's typmod),
    /// wrapped in a check of its NOT NULL and CHECK constraints.
    fn coerce_to_domain(&self, e: Expr, from: &Type, oid: u32, typmod: i32, context: CoercionContext, explicit: bool) -> SqlResult<Expr> {
        let def = domain_def(self.catalog, oid).filter(|t| t.oid == oid).cloned();
        let Some(def) = def else { return Err(SqlError::internal(format!("cache lookup failed for type {oid}"))) };
        let pgmem_catalog::TypeDefKind::Domain { base, typmod: dmod, not_null, checks, .. } = &def.kind else {
            return Err(SqlError::internal(format!("type {} is not a domain", def.name)));
        };
        let mut inner =
            coerce_inner(self, e, from, base, if typmod >= 0 { typmod } else { *dmod }, context, explicit).map_err(|mut e| {
                // A row that does not fit the composite type under the domain does not fit the domain.
                if *from == Type::Record && e.message == SqlError::cannot_coerce("record", &base.name()).message {
                    e.message = SqlError::cannot_coerce("record", &Type::Domain(oid).name()).message;
                }
                e
            })?;
        let domain = Type::Domain(oid).name();
        // The errors of the domains under it name this one, up to a conversion that is `e`'s own.
        let (mut under, mut ty) = (&mut inner, base.clone());
        while let (Expr::CoerceToDomain(d), Type::Domain(oid)) = (under, &ty)
            && *from != ty
        {
            d.domain.clone_from(&domain);
            under = &mut d.expr;
            ty = match domain_def(self.catalog, *oid).map(|t| &t.kind) {
                Some(pgmem_catalog::TypeDefKind::Domain { base, .. }) => base.clone(),
                _ => break,
            };
        }
        let mut checks =
            checks.iter().map(|c| Ok((c.name.clone(), self.bind_domain_check(&c.expr, base)?))).collect::<SqlResult<Vec<_>>>()?;
        // `load_domaintype_info` sorts each domain's by name; those of a domain under it run first.
        checks.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(Expr::CoerceToDomain(Box::new(crate::plan::DomainCoercion {
            expr: inner,
            domain,
            not_null: not_null.is_some(),
            checks,
            json_default: None,
        })))
    }

    /// Binds a domain CHECK expression; `VALUE` is the only column in scope.
    pub fn bind_domain_check(&self, e: &ir::Expr, base: &Type) -> SqlResult<Expr> {
        let level = Level::new(super::Scope::from_cols(vec![super::ScopeCol::new(None, "value", base.clone())]));
        let ctx = Ctx::new(&level).with_clause(Clause::DomainCheck);
        pgmem_types::context::without_casts(|| self.bind_predicate(e, "CHECK", &ctx))
    }

    /// `coerce_record_to_complex`: a row value becomes a named composite, field by field.
    fn coerce_record(&self, e: Expr, oid: u32, context: CoercionContext, explicit: bool) -> SqlResult<Expr> {
        let fields = crate::usertypes::composite_fields(oid);
        let target = Type::Composite(oid);
        let cannot = || SqlError::cannot_coerce("record", &target.name());
        // The columns of a record that a subquery computes are not known.
        if matches!(e, Expr::Col(_)) {
            return Err(cannot());
        }
        let Expr::Row { fields: items, types, .. } = e else {
            // A record computed at run time is converted when the statement runs.
            return Ok(Expr::Cast { expr: Box::new(e), to: target, typmod: -1, explicit: true, total: false, immutable: false });
        };
        if items.len() < fields.len() {
            return Err(cannot().with_detail("Input has too few columns."));
        }
        if items.len() > fields.len() {
            return Err(cannot().with_detail("Input has too many columns."));
        }
        let mut out = Vec::with_capacity(items.len());
        for ((item, ty), f) in items.into_iter().zip(types).zip(&fields) {
            if ty != Type::Unknown && cast_context(&ty, &f.ty).is_none_or(|c| c > context) {
                return Err(cannot().with_detail(format!(
                    "Cannot cast type {} to {} in column {}.",
                    ty.name(),
                    f.ty.name(),
                    out.len() + 1
                )));
            }
            out.push(coerce_inner(self, item, &ty, &f.ty, f.typmod, context, explicit)?);
        }
        let types = fields.iter().map(|f| f.ty.clone()).collect();
        Ok(Expr::Row { fields: out, types, type_oid: oid, whole: None })
    }
}

/// The field of the row constructor `item`, bound as `row`, that has no cast to its type in the
/// composite type `to`: what `coerce_record_to_complex` reports.
fn uncastable_field<'a>(item: &'a ir::Expr, row: &Expr, to: &Type) -> Option<&'a ir::Expr> {
    let (ir::Expr::Row(items), Expr::Row { types, .. }, Type::Composite(oid)) = (item, row, to) else { return None };
    let fields = crate::usertypes::composite_fields(*oid);
    if fields.len() != items.len() {
        return None;
    }
    let bad = types.iter().zip(&fields).position(|(t, f)| *t != Type::Unknown && cast_context(t, &f.ty).is_none())?;
    items.get(bad)
}

/// The column name Postgres derives for an unaliased select-list expression (`FigureColname`).
pub fn output_name(e: &ir::Expr) -> String {
    figure_colname(e).map_or_else(|| "?column?".into(), |(name, _)| name)
}

/// `FigureColnameInternal`: a name and its strength. Column references and function calls
/// (strength 2) beat the type name of a cast around them; a cast of anything weaker (a literal,
/// a CASE, another cast) is named after its target type (strength 1).
fn figure_colname(e: &ir::Expr) -> Option<(String, u8)> {
    match e {
        // `t.*` as a value is named after `t`.
        ir::Expr::Column(parts) => parts.iter().rfind(|p| p.as_str() != "*").map(|p| (p.clone(), 2)),
        // SQL/JSON constructs bound as internal functions keep their SQL names.
        ir::Expr::Function(f) if f.name.base() == "__pgmem_is_json" => None,
        ir::Expr::Function(f) if f.name.base().starts_with("__pgmem_json_") => {
            let rest = &f.name.base()["__pgmem_".len()..];
            let name = rest.strip_suffix("_absent").or_else(|| rest.strip_suffix("_strict")).unwrap_or(rest);
            Some((name.to_owned(), 2))
        }
        ir::Expr::Function(f) => Some((f.name.base().to_owned(), 2)),
        ir::Expr::Cast { expr, ty } => match figure_colname(expr) {
            Some((name, 2)) => Some((name, 2)),
            _ => Some((type_display_name(ty), 1)),
        },
        // `B'1010'` / `X'1F'` constants (no length limit) are unnamed, like literals.
        ir::Expr::TypedString { ty, .. } if ty.name == "bit" && ty.modifiers == [-1] => None,
        ir::Expr::TypedString { ty, .. } => Some((type_display_name(ty), 1)),
        // A CASE is named after its ELSE result when that has a real name.
        ir::Expr::Case { else_result, .. } => match else_result.as_deref().and_then(figure_colname) {
            Some((name, 2)) => Some((name, 2)),
            _ => Some(("case".into(), 1)),
        },
        // `x AT TIME ZONE z` is the function call timezone(z, x).
        ir::Expr::AtTimeZone { .. } => Some(("timezone".into(), 2)),
        ir::Expr::Exists { .. } => Some(("exists".into(), 2)),
        ir::Expr::ArraySubquery(_) | ir::Expr::Array(_) => Some(("array".into(), 2)),
        ir::Expr::Row(_) => Some(("row".into(), 2)),
        // A scalar subquery is named after its first output column, `?column?` included.
        ir::Expr::Subquery(q) => {
            let mut body = &q.body;
            while let ir::SetExpr::SetOp { left, .. } = body {
                body = left;
            }
            match body {
                ir::SetExpr::Select(s) => match s.projection.first() {
                    Some(ir::SelectItem::Expr { alias: Some(a), .. }) => Some((a.clone(), 2)),
                    Some(ir::SelectItem::Expr { expr, .. }) => Some((output_name(expr), 2)),
                    _ => None,
                },
                _ => None,
            }
        }
        ir::Expr::Subscript { expr, .. } | ir::Expr::Collate { expr, .. } => figure_colname(expr),
        ir::Expr::FieldAccess { field, .. } => Some((field.clone(), 2)),
        _ => None,
    }
}

/// Postgres' name for a type in a cast-derived column name (`'1'::int` → `int4`).
fn type_display_name(t: &ir::TypeName) -> String {
    // An array cast is named after its element type (`'{1}'::int[]` → `int4`).
    Type::from_sql_name(&t.name).map_or_else(|| t.name.clone(), |ty| ty.typname())
}

fn literal(l: &ir::Literal) -> SqlResult<Bound> {
    Ok(match l {
        ir::Literal::Null => (Expr::Const(Value::Null), Type::Unknown),
        ir::Literal::Bool(b) => (Expr::Const(Value::Bool(*b)), Type::Bool),
        ir::Literal::Integer(s) => match s.parse::<i64>() {
            Ok(n) => match i32::try_from(n) {
                Ok(n) => (Expr::Const(Value::Int4(n)), Type::Int4),
                Err(_) => (Expr::Const(Value::Int8(n)), Type::Int8),
            },
            Err(_) => (Expr::Const(Value::Numeric(Numeric::parse(s)?)), Type::Numeric),
        },
        ir::Literal::Decimal(s) => (Expr::Const(Value::Numeric(Numeric::parse(s)?)), Type::Numeric),
        ir::Literal::String(s) => (Expr::Const(Value::Text(s.clone())), Type::Unknown),
    })
}

/// The common type of a set of expressions (CASE branches, COALESCE args, VALUES columns,
/// UNION columns), following `select_common_type`: all unknown → text.
pub fn common_of(types: &[Type], what: &str) -> SqlResult<Type> {
    common_of_idx(types, what).map_err(|(e, _)| e)
}

/// [`common_of`], with the error about the expression of `exprs` that did not fit (Postgres
/// points at it).
fn common_of_exprs(types: &[Type], what: &str, parent: Option<ErrorRef>, exprs: &[&ir::Expr]) -> SqlResult<Type> {
    common_of_idx(types, what).map_err(|(e, i)| match exprs.get(i) {
        Some(x) => super::at_expr_within(e, parent, x),
        None => e,
    })
}

/// [`common_of`]; the error comes with the index of the type that did not fit.
pub(super) fn common_of_idx(types: &[Type], what: &str) -> Result<Type, (SqlError, usize)> {
    let mut acc = Type::Unknown;
    for (i, t) in types.iter().enumerate() {
        acc = match (&acc, t) {
            (Type::Unknown, t) => t.clone(),
            (a, Type::Unknown) => a.clone(),
            // Of two row types the first stays, unless only it converts to the other.
            (a, t) if a != t && matches!((a.base(), t.base()), (Type::Composite(_), Type::Composite(_))) => {
                funcs::selected_type(a, t).unwrap_or_else(|| a.base())
            }
            (a, t) => funcs::selected_type(a, t)
                .filter(|c| *c != Type::Unknown)
                .ok_or_else(|| (SqlError::datatype_mismatch(format!("{what} types {} and {} cannot be matched", a.name(), t.name())), i))?,
        };
    }
    if matches!(acc, Type::Composite(_)) {
        // `coerce_to_common_type`: two children of one table meet only where their parent is there too.
        let stays = |t: &Type| !matches!(t.base(), Type::Composite(_)) || t.base() == acc || crate::cast::converts_row(&t.base(), &acc);
        if let Some(i) = types.iter().position(|t| !stays(t)) {
            let what = match (what, i) {
                ("CASE", 0) => "CASE/ELSE",
                ("CASE", _) => "CASE/WHEN",
                _ => what,
            };
            let message = format!("{what} could not convert type {} to {}", types[i].name(), acc.name());
            return Err((SqlError::new(code::CANNOT_COERCE, message), i));
        }
    }
    Ok(match acc {
        Type::Unknown => Type::Text,
        // A domain stays only if every type is that domain.
        t if types.contains(&Type::Unknown) => t.base(),
        t => t,
    })
}

fn aggregate_kind(name: &str) -> Option<AggKind> {
    Some(match name {
        "count" => AggKind::Count,
        "sum" => AggKind::Sum,
        "avg" => AggKind::Avg,
        "min" => AggKind::Min,
        "max" => AggKind::Max,
        "bool_and" | "every" => AggKind::BoolAnd,
        "bool_or" => AggKind::BoolOr,
        "string_agg" => AggKind::StringAgg,
        "array_agg" => AggKind::ArrayAgg,
        "range_agg" => AggKind::RangeAgg,
        "range_intersect_agg" => AggKind::RangeIntersectAgg,
        "jsonb_agg" => AggKind::JsonbAgg,
        "json_agg" | "__pgmem_json_arrayagg" => AggKind::JsonAgg,
        "jsonb_agg_strict" => AggKind::JsonbAggStrict,
        "json_agg_strict" | "__pgmem_json_arrayagg_strict" => AggKind::JsonAggStrict,
        "jsonb_object_agg" => AggKind::JsonbObjectAgg,
        "json_object_agg" | "__pgmem_json_objectagg" => AggKind::JsonObjectAgg,
        "jsonb_object_agg_strict" => AggKind::JsonbObjectAggStrict,
        "json_object_agg_strict" | "__pgmem_json_objectagg_strict" => AggKind::JsonObjectAggStrict,
        "stddev" | "stddev_samp" => AggKind::StddevSamp,
        "stddev_pop" => AggKind::StddevPop,
        "variance" | "var_samp" => AggKind::VarSamp,
        "var_pop" => AggKind::VarPop,
        "bit_and" => AggKind::BitAnd,
        "bit_or" => AggKind::BitOr,
        "bit_xor" => AggKind::BitXor,
        "corr" => AggKind::Corr,
        "covar_pop" => AggKind::CovarPop,
        "covar_samp" => AggKind::CovarSamp,
        "regr_count" => AggKind::RegrCount,
        "regr_sxx" => AggKind::RegrSxx,
        "regr_syy" => AggKind::RegrSyy,
        "regr_sxy" => AggKind::RegrSxy,
        "regr_avgx" => AggKind::RegrAvgX,
        "regr_avgy" => AggKind::RegrAvgY,
        "regr_r2" => AggKind::RegrR2,
        "regr_slope" => AggKind::RegrSlope,
        "regr_intercept" => AggKind::RegrIntercept,
        "percentile_cont" => AggKind::PercentileCont,
        "percentile_disc" => AggKind::PercentileDisc,
        "mode" => AggKind::Mode,
        _ => return None,
    })
}

fn window_kind(name: &str) -> Option<WinKind> {
    Some(match name {
        "row_number" => WinKind::RowNumber,
        "rank" => WinKind::Rank,
        "dense_rank" => WinKind::DenseRank,
        "percent_rank" => WinKind::PercentRank,
        "cume_dist" => WinKind::CumeDist,
        "ntile" => WinKind::Ntile,
        "lag" => WinKind::Lag,
        "lead" => WinKind::Lead,
        "first_value" => WinKind::FirstValue,
        "last_value" => WinKind::LastValue,
        "nth_value" => WinKind::NthValue,
        _ => return None,
    })
}

/// Argument coercion targets and result type of an aggregate.
fn aggregate_types(kind: AggKind, name: &str, args: &[Type]) -> SqlResult<(Vec<Type>, Type)> {
    let err = || funcs::no_function(name, args);
    // Aggregates see a domain's base type.
    let args: &[Type] = &args.iter().map(Type::base).collect::<Vec<_>>();
    let first = args.first().cloned().unwrap_or(Type::Unknown);
    let numeric_arg = |t: &Type| if *t == Type::Unknown { Type::Numeric } else { t.clone() };
    Ok(match kind {
        AggKind::User => return Err(err()),
        AggKind::CountStar => (vec![], Type::Int8),
        AggKind::Count => (vec![first], Type::Int8),
        AggKind::Sum => {
            let t = numeric_arg(&first);
            let ret = match t {
                Type::Int2 | Type::Int4 => Type::Int8,
                Type::Int8 | Type::Numeric => Type::Numeric,
                Type::Float4 => Type::Float4,
                Type::Float8 => Type::Float8,
                Type::Interval => Type::Interval,
                _ => return Err(err()),
            };
            (vec![t], ret)
        }
        AggKind::Avg => {
            let t = numeric_arg(&first);
            let ret = match t {
                Type::Int2 | Type::Int4 | Type::Int8 | Type::Numeric => Type::Numeric,
                Type::Float4 | Type::Float8 => Type::Float8,
                Type::Interval => Type::Interval,
                _ => return Err(err()),
            };
            (vec![t], ret)
        }
        AggKind::Min | AggKind::Max => {
            let t = match first {
                Type::Unknown => Type::Text,
                // The reg* types are compared as OIDs.
                Type::Reg(_) => Type::Oid,
                // `min(text)`: a varchar has none of its own.
                t if t.base() == Type::Varchar => Type::Text,
                t => t,
            };
            // No min/max over these (ranges have btree ordering but no aggregate).
            if matches!(t, Type::Jsonb | Type::Bool | Type::Range(_) | Type::Multirange(_) | Type::TsVector | Type::TsQuery) {
                return Err(err());
            }
            (vec![t.clone()], t)
        }
        AggKind::BoolAnd | AggKind::BoolOr => (vec![Type::Bool], Type::Bool),
        AggKind::RangeAgg | AggKind::RangeIntersectAgg => match &first {
            Type::Range(o) => {
                let ret = if kind == AggKind::RangeAgg { Type::Multirange(pgmem_types::range::multirange_of(*o)) } else { first.clone() };
                (vec![first.clone()], ret)
            }
            Type::Multirange(_) => (vec![first.clone()], first.clone()),
            _ => return Err(err()),
        },
        AggKind::StringAgg => match args {
            [Type::Bytea, _] => (vec![Type::Bytea, Type::Bytea], Type::Bytea),
            [_, _] => (vec![Type::Text, Type::Text], Type::Text),
            _ => return Err(err()),
        },
        AggKind::ArrayAgg => {
            // array_agg(anyarray) stacks the inputs into one more dimension, those of a domain over an array too.
            let t = match first {
                Type::Unknown => Type::Text,
                Type::Domain(_) if matches!(first.base(), Type::Array(_)) => first.base(),
                _ => first,
            };
            let ret = if matches!(t, Type::Array(_)) { t.clone() } else { Type::array_of(t.clone()) };
            (vec![t], ret)
        }
        AggKind::JsonbAgg | AggKind::JsonbAggStrict | AggKind::JsonAgg | AggKind::JsonAggStrict => {
            let ret = if matches!(kind, AggKind::JsonAgg | AggKind::JsonAggStrict) { Type::Json } else { Type::Jsonb };
            (vec![if first == Type::Unknown { Type::Text } else { first }], ret)
        }
        AggKind::JsonbObjectAgg | AggKind::JsonbObjectAggStrict | AggKind::JsonObjectAgg | AggKind::JsonObjectAggStrict => {
            let ret = if matches!(kind, AggKind::JsonObjectAgg | AggKind::JsonObjectAggStrict) { Type::Json } else { Type::Jsonb };
            let value = match args.get(1) {
                // The value of JSON_OBJECTAGG is text when nothing says its type; other arguments get none.
                Some(Type::Unknown) if name.starts_with("__pgmem_") => Type::Text,
                v => v.cloned().unwrap_or(Type::Text),
            };
            (vec![first, value], ret)
        }
        AggKind::StddevSamp | AggKind::StddevPop | AggKind::VarSamp | AggKind::VarPop => {
            let t = numeric_arg(&first);
            match t {
                Type::Float4 | Type::Float8 => (vec![Type::Float8], Type::Float8),
                Type::Int2 | Type::Int4 | Type::Int8 | Type::Numeric => (vec![t], Type::Numeric),
                _ => return Err(err()),
            }
        }
        AggKind::BitAnd | AggKind::BitOr | AggKind::BitXor => {
            if !first.is_integer() {
                return Err(err());
            }
            (vec![first.clone()], first)
        }
        AggKind::Corr
        | AggKind::CovarPop
        | AggKind::CovarSamp
        | AggKind::RegrCount
        | AggKind::RegrSxx
        | AggKind::RegrSyy
        | AggKind::RegrSxy
        | AggKind::RegrAvgX
        | AggKind::RegrAvgY
        | AggKind::RegrR2
        | AggKind::RegrSlope
        | AggKind::RegrIntercept => {
            if !args.iter().all(|t| t.is_numeric() || *t == Type::Unknown) {
                return Err(err());
            }
            (vec![Type::Float8, Type::Float8], if kind == AggKind::RegrCount { Type::Int8 } else { Type::Float8 })
        }
        AggKind::PercentileCont
        | AggKind::PercentileDisc
        | AggKind::Mode
        | AggKind::HypRank
        | AggKind::HypDenseRank
        | AggKind::HypPercentRank
        | AggKind::HypCumeDist => return Err(err()),
    })
}

/// The errors about a function call Postgres reports at the call.
const FUNCTION_ERRORS: [&str; 5] =
    [code::UNDEFINED_FUNCTION, code::AMBIGUOUS_FUNCTION, code::GROUPING_ERROR, code::WINDOWING_ERROR, code::WRONG_OBJECT_TYPE];

impl Binder<'_> {
    pub fn bind_expr(&self, e: &ir::Expr, ctx: &Ctx) -> SqlResult<Bound> {
        // Every level of nesting passes here: the frame stays small (the result is not taken
        // apart or copied).
        let siblings = self.collation.replace(Collation::None);
        let bound = self.bind_node(e, ctx);
        self.leave_node(e, bound.as_ref().map_or(&Type::Unknown, |(_, t)| t), siblings);
        self.leave_described(e, bound.as_ref().ok().map(|(b, _)| b));
        self.leave_json_default(e, bound.as_ref().ok().map(|(b, _)| b));
        if ctx.current().reads_groups.get() {
            self.describe_as_group_item(e, &bound, ctx);
        }
        bound
    }

    /// [`Self::bind_expr`] with the collation the expression has.
    pub(crate) fn bind_with_collation(&self, e: &ir::Expr, ctx: &Ctx) -> SqlResult<(Bound, Collation)> {
        let bound = self.bind_expr(e, ctx)?;
        Ok((bound, self.last_collation.get()))
    }

    /// `type 'value'`. An error in the value is about [`ErrorRef::Literal`].
    fn bind_typed_string(&self, ty: &ir::TypeName, value: &str) -> SqlResult<Bound> {
        let (t, typmod) = resolve_type_name(self.catalog, ty)?;
        if t.is_domain() {
            // As `'...'::domain`: the domain's constraints are checked when the statement runs.
            let text = Expr::Const(Value::Text(value.to_owned()));
            let e = coerce_inner(self, text, &Type::Unknown, &t, typmod, CoercionContext::Explicit, true)?;
            self.described.set(Described::computed(typmod));
            return Ok((e, t));
        }
        self.described.set(Described::computed(typmod));
        if resolved_at_run_time(&t) {
            check_reg_constant(self, self.constant_text(value, &t), &t)?;
            let e = Expr::Cast {
                expr: Box::new(Expr::Const(Value::Text(self.constant_text(value, &t).to_owned()))),
                to: t.clone(),
                typmod: -1,
                explicit: true,
                total: false,
                immutable: false,
            };
            return Ok((e, t));
        }
        let v = crate::cast::decode(self.constant_text(value, &t), &t, typmod).map_err(|e| e.about(ErrorRef::Literal(value.to_owned())))?;
        let v = cast_value(v, &t, typmod)?;
        Ok((Expr::Const(v), t))
    }

    fn bind_node(&self, e: &ir::Expr, ctx: &Ctx) -> SqlResult<Bound> {
        pgmem_types::stack::check()?;
        if e.is_sublink() {
            let place = match ctx.clause {
                Clause::Check | Clause::DomainCheck => Some("check constraint"),
                Clause::Default => Some("DEFAULT expression"),
                Clause::ExecuteParam => Some("EXECUTE parameter"),
                Clause::CallArg => Some("CALL argument"),
                _ => None,
            };
            if let Some(place) = place {
                return Err(SqlError::feature_not_supported(format!("cannot use subquery in {place}")));
            }
        }
        match e {
            ir::Expr::Literal(l) => literal(l),
            ir::Expr::Column(parts) => self.bind_column_or_argument(parts, ctx).map_err(|e| {
                super::about(e, &[code::UNDEFINED_COLUMN, code::AMBIGUOUS_COLUMN, code::UNDEFINED_TABLE], || {
                    ErrorRef::Column(parts.join("."))
                })
            }),
            ir::Expr::Param(n) => {
                let idx = n - 1;
                self.note_param(idx);
                Ok((Expr::Param(idx), self.param_type(idx)))
            }
            ir::Expr::TypedString { ty, value } => self.bind_typed_string(ty, value).map_err(|err| match err.subject() {
                Some(ErrorRef::Literal(_)) => err.about_instead(ErrorRef::Part("literal", pgmem_types::node_hash(e))),
                _ => err,
            }),
            ir::Expr::Unary { op, expr } => {
                let (inner, t) = self.bind_expr(expr, ctx)?;
                let r = self.resolve_prefix_operator(op, &t).map_err(|err| match is_located(&err) {
                    true => super::at_part(err, "operator", e),
                    false => err,
                })?;
                let arg = coerce(self, inner, &t, &r.args[0], CoercionContext::Explicit)?;
                Ok((fold(Expr::Call { func: r.func, args: vec![arg] }), r.ret))
            }
            ir::Expr::Binary { op, left, right } => self.bind_binary(op, left, right, ctx),
            ir::Expr::And(l, r) => {
                let l = self.bind_bool(e, l, "AND", ctx)?;
                let r = self.bind_bool(e, r, "AND", ctx)?;
                Ok((flatten(Expr::And(vec![l, r])), Type::Bool))
            }
            ir::Expr::Or(l, r) => {
                let l = self.bind_bool(e, l, "OR", ctx)?;
                let r = self.bind_bool(e, r, "OR", ctx)?;
                Ok((flatten(Expr::Or(vec![l, r])), Type::Bool))
            }
            ir::Expr::Not(inner) => Ok((Expr::Not(Box::new(self.bind_bool(e, inner, "NOT", ctx)?)), Type::Bool)),
            ir::Expr::IsNull { expr, negated } => {
                let (e, t) = self.bind_expr(expr, ctx)?;
                if let Expr::Param(i) = &e
                    && t == Type::Unknown
                {
                    // Postgres cannot infer a type from IS NULL either.
                    let _ = i;
                }
                Ok((Expr::IsNull { expr: Box::new(e), negated: *negated }, Type::Bool))
            }
            ir::Expr::IsBool { expr, value, negated } => {
                let e = self.bind_bool(e, expr, "IS", ctx)?;
                Ok((
                    match value {
                        None => Expr::IsNull { expr: Box::new(e), negated: *negated },
                        Some(v) => {
                            Expr::IsDistinct { left: Box::new(e), right: Box::new(Expr::Const(Value::Bool(*v))), negated: !*negated }
                        }
                    },
                    Type::Bool,
                ))
            }
            ir::Expr::IsDistinctFrom { left, right, negated } => self.bind_distinct(e, left, right, *negated, ctx),
            ir::Expr::Between { expr, low, high, negated, symmetric } => {
                Ok((self.bind_between(e, expr, low, high, (*negated, *symmetric), ctx)?, Type::Bool))
            }
            ir::Expr::InList { expr, list, negated } => self.bind_in_list(e, expr, list, *negated, ctx),
            ir::Expr::InSubquery { .. } | ir::Expr::Exists { .. } | ir::Expr::Subquery(_) | ir::Expr::ArraySubquery(_) => {
                self.bind_sublink(e, ctx)
            }
            ir::Expr::AnyAll { left, op, right, all } => self.bind_any_all(e, left, op, right, *all, ctx),
            ir::Expr::Like { expr, pattern, escape, negated, case_insensitive } => {
                let (func, op) = match (*case_insensitive, *negated) {
                    (true, false) => (funcs::strict("~~*", funcs::string::ilike_fn), "~~*"),
                    (true, true) => (funcs::strict("~~*", funcs::string::ilike_fn), "!~~*"),
                    (false, false) => (funcs::strict("~~", funcs::string::like_fn), "~~"),
                    (false, true) => (funcs::strict("~~", funcs::string::like_fn), "!~~"),
                };
                let call = self.bind_text_call(e, func, expr, pattern, escape.as_deref(), op, ctx)?;
                Ok((if *negated { Expr::Not(Box::new(call)) } else { call }, Type::Bool))
            }
            ir::Expr::SimilarTo { expr, pattern, escape, negated } => {
                let func = funcs::strict("similar to", funcs::string::similar_fn);
                let call = self.bind_text_call(e, func, expr, pattern, escape.as_deref(), if *negated { "!~" } else { "~" }, ctx)?;
                Ok((if *negated { Expr::Not(Box::new(call)) } else { call }, Type::Bool))
            }
            ir::Expr::Case { operand, whens, else_result } => self.bind_case(e, operand.as_deref(), whens, else_result.as_deref(), ctx),
            ir::Expr::Cast { expr, ty } => self.bind_cast(e, expr, ty, ctx),
            ir::Expr::Function(f) => self.bind_function(f, ctx).map_err(|e| {
                super::about(e, &FUNCTION_ERRORS, || {
                    let name = ErrorRef::Function(f.written_name().to_string());
                    match pgmem_types::node_key(f.as_ref()) {
                        Some(key) => ErrorRef::Keyed(Box::new(name), key),
                        None => name,
                    }
                })
            }),
            ir::Expr::Array(items) => {
                if items.is_empty() {
                    return Err(SqlError::new(code::INDETERMINATE_DATATYPE, "cannot determine type of empty array")
                        .with_hint("Explicitly cast to the desired type, for example ARRAY[]::integer[]."));
                }
                let (bound, parts) = self.bind_parts(items, ctx)?;
                let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
                let t = common_of_exprs(&types, "ARRAY", super::expr_ref(e), &items.iter().collect::<Vec<_>>())?;
                // Domains over arrays that differ, or one next to an untyped item, meet at the array type,
                // of which there are no arrays.
                if matches!(t, Type::Array(_)) && !types.iter().any(|t| matches!(t, Type::Array(_))) {
                    return Err(funcs::array::no_array_type(&t));
                }
                let items =
                    bound.into_iter().map(|(e, et)| coerce(self, e, &et, &t, CoercionContext::Implicit)).collect::<SqlResult<Vec<_>>>()?;
                self.described.set(Described::common(&t, types.iter().zip(parts)));
                let items = items.into_iter().map(|i| funcs::array::element_expr(i, &t)).collect();
                // ARRAY[ARRAY[...], ...] builds a multidimensional array of the same type.
                let stacked = matches!(t, Type::Array(_));
                let ty = if stacked { t } else { Type::array_of(t) };
                Ok((fold(Expr::Array { items, stacked }), ty))
            }
            ir::Expr::Subscript { .. } => self.bind_subscripts(e, ctx),
            ir::Expr::Row(items) => {
                let (bound, parts) = self.bind_parts(&self.expand_items(items, ctx)?, ctx)?;
                let (fields, types): (Vec<Expr>, Vec<Type>) = bound.into_iter().unzip();
                // A comparison of the row ignores the padding of its `char(n)` fields, which only the shape tells.
                let shaped = super::PLPGSQL_EXPRESSION.get() || types.iter().any(Type::is_padded);
                let type_oid = if shaped { constructed_row(&types, &parts) } else { RECORD_OID };
                self.row_items.replace(parts);
                Ok((Expr::Row { fields, types, type_oid, whole: None }, Type::Record))
            }
            ir::Expr::FieldAccess { expr, field } => {
                let ((e, t), row) = self.bind_row(expr, ctx)?;
                let own = row.map(|r| self.item_field(&r, &t, field)).transpose()?;
                if own.is_none() {
                    self.note_field(&t, field);
                }
                let field = own.as_deref().unwrap_or(field);
                self.note_field_collation(&t, field);
                self.note_attribute(&t, field);
                let item = whole_row_item(&e);
                let bound = select_field(e, &t, field)?;
                self.described.set(self.describe_field(expr, item.as_deref(), &t, field, &bound.0, ctx));
                Ok(bound)
            }
            ir::Expr::Collate { expr, collation } => self.bind_collate(e, expr, collation, ctx),
            ir::Expr::AtTimeZone { expr, zone } => {
                let (x, t) = self.bind_expr(expr, ctx)?;
                let (z, zt) = self.bind_expr(zone, ctx)?;
                let r = crate::funcs::datetime::resolve_at_time_zone("pg_catalog.timezone", &t, &zt)
                    .map_err(|err| super::at_part(err, "operator", e))?;
                let z = coerce(self, z, &zt, &r.args[0], CoercionContext::Explicit)?;
                let e = coerce(self, x, &t, &r.args[1], CoercionContext::Implicit)?;
                Ok((Expr::Call { func: r.func, args: vec![z, e] }, r.ret))
            }
            ir::Expr::Default => Err(SqlError::syntax("DEFAULT is not allowed in this context")),
        }
    }

    /// Binds `e`, an operand of `parent` (`what` names the operator in the error).
    fn bind_bool(&self, parent: &ir::Expr, e: &ir::Expr, what: &str, ctx: &Ctx) -> SqlResult<Expr> {
        let (x, t) = self.bind_expr(e, ctx)?;
        if t != Type::Bool && t != Type::Unknown {
            let err = SqlError::datatype_mismatch(format!("argument of {what} must be type boolean, not type {}", t.name()));
            // The operands of AND / OR are told apart by their place, the others by their text.
            return Err(match (parent, super::expr_ref(parent)) {
                (ir::Expr::And(l, _) | ir::Expr::Or(l, _), Some(p)) => {
                    let left = std::ptr::eq(l.as_ref(), e);
                    super::at_expr(err, e).refined(ErrorRef::Operand(Box::new(p), usize::from(!left)))
                }
                (_, p) => super::at_expr_within(err, p, e),
            });
        }
        coerce(self, x, &t, &Type::Bool, CoercionContext::Implicit)
    }

    /// Binds a WHERE/HAVING/ON-style predicate.
    pub fn bind_predicate(&self, e: &ir::Expr, what: &str, ctx: &Ctx) -> SqlResult<Expr> {
        let (x, t) = self.bind_expr(e, ctx)?;
        if t != Type::Bool && t != Type::Unknown {
            let err = SqlError::datatype_mismatch(format!("argument of {what} must be type boolean, not type {}", t.name()));
            return Err(match what {
                "WHERE" => super::at_expr_in_clause(err, "WHERE", e),
                "HAVING" => super::at_expr_in_clause(err, "HAVING", e),
                "JOIN/ON" => super::at_expr_in_clause(err, "JOIN conditions", e),
                _ => super::at_expr(err, e),
            });
        }
        coerce(self, x, &t, &Type::Bool, CoercionContext::Implicit)
    }

    /// The column `parts` names, or the argument when there is no such column (an ambiguous one
    /// is still an error).
    fn bind_column_or_argument(&self, parts: &[String], ctx: &Ctx) -> SqlResult<Bound> {
        if let [function, relation, _] = parts
            && self.names_argument(function, relation)
            && let Some(argument) = self.bind_argument(parts)
        {
            return Ok(argument);
        }
        self.bind_column(parts, ctx).or_else(|e| match e.code {
            code::UNDEFINED_COLUMN | code::UNDEFINED_TABLE => self.bind_argument(parts).ok_or(e),
            _ => Err(e),
        })
    }

    /// Whether `function.name` is an argument of the SQL function being bound, and no relation.
    fn names_argument(&self, function: &str, name: &str) -> bool {
        let known = |a: &super::BodyArguments| a.function == function && a.names.iter().any(|n| n.as_deref() == Some(name));
        let relation = || ir::ObjectName(vec![function.to_owned(), name.to_owned()]);
        self.arguments.as_deref().is_some_and(known) && !matches!(self.catalog.find_relation(&relation()), Ok(Some(_)))
    }

    /// The fields `q.*` stands for when `q` is an argument of the SQL function being bound and no
    /// FROM item of `scope`.
    pub(super) fn argument_fields(&self, q: &ir::ObjectName, scope: &super::Scope) -> Option<SqlResult<Vec<(Expr, String, Type)>>> {
        let named = matches!(q.0.as_slice(), [function, name] if self.names_argument(function, name));
        if !named && scope.has_qualifier(q.base()) {
            return None;
        }
        let (e, t) = self.bind_argument(&q.0)?;
        Some(expand_fields(self, e, &t))
    }

    /// The columns `q.*` stands for in a select list or RETURNING over `scope`.
    pub(super) fn bind_qualified_star(&self, q: &ir::ObjectName, scope: &super::Scope) -> SqlResult<Vec<(Expr, OutCol)>> {
        if let Some(fields) = self.argument_fields(q, scope) {
            return Ok(fields?.into_iter().map(|(e, name, ty)| (e, OutCol::new(name, ty))).collect());
        }
        let qual = q.base();
        if !scope.has_qualifier(qual) {
            return Err(SqlError::new(code::UNDEFINED_TABLE, format!("missing FROM-clause entry for table \"{qual}\""))
                .about(ErrorRef::Column(format!("{q}.*"))));
        }
        let column = |i| {
            let c: &super::ScopeCol = &scope.cols[i];
            self.note_read(c);
            Ok((self.column_expr(scope, i, 0)?, OutCol::of_scope(c)))
        };
        scope.qualified_star(qual).into_iter().map(column).collect()
    }

    /// The rows of `VALUES` with each `(expr).*` written out ([`Self::expand_items`]), if any has one.
    pub(crate) fn expand_rows(&self, rows: &[Vec<ir::Expr>], ctx: &Ctx) -> SqlResult<Option<Vec<Vec<ir::Expr>>>> {
        if !rows.iter().flatten().any(|e| field_star(e).is_some()) {
            return Ok(None);
        }
        rows.iter().map(|r| Ok(self.expand_items(r, ctx)?.into_owned())).collect::<SqlResult<_>>().map(Some)
    }

    /// `items`, the elements of a `ROW` or of a list of `VALUES`, with each `(expr).*` written out as
    /// the fields of that value.
    fn expand_items<'e>(&self, items: &'e [ir::Expr], ctx: &Ctx) -> SqlResult<std::borrow::Cow<'e, [ir::Expr]>> {
        if !items.iter().any(|e| field_star(e).is_some()) {
            return Ok(items.into());
        }
        let mut out = Vec::new();
        for item in items {
            let Some(whole) = field_star(item) else {
                out.push(item.clone());
                continue;
            };
            let (e, t) = self.bind_expr(whole, ctx)?;
            let fields = expand_fields(self, e, &t)?;
            if let Some(notes) = self.function_items.borrow_mut().as_mut() {
                let cols = fields.iter().map(|(_, name, ty)| super::ScopeCol::new(None, name.clone(), ty.clone()));
                notes.insert(super::expr_key(whole), cols.collect());
            }
            let field = |(_, field, _)| ir::Expr::FieldAccess { expr: Box::new(whole.clone()), field };
            out.extend(fields.into_iter().map(field));
        }
        Ok(out.into())
    }

    /// The argument of the SQL function being bound that `parts` names when it is no column
    /// (`sql_fn_post_column_ref`): `arg`, `function.arg`, or a field of either; `arg.*` is the
    /// whole argument.
    pub(super) fn bind_argument(&self, parts: &[String]) -> Option<Bound> {
        let (i, field) = self.arguments.as_deref()?.find(parts)?;
        self.note_param(i);
        let ty = self.param_type(i);
        match field {
            // With no such field, the name is reported as the column it is not.
            Some(field) => {
                self.note_field(&ty, field);
                self.note_field_collation(&ty, field);
                self.note_attribute(&ty, field);
                select_field(Expr::Param(i), &ty, field).ok()
            }
            None => {
                self.note_argument_collation(&ty);
                Some((Expr::Param(i), ty))
            }
        }
    }

    fn bind_column(&self, parts: &[String], ctx: &Ctx) -> SqlResult<Bound> {
        self.described.set(Described::default());
        let (qualifier, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            // `schema.table.column`: the table is matched by its name in FROM.
            [_, q, n] => (Some(q.as_str()), n.as_str()),
            _ => return Err(SqlError::syntax(format!("improper qualified name (too many dotted names): {}", parts.join(".")))),
        };
        // `t.*` as a value: the whole row of `t`.
        if let (Some(q), "*") = (qualifier, name)
            && let Some(depth) = ctx.levels.iter().rev().position(|l| l.scope.has_qualifier(q))
        {
            return self.whole_row(q, depth, ctx);
        }
        let mut qualifier_seen = false;
        for (depth, level) in ctx.levels.iter().rev().enumerate() {
            let scope = &level.scope;
            let mut found: Option<usize> = None;
            for (i, c) in scope.cols.iter().enumerate() {
                if c.dropped || c.name != name {
                    continue;
                }
                match qualifier {
                    Some(q) => {
                        if c.qualifier.as_deref() != Some(q) {
                            continue;
                        }
                    }
                    None => {
                        if c.hidden_unqualified {
                            continue;
                        }
                    }
                }
                if found.is_some() {
                    return Err(SqlError::new(code::AMBIGUOUS_COLUMN, format!("column reference \"{name}\" is ambiguous")));
                }
                found = Some(i);
            }
            if found.is_none()
                && ctx.clause == Clause::Check
                && qualifier.is_none_or(|q| scope.has_qualifier(q))
                && let Some(bound) = stored_system_column(scope, name)
            {
                return bound;
            }
            if let Some(q) = qualifier
                && scope.has_qualifier(q)
            {
                qualifier_seen = true;
                if found.is_none() {
                    return Err(SqlError::undefined_column(&format!("{q}.{name}")));
                }
            }
            if let Some(i) = found {
                let t = scope.cols[i].ty.clone();
                self.note_read(&scope.cols[i]);
                ctx.note_outer_reference(depth);
                let e = self.column_expr(scope, i, depth)?;
                self.note_column_collation(&scope.cols[i]);
                self.described.set(scope.cols[i].described());
                return Ok((e, t));
            }
        }
        // A bare name that is no column may name a FROM item: a whole-row reference.
        if qualifier.is_none() {
            for (depth, level) in ctx.levels.iter().rev().enumerate() {
                if level.scope.has_qualifier(name) {
                    return self.whole_row(name, depth, ctx);
                }
            }
        }
        match qualifier {
            Some(q) if !qualifier_seen => {
                // `FROM t AS x` hides the name t: Postgres points at the alias.
                for level in ctx.levels.iter().rev() {
                    let aliased = level.scope.cols.iter().find(|c| {
                        c.table_oid != 0
                            && c.qualifier.as_deref() != Some(q)
                            && self.catalog.relation_by_oid(c.table_oid).is_some_and(|r| r.name() == q)
                    });
                    if let Some(c) = aliased {
                        return Err(SqlError::new(
                            code::UNDEFINED_TABLE,
                            format!("invalid reference to FROM-clause entry for table \"{q}\""),
                        )
                        .with_hint(format!(
                            "Perhaps you meant to reference the table alias \"{}\".",
                            c.qualifier.as_deref().unwrap_or("")
                        )));
                    }
                }
                Err(SqlError::new(code::UNDEFINED_TABLE, format!("missing FROM-clause entry for table \"{q}\"")))
            }
            Some(q) => Err(SqlError::undefined_column(&format!("{q}.{name}"))),
            None => Err(SqlError::undefined_column(&format!("\"{name}\""))),
        }
    }

    /// The expression a reference to column `i` of `scope` evaluates: the column itself, what a
    /// view's column stands for, or
    /// for a virtual generated column its generation expression, bound to the same row
    /// positions so it is evaluated only when the column is actually read.
    pub(crate) fn column_expr(&self, scope: &super::Scope, i: usize, depth: usize) -> SqlResult<Expr> {
        let col = &scope.cols[i];
        if col.simplified {
            self.read_simplified.set(true);
        }
        if let Some(e) = col.stood_for(depth) {
            return e;
        }
        let Some(g) = &col.generated else {
            return Ok(if depth == 0 { Expr::Col(i) } else { Expr::Outer { depth, idx: i } });
        };
        // Bind the generation expression over a temporary scope with the same width as the
        // query row, where this table occurrence's columns keep their row positions and all
        // other positions are unaddressable placeholders.
        let mut temp_cols = Vec::with_capacity(scope.cols.len());
        for (j, sc) in scope.cols.iter().enumerate() {
            if sc.table_oid == col.table_oid && sc.qualifier == col.qualifier && sc.attnum > 0 {
                let mut copy = sc.clone();
                copy.generated = None;
                // The expression has the names the columns have now, whatever the query calls them.
                let slot = usize::from(sc.attnum.unsigned_abs()) - 1;
                if let Some(c) = self.catalog.table_by_oid(sc.table_oid).and_then(|t| t.columns.get(slot)) {
                    copy.name.clone_from(&c.name);
                }
                temp_cols.push(copy);
            } else if sc.system && !sc.dropped && sc.qualifier == col.qualifier {
                // The row's `tableoid`: a partition's or child's, when the query names the parent.
                temp_cols.push(super::ScopeCol { perm: None, ..sc.clone() });
            } else {
                let mut dummy = super::ScopeCol::new(Some("__pgmem_virtual_other".to_owned()), format!("__pgmem_other_{j}"), Type::Text);
                dummy.dropped = true;
                temp_cols.push(dummy);
            }
        }
        let level = Level::new(super::Scope { cols: temp_cols, star: Vec::new() });
        let tctx = Ctx::new(&level).with_clause(Clause::Check);
        let e = pgmem_types::context::without_casts(|| {
            let (e, t) = self.bind_expr(g, &tctx)?;
            super::coerce_assignment(self, e, &t, &col.ty, col.typmod, &col.name)
        })?;
        if depth == 0 {
            Ok(e)
        } else {
            super::sublink::rewrite_expr(e, 0, &mut |x, k| {
                Ok(match x {
                    Expr::Col(idx) if k == 0 => Some(Expr::Outer { depth, idx: *idx }),
                    _ => None,
                })
            })
        }
    }

    /// The row of FROM item `name` as one composite value: the table's row type when the item
    /// is a table, the function's value when it is one with a scalar or named composite result (as
    /// `makeWholeRowVar` does), `record` otherwise.
    fn whole_row(&self, name: &str, depth: usize, ctx: &Ctx) -> SqlResult<Bound> {
        let n = ctx.levels.len();
        let level = ctx.levels[n - 1 - depth];
        ctx.note_outer_reference(depth);
        if let Some(i) = level.scope.cols.iter().position(|c| c.whole_item && c.qualifier.as_deref() == Some(name)) {
            let bound = (self.column_expr(&level.scope, i, depth)?, level.scope.cols[i].ty.clone());
            if level.scope.cols[i].dropped {
                let cols: Vec<_> = level.scope.row_of(name).into_iter().map(|i| &level.scope.cols[i]).collect();
                self.item_row.replace(Some(ItemRow::new(name, bound.1.clone(), &cols)));
            }
            return Ok(bound);
        }
        let positions = level.scope.row_of(name);
        let cols: Vec<&super::ScopeCol> = positions.iter().map(|&i| &level.scope.cols[i]).collect();
        for c in &cols {
            self.note_relation_read(c);
        }
        let fields = positions.iter().map(|&i| self.column_expr(&level.scope, i, depth)).collect::<SqlResult<Vec<_>>>()?;
        let types = cols.iter().map(|c| c.ty.clone()).collect();
        // Only a table's row says whether an outer join found one.
        let system = level.scope.cols.iter().position(|c| c.nullable && c.system && c.qualifier.as_deref() == Some(name));
        let present = system.map(|i| self.column_expr(&level.scope, i, depth)).transpose()?;
        let whole = Some(Box::new(crate::plan::WholeRow { item: name.to_owned(), present }));
        let table = cols.first().map(|c| c.table_oid).filter(|&t| t != 0 && cols.iter().all(|c| c.table_oid == t));
        let table = table.and_then(|t| self.catalog.table_by_oid(t)).filter(|t| t.live_columns().count() == cols.len());
        let relation = table.map(|t| t.oid).or_else(|| self.whole_view(&cols));
        self.described.set(Described { origin: (relation.unwrap_or(0), 0), ..Described::default() });
        Ok(match relation {
            Some(relation) => {
                let oid = crate::catalog_views::rowtype_oid_of(relation);
                self.item_row.replace(Some(ItemRow::new(name, Type::Composite(oid), &cols)));
                (Expr::Row { fields, types, type_oid: oid, whole }, Type::Composite(oid))
            }
            None => {
                // A subquery's or function's row keeps its column names (a blessed record).
                let named = cols.iter().map(|c| pgmem_types::usertype::Field {
                    id: 0,
                    name: c.name.clone(),
                    ty: c.ty.clone(),
                    typmod: c.typmod,
                    collation: None,
                    ndims: 0,
                });
                let oid = pgmem_types::usertype::bless(named.collect());
                (Expr::Row { fields, types, type_oid: oid, whole }, Type::Record)
            }
        })
    }

    /// Binds `e`, whose fields are read, and says which FROM item it is the row of.
    fn bind_row(&self, e: &ir::Expr, ctx: &Ctx) -> SqlResult<(Bound, Option<ItemRow>)> {
        self.item_row.take();
        let mut bound = self.bind_expr(e, ctx)?;
        // `t::record` is the same row, whose fields still have the item's names.
        if let (Expr::Row { type_oid, whole: Some(_), .. }, Type::Record) = &bound
            && let Some(row) = self.item_row.borrow().as_ref().filter(|r| r.ty == Type::Composite(*type_oid))
        {
            bound.1 = row.ty.clone();
        }
        // Another expression can have such a row as a part.
        let row = self.item_row.take().filter(|r| r.ty == bound.1 && matches!(uncast(e), ir::Expr::Column(_)));
        Ok((bound, row))
    }

    /// What the row type `ty` of the item `row` calls the field that `(item).name` is (`ParseComplexProjection`).
    /// An item without column aliases calls it `name` too, and [`Self::field_reads`] has it.
    fn item_field(&self, row: &ItemRow, ty: &Type, name: &str) -> SqlResult<String> {
        let Type::Composite(oid) = ty.base() else { return Ok(name.to_owned()) };
        let fields = crate::usertypes::composite_fields(oid);
        let missing = || SqlError::undefined_column(&format!("{}.{name}", row.item));
        let Some(cols) = &row.aliased else {
            self.note_field(ty, name);
            return if fields.iter().any(|f| f.name == name) { Ok(name.to_owned()) } else { Err(missing()) };
        };
        self.note_attribute_use(|u| {
            u.read.insert(oid);
        });
        let mut named = cols.iter().zip(fields).filter(|(c, _)| c.name == name);
        let (col, field) = named.next().ok_or_else(missing)?;
        if named.next().is_some() {
            return Err(SqlError::new(code::AMBIGUOUS_COLUMN, format!("column reference \"{name}\" is ambiguous")));
        }
        self.note_read(col);
        Ok(field.name)
    }

    /// Binds `(expr).*`: the value, name and type of each field, and what is known of it.
    pub(super) fn bind_field_star(&self, expr: &ir::Expr, ctx: &Ctx) -> SqlResult<Vec<(Expr, String, Type, Described)>> {
        let ((e, t), row) = self.bind_row(expr, ctx)?;
        let item = whole_row_item(&e);
        let describe = |(e, name, ty): (Expr, String, Type)| {
            let described = self.describe_field(expr, item.as_deref(), &t, &name, &e, ctx);
            (e, name, ty, described)
        };
        let mut fields: Vec<_> = expand_fields(self, e, &t)?.into_iter().map(describe).collect();
        if let Some(cols) = row.and_then(|r| r.aliased) {
            for (field, c) in fields.iter_mut().zip(&cols) {
                self.note_read(c);
                field.1.clone_from(&c.name);
            }
            // Those added since the query was stored.
            fields.retain(|(_, name, ..)| !crate::stored_names::is_unseen(name));
        }
        if let Some(items) = self.function_items.borrow_mut().as_mut() {
            let cols = fields.iter().map(|(_, name, ty, _)| super::ScopeCol::new(None, name.clone(), ty.clone()));
            items.insert(super::expr_key(expr), cols.collect());
        }
        Ok(fields)
    }

    /// The view whose columns, in order, `cols` are.
    fn whole_view(&self, cols: &[&super::ScopeCol]) -> Option<pgmem_catalog::Oid> {
        let (oid, _) = cols.first()?.perm?;
        let ordered = cols.iter().zip(1i16..).all(|(c, n)| c.perm == Some((oid, n)));
        self.catalog.views().find(|v| v.oid == oid && v.columns.len() == cols.len() && ordered).map(|v| v.oid)
    }

    /// Notes, for [`Self::field_reads`], that `field` is one of the composite type `ty`.
    pub(super) fn note_field(&self, ty: &Type, field: &str) {
        if let Type::Composite(oid) = ty.base() {
            self.note_attribute_use(|u| {
                u.read.insert(oid);
            });
        }
        if let (0, Some(reads), Type::Composite(oid)) = (self.quiet.get(), self.field_reads.borrow_mut().as_mut(), ty.base()) {
            reads.insert(super::name_key(field), oid);
        }
    }

    /// `expr BETWEEN low AND high` as the comparisons it stands for. The operands are bound where
    /// they are, not on copies: `field_reads` knows a field by its address.
    fn bind_between(
        &self,
        node: &ir::Expr,
        expr: &ir::Expr,
        low: &ir::Expr,
        high: &ir::Expr,
        (negated, symmetric): (bool, bool),
        ctx: &Ctx,
    ) -> SqlResult<Expr> {
        // The comparisons are not in the text: Postgres points at BETWEEN.
        let at = || ErrorRef::Part("operator", pgmem_types::node_hash(node));
        let compare =
            |op: &str, bound: &ir::Expr| Ok::<_, SqlError>(self.apart(|| self.bind_binary_at(&op.into(), expr, bound, Some(&at), ctx))?.0);
        // `x >= low AND x <= high`; negated, `x < low OR x > high`.
        let range = |low: &ir::Expr, high: &ir::Expr| {
            Ok::<_, SqlError>(flatten(if negated {
                Expr::Or(vec![compare("<", low)?, compare(">", high)?])
            } else {
                Expr::And(vec![compare(">=", low)?, compare("<=", high)?])
            }))
        };
        let first = range(low, high)?;
        if !symmetric {
            return Ok(first);
        }
        let both = vec![first, range(high, low)?];
        Ok(flatten(if negated { Expr::And(both) } else { Expr::Or(both) }))
    }

    /// `left IS [NOT] DISTINCT FROM right`. Two row constructors are compared field by field
    /// (`make_row_distinct_op`), so an untyped field has the type of the one opposite it.
    fn bind_distinct(&self, node: &ir::Expr, left: &ir::Expr, right: &ir::Expr, negated: bool, ctx: &Ctx) -> SqlResult<Bound> {
        if let (ir::Expr::Row(l), ir::Expr::Row(r)) = (left, right) {
            let fields = |row: &[ir::Expr]| row.iter().map(|f| self.bind_expr(f, ctx)).collect::<SqlResult<Vec<_>>>();
            let (l, r) = (fields(l)?, fields(r)?);
            if l.len() != r.len() {
                return Err(super::at_part(SqlError::syntax("unequal number of entries in row expressions"), "operator", node));
            }
            let distinct = |(l, r)| self.distinct_operands(node, l, r, (false, false), false);
            let any = Expr::Or(l.into_iter().zip(r).map(distinct).collect::<SqlResult<_>>()?);
            return Ok((if negated { Expr::Not(Box::new(any)) } else { any }, Type::Bool));
        }
        let l = self.bind_expr(left, ctx)?;
        let r = self.bind_expr(right, ctx)?;
        // PostgreSQL makes a null test of one written with a bare `NULL`, which then has no type.
        let bare = |written: &ir::Expr| matches!(written, ir::Expr::Literal(ir::Literal::Null));
        Ok((self.distinct_operands(node, l, r, (bare(left), bare(right)), negated)?, Type::Bool))
    }

    /// `l IS [NOT] DISTINCT FROM r` of two bound operands, each read as the type they are compared as
    /// unless `untyped` says that it keeps none. A `char(n)` is compared without its padding, as by `=`.
    /// `node` is the whole expression.
    fn distinct_operands(&self, node: &ir::Expr, (l, lt): Bound, (r, rt): Bound, untyped: (bool, bool), negated: bool) -> SqlResult<Expr> {
        let t =
            funcs::comparison_type(&lt, &rt).ok_or_else(|| super::at_part(funcs::no_operator("=", Some(&lt), &rt), "operator", node))?;
        self.note_equality(&t);
        let l = if untyped.0 { l } else { unpadded(coerce_operand(self, l, &lt, &t)?, &t) };
        let r = if untyped.1 { r } else { unpadded(coerce_operand(self, r, &rt, &t)?, &t) };
        Ok(Expr::IsDistinct { left: Box::new(l), right: Box::new(r), negated })
    }

    /// Apart from [`Self::bind_node`], whose frame every level of nesting pays for.
    fn bind_collate(&self, node: &ir::Expr, e: &ir::Expr, name: &ir::ObjectName, ctx: &Ctx) -> SqlResult<Bound> {
        let bound = self.bind_expr(e, ctx)?;
        collation::check_expr(self.catalog, &bound.1, name).map_err(|err| super::at_part(err, "operator", node))?;
        Ok(bound)
    }

    fn bind_binary(&self, op: &ir::OperatorName, left: &ir::Expr, right: &ir::Expr, ctx: &Ctx) -> SqlResult<Bound> {
        self.bind_binary_at(op, left, right, None, ctx)
    }

    /// [`Self::bind_binary`] of a comparison the text writes some other way (`IN`, one pair of a
    /// row comparison): its errors are about `at`.
    fn bind_binary_at(
        &self,
        op: &ir::OperatorName,
        left: &ir::Expr,
        right: &ir::Expr,
        at: Option<&dyn Fn() -> ErrorRef>,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        let written = || {
            let name = ErrorRef::Operator(op.written());
            match (at, pgmem_types::node_key(&(op, left, right))) {
                (Some(at), _) => at(),
                (None, Some(key)) => ErrorRef::Keyed(Box::new(name), key),
                (None, None) => name,
            }
        };
        if let (ir::Expr::Row(l), ir::Expr::Row(r)) = (left, right) {
            return self.bind_row_compare(op, l, r, &written, ctx);
        }
        let ((l, lt), lc) = self.bind_with_collation(left, ctx)?;
        let ((r, rt), rc) = self.bind_with_collation(right, ctx)?;
        self.apply_collated(op, (l, lt), (r, rt), lc.merge(rc)).map_err(|err| match err.subject() {
            Some(ErrorRef::Operator(_)) => err.about_instead(written()),
            _ => err,
        })
    }

    pub fn apply_binary(&self, op: &str, l: Expr, lt: Type, r: Expr, rt: Type) -> SqlResult<Bound> {
        self.apply_collated(&op.into(), (l, lt), (r, rt), Collation::None)
    }

    /// `l op r`, where `collation` is what the operands' collations merge to.
    fn apply_collated(&self, op: &ir::OperatorName, (l, lt): Bound, (r, rt): Bound, collation: Collation) -> SqlResult<Bound> {
        let located = |e: SqlError| if is_located(&e) { e.about(ErrorRef::Operator(op.written())) } else { e };
        let res = self.resolve_operator(op, &lt, &rt).map_err(located)?;
        let operand = |e, from: &Type, to: &Type| match comparison(op) {
            Some(_) => coerce_operand(self, e, from, to),
            None => coerce(self, e, from, to, CoercionContext::Explicit),
        };
        let l = operand(l, &lt, &res.args[0])?;
        let r = operand(r, &rt, &res.args[1])?;
        let order = Linguistic::of(collation, &res.args[0]).filter(|_| orders(op));
        let args = vec![collation::keyed(l, order), collation::keyed(r, order)];
        Ok((fold(Expr::Call { func: res.func, args }), res.ret))
    }

    /// `(l...) op (r...)`, its errors about `at`, the operator.
    fn bind_row_compare(
        &self,
        op: &ir::OperatorName,
        l: &[ir::Expr],
        r: &[ir::Expr],
        at: &dyn Fn() -> ErrorRef,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        if l.len() != r.len() {
            return Err(SqlError::syntax("unequal number of entries in row expressions").about(at()));
        }
        let mut parts = Vec::new();
        for (a, b) in l.iter().zip(r) {
            let (e, _) = self.bind_binary_at(op, a, b, Some(at), ctx)?;
            parts.push(e);
        }
        match op.as_str() {
            "=" => Ok((Expr::And(parts), Type::Bool)),
            "<>" | "!=" => Ok((Expr::Or(parts), Type::Bool)),
            _ => {
                // Lexicographic: (a1 op b1) OR (a1 = b1 AND a2 op b2) ...
                let strict_op = op.sibling(match op.as_str() {
                    "<=" => "<",
                    ">=" => ">",
                    other => other,
                });
                let equal = op.sibling("=");
                let mut alternatives = Vec::new();
                for i in 0..l.len() {
                    let mut conj = Vec::new();
                    for j in 0..i {
                        conj.push(self.bind_binary_at(&equal, &l[j], &r[j], Some(at), ctx)?.0);
                    }
                    let last_op = if i == l.len() - 1 { op } else { &strict_op };
                    conj.push(self.bind_binary_at(last_op, &l[i], &r[i], Some(at), ctx)?.0);
                    alternatives.push(Expr::And(conj));
                }
                Ok((Expr::Or(alternatives), Type::Bool))
            }
        }
    }

    fn bind_in_list(&self, node: &ir::Expr, expr: &ir::Expr, list: &[ir::Expr], negated: bool, ctx: &Ctx) -> SqlResult<Bound> {
        if let ir::Expr::Row(lhs) = expr {
            let mut alts = Vec::new();
            for item in list {
                let ir::Expr::Row(rhs) = item else { return Err(SqlError::syntax("IN list items must be row expressions")) };
                let at = || ErrorRef::Part("operator", pgmem_types::node_hash(node));
                alts.push(self.bind_row_compare(&"=".into(), lhs, rhs, &at, ctx)?.0);
            }
            let e = Expr::Or(alts);
            return Ok((if negated { Expr::Not(Box::new(e)) } else { e }, Type::Bool));
        }
        let (probe, pt) = self.bind_expr(expr, ctx)?;
        let items = list.iter().map(|i| self.bind_expr(i, ctx)).collect::<SqlResult<Vec<_>>>()?;
        // A `timestamp` that is compared by itself doesn't fail to convert, one in the array does.
        let zoned = std::iter::once(&pt).chain(items.iter().map(|(_, t)| t)).any(|t| t.base() == Type::Timestamptz);
        let other_row = |t: &Type| matches!((t.base(), pt.base()), (Type::Composite(a), Type::Composite(b)) if a != b);
        let rows = items.iter().any(|(_, t)| other_row(t));
        let split = |t: &Type| *t == Type::Unknown || t.base() == Type::Float4 || zoned && t.base() == Type::Timestamp || rows;
        if !(split(&pt) || items.iter().any(|(_, t)| split(t)))
            || items.len() == 1
            || !items.iter().any(|(e, _)| super::sublink::reads_own_column(e))
        {
            return Ok((self.bind_in_items(node, probe, &pt, items, negated)?, Type::Bool));
        }
        // Only the items without a column of this query, also in their subqueries, make an array, of one
        // type, and only several of them. Any other is compared with the probe by itself
        // (`transformAExprIn`), a `real` with a numeric column as double precision, a row as it is, and an untyped value
        // takes its type from that comparison only. Lists without either are bound as one.
        let mut pt = pt;
        let mut alts = Vec::new();
        let mut alone = items;
        if alone.iter().filter(|(e, _)| !super::sublink::reads_own_column(e)).count() > 1 {
            let (columns, constants): (Vec<_>, Vec<_>) = alone.into_iter().partition(|(e, _)| super::sublink::reads_own_column(e));
            alts.push(self.bind_in_items(node, probe.clone(), &pt, constants, false)?);
            // The array gave a parameter its type for the other comparisons too.
            if let (Expr::Param(i), Type::Unknown) = (&probe, &pt) {
                pt = self.param_type(*i);
            }
            alone = columns;
        }
        for item in alone {
            alts.push(self.bind_in_items(node, probe.clone(), &pt, vec![item], false)?);
        }
        let e = Expr::Or(alts);
        Ok((if negated { Expr::Not(Box::new(e)) } else { e }, Type::Bool))
    }

    /// `probe IN (items)` with the items as one array; a single item is a plain comparison.
    fn bind_in_items(&self, node: &ir::Expr, probe: Expr, pt: &Type, items: Vec<Bound>, negated: bool) -> SqlResult<Expr> {
        let mut types = vec![pt.clone()];
        types.extend(items.iter().map(|(_, t)| t.clone()));
        let common = match types.as_slice() {
            // One item is a plain comparison.
            [probe, item] if matches!(probe.base(), Type::Reg(_)) || Type::Float4 == probe.base() || Type::Float4 == item.base() => {
                funcs::comparison_type(probe, item).ok_or(())
            }
            // Rows of a table and of its parent are compared as they are.
            [probe, item]
                if crate::cast::converts_row(&probe.base(), &item.base()) || crate::cast::converts_row(&item.base(), &probe.base()) =>
            {
                Ok(Type::Record)
            }
            _ => common_of(&types, "IN").or_else(|_| {
                // Rows of different types are each compared with the probe, as records.
                let row = |t: &Type| matches!(t.base(), Type::Composite(_) | Type::Record | Type::Unknown);
                if types.iter().all(row) { Ok(Type::Record) } else { Err(()) }
            }),
        };
        let t = common.map_err(|()| {
            let not_in = matches!(node, ir::Expr::InList { negated: true, .. });
            let bad = items.iter().map(|(_, t)| t.clone()).find(|t| common_type(pt, t).is_none()).unwrap_or(Type::Unknown);
            super::at_part(funcs::no_operator(if not_in { "<>" } else { "=" }, Some(pt), &bad), "operator", node)
        })?;
        // The list is an array of the common type, the probe an operand of `= ANY`: a numeric and
        // `real` elements compare as double precision.
        let elements = t;
        let t = match pt.base() {
            Type::Unknown | Type::Float4 => elements.clone(),
            _ if elements == Type::Float4 => Type::Float8,
            // The items convert to the row type they have in common, the probe is compared as it is.
            Type::Composite(row) if matches!(elements.base(), Type::Composite(common) if common != row) => Type::Record,
            _ => elements.clone(),
        };
        self.note_operator(&if negated { "<>" } else { "=" }.into(), &t, &t);
        let single = items.len() == 1;
        let probe = if single || *pt == Type::Unknown || is_operand_cast(pt, &t) {
            coerce_operand(self, probe, pt, &t)?
        } else {
            coerce(self, probe, pt, &t, CoercionContext::Implicit)?
        };
        let element = |(e, et)| {
            if single && (et == Type::Unknown || is_operand_cast(&et, &t)) {
                return coerce_operand(self, e, &et, &t);
            }
            let e = coerce(self, e, &et, &elements, CoercionContext::Implicit)?;
            coerce(self, e, &elements, &t, CoercionContext::Implicit)
        };
        let list = items.into_iter().map(element).collect::<SqlResult<Vec<_>>>()?;
        let cmp = funcs::comparison_for("=", &t).unwrap_or(EQ);
        Ok(Expr::InList { probe: Box::new(probe), list, cmp, negated })
    }

    fn bind_any_all(
        &self,
        node: &ir::Expr,
        left: &ir::Expr,
        op: &ir::OperatorName,
        right: &ir::AnyAllRight,
        all: bool,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        let Some(cmp) = comparison(op) else { return self.bind_any_all_operator(node, left, op, right, all, ctx) };
        if let (ir::AnyAllRight::Subquery(q), "=" | "<>" | "!=") = (right, op.as_str())
            && self.is_row_constructor(left, ctx)
        {
            return self.bind_row_in_subquery(node, left, op, q, all, ctx);
        }
        let ((l, lt), lc) = self.bind_with_collation(left, ctx)?;
        let compared = |l: &Type, r: &Type| {
            let at = |err| if is_located(&err) { super::at_part(err, "operator", node) } else { err };
            let (lt, rt) = self.operand_types(op, l, r).map_err(at)?;
            self.note_operator(op, l, r);
            funcs::comparison_type(&lt, &rt).ok_or_else(|| at(funcs::no_operator(&op.written(), Some(l), r)))
        };
        match right {
            ir::AnyAllRight::Array(arr) => {
                let ((a, at), ac) = self.bind_with_collation(arr, ctx)?;
                // `x = ANY(int2vector)` treats the vector as its element array.
                let (a, at) = match at {
                    Type::Int2Vector | Type::OidVector => {
                        let arr_t = Type::array_of(at.element().cloned().unwrap_or(Type::Int2));
                        (a, arr_t)
                    }
                    other => (a, other),
                };
                let elem = match &at {
                    Type::Array(e) => (**e).clone(),
                    Type::Unknown => {
                        if lt == Type::Unknown {
                            Type::Text
                        } else {
                            lt.base()
                        }
                    }
                    _ => return Err(not_an_array(node)),
                };
                let t = compared(&lt, &elem)?;
                let cmp = funcs::comparison_for(op, &t).unwrap_or(cmp);
                let order = Linguistic::of(lc.merge(ac), &t).filter(|_| orders(op));
                let l = collation::keyed(coerce_operand(self, l, &lt, &t)?, order);
                let elem = if at == Type::Unknown { funcs::untyped_operand(&t) } else { t };
                let to = Type::array_of(elem);
                let a = if is_operand_cast(&at, &to) {
                    coerce_operand(self, a, &at, &to)?
                } else {
                    coerce(self, a, &at, &to, CoercionContext::Implicit)?
                };
                let a = collation::keyed(a, order);
                Ok((Expr::AnyAll { left: Box::new(l), array: Box::new(a), cmp, all }, Type::Bool))
            }
            ir::AnyAllRight::Subquery(q) => {
                let Sublink { plan, ty: ct, correlated, names } = self.bind_compared_column(node, q, ctx)?;
                let t = compared(&lt, &ct)?;
                let cmp = funcs::comparison_for(op, &t).unwrap_or(cmp);
                let order = Linguistic::of(lc.merge(self.collation.get()), &t).filter(|_| orders(op));
                let l = collation::keyed(coerce_operand(self, l, &lt, &t)?, order);
                let mut plan = cast_plan_column(plan, &ct, &t);
                if let Some(order) = order {
                    plan = crate::plan::Rel::Project { input: Box::new(plan), exprs: vec![order.wrap(Expr::Col(0))] };
                }
                Ok((
                    Expr::Subquery {
                        id: self.fresh_id(),
                        names,
                        plan: Box::new(plan),
                        kind: SubqueryKind::Quantified { probe: Box::new(l), cmp, all },
                        correlated,
                    },
                    Type::Bool,
                ))
            }
        }
    }

    /// `node`: `expr` LIKE / SIMILAR TO `pattern` ESCAPE `escape`, the operator `opname` on text.
    #[allow(clippy::too_many_arguments)]
    fn bind_text_call(
        &self,
        node: &ir::Expr,
        func: crate::plan::Func,
        expr: &ir::Expr,
        pattern: &ir::Expr,
        escape: Option<&ir::Expr>,
        opname: &str,
        ctx: &Ctx,
    ) -> SqlResult<Expr> {
        let (e, et) = self.bind_expr(expr, ctx)?;
        let (p, pt) = self.bind_expr(pattern, ctx)?;
        // citext's LIKE is case-insensitive.
        let func = if et == Type::CiText && func.name == "~~" { funcs::strict("~~*", funcs::string::ilike_fn) } else { func };
        let escape = escape.map(|x| self.bind_expr(x, ctx)).transpose()?;
        let textual = |t: &Type| {
            *t == Type::Unknown
                || funcs::implicit_ok(t, &Type::Text)
                    && !matches!(
                        t,
                        Type::Int2
                            | Type::Int4
                            | Type::Int8
                            | Type::Numeric
                            | Type::Float4
                            | Type::Float8
                            | Type::Bool
                            | Type::Uuid
                            | Type::Jsonb
                            | Type::Timestamptz
                            | Type::Timestamp
                            | Type::Date
                    )
        };
        // The pattern of SIMILAR TO and of LIKE ... ESCAPE goes through a function first.
        let similar = matches!(node, ir::Expr::SimilarTo { .. });
        let through = if similar { Some("pg_catalog.similar_to_escape") } else { escape.as_ref().map(|_| "pg_catalog.like_escape") };
        if let Some(function) = through {
            let types: Vec<Type> = std::iter::once(&pt).chain(escape.iter().map(|(_, t)| t)).cloned().collect();
            if !types.iter().all(textual) {
                return Err(super::at_part(funcs::no_function(function, &types), "operator", node));
            }
        }
        if !textual(&et) || !textual(&pt) {
            let right = if through.is_some() { &Type::Text } else { &pt };
            return Err(super::at_part(funcs::no_operator(opname, Some(&et), right), "operator", node));
        }
        self.note_operator(&opname.into(), &et, if through.is_some() { &Type::Text } else { &pt });
        let mut args = vec![
            coerce(self, e, &et, &funcs::string::matched_type(&et), CoercionContext::Implicit)?,
            coerce(self, p, &pt, &Type::Text, CoercionContext::Implicit)?,
        ];
        if let Some((x, xt)) = escape {
            args.push(coerce(self, x, &xt, &Type::Text, CoercionContext::Implicit)?);
        }
        Ok(Expr::Call { func, args })
    }

    fn bind_case(
        &self,
        node: &ir::Expr,
        operand: Option<&ir::Expr>,
        whens: &[(ir::Expr, ir::Expr)],
        else_result: Option<&ir::Expr>,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        let mut conds = Vec::with_capacity(whens.len());
        let mut results = Vec::with_capacity(whens.len() + 1);
        let mut parts = Vec::with_capacity(whens.len() + 1);
        for when in whens {
            let (w, t) = when;
            let cond = match operand {
                Some(op) => {
                    let at = || ErrorRef::Part("when", pgmem_types::node_hash(when));
                    self.apart(|| self.bind_binary(&"=".into(), op, w, ctx))
                        .map_err(|err| match (err.subject(), pgmem_types::node_key(&("=", op, w))) {
                            (Some(ErrorRef::Keyed(_, key)), Some(own)) if *key == own => err.about_instead(at()),
                            _ => err,
                        })?
                        .0
                }
                None => self.bind_bool(node, w, "CASE/WHEN", ctx)?,
            };
            conds.push(cond);
            results.push(self.bind_expr(t, ctx)?);
            parts.push(self.described.get());
        }
        let else_bound = else_result.map(|e| self.bind_expr(e, ctx)).transpose()?;
        // Without an ELSE, the result can be a NULL, which has no modifier.
        parts.push(if else_bound.is_some() { self.described.get() } else { Described::default() });
        // Postgres considers the ELSE result first (it heads transformCaseExpr's list).
        let mut types: Vec<Type> = else_bound.iter().map(|(_, t)| t.clone()).collect();
        types.extend(results.iter().map(|(_, t)| t.clone()));
        if else_bound.is_none() {
            // A missing ELSE is an untyped NULL, so a domain does not survive it.
            types.push(Type::Unknown);
        }
        let branches: Vec<&ir::Expr> = else_result.into_iter().chain(whens.iter().map(|(_, t)| t)).collect();
        let t = common_of_exprs(&types, "CASE", super::expr_ref(node), &branches)?;
        let result_types = results.iter().map(|(_, t)| t).chain([else_bound.as_ref().map_or(&t, |(_, t)| t)]);
        let left = |i: usize| conds.get(i).map_or(Left::Last, |cond| self.result_left(cond, operand.is_none().then_some(&whens[i].0), ctx));
        let described = Described::simplified(&t, result_types.zip(parts), left);
        let mut out_whens = Vec::new();
        for (c, (r, rt)) in conds.into_iter().zip(results) {
            out_whens.push((c, coerce(self, r, &rt, &t, CoercionContext::Implicit)?));
        }
        let else_expr = else_bound.map(|(e, et)| coerce(self, e, &et, &t, CoercionContext::Implicit)).transpose()?;
        if else_expr.is_none() {
            // `ELSE NULL::type`, as PostgreSQL stores and prints it.
            self.note_constant_read(&t);
        }
        self.described.set(described);
        Ok((Expr::Case { operand: None, whens: out_whens, else_result: else_expr.map(Box::new) }, t))
    }

    /// Binds `node`, the cast of `expr` to `ty`. That there is none is an error at its `::` or `CAST`.
    fn bind_cast(&self, node: &ir::Expr, expr: &ir::Expr, ty: &ir::TypeName, ctx: &Ctx) -> SqlResult<Bound> {
        let located = |e: SqlError| if e.code == code::CANNOT_COERCE { super::at_part(e, "cast", node) } else { e };
        let (t, typmod) = resolve_cast_type(self.catalog, ty)?;
        if let ir::Expr::Array(items) = expr
            && items.is_empty()
            && matches!(t, Type::Array(_))
            && ty.of_field.is_none()
        {
            self.described.set(Described::computed(typmod));
            self.json_default.set(false);
            return Ok((Expr::Const(Value::Array(Vec::new())), t));
        }
        let ((e, et), described) = match (expr, t.base()) {
            (ir::Expr::Array(items), Type::Array(element)) if ty.of_field.is_none() => {
                (self.bind_array_of(items, &element, typmod, ctx)?, Described::computed(typmod))
            }
            _ => (self.bind_expr(expr, ctx)?, self.described.get()),
        };
        self.note_row_fields(expr, &e, &et);
        let json_default = !matches!(expr, ir::Expr::Array(_)) && self.json_default.get();
        if et != Type::Unknown
            && cast_context(&et, &t).is_none()
            && !crate::usercast::converts(self.catalog, &et, &t, CoercionContext::Explicit)
        {
            return Err(located(SqlError::cannot_coerce(&et.name(), &t.name())));
        }
        let out = coerce_inner(self, e, &et, &t, typmod, CoercionContext::Explicit, true).map_err(located)?;
        // A converted row is not the item's any more, also after a cast back: its fields go by their type.
        self.item_row.borrow_mut().take_if(|row| et != t && ![&et, &t].iter().all(|ty| row.has_type(ty)));
        self.described.set(described.cast(&et, &t, typmod));
        self.note_json_default_cast(json_default, (&et, described.typmod), (&t, typmod));
        // A cast always produces the target type even when no conversion was needed.
        Ok((if typmod < 0 { merged_column(out, &t, ctx) } else { out }, t))
    }

    /// Notes the names and types of the fields of `e`, which is cast and bound as `row` of type `ty`, for
    /// [`Self::note_compared_row`]. The row of a table has a type of its own, and is no row constructor.
    fn note_row_fields(&self, e: &ir::Expr, row: &Expr, ty: &Type) {
        if let Some(notes) = self.function_items.borrow_mut().as_mut()
            && *ty == Type::Record
            && matches!(e, ir::Expr::Row(_) | ir::Expr::Column(_))
            && let Expr::Row { types, type_oid, .. } = row
        {
            let named = crate::usertypes::composite_fields(*type_oid);
            let name = |i: usize| named.get(i).map(|f| f.name.clone()).unwrap_or_default();
            let fields = types.iter().enumerate().map(|(i, ty)| super::ScopeCol::new(None, name(i), ty.clone()));
            notes.insert(super::expr_key(e), fields.collect());
        }
    }

    /// Notes what a stored query has in place of `row`, which was bound to a row of the type `oid` and is compared
    /// field by field: its fields, each with its name in a FROM item's row and the type it is cast to (`Unknown`: it
    /// has the type).
    fn note_compared_row(&self, row: &ir::Expr, oid: u32) {
        let mut notes = self.function_items.borrow_mut();
        let Some(notes) = notes.as_mut() else { return };
        // A cast to `record` alone names no type.
        if !matches!(row, ir::Expr::Cast { .. }) || oid == RECORD_OID {
            return;
        }
        let Some(mut fields) = notes.get(&super::expr_key(uncast(row))).cloned() else { return };
        let to = crate::usertypes::composite_fields(oid);
        if fields.len() != to.len() {
            return;
        }
        for (field, to) in fields.iter_mut().zip(to) {
            field.ty = if field.ty == to.ty && to.typmod < 0 { Type::Unknown } else { to.ty };
            field.typmod = to.typmod;
        }
        notes.insert(super::expr_key(row), fields);
    }

    /// Binds `items`, the parts of a node, with what they are described as.
    fn bind_parts(&self, items: &[ir::Expr], ctx: &Ctx) -> SqlResult<(Vec<Bound>, Vec<Described>)> {
        let part = |i| Ok((self.bind_expr(i, ctx)?, self.described.get()));
        Ok(items.iter().map(part).collect::<SqlResult<Vec<_>>>()?.into_iter().unzip())
    }

    /// `ARRAY[items]::element[]`: each item is cast to the element type on its own
    /// (`transformArrayExpr` with a target type), so an error is about the item.
    fn bind_array_of(&self, items: &[ir::Expr], element: &Type, typmod: i32, ctx: &Ctx) -> SqlResult<Bound> {
        let array = Type::array_of(element.clone());
        // The nested constructors (`None` marks the other items) are arrays of the same type.
        let bound = items
            .iter()
            .map(|item| match item {
                ir::Expr::Array(inner) => Ok((self.bind_array_of(inner, element, typmod, ctx)?.0, None)),
                _ => self.bind_expr(item, ctx).map(|(e, from)| (e, Some(from))),
            })
            .collect::<SqlResult<Vec<_>>>()?;
        // One array among the items makes them all arrays, constants and parameters included.
        let nested = bound.iter().any(|(_, from)| matches!(from, None | Some(Type::Array(_))));
        let to = if nested { &array } else { element };
        let mut out = Vec::with_capacity(items.len());
        for (item, (e, from)) in items.iter().zip(bound) {
            let Some(from) = from else {
                out.push(e);
                continue;
            };
            let culprit = uncastable_field(item, &e, to).unwrap_or(item);
            let cast = if from != Type::Unknown
                && cast_context(&from, to).is_none()
                && !crate::usercast::converts(self.catalog, &from, to, CoercionContext::Explicit)
            {
                Err(SqlError::cannot_coerce(&from.name(), &to.name()))
            } else {
                coerce_inner(self, e, &from, to, typmod, CoercionContext::Explicit, true)
            };
            out.push(funcs::array::element_expr(cast.map_err(|e| super::at_expr(e, culprit))?, to));
        }
        Ok((fold(Expr::Array { items: out, stacked: nested }), array))
    }

    /// Whether `name` is an aggregate function of PostgreSQL, or of an installed extension, that
    /// pgmem does not have.
    fn lacks_aggregate(&self, name: &ir::ObjectName) -> bool {
        aggregate_kind(name.base()).is_none()
            && window_kind(name.base()).is_none()
            && self.catalog.find_functions(name).is_empty()
            && (crate::catalog_views::builtin_aggregate_named(&name.to_string())
                || crate::extensions::provides(self.catalog, "aggregate", &name.to_string()))
    }

    fn bind_function(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Bound> {
        if self.calls_user_aggregate(f, ctx)? {
            let (name, kind) = (f.name.base(), AggKind::User);
            return match f.over {
                Some(_) => self.bind_window_call(name, WinKind::Agg(kind), Some(kind), f, ctx),
                None => self.bind_aggregate(name, kind, f, ctx),
            };
        }
        // Before its arguments and clauses, whose errors would be those of a plain function.
        if self.lacks_aggregate(&f.name) {
            return Err(SqlError::feature_not_supported(format!("pgmem does not support the aggregate function {}", f.name)));
        }
        let name = match f.name.0.as_slice() {
            [n] => n.as_str(),
            // Bound as it was written; the user function is then looked up in the schema.
            [_, n] if f.schema_added.0 => n.as_str(),
            [s, n] if s == "pg_catalog" => n.as_str(),
            [s, n] if s == "information_schema" && n == funcs::array::EXPAND_ARRAY => {
                let bound = f.args.iter().map(|a| self.bind_expr(a, ctx)).collect::<SqlResult<Vec<_>>>()?;
                return self.bind_expand_array(f, bound, ctx);
            }
            // Another schema: user functions, and an extension's builtin functions in the
            // schema the extension was installed in.
            _ => {
                let (bound, parts) = self.bind_parts(&f.args, ctx)?;
                let bound = without_void_params(bound);
                let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
                if let Some(b) = self.bind_user_call(f, bound, &parts, ctx)? {
                    return Ok(b);
                }
                if let [schema, name] = f.name.0.as_slice()
                    && crate::extensions::function_in_schema(self.catalog, schema, name, &types)
                {
                    self.note_extension_call(&f.name, &types);
                    let mut unqualified = f.clone();
                    unqualified.name = ir::ObjectName(vec![name.clone()]);
                    return self.bind_function(&unqualified, ctx);
                }
                return Err(funcs::no_function(&f.written_name().to_string(), &types));
            }
        };
        if name == "grouping" && f.name.0.len() == 1 {
            return self.bind_grouping(f, ctx);
        }
        if f.over.is_none() && !f.within_group.is_empty() {
            let hyp = match name {
                "rank" => Some(AggKind::HypRank),
                "dense_rank" => Some(AggKind::HypDenseRank),
                "percent_rank" => Some(AggKind::HypPercentRank),
                "cume_dist" => Some(AggKind::HypCumeDist),
                _ => None,
            };
            if let Some(kind) = hyp {
                return self.bind_hypothetical(name, kind, f, ctx);
            }
        }
        if let Some(kind) = window_kind(name) {
            return self.bind_window_call(name, kind, None, f, ctx);
        }
        if let Some(mut kind) = aggregate_kind(name) {
            if f.star {
                if kind != AggKind::Count {
                    return Err(SqlError::syntax(format!("{name}(*) specified, but {name} is not an aggregate function that takes *")));
                }
                kind = AggKind::CountStar;
            }
            if f.over.is_some() {
                return self.bind_window_call(name, WinKind::Agg(kind), Some(kind), f, ctx);
            }
            return self.bind_aggregate(name, kind, f, ctx);
        }
        if f.over.is_some() {
            return Err(SqlError::new(
                code::WRONG_OBJECT_TYPE,
                format!("OVER specified, but {name} is not a window function nor an aggregate function"),
            ));
        }
        if f.distinct || f.filter.is_some() || !f.order_by.is_empty() {
            return Err(SqlError::new(
                code::WRONG_OBJECT_TYPE,
                format!("DISTINCT/FILTER/ORDER BY specified, but {name} is not an aggregate function"),
            ));
        }
        if f.star {
            return Err(SqlError::syntax(format!("{name}(*) specified, but {name} is not an aggregate function")));
        }
        let (mut bound, parts) = match name {
            "__pgmem_json_value" | "__pgmem_json_query" => (self.bind_json_args(&f.args, ctx)?, Vec::new()),
            _ => self.bind_parts(&f.args, ctx)?,
        };
        // A user VARIADIC function takes the array as it is.
        if f.variadic
            && matches!(bound.last(), Some((_, Type::Array(_) | Type::Unknown)))
            && let Some(b) = self.bind_user_call(f, bound.clone(), &parts, ctx)?
        {
            return Ok(b);
        }
        // `f(VARIADIC arr)`: the array's elements become the arguments (an array known when the
        // statement is bound: an ARRAY[...] constructor or a constant).
        if f.variadic
            && let Some((last, lt)) = bound.pop()
        {
            let Type::Array(elem) = &lt else {
                return Err(SqlError::new(code::DATATYPE_MISMATCH, "VARIADIC argument must be an array"));
            };
            match fold(last) {
                Expr::Array { items, .. } => bound.extend(items.into_iter().map(|e| (funcs::array::item_expr(e), (**elem).clone()))),
                Expr::Const(Value::Array(items)) => {
                    bound.extend(items.into_iter().map(|v| (Expr::Const(v.into_item()), (**elem).clone())));
                }
                Expr::Const(Value::Null) => {
                    return Ok((
                        Expr::Const(Value::Null),
                        if name == "num_nulls" || name == "num_nonnulls" { Type::Int4 } else { Type::Text },
                    ));
                }
                _ => return Err(SqlError::feature_not_supported("VARIADIC with a non-constant array is not supported by pgmem")),
            }
        }
        // SQL/JSON query functions also get their RETURNING type's OID (the 4th argument's
        // type) and its modifier, to coerce results at run time under ON ERROR.
        let mut json_defaults = None;
        let mut json_described = None;
        let sql_json = matches!(name, "__pgmem_json_value" | "__pgmem_json_query" | "__pgmem_json_exists");
        if sql_json && let Some((_, t)) = bound.get(3) {
            let (t, oid) = (t.clone(), t.oid());
            let typmod = match f.args.get(3) {
                Some(ir::Expr::Cast { ty, .. }) => resolve_cast_type(self.catalog, ty)?.1,
                _ => -1,
            };
            // The call checks a domain, under ON ERROR: the typed NULL is not checked here.
            bound[3].0 = Expr::null();
            if name != "__pgmem_json_exists" {
                json_defaults = self.bind_json_defaults(f, funcs::sqljson::take_defaults(&mut bound), &t, typmod)?;
                json_described = Some(Described::computed(typmod));
            }
            bound.push((Expr::Const(Value::Oid(oid)), Type::Oid));
            bound.push((Expr::Const(Value::Int4(typmod)), Type::Int4));
        }
        match name {
            "coalesce" | "greatest" | "least" => {
                if bound.is_empty() {
                    return Err(SqlError::syntax(format!("syntax error: {name}() requires arguments")));
                }
                let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
                let t = common_of_exprs(&types, &name.to_ascii_uppercase(), super::call_ref(f), &f.args.iter().collect::<Vec<_>>())?;
                let args =
                    bound.into_iter().map(|(e, et)| coerce(self, e, &et, &t, CoercionContext::Implicit)).collect::<SqlResult<Vec<_>>>()?;
                let parts = types.iter().zip(parts);
                self.described.set(match name {
                    "coalesce" => Described::simplified(&t, parts, |i| {
                        let ty = if types[i] == Type::Unknown { &t } else { &types[i] };
                        self.argument_left(&args[i], f.args.get(i).filter(|_| !f.variadic), ty, &t, ctx)
                    }),
                    _ => Described::common(&t, parts),
                });
                let e = match name {
                    "coalesce" => Expr::Coalesce(args),
                    _ if let Some(order) = Linguistic::of(self.collation.get(), &t) => {
                        let args = order.args().into_iter().chain(args).collect();
                        let func = if name == "greatest" {
                            funcs::lenient("greatest", funcs::misc::greatest_collated)
                        } else {
                            funcs::lenient("least", funcs::misc::least_collated)
                        };
                        Expr::Call { func, args }
                    }
                    "greatest" => Expr::MinMax { args, greatest: true },
                    _ => Expr::MinMax { args, greatest: false },
                };
                return Ok((e, t));
            }
            "nullif" => {
                let [(a, at), (b, bt)] = <[Bound; 2]>::try_from(bound).map_err(|_| funcs::no_function(name, &[]))?;
                let t = funcs::comparison_type(&at, &bt).ok_or_else(|| funcs::no_operator("=", Some(&at), &bt))?;
                self.note_equality(&t);
                if t == Type::Record {
                    // The result keeps the first row's own type.
                    self.described.set(Described::default());
                    return Ok((Expr::NullIf(Box::new(a), Box::new(b)), at));
                }
                // The result is the first operand as it is, which may have no value of the other type.
                if is_operand_cast(&at, &bt) {
                    self.described.set(parts.first().map_or_else(Described::default, |d| d.without_origin()));
                    return Ok((Expr::NullIf(Box::new(a), Box::new(b)), at.base()));
                }
                // The result has the type of `=`'s left operand, and varchars are compared as text.
                let t = if matches!(t.base(), Type::Unknown | Type::Varchar) { Type::Text } else { t };
                let a = coerce_operand(self, a, &at, &t)?;
                let b = coerce_operand(self, b, &bt, &t)?;
                // The first operand as `=` takes it, which is text for a varchar.
                let first = parts.first().filter(|_| at == t && t != Type::Varchar);
                self.described.set(first.map_or_else(Described::default, |d| d.without_origin()));
                if t.is_padded() {
                    // The result keeps the padding that the comparison ignores.
                    return Ok((Expr::Call { func: funcs::lenient("nullif", funcs::misc::nullif_padded), args: vec![a, b] }, t));
                }
                return Ok((Expr::NullIf(Box::new(a), Box::new(b)), t));
            }
            "pg_collation_for" if bound.len() == 1 => {
                let (arg, t) = bound.into_iter().next().unwrap_or((Expr::null(), Type::Unknown));
                return self.bind_collation_for(arg, &t);
            }
            "pg_typeof" if bound.len() == 1 => {
                // Keep the argument in the tree (it may hold an aggregate) but return its type.
                self.note_untyped_args(f, &bound, &[Type::Unknown]);
                let (arg, t) = bound.into_iter().next().unwrap_or((Expr::null(), Type::Unknown));
                // The row type of a call is known to pgmem alone: to clients it is `record`.
                let oid = if t.oid() >= pgmem_types::usertype::BLESSED_BASE { RECORD_OID } else { t.oid() };
                let v = Value::Reg(RegKind::Type, oid, t.name());
                let func = funcs::lenient("pg_typeof", |a, _| Ok(a[1].clone()));
                return Ok((Expr::Call { func, args: vec![arg, Expr::Const(v)] }, Type::Reg(RegKind::Type)));
            }
            _ => {}
        }
        if let ("enum_first" | "enum_last" | "enum_range", Some(Type::Enum(oid))) =
            (name, bound.iter().map(|(_, t)| t).find(|t| **t != Type::Unknown))
        {
            return self.bind_enum_function(name, *oid, bound);
        }
        let bound = without_void_params(bound);
        let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
        let named = self.catalog.find_functions(&f.name);
        // An extension's function that `CREATE OR REPLACE` redefined is no longer the built-in one.
        let redefined = named.iter().any(|f| crate::extensions::is_extension_proc(f.oid));
        if (redefined || crate::functions::precedes_text_search(name, &named, &types, f.variadic))
            && let Some(b) = self.bind_user_call(f, bound.clone(), &parts, ctx)?
        {
            return Ok(b);
        }
        if let Some((outs, targets, srf)) = select_list_srf(name, &types)? {
            self.note_extension_call(&f.name, &types);
            return self.bind_srf_call(name, outs, targets, srf, bound, ctx);
        }
        // They return the very type named (`char(4)`), not the one a function lookup sees (`text`).
        let builtin = if sql_json { funcs::sqljson::resolve(name, &types) } else { resolve_function(name, &types) };
        let res = match builtin {
            Ok(Some(r)) => r,
            builtin => match self.bind_user_call(f, bound.clone(), &parts, ctx)? {
                Some(b) => return Ok(b),
                None => builtin?.ok_or_else(|| funcs::no_function(name, &types))?,
            },
        };
        // Not before it is known that the call is not of a user's function.
        self.note_extension_call(&f.name, &types);
        let mut bound = bound;
        // The sequence functions take a regclass, which pgmem resolves again in the function itself.
        if matches!(name, "nextval" | "currval" | "setval")
            && let Some((Expr::Const(Value::Text(s)), Type::Unknown)) = bound.first_mut()
        {
            let class = Type::Reg(RegKind::Class);
            *s = self.constant_text(s, &class).to_owned();
            check_reg_constant(self, s, &class)?;
        }
        self.note_untyped_args(f, &bound, &res.args);
        let mut args = bound
            .into_iter()
            .zip(&res.args)
            .map(|((e, et), target)| coerce(self, e, &et, target, CoercionContext::Explicit))
            .collect::<SqlResult<Vec<_>>>()?;
        if name == "array_sort"
            && let Some(order) = Linguistic::of(self.collation.get(), &res.ret)
        {
            args.splice(0..0, order.args());
            return Ok((Expr::Call { func: funcs::strict("array_sort", funcs::array::array_sort_collated), args }, res.ret));
        }
        if let Some(fields) = funcs::catalog::record_fields(res.func.name) {
            let oid = pgmem_types::usertype::bless(fields.into_iter().map(|(n, ty)| record_field(n, ty)).collect());
            args.push(Expr::Const(Value::Oid(oid)));
            return Ok((Expr::Call { func: res.func, args }, Type::Composite(oid)));
        }
        let immutable = res.func.immutable.or_else(|| crate::catalog_views::builtin_call_immutable(name, &res.args));
        let call = Expr::Call { func: crate::plan::Func { immutable, ..res.func }, args };
        if let Some(described) = json_described {
            self.described.set(described);
        }
        Ok((
            match json_defaults {
                Some(defaults) => Expr::JsonDefaults { call: Box::new(call), defaults },
                None => call,
            },
            res.ret,
        ))
    }

    /// The `DEFAULT` expressions of the SQL/JSON call `f`, ON EMPTY's and ON ERROR's, converted to its `RETURNING`
    /// type `ty`.
    fn bind_json_defaults(
        &self,
        f: &ir::FunctionCall,
        defaults: Option<[Bound; 2]>,
        ty: &Type,
        typmod: i32,
    ) -> SqlResult<Option<Vec<Expr>>> {
        let Some(defaults) = defaults else { return Ok(None) };
        // Each follows the code of its clause, at the end of the arguments.
        let written = f.args.iter().rev().step_by(2).take(2).rev();
        let converted = defaults.into_iter().zip(written).map(|((e, from), arg)| {
            coerce_json_default(self, e, &from, ty, typmod)
                .map_err(|e| if e.code == code::CANNOT_COERCE { super::at_expr(e, arg) } else { e })
        });
        funcs::sqljson::mark_domains(converted.collect::<SqlResult<_>>()?).map(Some)
    }

    /// Notes the parameters among the arguments of `f` that its `targets` leave without a type.
    fn note_untyped_args(&self, f: &ir::FunctionCall, bound: &[Bound], targets: &[Type]) {
        for ((e, t), target) in bound.iter().zip(targets) {
            if let (Expr::Param(i), Type::Unknown, Type::Unknown) = (e, t, target) {
                let param = super::expr_ref(&ir::Expr::Param(i + 1));
                let at = super::call_ref(f).zip(param).map(|(call, p)| ErrorRef::Within(Box::new(call), Box::new(p)));
                self.note_untyped_arg(*i, at);
            }
        }
    }

    /// A call of a user function: its arguments coerced, omitted ones defaulted, the
    /// function's OID first. None when no user function has the name. `parts` describes the arguments.
    fn bind_user_call(&self, f: &ir::FunctionCall, bound: Vec<Bound>, parts: &[Described], ctx: &Ctx) -> SqlResult<Option<Bound>> {
        // An argument that was left out moves the others.
        let parts = if parts.len() == bound.len() { parts } else { &[] };
        let passed: Vec<(Type, Described)> = bound.iter().map(|(_, t)| t.clone()).zip(parts.iter().copied()).collect();
        let Some((def, args)) = self.user_call_args(f, bound, ctx)? else { return Ok(None) };
        if def.returns_set() {
            return Err(SqlError::feature_not_supported(format!(
                "pgmem supports set-returning user functions only in FROM ({} called in the select list)",
                def.name
            )));
        }
        let ret = match &def.ret {
            pgmem_catalog::FuncReturn::Scalar(Type::Unknown) | pgmem_catalog::FuncReturn::EventTrigger => {
                return Err(SqlError::feature_not_supported("trigger functions can only be called as triggers"));
            }
            pgmem_catalog::FuncReturn::Scalar(t) => t.clone(),
            _ => Type::Record,
        };
        let func = funcs::lenient(USER_FUNCTION, crate::functions::call_scalar);
        let call = Expr::Call { func, args };
        if self.is_inlinable(&call) {
            let found = Self::describe_inlined(&def, &ret, &passed);
            // A call that the planner computes loses the argument's modifier.
            self.described.set(if self.may_be_constant(&call) { found.not_pulled_up() } else { found });
        }
        Ok(Some((call, ret)))
    }

    /// Resolves a user function call: the function and its argument expressions (OID first).
    pub(crate) fn user_call_args(
        &self,
        f: &ir::FunctionCall,
        bound: Vec<Bound>,
        ctx: &Ctx,
    ) -> SqlResult<Option<(std::sync::Arc<pgmem_catalog::FunctionDef>, Vec<Expr>)>> {
        let mut cands = self.catalog.find_functions(&f.name);
        if cands.is_empty() {
            return Ok(None);
        }
        if let Some(pinned) = cands.iter().find(|c| f.pin.0 == Some(c.oid)).cloned() {
            cands = vec![pinned];
        }
        let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
        let array = f.variadic && matches!(types.last(), Some(Type::Array(_) | Type::Unknown));
        let Some(call) = crate::functions::resolve(f.name.base(), &cands, &types, false, array)? else {
            if crate::functions::resolve(f.name.base(), &cands, &types, true, array)?.is_some() {
                return Err(SqlError::new(
                    code::WRONG_OBJECT_TYPE,
                    format!("{} is a procedure", crate::functions::signature(f.name.base(), &types)),
                )
                .with_hint("To call a procedure, use CALL."));
            }
            return Ok(None);
        };
        if call.def.aggregate.is_some() {
            // The other places a call can be are bound as calls of aggregates.
            return Err(SqlError::new(code::GROUPING_ERROR, "aggregate functions are not allowed in functions in FROM"));
        }
        self.note_function(&f.name, call.def.oid);
        let mut args = vec![Expr::Const(Value::Oid(call.def.oid))];
        for ((e, et), target) in bound.into_iter().zip(&call.targets) {
            args.push(coerce(self, e, &et, target, CoercionContext::Implicit)?);
        }
        // The function's OID is the first argument.
        call.collect_variadic(&mut args, 1);
        // Defaults are bound on their own: they cannot see the call's scope, and the casts that a view calling
        // the function was made with are not theirs.
        let _ = ctx;
        let empty = Level::new(super::Scope::default());
        let dctx = Ctx::new(&empty);
        for a in call.def.args.iter().filter(|a| a.mode.is_input()).skip(args.len() - 1) {
            let d = a.default.as_ref().ok_or_else(|| SqlError::internal("argument without default"))?;
            let bind = || {
                let (e, t) = self.bind_expr(d, &dctx)?;
                coerce(self, e, &t, &a.ty, CoercionContext::Assignment)
            };
            args.push(self.quietly(|| pgmem_types::context::without_casts(bind))?);
        }
        Ok(Some((call.def, args)))
    }

    /// `enum_first(anyenum)`, `enum_last(anyenum)`, `enum_range(anyenum [, anyenum])`: only the
    /// argument types matter for the one-argument forms; the labels are read when the
    /// statement runs.
    fn bind_enum_function(&self, name: &str, oid: u32, bound: Vec<Bound>) -> SqlResult<Bound> {
        let ty = Type::Enum(oid);
        let arity_ok = matches!((name, bound.len()), ("enum_first" | "enum_last", 1) | ("enum_range", 1 | 2));
        if !arity_ok || bound.iter().any(|(_, t)| *t != Type::Unknown && *t != ty) {
            let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
            return Err(funcs::no_function(name, &types));
        }
        let mut args =
            bound.into_iter().map(|(e, t)| coerce(self, e, &t, &ty, CoercionContext::Implicit)).collect::<SqlResult<Vec<_>>>()?;
        args.insert(0, Expr::Const(Value::Oid(oid)));
        let (func, ret) = match name {
            "enum_first" => (funcs::lenient("enum_first", funcs::misc::enum_first), ty),
            "enum_last" => (funcs::lenient("enum_last", funcs::misc::enum_last), ty),
            _ => (funcs::lenient("enum_range", funcs::misc::enum_range), Type::array_of(ty)),
        };
        Ok((Expr::Call { func, args }, ret))
    }

    /// `GROUPING(args)`, which belongs to a query level as an aggregate does (see [`agg_home`])
    /// and makes it a grouped query. Resolved against that level's GROUP BY.
    fn bind_grouping(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Bound> {
        let inner = ctx.with_clause(if ctx.clause.agg_allowed() { Clause::AggArg } else { ctx.clause });
        let args = f.args.iter().map(|a| Ok(self.bind_expr(a, &inner)?.0)).collect::<SqlResult<Vec<_>>>()?;
        let up = agg_home(super::sublink::grouping_level(&args), ctx, "grouping operations", f)?;
        ctx.levels[ctx.levels.len() - 1 - up].sublink_aggs.set(true);
        let args = super::sublink::rebase_exprs(args, up)?;
        let at = |a: &ir::Expr| match (super::call_ref(f), super::expr_ref(a)?) {
            (Some(call), arg) => Some(ErrorRef::Within(Box::new(call), Box::new(arg))),
            (None, arg) => Some(arg),
        };
        let at = f.args.iter().map(at).collect();
        Ok((Expr::Grouping { args, levels_up: up, at, col: usize::MAX, values: Vec::new() }, Type::Int4))
    }

    fn bind_agg_args(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Vec<Bound>> {
        Ok(self.bind_collated_agg_args(f, ctx)?.into_iter().map(|(b, _)| b).collect())
    }

    /// The arguments of an aggregate call, each with the collation it has.
    fn bind_collated_agg_args(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Vec<(Bound, Collation)>> {
        // A window aggregate's arguments may hold the query's aggregates (`sum(sum(x)) OVER ()`).
        let window = ctx.clause == Clause::WindowArg;
        // In a clause without aggregates, one in the arguments is reported for the clause.
        let inner = ctx.with_clause(match ctx.clause {
            c if window || !c.agg_allowed() => c,
            _ => Clause::AggArg,
        });
        let mut out = Vec::new();
        for a in &f.args {
            let b = self.bind_with_collation(a, &inner)?;
            if !window && contains_agg(&b.0.0) {
                return Err(SqlError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"));
            }
            out.push(b);
        }
        Ok(out)
    }

    fn make_agg(&self, name: &str, kind: AggKind, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<AggCall> {
        if kind == AggKind::User {
            return self.make_user_agg(f, ctx);
        }
        let ordered_set = matches!(kind, AggKind::PercentileCont | AggKind::PercentileDisc | AggKind::Mode);
        if ordered_set {
            return self.make_ordered_set_agg(name, kind, f, ctx);
        }
        if !f.within_group.is_empty() {
            return Err(SqlError::new(
                code::WRONG_OBJECT_TYPE,
                format!("{name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP"),
            ));
        }
        let bound = self.bind_agg_args(f, ctx)?;
        self.note_extension_call(&f.name, &bound.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>());
        let collation = self.collation.get();
        let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
        let expected_args = match kind {
            AggKind::CountStar => 0,
            AggKind::StringAgg
            | AggKind::JsonbObjectAgg
            | AggKind::JsonObjectAgg
            | AggKind::JsonbObjectAggStrict
            | AggKind::JsonObjectAggStrict
            | AggKind::Corr
            | AggKind::CovarPop
            | AggKind::CovarSamp
            | AggKind::RegrCount
            | AggKind::RegrSxx
            | AggKind::RegrSyy
            | AggKind::RegrSxy
            | AggKind::RegrAvgX
            | AggKind::RegrAvgY
            | AggKind::RegrR2
            | AggKind::RegrSlope
            | AggKind::RegrIntercept => 2,
            _ => 1,
        };
        if bound.len() != expected_args {
            return Err(funcs::no_function(name, &types));
        }
        let (mut targets, ret) = aggregate_types(kind, name, &types)?;
        // An argument that is a sort key, as all are with DISTINCT, is text when its type is unknown.
        for (target, arg) in targets.iter_mut().zip(&f.args) {
            if *target == Type::Unknown && (f.distinct || f.order_by.iter().any(|o| o.expr == *arg)) {
                *target = Type::Text;
            }
        }
        self.note_untyped_args(f, &bound, &targets);
        self.note_distinct(f, &targets);
        let mut args = bound
            .into_iter()
            .zip(&targets)
            .map(|((e, et), t)| coerce(self, e, &et, t, CoercionContext::Implicit))
            .collect::<SqlResult<Vec<_>>>()?;
        if matches!(kind, AggKind::Min | AggKind::Max)
            && let Some(order) = Linguistic::of(collation, &targets[0])
        {
            args.extend(order.args());
        }
        let (filter, order_by) = self.bind_agg_modifiers(f, ctx)?;
        Ok(AggCall {
            kind,
            args,
            distinct: f.distinct,
            padded: padded_columns(&targets),
            filter,
            order_by,
            arg_ty: targets.first().cloned().unwrap_or(Type::Unknown),
            ty: ret,
            levels_up: 0,
            user: None,
        })
    }

    /// The `FILTER` and `ORDER BY` of an aggregate call.
    fn bind_agg_modifiers(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<(Option<Expr>, Vec<SortKey>)> {
        let inner = ctx.with_clause(Clause::Other);
        let filter = f.filter.as_ref().map(|fl| self.bind_predicate(fl, "FILTER", &ctx.with_clause(Clause::Filter))).transpose()?;
        let order_by = f
            .order_by
            .iter()
            .map(|o| {
                let expr = self.apart(|| self.bind_sort_expr(o, &inner))?;
                Ok(SortKey { expr, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) })
            })
            .collect::<SqlResult<Vec<_>>>()?;
        Ok((filter, order_by))
    }

    /// Whether `f` calls a user-defined aggregate; an error when it only can but no aggregate of
    /// the name takes the arguments.
    fn calls_user_aggregate(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<bool> {
        let candidates = self.catalog.find_functions(&f.name);
        if candidates.iter().all(|c| c.aggregate.is_none()) {
            return Ok(false);
        }
        // Bound for their types only.
        let windows = ctx.current().windows.borrow().len();
        let args = f.args.iter().chain(f.within_group.iter().map(|o| &o.expr));
        let types = args.map(|a| Ok(self.bind_expr(a, ctx)?.1)).collect::<SqlResult<Vec<_>>>()?;
        ctx.current().windows.borrow_mut().truncate(windows);
        if crate::aggregates::call::resolve(&f.name, &candidates, &types, f.variadic)?.is_some() {
            return Ok(true);
        }
        if candidates.iter().all(|c| c.aggregate.is_some()) && !crate::aggregates::call::shares_name(&f.name) {
            return Err(funcs::no_function(&f.written_name().to_string(), &types));
        }
        Ok(false)
    }

    fn make_user_agg(&self, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<AggCall> {
        let shown = f.written_name().to_string();
        let sorted = f.within_group.iter().map(|o| self.bind_expr(&o.expr, ctx)).collect::<SqlResult<Vec<_>>>()?;
        let (bound, collations): (Vec<Bound>, Vec<Collation>) = self.bind_collated_agg_args(f, ctx)?.into_iter().unzip();
        let types: Vec<Type> = bound.iter().chain(&sorted).map(|(_, t)| t.clone()).collect();
        let candidates = self.catalog.find_functions(&f.name);
        let call = crate::aggregates::call::resolve(&f.name, &candidates, &types, f.variadic)?;
        let call = call.ok_or_else(|| funcs::no_function(&shown, &types))?;
        let Some(aggregate) = &call.def.aggregate else { return Err(SqlError::internal("not an aggregate")) };
        let wrong = |message: String| SqlError::new(code::WRONG_OBJECT_TYPE, message);
        match (aggregate.kind, f.within_group.is_empty()) {
            ('n', true) => {}
            ('n', false) => return Err(wrong(format!("{shown} is not an ordered-set aggregate, so it cannot have WITHIN GROUP"))),
            (_, true) => return Err(wrong(format!("WITHIN GROUP is required for ordered-set aggregate {shown}"))),
            (_, false) => return Err(SqlError::feature_not_supported("pgmem does not run user-defined ordered-set aggregates")),
        }
        if types.is_empty() && !f.star {
            return Err(wrong(format!("{shown}(*) must be used to call a parameterless aggregate function")));
        }
        self.note_function(&f.name, call.def.oid);
        self.note_distinct(f, &call.targets);
        let mut args = bound
            .into_iter()
            .zip(&call.targets)
            .map(|((e, t), to)| coerce(self, e, &t, to, CoercionContext::Implicit))
            .collect::<SqlResult<Vec<_>>>()?;
        call.collect_variadic(&mut args, 0);
        let params = call.def.input_types();
        let (filter, mut order_by) = self.bind_agg_modifiers(f, ctx)?;
        if f.distinct && order_by.is_empty() {
            // PostgreSQL finds the distinct inputs by sorting them, each in its own collation. The
            // array of a VARIADIC parameter is the last of `args` and has that of its elements.
            let sort_key = |(i, (a, ty)): (usize, (&Expr, &Type))| {
                let of = if i + 1 == args.len() { collations.len() } else { i + 1 };
                let collation = collations.iter().take(of).skip(i).copied().fold(Collation::None, Collation::merge);
                SortKey { expr: sort_key(a.clone(), collation, ty), desc: false, nulls_first: false }
            };
            order_by = args.iter().zip(&params).enumerate().map(sort_key).collect();
        }
        let collation = collations.into_iter().fold(Collation::None, Collation::merge);
        let user = crate::aggregates::call::UserAggregate::bind(self, aggregate, &params, collation)?;
        let ty = match &call.def.ret {
            pgmem_catalog::FuncReturn::Scalar(t) => t.clone(),
            _ => Type::Record,
        };
        Ok(AggCall {
            kind: AggKind::User,
            args,
            distinct: f.distinct,
            padded: padded_columns(&params),
            filter,
            order_by,
            arg_ty: params.into_iter().next().unwrap_or(Type::Unknown),
            ty,
            levels_up: 0,
            user: Some(std::sync::Arc::new(user)),
        })
    }

    /// An expression to sort by, as a value in the order of its collation.
    pub(super) fn bind_sort_expr(&self, o: &ir::OrderByExpr, ctx: &Ctx) -> SqlResult<Expr> {
        let ((e, t), collation) = self.bind_with_collation(&o.expr, ctx)?;
        self.note_sorting(&t, o.desc);
        Ok(sort_key(e, collation, &t))
    }

    /// `percentile_cont(fraction) WITHIN GROUP (ORDER BY x)` and friends: the sorted input
    /// becomes argument 0 and the direct argument (if any) argument 1.
    fn make_ordered_set_agg(&self, name: &str, kind: AggKind, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<AggCall> {
        if f.within_group.is_empty() {
            let types =
                self.bind_agg_args(f, ctx)?.into_iter().map(|(_, t)| if t == Type::Unknown { Type::Text } else { t }).collect::<Vec<_>>();
            return Err(funcs::no_function(name, &types));
        }
        if f.distinct {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot use DISTINCT with WITHIN GROUP"));
        }
        let inner = ctx.with_clause(Clause::Other);
        let direct = f.args.iter().map(|a| self.bind_expr(a, &inner)).collect::<SqlResult<Vec<_>>>()?;
        let sorted = f.within_group.iter().map(|o| self.bind_expr(&o.expr, &inner)).collect::<SqlResult<Vec<_>>>()?;
        let collation = self.last_collation.get();
        let mut types: Vec<Type> = direct.iter().map(|(_, t)| t.clone()).collect();
        types.extend(sorted.iter().map(|(_, t)| t.clone()));
        let err = || funcs::no_function(name, &types);
        let want_direct = usize::from(kind != AggKind::Mode);
        if direct.len() != want_direct || sorted.len() != 1 {
            return Err(err());
        }
        let (sexpr, st) = sorted.into_iter().next().ok_or_else(err)?;
        let st = if st == Type::Unknown { Type::Text } else { st.base() };
        let sort_target = match kind {
            AggKind::PercentileCont if st == Type::Interval => Type::Interval,
            AggKind::PercentileCont if st.is_numeric() => Type::Float8,
            AggKind::PercentileCont => return Err(err()),
            _ => st,
        };
        let mut args = vec![coerce(self, sexpr, &types[want_direct], &sort_target, CoercionContext::Implicit)?];
        let mut ty = sort_target.clone();
        if let Some((d, dt)) = direct.into_iter().next() {
            let array = matches!(dt, Type::Array(_));
            let target = if array { Type::array_of(Type::Float8) } else { Type::Float8 };
            let elem_ok = match &dt {
                Type::Array(e) => e.is_numeric(),
                t => t.is_numeric() || *t == Type::Unknown,
            };
            if !elem_ok {
                return Err(err());
            }
            args.push(coerce(self, d, &dt, &target, CoercionContext::Implicit)?);
            if array {
                ty = Type::array_of(ty);
            }
        }
        let filter = f.filter.as_ref().map(|fl| self.bind_predicate(fl, "FILTER", &ctx.with_clause(Clause::Filter))).transpose()?;
        let o = &f.within_group[0];
        let key = sort_key(args[0].clone(), collation, &sort_target);
        let order_by = vec![SortKey { expr: key, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) }];
        Ok(AggCall { kind, args, distinct: false, padded: Vec::new(), filter, order_by, arg_ty: sort_target, ty, levels_up: 0, user: None })
    }

    /// `rank(args) WITHIN GROUP (ORDER BY cols)` and the other hypothetical-set aggregates.
    fn bind_hypothetical(&self, name: &str, kind: AggKind, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Bound> {
        let inner = ctx.with_clause(Clause::Other);
        let direct = f.args.iter().map(|a| self.bind_with_collation(a, &inner)).collect::<SqlResult<Vec<_>>>()?;
        let sorted = f.within_group.iter().map(|o| self.bind_with_collation(&o.expr, &inner)).collect::<SqlResult<Vec<_>>>()?;
        if direct.len() != sorted.len() {
            let types: Vec<Type> = direct.iter().chain(&sorted).map(|((_, t), _)| t.clone()).collect();
            return Err(funcs::no_function(name, &types));
        }
        let mut args = Vec::new();
        let mut order_by = Vec::new();
        let mut targets = Vec::new();
        for (((d, dt), dc), (((e, et), ec), o)) in direct.iter().zip(sorted.into_iter().zip(&f.within_group)) {
            let t = common_of(&[dt.clone(), et.clone()], "WITHIN GROUP")?;
            // The arguments are only compared, with each other and by the sort.
            let order = dc.merge(ec);
            let e = sort_key(coerce(self, e, &et, &t, CoercionContext::Implicit)?, order, &t);
            order_by.push(SortKey { expr: e.clone(), desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) });
            args.push(e);
            targets.push((d.clone(), dt.clone(), t, order));
        }
        for (d, dt, t, order) in targets {
            args.push(sort_key(coerce(self, d, &dt, &t, CoercionContext::Implicit)?, order, &t));
        }
        let filter = f.filter.as_ref().map(|fl| self.bind_predicate(fl, "FILTER", &ctx.with_clause(Clause::Filter))).transpose()?;
        let ty = if matches!(kind, AggKind::HypRank | AggKind::HypDenseRank) { Type::Int8 } else { Type::Float8 };
        let call = AggCall {
            kind,
            args,
            distinct: false,
            padded: Vec::new(),
            filter,
            order_by,
            arg_ty: Type::Unknown,
            ty: ty.clone(),
            levels_up: 0,
            user: None,
        };
        place_agg(call, ctx, f)
    }

    fn bind_aggregate(&self, name: &str, kind: AggKind, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Bound> {
        let call = self.make_agg(name, kind, f, ctx)?;
        place_agg(call, ctx, f)
    }

    fn bind_window_call(&self, name: &str, kind: WinKind, agg: Option<AggKind>, f: &ir::FunctionCall, ctx: &Ctx) -> SqlResult<Bound> {
        let Some(over) = &f.over else {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("window function {name} requires an OVER clause")));
        };
        if !ctx.clause.window_allowed() {
            let at = ErrorRef::InClause(ctx.clause.name(), Box::new(ErrorRef::Function(f.written_name().to_string())));
            return Err(window_misuse(ctx.clause).about(at));
        }
        let spec = resolve_window_spec(over, ctx.windows)?;
        let inner = ctx.with_clause(Clause::WindowArg);
        let agg_call = match agg {
            Some(k) => Some(self.make_agg(name, k, f, &inner)?),
            None => None,
        };
        let (args, ty) = match &agg_call {
            Some(a) => (a.args.clone(), a.ty.clone()),
            None => {
                let bound = f.args.iter().map(|a| self.bind_expr(a, &inner)).collect::<SqlResult<Vec<_>>>()?;
                let ty = match kind {
                    WinKind::RowNumber | WinKind::Rank | WinKind::DenseRank => Type::Int8,
                    WinKind::PercentRank | WinKind::CumeDist => Type::Float8,
                    WinKind::Ntile => Type::Int4,
                    // `lag(anycompatible, integer, anycompatible)`: a domain meets another type at its base type,
                    // but an untyped literal has no say, and becomes a value of the domain.
                    WinKind::Lag | WinKind::Lead if let [(_, value), _, (_, default)] = bound.as_slice() => {
                        let known: Vec<Type> = [value, default].into_iter().filter(|t| **t != Type::Unknown).cloned().collect();
                        common_of(&known, name)
                            .map_err(|_| funcs::no_function(name, &bound.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>()))?
                    }
                    _ => bound
                        .first()
                        .map(|(_, t)| if *t == Type::Unknown { Type::Text } else { t.clone() })
                        .ok_or_else(|| funcs::no_function(name, &[]))?,
                };
                let mut args = Vec::new();
                for (i, (e, et)) in bound.into_iter().enumerate() {
                    let target = match (kind, i) {
                        (WinKind::Ntile, 0) | (WinKind::Lag | WinKind::Lead, 1) | (WinKind::NthValue, 1) => Type::Int4,
                        (WinKind::Lag | WinKind::Lead, _) => ty.clone(),
                        _ => {
                            if et == Type::Unknown {
                                Type::Text
                            } else {
                                et.clone()
                            }
                        }
                    };
                    args.push(coerce(self, e, &et, &target, CoercionContext::Implicit)?);
                }
                (args, ty)
            }
        };
        let partition = |p| {
            let (e, t) = self.bind_expr(p, &inner)?;
            self.note_sorting(&t, false);
            Ok(unpadded(e, &t))
        };
        let partition_by = self.apart(|| spec.partition_by.iter().map(partition).collect::<SqlResult<Vec<_>>>())?;
        let order_by = spec
            .order_by
            .iter()
            .map(|o| {
                Ok(SortKey {
                    expr: self.apart(|| self.bind_sort_expr(o, &inner))?,
                    desc: o.desc,
                    nulls_first: o.nulls_first.unwrap_or(o.desc),
                })
            })
            .collect::<SqlResult<Vec<_>>>()?;
        let frame = match spec.frame {
            None => Frame::default_frame(),
            // Postgres points into the window definition, not at the call.
            Some(fr) => self.bind_frame(fr, spec.order_by, &order_by, &ctx.with_clause(Clause::Other)).map_err(|e| {
                super::about(e, &[code::WINDOWING_ERROR], || {
                    ErrorRef::Part("window", pgmem_types::node_hash(frame_owner(over, ctx.windows)))
                })
            })?,
        };
        let call = WinCall { kind, args, partition_by, order_by, frame, ty: ty.clone(), agg: agg_call };
        ctx.current().windows.borrow_mut().push(call.clone());
        Ok((Expr::WindowCall(Box::new(call)), ty))
    }

    /// Notes the fields the named windows `ctx` has read, while [`Self::field_reads`] collects them:
    /// a window no call uses is not bound otherwise.
    pub(super) fn note_window_reads(&self, ctx: &Ctx) {
        if self.field_reads.borrow().is_none() {
            return;
        }
        let ctx = ctx.with_clause(Clause::WindowArg);
        for ir::NamedWindow { spec, .. } in ctx.windows {
            let frame = spec.frame.iter().flat_map(|f| [&f.start, &f.end]).filter_map(|b| match b {
                ir::FrameBound::Preceding(e) | ir::FrameBound::Following(e) => Some(&**e),
                _ => None,
            });
            for e in spec.partition_by.iter().chain(spec.order_by.iter().map(|o| &o.expr)).chain(frame) {
                // What does not bind is reported where the window is used.
                let _ = self.apart(|| self.bind_expr(e, &ctx));
            }
        }
    }

    /// A window frame. ROWS / GROUPS offsets are counts; a RANGE offset becomes the bound
    /// value `key - offset` or `key + offset` (by direction and sort order), which needs
    /// exactly one ORDER BY key of a type with `in_range` support.
    fn bind_frame(&self, fr: &ir::WindowFrame, order_ir: &[ir::OrderByExpr], order_by: &[SortKey], ctx: &Ctx) -> SqlResult<Frame> {
        let units = match fr.units {
            ir::FrameUnits::Rows => FrameUnits::Rows,
            ir::FrameUnits::Range => FrameUnits::Range,
            ir::FrameUnits::Groups => FrameUnits::Groups,
        };
        let mut range_offsets = Vec::new();
        let mut range_key: Option<(Expr, Type)> = None;
        let mut bound = |b: &ir::FrameBound| -> SqlResult<FrameBound> {
            let (e, preceding) = match b {
                ir::FrameBound::UnboundedPreceding => return Ok(FrameBound::UnboundedPreceding),
                ir::FrameBound::CurrentRow => return Ok(FrameBound::CurrentRow),
                ir::FrameBound::UnboundedFollowing => return Ok(FrameBound::UnboundedFollowing),
                ir::FrameBound::Preceding(e) => (e, true),
                ir::FrameBound::Following(e) => (e, false),
            };
            if units != FrameUnits::Range {
                let (x, t) = self.bind_expr(e, ctx)?;
                let x = coerce(self, x, &t, &Type::Int8, CoercionContext::Implicit)?;
                return Ok(if preceding { FrameBound::Preceding(x) } else { FrameBound::Following(x) });
            }
            let [key] = order_ir else {
                return Err(SqlError::new(
                    code::WINDOWING_ERROR,
                    "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column",
                ));
            };
            let (_, kt) = self.bind_expr(&key.expr, ctx)?;
            // The operator family is that of a domain's base type.
            let kt = kt.base();
            let supported = kt.is_numeric()
                || matches!(kt, Type::Date | Type::Time | Type::TimeTz | Type::Timestamp | Type::Timestamptz | Type::Interval);
            if !supported {
                return Err(SqlError::feature_not_supported(format!(
                    "RANGE with offset PRECEDING/FOLLOWING is not supported for column type {}",
                    kt.name()
                )));
            }
            range_offsets.push(self.bind_expr(e, ctx)?.0);
            let minus = preceding != order_by[0].desc;
            let value = ir::Expr::Binary { op: if minus { "-" } else { "+" }.into(), left: Box::new(key.expr.clone()), right: e.clone() };
            let (x, xt) = self.bind_expr(&value, ctx)?;
            // Compare in the bound's type (`date - interval` is a timestamp).
            let (k, kt) = self.bind_expr(&key.expr, ctx)?;
            let target = common_type(&kt, &xt).unwrap_or(xt.clone());
            let x = coerce(self, x, &xt, &target, CoercionContext::Implicit)?;
            if range_key.is_none() {
                range_key = Some((coerce(self, k, &kt, &target, CoercionContext::Implicit)?, target));
            }
            Ok(if preceding { FrameBound::Preceding(x) } else { FrameBound::Following(x) })
        };
        let start = bound(&fr.start)?;
        let end = bound(&fr.end)?;
        Ok(Frame { units, start, end, exclude: fr.exclude, range_offsets, range_key: range_key.map(|(k, _)| k) })
    }

    /// A subquery expression other than `op ANY / ALL`. (Apart from [`Binder::bind_expr`], whose
    /// stack frame limits how deep an expression can be.)
    fn bind_sublink(&self, e: &ir::Expr, ctx: &Ctx) -> SqlResult<Bound> {
        let misfit = |err: SqlError| err.about(ErrorRef::Subquery(format!("{e:?}")));
        match e {
            ir::Expr::InSubquery { expr, query, negated } => {
                if self.is_row_constructor(expr, ctx) {
                    let (sub, ty) = self.bind_row_in_subquery(e, expr, &"=".into(), query, false, ctx)?;
                    return Ok((if *negated { Expr::Not(Box::new(sub)) } else { sub }, ty));
                }
                let (probe, pt) = self.bind_expr(expr, ctx)?;
                let Sublink { plan, ty: ct, correlated, names } = self.bind_compared_column(e, query, ctx)?;
                let t = funcs::comparison_type(&pt, &ct)
                    .ok_or_else(|| super::at_part(funcs::no_operator("=", Some(&pt), &ct), "operator", e))?;
                self.note_equality(&t);
                let probe = coerce_operand(self, probe, &pt, &t)?;
                let plan = cast_plan_column(plan, &ct, &t);
                let cmp = funcs::comparison_for("=", &t).unwrap_or(EQ);
                let sub = Expr::Subquery {
                    id: self.fresh_id(),
                    names,
                    plan: Box::new(plan),
                    kind: SubqueryKind::Quantified { probe: Box::new(probe), cmp, all: false },
                    correlated,
                };
                Ok((if *negated { Expr::Not(Box::new(sub)) } else { sub }, Type::Bool))
            }
            ir::Expr::Exists { query, negated } => {
                let (bound, correlated, names) = self.bind_nested(query, ctx)?;
                let (plan, written) = super::sublink::simplify_exists(bound.rel);
                let kind = SubqueryKind::Exists { written: written.map(std::sync::Arc::new) };
                let sub = Expr::Subquery { id: self.fresh_id(), names, plan: Box::new(plan), kind, correlated };
                Ok((if *negated { Expr::Not(Box::new(sub)) } else { sub }, Type::Bool))
            }
            ir::Expr::Subquery(query) => {
                let Sublink { plan, ty, correlated, names } = self.bind_subquery_column(query, ctx, misfit)?;
                Ok((Expr::Subquery { id: self.fresh_id(), names, plan: Box::new(plan), kind: SubqueryKind::Scalar, correlated }, ty))
            }
            ir::Expr::ArraySubquery(query) => {
                let Sublink { plan, ty, correlated, names } = self.bind_subquery_column(query, ctx, misfit)?;
                let stacked = matches!(ty, Type::Array(_));
                let kind = SubqueryKind::Array { stacked };
                let ty = if stacked { ty } else { Type::array_of(ty) };
                Ok((Expr::Subquery { id: self.fresh_id(), names, plan: Box::new(plan), kind, correlated }, ty))
            }
            _ => Err(SqlError::internal("not a subquery expression")),
        }
    }

    /// A subquery yielding one row as a record (`SET (a, b) = (SELECT ...)`), with its column types.
    pub fn bind_row_subquery(&self, q: &ir::Query, ctx: &Ctx) -> SqlResult<(Expr, Vec<Type>)> {
        let (bound, correlated, names) = self.bind_nested(q, ctx)?;
        let types = bound.columns.iter().map(|c| c.ty.clone()).collect();
        let e = Expr::Subquery { id: self.fresh_id(), names, plan: Box::new(bound.rel), kind: SubqueryKind::Row, correlated };
        Ok((e, types))
    }

    /// Binds a subquery expression's query: with it, whether it references enclosing rows and
    /// the hash of the names it uses.
    fn bind_nested(&self, q: &ir::Query, ctx: &Ctx) -> SqlResult<(super::select::BoundQuery, bool, u64)> {
        let level = Level::new(super::Scope::default());
        let nested = ctx.nested(&level);
        let (bound, names) = self.hashing_names(|| self.bind_query(q, &nested))?;
        Ok((bound, level.correlated.get(), names))
    }

    /// `x op ANY/ALL (...)` for a boolean operator other than a comparison (`~~`, `~`, `@>`...):
    /// the operator is resolved on the left type and the element type.
    fn bind_any_all_operator(
        &self,
        node: &ir::Expr,
        left: &ir::Expr,
        op: &ir::OperatorName,
        right: &ir::AnyAllRight,
        all: bool,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        let resolve = |l: &Type, r: &Type| {
            let at = |err| if is_located(&err) { super::at_part(err, "operator", node) } else { err };
            self.resolve_operator(op, l, r).map_err(at)
        };
        let (l, lt) = self.bind_expr(left, ctx)?;
        let check = |res: &funcs::Resolved| {
            if res.ret == Type::Bool {
                Ok(())
            } else {
                let err = SqlError::new(code::WRONG_OBJECT_TYPE, "op ANY/ALL (array) requires operator to yield boolean");
                Err(super::at_part(err, "operator", node))
            }
        };
        match right {
            ir::AnyAllRight::Array(arr) => {
                let (a, at) = self.bind_expr(arr, ctx)?;
                let elem = match &at {
                    Type::Array(e) => (**e).clone(),
                    Type::Unknown => Type::Unknown,
                    _ => return Err(not_an_array(node)),
                };
                let res = resolve(&lt, &elem)?;
                check(&res)?;
                let l = coerce(self, l, &lt, &res.args[0], CoercionContext::Implicit)?;
                let a = coerce(self, a, &at, &Type::array_of(res.args[1].clone()), CoercionContext::Implicit)?;
                Ok((Expr::AnyAll { left: Box::new(l), array: Box::new(a), cmp: res.func, all }, Type::Bool))
            }
            ir::AnyAllRight::Subquery(q) => {
                let Sublink { plan, ty: ct, correlated, names } = self.bind_compared_column(node, q, ctx)?;
                let res = resolve(&lt, &ct)?;
                check(&res)?;
                let l = coerce(self, l, &lt, &res.args[0], CoercionContext::Implicit)?;
                let plan = if drops_padding(&ct, &res.args[1]) {
                    let pattern = coerce(self, Expr::Col(0), &ct, &res.args[1], CoercionContext::Implicit)?;
                    crate::plan::Rel::Project { input: Box::new(plan), exprs: vec![pattern] }
                } else {
                    cast_plan_column(plan, &ct, &res.args[1])
                };
                let kind = SubqueryKind::Quantified { probe: Box::new(l), cmp: res.func, all };
                Ok((Expr::Subquery { id: self.fresh_id(), names, plan: Box::new(plan), kind, correlated }, Type::Bool))
            }
        }
    }

    /// A chain of subscripts (`x[1][2:3]`): jsonb subscripts are `->` steps, array subscripts
    /// address one dimension each (int2vector / oidvector start at 0).
    fn bind_subscripts(&self, e: &ir::Expr, ctx: &Ctx) -> SqlResult<Bound> {
        let mut chain = Vec::new();
        let mut cur = e;
        while let ir::Expr::Subscript { expr, index, nested } = cur {
            chain.push(index);
            cur = expr;
            if *nested {
                break;
            }
        }
        chain.reverse();
        let (mut base, t) = self.bind_expr(cur, ctx)?;
        let t = t.base();
        let array = self.described.get();
        if t == Type::Jsonb {
            for index in chain {
                let ir::Subscript::Index(i) = index else {
                    return Err(SqlError::datatype_mismatch("jsonb subscript does not support slices"));
                };
                let (k, kt) = self.bind_expr(i, ctx)?;
                let kt2 = if kt.is_integer() {
                    Type::Int4
                } else if kt == Type::Unknown || kt.is_string() {
                    Type::Text
                } else {
                    return Err(SqlError::datatype_mismatch(format!("subscript type {} is not supported", kt.name()))
                        .with_hint("jsonb subscript must be coercible to either integer or text."));
                };
                let k = coerce(self, k, &kt, &kt2, CoercionContext::Implicit)?;
                let func = funcs::lenient("jsonb_subscript", |a, _| crate::funcs::json::subscript(&a[0], &a[1]));
                base = Expr::Call { func, args: vec![base, k] };
            }
            self.described.set(Described::default());
            return Ok((base, Type::Jsonb));
        }
        let zero_based = matches!(t, Type::Int2Vector | Type::OidVector);
        let elem = match &t {
            Type::Array(e) => (**e).clone(),
            Type::Int2Vector | Type::OidVector => t.element().cloned().unwrap_or(Type::Int2),
            other => {
                return Err(SqlError::datatype_mismatch(format!(
                    "cannot subscript type {} because it does not support subscripting",
                    other.name()
                )));
            }
        };
        if chain.len() > 6 {
            return Err(SqlError::new(
                code::PROGRAM_LIMIT_EXCEEDED,
                format!("number of array dimensions ({}) exceeds the maximum allowed (6)", chain.len()),
            ));
        }
        let int_expr = |e: &ir::Expr| -> SqlResult<Expr> {
            let (x, xt) = self.bind_expr(e, ctx)?;
            let x = coerce(self, x, &xt, &Type::Int4, CoercionContext::Assignment)?;
            if zero_based {
                return Ok(self.apply_binary("+", x, Type::Int4, Expr::Const(Value::Int4(1)), Type::Int4)?.0);
            }
            Ok(x)
        };
        let slice = chain.iter().any(|s| matches!(s, ir::Subscript::Slice { .. }));
        let mut subs = Vec::with_capacity(chain.len());
        for index in chain {
            subs.push(match index {
                ir::Subscript::Index(i) => crate::plan::SubscriptPart { lower: Some(int_expr(i)?), upper: None, range: false },
                ir::Subscript::Slice { lower, upper } => crate::plan::SubscriptPart {
                    lower: lower.as_ref().map(|l| int_expr(l)).transpose()?,
                    upper: upper.as_ref().map(|u| int_expr(u)).transpose()?,
                    range: true,
                },
            });
        }
        // An element has the array's modifier.
        self.described.set(array.without_origin().as_parsed());
        let ty = if slice { t.clone() } else { elem };
        Ok((Expr::Subscript { expr: Box::new(base), subs, slice }, ty))
    }

    /// A set-returning function called outside FROM: allowed in the select list (it becomes a
    /// ProjectSet column), an error elsewhere.
    fn bind_srf_call(
        &self,
        name: &str,
        outs: Vec<Type>,
        targets: Vec<Type>,
        f: crate::plan::SrfFn,
        bound: Vec<Bound>,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        if ctx.clause != Clause::SelectList {
            let what = ctx.clause.name();
            return Err(SqlError::feature_not_supported(format!("set-returning functions are not allowed in {what}")));
        }
        let args = bound
            .into_iter()
            .zip(&targets)
            .map(|((e, et), t)| coerce(self, e, &et, t, CoercionContext::Implicit))
            .collect::<SqlResult<Vec<_>>>()?;
        let ty = if outs.len() == 1 { outs[0].clone() } else { Type::Record };
        let cols = outs.len();
        Ok((Expr::SrfCall { srf: crate::plan::Srf { name: funcs::array::srf_record_name(name, &targets), f }, args, cols }, ty))
    }

    /// `information_schema._pg_expandarray(anyarray)` in the select list: a record (x, n) for
    /// each element. JDBC reads the columns of keys and indexes with it.
    fn bind_expand_array(&self, f: &ir::FunctionCall, mut bound: Vec<Bound>, ctx: &Ctx) -> SqlResult<Bound> {
        let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
        let Some((outs, mut targets)) = funcs::array::expand_array_types(&types) else {
            return Err(funcs::no_function(&f.written_name().to_string(), &types));
        };
        let fields = funcs::array::EXPAND_ARRAY_COLUMNS.iter().zip(outs).map(|(n, ty)| record_field(n, ty));
        let oid = pgmem_types::usertype::bless(fields.collect());
        // The record's type goes along as a second argument.
        bound.push((Expr::Const(Value::Oid(oid)), Type::Oid));
        targets.push(Type::Oid);
        self.bind_srf_call(&f.name.to_string(), vec![Type::Composite(oid)], targets, funcs::array::expand_array_records, bound, ctx)
    }

    /// Whether PostgreSQL has a `RowExpr` for `e`, whose fields `transformSubLink` compares with the
    /// subquery's columns: a row constructor, also under casts to composite types, or the row of a
    /// subquery or function cast to one (`coerce_record_to_complex`). A cast to a domain hides it.
    fn is_row_constructor(&self, e: &ir::Expr, ctx: &Ctx) -> bool {
        let mut inner = e;
        let mut to = Type::Record;
        while let ir::Expr::Cast { expr, ty } = inner {
            to = match (resolve_cast_type(self.catalog, ty), &to) {
                // From one composite type to another, a function of `CREATE CAST` makes the row.
                (Ok((Type::Composite(a), _)), Type::Composite(b)) if a != *b => return false,
                (Ok((t @ (Type::Composite(_) | Type::Record), _)), _) => t,
                _ => return false,
            };
            inner = expr;
        }
        match inner {
            ir::Expr::Row(_) => true,
            ir::Expr::Column(_) if matches!(e, ir::Expr::Cast { .. }) => {
                matches!(self.bind_expr(e, ctx), Ok((Expr::Row { whole: None, .. }, _)))
            }
            _ => false,
        }
    }

    /// `(a, b) op ANY/ALL (SELECT x, y ...)`, where `op` is `=` or `<>`: compares the fields of `row`
    /// ([`Self::is_row_constructor`]) with the subquery's columns. `IN` is `= ANY`.
    fn bind_row_in_subquery(
        &self,
        node: &ir::Expr,
        row: &ir::Expr,
        op: &ir::OperatorName,
        q: &ir::Query,
        all: bool,
        ctx: &Ctx,
    ) -> SqlResult<Bound> {
        let at_operator = |e: SqlError| super::at_part(e, "operator", node);
        let at_located = |e: SqlError| if is_located(&e) { at_operator(e) } else { e };
        let (bound, correlated, names) = self.bind_nested(q, ctx)?;
        let Expr::Row { fields, types: field_types, type_oid, .. } = self.bind_expr(row, ctx)?.0 else {
            return Err(SqlError::internal("not a row constructor"));
        };
        self.note_compared_row(row, type_oid);
        match bound.columns.len().cmp(&fields.len()) {
            std::cmp::Ordering::Greater => return Err(at_operator(SqlError::syntax("subquery has too many columns"))),
            std::cmp::Ordering::Less => return Err(at_operator(SqlError::syntax("subquery has too few columns"))),
            std::cmp::Ordering::Equal => {}
        }
        let mut probe = Vec::new();
        let mut cols = Vec::new();
        let mut types = Vec::new();
        for (i, ((e, t), c)) in fields.into_iter().zip(field_types).zip(&bound.columns).enumerate() {
            let (lt, rt) = self.operand_types(op, &t, &c.ty).map_err(at_located)?;
            let common = funcs::comparison_type(&lt, &rt).ok_or_else(|| at_operator(funcs::no_operator(&op.written(), Some(&t), &c.ty)))?;
            self.note_operator(op, &t, &c.ty);
            probe.push(unpadded(coerce_operand(self, e, &t, &common)?, &common));
            let col = if c.ty == common {
                Expr::Col(i)
            } else {
                let total = is_operand_cast(&c.ty, &common);
                let immutable = crate::catalog_views::cast_immutable(&c.ty, &common);
                Expr::Cast { expr: Box::new(Expr::Col(i)), to: common.clone(), typmod: -1, explicit: true, total, immutable }
            };
            cols.push(unpadded(col, &common));
            types.push(common);
        }
        let plan = crate::plan::Rel::Project {
            input: Box::new(bound.rel),
            exprs: vec![Expr::Row { fields: cols, types: types.clone(), type_oid: RECORD_OID, whole: None }],
        };
        // `<> ALL` is the negation of `= ANY`, and `<> ANY` of `= ALL`, also where a comparison is NULL.
        let negated = op.as_str() != "=";
        let sub = Expr::Subquery {
            id: self.fresh_id(),
            names,
            plan: Box::new(plan),
            kind: SubqueryKind::Quantified {
                probe: Box::new(Expr::Row { fields: probe, types, type_oid: RECORD_OID, whole: None }),
                cmp: ROW_EQ,
                all: all != negated,
            },
            correlated,
        };
        Ok((if negated { Expr::Not(Box::new(sub)) } else { sub }, Type::Bool))
    }

    /// The subquery on the right of `node` (`IN`, `op ANY`), whose column the left side is
    /// compared with.
    fn bind_compared_column(&self, node: &ir::Expr, q: &ir::Query, ctx: &Ctx) -> SqlResult<Sublink> {
        self.bind_subquery_column(q, ctx, |e| {
            let e = if e.message == "subquery must return only one column" { SqlError::syntax("subquery has too many columns") } else { e };
            super::at_part(e, "operator", node)
        })
    }

    /// Binds a subquery of one column; `misfit` places the error when it has another number.
    fn bind_subquery_column(&self, q: &ir::Query, ctx: &Ctx, misfit: impl FnOnce(SqlError) -> SqlError) -> SqlResult<Sublink> {
        let (bound, correlated, names) = self.bind_nested(q, ctx)?;
        if bound.columns.len() != 1 {
            return Err(misfit(SqlError::syntax(if bound.columns.len() > 1 {
                "subquery must return only one column"
            } else {
                "subquery has too few columns"
            })));
        }
        let column = &bound.columns[0];
        self.collation.set(Collation::of_column(column.collation, &column.ty));
        self.described.set(column.described().without_origin());
        Ok(Sublink { ty: column.ty.clone(), plan: bound.rel, correlated, names })
    }
}

/// A bound one-column subquery.
struct Sublink {
    plan: crate::plan::Rel,
    ty: Type,
    correlated: bool,
    /// See [`Expr::Subquery`].
    names: u64,
}

/// `e` without the casts around it: one of a row to its own type leaves no trace in PostgreSQL.
pub(crate) fn uncast(mut e: &ir::Expr) -> &ir::Expr {
    while let ir::Expr::Cast { expr, .. } = e {
        e = expr;
    }
    e
}

/// A FROM item with a row type.
#[derive(Debug)]
pub(super) struct ItemRow {
    /// Its name.
    item: String,
    /// The type of its row.
    ty: Type,
    /// Its columns, in the order of the type's fields, if it has a list of column aliases.
    aliased: Option<Vec<super::ScopeCol>>,
}

impl ItemRow {
    fn new(item: &str, ty: Type, cols: &[&super::ScopeCol]) -> ItemRow {
        let aliased = cols.iter().any(|c| c.aliased).then(|| cols.iter().map(|c| (*c).clone()).collect());
        ItemRow { item: item.to_owned(), ty, aliased }
    }

    /// Whether a value of type `ty` can be this row as it is: a cast to `record` converts nothing.
    fn has_type(&self, ty: &Type) -> bool {
        *ty == self.ty || *ty == Type::Record
    }
}

/// A field of the record type of a builtin function's result.
fn record_field(name: &str, ty: Type) -> pgmem_types::usertype::Field {
    pgmem_types::usertype::Field { id: 0, name: name.to_owned(), ty, typmod: -1, collation: None, ndims: 0 }
}

/// The columns of the record a builtin set-returning function in the select list returns
/// (`(aclexplode(acl)).grantee`), when it names them.
fn srf_record_columns(e: &Expr) -> Option<Vec<(&'static str, Type)>> {
    let Expr::SrfCall { srf, args, .. } = e else { return None };
    let names = funcs::array::srf_column_names(srf.name)?;
    let (types, ..) = funcs::array::resolve_srf(srf.name, &vec![Type::Unknown; args.len()]).ok()??;
    Some(names.iter().copied().zip(types).collect())
}

/// `(expr).field` on a bound composite expression.
pub fn select_field(e: Expr, t: &Type, field: &str) -> SqlResult<Bound> {
    match t {
        Type::Composite(oid) => {
            let fields = crate::usertypes::composite_fields(*oid);
            let idx = fields.iter().position(|f| f.name == field).ok_or_else(|| {
                let message = if pgmem_types::usertype::is_blessed(*oid) {
                    format!("could not identify column \"{field}\" in record data type")
                } else {
                    format!("column \"{field}\" not found in data type {}", t.name())
                };
                SqlError::new(code::UNDEFINED_COLUMN, message)
            })?;
            let ty = fields[idx].ty.clone();
            Ok((field_of(e, idx), ty))
        }
        Type::Record => {
            if let Expr::Row { types, type_oid, whole: Some(whole), .. } = &e {
                let columns = crate::usertypes::composite_fields(*type_oid);
                let mut named = (0..types.len()).filter(|&i| columns.get(i).is_some_and(|c| c.name == field));
                let i = named.next().ok_or_else(|| SqlError::undefined_column(&format!("{}.{field}", whole.item)))?;
                if named.next().is_some() {
                    return Err(SqlError::new(code::AMBIGUOUS_COLUMN, format!("column reference \"{field}\" is ambiguous")));
                }
                return Ok(record_item(e, i));
            }
            let unknown = || SqlError::new(code::UNDEFINED_COLUMN, format!("could not identify column \"{field}\" in record data type"));
            if let Some(columns) = srf_record_columns(&e) {
                let i = columns.iter().position(|(n, _)| *n == field).ok_or_else(unknown)?;
                return Ok((field_of(e, i), columns[i].1.clone()));
            }
            let Expr::Row { types, .. } = &e else { return Err(unknown()) };
            // The fields of ROW(...) are f1, f2, ...
            let n = field
                .strip_prefix('f')
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..=types.len()).contains(n))
                .ok_or_else(unknown)?;
            Ok(record_item(e, n - 1))
        }
        Type::Domain(_) => select_field(e, &t.base(), field),
        other => Err(SqlError::new(
            code::WRONG_OBJECT_TYPE,
            format!("column notation .{field} applied to type {}, which is not a composite type", other.name()),
        )),
    }
}

/// The value whose fields the item `(expr).*` of a `ROW` or `VALUES` list stands for.
pub(crate) fn field_star(item: &ir::Expr) -> Option<&ir::Expr> {
    match item {
        ir::Expr::Function(f) if f.name.base() == pgmem_parse::FIELD_STAR_MARKER => f.args.first(),
        _ => None,
    }
}

/// The shape of the `ROW(...)` of items with these types, as a blessed record.
fn constructed_row(types: &[Type], parts: &[Described]) -> u32 {
    let field = |(i, (ty, part)): (usize, (&Type, &Described))| pgmem_types::usertype::Field {
        id: 0,
        name: format!("f{}", i + 1),
        ty: ty.clone(),
        typmod: part.found().unwrap_or(-1),
        collation: None,
        ndims: 0,
    };
    pgmem_types::usertype::bless(types.iter().zip(parts).enumerate().map(field).collect())
}

/// Item `i` of the row constructor or whole row `e` of type `record`.
fn record_item(e: Expr, i: usize) -> Bound {
    let ty = match &e {
        Expr::Row { types, .. } if types[i] != Type::Unknown => types[i].clone(),
        _ => Type::Text,
    };
    (field_of(e, i), ty)
}

/// `(expr).*`: one (expression, name, type) per field of a composite expression.
fn expand_fields(b: &Binder, e: Expr, t: &Type) -> SqlResult<Vec<(Expr, String, Type)>> {
    let names: Vec<String> = match t {
        Type::Composite(oid) => crate::usertypes::composite_fields(*oid).into_iter().map(|f| f.name).collect(),
        Type::Record => match &e {
            // By place: two columns of a FROM item can have one name.
            Expr::Row { fields, type_oid, whole: Some(_), .. } => {
                let columns = crate::usertypes::composite_fields(*type_oid);
                let item = |(i, c): (usize, pgmem_types::usertype::Field)| {
                    let (fe, ty) = record_item(e.clone(), i);
                    (fe, c.name, ty)
                };
                return Ok(columns.into_iter().take(fields.len()).enumerate().map(item).collect());
            }
            Expr::Row { fields, .. } => (1..=fields.len()).map(|n| format!("f{n}")).collect(),
            _ => match srf_record_columns(&e) {
                Some(columns) => columns.into_iter().map(|(n, _)| n.to_owned()).collect(),
                None => return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, "record type has not been registered")),
            },
        },
        Type::Domain(_) => return expand_fields(b, e, &t.base()),
        other => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("type {} is not composite", other.name()))),
    };
    names
        .into_iter()
        .map(|n| {
            b.note_attribute(t, &n);
            let (fe, ty) = select_field(e.clone(), t, &n)?;
            Ok((fe, n, ty))
        })
        .collect()
}

/// Field `idx` of `e`, taken directly from a row constructor.
fn field_of(e: Expr, idx: usize) -> Expr {
    match e {
        Expr::Row { mut fields, .. } if idx < fields.len() => fields.swap_remove(idx),
        other => Expr::Field { expr: Box::new(other), idx },
    }
}

/// Whether the operator orders its operands (`=` and `<>` do not depend on a collation).
fn orders(op: &str) -> bool {
    matches!(op, "<" | "<=" | ">" | ">=")
}

/// Whether `from` is `char(n)`, or a domain over it, and `to` another string type: the conversion then drops
/// the padding, which only [`coerce`] does, not the cast of a plan's column.
fn drops_padding(from: &Type, to: &Type) -> bool {
    from.base() == Type::Bpchar && *to != Type::Bpchar && (to.is_string() || *to == Type::CiText)
}

/// `e` of type `t` as [`ROW_EQ`] and [`Expr::IsDistinct`] compare it, or as a key that rows are grouped or
/// sorted by: none of them knows its type, so a `char(n)`, or an array of it, leaves out the trailing spaces
/// that its `=` ignores. The function has a name of its own: under that of the cast to `text`, a window key `c`
/// would be taken for the key of `GROUP BY c::text`.
pub(super) fn unpadded(e: Expr, t: &Type) -> Expr {
    if !crate::cast::is_padded(t) {
        return e;
    }
    let func = crate::plan::Func { name: crate::cast::UNPADDED, f: crate::cast::bpchar_trim_fn, strict: true, immutable: Some(true) };
    Expr::Call { func, args: vec![e] }
}

/// `e` of type `t` as a value that sorts as `t` does in `collation`.
pub(super) fn sort_key(e: Expr, collation: Collation, t: &Type) -> Expr {
    match Linguistic::of(collation, t) {
        Some(order) => order.wrap(e),
        None => unpadded(e, t),
    }
}

/// Wraps a single-column plan in a cast when its column type differs from `to`.
fn cast_plan_column(plan: crate::plan::Rel, from: &Type, to: &Type) -> crate::plan::Rel {
    if from == to {
        return plan;
    }
    let total = is_operand_cast(from, to);
    let immutable = crate::catalog_views::cast_immutable(from, to);
    crate::plan::Rel::Project {
        input: Box::new(plan),
        exprs: vec![Expr::Cast { expr: Box::new(Expr::Col(0)), to: to.clone(), typmod: -1, explicit: true, total, immutable }],
    }
}

/// The error of `x op ANY (y)`, the expression `node`, for a `y` that is no array.
fn not_an_array(node: &ir::Expr) -> SqlError {
    super::at_part(SqlError::new(code::WRONG_OBJECT_TYPE, "op ANY/ALL (array) requires array on right side"), "operator", node)
}

/// Fails when `spec` refers to a window that is not among `named`.
pub(super) fn check_window_base(spec: &ir::WindowSpec, named: &[ir::NamedWindow]) -> SqlResult<()> {
    match &spec.base {
        Some(base) if !named.iter().any(|w| &w.name == base) => {
            let e = SqlError::new(code::UNDEFINED_OBJECT, format!("window \"{base}\" does not exist"));
            Err(super::at_part(e, "window", spec))
        }
        _ => Ok(()),
    }
}

/// The window definition that the frame of `spec` is written in: its own, or the one it refers to.
fn frame_owner<'s>(spec: &'s ir::WindowSpec, named: &'s [ir::NamedWindow]) -> &'s ir::WindowSpec {
    let mut owner = spec;
    while owner.frame.is_none()
        && let Some(parent) = owner.base.as_ref().and_then(|base| named.iter().find(|w| &w.name == base))
    {
        owner = &parent.spec;
    }
    owner
}

/// The parts of an OVER spec, where the query has them: `field_reads` knows a field by its address.
struct WindowParts<'s> {
    partition_by: &'s [ir::Expr],
    order_by: &'s [ir::OrderByExpr],
    frame: Option<&'s ir::WindowFrame>,
}

/// Merges a named window into an OVER spec (`OVER (w ORDER BY x)`).
fn resolve_window_spec<'s>(spec: &'s ir::WindowSpec, named: &'s [ir::NamedWindow]) -> SqlResult<WindowParts<'s>> {
    let own = WindowParts { partition_by: &spec.partition_by, order_by: &spec.order_by, frame: spec.frame.as_ref() };
    let Some(base) = &spec.base else { return Ok(own) };
    check_window_base(spec, named)?;
    let Some(parent) = named.iter().find(|w| &w.name == base) else { return Ok(own) };
    let parent = resolve_window_spec(&parent.spec, named)?;
    Ok(WindowParts {
        partition_by: if own.partition_by.is_empty() { parent.partition_by } else { own.partition_by },
        order_by: if own.order_by.is_empty() { parent.order_by } else { own.order_by },
        frame: own.frame.or(parent.frame),
    })
}

/// Assigns a bound aggregate call to its query level (see [`agg_home`]).
fn place_agg(call: AggCall, ctx: &Ctx, f: &ir::FunctionCall) -> SqlResult<Bound> {
    let ty = call.ty.clone();
    let up = agg_home(super::sublink::agg_level(&call), ctx, "aggregate functions", f)?;
    if up == 0 {
        return Ok((Expr::AggCall(Box::new(call)), ty));
    }
    let mut call = super::sublink::rebase_agg(call, up)?;
    call.levels_up = up;
    ctx.levels[ctx.levels.len() - 1 - up].sublink_aggs.set(true);
    Ok((Expr::AggCall(Box::new(call)), ty))
}

/// How many levels out the aggregate or GROUPING() call `f`, whose arguments all reference the
/// level `up` levels out, belongs (Postgres' `check_agglevels_and_constraints`): the current
/// one, or that enclosing one, where the clause the subquery sits in must allow aggregates.
/// `what` names the kind of call.
fn agg_home(up: usize, ctx: &Ctx, what: &str, f: &ir::FunctionCall) -> SqlResult<usize> {
    let n = ctx.levels.len();
    let misuse = |clause: Clause| {
        if matches!(clause, Clause::Other | Clause::AggArg) {
            // Inside another aggregate (or in an unnamed context).
            SqlError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested")
        } else {
            // Postgres points at the call, where the clause it is not allowed in is the
            // one the message names.
            let call = super::call_ref(f).unwrap_or_else(|| ErrorRef::Function(f.written_name().to_string()));
            agg_misuse(clause, what).about(ErrorRef::InClause(clause.name(), Box::new(call)))
        }
    };
    if up == 0 || up >= n {
        return if ctx.clause.agg_allowed() { Ok(0) } else { Err(misuse(ctx.clause)) };
    }
    match ctx.levels[n - 1 - up].sublink_clause.get() {
        Some(c) if c.agg_allowed() => Ok(up),
        Some(c) => Err(misuse(c)),
        // A function in FROM referencing an earlier FROM item: that query level's own clause.
        None if up == 1 && ctx.clause == Clause::FromFunction => Err(misuse(ctx.clause)),
        None => Err(SqlError::new(code::GROUPING_ERROR, format!("{what} are not allowed in FROM clause of their own query level"))),
    }
}

pub fn contains_agg(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if matches!(x, Expr::AggCall(_)) {
            found = true;
        }
    });
    found
}

pub fn contains_window(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if matches!(x, Expr::WindowCall(_)) {
            found = true;
        }
    });
    found
}

/// Folds constant function calls whose arguments are all constants (immutable builtins only;
/// volatile ones like `random()` and `now()` take no arguments and are never folded here).
fn fold(e: Expr) -> Expr {
    e
}

/// Flattens nested AND/OR lists.
fn flatten(e: Expr) -> Expr {
    match e {
        Expr::And(items) => Expr::And(items.into_iter().flat_map(|i| if let Expr::And(inner) = i { inner } else { vec![i] }).collect()),
        Expr::Or(items) => Expr::Or(items.into_iter().flat_map(|i| if let Expr::Or(inner) = i { inner } else { vec![i] }).collect()),
        other => other,
    }
}

/// The name of a user function call's [`crate::plan::Func`]: its first argument is the function's OID.
pub(crate) const USER_FUNCTION: &str = "user function";

/// The arguments of a function call without the parameters declared as `void`, which Postgres
/// ignores there: JDBC sends one for each OUT parameter of a call.
pub(super) fn without_void_params(mut bound: Vec<Bound>) -> Vec<Bound> {
    bound.retain(|(e, t)| !(matches!(e, Expr::Param(_)) && *t == Type::Void));
    bound
}

/// The set-returning functions usable in the select list: (output column types, argument
/// types, implementation).
fn select_list_srf(name: &str, types: &[Type]) -> SqlResult<Option<funcs::array::SrfResolution>> {
    if let Some(r) = funcs::array::resolve_srf(name, types)? {
        return Ok(Some(r));
    }
    if let Some((cols, f)) = funcs::json::resolve_srf(name, types) {
        return Ok(Some((cols.into_iter().map(|(_, t)| t).collect(), vec![funcs::json::srf_arg_type(name)], f)));
    }
    if let Some((cols, targets, f)) = funcs::json::resolve_path_srf(name, types) {
        return Ok(Some((cols.into_iter().map(|(_, t)| t).collect(), targets, f)));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_lowering_aggregate_list_names_binder_aggregates() {
        for name in pgmem_ir::AGGREGATE_FUNCTIONS {
            assert!(super::aggregate_kind(name).is_some(), "{name} is listed as an aggregate but the binder has no such aggregate");
        }
    }
}
