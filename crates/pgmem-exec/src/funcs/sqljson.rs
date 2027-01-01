//! SQL/JSON query functions (`JSON_VALUE`, `JSON_QUERY`, `JSON_EXISTS`, `JSON_TABLE`), bound
//! from the internal calls `pgmem_parse` rewrites them into. Their argument layout:
//!
//! - `__pgmem_json_value(ctx, path, vars, NULL::T, empty_code, error_code, T's oid, T's modifier)`
//! - `__pgmem_json_query(ctx, path, vars, NULL::T, wrapper, omit_quotes, empty_code, error_code, T's oid,
//!   T's modifier)`
//! - `__pgmem_json_exists(ctx, path, vars, NULL::T, error_code, T's oid, T's modifier)`
//!
//! Behaviour codes are `pgmem_parse::sqljson`'s. The parser writes a DEFAULT after each code; the binder converts
//! them to `T`, or marks them ([`json_default`]), and moves them to [`Expr::JsonDefaults`] ([`take_defaults`]).
//! When `T` is a domain, the call checks its result, under ON ERROR.

use super::{Resolved, lenient, resolved};
use crate::bind::{Binder, coerce_assignment};
use crate::eval::EvalCtx;
use crate::plan::{Expr, Row};
use crate::rowtype_deps::domain_has_constraints;
use crate::usertypes::composite_fields;
use pgmem_catalog::Catalog;
use pgmem_types::jsonpath::Item;
use pgmem_types::jsonval::J;
use pgmem_types::{Jsonb, SqlError, SqlResult, Type, Value, code};

const ON_EMPTY_CLAUSE: &str = "ON EMPTY";
const ON_ERROR_CLAUSE: &str = "ON ERROR";

/// Not a function PostgreSQL has: it isn't immutable, so the marked expression is not folded.
const JSON_DEFAULT: &str = "__pgmem_json_default";

const ON_NULL: i64 = 0;
const ON_ERROR_RAISE: i64 = 1;
const ON_DEFAULT: i64 = 2;
const ON_EMPTY_ARRAY: i64 = 3;
const ON_EMPTY_OBJECT: i64 = 4;
const ON_TRUE: i64 = 5;
const ON_FALSE: i64 = 6;
const ON_UNKNOWN: i64 = 7;

/// The context item type: json and character input are read as jsonb.
fn context_type(t: &Type) -> Type {
    match t {
        Type::Jsonb => Type::Jsonb,
        _ => Type::Jsonb,
    }
}

pub fn resolve(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    let n = args.len();
    match name {
        "__pgmem_json_value" if n == 8 => {
            let t = args[3].clone();
            resolved(
                lenient("json_value", json_value),
                vec![context_type(&args[0]), Type::JsonPath, Type::Jsonb, t.clone(), Type::Int4, Type::Int4, Type::Oid, Type::Int4],
                t,
            )
        }
        "__pgmem_json_query" if n == 10 => {
            let t = args[3].clone();
            resolved(
                lenient("json_query", json_query),
                vec![
                    context_type(&args[0]),
                    Type::JsonPath,
                    Type::Jsonb,
                    t.clone(),
                    Type::Int4,
                    Type::Bool,
                    Type::Int4,
                    Type::Int4,
                    Type::Oid,
                    Type::Int4,
                ],
                t,
            )
        }
        "__pgmem_json_exists" if n == 7 => {
            let t = args[3].clone();
            resolved(
                lenient("json_exists", json_exists),
                vec![context_type(&args[0]), Type::JsonPath, Type::Jsonb, t.clone(), Type::Int4, Type::Oid, Type::Int4],
                t,
            )
        }
        _ => Ok(None),
    }
}

/// The argument types and the result type of a `JSON_VALUE` or `JSON_QUERY` as the parser writes it, with a `DEFAULT`
/// after each code, which is what a stored expression holds ([`resolve`] has the layout the binder makes of it). An
/// untyped `DEFAULT` is of the `RETURNING` type. Any other keeps its type: the binder reads a `jsonb` one as JSON, and
/// a boolean one has rules of its own, which a cast would skip.
pub fn written_signature(name: &str, args: &[Type]) -> Option<(Vec<Type>, Type)> {
    let clauses = match (name, args.len()) {
        ("__pgmem_json_value", 8) => 4,
        ("__pgmem_json_query", 10) => 6,
        _ => return None,
    };
    let returning = &args[3];
    let default = |t: &Type| if *t == Type::Unknown { returning.clone() } else { t.clone() };
    let mut types = vec![context_type(&args[0]), Type::JsonPath, Type::Jsonb, returning.clone()];
    if clauses == 6 {
        types.extend([Type::Int4, Type::Bool]);
    }
    for clause in args[clauses..].chunks(2) {
        types.extend([Type::Int4, default(&clause[1])]);
    }
    Some((types, returning.clone()))
}

/// Takes the `DEFAULT` expressions, which follow the codes of ON EMPTY and ON ERROR, off the arguments the parser wrote:
/// what [`Expr::JsonDefaults`] holds once converted, or None when neither clause has one.
pub fn take_defaults(args: &mut Vec<(Expr, Type)>) -> Option<[(Expr, Type); 2]> {
    let on_error = args.len().checked_sub(1)?;
    let mut take = |at: usize| {
        let default = args.remove(at);
        let used = matches!(args.get(at - 1), Some((Expr::Const(code), _)) if code_of(code) == ON_DEFAULT);
        used.then_some(default)
    };
    let error = take(on_error);
    let empty = take(on_error.checked_sub(2)?);
    (empty.is_some() || error.is_some()).then(|| [empty, error].map(|d| d.unwrap_or_else(|| (Expr::null(), Type::Unknown))))
}

/// Marks a `DEFAULT` expression of type `jsonb`: [`Behavior::apply`] reads its value into the `RETURNING` type
/// (`coerce_at_runtime`).
pub fn json_default(expr: Expr) -> Expr {
    Expr::Call { func: lenient(JSON_DEFAULT, |a, _| Ok(a[0].clone())), args: vec![expr] }
}

fn is_json_default(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { func, .. } if func.name == JSON_DEFAULT)
}

/// The `DEFAULT` expressions of [`Expr::JsonDefaults`], or the pairs of a `JSON_TABLE`'s columns, with
/// the domains they are cast to marked: a value that does not fit one is the clause's error (`ExecInitJsonExpr`
/// compiles a DEFAULT with the call's `escontext`). An error in a function that a DEFAULT calls stays that
/// function's.
pub fn mark_domains(defaults: Vec<Expr>) -> SqlResult<Vec<Expr>> {
    let mark = |(default, clause): (Expr, &'static str)| {
        default.transform(&mut |e| {
            Ok(match e {
                Expr::CoerceToDomain(mut d) => {
                    d.json_default.get_or_insert(clause);
                    Expr::CoerceToDomain(d)
                }
                e => e,
            })
        })
    };
    defaults.into_iter().zip([ON_EMPTY_CLAUSE, ON_ERROR_CLAUSE].into_iter().cycle()).map(mark).collect()
}

/// The error for what `clause` gives (`what`) when it does not fit a domain, which `e` says.
pub fn unfit(clause: &str, what: &str, e: SqlError) -> SqlError {
    SqlError::datatype_mismatch(format!("could not coerce {clause} expression ({what}) to the RETURNING type")).with_detail(e.message)
}

/// The `RETURNING` type and its modifier.
struct Target {
    ty: Type,
    typmod: i32,
}

impl Target {
    /// From the last two arguments of a call.
    fn of(oid: &Value, typmod: &Value) -> Target {
        let ty = match oid {
            Value::Oid(o) => Type::from_oid(*o).unwrap_or(Type::Text),
            _ => Type::Text,
        };
        let typmod = if let Value::Int4(m) = typmod { *m } else { -1 };
        Target { ty, typmod }
    }

    /// `json_populate_type`: `json` read into the type. OMIT QUOTES makes any JSON a string, its text, for the type's
    /// input function. Without it an array fills an array and an object a composite value; a scalar type reads the
    /// JSON's text, quotes included.
    fn populate(&self, json: &J, omit_quotes: bool) -> SqlResult<Value> {
        let text = || Ok::<_, SqlError>(Jsonb::from_value(json.clone())?.to_string());
        let text = match (json, omit_quotes) {
            (J::String(s), true) => s.clone(),
            (_, true) => text()?,
            (_, false) => match (self.ty.base(), json) {
                (Type::Jsonb, _) => return Ok(Value::Jsonb(Jsonb::from_value(json.clone())?)),
                (base @ Type::Array(_), J::Array(_)) | (base @ Type::Composite(_), J::Object(_)) => {
                    return super::json::json_to_field(json, &base, self.base_typmod(), None, None, None);
                }
                (Type::Array(_), _) => return Err(SqlError::new(code::INVALID_TEXT_REPRESENTATION, "expected JSON array")),
                (Type::Composite(_), _) => {
                    let what = if matches!(json, J::Array(_)) { "an array" } else { "a scalar" };
                    return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("cannot call populate_composite on {what}")));
                }
                _ => text()?,
            },
        };
        pgmem_types::typmod::input(&text, &self.ty, self.typmod)
    }

    /// The modifier of the base type: a domain's own when the call has none.
    fn base_typmod(&self) -> i32 {
        match self.ty {
            Type::Domain(oid) if self.typmod < 0 => pgmem_types::usertype::domain_base(oid).map_or(-1, |(_, own)| own),
            _ => self.typmod,
        }
    }

    /// A string goes through the type's input function, which gets the modifier; what does not fit is an error.
    fn coerce(&self, v: Value) -> SqlResult<Value> {
        match v {
            Value::Text(s) => pgmem_types::typmod::input(&s, &self.ty, self.typmod),
            v => crate::cast::cast_value_ctx(v, &self.ty, self.typmod, false),
        }
    }

    /// Whether `JSON_VALUE` gives a boolean as `true`, not as `boolout` does (`t`): for json and jsonb, and for
    /// a domain with constraints, whose value PostgreSQL reads from the JSON (`use_json_coercion`).
    fn takes_json(&self, ctx: &EvalCtx) -> bool {
        self.reads_json() || domain_has_constraints(ctx.txn.catalog(), &self.ty)
    }

    fn reads_json(&self) -> bool {
        matches!(self.ty.base(), Type::Json | Type::Jsonb)
    }

    /// The constraint that `v` violates, of the type's domain or of one inside it ([`violation`]).
    fn violation(&self, v: &Value, ctx: &EvalCtx) -> SqlResult<Option<SqlError>> {
        checked_violation(&self.ty, v, ctx)
    }

    /// The result `v` of a call: what does not fit the type goes to ON ERROR.
    fn finish(&self, v: SqlResult<Value>, on_error: &Behavior, ctx: &EvalCtx) -> SqlResult<Value> {
        let v = match v {
            Ok(v) => v,
            Err(e) if super::json::is_uncaught(&e) => return Err(e),
            Err(e) => return on_error.apply(self, e, ctx),
        };
        match self.violation(&v, ctx)? {
            Some(e) => on_error.apply(self, e, ctx),
            None => Ok(v),
        }
    }
}

/// Whether `ty` is a domain with constraints or holds values of one: as an array's element or a composite type's attribute.
fn has_checked_domain(catalog: &Catalog, ty: &Type) -> bool {
    match ty {
        Type::Domain(_) => domain_has_constraints(catalog, ty) || has_checked_domain(catalog, &ty.base()),
        Type::Array(elem) => has_checked_domain(catalog, elem),
        Type::Composite(oid) => composite_fields(*oid).iter().any(|f| has_checked_domain(catalog, &f.ty)),
        _ => false,
    }
}

/// [`violation`], for a type that may hold no domain with constraints.
pub(super) fn checked_violation(ty: &Type, v: &Value, ctx: &EvalCtx) -> SqlResult<Option<SqlError>> {
    if has_checked_domain(ctx.txn.catalog(), ty) { violation(ty, v, ctx) } else { Ok(None) }
}

/// The constraint of the domain `ty`, or of a domain it is over, that `v` violates; the parts of `v` are not checked.
pub(super) fn domain_violation(ty: &Type, v: &Value, ctx: &EvalCtx) -> SqlResult<Option<SqlError>> {
    let catalog = ctx.txn.catalog();
    if !domain_has_constraints(catalog, ty) {
        return Ok(None);
    }
    let checked = coerce_assignment(&Binder::new(catalog, &[]), Expr::Const(v.clone()), &ty.base(), ty, -1, "")?;
    match crate::eval::eval(&checked, &[], ctx) {
        Ok(_) => Ok(None),
        Err(e) if matches!(e.code, code::CHECK_VIOLATION | code::NOT_NULL_VIOLATION) => Ok(Some(e)),
        Err(e) => Err(e),
    }
}

/// The first constraint of a domain in `ty` that the value `v` violates, the parts of a value before the value, as
/// `populate_domain` and `domain_in` find it. An error a CHECK expression itself raises is `Err`: ON ERROR does not
/// catch it.
fn violation(ty: &Type, v: &Value, ctx: &EvalCtx) -> SqlResult<Option<SqlError>> {
    let catalog = ctx.txn.catalog();
    match (ty, v) {
        (_, Value::ArrayElement(v)) => violation(ty, v, ctx),
        (Type::Domain(_), _) => {
            if let Some(e) = violation(&ty.base(), v, ctx)? {
                return Ok(Some(e));
            }
            domain_violation(ty, v, ctx)
        }
        (Type::Array(elem), Value::Array(items) | Value::BoundedArray(_, items)) if has_checked_domain(catalog, elem) => {
            // Inner dimensions are nested arrays of the same type.
            let part = |v| violation(if matches!(v, &Value::Array(_)) { ty } else { elem }, v, ctx).transpose();
            items.iter().find_map(part).transpose()
        }
        (Type::Composite(oid), Value::Record(_, values)) => {
            composite_fields(*oid).iter().zip(values).find_map(|(f, v)| violation(&f.ty, v, ctx).transpose()).transpose()
        }
        _ => Ok(None),
    }
}

fn code_of(v: &Value) -> i64 {
    v.as_i64().unwrap_or(ON_NULL)
}

/// An ON EMPTY / ON ERROR clause.
struct Behavior<'a> {
    clause: &'static str,
    code: i64,
    default: Option<DefaultExpr<'a>>,
    /// Whether a `jsonb` DEFAULT is read as with OMIT QUOTES.
    omit_quotes: bool,
    /// ERROR ON ERROR: what the clause gives raises its own error when it does not fit the type.
    raises: bool,
}

/// A DEFAULT expression and the row it is evaluated for.
#[derive(Clone, Copy)]
struct DefaultExpr<'a> {
    expr: &'a Expr,
    row: &'a [Value],
}

impl Behavior<'_> {
    /// The value it yields, or the error to raise.
    fn apply(&self, target: &Target, err: SqlError, ctx: &EvalCtx) -> SqlResult<Value> {
        let (name, v) = match self.code {
            ON_ERROR_RAISE => return Err(err),
            ON_DEFAULT => {
                let Some(DefaultExpr { expr, row }) = self.default else { return Err(SqlError::internal("DEFAULT without an expression")) };
                let v = match crate::eval::eval(expr, row, ctx)?.unbounded() {
                    Value::Jsonb(j) if is_json_default(expr) => {
                        let fit = |e| if super::json::is_uncaught(&e) { e } else { self.unfit("DEFAULT", e) };
                        target.populate(j.as_value(), self.omit_quotes).map_err(fit)?
                    }
                    v => v,
                };
                ("DEFAULT", v)
            }
            ON_EMPTY_ARRAY => ("EMPTY ARRAY", target.coerce(Value::Jsonb(Jsonb::from_value(J::Array(vec![]))?))?),
            ON_EMPTY_OBJECT => {
                ("EMPTY OBJECT", target.coerce(Value::Jsonb(Jsonb::from_value(J::Object(pgmem_types::jsonval::Map::new()))?))?)
            }
            ON_TRUE => ("TRUE", target.coerce(Value::Bool(true))?),
            ON_FALSE => ("FALSE", target.coerce(Value::Bool(false))?),
            ON_UNKNOWN => ("UNKNOWN", Value::Null),
            _ => ("NULL", Value::Null),
        };
        // `ExecEvalJsonCoercionFinish`.
        match target.violation(&v, ctx)? {
            Some(e) => Err(self.unfit(name, e)),
            None => Ok(v),
        }
    }

    /// The error for what the clause gives (`what`) when it does not fit the type, which `e` says.
    fn unfit(&self, what: &str, e: SqlError) -> SqlError {
        if self.raises { e } else { unfit(self.clause, what, e) }
    }
}

fn no_item() -> SqlError {
    SqlError::new("22035", "no SQL/JSON item found for specified path")
}

/// Evaluates the path; the inner error is one `ON ERROR` handles.
fn items(ctx: &Value, path: &Value, vars: &Value) -> SqlResult<SqlResult<Vec<Item>>> {
    super::json::path_items(ctx, path, (!vars.is_null()).then_some(vars), true)
}

/// The call of `name` ([`Expr::JsonDefaults`]) with its `DEFAULT` expressions, for `row`.
pub fn with_defaults(name: &str, args: &[Value], defaults: &[Expr], row: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let default = |i: usize| defaults.get(i).map(|expr| DefaultExpr { expr, row });
    let defaults = [default(0), default(1)];
    match name {
        "json_value" => value(args, defaults, ctx),
        "json_query" => query(args, defaults, ctx),
        _ => Err(SqlError::internal(format!("{name} takes no DEFAULT"))),
    }
}

fn json_value(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    value(a, [None, None], ctx)
}

fn json_query(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    query(a, [None, None], ctx)
}

fn value(a: &[Value], [empty, error]: [Option<DefaultExpr>; 2], ctx: &EvalCtx) -> SqlResult<Value> {
    let target = Target::of(&a[6], &a[7]);
    let raises = code_of(&a[5]) == ON_ERROR_RAISE;
    let on_empty = Behavior { clause: ON_EMPTY_CLAUSE, code: code_of(&a[4]), default: empty, omit_quotes: true, raises };
    let on_error = Behavior { clause: ON_ERROR_CLAUSE, code: code_of(&a[5]), default: error, omit_quotes: true, raises };
    if a[0].is_null() || a[1].is_null() {
        return target.finish(Ok(Value::Null), &on_error, ctx);
    }
    let found = match items(&a[0], &a[1], &a[2])? {
        Ok(v) => v,
        Err(e) => return on_error.apply(&target, e, ctx),
    };
    let item = match found.as_slice() {
        [] => return on_empty.apply(&target, no_item(), ctx),
        [one] => one.clone(),
        _ => {
            return on_error.apply(&target, SqlError::new("22034", "JSON path expression in JSON_VALUE must return single item"), ctx);
        }
    };
    let item = match item {
        Item::Json(v) => v,
        // The text of its type, but in JSON the one jsonpath gives it.
        Item::Datetime(d) if !target.reads_json() => J::String(pgmem_types::text::encode(&d.value, &d.value.natural_type())?),
        datetime => datetime.into_json(),
    };
    let text = match item {
        J::Null => return target.finish(Ok(Value::Null), &on_error, ctx),
        // json and jsonb take the item as JSON (`jsonb_out`).
        J::String(_) if target.reads_json() => item.to_string(),
        J::String(s) => s,
        J::Bool(b) if !target.takes_json(ctx) => (if b { "t" } else { "f" }).to_owned(),
        J::Array(_) | J::Object(_) => {
            return on_error.apply(
                &target,
                SqlError::new("2203F", "JSON path expression in JSON_VALUE must return single scalar item"),
                ctx,
            );
        }
        other => other.to_string(),
    };
    target.finish(target.coerce(Value::Text(text)), &on_error, ctx)
}

fn query(a: &[Value], [empty, error]: [Option<DefaultExpr>; 2], ctx: &EvalCtx) -> SqlResult<Value> {
    let target = Target::of(&a[8], &a[9]);
    let (wrapper, omit_quotes) = (code_of(&a[4]), a[5].as_bool() == Some(true));
    let raises = code_of(&a[7]) == ON_ERROR_RAISE;
    let on_empty = Behavior { clause: ON_EMPTY_CLAUSE, code: code_of(&a[6]), default: empty, omit_quotes, raises };
    let on_error = Behavior { clause: ON_ERROR_CLAUSE, code: code_of(&a[7]), default: error, omit_quotes, raises };
    if a[0].is_null() || a[1].is_null() {
        return target.finish(Ok(Value::Null), &on_error, ctx);
    }
    let found = match items(&a[0], &a[1], &a[2])? {
        Ok(v) => v,
        Err(e) => return on_error.apply(&target, e, ctx),
    };
    let found: Vec<J> = found.into_iter().map(Item::into_json).collect();
    if found.is_empty() {
        return on_empty.apply(&target, no_item(), ctx);
    }
    // Conditional wrapping leaves a single array or object alone.
    let wrap = match wrapper {
        1 => true,
        2 => !(found.len() == 1 && matches!(found[0], J::Array(_) | J::Object(_))),
        _ => false,
    };
    let result = if wrap {
        J::Array(found)
    } else if found.len() == 1 {
        found.into_iter().next().unwrap_or(J::Null)
    } else {
        return on_error.apply(
            &target,
            SqlError::new("22034", "JSON path expression in JSON_QUERY must return single item when no wrapper is requested")
                .with_hint("Use the WITH WRAPPER clause to wrap SQL/JSON items into an array."),
            ctx,
        );
    };
    target.finish(target.populate(&result, omit_quotes), &on_error, ctx)
}

fn json_exists(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let target = Target::of(&a[5], &a[6]);
    let code = match code_of(&a[4]) {
        code @ (ON_ERROR_RAISE | ON_TRUE | ON_UNKNOWN) => code,
        _ => ON_FALSE,
    };
    let on_error = Behavior { clause: ON_ERROR_CLAUSE, code, default: None, omit_quotes: false, raises: false };
    if a[0].is_null() || a[1].is_null() {
        return target.finish(Ok(Value::Null), &on_error, ctx);
    }
    match items(&a[0], &a[1], &a[2])? {
        Ok(found) => target.finish(target.coerce(Value::Bool(!found.is_empty())), &on_error, ctx),
        Err(e) => on_error.apply(&target, e, ctx),
    }
}

// ---------------------------------------------------------------------------------------------
// JSON_TABLE
// ---------------------------------------------------------------------------------------------

/// `__pgmem_json_table(ctx, path, vars, spec, error_code)` with a column definition list:
/// rows of the row path's items; each column extracted by its own path (JSON_VALUE rules for
/// scalar columns, JSON_QUERY rules for json/jsonb ones, EXISTS columns, ordinality), NESTED
/// paths producing a row per nested item.
pub fn json_table(a: &[Value], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    json_table_with_defaults(a, &[], ctx)
}

/// [`json_table`] with the `DEFAULT` expressions of its columns ([`crate::plan::Rel::FuncScan`]): a pair, ON EMPTY's
/// and ON ERROR's, for each column that has one.
pub fn json_table_with_defaults(a: &[Value], defaults: &[Expr], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    if a[0].is_null() {
        return Ok(Vec::new());
    }
    let Value::Record(desc, _) = &a[5] else { return Err(SqlError::internal("JSON_TABLE without a descriptor")) };
    let fields = pgmem_types::usertype::lookup(*desc).map(|t| t.fields().to_vec()).unwrap_or_default();
    let spec: J =
        pgmem_types::json::parse_json(a[3].as_str().unwrap_or("[]")).map_err(|e| SqlError::internal(format!("JSON_TABLE spec: {e}")))?;
    let error_code = code_of(&a[4]);
    let vars = (!a[2].is_null()).then_some(&a[2]);
    let rows: Vec<J> = match super::json::path_items(&a[0], &a[1], vars, true)? {
        Ok(found) => found.into_iter().map(Item::into_json).collect(),
        Err(e) if error_code == ON_ERROR_RAISE => return Err(e),
        Err(_) => Vec::new(),
    };
    let J::Array(cols) = spec else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for (i, item) in rows.into_iter().enumerate() {
        table_rows(&mut vec![Level::new(item, &cols, 0, i + 1)?], &fields, defaults, &mut out, ctx)?;
    }
    Ok(out)
}

/// An item of the row path or of a NESTED path, with the columns that read it.
struct Level<'a> {
    item: Value,
    cols: &'a [J],
    /// The position of the first of `cols` among all columns.
    start: usize,
    ord: usize,
    /// By position in `cols`, the values that every row of the item shares.
    shared: Vec<Option<Value>>,
}

impl<'a> Level<'a> {
    fn new(item: J, cols: &'a [J], start: usize, ord: usize) -> SqlResult<Level<'a>> {
        Ok(Level { item: Value::Jsonb(Jsonb::from_value(item)?), cols, start, ord, shared: vec![None; cols.len()] })
    }

    /// Sets the values of its own columns in `row`. A `DEFAULT` is evaluated for each row (`JsonTableGetValue`).
    fn fill(&mut self, row: &mut Row, fields: &[pgmem_types::usertype::Field], defaults: &[Expr], ctx: &EvalCtx) -> SqlResult<()> {
        let mut pos = self.start;
        for (col, shared) in self.cols.iter().zip(&mut self.shared) {
            let kind = col.get("k").and_then(J::as_str).unwrap_or("value");
            if kind == "nested" {
                pos += count_fields(nested_columns(col));
                continue;
            }
            row[pos] = match (&*shared, kind) {
                (Some(v), _) => v.clone(),
                (None, "ord") => Value::Int4(i32::try_from(self.ord).unwrap_or(i32::MAX)),
                (None, _) => {
                    let pair = default_pair(col, defaults);
                    let v = column_value(&self.item, col, kind, &fields[pos], pair, ctx)?;
                    if pair.iter().all(|e| matches!(e, Expr::Const(_))) {
                        *shared = Some(v.clone());
                    }
                    v
                }
            };
            pos += 1;
        }
        Ok(())
    }
}

/// Appends the rows of the innermost of `levels`: one for each row of its NESTED paths, which are unioned (a row
/// fills the columns of one of them), or a single one when they have none. As in PostgreSQL, the
/// columns of the outer levels are read first, wherever they are written.
fn table_rows(
    levels: &mut Vec<Level>,
    fields: &[pgmem_types::usertype::Field],
    defaults: &[Expr],
    out: &mut Vec<Row>,
    ctx: &EvalCtx,
) -> SqlResult<()> {
    let Some(Level { cols, start, .. }) = levels.last() else { return Ok(()) };
    let (cols, mut pos) = (*cols, *start);
    let before = out.len();
    for col in cols {
        if col.get("k").and_then(J::as_str) != Some("nested") {
            pos += 1;
            continue;
        }
        let inner = nested_columns(col);
        let path = Value::Text(col.get("p").and_then(J::as_str).unwrap_or("$").to_owned());
        let items = match levels.last() {
            Some(level) => super::json::run_path(&level.item, &path, None, true, true)?.unwrap_or_default(),
            None => Vec::new(),
        };
        for (i, item) in items.into_iter().enumerate() {
            levels.push(Level::new(item, inner, pos, i + 1)?);
            table_rows(levels, fields, defaults, out, ctx)?;
            levels.pop();
        }
        pos += count_fields(inner);
    }
    if out.len() == before {
        let mut row: Row = vec![Value::Null; fields.len()];
        for level in levels {
            level.fill(&mut row, fields, defaults, ctx)?;
        }
        out.push(row);
    }
    Ok(())
}

/// The columns of a NESTED path.
fn nested_columns(col: &J) -> &[J] {
    col.get("c").and_then(J::as_array).map_or(&[], Vec::as_slice)
}

/// The `DEFAULT` expressions of `col`, ON EMPTY's and ON ERROR's; none when it has no `DEFAULT`.
fn default_pair<'a>(col: &J, defaults: &'a [Expr]) -> &'a [Expr] {
    let pair = col.get("d").and_then(J::as_i64).and_then(|d| usize::try_from(d).ok());
    pair.and_then(|d| defaults.chunks(2).nth(d)).unwrap_or(&[])
}

fn count_fields(cols: &[J]) -> usize {
    cols.iter()
        .map(|c| match c.get("k").and_then(J::as_str) {
            Some("nested") => count_fields(nested_columns(c)),
            _ => 1,
        })
        .sum()
}

fn column_value(item: &Value, col: &J, kind: &str, field: &pgmem_types::usertype::Field, pair: &[Expr], ctx: &EvalCtx) -> SqlResult<Value> {
    // `isCompositeType`: an array, a composite value and a domain over JSON are read as with FORMAT JSON.
    let composite = matches!(field.ty.base(), Type::Array(_) | Type::Composite(_) | Type::Json | Type::Jsonb);
    let kind = if kind == "value" && composite { "query" } else { kind };
    let path = col.get("p").and_then(J::as_str).unwrap_or("$");
    let doc = item.clone();
    let pathv = Value::Text(path.to_owned());
    let code = |k: &str, default: i64| col.get(k).and_then(J::as_i64).unwrap_or(default);
    let oid = Value::Oid(field.ty.oid());
    let typmod = Value::Int4(field.typmod);
    let default = |i: usize| pair.get(i).map(|expr| DefaultExpr { expr, row: &[] });
    let defaults = [default(0), default(1)];
    match kind {
        "exists" => json_exists(
            &[doc, pathv, Value::Null, Value::Null, Value::Int4(i32::try_from(code("r", ON_FALSE)).unwrap_or(0)), oid, typmod],
            ctx,
        ),
        "query" => query(
            &[
                doc,
                pathv,
                Value::Null,
                Value::Null,
                Value::Int4(i32::try_from(code("w", 0)).unwrap_or(0)),
                Value::Bool(col.get("q").and_then(J::as_bool) == Some(true)),
                Value::Int4(i32::try_from(code("e", ON_NULL)).unwrap_or(0)),
                Value::Int4(i32::try_from(code("r", ON_NULL)).unwrap_or(0)),
                oid,
                typmod,
            ],
            defaults,
            ctx,
        ),
        _ => value(
            &[
                doc,
                pathv,
                Value::Null,
                Value::Null,
                Value::Int4(i32::try_from(code("e", ON_NULL)).unwrap_or(0)),
                Value::Int4(i32::try_from(code("r", ON_NULL)).unwrap_or(0)),
                oid,
                typmod,
            ],
            defaults,
            ctx,
        ),
    }
}
