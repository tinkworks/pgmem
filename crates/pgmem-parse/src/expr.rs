//! Expression lowering.

use crate::query::{lower_order_by_expr, lower_query, lower_window_spec};
use crate::{ident, note_ref, object_name, unsupported};
use pgmem_ir::{AnyAllRight, CallForm, Expr, FunctionCall, Literal, OperatorName, Subscript, TypeName, UnaryOp};
use pgmem_types::datetime::IntervalRange;
use pgmem_types::{ErrorRef, SqlError, SqlResult};
use sqlparser::ast as sq;
use sqlparser::ast::Spanned;

fn b(e: Expr) -> Box<Expr> {
    Box::new(e)
}

/// `t.*` as a value: the whole row of `t`.
pub(crate) fn whole_row(name: &sq::ObjectName) -> SqlResult<Expr> {
    let mut parts = object_name(name)?.0;
    parts.push("*".into());
    if let Some(at) = crate::name_start(name) {
        crate::note_column(&parts, at);
    }
    Ok(Expr::Column(parts))
}

pub(crate) fn lower_expr(e: sq::Expr) -> SqlResult<Expr> {
    if matches!(&e, sq::Expr::BinaryOp { op, .. } if !matches!(op, sq::BinaryOperator::Overlaps)) {
        return lower_chain(e);
    }
    let _depth = crate::depth::Deeper::enter(1)?;
    if !crate::collecting() {
        return lower_expr_node(e);
    }
    // An expression sits where it starts (a parenthesized one where its contents start).
    let prefix = matches!(e, sq::Expr::UnaryOp { .. } | sq::Expr::Prefixed { .. });
    let at = (!matches!(e, sq::Expr::Nested(_))).then(|| expr_start(&e));
    let operator = keyword_operator(&e);
    let out = lower_expr_node(e)?;
    if let Some(at) = at {
        // `a NOT IN (...)` can lower to a negated node: the operator is the inner node's.
        let node = if let (Expr::Not(inner), false) = (&out, prefix) { inner.as_ref() } else { &out };
        crate::note_part("operator", node, operator);
        if matches!(out, Expr::Subquery(_) | Expr::Exists { .. } | Expr::ArraySubquery(_)) {
            note_ref(ErrorRef::Subquery(format!("{out:?}")), at);
        }
        if prefix && matches!(out, Expr::Unary { .. }) {
            crate::note_part("operator", &out, Some(at));
        }
        if let Some(key) = pgmem_types::node_key(&out) {
            crate::note_in_clauses(at, |clause| ErrorRef::InClause(clause, Box::new(ErrorRef::Expr(key.clone()))));
            note_ref(ErrorRef::Expr(key), at);
        }
    }
    Ok(out)
}

/// Where the operator of an expression with a keyword operator is: the first word of `IN`,
/// `NOT IN`, `LIKE`, `IS DISTINCT FROM`, `BETWEEN` and the like, and the operator before
/// `ANY` / `ALL`. The `AT` of `AT TIME ZONE`.
fn keyword_operator(e: &sq::Expr) -> Option<sqlparser::tokenizer::Location> {
    use sq::Expr as E;
    let before = |right: &sq::Expr, words: &[&str]| crate::keyword_before(expr_start(right), words);
    match e {
        E::In { target, .. } => match target {
            sq::InTarget::List(list) => before(list.first()?, &["IN"]),
            sq::InTarget::Subquery(q) => crate::keyword_before(q.span().start, &["IN"]),
            sq::InTarget::Unnest(array) => before(array, &["IN"]),
            sq::InTarget::Table { .. } => None,
        },
        E::Between { low, .. } => before(low, &["BETWEEN"]),
        E::Like { pattern, .. } | E::ILike { pattern, .. } => before(pattern, &["LIKE", "ILIKE"]),
        E::SimilarTo { pattern, .. } => before(pattern, &["SIMILAR"]),
        E::IsDistinctFrom(_, right) | E::IsNotDistinctFrom(_, right) => before(right, &["IS"]),
        E::Collate { collation, .. } => crate::name_start(collation).and_then(crate::token_before),
        E::AtTimeZone { time_zone, .. } => before(time_zone, &["AT"]),
        E::AnyOp { compare_op: sq::BinaryOperator::PGCustomBinaryOperator(_), right, .. }
        | E::AllOp { compare_op: sq::BinaryOperator::PGCustomBinaryOperator(_), right, .. } => before(right, &["OPERATOR"]),
        E::AnyOp { right, .. } | E::AllOp { right, .. } => crate::token_before(before(right, &["ANY", "SOME", "ALL"])?),
        _ => None,
    }
}

fn lower_expr_node(e: sq::Expr) -> SqlResult<Expr> {
    use sq::Expr as E;
    Ok(match e {
        E::Identifier(i) => {
            let e = lower_identifier(&i);
            if let Expr::Column(parts) = &e {
                crate::note_column(parts, i.span.start);
            }
            e
        }
        E::CompoundIdentifier(parts) => {
            let names: Vec<String> = parts.iter().map(ident).collect();
            if let Some(first) = parts.first() {
                crate::note_column(&names, first.span.start);
            }
            Expr::Column(names)
        }
        E::Value(v) => {
            if crate::collecting()
                && let Some(s) = string_value(&v.value)
            {
                note_ref(ErrorRef::Literal(s), v.span.start);
            }
            let at = v.span.start;
            let out = lower_value(v.value).map_err(|e| match crate::position_in_parsed(at) {
                Some(p) if e.code == pgmem_types::code::SYNTAX_ERROR && e.position().is_none() => e.with_position(p),
                _ => e,
            })?;
            note_typed_literal(&out, at);
            out
        }
        E::Nested(inner) => lower_expr(*inner)?,
        E::IsNull(x) => Expr::IsNull { expr: b(lower_expr(*x)?), negated: false },
        E::IsNotNull(x) => Expr::IsNull { expr: b(lower_expr(*x)?), negated: true },
        E::IsTrue(x) => Expr::IsBool { expr: b(lower_expr(*x)?), value: Some(true), negated: false },
        E::IsNotTrue(x) => Expr::IsBool { expr: b(lower_expr(*x)?), value: Some(true), negated: true },
        E::IsFalse(x) => Expr::IsBool { expr: b(lower_expr(*x)?), value: Some(false), negated: false },
        E::IsNotFalse(x) => Expr::IsBool { expr: b(lower_expr(*x)?), value: Some(false), negated: true },
        E::IsUnknown(x) => Expr::IsBool { expr: b(lower_expr(*x)?), value: None, negated: false },
        E::IsNotUnknown(x) => Expr::IsBool { expr: b(lower_expr(*x)?), value: None, negated: true },
        E::IsJson { expr, kind, unique_keys, negated } => {
            let kind = match kind {
                Some(sq::JsonPredicateType::Scalar) => "scalar",
                Some(sq::JsonPredicateType::Array) => "array",
                Some(sq::JsonPredicateType::Object) => "object",
                Some(sq::JsonPredicateType::Value) | None => "value",
            };
            let unique = matches!(unique_keys, Some(sq::JsonKeyUniqueness::WithUniqueKeys));
            let call = FunctionCall::new(
                "__pgmem_is_json",
                vec![lower_expr(*expr)?, Expr::Literal(Literal::String(kind.into())), Expr::Literal(Literal::Bool(unique))],
            );
            let e = Expr::Function(Box::new(call));
            if negated { Expr::Not(b(e)) } else { e }
        }
        E::IsDistinctFrom(l, r) => Expr::IsDistinctFrom { left: b(lower_expr(*l)?), right: b(lower_expr(*r)?), negated: false },
        E::IsNotDistinctFrom(l, r) => Expr::IsDistinctFrom { left: b(lower_expr(*l)?), right: b(lower_expr(*r)?), negated: true },
        E::In { expr, target, negated, .. } => {
            let expr = b(lower_expr(*expr)?);
            match target {
                sq::InTarget::List(list) => Expr::InList { expr, list: lower_exprs(list)?, negated },
                sq::InTarget::Subquery(q) => Expr::InSubquery { expr, query: Box::new(lower_query(*q)?), negated },
                sq::InTarget::Unnest(arr) => {
                    let any = Expr::AnyAll { left: expr, op: "=".into(), right: AnyAllRight::Array(b(lower_expr(*arr)?)), all: false };
                    if negated { Expr::Not(b(any)) } else { any }
                }
                sq::InTarget::Table { .. } => return Err(unsupported("IN table")),
            }
        }
        E::Between { expr, negated, low, high } => {
            let (low, symmetric) = match lower_expr(*low)? {
                Expr::Function(f) if f.name.base() == crate::SYMMETRIC_MARKER && f.args.len() == 1 => {
                    (f.args.into_iter().next().unwrap_or(Expr::Literal(pgmem_ir::Literal::Null)), true)
                }
                low => (low, false),
            };
            Expr::Between { expr: b(lower_expr(*expr)?), low: b(low), high: b(lower_expr(*high)?), negated, symmetric }
        }
        E::BinaryOp { left, op: sq::BinaryOperator::Overlaps, right } => lower_overlaps(*left, *right)?,
        e @ E::BinaryOp { .. } => lower_chain(e)?,
        E::Like { negated, any, expr, pattern, escape_char } => {
            if any {
                let op = if negated { "!~~" } else { "~~" };
                return Ok(Expr::AnyAll {
                    left: b(lower_expr(*expr)?),
                    op: op.into(),
                    right: AnyAllRight::Array(b(lower_expr(*pattern)?)),
                    all: false,
                });
            }
            let pattern = lower_expr(*pattern)?;
            // sqlparser reads `x LIKE ALL (arr)` as a call to a function named all.
            if let Expr::Function(f) = &pattern
                && f.name.0.len() == 1
                && matches!(f.name.base(), "all" | "any" | "some")
                && f.args.len() == 1
                && escape_char.is_none()
            {
                let op = if negated { "!~~" } else { "~~" };
                let all = f.name.base() == "all";
                let arr = f.args[0].clone();
                return Ok(Expr::AnyAll { left: b(lower_expr(*expr)?), op: op.into(), right: AnyAllRight::Array(b(arr)), all });
            }
            Expr::Like {
                expr: b(lower_expr(*expr)?),
                pattern: b(pattern),
                escape: escape_char.map(|e| lower_expr(*e)).transpose()?.map(Box::new),
                negated,
                case_insensitive: false,
            }
        }
        E::ILike { negated, any, expr, pattern, escape_char } => {
            if any {
                let op = if negated { "!~~*" } else { "~~*" };
                return Ok(Expr::AnyAll {
                    left: b(lower_expr(*expr)?),
                    op: op.into(),
                    right: AnyAllRight::Array(b(lower_expr(*pattern)?)),
                    all: false,
                });
            }
            let pattern = lower_expr(*pattern)?;
            // sqlparser reads `x LIKE ALL (arr)` as a call to a function named all.
            if let Expr::Function(f) = &pattern
                && f.name.0.len() == 1
                && matches!(f.name.base(), "all" | "any" | "some")
                && f.args.len() == 1
                && escape_char.is_none()
            {
                let op = if negated { "!~~*" } else { "~~*" };
                let all = f.name.base() == "all";
                let arr = f.args[0].clone();
                return Ok(Expr::AnyAll { left: b(lower_expr(*expr)?), op: op.into(), right: AnyAllRight::Array(b(arr)), all });
            }
            Expr::Like {
                expr: b(lower_expr(*expr)?),
                pattern: b(pattern),
                escape: escape_char.map(|e| lower_expr(*e)).transpose()?.map(Box::new),
                negated,
                case_insensitive: true,
            }
        }
        E::SimilarTo { negated, expr, pattern, escape_char } => Expr::SimilarTo {
            expr: b(lower_expr(*expr)?),
            pattern: b(lower_expr(*pattern)?),
            escape: escape_char.map(|e| lower_expr(*e)).transpose()?.map(Box::new),
            negated,
        },
        E::AnyOp { left, compare_op, right, .. } => {
            let op = binary_op_name(&compare_op)?;
            lower_any_all(lower_expr(*left)?, op, *right, false)?
        }
        E::AllOp { left, compare_op, right } => {
            let op = binary_op_name(&compare_op)?;
            lower_any_all(lower_expr(*left)?, op, *right, true)?
        }
        E::UnaryOp { op, expr } => lower_unary(op, *expr)?,
        // `OPERATOR(schema.op) x` (see `crate::dialect`).
        E::Prefixed { prefix, value } => {
            Expr::Unary { op: UnaryOp::Named(crate::dialect::prefix_operator(&prefix)), expr: b(lower_expr(*value)?) }
        }
        E::Cast { expr, data_type, .. } => {
            let (ty, at) = crate::dialect::cast_type(&data_type);
            let out = Expr::Cast { expr: b(lower_expr(*expr)?), ty: lower_type(ty)? };
            crate::note_part("cast", &out, at);
            out
        }
        E::AtTimeZone { timestamp, time_zone } => Expr::AtTimeZone { expr: b(lower_expr(*timestamp)?), zone: b(lower_expr(*time_zone)?) },
        E::Extract { field, expr, .. } => {
            let at = crate::word_before("extract", expr.span().start);
            let call = sql_syntax_call("extract", vec![Expr::Literal(Literal::String(datetime_field(&field))), lower_expr(*expr)?]);
            // An error about the call points at EXTRACT.
            if let (Some(at), Expr::Function(f)) = (at, &call)
                && let Some(key) = pgmem_types::node_key(f.as_ref())
            {
                note_ref(ErrorRef::Keyed(Box::new(ErrorRef::Function("extract".into())), key), at);
            }
            call
        }
        E::Ceil { expr, field } => lower_ceil_floor("ceil", *expr, field)?,
        E::Floor { expr, field } => lower_ceil_floor("floor", *expr, field)?,
        E::Position { expr, r#in } => {
            // POSITION(sub IN str) is position(str, sub) in Postgres' catalog.
            sql_syntax_call("position", vec![lower_expr(*r#in)?, lower_expr(*expr)?])
        }
        // `x IS [NOT] [form] NORMALIZED` → is_normalized(x, 'form').
        E::IsNormalized { expr, form, negated } => {
            let form = form.map_or_else(|| "NFC".to_owned(), |f| f.to_string());
            let call = Expr::Function(Box::new(FunctionCall::new(
                "is_normalized",
                vec![lower_expr(*expr)?, Expr::Literal(Literal::String(form))],
            )));
            if negated { Expr::Not(b(call)) } else { call }
        }
        E::Substring { expr, substring_from, substring_for, shorthand, special } => {
            let mut args = vec![lower_expr(*expr)?];
            match (substring_from, substring_for) {
                (Some(from), Some(len)) => {
                    args.push(lower_expr(*from)?);
                    args.push(lower_expr(*len)?);
                }
                (Some(from), None) => args.push(lower_expr(*from)?),
                (None, Some(len)) => {
                    args.push(Expr::Literal(Literal::Integer("1".into())));
                    args.push(lower_expr(*len)?);
                }
                (None, None) => {}
            }
            // `special`: the arguments are separated by commas, an ordinary call.
            if shorthand || special {
                Expr::Function(Box::new(FunctionCall::new(if shorthand { "substr" } else { "substring" }, args)))
            } else {
                sql_syntax_call("substring", args)
            }
        }
        E::Trim { trim_where, trim_what, expr, trim_characters } => {
            let name = match trim_where {
                Some(sq::TrimWhereField::Leading) => "ltrim",
                Some(sq::TrimWhereField::Trailing) => "rtrim",
                _ => "btrim",
            };
            let mut args = vec![lower_expr(*expr)?];
            if let Some(what) = trim_what {
                args.push(lower_expr(*what)?);
            } else if let Some(chars) = trim_characters {
                args.extend(lower_exprs(chars)?);
            }
            sql_syntax_call(name, args)
        }
        E::Overlay { expr, overlay_what, overlay_from, overlay_for } => {
            let mut args = vec![lower_expr(*expr)?, lower_expr(*overlay_what)?, lower_expr(*overlay_from)?];
            if let Some(f) = overlay_for {
                args.push(lower_expr(*f)?);
            }
            sql_syntax_call("overlay", args)
        }
        E::Collate { expr, collation } => Expr::Collate { expr: b(lower_expr(*expr)?), collation: object_name(&collation)?.into() },
        E::TypedString(ts) => {
            let ty = lower_type(&ts.data_type)?;
            match string_value(&ts.value.value) {
                Some(value) => {
                    let out = Expr::TypedString { ty, value };
                    note_typed_literal(&out, ts.value.span.start);
                    out
                }
                None => return Err(SqlError::syntax("typed literal must be a string")),
            }
        }
        E::Interval(iv) => {
            let at = expr_start(&iv.value);
            let out = lower_interval(iv)?;
            note_typed_literal(&out, at);
            out
        }
        E::Function(f) => lower_function(f)?,
        E::Case { operand, conditions, else_result, .. } => Expr::Case {
            operand: operand.map(|o| lower_expr(*o)).transpose()?.map(Box::new),
            whens: conditions
                .into_iter()
                .map(|w| {
                    let at = crate::collecting().then(|| crate::keyword_before(expr_start(&w.condition), &["WHEN"])).flatten();
                    let when = (lower_expr(w.condition)?, lower_expr(w.result)?);
                    crate::note_part("when", &when, at);
                    Ok(when)
                })
                .collect::<SqlResult<Vec<_>>>()?,
            else_result: else_result.map(|e| lower_expr(*e)).transpose()?.map(Box::new),
        },
        E::Exists { subquery, negated } => Expr::Exists { query: Box::new(lower_query(*subquery)?), negated },
        E::Subquery(q) => Expr::Subquery(Box::new(lower_query(*q)?)),
        E::Tuple(items) => Expr::Row(row_items(lower_exprs(items)?)?),
        E::Array(arr) => Expr::Array(lower_exprs(arr.elem)?),
        E::CompoundFieldAccess { root, access_chain } => {
            // `t.col[1]` arrives as `t` with `.col[1]` accessors: dotted names right after a
            // bare identifier are a column reference, as in Postgres' grammar (`columnref`);
            // only a parenthesized root (`(t).col`) selects a field.
            let mut chain = access_chain.into_iter().peekable();
            let mut cur = match *root {
                root @ (E::Identifier(_) | E::CompoundIdentifier(_)) => {
                    let start = root.span().start;
                    let mut parts = match &root {
                        E::Identifier(i) => vec![ident(i)],
                        E::CompoundIdentifier(ids) => ids.iter().map(ident).collect(),
                        _ => Vec::new(),
                    };
                    while let Some(sq::AccessExpr::Dot(sq::Expr::Identifier(i))) = chain.peek() {
                        parts.push(ident(i));
                        chain.next();
                    }
                    if parts.len() == 1 {
                        lower_expr(root)?
                    } else {
                        crate::note_column(&parts, start);
                        Expr::Column(parts)
                    }
                }
                // Nothing can be selected from `a OPERATOR(pg_catalog.=) ANY (b)`.
                E::Function(f) if is_quantifier(&f) => return Err(subscripted_comparison(&f, chain.peek())),
                other => lower_expr(other)?,
            };
            for (i, access) in chain.enumerate() {
                let nested = i == 0 && matches!(cur, Expr::Subscript { .. });
                cur = match access {
                    sq::AccessExpr::Subscript(sq::Subscript::Index { index }) => {
                        Expr::Subscript { expr: b(cur), index: Subscript::Index(b(lower_expr(index)?)), nested }
                    }
                    sq::AccessExpr::Subscript(sq::Subscript::Slice { lower_bound, upper_bound, stride }) => {
                        if stride.is_some() {
                            return Err(unsupported("array slice stride"));
                        }
                        Expr::Subscript {
                            expr: b(cur),
                            index: Subscript::Slice {
                                lower: lower_bound.map(lower_expr).transpose()?.map(Box::new),
                                upper: upper_bound.map(lower_expr).transpose()?.map(Box::new),
                            },
                            nested,
                        }
                    }
                    sq::AccessExpr::Dot(sq::Expr::Identifier(field)) => Expr::FieldAccess { expr: b(cur), field: ident(&field) },
                    sq::AccessExpr::Dot(_) => return Err(unsupported("composite field access")),
                };
            }
            cur
        }
        E::QualifiedWildcard(name, _) => whole_row(&name)?,
        E::Wildcard(_) => return Err(SqlError::syntax("syntax error at or near \"*\"")),
        other => return Err(unsupported(&format!("expression `{other}`"))),
    })
}

pub(crate) fn lower_exprs(items: Vec<sq::Expr>) -> SqlResult<Vec<Expr>> {
    items.into_iter().map(lower_expr).collect()
}

/// Unquoted SQL-standard "niladic" keywords parse as identifiers in some positions; Postgres
/// treats them as function calls. The bare `DEFAULT` keyword is the INSERT/UPDATE marker.
fn lower_identifier(i: &sq::Ident) -> Expr {
    if i.quote_style.is_none() {
        let lower = i.value.to_ascii_lowercase();
        match lower.as_str() {
            "default" => return Expr::Default,
            "current_timestamp" | "current_date" | "current_time" | "localtimestamp" | "localtime" | "current_user" | "session_user"
            | "current_role" | "user" | "current_catalog" | "current_schema" => {
                return sql_syntax_call(&lower, Vec::new());
            }
            _ => {}
        }
    }
    Expr::Column(vec![ident(i)])
}

/// Records where the string of a typed literal (`numeric '1'`, `interval '1' day`, `B'1'`) starts. Not as an
/// [`ErrorRef::Literal`]: a literal without a type may have the same text.
fn note_typed_literal(e: &Expr, at: sqlparser::tokenizer::Location) {
    if matches!(e, Expr::TypedString { .. }) {
        crate::note_part("literal", e, Some(at));
    }
}

fn string_value(v: &sq::Value) -> Option<String> {
    match v {
        sq::Value::SingleQuotedString(s)
        | sq::Value::EscapedStringLiteral(s)
        | sq::Value::UnicodeStringLiteral(s)
        | sq::Value::NationalStringLiteral(s)
        | sq::Value::TripleSingleQuotedString(s) => Some(s.clone()),
        sq::Value::DollarQuotedString(d) => Some(d.value.clone()),
        _ => None,
    }
}

fn lower_value(v: sq::Value) -> SqlResult<Expr> {
    if let Some(s) = string_value(&v) {
        return Ok(Expr::Literal(Literal::String(s)));
    }
    Ok(match v {
        sq::Value::Number(n, _) => {
            if n.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
                Expr::Literal(Literal::Integer(n.replace('_', "")))
            } else if let Some(hex) = n.strip_prefix("0x").or_else(|| n.strip_prefix("0X")) {
                let v = i64::from_str_radix(hex, 16).map_err(|_| SqlError::syntax(format!("invalid hexadecimal integer \"{n}\"")))?;
                Expr::Literal(Literal::Integer(v.to_string()))
            } else {
                Expr::Literal(Literal::Decimal(n.replace('_', "")))
            }
        }
        sq::Value::Boolean(v) => Expr::Literal(Literal::Bool(v)),
        sq::Value::Null => Expr::Literal(Literal::Null),
        sq::Value::Placeholder(p) => {
            let n = p
                .strip_prefix('$')
                .and_then(|d| d.parse::<usize>().ok())
                .ok_or_else(|| SqlError::syntax(format!("syntax error at or near \"{p}\"")))?;
            if n == 0 {
                return Err(SqlError::new(pgmem_types::code::UNDEFINED_PARAMETER, "there is no parameter $0"));
            }
            Expr::Param(n)
        }
        sq::Value::DoubleQuotedString(s) => Expr::Column(vec![s]),
        // `B'1010'` / `X'1F'`: bit string constants, as long as written (`bit` without a
        // length limit, marked by the -1 modifier).
        sq::Value::SingleQuotedByteStringLiteral(s) => {
            Expr::TypedString { ty: TypeName { modifiers: vec![-1], ..TypeName::simple("bit") }, value: s }
        }
        sq::Value::HexStringLiteral(s) => {
            Expr::TypedString { ty: TypeName { modifiers: vec![-1], ..TypeName::simple("bit") }, value: format!("x{s}") }
        }
        other => return Err(unsupported(&format!("literal {other}"))),
    })
}

/// The syntax error of a subscript or a field, `first`, after the marker call `f` of an `ANY (...)`.
fn subscripted_comparison(f: &sq::Function, first: Option<&sq::AccessExpr>) -> SqlError {
    let token = if matches!(first, Some(sq::AccessExpr::Subscript(_))) { "[" } else { "." };
    let e = SqlError::syntax(format!("syntax error at or near \"{token}\""));
    let at = crate::name_start(&f.name).and_then(crate::token_after_call).and_then(crate::position_in_parsed);
    match at {
        Some(at) => e.with_position(at),
        None => e,
    }
}

/// A part of an operator's name as sqlparser keeps it: the text of its token.
fn name_part(written: &str) -> String {
    match written.strip_prefix('"').and_then(|p| p.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => written.to_lowercase(),
    }
}

/// What `ANY`, `SOME` or `ALL` after `OPERATOR(...)` applies to, when `e` is the marker call it is parsed
/// as, and whether it is `ALL`.
fn quantified(e: &mut sq::Expr) -> Option<(sq::Expr, bool)> {
    let sq::Expr::Function(f) = e else { return None };
    let [sq::ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else { return None };
    let all = name.value == crate::ALL_MARKER;
    if !all && name.value != crate::ANY_MARKER {
        return None;
    }
    let sq::FunctionArguments::List(list) = &mut f.args else { return None };
    match list.args.pop()? {
        sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Expr(e)) if list.args.is_empty() => Some((e, all)),
        _ => None,
    }
}

/// Whether `f` is a marker call that [`quantified`] reads.
fn is_quantifier(f: &sq::Function) -> bool {
    let marker = |name: &str| name == crate::ANY_MARKER || name == crate::ALL_MARKER;
    matches!(f.name.0.as_slice(), [sq::ObjectNamePart::Identifier(name)] if marker(&name.value))
}

/// The marker call of [`quantified`] that `right` starts with, when something is applied to it:
/// `ANY (b)::text`, `ANY (b)::int + 1`.
fn applied_quantifier(right: &mut sq::Expr) -> Option<&mut sq::Expr> {
    let mut e = right;
    let mut applied = false;
    loop {
        e = match e {
            sq::Expr::Function(f) => {
                return (applied && is_quantifier(f)).then_some(e);
            }
            sq::Expr::Cast { kind: sq::CastKind::DoubleColon, expr, .. } | sq::Expr::Collate { expr, .. } => expr,
            sq::Expr::AtTimeZone { timestamp, .. } => timestamp,
            sq::Expr::BinaryOp { left, .. } => left,
            _ => return None,
        };
        applied = true;
    }
}

/// `left op right` where `right` is something applied to `ANY (...)` or `ALL (...)`. PostgreSQL applies it to
/// the whole comparison: `a OPERATOR(pg_catalog.=) ANY (b)::text` is `(a OPERATOR(pg_catalog.=) ANY (b))::text`.
fn apply_to_comparison(left: Box<sq::Expr>, op: sq::BinaryOperator, mut right: Box<sq::Expr>) -> sq::Expr {
    if matches!(op, sq::BinaryOperator::PGCustomBinaryOperator(_))
        && let Some(marker) = applied_quantifier(&mut right)
        && let Some((operand, all)) = quantified(marker)
    {
        let operand = Box::new(operand);
        *marker = if all {
            sq::Expr::AllOp { left, compare_op: op, right: operand }
        } else {
            sq::Expr::AnyOp { left, compare_op: op, right: operand, is_some: false }
        };
        return *right;
    }
    sq::Expr::BinaryOp { left, op, right }
}

pub(crate) fn binary_op_name(op: &sq::BinaryOperator) -> SqlResult<OperatorName> {
    use sq::BinaryOperator as B;
    Ok(match op {
        B::Plus => "+".into(),
        B::Minus => "-".into(),
        B::Multiply => "*".into(),
        B::Divide => "/".into(),
        B::Modulo => "%".into(),
        B::StringConcat => "||".into(),
        B::Gt => ">".into(),
        B::Lt => "<".into(),
        B::GtEq => ">=".into(),
        B::LtEq => "<=".into(),
        B::Eq => "=".into(),
        B::NotEq => "<>".into(),
        B::BitwiseOr => "|".into(),
        B::BitwiseAnd => "&".into(),
        B::BitwiseXor | B::PGBitwiseXor => "#".into(),
        B::PGBitwiseShiftLeft => "<<".into(),
        B::PGBitwiseShiftRight => ">>".into(),
        B::PGExp => "^".into(),
        B::PGOverlap => "&&".into(),
        B::AndLt => "&<".into(),
        B::LtDashGt => "<->".into(),
        B::AndGt => "&>".into(),
        B::PGRegexMatch => "~".into(),
        B::PGRegexIMatch => "~*".into(),
        B::PGRegexNotMatch => "!~".into(),
        B::PGRegexNotIMatch => "!~*".into(),
        B::PGLikeMatch => "~~".into(),
        B::PGILikeMatch => "~~*".into(),
        B::PGNotLikeMatch => "!~~".into(),
        B::PGNotILikeMatch => "!~~*".into(),
        B::PGStartsWith => "^@".into(),
        B::Arrow => "->".into(),
        B::LongArrow => "->>".into(),
        B::HashArrow => "#>".into(),
        B::HashLongArrow => "#>>".into(),
        B::AtArrow => "@>".into(),
        B::ArrowAt => "<@".into(),
        B::HashMinus => "#-".into(),
        B::Question => "?".into(),
        B::QuestionAnd => "?&".into(),
        B::QuestionPipe => "?|".into(),
        B::AtQuestion => "@?".into(),
        B::AtAt => "@@".into(),
        B::Custom(s) => s.as_str().into(),
        B::PGCustomBinaryOperator(parts) => OperatorName::qualified(parts.iter().map(|p| name_part(p)).collect()),
        other => return Err(unsupported(&format!("operator {other}"))),
    })
}

/// The items of a row constructor or a `VALUES` row. Postgres expands `t.*` there into the columns of `t`, which
/// pgmem does not: it must not pass for the whole row.
pub(crate) fn row_items(items: Vec<Expr>) -> SqlResult<Vec<Expr>> {
    let star = |e: &Expr| matches!(e, Expr::Column(parts) if parts.last().is_some_and(|p| p == "*"));
    if items.iter().any(star) { Err(unsupported("row expansion with \"*\" in a row constructor")) } else { Ok(items) }
}

/// [`row_items`] of a `VALUES` row, where a rule can have `new.*` and `old.*`: they are expanded when
/// the rule is created.
pub(crate) fn values_items(items: Vec<Expr>) -> SqlResult<Vec<Expr>> {
    let row =
        |e: &Expr| matches!(e, Expr::Column(parts) if matches!(parts.as_slice(), [r, star] if star == "*" && (r == "new" || r == "old")));
    if crate::rules::lowering() && items.iter().any(row) {
        row_items(items.iter().filter(|e| !row(e)).cloned().collect())?;
        return Ok(items);
    }
    row_items(items)
}

/// Parameter names (and defaults) of the built-in functions that take named arguments.
fn builtin_params(name: &str) -> Option<&'static [(&'static str, Option<Literal>)]> {
    use Literal as L;
    static MAKE_INTERVAL: std::sync::LazyLock<Vec<(&str, Option<Literal>)>> = std::sync::LazyLock::new(|| {
        let z = || Some(L::Integer("0".into()));
        vec![
            ("years", z()),
            ("months", z()),
            ("weeks", z()),
            ("days", z()),
            ("hours", z()),
            ("mins", z()),
            ("secs", Some(L::Decimal("0.0".into()))),
        ]
    });
    static MAKE_DATE: [(&str, Option<Literal>); 3] = [("year", None), ("month", None), ("day", None)];
    static MAKE_TIME: [(&str, Option<Literal>); 3] = [("hour", None), ("min", None), ("sec", None)];
    static MAKE_TIMESTAMP: [(&str, Option<Literal>); 6] =
        [("year", None), ("month", None), ("mday", None), ("hour", None), ("min", None), ("sec", None)];
    static MAKE_TIMESTAMPTZ: [(&str, Option<Literal>); 7] =
        [("year", None), ("month", None), ("mday", None), ("hour", None), ("min", None), ("sec", None), ("timezone", None)];
    static JSONB_SET: [(&str, Option<Literal>); 4] =
        [("jsonb_in", None), ("path", None), ("replacement", None), ("create_if_missing", Some(L::Bool(true)))];
    static JSONB_INSERT: [(&str, Option<Literal>); 4] =
        [("jsonb_in", None), ("path", None), ("replacement", None), ("insert_after", Some(L::Bool(false)))];
    static JSONB_PATH: std::sync::LazyLock<Vec<(&str, Option<Literal>)>> = std::sync::LazyLock::new(|| {
        vec![("target", None), ("path", None), ("vars", Some(L::String("{}".into()))), ("silent", Some(L::Bool(false)))]
    });
    static PG_TERMINATE_BACKEND: [(&str, Option<Literal>); 2] = [("pid", None), ("timeout", None)];
    Some(match name {
        "make_interval" => MAKE_INTERVAL.as_slice(),
        "make_date" => &MAKE_DATE,
        "make_time" => &MAKE_TIME,
        "make_timestamp" => &MAKE_TIMESTAMP,
        "make_timestamptz" => &MAKE_TIMESTAMPTZ,
        "jsonb_set" => &JSONB_SET,
        "jsonb_insert" => &JSONB_INSERT,
        "pg_terminate_backend" => &PG_TERMINATE_BACKEND,
        "jsonb_path_exists"
        | "jsonb_path_match"
        | "jsonb_path_query"
        | "jsonb_path_query_array"
        | "jsonb_path_query_first"
        | "jsonb_path_exists_tz"
        | "jsonb_path_match_tz"
        | "jsonb_path_query_tz"
        | "jsonb_path_query_array_tz"
        | "jsonb_path_query_first_tz" => JSONB_PATH.as_slice(),
        _ => return None,
    })
}

/// Places `name => value` arguments by parameter position, filling defaults for the rest.
/// Also returns the arguments as written, for printing the call ([`CallForm::Named`]).
fn place_named_args(func: &str, positional: Vec<Expr>, named: Vec<(String, Expr)>) -> SqlResult<(Vec<Expr>, CallForm)> {
    let Some(params) = builtin_params(func) else { return Err(unsupported("named arguments for this function")) };
    let mut slots: Vec<Option<Expr>> = vec![None; params.len()];
    let mut written: Vec<(usize, Option<String>)> = (0..positional.len()).map(|i| (i, None)).collect();
    for (i, e) in positional.into_iter().enumerate() {
        *slots.get_mut(i).ok_or_else(|| SqlError::new("42883", format!("function {func} does not exist")))? = Some(e);
    }
    for (name, e) in named {
        let i = params
            .iter()
            .position(|(p, _)| *p == name)
            .ok_or_else(|| SqlError::new("42883", format!("function {func} has no parameter named \"{name}\"")))?;
        if slots[i].is_some() {
            return Err(SqlError::syntax(format!("argument name \"{name}\" used more than once")));
        }
        slots[i] = Some(e);
        written.push((i, Some(name)));
    }
    // Trailing parameters without a value take their defaults (or are omitted when optional).
    let last = slots.iter().rposition(Option::is_some).unwrap_or(0);
    let mut out = Vec::new();
    for (i, slot) in slots.into_iter().enumerate() {
        match (slot, &params[i].1) {
            (Some(e), _) => out.push(e),
            (None, Some(d)) => out.push(Expr::Literal(d.clone())),
            (None, None) if i > last => break,
            (None, None) => return Err(SqlError::new("42883", format!("function {func} does not exist"))),
        }
    }
    Ok((out, CallForm::Named(written.into())))
}

/// Where an expression starts (a parenthesized one where its contents start).
pub(crate) fn expr_start(e: &sq::Expr) -> sqlparser::tokenizer::Location {
    let before = |at| crate::token_before(at).unwrap_or(at);
    match e {
        sq::Expr::Nested(inner) => expr_start(inner),
        // sqlparser spans a prefix operation as its operand.
        sq::Expr::UnaryOp { expr, .. } => before(expr_start(expr)),
        sq::Expr::Prefixed { prefix, .. } => prefix.span.start,
        // A scalar subquery is located at its opening parenthesis and EXISTS at its keyword
        // (sqlparser's span starts at SELECT).
        sq::Expr::Subquery(q) => before(q.span().start),
        sq::Expr::Exists { subquery, .. } => before(before(subquery.span().start)),
        // A row at its opening parenthesis.
        sq::Expr::Tuple(items) => items.first().map_or_else(|| e.span().start, |first| before(expr_start(first))),
        other => other.span().start,
    }
}

/// Runs of `AND` or `OR` longer than this are lowered as balanced trees (see [`crate::depth`]).
const BALANCED_RUN: usize = 64;

/// A chain of binary operators, `a + b - c`, which sqlparser nests to the left (the tree of
/// `1+1+...+1` is as deep as it is long), lowered without recursing along the chain: the
/// result is what [`lower_expr`] and [`lower_binary`] make of each link, notes included.
fn lower_chain(e: sq::Expr) -> SqlResult<Expr> {
    let mut links: Vec<(sq::BinaryOperator, sq::Expr)> = Vec::new();
    let mut leaf = e;
    loop {
        match leaf {
            sq::Expr::BinaryOp { left, op, right } if !matches!(op, sq::BinaryOperator::Overlaps) => {
                match apply_to_comparison(left, op, right) {
                    // Never a marker again: its place has the comparison.
                    sq::Expr::BinaryOp { left, op, right } => {
                        links.push((op, *right));
                        leaf = *left;
                    }
                    applied => leaf = applied,
                }
            }
            other => {
                leaf = other;
                break;
            }
        }
    }
    links.reverse();
    // The links in runs: a balanced run of `AND` or `OR`, or one link. The result nests one
    // level a link and a balanced run as deep as its height.
    let mut runs = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < links.len() {
        let run = bool_run(&links[i..]);
        if run > BALANCED_RUN {
            depth = depth.saturating_add((usize::BITS - (run + 1).leading_zeros()) as usize);
            runs.push(run);
            i += run;
        } else {
            depth = depth.saturating_add(1);
            runs.push(1);
            i += 1;
        }
    }
    let _depth = crate::depth::Deeper::enter(depth)?;
    let collecting = crate::collecting();
    // Every link starts where the chain's first operand does.
    let start = collecting.then(|| expr_start(&leaf));
    let mut end = if collecting { leaf.span().end } else { sqlparser::tokenizer::Location { line: 0, column: 0 } };
    let mut acc = lower_expr(leaf)?;
    let mut links = links.into_iter();
    for run in runs {
        if run > 1 {
            let mut operands = Vec::with_capacity(run + 1);
            let mut and = true;
            operands.push((acc, start));
            for (op, right) in links.by_ref().take(run) {
                and = matches!(op, sq::BinaryOperator::And);
                let at = collecting.then(|| expr_start(&right));
                if collecting {
                    end = right.span().end;
                }
                operands.push((lower_expr(right)?, at));
            }
            acc = balanced(operands, and);
            continue;
        }
        let Some((op, right)) = links.next() else { break };
        let right_end = collecting.then(|| right.span().end);
        acc = lower_link(acc, start, end, &op, right)?;
        if let Some(e) = right_end {
            end = e;
        }
        if let Some(at) = start
            && let Some(key) = pgmem_types::node_key(&acc)
        {
            crate::note_in_clauses(at, |clause| ErrorRef::InClause(clause, Box::new(ErrorRef::Expr(key.clone()))));
            note_ref(ErrorRef::Expr(key), at);
        }
    }
    Ok(acc)
}

/// How many links from the first one are the same `AND` or `OR` (0 for any other operator).
fn bool_run(links: &[(sq::BinaryOperator, sq::Expr)]) -> usize {
    match links.first() {
        Some((op @ (sq::BinaryOperator::And | sq::BinaryOperator::Or), _)) => links.iter().take_while(|(o, _)| o == op).count(),
        _ => 0,
    }
}

/// `a AND b AND c ...` as a tree of logarithmic depth (`AND` and `OR` are associative), from
/// the operands and (when collecting) where each starts. Each node notes where its operands
/// start, as [`lower_link`] does, for the binder's errors about one of them.
fn balanced(mut operands: Vec<(Expr, Option<sqlparser::tokenizer::Location>)>, and: bool) -> Expr {
    while operands.len() > 1 {
        let mut next = Vec::with_capacity(operands.len().div_ceil(2));
        let mut it = operands.into_iter();
        while let Some((l, l_at)) = it.next() {
            next.push(match it.next() {
                Some((r, r_at)) => {
                    let e = if and { Expr::And(b(l), b(r)) } else { Expr::Or(b(l), b(r)) };
                    if let (Some(l_at), Some(r_at)) = (l_at, r_at)
                        && let Some(key) = pgmem_types::node_key(&e)
                    {
                        for (i, at) in [l_at, r_at].into_iter().enumerate() {
                            note_ref(ErrorRef::Operand(Box::new(ErrorRef::Expr(key.clone())), i), at);
                        }
                    }
                    (e, l_at)
                }
                None => (l, l_at),
            });
        }
        operands = next;
    }
    operands.pop().map_or(Expr::Literal(Literal::Bool(and)), |(e, _)| e)
}

/// One link of a chain: [`lower_binary`] with its left operand already lowered; `start` and
/// `left_end` are where that operand starts and ends (when collecting).
fn lower_link(
    l: Expr,
    start: Option<sqlparser::tokenizer::Location>,
    left_end: sqlparser::tokenizer::Location,
    op: &sq::BinaryOperator,
    mut right: sq::Expr,
) -> SqlResult<Expr> {
    match op {
        sq::BinaryOperator::And | sq::BinaryOperator::Or => {
            let at = start.map(|l| (l, expr_start(&right)));
            let (l, r) = (b(l), b(lower_expr(right)?));
            let e = if matches!(op, sq::BinaryOperator::And) { Expr::And(l, r) } else { Expr::Or(l, r) };
            if let Some((l, r)) = at
                && let Some(key) = pgmem_types::node_key(&e)
            {
                for (i, at) in [l, r].into_iter().enumerate() {
                    note_ref(ErrorRef::Operand(Box::new(ErrorRef::Expr(key.clone())), i), at);
                }
            }
            Ok(e)
        }
        _ => {
            let name = binary_op_name(op)?;
            let at = match op {
                _ if start.is_none() => None,
                sq::BinaryOperator::PGCustomBinaryOperator(_) => crate::written_operator_location(left_end, expr_start(&right)),
                _ => crate::operator_location(left_end, expr_start(&right), &name),
            };
            if let Some(at) = at {
                note_ref(ErrorRef::Operator(name.written()), at);
            }
            if let sq::BinaryOperator::PGCustomBinaryOperator(_) = op
                && let Some((right, all)) = quantified(&mut right)
            {
                let e = lower_any_all(l, name, right, all)?;
                crate::note_part("operator", &e, at);
                return Ok(e);
            }
            let r = lower_expr(right)?;
            Ok(binary_node(name, l, r, at))
        }
    }
}

/// `l op r`, noted at the operator when collecting.
fn binary_node(name: OperatorName, l: Expr, r: Expr, at: Option<sqlparser::tokenizer::Location>) -> Expr {
    if let Some(at) = at
        && let Some(key) = pgmem_types::node_key(&(&name, &l, &r))
    {
        note_ref(ErrorRef::Keyed(Box::new(ErrorRef::Operator(name.written())), key), at);
    }
    // `~~` and friends are LIKE spelled as operators, unless they name a schema.
    let like = |negated, ci| Expr::Like { expr: b(l.clone()), pattern: b(r.clone()), escape: None, negated, case_insensitive: ci };
    match name.as_str() {
        _ if !name.qualifier.is_empty() => Expr::Binary { op: name, left: b(l), right: b(r) },
        "~~" => like(false, false),
        "!~~" => like(true, false),
        "~~*" => like(false, true),
        "!~~*" => like(true, true),
        _ => Expr::Binary { op: name, left: b(l), right: b(r) },
    }
}

/// `(s1, e1) OVERLAPS (s2, e2)` is the function overlaps(s1, e1, s2, e2).
fn lower_overlaps(left: sq::Expr, right: sq::Expr) -> SqlResult<Expr> {
    let pair = |e: sq::Expr, side: &str| -> SqlResult<Vec<Expr>> {
        match e {
            sq::Expr::Tuple(items) if items.len() == 2 => items.into_iter().map(lower_expr).collect(),
            _ => Err(SqlError::syntax(format!("wrong number of parameters on {side} side of OVERLAPS expression"))),
        }
    };
    let mut args = pair(left, "left")?;
    args.extend(pair(right, "right")?);
    Ok(Expr::Function(Box::new(FunctionCall::new("overlaps", args))))
}

fn lower_any_all(left: Expr, op: OperatorName, right: sq::Expr, all: bool) -> SqlResult<Expr> {
    let right = match right {
        sq::Expr::Subquery(q) => AnyAllRight::Subquery(Box::new(lower_query(*q)?)),
        sq::Expr::Nested(inner) if matches!(*inner, sq::Expr::Subquery(_)) => match *inner {
            sq::Expr::Subquery(q) => AnyAllRight::Subquery(Box::new(lower_query(*q)?)),
            _ => unreachable_expr()?,
        },
        other => AnyAllRight::Array(b(lower_expr(other)?)),
    };
    Ok(Expr::AnyAll { left: b(left), op, right, all })
}

fn unreachable_expr() -> SqlResult<AnyAllRight> {
    Err(SqlError::internal("unexpected ANY/ALL operand"))
}

fn lower_unary(op: sq::UnaryOperator, expr: sq::Expr) -> SqlResult<Expr> {
    use sq::UnaryOperator as U;
    let inner = lower_expr(expr)?;
    // Postgres folds a minus sign into a numeric constant (`doNegate`), so `-2147483648` is an
    // int4 and `- (-5)` is 5.
    let negated = |s: String| s.strip_prefix('-').map(str::to_owned).unwrap_or_else(|| format!("-{s}"));
    Ok(match op {
        U::Minus if matches!(inner, Expr::Literal(Literal::Integer(_) | Literal::Decimal(_))) => match inner {
            Expr::Literal(Literal::Integer(s)) => Expr::Literal(Literal::Integer(negated(s))),
            Expr::Literal(Literal::Decimal(s)) => Expr::Literal(Literal::Decimal(negated(s))),
            other => other,
        },
        U::Not => Expr::Not(b(inner)),
        U::Minus => Expr::Unary { op: UnaryOp::Minus, expr: b(inner) },
        U::Plus => Expr::Unary { op: UnaryOp::Plus, expr: b(inner) },
        U::BitwiseNot => Expr::Unary { op: UnaryOp::BitNot, expr: b(inner) },
        U::PGSquareRoot => Expr::Unary { op: UnaryOp::SquareRoot, expr: b(inner) },
        U::PGCubeRoot => Expr::Unary { op: UnaryOp::CubeRoot, expr: b(inner) },
        U::PGPrefixFactorial => Expr::Unary { op: UnaryOp::QueryNot, expr: b(inner) },
        U::PGAbs => Expr::Unary { op: UnaryOp::Abs, expr: b(inner) },
        other => return Err(unsupported(&format!("unary operator {other}"))),
    })
}

/// A call the grammar makes for SQL's own syntax (`TRIM(x)`, `SUBSTRING(x FROM 1)`).
fn sql_syntax_call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Box::new(FunctionCall { form: CallForm::SqlSyntax, ..FunctionCall::new(name, args) }))
}

fn lower_ceil_floor(name: &str, expr: sq::Expr, field: sq::CeilFloorKind) -> SqlResult<Expr> {
    let mut args = vec![lower_expr(expr)?];
    match field {
        sq::CeilFloorKind::DateTimeField(sq::DateTimeField::NoDateTime) => {}
        sq::CeilFloorKind::Scale(v) => args.push(lower_value(v.value)?),
        sq::CeilFloorKind::DateTimeField(_) => return Err(unsupported(&format!("{name}(... TO field)"))),
    }
    Ok(Expr::Function(Box::new(FunctionCall::new(name, args))))
}

/// The lower-case Postgres spelling of an EXTRACT / interval field.
pub(crate) fn datetime_field(f: &sq::DateTimeField) -> String {
    use sq::DateTimeField as F;
    match f {
        F::Year | F::Years => "year".into(),
        F::Month | F::Months => "month".into(),
        F::Week(_) | F::Weeks | F::IsoWeek => "week".into(),
        F::Day | F::Days => "day".into(),
        F::DayOfWeek | F::Dow => "dow".into(),
        F::DayOfYear | F::Doy => "doy".into(),
        F::Hour | F::Hours => "hour".into(),
        F::Minute | F::Minutes => "minute".into(),
        F::Second | F::Seconds => "second".into(),
        F::Century => "century".into(),
        F::Decade => "decade".into(),
        F::Epoch => "epoch".into(),
        F::Isodow => "isodow".into(),
        F::Isoyear => "isoyear".into(),
        F::Julian => "julian".into(),
        F::Microsecond | F::Microseconds => "microseconds".into(),
        F::Millisecond | F::Milliseconds => "milliseconds".into(),
        F::Millenium | F::Millennium => "millennium".into(),
        F::Quarter => "quarter".into(),
        F::Timezone => "timezone".into(),
        F::TimezoneHour => "timezone_hour".into(),
        F::TimezoneMinute => "timezone_minute".into(),
        F::Custom(i) => i.value.to_ascii_lowercase(),
        other => other.to_string().to_ascii_lowercase(),
    }
}

fn lower_interval(iv: sq::Interval) -> SqlResult<Expr> {
    let value = match *iv.value {
        sq::Expr::Value(v) => string_value(&v.value).or_else(|| match &v.value {
            sq::Value::Number(n, _) => Some(n.clone()),
            _ => None,
        }),
        _ => None,
    }
    .ok_or_else(|| unsupported("non-literal INTERVAL expression"))?;
    let precision = iv.fractional_seconds_precision.or(iv.leading_precision);
    let Some(first) = iv.leading_field.as_ref().map(datetime_field) else {
        return Ok(Expr::TypedString { ty: interval_type(None, precision), value });
    };
    let last = iv.last_field.as_ref().map_or_else(|| first.clone(), datetime_field);
    Ok(match IntervalRange::between(&first, &last) {
        Some(fields) => Expr::TypedString { ty: interval_type(Some(fields), precision), value },
        // A unit no type has (`interval '1' week`).
        None => Expr::TypedString { ty: TypeName::simple("interval"), value: format!("{value} {first}") },
    })
}

/// `interval [fields] [(precision)]`: like Postgres' grammar, the modifiers of one with fields are their
/// bits and the precision.
fn interval_type(fields: Option<IntervalRange>, precision: Option<u64>) -> TypeName {
    let precision = precision.map(|p| i64::try_from(p).unwrap_or(i64::MAX));
    let modifiers = match fields {
        Some(f) => vec![i64::from(f.0), precision.unwrap_or(i64::from(IntervalRange::FULL_PRECISION))],
        None => precision.into_iter().collect(),
    };
    TypeName { modifiers, ..TypeName::simple("interval") }
}

/// Lowers an SQL/JSON constructor to the internal function implementing its NULL handling,
/// cast to its RETURNING type.
fn lower_json_constructor(base: &str, list: sq::FunctionArgumentList, filter: Option<Box<sq::Expr>>, over: bool) -> SqlResult<Expr> {
    if over {
        return Err(unsupported("SQL/JSON aggregates as window functions"));
    }
    let mut args = Vec::new();
    for arg in list.args {
        match arg {
            sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Expr(e)) => args.push(lower_expr(e)?),
            sq::FunctionArg::ExprNamed { name, arg: sq::FunctionArgExpr::Expr(v), .. } => {
                args.push(lower_expr(name)?);
                args.push(lower_expr(v)?);
            }
            sq::FunctionArg::Named { name, arg: sq::FunctionArgExpr::Expr(v), .. } => {
                args.push(Expr::Column(vec![ident(&name)]));
                args.push(lower_expr(v)?);
            }
            _ => return Err(unsupported(&format!("this {} argument", base.to_uppercase()))),
        }
    }
    // Defaults: JSON_OBJECT / JSON_OBJECTAGG keep NULLs, JSON_ARRAY / JSON_ARRAYAGG drop them.
    let mut absent = matches!(base, "json_array" | "json_arrayagg");
    let mut returning = None;
    let mut order_by = Vec::new();
    for clause in list.clauses {
        match clause {
            sq::FunctionArgumentClause::JsonNullClause(sq::JsonNullClause::AbsentOnNull) => absent = true,
            sq::FunctionArgumentClause::JsonNullClause(sq::JsonNullClause::NullOnNull) => absent = false,
            sq::FunctionArgumentClause::JsonReturningClause(r) => returning = Some(lower_type(&r.data_type)?),
            sq::FunctionArgumentClause::OrderBy(items) => {
                order_by = items.into_iter().map(lower_order_by_expr).collect::<SqlResult<Vec<_>>>()?;
            }
            other => return Err(unsupported(&format!("{} clause {other}", base.to_uppercase()))),
        }
    }
    let internal = match (base, absent) {
        ("json_object", false) => "__pgmem_json_object",
        ("json_object", true) => "__pgmem_json_object_absent",
        ("json_array", false) => "__pgmem_json_array",
        ("json_array", true) => "__pgmem_json_array_absent",
        ("json_arrayagg", false) => "__pgmem_json_arrayagg",
        ("json_arrayagg", true) => "__pgmem_json_arrayagg_strict",
        ("json_objectagg", false) => "__pgmem_json_objectagg",
        _ => "__pgmem_json_objectagg_strict",
    };
    let mut call = FunctionCall::new(internal, args);
    call.order_by = order_by;
    if let Some(f) = filter {
        call.filter = Some(b(lower_expr(*f)?));
    }
    let e = Expr::Function(Box::new(call));
    Ok(match returning {
        Some(ty) if ty.name != "json" => Expr::Cast { expr: b(e), ty },
        _ => e,
    })
}

fn lower_function(f: sq::Function) -> SqlResult<Expr> {
    let name = object_name(&f.name)?;
    crate::note_function(&f.name, &name);
    let at = crate::name_start(&f.name);
    let written = name.0.join(".");
    let aggregate = f.over.is_none() && pgmem_ir::is_aggregate_function(name.base());
    let e = if aggregate { crate::in_aggregate(|| lower_function_call(f, name)) } else { lower_function_call(f, name) }?;
    // The one call (among equal-named ones) an error about it means: by its structure.
    if crate::collecting()
        && let (Some(at), Expr::Function(call)) = (at, &e)
        && let Some(key) = pgmem_types::node_key(call.as_ref())
    {
        let this = ErrorRef::Keyed(Box::new(ErrorRef::Function(written)), key);
        crate::note_in_clauses(at, |clause| ErrorRef::InClause(clause, Box::new(this.clone())));
        note_ref(this, at);
    }
    Ok(e)
}

/// Notes a table function call (`FROM f(x)`), written `name`, for errors about that call.
pub(crate) fn note_keyed_call(name: &sq::ObjectName, call: &FunctionCall) {
    if crate::collecting()
        && let Some(at) = crate::name_start(name)
        && let Some(key) = pgmem_types::node_key(call)
    {
        note_ref(ErrorRef::Keyed(Box::new(ErrorRef::Function(call.name.0.join("."))), key), at);
    }
}

fn lower_function_call(f: sq::Function, name: pgmem_ir::ObjectName) -> SqlResult<Expr> {
    let base = name.base().to_owned();
    let mut call = FunctionCall { name: name.clone(), ..FunctionCall::new(&base, Vec::new()) };
    call.name = name;
    match f.args {
        sq::FunctionArguments::None => {}
        sq::FunctionArguments::Subquery(q) => {
            if base == "array" {
                return Ok(Expr::ArraySubquery(Box::new(lower_query(*q)?)));
            }
            call.args.push(Expr::Subquery(Box::new(lower_query(*q)?)));
        }
        sq::FunctionArguments::List(list) => {
            call.distinct = matches!(list.duplicate_treatment, Some(sq::DuplicateTreatment::Distinct));
            // SQL/JSON constructors: `JSON_OBJECT(k VALUE v, k : v ... [NULL|ABSENT ON NULL]
            // [RETURNING type])`, `JSON_ARRAY(...)`, `JSON_ARRAYAGG(...)`, `JSON_OBJECTAGG(...)`.
            if matches!(base.as_str(), "json_object" | "json_array" | "json_arrayagg" | "json_objectagg")
                && (base != "json_object"
                    || list.args.is_empty()
                    || list.args.iter().any(|a| matches!(a, sq::FunctionArg::Named { .. } | sq::FunctionArg::ExprNamed { .. }))
                    || !list.clauses.is_empty())
            {
                return lower_json_constructor(&base, list, f.filter, f.over.is_some());
            }
            let mut named: Vec<(String, Expr)> = Vec::new();
            for arg in list.args {
                match arg {
                    sq::FunctionArg::Named { name, arg: sq::FunctionArgExpr::Expr(e), .. }
                    | sq::FunctionArg::ExprNamed { name: sq::Expr::Identifier(name), arg: sq::FunctionArgExpr::Expr(e), .. } => {
                        named.push((ident(&name), lower_expr(e)?));
                    }
                    sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Expr(e)) => {
                        if !named.is_empty() {
                            return Err(SqlError::syntax("positional argument cannot follow named argument"));
                        }
                        call.args.push(lower_expr(e)?);
                    }
                    sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Wildcard) => call.star = true,
                    sq::FunctionArg::Unnamed(sq::FunctionArgExpr::QualifiedWildcard(n)) => {
                        call.args.push(whole_row(&n)?);
                    }
                    _ => return Err(unsupported("named function arguments")),
                }
            }
            if !named.is_empty() {
                (call.args, call.form) = place_named_args(&base, std::mem::take(&mut call.args), named)?;
            }
            // `normalize(x, NFKC)`: the form is a keyword.
            if base == "normalize"
                && let Some(Expr::Column(parts)) = call.args.get(1)
                && let [form] = parts.as_slice()
            {
                call.args[1] = Expr::Literal(Literal::String(form.to_ascii_uppercase()));
            }
            // `VARIADIC arr` (marked by the token rewrite).
            if let Some(Expr::Function(v)) = call.args.last()
                && v.name.base() == crate::VARIADIC_MARKER
                && v.args.len() == 1
                && let Some(Expr::Function(v)) = call.args.pop()
            {
                call.args.extend(v.args);
                call.variadic = true;
            }
            for clause in list.clauses {
                match clause {
                    sq::FunctionArgumentClause::OrderBy(items) => {
                        call.order_by = items.into_iter().map(lower_order_by_expr).collect::<SqlResult<Vec<_>>>()?;
                    }
                    sq::FunctionArgumentClause::Where(e) => call.filter = Some(b(lower_expr(e)?)),
                    other => return Err(unsupported(&format!("function argument clause {other}"))),
                }
            }
        }
    }
    // `ROW(a, b)` is a row constructor, not a function call.
    if base == "row" && call.name.0.len() == 1 && f.filter.is_none() && f.over.is_none() && !call.star {
        return Ok(Expr::Row(row_items(call.args)?));
    }
    if let Some(filter) = f.filter {
        call.filter = Some(b(lower_expr(*filter)?));
    }
    if !f.within_group.is_empty() {
        call.within_group = f.within_group.into_iter().map(lower_order_by_expr).collect::<SqlResult<Vec<_>>>()?;
    }
    call.over = match f.over {
        None => None,
        Some(sq::WindowType::NamedWindow(n)) => {
            let spec = pgmem_ir::WindowSpec { base: Some(ident(&n)), ..Default::default() };
            crate::note_part("window", &spec, Some(n.span.start));
            Some(spec)
        }
        Some(sq::WindowType::WindowSpec(spec)) => Some(lower_window_spec(spec)?),
    };
    Ok(Expr::Function(Box::new(call)))
}

/// Lowers a sqlparser data type to a type name as Postgres would canonicalize it.
pub(crate) fn lower_type(dt: &sq::DataType) -> SqlResult<TypeName> {
    let ty = lower_type_name(dt)?;
    crate::note_type_modifiers(&ty.name, &ty.modifiers);
    Ok(ty)
}

fn lower_type_name(dt: &sq::DataType) -> SqlResult<TypeName> {
    use sq::DataType as D;
    let char_len = |l: &Option<sq::CharacterLength>| match l {
        Some(sq::CharacterLength::IntegerLength { length, .. }) => i64::try_from(*length).map(|n| vec![n]).unwrap_or_default(),
        _ => Vec::new(),
    };
    let exact = |info: &sq::ExactNumberInfo| match info {
        sq::ExactNumberInfo::None => Vec::new(),
        sq::ExactNumberInfo::Precision(p) => vec![i64::try_from(*p).unwrap_or(0)],
        sq::ExactNumberInfo::PrecisionAndScale(p, s) => vec![i64::try_from(*p).unwrap_or(0), *s],
    };
    let simple = |n: &str| TypeName::simple(n);
    Ok(match dt {
        // The binder refuses the modifier of `int4(5)`.
        D::Int4(Some(n)) => TypeName { modifiers: vec![i64::try_from(*n).unwrap_or(i64::MAX)], ..simple("int4") },
        D::Int8(Some(n)) => TypeName { modifiers: vec![i64::try_from(*n).unwrap_or(i64::MAX)], ..simple("int8") },
        D::Int2(Some(n)) => TypeName { modifiers: vec![i64::try_from(*n).unwrap_or(i64::MAX)], ..simple("int2") },
        D::Int(_) | D::Int4(_) | D::Integer(_) => simple("int4"),
        D::BigInt(_) | D::Int8(_) => simple("int8"),
        D::SmallInt(_) | D::Int2(_) => simple("int2"),
        D::Text => simple("text"),
        D::Varchar(l) | D::CharacterVarying(l) | D::CharVarying(l) | D::Nvarchar(l) => {
            TypeName { modifiers: char_len(l), ..simple("varchar") }
        }
        // A bare `char` / `character` is `character(1)`.
        D::Char(l) | D::Character(l) => {
            let modifiers = if l.is_none() { vec![1] } else { char_len(l) };
            TypeName { modifiers, ..simple("bpchar") }
        }
        D::Bool | D::Boolean => simple("bool"),
        D::Real | D::Float4 => simple("float4"),
        D::DoublePrecision | D::Float8 | D::Double(_) | D::Float64 => simple("float8"),
        D::Float(info) => match info {
            sq::ExactNumberInfo::Precision(p) if *p <= 24 => simple("float4"),
            _ => simple("float8"),
        },
        D::Numeric(info) | D::Decimal(info) | D::Dec(info) => TypeName { modifiers: exact(info), ..simple("numeric") },
        D::Uuid => simple("uuid"),
        D::Bytea => simple("bytea"),
        D::Timestamp(p, tz) => {
            let name = if matches!(tz, sq::TimezoneInfo::WithTimeZone | sq::TimezoneInfo::Tz) { "timestamptz" } else { "timestamp" };
            TypeName { modifiers: p.iter().filter_map(|n| i64::try_from(*n).ok()).collect(), ..simple(name) }
        }
        D::Time(p, tz) => TypeName {
            modifiers: p.iter().filter_map(|n| i64::try_from(*n).ok()).collect(),
            ..simple(if matches!(tz, sq::TimezoneInfo::WithTimeZone | sq::TimezoneInfo::Tz) { "timetz" } else { "time" })
        },
        D::Date => simple("date"),
        D::Interval { fields, precision } => {
            let fields = fields.as_ref().and_then(|f| {
                let name = f.to_string().to_ascii_lowercase();
                let (first, last) = name.split_once(" to ").unwrap_or((&name, &name));
                IntervalRange::between(first, last)
            });
            interval_type(fields, *precision)
        }
        D::JSON => simple("json"),
        D::JSONB => simple("jsonb"),
        D::Regclass => simple("regclass"),
        D::TsVector => simple("tsvector"),
        D::TsQuery => simple("tsquery"),
        D::Trigger => simple("trigger"),
        // A bare `bit` is `bit(1)`; `bit varying` has no limit.
        D::Bit(n) => TypeName { modifiers: vec![n.map_or(1, |n| i64::try_from(n).unwrap_or(i64::MAX))], ..simple("bit") },
        D::BitVarying(n) | D::VarBit(n) => {
            TypeName { modifiers: n.iter().filter_map(|n| i64::try_from(*n).ok()).collect(), ..simple("varbit") }
        }
        // The quoted name `"char"` is the internal single-byte type, not character(1).
        D::Custom(name, _)
            if name.0.len() == 1 && name.0[0].as_ident().is_some_and(|i| i.quote_style == Some('"') && i.value == "char") =>
        {
            simple("\"char\"")
        }
        D::Custom(name, mods) => {
            let n = object_name(name)?;
            crate::note_name(ErrorRef::Type, name, &n);
            TypeName {
                name: n.base().to_owned(),
                modifiers: mods.iter().filter_map(|m| m.to_string().parse().ok()).collect(),
                array_dims: 0,
                schema: n.schema().map(str::to_owned),
                schema_added: pgmem_ir::SchemaAdded(false),
                of_field: None,
            }
        }
        D::Array(elem) => {
            let inner = match elem {
                sq::ArrayElemTypeDef::SquareBracket(t, _)
                | sq::ArrayElemTypeDef::AngleBracket(t)
                | sq::ArrayElemTypeDef::Parenthesis(t) => t,
                sq::ArrayElemTypeDef::Qualified(t, _) | sq::ArrayElemTypeDef::ParenthesisNotNull(t) => t,
                sq::ArrayElemTypeDef::None => return Err(SqlError::syntax("array type without element type")),
            };
            let mut t = lower_type_name(inner)?;
            t.array_dims += 1;
            t
        }
        other => return Err(unsupported(&format!("type {other}"))),
    })
}
