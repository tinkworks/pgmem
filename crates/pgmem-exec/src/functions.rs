//! User-defined functions and procedures: CREATE / DROP, overload resolution, and running
//! their bodies (SQL here, PL/pgSQL in [`crate::plpgsql`]).
//!
//! A call is planned as an ordinary [`crate::plan::Expr::Call`] of [`call_scalar`] (or a
//! function scan of [`call_set`]) whose first argument is the function's OID; the body is
//! parsed and bound when the call runs. Volatile functions may modify data wherever they
//! are called (from a query they write through [`pgmem_storage::Txn::with_side`]); stable and
//! immutable ones run read-only, as in Postgres.

use crate::bind::{Binder, BodyArguments, Ctx, Level, Purpose, Scope};
use crate::cast::{CoercionContext, can_coerce};
use crate::eval::{EvalCtx, StatementState};
use crate::fold::Body;
use crate::plan::{Expr, Rel, Row};
use crate::session::{QueryResult, SessionEnv};
use crate::transition::TransitionTables;
use pgmem_catalog::{ArgMode, Catalog, FuncArg, FuncReturn, FunctionDef, INTERNAL_LANGUAGE, Oid, QualName, SqlBody};
use pgmem_ir as ir;
use pgmem_storage::{Locker, Txn};
use pgmem_types::usertype::{self, RECORD_OID};
use pgmem_types::{SqlError, SqlResult, Type, Value, code};
use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

/// Postgres' limit on nested function calls (`max_stack_depth`, roughly).
const MAX_DEPTH: usize = 200;

thread_local! {
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts a nested call; errors past the stack depth limit.
pub(crate) fn enter_call() -> SqlResult<CallGuard> {
    let d = DEPTH.with(|d| {
        let n = d.get() + 1;
        d.set(n);
        n
    });
    let guard = CallGuard;
    if d > MAX_DEPTH {
        return Err(SqlError::new(code::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded")
            .with_hint("Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate."));
    }
    Ok(guard)
}

pub(crate) struct CallGuard;

impl Drop for CallGuard {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

// ---------------------------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------------------------

pub(crate) fn arg_mode(m: ir::FunctionArgMode) -> ArgMode {
    match m {
        ir::FunctionArgMode::In => ArgMode::In,
        ir::FunctionArgMode::Out => ArgMode::Out,
        ir::FunctionArgMode::InOut => ArgMode::InOut,
        ir::FunctionArgMode::Variadic => ArgMode::Variadic,
    }
}

fn resolve_type(catalog: &Catalog, t: &ir::TypeName) -> SqlResult<Type> {
    if t.array_dims == 0 && t.schema.is_none() {
        match t.name.as_str() {
            "trigger" => return Ok(Type::Unknown),
            "record" => return Ok(Type::Record),
            "void" => return Ok(Type::Void),
            _ => {}
        }
    }
    Ok(crate::bind::resolve_type_name(catalog, t)?.0)
}

/// Whether `t` names the pseudo-type `event_trigger`, which only functions return.
fn is_event_trigger(t: &ir::TypeName) -> bool {
    t.name == "event_trigger" && t.array_dims == 0 && t.schema.as_deref().is_none_or(|s| s == "pg_catalog")
}

/// [`resolve_type`] for a parameter (or `RETURNS TABLE` column), whose unknown type Postgres
/// reports without quotes.
pub(crate) fn resolve_param_type(catalog: &Catalog, t: &ir::TypeName) -> SqlResult<Type> {
    resolve_type(catalog, t).map_err(|mut e| {
        if e.code == code::UNDEFINED_OBJECT && e.message.starts_with("type \"") && e.message.ends_with("\" does not exist") {
            e.message = e.message.replacen('"', "", 2);
        }
        e
    })
}

/// `function_name(argtypes)` as Postgres names a function in messages.
pub fn signature(name: &str, types: &[Type]) -> String {
    format!("{name}({})", types.iter().map(Type::name).collect::<Vec<_>>().join(", "))
}

/// A routine's name as `format_procedure` prints it: schema-qualified unless visible.
pub(crate) fn visible_name(catalog: &Catalog, f: &FunctionDef) -> String {
    let quote_ident = crate::funcs::string::quote_ident;
    if catalog.function_visible(f, &crate::catalog_views::builtin_function_exists) {
        quote_ident(&f.name)
    } else {
        format!("{}.{}", quote_ident(&f.schema), quote_ident(&f.name))
    }
}

/// `format_procedure` as dependency errors and `DROP FUNCTION` name it: the function is
/// schema-qualified unless visible on the search path, as are its argument types.
pub(crate) fn qualified_signature(catalog: &Catalog, f: &FunctionDef) -> String {
    let name = visible_name(catalog, f);
    let args: Vec<String> = f.input_types().iter().map(|t| crate::catalog_views::type_name_text(catalog, t, false)).collect();
    format!("{name}({})", args.join(","))
}

/// What messages call the kind of `f` where they do not tell aggregates from functions.
fn kind_word(f: &FunctionDef) -> &'static str {
    if f.procedure { "procedure" } else { "function" }
}

/// The word for what a statement names.
pub(crate) fn routine_word(kind: ir::RoutineKind) -> &'static str {
    match kind {
        ir::RoutineKind::Procedure => "procedure",
        ir::RoutineKind::Routine => "routine",
        ir::RoutineKind::Function => "function",
        ir::RoutineKind::Aggregate => "aggregate",
    }
}

/// 42723 for a new routine with the name and arguments of `old`.
pub(crate) fn already_exists(old: &FunctionDef) -> SqlError {
    SqlError::new(code::DUPLICATE_FUNCTION, format!("{} \"{}\" already exists with same argument types", kind_word(old), old.name))
}

/// 42723 for a function renamed or moved to the name and arguments of another.
pub(crate) fn exists_in_schema(name: &str, inputs: &[Type], schema: &str) -> SqlError {
    SqlError::new(code::DUPLICATE_FUNCTION, format!("function {} already exists in schema \"{schema}\"", signature(name, inputs)))
}

/// The error for `CREATE OR REPLACE` with another kind of routine than `name`, of kind `prokind`.
pub(crate) fn wrong_kind(name: &str, prokind: char) -> SqlError {
    let kind = match prokind {
        'a' => "an aggregate function",
        'p' => "a procedure",
        _ => "a function",
    };
    SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change routine kind").with_detail(format!("\"{name}\" is {kind}."))
}

/// 42809 for a statement about functions that names an aggregate.
fn is_an_aggregate(name: &str) -> SqlError {
    SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is an aggregate function"))
}

/// Whether `new` can replace `old`, of the same name, arguments and kind.
pub(crate) fn check_replacement(old: &FunctionDef, new: &FunctionDef) -> SqlResult<()> {
    let drop = if old.aggregate.is_some() { "AGGREGATE" } else { "FUNCTION" };
    let refused = |message: String| {
        SqlError::new(code::INVALID_FUNCTION_DEFINITION, message)
            .with_hint(format!("Use DROP {drop} {} first.", signature(&new.name, &new.input_types())))
    };
    if old.ret != new.ret {
        return Err(refused("cannot change return type of existing function".into()));
    }
    let renamed = old.args.iter().zip(&new.args).find(|(o, n)| o.name.is_some() && o.name != n.name);
    match renamed {
        Some((o, _)) => Err(refused(format!("cannot change name of input parameter \"{}\"", o.name.clone().unwrap_or_default()))),
        None => Ok(()),
    }
}

/// CREATE [OR REPLACE] FUNCTION / PROCEDURE.
pub(crate) fn create_function(cf: &ir::CreateFunction, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let catalog = txn.catalog().clone();
    let schema = catalog.creation_schema(&cf.name)?;
    let name = cf.name.base().to_owned();
    let language = cf.language.clone().ok_or_else(|| SqlError::new(code::INVALID_FUNCTION_DEFINITION, "no language specified"))?;
    if !matches!(language.as_str(), "sql" | "plpgsql") {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("language \"{language}\" does not exist")));
    }
    let invalid = |message: &str| SqlError::new(code::INVALID_FUNCTION_DEFINITION, message);
    let body = match (&cf.body, &cf.standard_body) {
        (Some(_), Some(_)) => return Err(invalid("duplicate function body specified")),
        (None, None) => return Err(invalid("no function body specified")),
        (None, Some(_)) if language != "sql" => return Err(invalid("inline SQL function body only valid for language SQL")),
        (body, _) => body.clone().unwrap_or_default(),
    };
    let mut args = Vec::with_capacity(cf.args.len());
    for a in &cf.args {
        if is_event_trigger(&a.ty) {
            return Err(if language == "sql" {
                SqlError::new(code::INVALID_FUNCTION_DEFINITION, "SQL functions cannot have arguments of type event_trigger")
            } else {
                SqlError::feature_not_supported("PL/pgSQL functions cannot accept type event_trigger")
            });
        }
        let ty = resolve_param_type(&catalog, &a.ty)?;
        if let Some(e) = &a.default {
            crate::bind::ddl::check_argument_default(&Binder::new(&catalog, &[]), e, &ty)?;
        }
        args.push(FuncArg { name: a.name.clone(), ty, mode: arg_mode(a.mode), default: a.default.clone() });
    }
    let outs: Vec<(String, Type)> = args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
        .enumerate()
        .map(|(i, a)| (a.name.clone().unwrap_or_else(|| format!("column{}", i + 1)), a.ty.clone()))
        .collect();
    let ret = match (&cf.returns, cf.procedure) {
        (_, true) => FuncReturn::None,
        (Some(ir::FunctionReturns::Type(t)), false) if is_event_trigger(t) => FuncReturn::EventTrigger,
        (Some(ir::FunctionReturns::Type(t)), false) => FuncReturn::Scalar(resolve_type(&catalog, t)?),
        (Some(ir::FunctionReturns::SetOf(t)), false) if t.name == "record" && !outs.is_empty() => FuncReturn::Table(outs.clone()),
        (Some(ir::FunctionReturns::SetOf(t)), false) => FuncReturn::SetOf(resolve_type(&catalog, t)?),
        (Some(ir::FunctionReturns::Table(cols)), false) => {
            FuncReturn::Table(cols.iter().map(|(n, t)| Ok((n.clone(), resolve_param_type(&catalog, t)?))).collect::<SqlResult<Vec<_>>>()?)
        }
        // OUT parameters determine the result: one is a scalar, several a record.
        (None, false) => match outs.as_slice() {
            [] => return Err(SqlError::new(code::INVALID_FUNCTION_DEFINITION, "function result type must be specified")),
            [(_, t)] => FuncReturn::Scalar(t.clone()),
            _ => FuncReturn::Scalar(Type::Record),
        },
    };
    if ret == FuncReturn::EventTrigger {
        let problem = match language.as_str() {
            "sql" => Some("SQL functions cannot return type event_trigger"),
            _ if !args.is_empty() => Some("event trigger functions cannot have declared arguments"),
            _ => None,
        };
        if let Some(problem) = problem {
            return Err(SqlError::new(code::INVALID_FUNCTION_DEFINITION, problem));
        }
    }
    let mut def = FunctionDef {
        oid: 0,
        schema: schema.clone(),
        name: name.clone(),
        procedure: cf.procedure,
        args,
        ret,
        language,
        body,
        sql_body: None,
        volatility: cf.volatility.unwrap_or('v'),
        strict: cf.strict,
        security_definer: cf.security_definer,
        leakproof: cf.leakproof,
        parallel: cf.parallel.unwrap_or('u'),
        cost: cf.cost.unwrap_or(100.0),
        rows: 0.0,
        config: Vec::new(),
        extensions: Vec::new(),
        aggregate: None,
    };
    if cf.procedure
        && (cf.volatility.is_some() || cf.strict || cf.leakproof || cf.parallel.is_some() || cf.cost.is_some() || cf.rows.is_some())
    {
        return Err(procedure_attribute());
    }
    if cf.rows.is_some() && !def.returns_set() {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "ROWS is not applicable when function does not return a set"));
    }
    def.rows = cf.rows.unwrap_or(if def.returns_set() { 1000.0 } else { 0.0 });
    for c in &cf.config {
        apply_config(&mut def.config, c, txn.catalog(), env)?;
    }
    // Unlike a body in a string, a standard one is analyzed before the function exists.
    let standard = cf.standard_body.as_ref().map(|b| standard_body(b, &def, &catalog)).transpose()?;
    let (sql_body, returned) = standard.map_or((None, None), |(body, returned)| (Some(Arc::new(body)), returned));
    def.sql_body = sql_body;
    let inputs = def.input_types();
    let existing = catalog.functions().find(|f| f.schema == schema && f.name == name && f.input_types() == inputs).cloned();
    // One an installed extension provides: a replacement takes its OID and stays the extension's.
    let provided = crate::extensions::provided_function(&catalog, &schema, &name, &inputs);
    let old_kind = existing.as_ref().map(|f| f.kind()).or(provided.map(|p| p.kind));
    let existing = existing.or_else(|| provided.map(|p| Arc::new(p.definition(&schema))));
    let new = existing.is_none();
    match existing {
        Some(old) if !cf.or_replace => {
            return Err(already_exists(&old));
        }
        Some(old) => {
            crate::ownership::check_replace_function(&catalog, env, &old)?;
            if let Some(kind) = old_kind.filter(|k| *k != def.kind()) {
                return Err(wrong_kind(&old.name, kind));
            }
            check_replacement(&old, &def)?;
            def.oid = old.oid;
            def.extensions.clone_from(&old.extensions);
        }
        None => def.oid = txn.catalog_mut().alloc_oid(),
    }
    let checked = env.setting("check_function_bodies").is_none_or(|v| v != "off");
    if checked && def.language != "sql" {
        crate::plpgsql::parse(&def.body).map_err(|e| e.in_query(&def.body, true))?;
    }
    let oid = def.oid;
    let sql_body = (checked && def.language == "sql").then(|| def.clone());
    txn.catalog_mut().put_function(def);
    // Checked once it exists: the body may call the function itself.
    if let Some(def) = &sql_body
        && let Some(last) = returned
    {
        check_returned_by(def, &catalog, &last)?;
    } else if let Some(def) = sql_body.filter(|def| def.sql_body.is_none()) {
        // Of the function's environment only its search_path matters here.
        let config = def.config.iter().filter(|c| c.to_ascii_lowercase().starts_with("search_path=")).cloned().collect();
        let def = FunctionDef { security_definer: false, config, ..def };
        let state = StatementState::default();
        in_function_env(&def, &mut Exec::Write { txn, env, state: &state }, |exec| check_sql_body(&def, exec.txn().catalog()))?;
    }
    if let Some(ext) = provided.and_then(|p| catalog.extension(p.extension)) {
        txn.catalog_mut().add_extension_member(ext.oid, pgmem_catalog::ExtMemberClass::Function, oid);
    }
    // A new function is owned by the role that creates it and gets its default privileges.
    if new {
        crate::roles::own_new(txn, env, oid);
        crate::roles::apply_defaults(txn, env, &pgmem_catalog::GrantObject::Function(oid), Some(&schema), 'f');
    }
    Ok(tag(if cf.procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" }))
}

/// What a statement of a SQL function body returns.
#[derive(Default)]
struct Returned {
    /// The types of its columns; `None` when it returns no rows.
    columns: Option<Vec<Type>>,
    /// It reads a catalog column whose type pgmem simplifies.
    simplified: bool,
}

/// Parses and analyzes the SQL-standard body of `def` (`interpret_AS_clause`), and tells what its last
/// statement returns, when pgmem can bind all of them.
fn standard_body(body: &ir::StandardBody, def: &FunctionDef, catalog: &Catalog) -> SqlResult<(SqlBody, Option<Returned>)> {
    let is_return = matches!(body, ir::StandardBody::Return(_));
    let text = body.text();
    let mut statements = pgmem_parse::parse(text).map_err(|e| in_new_body(text, 0, e))?;
    let (arguments, types) = standard_arguments(def);
    let count = statements.len();
    let mut returned = Some(Returned::default());
    for (n, s) in statements.iter_mut().enumerate().filter(|(_, s)| !matches!(s, ir::Statement::Empty)) {
        crate::usertypes::canonicalize_type_names(s, catalog);
        let last = crate::bind::in_body(Some(Rc::clone(&arguments)), || {
            let last = analyze(s, &types, catalog)?;
            if n + 1 == count {
                crate::rebind::check_returned_row(&Binder::new(catalog, &types), s, &def.ret)?;
            }
            crate::fielddeps::expand_body_stars(catalog, s, &types);
            crate::usertypes::qualify_functions(s, catalog);
            crate::usertypes::store_relations(s, catalog);
            crate::enum_labels::store_body_constants(catalog, s, &types)?;
            Ok(last)
        })
        .map_err(|e| in_new_body(text, n, e))?;
        returned = returned.and(last);
    }
    statements.retain(|s| !matches!(s, ir::Statement::Empty));
    let body = SqlBody { function: def.name.clone(), statements, is_return, search_path: catalog.resolved_search_path() };
    Ok((body, returned))
}

/// `e`, an error of statement number `n` of the body `text` of a function being created, with its place
/// there.
fn in_new_body(text: &str, n: usize, e: SqlError) -> SqlError {
    pgmem_parse::locate_error(text, n, e).in_query(text, true).without_position()
}

/// Checks that statement `s` of a SQL-standard body, whose parameters have these `types`, can be bound:
/// what it returns, unless only pgmem cannot bind it.
fn analyze(s: &ir::Statement, types: &[Type], catalog: &Catalog) -> SqlResult<Option<Returned>> {
    use ir::TransactionStmt as T;
    let utility = match s {
        ir::Statement::Query(_)
        | ir::Statement::Insert(_)
        | ir::Statement::Update(_)
        | ir::Statement::Delete(_)
        | ir::Statement::Merge(_) => None,
        ir::Statement::Transaction(T::Commit { .. }) => Some("COMMIT"),
        ir::Statement::Transaction(T::Rollback { .. } | T::RollbackTo(_)) => Some("ROLLBACK"),
        ir::Statement::Transaction(T::Savepoint(_)) => Some("SAVEPOINT"),
        ir::Statement::Transaction(T::Release(_)) => Some("RELEASE"),
        other => Some(crate::session::command_name(other).unwrap_or("this statement")),
    };
    if let Some(what) = utility {
        return Err(SqlError::feature_not_supported(format!("{what} is not yet supported in unquoted SQL function body")));
    }
    let mut binder = Binder::new(catalog, types);
    binder.checks_constants = true;
    match body_columns(s, types, &binder) {
        Ok(columns) => Ok(Some(Returned { columns, simplified: binder.read_simplified.get() })),
        // What only pgmem cannot do fails when the function runs.
        Err(e) if matches!(e.code, code::FEATURE_NOT_SUPPORTED | code::INTERNAL_ERROR) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Binds a query or data-modifying statement of a function body for its errors.
pub(crate) fn bind_statement(binder: &Binder, s: &ir::Statement, purpose: Purpose) -> SqlResult<()> {
    binder.purpose.set(purpose);
    let top = Level::new(Scope::default());
    let ctx = Ctx::new(&top);
    match s {
        _ if crate::statement::leading_with(s).is_some() => crate::statement::describe_with(s, binder, &ctx).map(drop),
        ir::Statement::Query(q) => binder.bind_query(q, &ctx).map(drop),
        ir::Statement::Insert(i) => crate::bind::bind_insert(binder, i, &ctx).map(drop),
        ir::Statement::Update(u) => crate::bind::bind_update(binder, u, &ctx).map(drop),
        ir::Statement::Delete(d) => crate::bind::bind_delete(binder, d, &ctx).map(drop),
        ir::Statement::Merge(m) => crate::bind::merge::bind_merge(binder, m, &ctx).map(drop),
        _ => Ok(()),
    }
}

/// The arguments the SQL-standard body of `def` can name, and the types of its parameters.
/// PostgreSQL numbers the names over all arguments and the parameters over the input ones, so
/// after an OUT argument a name stands for a later parameter, or none.
pub(crate) fn standard_arguments(def: &FunctionDef) -> (Rc<BodyArguments>, Vec<Type>) {
    let types = def.input_types();
    let names = def.args.iter().take(types.len()).map(|a| a.name.clone()).collect();
    let function = def.sql_body.as_ref().map_or(&def.name, |b| &b.function).clone();
    (Rc::new(BodyArguments { function, names }), types)
}

fn procedure_attribute() -> SqlError {
    SqlError::new(code::INVALID_FUNCTION_DEFINITION, "invalid attribute in procedure definition")
}

/// A function `SET` parameter's name as `proconfig` spells it (`DateStyle`, `X.y` as written), erroring
/// for a parameter that does not exist.
fn config_name(name: &str) -> SqlResult<String> {
    let lower = name.to_ascii_lowercase();
    match crate::settings::lookup(&lower) {
        Some(def) => Ok(def.name.to_owned()),
        // `role` is not listed in pg_settings, but a function may set it.
        None if lower == "role" => Ok(lower),
        None if crate::settings::is_custom(name) => Ok(name.to_owned()),
        None => Err(crate::settings::unrecognized(&lower)),
    }
}

/// Applies one `SET` / `RESET` option to a `proconfig` array (`GUCArrayAdd` / `GUCArrayDelete`).
fn apply_config(config: &mut Vec<String>, c: &ir::FunctionConfig, catalog: &Catalog, env: &SessionEnv) -> SqlResult<()> {
    let (name, value) = match c {
        ir::FunctionConfig::ResetAll => {
            config.clear();
            return Ok(());
        }
        ir::FunctionConfig::Reset(n) => {
            let n = config_name(n)?;
            if !config.is_empty() {
                crate::roles::check_store_parameter(catalog, env, &n)?;
            }
            config.retain(|e| e.split_once('=').map(|(k, _)| k) != Some(n.as_str()));
            return Ok(());
        }
        ir::FunctionConfig::FromCurrent(n) => {
            let n = config_name(n)?;
            let lower = n.to_ascii_lowercase();
            let def = crate::settings::lookup(&lower);
            let stored = env.setting(&lower).or_else(|| def.and_then(|d| d.boot).map(str::to_owned)).unwrap_or_default();
            (n, crate::settings::show(def, &stored))
        }
        ir::FunctionConfig::Set(n, values) => {
            let n = config_name(n)?;
            let lower = n.to_ascii_lowercase();
            let value = crate::settings::flatten_values(&n, values)?;
            if lower == "role" {
                let target = &value;
                if target != "none" && !crate::roles::role_exists(catalog, env, target) {
                    return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("role \"{target}\" does not exist")));
                }
            } else {
                crate::session::validate_setting(&lower, &value, env.setting(&lower).as_deref())?;
            }
            (n, value)
        }
    };
    crate::roles::check_store_parameter(catalog, env, &name)?;
    let entry = format!("{name}={value}");
    match config.iter_mut().find(|e| e.split_once('=').map(|(k, _)| k) == Some(name.as_str())) {
        Some(slot) => *slot = entry,
        None => config.push(entry),
    }
    Ok(())
}

/// The values of a stored `proconfig` entry's list, split as `SplitGUCList` does.
pub(crate) fn split_guc_list(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut cur = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cur.push('"');
                    } else {
                        break;
                    }
                } else {
                    cur.push(c);
                }
            }
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' || c.is_whitespace() {
                    break;
                }
                cur.push(c);
                chars.next();
            }
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
        }
        out.push(cur);
        if chars.peek() == Some(&',') {
            chars.next();
        } else {
            break;
        }
    }
    out
}

/// ALTER {FUNCTION | PROCEDURE | ROUTINE} name [(types)] action ....
pub(crate) fn alter_function(
    name: &ir::ObjectName,
    types: Option<&[ir::TypeName]>,
    kind: ir::RoutineKind,
    actions: &[ir::AlterFunctionAction],
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    use ir::AlterFunctionAction as A;
    let catalog = txn.catalog().clone();
    let word = routine_word(kind);
    let Some(f) = find_for_drop(&catalog, name, types, kind)? else {
        let shown = match types {
            Some(ts) => signature(&name.to_string(), &ts.iter().map(|t| resolve_type(&catalog, t)).collect::<SqlResult<Vec<_>>>()?),
            None => name.to_string(),
        };
        return Err(SqlError::undefined_function(format!("{word} {shown} does not exist")));
    };
    check_kind(&f, kind, name)?;
    let mut def = (*f).clone();
    let mut owner = None;
    for a in actions {
        match a {
            A::RenameTo(new) | A::SetSchema(new) => {
                let (schema, base) =
                    if matches!(a, A::RenameTo(_)) { (def.schema.clone(), new.clone()) } else { (new.clone(), def.name.clone()) };
                if matches!(a, A::SetSchema(_)) && catalog.schema(&schema).is_none() {
                    return Err(pgmem_catalog::undefined_schema(&schema));
                }
                let inputs = def.input_types();
                // A new name has to be another one; the schema can be the one it is in.
                let same = matches!(a, A::RenameTo(_)) && base == def.name;
                let clash = same
                    || catalog.functions().any(|g| g.oid != def.oid && g.schema == schema && g.name == base && g.input_types() == inputs)
                    || crate::extensions::provided_function(&catalog, &schema, &base, &inputs).is_some();
                if clash {
                    return Err(exists_in_schema(&base, &inputs, &schema));
                }
                def.schema = schema;
                def.name = base;
            }
            A::Config(c) => apply_config(&mut def.config, c, &catalog, env)?,
            A::SecurityDefiner(v) => def.security_definer = *v,
            A::OwnerTo(role) => owner = Some(role),
            A::DependsOnExtension { extension, remove } => {
                if extension != "plpgsql" && catalog.extension(extension).is_none() {
                    return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("extension \"{extension}\" does not exist")));
                }
                def.extensions.retain(|e| e != extension);
                if !remove {
                    def.extensions.push(extension.clone());
                }
            }
            _ if def.aggregate.is_some() => return Err(is_an_aggregate(&name.to_string())),
            _ if def.procedure => return Err(procedure_attribute()),
            A::Volatility(v) => def.volatility = *v,
            A::Strict(v) => def.strict = *v,
            A::Leakproof(v) => def.leakproof = *v,
            A::Parallel(v) => def.parallel = *v,
            A::Cost(v) => def.cost = *v,
            A::Rows(v) => {
                if !def.returns_set() {
                    return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "ROWS is not applicable when function does not return a set"));
                }
                def.rows = *v;
            }
        }
    }
    let oid = def.oid;
    let new = QualName::new(&def.schema, &def.name);
    let renamed = new != QualName::new(&f.schema, &f.name);
    (def.schema, def.name) = (f.schema.clone(), f.name.clone());
    txn.catalog_mut().put_function(def);
    if renamed {
        crate::body_moves::rename_functions(txn.catalog_mut(), &[(oid, new)]);
    }
    if let Some(role) = owner {
        crate::roles::set_owner(txn, env, oid, role)?;
    }
    Ok(tag(match kind {
        ir::RoutineKind::Procedure => "ALTER PROCEDURE",
        ir::RoutineKind::Routine => "ALTER ROUTINE",
        ir::RoutineKind::Function => "ALTER FUNCTION",
        ir::RoutineKind::Aggregate => "ALTER AGGREGATE",
    }))
}

/// Whether a statement about `kind` can name `f`, which it calls `name`.
pub(crate) fn check_kind(f: &FunctionDef, kind: ir::RoutineKind, name: &ir::ObjectName) -> SqlResult<()> {
    let message = match kind {
        ir::RoutineKind::Function if f.procedure => format!("{} is not a function", signature(&f.name, &f.input_types())),
        ir::RoutineKind::Procedure if !f.procedure => format!("{} is not a procedure", signature(&f.name, &f.input_types())),
        ir::RoutineKind::Aggregate if f.aggregate.is_none() => {
            format!("function {} is not an aggregate", signature(&name.to_string(), &f.input_types()))
        }
        _ => return Ok(()),
    };
    Err(SqlError::new(code::WRONG_OBJECT_TYPE, message))
}

/// The aggregate `name(types)` names.
pub fn find_aggregate(catalog: &Catalog, name: &ir::ObjectName, types: &[ir::TypeName]) -> SqlResult<Arc<FunctionDef>> {
    let Some(f) = find_for_drop(catalog, name, Some(types), ir::RoutineKind::Aggregate)? else {
        let types = types.iter().map(|t| resolve_type(catalog, t)).collect::<SqlResult<Vec<_>>>()?;
        return Err(SqlError::undefined_function(format!("aggregate {} does not exist", signature(&name.to_string(), &types))));
    };
    check_kind(&f, ir::RoutineKind::Aggregate, name)?;
    Ok(f)
}

/// The routine `name [(types)]` names (COMMENT ON FUNCTION, ...): exactly one.
pub fn find_routine(catalog: &Catalog, name: &ir::ObjectName, types: Option<&[ir::TypeName]>) -> SqlResult<Arc<FunctionDef>> {
    match find_for_drop(catalog, name, types, ir::RoutineKind::Routine)? {
        Some(f) => Ok(f),
        None => {
            let shown = match types {
                Some(ts) => signature(&name.to_string(), &ts.iter().map(|t| resolve_type(catalog, t)).collect::<SqlResult<Vec<_>>>()?),
                None => name.to_string(),
            };
            Err(SqlError::undefined_function(format!("function {shown} does not exist")))
        }
    }
}

/// The functions DROP FUNCTION `name(types)` names: exactly one, or an error.
pub(crate) fn find_for_drop(
    catalog: &Catalog,
    name: &ir::ObjectName,
    types: Option<&[ir::TypeName]>,
    kind: ir::RoutineKind,
) -> SqlResult<Option<Arc<FunctionDef>>> {
    let cands = catalog.find_functions(name);
    let word = routine_word(kind);
    let base = name.base();
    let Some(types) = types else {
        return match cands.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(Arc::clone(one))),
            _ => Err(SqlError::new(code::AMBIGUOUS_FUNCTION, format!("{word} name \"{base}\" is not unique"))
                .with_hint(format!("Specify the argument list to select the {word} unambiguously."))),
        };
    };
    let want = types.iter().map(|t| resolve_type(catalog, t)).collect::<SqlResult<Vec<_>>>()?;
    Ok(cands.into_iter().find(|f| f.input_types() == want))
}

/// 2BP01 for a `DROP` of `what`, on which `users` depend.
pub(crate) fn still_used(what: &str, users: &[crate::catalog_views::Dependent]) -> SqlError {
    SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {what} because other objects depend on it"))
        .with_detail(crate::ddl::reported(users.iter().map(crate::catalog_views::Dependent::line)))
        .with_hint("Use DROP ... CASCADE to drop the dependent objects too.")
}

/// [`still_used`] for a statement that drops `count` objects, which names `what` only if there is no other.
pub(crate) fn still_used_by(what: &str, count: usize, users: &[crate::catalog_views::Dependent]) -> SqlError {
    let mut e = still_used(what, users);
    if count > 1 {
        "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
    }
    e
}

/// How the lists of what a statement drops name `f`, which can share its name with a relation or type.
/// No identifier has a NUL.
pub(crate) fn dropped_name(f: &FunctionDef) -> QualName {
    QualName::new(&f.schema, &format!("\0{}", f.oid))
}

/// Drops `functions`, on which nothing depends any more.
pub(crate) fn drop_all(txn: &mut Txn, functions: &[Oid]) {
    let cat = txn.catalog_mut();
    for oid in functions {
        cat.drop_comments(*oid);
        cat.drop_function(*oid);
    }
}

const USE_DROP_AGGREGATE: &str = "Use DROP AGGREGATE to drop aggregate functions.";

/// The error for dropping a function of PostgreSQL, if `name(types)` names one.
fn drop_builtin(catalog: &Catalog, name: &ir::ObjectName, types: &[ir::TypeName], kind: ir::RoutineKind) -> Option<SqlError> {
    let types = types.iter().map(|t| resolve_type(catalog, t)).collect::<SqlResult<Vec<_>>>().ok()?;
    let named = name.schema().is_none_or(|s| s == "pg_catalog");
    let mut procs = crate::catalog_views::builtin_procs().iter().filter(|p| named && p.name == name.base());
    let p = procs.find(|p| p.args.iter().copied().eq(types.iter().map(Type::oid)))?;
    Some(match kind {
        ir::RoutineKind::Function if p.is_aggregate() => is_an_aggregate(&name.to_string()).with_hint(USE_DROP_AGGREGATE),
        ir::RoutineKind::Aggregate if !p.is_aggregate() => {
            SqlError::new(code::WRONG_OBJECT_TYPE, format!("function {} is not an aggregate", signature(&name.to_string(), &types)))
        }
        ir::RoutineKind::Procedure => {
            SqlError::new(code::WRONG_OBJECT_TYPE, format!("{} is not a procedure", signature(&name.to_string(), &types)))
        }
        _ => SqlError::new(
            code::DEPENDENT_OBJECTS_STILL_EXIST,
            format!(
                "cannot drop function {}({}) because it is required by the database system",
                p.name,
                types.iter().map(Type::name).collect::<Vec<_>>().join(",")
            ),
        ),
    })
}

/// DROP {FUNCTION | PROCEDURE | ROUTINE | AGGREGATE} [IF EXISTS] name [(types)], ... [CASCADE].
pub(crate) fn drop_function(
    items: &[(ir::ObjectName, Option<Vec<ir::TypeName>>)],
    if_exists: bool,
    cascade: bool,
    kind: ir::RoutineKind,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let word = routine_word(kind);
    let mut notices = Vec::new();
    let catalog = txn.catalog().clone();
    let mut found: Vec<Arc<FunctionDef>> = Vec::new();
    for (name, types) in items {
        let Some(f) = find_for_drop(&catalog, name, types.as_deref(), kind)? else {
            let shown = match types {
                Some(ts) => {
                    let ts = ts.iter().map(|t| resolve_type(&catalog, t)).collect::<SqlResult<Vec<_>>>()?;
                    signature(&name.to_string(), &ts)
                }
                None => name.to_string(),
            };
            if if_exists {
                notices.push(crate::session::Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("{word} {shown} does not exist, skipping"),
                });
                continue;
            }
            if let Some(e) = types.as_deref().and_then(|ts| drop_builtin(&catalog, name, ts, kind)) {
                return Err(e);
            }
            return Err(SqlError::undefined_function(format!("{word} {shown} does not exist")));
        };
        check_kind(&f, kind, name)?;
        if kind == ir::RoutineKind::Function && f.aggregate.is_some() {
            return Err(is_an_aggregate(&name.to_string()).with_hint(USE_DROP_AGGREGATE));
        }
        if !found.iter().any(|x| x.oid == f.oid) {
            found.push(f);
        }
    }
    for f in &found {
        if let Some(t) = catalog.range_constructor(f.oid) {
            let what = format!("function {}", qualified_signature(&catalog, f));
            return Err(crate::rangeddl::required(&what, &format!("type {}", t.name())));
        }
    }
    let oids: Vec<Oid> = found.iter().map(|f| f.oid).collect();
    let users = crate::catalog_views::dependents_of(&catalog, env, crate::catalog_views::PROC_CLASS_OID, &oids);
    if !users.is_empty() && !cascade {
        let shown = found.first().map(|f| qualified_signature(&catalog, f)).unwrap_or_default();
        let mut e = still_used(&format!("function {shown}"), &users);
        if found.len() > 1 {
            "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
        }
        return Err(e);
    }
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    drop_all(txn, &oids);
    if !users.is_empty() {
        let labels: Vec<String> = users.into_iter().map(|u| u.label).collect();
        notices.push(crate::ddl::cascade_notice(&labels));
    }
    let what = match kind {
        ir::RoutineKind::Procedure => "DROP PROCEDURE",
        ir::RoutineKind::Routine => "DROP ROUTINE",
        ir::RoutineKind::Function => "DROP FUNCTION",
        ir::RoutineKind::Aggregate => "DROP AGGREGATE",
    };
    Ok(QueryResult { tag: what.into(), notices, ..Default::default() })
}

// ---------------------------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------------------------

/// A resolved call: the function and the types its arguments are coerced to (defaults for
/// omitted trailing arguments are appended by the binder).
pub struct UserCall {
    pub def: Arc<FunctionDef>,
    pub targets: Vec<Type>,
    /// The number of arguments before those collected into the VARIADIC array, for a call that
    /// passes its elements one by one.
    pub variadic_from: Option<usize>,
}

impl UserCall {
    /// Collects the arguments the VARIADIC parameter takes, the last of `args`, into its array.
    /// `leading` is how many of `args` precede the call's own.
    pub fn collect_variadic(&self, args: &mut Vec<Expr>, leading: usize) {
        if let Some(from) = self.variadic_from {
            let elements = args.split_off(leading + from);
            let elem = self.targets.get(from).unwrap_or(&Type::Unknown);
            let items = elements.into_iter().map(|e| crate::funcs::array::element_expr(e, elem)).collect();
            args.push(Expr::Array { items, stacked: false });
        }
    }
}

/// How well parameters of types `params` match arguments of types `types`: whether each has the very type
/// of its argument, then how many have its base type. A domain itself counts only if all match
/// (func_get_detail looks for such a function first; func_select_candidate goes by the base types).
fn exact_matches<'a>(types: &[Type], params: impl Iterator<Item = &'a Type>) -> (bool, usize) {
    types.iter().zip(params).fold((true, 0), |(all, n), (t, param)| (all && t == param, n + usize::from(t.base() == *param)))
}

/// Picks the overload of `cands` for argument types `types` (Postgres' func_select_candidate,
/// simplified: exact matches first, then string-category preference for unknown literals, then
/// a function that is not VARIADIC). `variadic` is set for a call `f(..., VARIADIC array)`,
/// which passes the array itself.
pub fn resolve(name: &str, cands: &[Arc<FunctionDef>], types: &[Type], procedure: bool, variadic: bool) -> SqlResult<Option<UserCall>> {
    // Exact matches, unknown literals for text, and whether the call names every parameter.
    type Rank = ((bool, usize), usize, bool);
    let mut best: Vec<(Rank, &Arc<FunctionDef>)> = Vec::new();
    for f in cands.iter().filter(|f| f.procedure == procedure) {
        let inputs: Vec<&FuncArg> = f.args.iter().filter(|a| a.mode.is_input()).collect();
        // Defaults are trailing: the rest must be passed.
        let required = inputs.iter().filter(|a| a.default.is_none()).count();
        let element = inputs.last().filter(|a| a.mode == ArgMode::Variadic).and_then(|a| a.ty.element());
        // A call that omits the VARIADIC argument takes its default, whole.
        let expand = element.filter(|_| !variadic && types.len() >= inputs.len());
        if types.len() < required || (types.len() > inputs.len() && expand.is_none()) || (variadic && element.is_none()) {
            continue;
        }
        let params = inputs.iter().map(|a| &a.ty).take(inputs.len() - usize::from(expand.is_some())).chain(expand.into_iter().cycle());
        let exact = exact_matches(types, params.clone());
        let mut preferred = 0;
        let mut ok = true;
        for (t, param) in types.iter().zip(params) {
            if *t == Type::Unknown {
                if *param == Type::Text {
                    preferred += 1;
                }
            } else if t != param && !can_coerce(t, param, CoercionContext::Implicit) {
                ok = false;
                break;
            }
        }
        if ok {
            best.push(((exact, preferred, expand.is_none()), f));
        }
    }
    best.sort_by_key(|b| std::cmp::Reverse(b.0));
    match best.as_slice() {
        [] => Ok(None),
        [(rank, _), (next, _), ..] if rank == next => {
            Err(SqlError::new(code::AMBIGUOUS_FUNCTION, format!("function {} is not unique", signature(name, types)))
                .with_hint("Could not choose a best candidate function. You might need to add explicit type casts."))
        }
        [((.., whole), f), ..] => {
            let mut targets = f.input_types();
            let mut variadic_from = None;
            if !whole && let Some(Type::Array(element)) = targets.pop() {
                variadic_from = Some(targets.len());
                targets.resize(types.len(), *element);
            }
            Ok(Some(UserCall { def: Arc::clone(f), targets, variadic_from }))
        }
    }
}

/// Whether a user function comes before the text search builtin a call also fits. Postgres
/// compares the two: the one with more exact matches wins, then the one that takes a string for
/// the `unknown` arguments (func_select_candidate).
pub fn precedes_text_search(name: &str, cands: &[Arc<FunctionDef>], types: &[Type], variadic: bool) -> bool {
    use crate::funcs::tsearch;
    if cands.is_empty() {
        return false;
    }
    let scalar = tsearch::resolve(name, types).ok().flatten().map(|b| b.args);
    let Some(builtin) = scalar.or_else(|| tsearch::resolve_srf(name, types).map(|(_, targets, _)| targets)) else { return false };
    let Ok(Some(user)) = resolve(name, cands, types, false, variadic) else { return false };
    match exact_matches(types, user.targets.iter()).cmp(&exact_matches(types, builtin.iter())) {
        std::cmp::Ordering::Greater => return true,
        std::cmp::Ordering::Less => return false,
        std::cmp::Ordering::Equal => {}
    }
    let string = |t: &Type| t.category() == 'S';
    let mut unknown = types.iter().zip(user.targets.iter().zip(&builtin)).filter(|(t, _)| **t == Type::Unknown).map(|(_, p)| p);
    unknown.clone().any(|(u, b)| string(u) && !string(b)) && unknown.all(|(u, b)| string(u) || !string(b))
}

/// The columns of `def` as a FROM item called `name`, by its declaration.
fn item_columns(def: &FunctionDef, name: &str) -> Vec<(String, Type)> {
    let outs: Vec<&FuncArg> = def.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut)).collect();
    if let Some(Type::Composite(oid)) = single_result(&def.ret).map(Type::base) {
        return crate::usertypes::composite_fields(oid).into_iter().map(|f| (f.name, f.ty)).collect();
    }
    match (&def.ret, outs.as_slice()) {
        (FuncReturn::Scalar(t), [out]) => vec![(out.name.clone().unwrap_or_else(|| name.to_owned()), t.clone())],
        (FuncReturn::Scalar(_), [_, _, ..]) => {
            outs.iter().enumerate().map(|(i, a)| (a.name.clone().unwrap_or_else(|| format!("column{}", i + 1)), a.ty.clone())).collect()
        }
        _ => result_columns(def, name),
    }
}

/// The columns of a function item by the declaration of the function, for a call that cannot
/// be bound here.
pub(crate) fn declared_columns(
    catalog: &Catalog,
    call: &ir::FunctionCall,
    alias: Option<&ir::TableAlias>,
    ordinality: bool,
) -> Vec<crate::bind::ScopeCol> {
    let item = alias.map_or_else(|| call.name.base().to_owned(), |a| a.name.clone());
    let candidates = catalog.find_functions(&call.name);
    let def = candidates.iter().find(|f| f.input_types().len() == call.args.len()).or_else(|| candidates.first());
    let mut cols: Vec<(String, Type)> = def.map(|f| item_columns(f, call.name.base())).unwrap_or_default();
    match cols.as_mut_slice() {
        [] => cols.push((item.clone(), Type::Unknown)),
        [(name, _)] if def.is_some() && name == call.name.base() => name.clone_from(&item),
        _ => {}
    }
    if ordinality {
        cols.push(("ordinality".into(), Type::Int8));
    }
    for (col, name) in cols.iter_mut().zip(alias.iter().flat_map(|a| &a.columns)) {
        col.0.clone_from(name);
    }
    cols.into_iter().map(|(name, ty)| crate::bind::ScopeCol::new(Some(item.clone()), name, ty)).collect()
}

/// The columns a set-returning (or table) function yields when it is called `name`, which can be an
/// earlier name of the function in a stored definition.
pub fn result_columns(def: &FunctionDef, name: &str) -> Vec<(String, Type)> {
    match &def.ret {
        FuncReturn::Table(cols) => cols.clone(),
        FuncReturn::SetOf(t) | FuncReturn::Scalar(t) => vec![(name.to_owned(), t.clone())],
        FuncReturn::EventTrigger | FuncReturn::None => Vec::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------------

/// Where a function body runs: read-only (a stable or immutable function), with the
/// transaction writable, or reading a query's transaction and writing through
/// [`pgmem_storage::Txn::with_side`] (a volatile function called from a query).
pub enum Exec<'b, 'a> {
    Read(&'b EvalCtx<'a>),
    Write {
        txn: &'b mut Txn,
        env: &'b SessionEnv,
        state: &'b StatementState,
    },
    /// Reads go to the query's transaction until the first write makes the writable copy, so
    /// a volatile function that writes nothing (a BEFORE trigger setting `NEW` columns) costs
    /// no copy.
    Volatile(&'b EvalCtx<'a>),
}

impl Exec<'_, '_> {
    pub fn txn(&self) -> &Txn {
        match self {
            Exec::Read(c) | Exec::Volatile(c) => c.txn,
            Exec::Write { txn, .. } => txn,
        }
    }

    /// Runs `f` with the transaction as the function's next statement finds it: with the changes that
    /// functions of the calling statement made ([`Txn::with_side`]).
    pub(crate) fn with_txn<R>(&self, f: impl FnOnce(&Txn) -> SqlResult<R>) -> SqlResult<R> {
        match self {
            Exec::Volatile(c) if c.txn.has_side() => c.txn.with_side(|txn| f(txn)),
            _ => f(self.txn()),
        }
    }

    pub fn env(&self) -> &SessionEnv {
        match self {
            Exec::Read(c) | Exec::Volatile(c) => c.env,
            Exec::Write { env, .. } => env,
        }
    }

    pub fn state(&self) -> &StatementState {
        match self {
            Exec::Read(c) | Exec::Volatile(c) => c.state,
            Exec::Write { state, .. } => state,
        }
    }

    /// Runs `f` (the body of `def`) writable if `def` is volatile, read-only otherwise.
    pub(crate) fn for_function<R>(&mut self, def: &FunctionDef, f: impl FnOnce(&mut Exec) -> SqlResult<R>) -> SqlResult<R> {
        let volatile = def.volatility == 'v';
        match self {
            Exec::Read(c) if volatile => f(&mut Exec::Volatile(c)),
            Exec::Volatile(c) if !volatile => f(&mut Exec::Read(c)),
            Exec::Write { txn, env, state } if !volatile => {
                let ctx = EvalCtx::new(txn, &[], env, state);
                f(&mut Exec::Read(&ctx))
            }
            _ => f(self),
        }
    }

    /// Runs one statement with `params` ($1, $2, ... of `types`). It caches its own CTEs and
    /// subqueries, and collects its own partition row movement and AFTER trigger events: the calling statement's are
    /// set aside (CTE and subquery ids come from another binder).
    pub fn statement(&mut self, stmt: &ir::Statement, types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        self.body_statement(Body::Statement, None, Rc::new([]), stmt, types, params)
    }

    /// [`Self::statement`] of the body of a PL/pgSQL function, which may read `tables` if it is a
    /// trigger function; `expression`: the statement is `SELECT` and an expression of the function.
    pub(crate) fn plpgsql_statement(
        &mut self,
        tables: TransitionTables,
        expression: bool,
        stmt: &ir::Statement,
        types: &[Type],
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let body = if expression { Body::Expression } else { Body::Statement };
        self.body_statement(body, None, tables, stmt, types, params)
    }

    /// [`Self::statement`] of the body of a SQL function, which names its `arguments`.
    fn body_statement(
        &mut self,
        body: Body,
        arguments: Option<Rc<BodyArguments>>,
        tables: TransitionTables,
        stmt: &ir::Statement,
        types: &[Type],
        params: &[Value],
    ) -> SqlResult<QueryResult> {
        let state = self.state();
        let constants = state.cte_constants.take();
        let saved = (state.ctes.take(), state.subqueries.take(), state.moved_rows.take(), state.after.take());
        let outer = state.body.replace(body);
        let result = crate::transition::with_tables(tables, || {
            crate::bind::in_body(arguments, || {
                crate::bind::in_expression(body == Body::Expression, || self.statement_inner(stmt, types, params))
            })
        });
        let state = self.state();
        state.body.set(outer);
        *state.cte_constants.borrow_mut() = constants;
        *state.ctes.borrow_mut() = saved.0;
        *state.subqueries.borrow_mut() = saved.1;
        *state.moved_rows.borrow_mut() = saved.2;
        *state.after.borrow_mut() = saved.3;
        result
    }

    fn statement_inner(&mut self, stmt: &ir::Statement, types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        let plain_query = matches!(stmt, ir::Statement::Query(_)) && crate::statement::leading_with(stmt).is_none();
        match self {
            Exec::Read(c) if plain_query => read_query(stmt, types, params, c, c.txn.locker()),
            Exec::Read(_) => Err(match crate::session::command_name(stmt) {
                Some(what) => SqlError::feature_not_supported(format!("{what} is not allowed in a non-volatile function")),
                None => SqlError::feature_not_supported("pgmem runs this statement only in volatile functions"),
            }),
            Exec::Volatile(c) => {
                if plain_query && !c.txn.has_side() {
                    match read_query(stmt, types, params, c, c.txn.query_locker()) {
                        // It met a concurrent change and the calling statement cannot start over: it
                        // runs on a snapshot of its own, unless it called a function that wrote.
                        Err(e) if e.code == code::STATEMENT_RESTART && !c.txn.can_restart() && !c.txn.has_side() => {
                            c.txn.take_lock_restart();
                        }
                        result => return result,
                    }
                }
                let (env, state) = (c.env, c.state);
                c.txn.with_side(|txn| Exec::Write { txn, env, state }.statement_inner(stmt, types, params))
            }
            Exec::Write { txn, env, state } => {
                if matches!(stmt, ir::Statement::Transaction(_)) {
                    return Err(SqlError::new(code::INVALID_TRANSACTION_TERMINATION, "invalid transaction termination"));
                }
                if env.setting("transaction_read_only").is_some_and(|v| v == "on")
                    && let Some(what) =
                        crate::session::read_only_violation(stmt, txn.catalog(), pgmem_types::context::search_path().temp_schema.as_deref())
                {
                    return Err(SqlError::new(
                        code::READ_ONLY_SQL_TRANSACTION,
                        format!("cannot execute {what} in a read-only transaction"),
                    ));
                }
                write_statement(stmt, types, params, txn, env, state)
            }
        }
    }
}

/// Runs a statement of a function body on the writable transaction. One that waited for a lock, or at
/// READ COMMITTED met a row another transaction changed, is undone and runs again on a new snapshot,
/// as `Session::run_in_txn` does with the statement that called the function; that one goes on.
fn write_statement(
    stmt: &ir::Statement,
    types: &[Type],
    params: &[Value],
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let max_restarts = crate::session::max_restarts(env.setting("pgmem.max_statement_restarts").as_deref());
    let mark = StateMark::new(state);
    let mut restarts = 0;
    txn.begin_statement()?;
    let outer = txn.begin_nested();
    let result = loop {
        match write_statement_once(stmt, types, params, txn, env, state) {
            Err(e) if e.code == code::STATEMENT_RESTART => {
                // Not undone: the calling statement may still be able to start over.
                if !txn.undo_nested(&outer) {
                    break Err(e);
                }
                mark.restore(state);
                if !txn.take_lock_restart() {
                    restarts += 1;
                }
                if restarts > max_restarts {
                    break Err(crate::session::gave_up(Some(max_restarts)));
                }
                if let Err(e) = txn.start_over().and_then(|()| txn.begin_statement()) {
                    break Err(e);
                }
            }
            result => break result,
        }
    };
    txn.end_nested(outer);
    result
}

/// What an attempt of a function's statement leaves in the state it shares with the calling statement.
struct StateMark {
    notices: usize,
    settings: usize,
    notifies: usize,
    deferred: usize,
    routed_leaf: Option<pgmem_catalog::Oid>,
}

impl StateMark {
    fn new(state: &StatementState) -> StateMark {
        StateMark {
            notices: state.notices.borrow().len(),
            settings: state.settings.borrow().len(),
            notifies: state.notifies.borrow().len(),
            deferred: state.deferred.borrow().len(),
            routed_leaf: state.routed_leaf.get(),
        }
    }

    /// Forgets what the attempt did; `Exec::body_statement` set the calling statement's part aside.
    fn restore(&self, state: &StatementState) {
        state.notices.borrow_mut().truncate(self.notices);
        state.settings.borrow_mut().truncate(self.settings);
        state.notifies.borrow_mut().truncate(self.notifies);
        state.deferred.borrow_mut().truncate(self.deferred);
        state.routed_leaf.set(self.routed_leaf);
        state.ctes.take();
        state.cte_constants.take();
        state.subqueries.take();
        state.moved_rows.take();
        state.after.take();
    }
}

fn write_statement_once(
    stmt: &ir::Statement,
    types: &[Type],
    params: &[Value],
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let stmt = crate::stored_names::to_run(stmt, txn.catalog());
    let stmt = &*crate::temp_schema::place(&stmt, txn, &env.user)?;
    let mut catalog = txn.catalog().clone();
    let ddl = !matches!(
        stmt,
        ir::Statement::Query(_) | ir::Statement::Insert(_) | ir::Statement::Update(_) | ir::Statement::Delete(_) | ir::Statement::Merge(_)
    );
    if ddl {
        catalog.set_names_in_flight(crate::ddl_claims::relations_in_flight(txn, &catalog));
    }
    // Statements in a function body are checked for the current user: the
    // caller, or the owner of a SECURITY DEFINER function.
    crate::roles::check_statement(stmt, &catalog, env, types)?;
    // Statements in a function body run in the transaction's current type
    // registry (DDL earlier in the body may have added types or enum labels).
    let _ctx = pgmem_types::context::enter(pgmem_types::context::Context {
        types: crate::usertypes::registry(txn.catalog(), txn.uncommitted_enum_values()),
        ..pgmem_types::context::current()
    });
    let mut binder = function_binder(&catalog, types, params, env);
    // A plain view's query is only analyzed: `lock_before` locks what it reads.
    if !matches!(stmt, ir::Statement::CreateView(cv) if !cv.materialized) {
        binder = binder.with_locker(txn.locker());
    }
    binder.checks_constants = matches!(stmt, ir::Statement::CreateView(_));
    if ddl {
        crate::ddl_claims::lock_before(stmt, &catalog, txn, env)?;
    }
    let top = Level::new(Scope::default());
    let result = match stmt {
        ir::Statement::CreateSchema(cs) => crate::session::create_schema(cs, txn, env, state)?,
        _ => crate::statement::exec_statement(stmt, &binder, &binder.statement_ctx(&top), txn, params, env, state)?,
    };
    if ddl {
        crate::ddl_claims::lock_created(stmt, &catalog, txn)?;
    }
    // New objects: their owner and default privileges.
    crate::roles::record_new_relation(stmt, &catalog, txn, env);
    crate::session::record_new_owner(stmt, &catalog, txn, env);
    crate::ddl_claims::claim_changes(&catalog, txn)?;
    if ddl {
        crate::reg::refresh_names(Arc::new(txn.catalog().clone()));
    }
    Ok(result)
}

/// A binder for a statement of a function body, planned for the values of its parameters.
fn function_binder<'a>(catalog: &'a Catalog, types: &[Type], params: &[Value], env: &SessionEnv) -> Binder<'a> {
    let binder = Binder::new(catalog, types)
        .with_bound_params(params)
        .with_pruning(env.setting("enable_partition_pruning").is_none_or(|v| v != "off"));
    binder.set_rls(crate::rls::RlsUser::from_env(catalog, env));
    binder
}

/// Runs a plain query of a function body on the calling statement's transaction.
fn read_query(stmt: &ir::Statement, types: &[Type], params: &[Value], c: &EvalCtx, locker: Locker) -> SqlResult<QueryResult> {
    let ir::Statement::Query(q) = stmt else { return Err(SqlError::internal("not a query")) };
    let catalog = c.txn.catalog().clone();
    crate::roles::check_statement(stmt, &catalog, c.env, types)?;
    let binder = function_binder(&catalog, types, params, c.env).with_locker(locker);
    let top = Level::new(Scope::default());
    let bound = binder.bind_query(q, &binder.statement_ctx(&top))?;
    let ectx = EvalCtx::new(c.txn, params, c.env, c.state);
    let rows = crate::run::run_query(bound.rel, &ectx)?;
    Ok(QueryResult { tag: format!("SELECT {}", rows.len()), columns: bound.columns, returns_rows: true, rows, ..Default::default() })
}

/// The input arguments of the SQL function `def`: their names, and their types.
fn body_arguments(def: &FunctionDef) -> (Rc<BodyArguments>, Vec<Type>) {
    let (names, types) = def.args.iter().filter(|a| a.mode.is_input()).map(|a| (a.name.clone(), a.ty.clone())).unzip();
    (Rc::new(BodyArguments { function: def.name.clone(), names }), types)
}

/// The statements of a SQL function, the names its body has for its arguments and their types.
type BodyStatements<'a> = (Cow<'a, [ir::Statement]>, Option<Rc<BodyArguments>>, Vec<Type>);

/// The statements of the SQL function `def`, with its arguments as parameters: the names that a
/// SQL-standard body has for them, and their types.
fn body_statements(def: &FunctionDef) -> SqlResult<BodyStatements<'_>> {
    if let Some(body) = &def.sql_body {
        let (arguments, types) = standard_arguments(def);
        return Ok((Cow::Borrowed(&body.statements), Some(arguments), types));
    }
    let statements = parse_body(def)?;
    let (arguments, types) = body_arguments(def);
    Ok((Cow::Owned(statements), Some(arguments), types))
}

/// The statements of the body, a string, of the SQL function `def`; an error's position is in it.
fn parse_body(def: &FunctionDef) -> SqlResult<Vec<ir::Statement>> {
    // An empty body is the only one with an empty statement, so their numbers stay.
    let mut statements = pgmem_parse::parse(&def.body).map_err(|e| pgmem_parse::locate_internal(&def.body, &def.body, 0, e))?;
    statements.retain(|s| !matches!(s, ir::Statement::Empty));
    Ok(statements)
}

/// Checks the body of the SQL function `def` as Postgres does when it is created
/// (`fmgr_sql_validator`): each statement is analyzed, though not run, and the last one must
/// return what the function declares.
fn check_sql_body(def: &FunctionDef, catalog: &Catalog) -> SqlResult<()> {
    let in_body = |n: usize, e: SqlError| in_new_body(&def.body, n, e);
    let stmts = pgmem_parse::parse(&def.body).map_err(|e| in_body(0, e))?;
    let mut last = Returned::default();
    for (n, s) in stmts.iter().enumerate().filter(|(_, s)| !matches!(s, ir::Statement::Empty)) {
        let (arguments, params) = body_arguments(def);
        let (columns, simplified) = crate::bind::in_body(Some(arguments), || {
            let binder = Binder::new(catalog, &params);
            (body_columns(s, &params, &binder), binder.read_simplified.get())
        });
        last = match columns {
            Ok(columns) => Returned { columns, simplified },
            // What only pgmem cannot do fails when the function runs.
            Err(e) if unsupported(&e, simplified, catalog) => return Ok(()),
            Err(e) => return Err(in_body(n, e)),
        };
    }
    check_returned_by(def, catalog, &last)
}

/// [`check_returned`] for the `last` statement of the body of `def`.
fn check_returned_by(def: &FunctionDef, catalog: &Catalog, last: &Returned) -> SqlResult<()> {
    check_returned(def, catalog, last.columns.as_deref(), last.simplified)
        .map_err(|e| e.with_context(format!("SQL function \"{}\"", def.name)))
}

/// Whether `e` may be about something PostgreSQL has and pgmem does not. `simplified`: the
/// statement reads a catalog column whose type pgmem simplifies. The error's message says what
/// is missing.
fn unsupported(e: &SqlError, simplified: bool, catalog: &Catalog) -> bool {
    use crate::catalog_views::{builtin_function_named, builtin_relation_named, builtin_type_named};
    use crate::extensions::{provides, provides_operator};
    // The name in `<kind> "name" does not exist`.
    let missing = |kind: &str| e.message.strip_prefix(kind)?.strip_prefix(" \"")?.strip_suffix("\" does not exist");
    match e.code {
        code::FEATURE_NOT_SUPPORTED | code::INTERNAL_ERROR => true,
        code::UNDEFINED_TABLE => missing("relation").is_some_and(|n| builtin_relation_named(n) || provides(catalog, "relation", n)),
        code::UNDEFINED_OBJECT => {
            missing("type").is_some_and(|n| builtin_type_named(n) || provides(catalog, "type", n.trim_end_matches("[]")))
                || missing("text search dictionary").is_some_and(|n| provides(catalog, "dictionary", n))
        }
        code::UNDEFINED_FUNCTION | code::AMBIGUOUS_FUNCTION | code::DATATYPE_MISMATCH | code::CANNOT_COERCE if simplified => true,
        code::UNDEFINED_FUNCTION => {
            if let Some(operator) = e.message.strip_prefix("operator does not exist: ") {
                return crate::reg::written_operator(catalog, operator).is_some_and(|(schema, op, l, r)| {
                    schema.is_none_or(|s| s == pgmem_catalog::PG_CATALOG) && crate::reg::operator_taking(op, l.as_ref(), &r)
                        || provides_operator(catalog, schema, op, l.as_ref(), &r)
                });
            }
            // `function name(types) does not exist`, or a `regproc` / `regprocedure` constant.
            let called = missing("function").or_else(|| e.message.strip_prefix("function "));
            called.and_then(|c| c.split('(').next()).is_some_and(|n| builtin_function_named(n) || provides(catalog, "function", n))
        }
        code::CANNOT_COERCE => {
            let types = e.message.strip_prefix("cannot cast type ").and_then(|t| t.split_once(" to "));
            types
                .and_then(|(from, to)| Some((crate::reg::written_type(from)?, crate::reg::written_type(to)?)))
                .is_some_and(|(from, to)| crate::catalog_views::builtin_cast_exists(from.base().oid(), to.base().oid()))
        }
        _ => false,
    }
}

/// The types of the columns statement `s` of a SQL function body with these parameters returns,
/// bound with `binder`; `None` when it returns no rows.
fn body_columns(s: &ir::Statement, params: &[Type], binder: &Binder) -> SqlResult<Option<Vec<Type>>> {
    let top = Level::new(Scope::default());
    let ctx = Ctx::new(&top);
    let columns = match s {
        _ if crate::statement::leading_with(s).is_some() => crate::statement::describe_with(s, binder, &ctx)?,
        ir::Statement::Query(q) => Some(binder.bind_query(q, &ctx)?.columns),
        ir::Statement::Insert(_) | ir::Statement::Update(_) | ir::Statement::Delete(_) | ir::Statement::Merge(_) => {
            Some(crate::rules::analyze(s, binder, &ctx)?).filter(|cols| !cols.is_empty())
        }
        // Utility statements are not analyzed before they run.
        _ => None,
    };
    let used = binder.params.borrow().len();
    if used > params.len() {
        let e = SqlError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${used}"));
        return Err(crate::bind::at_expr(e, &ir::Expr::Param(used)));
    }
    Ok(columns.map(|c| c.into_iter().map(|c| c.ty).collect()))
}

/// The type of each result of a function that is one value: a lone column of `RETURNS TABLE`
/// makes its type the function's result type.
pub(crate) fn single_result(ret: &FuncReturn) -> Option<&Type> {
    match ret {
        FuncReturn::Table(cols) => match cols.as_slice() {
            [(_, t)] => Some(t),
            _ => None,
        },
        FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => Some(t),
        FuncReturn::EventTrigger | FuncReturn::None => None,
    }
}

/// Checks the columns of a SQL function's last statement against its declared result
/// (`check_sql_fn_retval`): only their number when their types are not PostgreSQL's
/// (`simplified`, see [`unsupported`]).
fn check_returned(def: &FunctionDef, catalog: &Catalog, columns: Option<&[Type]>, simplified: bool) -> SqlResult<()> {
    let outs: Vec<Type> = def.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut)).map(|a| a.ty.clone()).collect();
    // The declared type's name, and its columns when it is a row.
    let (declared, row) = match &def.ret {
        FuncReturn::None | FuncReturn::EventTrigger | FuncReturn::Scalar(Type::Void | Type::Unknown) | FuncReturn::SetOf(Type::Void) => {
            return Ok(());
        }
        FuncReturn::Scalar(Type::Record) if outs.len() > 1 => ("record".to_owned(), Some(outs)),
        ret => match (ret, single_result(ret)) {
            (_, Some(t)) => match t.base() {
                Type::Composite(oid) => (t.name(), Some(crate::usertypes::composite_fields(oid).into_iter().map(|f| f.ty).collect())),
                _ => (t.name(), None),
            },
            (FuncReturn::Table(cols), None) => ("record".to_owned(), Some(cols.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>())),
            _ => return Ok(()),
        },
    };
    let mismatch = |detail: String| {
        let message = format!("return type mismatch in function declared to return {declared}");
        Err(SqlError::new(code::INVALID_FUNCTION_DEFINITION, message).with_detail(detail))
    };
    let assignable = |from: &Type, to: &Type| {
        let context = crate::cast::CoercionContext::Assignment;
        simplified
            || from == to
            || crate::cast::cast_context(from, to).is_some_and(|c| c <= context)
            || crate::usercast::converts(catalog, from, to, context)
    };
    let Some(columns) = columns else {
        return mismatch("Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.".into());
    };
    let single = single_result(&def.ret);
    match row {
        None => match (columns, single) {
            // `RETURNS record` without OUT parameters takes any row.
            (_, Some(Type::Record) | None) => Ok(()),
            ([from], Some(to)) if assignable(from, to) => Ok(()),
            ([from], _) => mismatch(format!("Actual return type is {}.", from.name())),
            _ => mismatch("Final statement must return exactly one column.".into()),
        },
        Some(row) => {
            // One column holding the whole row: of the declared type, or any row for `record`
            // (and any `record` for a row type), as `can_coerce_type` has it.
            if let [from] = columns {
                let (from, to) = (from.base(), single.map_or(Type::Record, Type::base));
                let is_row = |t: &Type| matches!(t, Type::Record | Type::Composite(_));
                if from == to
                    || (is_row(&from) && is_row(&to) && (from == Type::Record || to == Type::Record))
                    || single.is_some_and(|to| crate::cast::converts_row(&from, to))
                    || crate::usercast::find(catalog, &from, &to, crate::cast::CoercionContext::Assignment).is_some()
                {
                    return Ok(());
                }
            }
            for (n, to) in row.iter().enumerate() {
                match columns.get(n) {
                    None => return mismatch("Final statement returns too few columns.".into()),
                    Some(from) if !assignable(from, to) => {
                        return mismatch(format!("Final statement returns {} instead of {} at column {}.", from.name(), to.name(), n + 1));
                    }
                    Some(_) => {}
                }
            }
            if columns.len() > row.len() {
                return mismatch("Final statement returns too many columns.".into());
            }
            Ok(())
        }
    }
}

/// The input argument (from 0) that the SQL function `def` returns as it is, where PostgreSQL's planner puts
/// that in place of the call: `SELECT x` is the whole body.
pub(crate) fn returned_argument(def: &FunctionDef) -> Option<usize> {
    let FuncReturn::Scalar(ret) = &def.ret else { return None };
    let (statements, arguments, types) = body_statements(def).ok()?;
    let [ir::Statement::Query(q)] = &*statements else { return None };
    let ir::SetExpr::Select(select) = &q.body else { return None };
    let [ir::SelectItem::Expr { expr, .. }] = select.projection.as_slice() else { return None };
    let i = match expr {
        ir::Expr::Param(n) => n.checked_sub(1)?,
        ir::Expr::Column(parts) => match arguments?.find(parts)? {
            (i, None) => i,
            _ => return None,
        },
        _ => return None,
    };
    let nothing_else = ir::Select { projection: select.projection.clone(), ..Default::default() };
    if **q != ir::Query::from_body(ir::SetExpr::Select(Box::new(nothing_else))) {
        return None;
    }
    // A strict function that ignores an argument is not inlined. A VARIADIC one is made of several.
    let ignores = def.strict && types.len() > 1;
    let variadic = def.args.iter().any(|a| a.mode == ArgMode::Variadic);
    (!ignores && !variadic && types.get(i) == Some(ret)).then_some(i)
}

/// The query that is the whole body of the SQL function `def`, bound, and its number of columns. None
/// if it is something else, does not bind, or the current user may not call the function.
pub(crate) fn bind_body(def: &FunctionDef, ctx: &EvalCtx) -> Option<(Rel, usize)> {
    let catalog = ctx.txn.catalog();
    crate::roles::check_execute(catalog, ctx.env, def).ok()?;
    let (statements, arguments, types) = body_statements(def).ok()?;
    let [ir::Statement::Query(q)] = &*statements else { return None };
    // The binder takes the names of the arguments when it is made.
    let bind = || function_binder(catalog, &types, &[], ctx.env).bind_query(q, &Ctx::new(&Level::new(Scope::default())));
    let bound = crate::transition::with_tables(Rc::new([]), || crate::bind::in_body(arguments, bind)).ok()?;
    let (width, columns) = (bound.columns.len(), column_types(&bound.columns));
    let rel = match bound.rel {
        Rel::Project { input, exprs } => {
            let casts = result_casts(def, catalog, &columns, |i| exprs.get(i).cloned().unwrap_or(Expr::Col(i))).ok()?;
            Rel::Project { input, exprs: casts.unwrap_or(exprs) }
        }
        rel => match result_casts(def, catalog, &columns, Expr::Col).ok()? {
            Some(exprs) => Rel::Project { input: Box::new(rel), exprs },
            None => rel,
        },
    };
    Some((rel, width))
}

/// Runs a SQL function body; the rows of its last statement, and whether their column is the whole result
/// ([`is_whole_result`]).
fn run_sql(def: &FunctionDef, args: &[Value], planned: bool, exec: &mut Exec) -> SqlResult<(Vec<Row>, bool)> {
    let (statements, arguments, types) = body_statements(def)?;
    let body = if planned || statements.len() != 1 { Body::Statement } else { Body::of(def) };
    let mut last = QueryResult::default();
    for (n, s) in statements.iter().enumerate() {
        last = exec.body_statement(body, arguments.clone(), Rc::new([]), s, &types, args).map_err(|e| match def.sql_body {
            Some(_) => e,
            None => pgmem_parse::locate_internal(&def.body, &def.body, n, e),
        })?;
    }
    let columns = column_types(&last.columns);
    let whole = is_whole(def, exec.txn().catalog(), &columns);
    if let Some(casts) = result_casts(def, exec.txn().catalog(), &columns, Expr::Col)? {
        // A function that returns one value, or a procedure, reads one row.
        if matches!(def.ret, FuncReturn::Scalar(_) | FuncReturn::None) {
            last.rows.truncate(1);
        }
        last.rows = exec.with_txn(|txn| {
            let ctx = EvalCtx::new(txn, &[], exec.env(), exec.state());
            last.rows.iter().map(|row| casts.iter().map(|e| crate::eval::eval(e, row, &ctx)).collect()).collect()
        })?;
    }
    if let Some(shape) = returned_shape(def, &last.columns) {
        last.rows.truncate(1);
        last.rows = last.rows.into_iter().map(|row| vec![Value::Record(shape, row)]).collect();
    }
    Ok((last.rows, whole))
}

/// The type of the record that the SQL function `def`, declared `RETURNS record` without output arguments, makes of
/// the `columns` of its final statement, if the padding of a `char(n)` among them is not to count in a comparison.
fn returned_shape(def: &FunctionDef, columns: &[crate::plan::OutCol]) -> Option<u32> {
    let declared = matches!(def.ret, FuncReturn::Scalar(Type::Record));
    let outs = def.args.iter().any(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut));
    if !declared || outs || !columns.iter().any(|c| c.ty.is_padded()) {
        return None;
    }
    let field = |c: &crate::plan::OutCol| usertype::Field {
        id: 0,
        name: c.name.clone(),
        ty: c.ty.clone(),
        typmod: c.typmod,
        collation: None,
        ndims: 0,
    };
    Some(usertype::bless(columns.iter().map(field).collect()))
}

fn column_types(columns: &[crate::plan::OutCol]) -> Vec<Type> {
    columns.iter().map(|c| c.ty.clone()).collect()
}

/// Whether the final statement's only column, of `columns`, is the whole result of the SQL function `def`: by its
/// type ([`is_whole_result`]), or as a user's cast makes it one.
fn is_whole(def: &FunctionDef, catalog: &Catalog, columns: &[Type]) -> bool {
    match (single_result(&def.ret), columns) {
        (Some(t), [column]) => {
            is_whole_result(column, t) || crate::usercast::find(catalog, column, t, CoercionContext::Assignment).is_some()
        }
        _ => false,
    }
}

/// The conversions of a result row of the SQL function `def`, whose final statement returns `columns`, where a user's
/// cast, that of a row to its parent's or one that drops the padding of a `char(n)` makes one of them
/// (`coerce_fn_result_column`); `source` is the expression of a column. `None`: no such cast does.
fn result_casts(def: &FunctionDef, catalog: &Catalog, columns: &[Type], source: impl Fn(usize) -> Expr) -> SqlResult<Option<Vec<Expr>>> {
    let targets: Vec<Type> = match (&def.ret, single_result(&def.ret)) {
        // A procedure's row is always its output arguments, also when it has only one.
        (FuncReturn::Scalar(Type::Record) | FuncReturn::None, _) => {
            def.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut)).map(|a| a.ty.clone()).collect()
        }
        (_, Some(t)) => match t.base() {
            Type::Composite(oid) if !is_whole(def, catalog, columns) => {
                crate::usertypes::composite_fields(oid).into_iter().map(|f| f.ty).collect()
            }
            _ => vec![t.clone()],
        },
        (FuncReturn::Table(cols), None) => cols.iter().map(|(_, t)| t.clone()).collect(),
        _ => return Ok(None),
    };
    let context = CoercionContext::Assignment;
    let cast = |from: &Type, to: &Type| {
        crate::cast::converts_row(&from.base(), to)
            || crate::cast::drops_padding(from, to)
            || crate::usercast::converts(catalog, from, to, context)
    };
    if targets.len() != columns.len() || !columns.iter().zip(&targets).any(|(from, to)| cast(from, to)) {
        return Ok(None);
    }
    let binder = Binder::new(catalog, &[]);
    let convert = |(i, (from, to)): (usize, (&Type, &Type))| match cast(from, to) {
        true => crate::bind::coerce_assignment(&binder, source(i), from, to, -1, ""),
        false => Ok(source(i)),
    };
    columns.iter().zip(&targets).enumerate().map(convert).collect::<SqlResult<_>>().map(Some)
}

/// Runs function `def` on `args`: its result rows (one row for a scalar function).
pub fn run_function(def: &FunctionDef, args: &[Value], exec: &mut Exec) -> SqlResult<Vec<Row>> {
    in_function_env(def, exec, |exec| run_function_in(def, args, false, exec))
}

/// Runs `f` (the body of `def`) in the function's environment (`fmgr_security_definer`):
/// a SECURITY DEFINER function runs as its owner, and its `SET` options apply to the call
/// (`search_path` to the names its statements resolve). All of it ends with the call,
/// whether it returns or fails.
pub fn in_function_env<R>(def: &FunctionDef, exec: &mut Exec, f: impl FnOnce(&mut Exec) -> SqlResult<R>) -> SqlResult<R> {
    if def.config.is_empty() && !def.security_definer {
        return f(exec);
    }
    let mut env = exec.env().clone();
    let mut path = pgmem_types::context::search_path();
    if def.security_definer {
        let owner = crate::roles::owner_of(exec.txn().catalog(), &env, def.oid);
        env.security_definer = Some(owner.clone());
        path.no_usage = crate::roles::schemas_without_usage(exec.txn().catalog(), &env, &owner);
        path.user = owner;
    }
    for entry in &def.config {
        let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
        let lower = name.to_ascii_lowercase();
        if lower == "role" && env.security_definer.is_some() {
            return Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, "cannot set parameter \"role\" within security-definer function"));
        }
        if let Some(def) = crate::settings::lookup(&lower) {
            crate::roles::check_set_parameter(exec.txn().catalog(), &env, def)?;
        }
        if lower == "search_path" {
            path.entries = pgmem_types::context::SearchPath::parse(value);
        }
        // Stored in the form the session keeps it (units resolved), as `SET` would.
        let stored = crate::session::validate_setting(&lower, value, env.setting(&lower).as_deref()).unwrap_or_else(|_| value.to_owned());
        env.settings.insert(lower, stored);
    }
    let _path = pgmem_types::context::enter(pgmem_types::context::Context { search_path: path, ..pgmem_types::context::current() });
    match exec {
        Exec::Read(c) => {
            let ctx = EvalCtx { outer: c.outer.clone(), ..EvalCtx::new(c.txn, c.params, &env, c.state) };
            f(&mut Exec::Read(&ctx))
        }
        Exec::Volatile(c) => {
            let ctx = EvalCtx { outer: c.outer.clone(), ..EvalCtx::new(c.txn, c.params, &env, c.state) };
            f(&mut Exec::Volatile(&ctx))
        }
        Exec::Write { txn, state, .. } => f(&mut Exec::Write { txn, env: &env, state }),
    }
}

/// The `columns` values of a result row that may hold them all in one composite value.
fn whole_row(mut row: Row, columns: usize) -> SqlResult<Row> {
    if columns < 2 || row.len() != 1 {
        return Ok(row);
    }
    match row.pop() {
        Some(Value::Record(_, fields)) if fields.len() == columns => Ok(fields),
        Some(Value::Record(_, fields)) => {
            let (n, s) = (fields.len(), if fields.len() == 1 { "" } else { "s" });
            Err(SqlError::new(code::DATATYPE_MISMATCH, "function return row and query-specified return row do not match")
                .with_detail(format!("Returned row contains {n} attribute{s}, but query expects {columns}.")))
        }
        Some(Value::Null) => Ok(vec![Value::Null; columns]),
        other => Ok(other.into_iter().collect()),
    }
}

/// `planned`: the statements of a SQL function are planned for `args` in any case.
fn run_function_in(def: &FunctionDef, args: &[Value], planned: bool, exec: &mut Exec) -> SqlResult<Vec<Row>> {
    let _guard = enter_call()?;
    if def.strict && args.iter().any(Value::is_null) {
        return Ok(if def.returns_set() { Vec::new() } else { vec![vec![Value::Null]] });
    }
    // Errors inside the body point into the body, not into the calling query.
    let (rows, whole) = exec
        .for_function(def, |exec| match def.language.as_str() {
            // RETURN gives the value itself. The rows of a set have a column for each attribute.
            "plpgsql" => Ok((crate::plpgsql::run_function(def, args, exec)?, !def.returns_set())),
            INTERNAL_LANGUAGE => match &def.ret {
                FuncReturn::Scalar(t) => Ok((vec![vec![crate::funcs::range::run_constructor(t, args)?]], true)),
                _ => Err(SqlError::internal("not a range constructor")),
            },
            _ => run_sql(def, args, planned, exec),
        })
        .map_err(SqlError::without_position)?;
    let coerce_row = |row: Row, types: &[Type]| -> SqlResult<Row> {
        row.into_iter().zip(types).map(|(v, t)| crate::cast::cast_value(v, t, -1)).collect()
    };
    Ok(match &def.ret {
        FuncReturn::Scalar(Type::Void) => vec![vec![Value::Text(String::new())]],
        FuncReturn::Scalar(Type::Record) => {
            let outs: Vec<_> = def.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut)).collect();
            vec![vec![rows.into_iter().next().map_or(Value::Null, |mut r| match r.as_mut_slice() {
                [Value::Record(RECORD_OID, fields)] => Value::Record(out_shape(&outs), std::mem::take(fields)),
                [v @ Value::Record(..)] => v.clone(),
                [Value::Null] if outs.len() > 1 => Value::Null,
                _ => Value::Record(out_shape(&outs), r),
            })]]
        }
        FuncReturn::Scalar(t) => {
            let row = rows.into_iter().next().map(|r| if whole { Ok(r) } else { as_composite(def, r, t) }).transpose()?;
            let v = row.and_then(|r| r.into_iter().next()).unwrap_or(Value::Null);
            vec![vec![crate::cast::cast_value(v, t, -1)?]]
        }
        FuncReturn::SetOf(t) => {
            let one = |r: Row| {
                let r = if whole { r } else { as_composite(def, r, t)? };
                coerce_row(r.into_iter().take(1).collect(), std::slice::from_ref(t))
            };
            rows.into_iter().map(one).collect::<SqlResult<_>>()?
        }
        FuncReturn::Table(cols) => {
            let types: Vec<Type> = cols.iter().map(|(_, t)| t.clone()).collect();
            let one = |r: Row| match types.as_slice() {
                [t] if !whole && def.language == "sql" => coerce_row(as_composite(def, r, t)?, &types),
                _ => coerce_row(whole_row(r, types.len())?, &types),
            };
            rows.into_iter().map(one).collect::<SqlResult<_>>()?
        }
        // A procedure's output arguments, as its CALL returns them.
        FuncReturn::EventTrigger | FuncReturn::None => rows,
    })
}

/// The type of the record made of the output arguments `outs`: one that has their types if the padding of a
/// `char(n)` among them is not to count in a comparison.
fn out_shape(outs: &[&FuncArg]) -> u32 {
    if !outs.iter().any(|a| a.ty.is_padded()) {
        return RECORD_OID;
    }
    let field = |(i, a): (usize, &&FuncArg)| usertype::Field {
        id: 0,
        name: a.name.clone().unwrap_or_else(|| format!("column{}", i + 1)),
        ty: a.ty.clone(),
        typmod: -1,
        collation: None,
        ndims: 0,
    };
    usertype::bless(outs.iter().enumerate().map(field).collect())
}

/// Whether the only column of a SQL function's final statement, of type `column`, is the value of the result type `t`
/// and not its only attribute. Its type decides, as a NULL can be either (`check_sql_fn_retval`).
fn is_whole_result(column: &Type, t: &Type) -> bool {
    let Type::Composite(oid) = t.base() else { return true };
    match column.base() {
        Type::Record => true,
        Type::Composite(c) => {
            c == oid
                || crate::cast::converts_row(&column.base(), t)
                || !matches!(crate::usertypes::composite_fields(oid).as_slice(), [f] if f.ty.base() == column.base())
        }
        _ => false,
    }
}

/// `row`, a result of a function that returns `t`: a row with a column for each attribute of a composite type as one
/// value of it (`check_sql_fn_retval`).
fn as_composite(def: &FunctionDef, row: Row, t: &Type) -> SqlResult<Row> {
    let Type::Composite(oid) = t.base() else { return Ok(row) };
    let fields = crate::usertypes::composite_fields(oid);
    if row.len() != fields.len() && def.language != "sql" {
        return Ok(row);
    }
    if row.len() != fields.len() {
        let detail = if row.len() < fields.len() { "few" } else { "many" };
        return Err(SqlError::new(
            code::INVALID_FUNCTION_DEFINITION,
            format!("return type mismatch in function declared to return {}", t.name()),
        )
        .with_detail(format!("Final statement returns too {detail} columns.")));
    }
    let values = row.into_iter().zip(&fields).map(|(v, f)| crate::cast::cast_value(v, &f.ty, f.typmod)).collect::<SqlResult<_>>()?;
    Ok(vec![Value::Record(oid, values)])
}

fn function_of(ctx: &EvalCtx, a: &[Value]) -> SqlResult<Arc<FunctionDef>> {
    let Some(Value::Oid(oid)) = a.first() else { return Err(SqlError::internal("user function call without its OID")) };
    ctx.txn
        .catalog()
        .function_by_oid(*oid)
        .cloned()
        .ok_or_else(|| SqlError::new(code::UNDEFINED_FUNCTION, format!("cache lookup failed for function {oid}")))
}

/// `Expr::Call` implementation of a scalar user function (argument 0 is its OID).
pub fn call_scalar(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    scalar(a, false, ctx)
}

/// [`call_scalar`] of a SQL function that PostgreSQL does not inline because of its arguments.
pub(crate) fn call_scalar_planned(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    scalar(a, true, ctx)
}

fn scalar(a: &[Value], planned: bool, ctx: &EvalCtx) -> SqlResult<Value> {
    let def = function_of(ctx, a)?;
    let rows = in_function_env(&def, &mut Exec::Read(ctx), |exec| run_function_in(&def, &a[1..], planned, exec))?;
    Ok(rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or(Value::Null))
}

/// A set-returning user function: argument 0 is its OID.
pub(crate) const USER_SRF: crate::plan::Srf = crate::plan::Srf { name: "user function", f: call_set };

/// Function-scan implementation of a set-returning user function (argument 0 is its OID).
pub fn call_set(a: &[Value], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    set(a, false, ctx)
}

/// [`call_set`] of a SQL function that PostgreSQL does not inline because of its arguments.
pub(crate) fn call_set_planned(a: &[Value], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    set(a, true, ctx)
}

fn set(a: &[Value], planned: bool, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let def = function_of(ctx, a)?;
    in_function_env(&def, &mut Exec::Read(ctx), |exec| run_function_in(&def, &a[1..], planned, exec))
}

/// An OUT or INOUT argument of a CALL: its position among the arguments, and the column of the
/// result row it is returned in.
pub(crate) struct CallOutput {
    pub position: usize,
    pub name: String,
    pub ty: Type,
}

/// A CALL's procedure, the values passed to it as bound expressions, and its output arguments.
struct ResolvedCall {
    call: UserCall,
    passed: Vec<Expr>,
    outputs: Vec<CallOutput>,
}

fn resolve_call(name: &ir::ObjectName, args: &[ir::Expr], binder: &Binder) -> SqlResult<ResolvedCall> {
    let top = Level::new(Scope::default());
    let ctx = Ctx::new(&top).with_clause(crate::bind::Clause::CallArg);
    let bound = args.iter().map(|a| binder.bind_expr(a, &ctx)).collect::<SqlResult<Vec<_>>>()?;
    let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
    // CALL passes an argument for each OUT parameter too; only its type matters.
    let cands: Vec<Arc<FunctionDef>> = binder
        .catalog
        .find_functions(name)
        .into_iter()
        .map(|f| {
            if f.args.iter().all(|a| a.mode.is_input()) {
                return f;
            }
            let mut f = (*f).clone();
            f.args.iter_mut().filter(|a| a.mode == ArgMode::Out).for_each(|a| a.mode = ArgMode::InOut);
            Arc::new(f)
        })
        .collect();
    let Some(mut call) = resolve(name.base(), &cands, &types, true, false)? else {
        return Err(SqlError::undefined_function(format!("procedure {} does not exist", signature(&name.to_string(), &types)))
            .with_hint("No procedure matches the given name and argument types. You might need to add explicit type casts."));
    };
    if let Some(def) = binder.catalog.function_by_oid(call.def.oid) {
        call.def = Arc::clone(def);
    }
    // Converting a `$n` of unknown type gives it the parameter's.
    let passed = bound
        .into_iter()
        .zip(&call.targets)
        .map(|((e, t), target)| crate::bind::coerce(binder, e, &t, target, CoercionContext::Implicit))
        .collect::<SqlResult<Vec<_>>>()?;
    let outputs = call
        .def
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut))
        .enumerate()
        .map(|(n, (position, a))| CallOutput {
            position,
            name: a.name.clone().unwrap_or_else(|| format!("column{}", n + 1)),
            ty: a.ty.clone(),
        })
        .collect();
    Ok(ResolvedCall { call, passed, outputs })
}

/// The output arguments of `CALL name(args)`.
pub(crate) fn call_outputs(name: &ir::ObjectName, args: &[ir::Expr], binder: &Binder) -> SqlResult<Vec<CallOutput>> {
    Ok(resolve_call(name, args, binder)?.outputs)
}

/// The columns of `CALL name(args)`: its output arguments (None: it returns no row).
pub(crate) fn call_columns(name: &ir::ObjectName, args: &[ir::Expr], binder: &Binder) -> SqlResult<Option<Vec<crate::plan::OutCol>>> {
    let outputs = call_outputs(name, args, binder)?;
    Ok((!outputs.is_empty()).then(|| outputs.iter().map(|o| crate::plan::OutCol::new(&o.name, o.ty.clone())).collect()))
}

/// CALL name(args): one row with the output arguments, if the procedure has any.
pub(crate) fn call(
    name: &ir::ObjectName,
    args: &[ir::Expr],
    binder: &Binder,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let ResolvedCall { call, mut passed, outputs } = resolve_call(name, args, binder)?;
    crate::roles::check_execute(binder.catalog, env, &call.def)?;
    // `args` line up with every parameter, `values` with the input ones.
    let mode = |i: usize| call.def.args.get(i).map_or(ArgMode::Variadic, |a| a.mode);
    let mut values = Vec::with_capacity(call.targets.len());
    {
        let ectx = EvalCtx::new(txn, params, env, state);
        call.collect_variadic(&mut passed, 0);
        let given = passed.len();
        for (_, e) in passed.iter().enumerate().filter(|(i, _)| mode(*i).is_input()) {
            values.push(crate::eval::eval(e, &[], &ectx)?);
        }
        // Defaults of omitted arguments.
        let top = Level::new(Scope::default());
        for a in call.def.args.iter().skip(given).filter(|a| a.mode.is_input()) {
            let d = a.default.as_ref().ok_or_else(|| SqlError::internal("missing argument"))?;
            let (e, t) = binder.bind_expr(d, &Ctx::new(&top))?;
            let e = crate::bind::coerce(binder, e, &t, &a.ty, CoercionContext::Assignment)?;
            values.push(crate::eval::eval(&e, &[], &ectx)?);
        }
    }
    let mut exec = Exec::Write { txn, env, state };
    let rows = run_function(&call.def, &values, &mut exec)?;
    if outputs.is_empty() {
        return Ok(tag("CALL"));
    }
    let row = rows.into_iter().next().ok_or_else(|| SqlError::internal("procedure returned null record"))?;
    let row = row.into_iter().zip(&outputs).map(|(v, o)| crate::cast::cast_value(v, &o.ty, -1)).collect::<SqlResult<Row>>()?;
    let columns = outputs.iter().map(|o| crate::plan::OutCol::new(&o.name, o.ty.clone())).collect();
    Ok(QueryResult { tag: "CALL".into(), columns, returns_rows: true, rows: vec![row], ..Default::default() })
}

/// DO [LANGUAGE plpgsql] body.
pub(crate) fn do_block(language: &str, body: &str, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    if language != "plpgsql" {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("language \"{language}\" does not exist")));
    }
    let mut exec = Exec::Write { txn, env, state };
    let _guard = enter_call()?;
    crate::plpgsql::run_block(body, &mut exec)?;
    Ok(tag("DO"))
}
