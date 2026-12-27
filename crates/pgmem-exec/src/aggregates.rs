//! User-defined aggregates: `CREATE AGGREGATE` (`DefineAggregate` in `aggregatecmds.c` and
//! `AggregateCreate` in `pg_aggregate.c`). They are functions of the catalog with a
//! [`AggregateDef`]; [`call`] binds and runs calls of them.

pub(crate) mod call;

use crate::catalog_views::{BuiltinProc, builtin_procs};
use crate::functions::{resolve_param_type, signature};
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{
    AggregateDef, AggregateSteps, ArgMode, Catalog, FuncArg, FuncReturn, FunctionDef, INTERNAL_LANGUAGE, MovingAggregate, Oid,
};
use pgmem_ir as ir;
use pgmem_ir::AggregateOption as Value;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::sync::Arc;

/// `FUNC_MAX_ARGS`.
const MAX_ARGS: usize = 100;

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_FUNCTION_DEFINITION, message)
}

/// The options of one implementation: of plain calls, or of moving aggregates (`ms...`).
#[derive(Default)]
struct StepOptions<'a> {
    transition: Option<ir::ObjectName>,
    finish: Option<ir::ObjectName>,
    finish_extra: bool,
    finish_modify: Option<char>,
    state: Option<&'a Value>,
    space: i32,
    initial: Option<String>,
}

#[derive(Default)]
struct Options<'a> {
    plain: StepOptions<'a>,
    moving: StepOptions<'a>,
    inverse: Option<ir::ObjectName>,
    combine: Option<ir::ObjectName>,
    serialize: bool,
    deserialize: bool,
    sort_operator: Option<ir::ObjectName>,
    base: Option<&'a Value>,
    hypothetical: bool,
    parallel: Option<String>,
}

/// `defGetString`.
fn text(name: &str, value: Option<&Value>) -> SqlResult<String> {
    match value {
        Some(Value::Text(s)) => Ok(s.clone()),
        Some(Value::Name(n)) => Ok(n.0.join(".")),
        Some(Value::Type(t)) => Ok(t.name.clone()),
        None => Err(SqlError::syntax(format!("{name} requires a parameter"))),
    }
}

/// `defGetQualifiedName`.
fn qualified(name: &str, value: Option<&Value>) -> SqlResult<ir::ObjectName> {
    match value {
        Some(Value::Name(n)) => Ok(n.clone()),
        other => Ok(ir::ObjectName(vec![text(name, other)?])),
    }
}

/// `defGetBoolean`.
fn boolean(name: &str, value: Option<&Value>) -> SqlResult<bool> {
    let Some(value) = value else { return Ok(true) };
    match text(name, Some(value))?.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(SqlError::syntax(format!("{name} requires a Boolean value"))),
    }
}

/// `defGetInt32`.
fn integer(name: &str, value: Option<&Value>) -> SqlResult<i32> {
    text(name, value)?.parse().map_err(|_| SqlError::syntax(format!("{name} requires an integer value")))
}

/// `extractModify`.
fn modify(name: &str, value: Option<&Value>) -> SqlResult<char> {
    match text(name, value)?.as_str() {
        "read_only" => Ok('r'),
        "shareable" => Ok('s'),
        "read_write" => Ok('w'),
        _ => Err(SqlError::syntax(format!("parameter \"{name}\" must be READ_ONLY, SHAREABLE, or READ_WRITE"))),
    }
}

impl<'a> Options<'a> {
    fn read(ca: &'a ir::CreateAggregate, notices: &mut Vec<Notice>) -> SqlResult<Options<'a>> {
        let ordered = ca.args.as_ref().is_some_and(|a| a.direct.is_some());
        let mut o = Options::default();
        for (name, value) in &ca.options {
            let (n, v) = (name.as_str(), value.as_ref());
            match n {
                "sfunc" | "sfunc1" => o.plain.transition = Some(qualified(n, v)?),
                "finalfunc" => o.plain.finish = Some(qualified(n, v)?),
                "combinefunc" => o.combine = Some(qualified(n, v)?),
                "serialfunc" => o.serialize = true,
                "deserialfunc" => o.deserialize = true,
                "msfunc" => o.moving.transition = Some(qualified(n, v)?),
                "minvfunc" => o.inverse = Some(qualified(n, v)?),
                "mfinalfunc" => o.moving.finish = Some(qualified(n, v)?),
                "finalfunc_extra" => o.plain.finish_extra = boolean(n, v)?,
                "mfinalfunc_extra" => o.moving.finish_extra = boolean(n, v)?,
                "finalfunc_modify" => o.plain.finish_modify = Some(modify(n, v)?),
                "mfinalfunc_modify" => o.moving.finish_modify = Some(modify(n, v)?),
                "sortop" => o.sort_operator = Some(qualified(n, v)?),
                "basetype" => o.base = v,
                "hypothetical" => {
                    o.hypothetical |= boolean(n, v)?;
                    if o.hypothetical && !ordered {
                        return Err(invalid("only ordered-set aggregates can be hypothetical"));
                    }
                }
                "stype" | "stype1" => o.plain.state = v,
                "sspace" => o.plain.space = integer(n, v)?,
                "mstype" => o.moving.state = v,
                "msspace" => o.moving.space = integer(n, v)?,
                "initcond" | "initcond1" => o.plain.initial = Some(text(n, v)?),
                "minitcond" => o.moving.initial = Some(text(n, v)?),
                "parallel" => o.parallel = Some(text(n, v)?),
                _ => notices.push(Notice {
                    severity: "WARNING",
                    code: "42601",
                    message: format!("aggregate attribute \"{name}\" not recognized"),
                }),
            }
        }
        o.check()?;
        Ok(o)
    }

    /// Which options need which.
    fn check(&self) -> SqlResult<()> {
        if self.plain.state.is_none() {
            return Err(invalid("aggregate stype must be specified"));
        }
        if self.plain.transition.is_none() {
            return Err(invalid("aggregate sfunc must be specified"));
        }
        let m = &self.moving;
        if m.state.is_some() {
            for (given, name) in [(m.transition.is_some(), "msfunc"), (self.inverse.is_some(), "minvfunc")] {
                if !given {
                    return Err(invalid(format!("aggregate {name} must be specified when mstype is specified")));
                }
            }
            return Ok(());
        }
        for (given, name) in [
            (m.transition.is_some(), "msfunc"),
            (self.inverse.is_some(), "minvfunc"),
            (m.finish.is_some(), "mfinalfunc"),
            (m.space != 0, "msspace"),
            (m.initial.is_some(), "minitcond"),
        ] {
            if given {
                return Err(invalid(format!("aggregate {name} must not be specified without mstype")));
            }
        }
        Ok(())
    }
}

/// Whether `name` is a polymorphic pseudo-type (which pgmem's functions do not take either).
fn polymorphic(name: &str) -> bool {
    name.starts_with("any")
}

/// The type an option names.
fn option_type(cat: &Catalog, value: &Value) -> SqlResult<Type> {
    let named;
    let t = match value {
        Value::Type(t) => t,
        other => {
            named = ir::TypeName::simple(text("stype", Some(other))?);
            &named
        }
    };
    Ok(crate::bind::resolve_type_name(cat, t)?.0)
}

/// The type of the state.
fn state_type(cat: &Catalog, value: &Value) -> SqlResult<Type> {
    if let Value::Type(t) = value
        && t.array_dims == 0
        && t.schema.as_deref().is_none_or(|s| s == "pg_catalog")
    {
        if t.name == "internal" || polymorphic(&t.name) {
            return Err(SqlError::feature_not_supported(format!("pgmem does not support aggregates with transition type {}", t.name)));
        }
        if matches!(t.name.as_str(), "trigger" | "event_trigger" | "void" | "record" | "cstring" | "unknown") {
            return Err(invalid(format!("aggregate transition data type cannot be {}", t.name)));
        }
    }
    option_type(cat, value)
}

/// The arguments, from the list before the options or from `basetype`.
fn arguments(cat: &Catalog, ca: &ir::CreateAggregate, base: Option<&Value>) -> SqlResult<Vec<FuncArg>> {
    let Some(list) = &ca.args else {
        let base = base.ok_or_else(|| invalid("aggregate input type must be specified"))?;
        if text("basetype", Some(base))?.eq_ignore_ascii_case("any") {
            return Ok(Vec::new());
        }
        return Ok(vec![FuncArg { name: None, ty: option_type(cat, base)?, mode: ArgMode::In, default: None }]);
    };
    if base.is_some() {
        return Err(invalid("basetype is redundant with aggregate input type specification"));
    }
    let mut args: Vec<FuncArg> = Vec::with_capacity(list.args.len());
    for a in &list.args {
        if a.ty.schema.is_none() && polymorphic(&a.ty.name) {
            return Err(SqlError::feature_not_supported(format!("pgmem does not support aggregates over {}", a.ty.name)));
        }
        let ty = resolve_param_type(cat, &a.ty)?;
        let mode = crate::functions::arg_mode(a.mode);
        if matches!(mode, ArgMode::Out | ArgMode::InOut) {
            return Err(SqlError::feature_not_supported("aggregates cannot have output arguments"));
        }
        // Of an ordered-set aggregate, both lists can end in the same VARIADIC argument.
        if args.last().is_some_and(|last| last.mode == ArgMode::Variadic) && list.direct != Some(args.len()) {
            return Err(invalid("VARIADIC parameter must be the last input parameter"));
        }
        if mode == ArgMode::Variadic && ty.element().is_none() {
            return Err(invalid("VARIADIC parameter must be an array"));
        }
        if let Some(name) = a.name.as_ref().filter(|n| args.iter().any(|b| b.name.as_ref() == Some(n))) {
            return Err(invalid(format!("parameter name \"{name}\" used more than once")));
        }
        args.push(FuncArg { name: a.name.clone(), ty, mode, default: None });
    }
    Ok(args)
}

/// A function that an aggregate calls: what `lookup_agg_function` finds.
struct Found {
    oid: Oid,
    returns: Type,
    strict: bool,
    /// Its input types, for messages.
    inputs: Vec<Type>,
    returns_set: bool,
    user: Option<Arc<FunctionDef>>,
}

/// The builtin function `p` for arguments of `types`: its polymorphic parameters stand for types.
fn builtin_candidate(p: &BuiltinProc, types: &[Type]) -> Option<Found> {
    const ANYELEMENT: u32 = 2283;
    const ANYARRAY: u32 = 2277;
    const ANYCOMPATIBLE: u32 = 5077;
    const ANYCOMPATIBLEARRAY: u32 = 5078;
    if p.args.len() != types.len() || p.is_aggregate() {
        return None;
    }
    let mut element: Option<Type> = None;
    for (param, t) in p.args.iter().zip(types) {
        let stands_for = match *param {
            ANYELEMENT | ANYCOMPATIBLE => t.clone(),
            ANYARRAY | ANYCOMPATIBLEARRAY => t.element()?.clone(),
            _ => continue,
        };
        if *element.get_or_insert_with(|| stands_for.clone()) != stands_for {
            return None;
        }
    }
    let concrete = |oid: u32| match oid {
        ANYELEMENT | ANYCOMPATIBLE => element.clone(),
        ANYARRAY | ANYCOMPATIBLEARRAY => element.clone().map(Type::array_of),
        other => Type::from_oid(other),
    };
    Some(Found {
        oid: p.oid,
        returns: concrete(p.ret())?,
        strict: p.is_strict(),
        inputs: p.args.iter().map(|a| concrete(*a)).collect::<Option<_>>()?,
        returns_set: p.returns_set(),
        user: None,
    })
}

/// `lookup_agg_function`: the function `name` for arguments of `types`, which it has to take
/// without a conversion.
fn lookup(cat: &Catalog, env: &SessionEnv, name: &ir::ObjectName, types: &[Type]) -> SqlResult<Found> {
    use crate::cast::{CoercionContext, can_coerce};
    if let Some(schema) = name.schema()
        && !cat.schema_exists(&cat.resolve_schema_name(schema))
    {
        return Err(pgmem_catalog::undefined_schema(schema));
    }
    let builtins = builtin_procs().iter().filter(|p| p.name == name.base() && name.schema().is_none_or(|s| s == "pg_catalog"));
    let mut candidates: Vec<Found> = builtins.filter_map(|p| builtin_candidate(p, types)).collect();
    candidates.extend(cat.find_functions(name).into_iter().filter(|f| f.kind() == 'f').map(|f| Found {
        oid: f.oid,
        returns: match &f.ret {
            FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => t.clone(),
            _ => Type::Record,
        },
        strict: f.strict,
        inputs: f.input_types(),
        returns_set: f.returns_set(),
        user: Some(f),
    }));
    let exact = |f: &Found| f.inputs.iter().zip(types).filter(|(p, t)| p == t).count();
    candidates.retain(|f| f.inputs.len() == types.len() && f.inputs.iter().zip(types).all(|(p, t)| fits(t, p)));
    fn fits(t: &Type, param: &Type) -> bool {
        t == param || can_coerce(t, param, CoercionContext::Implicit)
    }
    let best = candidates.iter().map(exact).max();
    candidates.retain(|f| Some(exact(f)) == best);
    // The first of several with the arguments' own types: PostgreSQL's come before the user's.
    let unique = candidates.len() == 1 || best == Some(types.len());
    let Some(found) = candidates.into_iter().next().filter(|_| unique) else {
        return Err(SqlError::undefined_function(format!("function {} does not exist", signature(&name.to_string(), types))));
    };
    if found.returns_set {
        return Err(SqlError::datatype_mismatch(format!("function {} returns a set", signature(&name.to_string(), types))));
    }
    if !found.inputs.iter().zip(types).all(|(p, t)| crate::usercast::binary_coercible(t, p)) {
        let shown = signature(&name.to_string(), &found.inputs);
        return Err(SqlError::datatype_mismatch(format!("function {shown} requires run-time type coercion")));
    }
    if let Some(f) = &found.user {
        crate::roles::check_execute(cat, env, f)?;
    }
    Ok(found)
}

/// What the implementations of an aggregate have in common.
struct Target<'a> {
    cat: &'a Catalog,
    env: &'a SessionEnv,
    /// All the arguments, and how many of them are direct ones.
    args: Vec<Type>,
    direct: usize,
}

fn returns(what: &str, name: &ir::ObjectName, expected: &Type) -> SqlError {
    SqlError::datatype_mismatch(format!("return type of {what} function {name} is not {}", expected.name()))
}

impl Target<'_> {
    /// The state and the aggregated arguments, which a transition function takes.
    fn transition_types(&self, state: &Type) -> Vec<Type> {
        std::iter::once(state).chain(&self.args[self.direct..]).cloned().collect()
    }

    /// The transition function `name`.
    fn transition(&self, name: &ir::ObjectName, state: &Type, initial: bool) -> SqlResult<Found> {
        let found = lookup(self.cat, self.env, name, &self.transition_types(state))?;
        if found.returns != *state {
            return Err(returns("transition", name, state));
        }
        // The first input becomes the state. PostgreSQL looks at the first direct argument, if any.
        let first = self.args.first();
        if found.strict && !initial && !first.is_some_and(|t| crate::usercast::binary_coercible(t, state)) {
            return Err(invalid(
                "must not omit initial value when transition function is strict and transition type is not compatible with input type",
            ));
        }
        Ok(found)
    }

    /// The final function and the type of the result.
    fn finish(&self, o: &StepOptions, state: &Type) -> SqlResult<(Oid, Type)> {
        let Some(name) = &o.finish else { return Ok((0, state.clone())) };
        let args = if o.finish_extra { &self.args[..] } else { &self.args[..self.direct] };
        let types: Vec<Type> = std::iter::once(state).chain(args).cloned().collect();
        let found = lookup(self.cat, self.env, name, &types)?;
        if o.finish_extra && found.strict {
            return Err(invalid("final function with extra arguments must not be declared STRICT"));
        }
        Ok((found.oid, found.returns))
    }
}

/// Checks that the text `initial` is a value of type `ty`.
fn check_initial(cat: &Catalog, initial: Option<&String>, ty: &Type) -> SqlResult<()> {
    let Some(text) = initial else { return Ok(()) };
    call::initial_state(&crate::bind::Binder::new(cat, &[]), text, ty).map(drop).map_err(SqlError::without_position)
}

/// `CREATE [OR REPLACE] AGGREGATE`.
pub(crate) fn create_aggregate(ca: &ir::CreateAggregate, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let cat = txn.catalog().clone();
    let schema = cat.creation_schema(&ca.name)?;
    let mut result = QueryResult { tag: "CREATE AGGREGATE".into(), ..Default::default() };
    let o = Options::read(ca, &mut result.notices)?;
    let args = arguments(&cat, ca, o.base)?;
    let order_by = ca.args.as_ref().and_then(|a| a.direct);
    let kind = match (order_by, o.hypothetical) {
        (None, _) => 'n',
        (Some(_), false) => 'o',
        (Some(_), true) => 'h',
    };
    let state = o.plain.state.map(|t| state_type(&cat, t)).transpose()?.unwrap_or(Type::Unknown);
    if o.serialize != o.deserialize {
        return Err(invalid("must specify both or neither of serialization and deserialization functions"));
    }
    if o.serialize {
        return Err(invalid("serialization functions may be specified only when the aggregate transition data type is internal"));
    }
    let moving_state = o.moving.state.map(|t| state_type(&cat, t)).transpose()?;
    check_initial(&cat, o.plain.initial.as_ref(), &state)?;
    if let Some(t) = &moving_state {
        check_initial(&cat, o.moving.initial.as_ref(), t)?;
    }
    let parallel = match o.parallel.as_deref() {
        None | Some("unsafe") => 'u',
        Some("safe") => 's',
        Some("restricted") => 'r',
        Some(_) => return Err(SqlError::syntax("parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE")),
    };

    if args.len() >= MAX_ARGS {
        return Err(SqlError::new("54023", format!("aggregates cannot have more than {} arguments", MAX_ARGS - 1)));
    }
    let direct = order_by.unwrap_or(0);
    let types: Vec<Type> = args.iter().map(|a| a.ty.clone()).collect();
    if kind != 'n' && args.iter().any(|a| a.mode == ArgMode::Variadic) {
        return Err(SqlError::feature_not_supported("a variadic ordered-set aggregate must use VARIADIC type ANY"));
    }
    if kind == 'h' && (direct < types.len() - direct || types[2 * direct - types.len()..direct] != types[direct..]) {
        return Err(invalid("a hypothetical-set aggregate must have direct arguments matching its aggregated arguments"));
    }
    let target = Target { cat: &cat, env, args: types, direct };
    let sfunc = o.plain.transition.as_ref().ok_or_else(|| invalid("aggregate sfunc must be specified"))?;
    let transition = target.transition(sfunc, &state, o.plain.initial.is_some())?;
    let forward = match (&moving_state, &o.moving.transition, &o.inverse) {
        (Some(state), Some(name), Some(inverse)) => {
            let forward = target.transition(name, state, o.moving.initial.is_some())?;
            let found = lookup(&cat, env, inverse, &target.transition_types(state))?;
            if found.returns != *state {
                return Err(returns("inverse transition", inverse, state));
            }
            if found.strict != forward.strict {
                return Err(invalid("strictness of aggregate's forward and inverse transition functions must match"));
            }
            Some((state, forward.oid, found.oid))
        }
        _ => None,
    };
    let (finish, ret) = target.finish(&o.plain, &state)?;
    let combine = match &o.combine {
        None => 0,
        Some(name) => {
            let found = lookup(&cat, env, name, &[state.clone(), state.clone()])?;
            if found.returns != state {
                return Err(returns("combine", name, &state));
            }
            found.oid
        }
    };
    let steps = |o: &StepOptions, state: &Type, transition: Oid, finish: Oid| AggregateSteps {
        transition,
        finish,
        finish_extra: o.finish_extra,
        finish_modify: o.finish_modify.unwrap_or(if kind == 'n' { 'r' } else { 'w' }),
        state: state.clone(),
        space: o.space,
        initial: o.initial.clone(),
    };
    let mut moving = None;
    if let Some((state, forward, inverse)) = forward {
        let (finish, moving_ret) = target.finish(&o.moving, state)?;
        if moving_ret != ret {
            return Err(invalid(format!(
                "moving-aggregate implementation returns type {}, but plain implementation returns type {}",
                moving_ret.name(),
                ret.name()
            )));
        }
        moving = Some(MovingAggregate { steps: steps(&o.moving, state, forward, finish), inverse });
    }
    let sort_operator = o.sort_operator.as_ref().map(|op| sort_operator(op, &target.args)).transpose()?.unwrap_or(0);
    let aggregate =
        AggregateDef { kind, direct_args: direct, combine, sort_operator, plain: steps(&o.plain, &state, transition.oid, finish), moving };
    let def = FunctionDef {
        oid: 0,
        schema,
        name: ca.name.base().to_owned(),
        procedure: false,
        args,
        ret: FuncReturn::Scalar(ret),
        language: INTERNAL_LANGUAGE.to_owned(),
        body: "aggregate_dummy".to_owned(),
        sql_body: None,
        volatility: 'i',
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel,
        cost: 1.0,
        rows: 0.0,
        config: Vec::new(),
        extensions: Vec::new(),
        aggregate: Some(Arc::new(aggregate)),
    };
    store(def, ca.or_replace, &cat, txn, env)?;
    Ok(result)
}

fn sort_operator(op: &ir::ObjectName, args: &[Type]) -> SqlResult<Oid> {
    let [ty] = args else { return Err(invalid("sort operator can only be specified for single-argument aggregates")) };
    let found = op.schema().is_none_or(|s| s == "pg_catalog").then(|| crate::reg::binary_operator(op.base(), ty.oid(), ty.oid())).flatten();
    found.ok_or_else(|| SqlError::undefined_function(format!("operator does not exist: {} {op} {}", ty.name(), ty.name())))
}

/// `ProcedureCreate` for an aggregate: a new function, or one that replaces an aggregate.
fn store(mut def: FunctionDef, replace: bool, cat: &Catalog, txn: &mut Txn, env: &SessionEnv) -> SqlResult<()> {
    let inputs = def.input_types();
    let old = cat.functions().find(|f| f.schema == def.schema && f.name == def.name && f.input_types() == inputs);
    if let Some(p) = crate::extensions::provided_function(cat, &def.schema, &def.name, &inputs) {
        let provided = p.definition(&def.schema);
        return Err(if replace { crate::functions::wrong_kind(&def.name, p.kind) } else { crate::functions::already_exists(&provided) });
    }
    let Some(old) = old else {
        def.oid = txn.catalog_mut().alloc_oid();
        let (oid, schema) = (def.oid, def.schema.clone());
        txn.catalog_mut().put_function(def);
        crate::roles::own_new(txn, env, oid);
        crate::roles::apply_defaults(txn, env, &pgmem_catalog::GrantObject::Function(oid), Some(&schema), 'f');
        return Ok(());
    };
    if !replace {
        return Err(crate::functions::already_exists(old));
    }
    crate::ownership::check_replace_function(cat, env, old)?;
    let (Some(before), Some(after)) = (&old.aggregate, &def.aggregate) else {
        return Err(crate::functions::wrong_kind(&old.name, old.kind()));
    };
    crate::functions::check_replacement(old, &def)?;
    if before.kind != after.kind {
        let kind = match before.kind {
            'n' => "an ordinary aggregate function",
            'o' => "an ordered-set aggregate",
            _ => "a hypothetical-set aggregate",
        };
        return Err(
            SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change routine kind").with_detail(format!("\"{}\" is {kind}.", old.name))
        );
    }
    if before.direct_args != after.direct_args {
        return Err(invalid("cannot change number of direct arguments of an aggregate function"));
    }
    def.oid = old.oid;
    def.extensions.clone_from(&old.extensions);
    txn.catalog_mut().put_function(def);
    Ok(())
}

/// The aggregates that call function `function`.
pub(crate) fn using(cat: &Catalog, function: Oid) -> impl Iterator<Item = &Arc<FunctionDef>> {
    cat.functions().filter(move |f| f.aggregate.as_ref().is_some_and(|a| a.functions().contains(&function)))
}

/// Whether `oid` is an aggregate or a function that one calls.
pub(crate) fn involved(cat: &Catalog, oid: Oid) -> bool {
    cat.function_by_oid(oid).is_some_and(|f| f.aggregate.is_some() || using(cat, oid).next().is_some())
}

/// Drops `f`, an aggregate or a function that aggregates call, with what depends on it (returned as
/// the notice names it) if `cascade`.
pub(crate) fn drop_with_dependents(
    f: &FunctionDef,
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &crate::eval::StatementState,
) -> SqlResult<Vec<String>> {
    use crate::catalog_views::{Dependent, PROC_CLASS_OID, dependents_of};
    let users = dependents_of(txn.catalog(), env, PROC_CLASS_OID, &[f.oid]);
    if !users.is_empty() && !cascade {
        let lines: Vec<String> = users.iter().map(Dependent::line).collect();
        let shown = crate::functions::qualified_signature(txn.catalog(), f);
        return Err(crate::ddl::dependents_error("function", &shown, lines.join("\n")));
    }
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    txn.catalog_mut().drop_comments(f.oid);
    txn.catalog_mut().drop_function(f.oid);
    Ok(users.into_iter().map(|u| u.label).collect())
}
