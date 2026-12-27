//! The functions and operators of `tsvector` and `tsquery`.

use super::{Resolved, implicit_ok, no_function, resolved, strict};
use crate::eval::EvalCtx;
use crate::plan::{Row, ScalarFn, SrfFn};
use crate::session::Notice;
use crate::tsearch::to_ts::{self, Document};
use crate::tsearch::{dict, matching, parser, rank};
use pgmem_types::jsontext::Node;
use pgmem_types::jsonval::J;
use pgmem_types::tsquery::{Item, Op, Syntax, TsQuery, distance_error};
use pgmem_types::tsvector::{Lexeme, MAX_POSITION, MAX_POSITIONS, Position, TsVector, weight_of};
use pgmem_types::{RegKind, SqlError, SqlResult, Type, Value, code, jsontext, stack, tsvector};

const CONFIG: Type = Type::Reg(RegKind::Config);

fn vector(v: &Value) -> SqlResult<&TsVector> {
    if let Value::TsVector(v) = v { Ok(v) } else { Err(SqlError::internal("tsvector value expected")) }
}

fn query(v: &Value) -> SqlResult<&TsQuery> {
    if let Value::TsQuery(q) = v { Ok(q) } else { Err(SqlError::internal("tsquery value expected")) }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// The elements of an array of any number of dimensions.
fn elements(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(items) | Value::BoundedArray(_, items) => {
            items.iter().flat_map(|i| if matches!(i, Value::Array(_)) { elements(i) } else { vec![i] }).collect()
        }
        _ => Vec::new(),
    }
}

/// `getTSCurrentConfig`.
fn current_config(ctx: &EvalCtx) -> SqlResult<Value> {
    let name = ctx.state.setting(ctx.env, "default_text_search_config").unwrap_or_default();
    crate::reg::text_search_object(&name, RegKind::Config)
}

fn object_name(v: &Value, kind: RegKind) -> SqlResult<&'static str> {
    let oid = match v {
        Value::Oid(o) | Value::Reg(_, o, _) => *o,
        _ => 0,
    };
    let what = if kind == RegKind::Config { "configuration" } else { "dictionary" };
    crate::reg::text_search_name(kind, oid).ok_or_else(|| SqlError::internal(format!("cache lookup failed for text search {what} {oid}")))
}

fn notice(ctx: &EvalCtx, message: String) {
    ctx.state.notices.borrow_mut().push(Notice { severity: "NOTICE", code: "00000", message });
}

fn report_too_long(ctx: &EvalCtx, times: usize) {
    for _ in 0..times {
        ctx.state.notices.borrow_mut().push(Notice {
            severity: "NOTICE",
            code: code::PROGRAM_LIMIT_EXCEEDED,
            message: "word is too long to be indexed".to_owned(),
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Documents
// ---------------------------------------------------------------------------------------------

/// Which values of a json document are searched (`jti*`).
#[derive(Clone, Copy, Default)]
struct Parts {
    strings: bool,
    numbers: bool,
    booleans: bool,
    keys: bool,
}

const STRINGS: Parts = Parts { strings: true, numbers: false, booleans: false, keys: false };

/// `parse_jsonb_index_flags`.
fn parts(flags: &Value) -> SqlResult<Parts> {
    const HINT: &str = "Possible values are: \"string\", \"numeric\", \"boolean\", \"key\", and \"all\".";
    let invalid = |message: String| SqlError::new(code::INVALID_PARAMETER_VALUE, message);
    let Value::Jsonb(flags) = flags else { return Err(SqlError::internal("jsonb value expected")) };
    let list = match flags.as_value() {
        J::Array(items) => items.as_slice(),
        J::Object(_) => return Err(invalid("wrong flag type, only arrays and scalars are allowed".to_owned())),
        scalar => std::slice::from_ref(scalar),
    };
    let mut out = Parts::default();
    for flag in list {
        let name = flag.as_str().ok_or_else(|| invalid("flag array element is not a string".to_owned()).with_hint(HINT))?;
        match name.to_ascii_lowercase().as_str() {
            "all" => out = Parts { strings: true, numbers: true, booleans: true, keys: true },
            "key" => out.keys = true,
            "string" => out.strings = true,
            "numeric" => out.numbers = true,
            "boolean" => out.booleans = true,
            _ => return Err(invalid(format!("wrong flag in flag array: \"{name}\"")).with_hint(HINT)),
        }
    }
    Ok(out)
}

fn add_jsonb(document: &mut Document, value: &J, parts: Parts) -> SqlResult<()> {
    stack::check()?;
    match value {
        J::Object(members) => members.iter().try_for_each(|(k, v)| {
            if parts.keys {
                document.add(k)?;
            }
            add_jsonb(document, v, parts)
        }),
        J::Array(items) => items.iter().try_for_each(|v| add_jsonb(document, v, parts)),
        J::String(s) if parts.strings => document.add(s),
        J::Number(n) if parts.numbers => document.add(&n.to_string()),
        J::Bool(b) if parts.booleans => document.add(if *b { "true" } else { "false" }),
        _ => Ok(()),
    }
}

fn add_json(document: &mut Document, value: &Node, parts: Parts) -> SqlResult<()> {
    stack::check()?;
    match value {
        Node::Object { members, .. } => members.iter().try_for_each(|(k, v)| {
            if parts.keys {
                document.add(k)?;
            }
            add_json(document, v, parts)
        }),
        Node::Array { items, .. } => items.iter().try_for_each(|v| add_json(document, v, parts)),
        Node::String { value, .. } if parts.strings => document.add(value),
        Node::Number { text } if parts.numbers => document.add(text),
        Node::Bool { text, .. } if parts.booleans => document.add(text),
        _ => Ok(()),
    }
}

fn make_vector(ctx: &EvalCtx, config: &Value, document: &Value, parts: Parts) -> SqlResult<Value> {
    let mut out = Document::new(object_name(config, RegKind::Config)?);
    match document {
        Value::Jsonb(j) => add_jsonb(&mut out, j.as_value(), parts)?,
        Value::Json(s) => add_json(&mut out, &jsontext::parse(s)?, parts)?,
        other => out.add(text(other))?,
    }
    report_too_long(ctx, out.too_long);
    out.into_vector().map(Value::TsVector)
}

fn make_query(ctx: &EvalCtx, config: &Value, terms: &Value, syntax: Syntax, join: Op) -> SqlResult<Value> {
    let made = to_ts::query(object_name(config, RegKind::Config)?, text(terms), syntax, join)?;
    report_too_long(ctx, made.too_long);
    if let Some(message) = made.parsed.notice {
        notice(ctx, message);
    }
    Ok(Value::TsQuery(made.parsed.query))
}

// ---------------------------------------------------------------------------------------------
// tsvector
// ---------------------------------------------------------------------------------------------

/// `parse_weight`: a letter, given as a `"char"`.
fn weight_arg(v: &Value) -> SqlResult<u8> {
    let given = text(v);
    given.chars().next().and_then(weight_of).ok_or_else(|| {
        let byte = given.bytes().next().unwrap_or(0);
        let shown = if byte.is_ascii_graphic() || byte == b' ' { char::from(byte).to_string() } else { format!("\\{byte:03o}") };
        SqlError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized weight: \"{shown}\""))
    })
}

fn set_weight(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (mut out, weight) = (vector(&a[0])?.clone(), weight_arg(&a[1])?);
    for l in &mut out.0 {
        l.positions.iter_mut().for_each(|p| *p = p.with_weight(weight));
    }
    Ok(Value::TsVector(out))
}

fn set_weight_of(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (mut out, weight) = (vector(&a[0])?.clone(), weight_arg(&a[1])?);
    for word in elements(&a[2]).into_iter().filter_map(Value::as_str) {
        if let Some(i) = out.find(word) {
            out.0[i].positions.iter_mut().for_each(|p| *p = p.with_weight(weight));
        }
    }
    Ok(Value::TsVector(out))
}

fn strip(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let strip = |l: &Lexeme| Lexeme { word: l.word.clone(), positions: Vec::new() };
    Ok(Value::TsVector(TsVector(vector(&a[0])?.0.iter().map(strip).collect())))
}

fn delete(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let words: Vec<&str> = match &a[1] {
        Value::Text(s) => vec![s],
        array => elements(array).into_iter().filter_map(Value::as_str).collect(),
    };
    let keep = vector(&a[0])?.0.iter().filter(|l| !words.contains(&l.word.as_str()));
    Ok(Value::TsVector(TsVector(keep.cloned().collect())))
}

fn filter(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let mut mask = 0u8;
    for w in elements(&a[1]) {
        if w.is_null() {
            return Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "weight array may not contain nulls"));
        }
        mask |= 1 << weight_arg(w)?;
    }
    let kept = vector(&a[0])?.0.iter().filter_map(|l| {
        let positions: Vec<Position> = l.positions.iter().copied().filter(|p| mask >> p.weight() & 1 == 1).collect();
        (!positions.is_empty()).then(|| Lexeme { word: l.word.clone(), positions })
    });
    Ok(Value::TsVector(TsVector(kept.collect())))
}

fn to_array(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Array(vector(&a[0])?.0.iter().map(|l| Value::Text(l.word.clone())).collect()))
}

fn from_array(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let lexeme = |v: &Value| match v.as_str() {
        None => Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "lexeme array may not contain nulls")),
        Some("") => Err(SqlError::new("2200F", "lexeme array may not contain empty strings")),
        Some(s) => tsvector::check_length(s).map(|()| Lexeme { word: s.to_owned(), positions: Vec::new() }),
    };
    let lexemes = elements(&a[0]).into_iter().map(lexeme).collect::<SqlResult<Vec<_>>>()?;
    TsVector::from_lexemes(lexemes).map(Value::TsVector)
}

/// `||`: the positions of the second vector go on after the last one of the first.
fn concat(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (left, right) = (vector(&a[0])?, vector(&a[1])?);
    let last = left.0.iter().flat_map(|l| &l.positions).map(|p| p.pos()).max().unwrap_or(0);
    let mut out = left.clone();
    for l in &right.0 {
        let index = match out.0.binary_search_by(|o| o.word.as_bytes().cmp(l.word.as_bytes())) {
            Ok(i) => i,
            Err(i) => {
                out.0.insert(i, Lexeme { word: l.word.clone(), positions: Vec::new() });
                i
            }
        };
        let positions = &mut out.0[index].positions;
        for p in &l.positions {
            if positions.len() >= MAX_POSITIONS || positions.last().is_some_and(|p| p.pos() == MAX_POSITION - 1) {
                break;
            }
            positions.push(Position::new(usize::from(p.pos()) + usize::from(last), p.weight()));
        }
    }
    out.checked().map(Value::TsVector)
}

fn length(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Int4(i32::try_from(vector(&a[0])?.0.len()).unwrap_or(i32::MAX)))
}

/// `unnest(tsvector)`: each lexeme, its positions and their weights.
fn unnest(a: &[Value], _: &EvalCtx) -> SqlResult<Vec<Row>> {
    let Value::TsVector(v) = &a[0] else { return Ok(Vec::new()) };
    let row = |l: &Lexeme| {
        if l.positions.is_empty() {
            return vec![Value::Text(l.word.clone()), Value::Null, Value::Null];
        }
        let positions = l.positions.iter().map(|p| Value::Int2(p.pos().cast_signed())).collect();
        let weights = l.positions.iter().map(|p| Value::Text(["D", "C", "B", "A"][usize::from(p.weight())].to_owned())).collect();
        vec![Value::Text(l.word.clone()), Value::Array(positions), Value::Array(weights)]
    };
    Ok(v.0.iter().map(row).collect())
}

// ---------------------------------------------------------------------------------------------
// tsquery
// ---------------------------------------------------------------------------------------------

fn join(a: &[Value], op: Op, distance: u16) -> SqlResult<Value> {
    Ok(Value::TsQuery(query(&a[0])?.clone().join(op, distance, query(&a[1])?.clone())))
}

fn phrase(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let distance = a.get(2).and_then(Value::as_i64).unwrap_or(1);
    let distance = u16::try_from(distance).ok().filter(|d| *d <= MAX_POSITION).ok_or_else(distance_error)?;
    join(a, Op::Phrase, distance)
}

fn negate(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::TsQuery(query(&a[0])?.clone().negated()))
}

fn numnode(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Int4(i32::try_from(query(&a[0])?.0.len()).unwrap_or(i32::MAX)))
}

fn querytree(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    query(&a[0])?.index_part().map(Value::Text)
}

/// `@>`: the first query has every word of the second.
fn contains(a: &Value, b: &Value) -> SqlResult<Value> {
    let a = query(a)?;
    Ok(Value::Bool(query(b)?.operands().all(|o| a.0.iter().any(|i| matches!(i, Item::Operand(p) if p.word == o.word)))))
}

fn is_match(v: &Value, q: &Value) -> SqlResult<Value> {
    matching::matches(query(q)?, vector(v)?).map(Value::Bool)
}

/// `text @@ tsquery`.
fn text_match(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    is_match(&make_vector(ctx, &current_config(ctx)?, &a[0], STRINGS)?, &a[1])
}

/// `text @@ text`: the second one is plain text too.
fn texts_match(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let config = current_config(ctx)?;
    let document = make_vector(ctx, &config, &a[0], STRINGS)?;
    is_match(&document, &make_query(ctx, &config, &a[1], Syntax::Plain, Op::And)?)
}

/// `getWeights`.
fn rank_weights(v: &Value) -> SqlResult<[f32; 4]> {
    let error = |code, what: &str| SqlError::new(code, format!("array of weight {what}"));
    let items = match v {
        Value::Array(items) | Value::BoundedArray(_, items) if !items.is_empty() && !matches!(items[0], Value::Array(_)) => items,
        _ => return Err(error(code::ARRAY_SUBSCRIPT_ERROR, "must be one-dimensional")),
    };
    if items.len() < 4 {
        return Err(error(code::ARRAY_SUBSCRIPT_ERROR, "is too short"));
    }
    let numbers = items.iter().map(|i| if let Value::Float4(f) = i { Some(*f) } else { None }).collect::<Option<Vec<f32>>>();
    rank::weights(&numbers.ok_or_else(|| error(code::NULL_VALUE_NOT_ALLOWED, "must not contain nulls"))?)
}

/// The arguments of `ts_rank` and `ts_rank_cd`: weights and normalization are optional.
fn rank_args(a: &[Value]) -> SqlResult<([f32; 4], &TsVector, &TsQuery, i32)> {
    let (weights, rest) = match a {
        [Value::TsVector(_), ..] => (rank::DEFAULT_WEIGHTS, a),
        [weights, rest @ ..] => (rank_weights(weights)?, rest),
        [] => (rank::DEFAULT_WEIGHTS, a),
    };
    let method = if let Some(Value::Int4(n)) = rest.get(2) { *n } else { 0 };
    Ok((weights, vector(&rest[0])?, query(&rest[1])?, method))
}

fn ts_rank(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (weights, vector, query, method) = rank_args(a)?;
    Ok(Value::Float4(rank::rank(&weights, vector, query, method)))
}

fn ts_rank_cd(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (weights, vector, query, method) = rank_args(a)?;
    rank::rank_cd(&weights, vector, query, method).map(Value::Float4)
}

fn lexize(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let lexeme = dict::lexize(object_name(&a[0], RegKind::Dictionary)?, text(&a[1]))?;
    Ok(Value::Array(lexeme.into_iter().map(Value::Text).collect()))
}

// ---------------------------------------------------------------------------------------------
// The parser
// ---------------------------------------------------------------------------------------------

fn check_parser(v: &Value) -> SqlResult<()> {
    match v {
        Value::Oid(3722) => Ok(()),
        Value::Oid(o) => Err(SqlError::internal(format!("cache lookup failed for text search parser {o}"))),
        v if matches!(text(v), "default" | "pg_catalog.default") => Ok(()),
        v => Err(SqlError::new(code::UNDEFINED_OBJECT, format!("text search parser \"{}\" does not exist", text(v)))),
    }
}

fn ts_parse(a: &[Value], _: &EvalCtx) -> SqlResult<Vec<Row>> {
    if a.iter().any(Value::is_null) {
        return Ok(Vec::new());
    }
    check_parser(&a[0])?;
    Ok(parser::tokens(text(&a[1])).into_iter().map(|(t, s)| vec![Value::Int4(t as i32), Value::Text(s.to_owned())]).collect())
}

fn ts_token_type(a: &[Value], _: &EvalCtx) -> SqlResult<Vec<Row>> {
    if a[0].is_null() {
        return Ok(Vec::new());
    }
    check_parser(&a[0])?;
    let row = |(id, (alias, description)): (i32, &(&str, &str))| {
        vec![Value::Int4(id), Value::Text((*alias).to_owned()), Value::Text((*description).to_owned())]
    };
    Ok((1..).zip(parser::TOKEN_TYPES).map(row).collect())
}

/// The output columns of the set-returning functions here.
pub fn srf_column_names(name: &str) -> Option<&'static [&'static str]> {
    match name {
        UNNEST => Some(&["lexeme", "positions", "weights"]),
        "ts_parse" => Some(&["tokid", "token"]),
        "ts_token_type" => Some(&["tokid", "alias", "description"]),
        _ => None,
    }
}

/// The name a select-list call of `unnest(tsvector)` keeps, to tell it from the other `unnest`s.
pub const UNNEST: &str = "unnest(tsvector)";

/// Resolves a set-returning function here; `None` for arguments it does not take, which a user
/// function of the same name may.
pub fn resolve_srf(name: &str, args: &[Type]) -> Option<super::array::SrfResolution> {
    use Type::{Int2, Int4, Oid, Text, TsVector};
    // The parser, by name or by OID.
    let parser = |t: &Type| [Text, Oid].into_iter().find(|p| implicit_ok(t, p));
    let (outs, params, f): (_, _, SrfFn) = match (name, args) {
        ("unnest", [TsVector]) | (UNNEST, _) => (vec![Text, Type::array_of(Int2), Type::array_of(Text)], vec![TsVector], unnest),
        ("ts_parse", [p, t]) if implicit_ok(t, &Text) => (vec![Int4, Text], vec![parser(p)?, Text], ts_parse),
        ("ts_token_type", [p]) => (vec![Int4, Text, Text], vec![parser(p)?], ts_token_type),
        _ => return None,
    };
    Some((outs, params, f))
}

// ---------------------------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------------------------

/// What the names of the calls that read `default_text_search_config` start with. They are
/// stable; with a configuration as an argument the same functions are immutable.
const DEFAULT_CONFIG: &str = "default config: ";

/// Whether a call reads `default_text_search_config`.
pub fn uses_default_config(func: &crate::plan::Func) -> bool {
    func.name.starts_with(DEFAULT_CONFIG)
}

/// Whether a call here is immutable; `None` if the function is not one of those with an overload
/// that is not.
pub fn is_immutable(func: &crate::plan::Func) -> Option<bool> {
    if uses_default_config(func) {
        return Some(false);
    }
    matches!(
        func.name,
        "to_tsvector"
            | "json_to_tsvector"
            | "jsonb_to_tsvector"
            | "to_tsquery"
            | "plainto_tsquery"
            | "phraseto_tsquery"
            | "websearch_to_tsquery"
    )
    .then_some(true)
}

/// A function that takes a configuration first, or uses the default one: its name in both forms.
macro_rules! configured {
    ($name:literal, $args:ident, $f:expr) => {{
        fn with_config(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
            let f: fn(&EvalCtx, &Value, &[Value]) -> SqlResult<Value> = $f;
            f(ctx, &a[0], &a[1..])
        }
        fn with_default(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
            let f: fn(&EvalCtx, &Value, &[Value]) -> SqlResult<Value> = $f;
            f(ctx, &current_config(ctx)?, a)
        }
        return configured($name, $args, strict($name, with_config), strict(concat!("default config: ", $name), with_default));
    }};
}

/// Resolves a function with an optional configuration.
fn configured(name: &str, args: &[Type], with: super::Func, without: super::Func) -> SqlResult<Option<Resolved>> {
    use Type::{Json, Jsonb, Text};
    let params: &[&[Type]] = match name {
        "to_tsvector" => &[&[Text], &[Json], &[Jsonb]],
        "json_to_tsvector" => &[&[Json, Jsonb]],
        "jsonb_to_tsvector" => &[&[Jsonb, Jsonb]],
        _ => &[&[Text]],
    };
    let ret = if name.ends_with("tsvector") { Type::TsVector } else { Type::TsQuery };
    let fits = |args: &[Type]| params.iter().find(|p| all_ok(args, p)).map(|p| p.to_vec());
    if let Some(types) = fits(args) {
        return resolved(without, types, ret);
    }
    if let [config, rest @ ..] = args
        && implicit_ok(config, &CONFIG)
        && let Some(mut types) = fits(rest)
    {
        types.insert(0, CONFIG);
        return resolved(with, types, ret);
    }
    Err(no_function(name, args))
}

fn all_ok(args: &[Type], params: &[Type]) -> bool {
    args.len() == params.len() && args.iter().zip(params).all(|(a, p)| implicit_ok(a, p))
}

pub fn resolve(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    use Type::{Bool, Char, Float4, Int4, Text, TsQuery, TsVector};
    let texts = Type::array_of(Text);
    let pick = |overloads: Vec<(Vec<Type>, Type, ScalarFn)>, func: &'static str| {
        let found = overloads.into_iter().find(|(params, ..)| all_ok(args, params));
        let (params, ret, f) = found.ok_or_else(|| no_function(name, args))?;
        resolved(strict(func, f), params, ret)
    };
    match name {
        "to_tsvector" => configured!("to_tsvector", args, |c, config, a| make_vector(c, config, &a[0], STRINGS)),
        "json_to_tsvector" => configured!("json_to_tsvector", args, |c, config, a| make_vector(c, config, &a[0], parts(&a[1])?)),
        "jsonb_to_tsvector" => configured!("jsonb_to_tsvector", args, |c, config, a| make_vector(c, config, &a[0], parts(&a[1])?)),
        "to_tsquery" => {
            configured!("to_tsquery", args, |c, config, a| make_query(c, config, &a[0], Syntax::Standard, Op::Phrase))
        }
        "plainto_tsquery" => {
            configured!("plainto_tsquery", args, |c, config, a| make_query(c, config, &a[0], Syntax::Plain, Op::And))
        }
        "phraseto_tsquery" => {
            configured!("phraseto_tsquery", args, |c, config, a| make_query(c, config, &a[0], Syntax::Plain, Op::Phrase))
        }
        "websearch_to_tsquery" => {
            configured!("websearch_to_tsquery", args, |c, config, a| make_query(c, config, &a[0], Syntax::Web, Op::Phrase))
        }
        "get_current_ts_config" => pick(vec![(vec![], CONFIG, |_, c| current_config(c))], "get_current_ts_config"),
        "length" if args == [TsVector] => pick(vec![(vec![TsVector], Int4, length)], "length"),
        "setweight" => {
            pick(vec![(vec![TsVector, Char], TsVector, set_weight), (vec![TsVector, Char, texts], TsVector, set_weight_of)], "setweight")
        }
        "strip" => pick(vec![(vec![TsVector], TsVector, strip)], "strip"),
        "ts_delete" => pick(vec![(vec![TsVector, Text], TsVector, delete), (vec![TsVector, texts], TsVector, delete)], "ts_delete"),
        "ts_filter" => pick(vec![(vec![TsVector, Type::array_of(Char)], TsVector, filter)], "ts_filter"),
        "tsvector_to_array" => pick(vec![(vec![TsVector], texts, to_array)], "tsvector_to_array"),
        "array_to_tsvector" => pick(vec![(vec![texts], TsVector, from_array)], "array_to_tsvector"),
        "tsvector_concat" => pick(vec![(vec![TsVector, TsVector], TsVector, concat)], "tsvector_concat"),
        "ts_match_vq" => pick(vec![(vec![TsVector, TsQuery], Bool, |a, _| is_match(&a[0], &a[1]))], "ts_match_vq"),
        "ts_match_qv" => pick(vec![(vec![TsQuery, TsVector], Bool, |a, _| is_match(&a[1], &a[0]))], "ts_match_qv"),
        "numnode" => pick(vec![(vec![TsQuery], Int4, numnode)], "numnode"),
        "querytree" => pick(vec![(vec![TsQuery], Text, querytree)], "querytree"),
        "tsquery_and" => pick(vec![(vec![TsQuery, TsQuery], TsQuery, |a, _| join(a, Op::And, 0))], "tsquery_and"),
        "tsquery_or" => pick(vec![(vec![TsQuery, TsQuery], TsQuery, |a, _| join(a, Op::Or, 0))], "tsquery_or"),
        "tsquery_not" => pick(vec![(vec![TsQuery], TsQuery, negate)], "tsquery_not"),
        "tsquery_phrase" => {
            pick(vec![(vec![TsQuery, TsQuery], TsQuery, phrase), (vec![TsQuery, TsQuery, Int4], TsQuery, phrase)], "tsquery_phrase")
        }
        "ts_lexize" => pick(vec![(vec![Type::Reg(RegKind::Dictionary), Text], texts, lexize)], "ts_lexize"),
        "ts_rank" | "ts_rank_cd" => {
            let (func, f): (_, ScalarFn) = if name == "ts_rank" { ("ts_rank", ts_rank) } else { ("ts_rank_cd", ts_rank_cd) };
            let weights = Type::array_of(Float4);
            pick(
                vec![
                    (vec![TsVector, TsQuery], Float4, f),
                    (vec![TsVector, TsQuery, Int4], Float4, f),
                    (vec![weights.clone(), TsVector, TsQuery], Float4, f),
                    (vec![weights, TsVector, TsQuery, Int4], Float4, f),
                ],
                func,
            )
        }
        _ => Ok(None),
    }
}

/// The operand and result types of an operator here, unknown operands included.
pub fn operator_types(op: &str, l: &Type, r: &Type) -> Option<(Type, Type, Type)> {
    use Type::{Bool, Text, TsQuery, TsVector, Unknown};
    let either = |t: &Type| (l == t || *l == Unknown) && (r == t || *r == Unknown) && (l == t || r == t);
    let texty = |t: &Type| t.is_string() || *t == Unknown;
    match op {
        "@@" | "@@@" => match (l, r) {
            (TsVector, TsQuery | Unknown) => Some((TsVector, TsQuery, Bool)),
            (TsQuery, TsVector | Unknown) | (Unknown, TsVector) => Some((TsQuery, TsVector, Bool)),
            // An unknown operand is rather a text, if there is an operator for it.
            (l, TsQuery) if op == "@@" && texty(l) => Some((Text, TsQuery, Bool)),
            (Unknown, TsQuery) => Some((TsVector, TsQuery, Bool)),
            (l, r) if op == "@@" && texty(l) && texty(r) => Some((Text, Text, Bool)),
            _ => None,
        },
        "||" if either(&TsVector) => Some((TsVector, TsVector, TsVector)),
        "||" | "&&" | "<->" if either(&TsQuery) => Some((TsQuery, TsQuery, TsQuery)),
        "@>" | "<@" if either(&TsQuery) => Some((TsQuery, TsQuery, Bool)),
        _ => None,
    }
}

pub fn resolve_operator(op: &str, l: &Type, r: &Type) -> SqlResult<Option<Resolved>> {
    let Some((lt, rt, ret)) = operator_types(op, l, r) else { return Ok(None) };
    let func = match (op, &lt, &rt) {
        ("@@", Type::Text, Type::TsQuery) => strict("default config: @@", text_match),
        ("@@", Type::Text, _) => strict("default config: @@", texts_match),
        ("@@" | "@@@", Type::TsVector, _) => strict("@@", |a, _| is_match(&a[0], &a[1])),
        ("@@" | "@@@", ..) => strict("@@", |a, _| is_match(&a[1], &a[0])),
        ("||", Type::TsVector, _) => strict("||", concat),
        ("||", ..) => strict("||", |a, _| join(a, Op::Or, 0)),
        ("&&", ..) => strict("&&", |a, _| join(a, Op::And, 0)),
        ("<->", ..) => strict("<->", phrase),
        ("@>", ..) => strict("@>", |a, _| contains(&a[0], &a[1])),
        _ => strict("<@", |a, _| contains(&a[1], &a[0])),
    };
    resolved(func, vec![lt, rt], ret)
}

/// `!!`.
pub fn resolve_not(t: &Type) -> SqlResult<Resolved> {
    if !matches!(t, Type::TsQuery | Type::Unknown) {
        return Err(super::no_operator("!!", None, t));
    }
    Ok(Resolved { func: strict("!!", negate), args: vec![Type::TsQuery], ret: Type::TsQuery })
}
