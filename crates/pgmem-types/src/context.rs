//! The session settings that change how values are read and printed (`TimeZone`, the date
//! field order of `DateStyle`), the statement's start time for `'now'` / `'today'` input, and
//! the user-defined types visible to the transaction (enum labels, composite fields).
//!
//! Input and output functions are called from many places (casts, literal folding at bind
//! time, wire encoding) that don't carry the session, so the session installs its context for
//! the duration of each synchronous unit of work with [`enter`], and the codecs read it with
//! [`current`]. Outside any session the context is UTC with MDY order, matching pgmem's
//! defaults.

use crate::usertype::{CastDef, Registry};
use crate::zone::Zone;
use crate::{RegKind, SqlResult, Type, Value};
use std::any::Any;
use std::cell::RefCell;
use std::sync::Arc;

/// The order `DateStyle` gives to ambiguous numeric dates (`1/2/2024`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DateOrder {
    #[default]
    Mdy,
    Dmy,
    Ymd,
}

/// The output half of `DateStyle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DateStyle {
    #[default]
    Iso,
    Sql,
    Postgres,
    German,
}

/// `IntervalStyle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum IntervalStyle {
    #[default]
    Postgres,
    PostgresVerbose,
    SqlStandard,
    Iso8601,
}

/// The settings that shape text output of dates, intervals and floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputStyle {
    pub date_style: DateStyle,
    pub date_order: DateOrder,
    pub interval_style: IntervalStyle,
    pub extra_float_digits: i32,
}

impl Default for OutputStyle {
    fn default() -> OutputStyle {
        OutputStyle {
            date_style: DateStyle::Iso,
            date_order: DateOrder::Mdy,
            interval_style: IntervalStyle::Postgres,
            extra_float_digits: 1,
        }
    }
}

/// The input and output functions of the `reg*` types, over the session's catalog and the
/// search path in effect.
pub trait RegCatalog: Any + Send + Sync {
    /// The name the object `oid` prints as.
    fn name(&self, kind: RegKind, oid: u32) -> String;
    /// The value `text` names.
    fn read(&self, kind: RegKind, text: &str) -> SqlResult<Value>;
}

/// The session's [`RegCatalog`].
#[derive(Clone)]
pub struct RegNames(pub Arc<dyn RegCatalog>);

impl std::fmt::Debug for RegNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RegNames")
    }
}

impl PartialEq for RegNames {
    fn eq(&self, other: &RegNames) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Context {
    pub zone: Zone,
    pub date_order: DateOrder,
    pub date_style: DateStyle,
    pub interval_style: IntervalStyle,
    pub extra_float_digits: i32,
    /// Statement start, microseconds since 2000-01-01 UTC (for `'now'`, `'today'`, ...).
    pub now: i64,
    /// User-defined types of the running transaction's catalog.
    pub types: Arc<Registry>,
    /// `bytea_output = escape` (the default is hex).
    pub bytea_escape: bool,
    pub search_path: SearchPath,
    /// The database the session is connected to; empty outside a session.
    pub database: String,
    /// While a stored expression is analyzed: what some of its names stand for.
    pub pins: Option<Arc<Pins>>,
    /// Functions under made-up names that no search path or stored expression has, while it is found out
    /// which function each call in a definition is of.
    pub stand_ins: Option<Arc<Pins>>,
    /// `None` outside a session: a `reg*` value prints the name it was made with.
    pub reg_names: Option<RegNames>,
}

/// The relations and functions the names in a stored expression stand for, by OID, as resolved
/// when it was stored: they are found whatever they are called now. A function name can stand
/// for several overloads; one that is used without being
/// called by name (by a cast, or a `regproc` constant) has an empty name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pins {
    pub relations: Vec<(Vec<String>, u32)>,
    pub functions: Vec<(Vec<String>, u32)>,
    /// The user-defined casts there were. `None`: it is analyzed with those there are now.
    pub casts: Option<Vec<Arc<CastDef>>>,
}

/// The session's `search_path` setting, as the catalog resolves names with it.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchPath {
    /// The setting's entries, unquoted (`"$user"` stays `$user`).
    pub entries: Vec<String>,
    /// The current role (`$user`).
    pub user: String,
    /// The session's temporary schema (`pg_temp_N`), once it has one.
    pub temp_schema: Option<String>,
    /// Existing schemas the current role has no USAGE on (empty for superusers): a qualified
    /// type name in one is refused.
    pub no_usage: Vec<String>,
}

impl Default for SearchPath {
    fn default() -> SearchPath {
        SearchPath { entries: vec!["$user".into(), "public".into()], user: String::new(), temp_schema: None, no_usage: Vec::new() }
    }
}

impl SearchPath {
    /// Parses a `search_path` value: comma-separated identifiers, double quotes preserving
    /// case, unquoted names folded to lower case.
    pub fn parse(setting: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut quoted = false;
        let mut was_quoted = false;
        let mut chars = setting.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' if quoted && chars.peek() == Some(&'"') => {
                    cur.push('"');
                    chars.next();
                }
                '"' => {
                    quoted = !quoted;
                    was_quoted = true;
                }
                ',' if !quoted => {
                    push_entry(&mut out, &cur, was_quoted);
                    cur.clear();
                    was_quoted = false;
                }
                c if !quoted && c.is_whitespace() => {}
                c => cur.push(if quoted { c } else { c.to_ascii_lowercase() }),
            }
        }
        push_entry(&mut out, &cur, was_quoted);
        out
    }
}

fn push_entry(out: &mut Vec<String>, name: &str, quoted: bool) {
    if !name.is_empty() || quoted {
        out.push(name.to_owned());
    }
}

impl Default for Context {
    fn default() -> Context {
        Context {
            zone: Zone::utc(),
            date_order: DateOrder::Mdy,
            date_style: DateStyle::Iso,
            interval_style: IntervalStyle::Postgres,
            extra_float_digits: 1,
            now: 0,
            types: Arc::default(),
            bytea_escape: false,
            search_path: SearchPath::default(),
            database: String::new(),
            pins: None,
            stand_ins: None,
            reg_names: None,
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

/// The context in effect on this thread.
pub fn current() -> Context {
    CURRENT.with(|c| c.borrow().clone().unwrap_or_default())
}

/// Runs `f` with the current zone without cloning the context.
pub fn with_zone<R>(f: impl FnOnce(&Zone) -> R) -> R {
    CURRENT.with(|c| match c.borrow().as_ref() {
        Some(ctx) => f(&ctx.zone),
        None => f(&Zone::utc()),
    })
}

/// The output styles in effect on this thread.
pub fn output_style() -> OutputStyle {
    CURRENT.with(|c| match c.borrow().as_ref() {
        Some(ctx) => OutputStyle {
            date_style: ctx.date_style,
            date_order: ctx.date_order,
            interval_style: ctx.interval_style,
            extra_float_digits: ctx.extra_float_digits,
        },
        None => OutputStyle::default(),
    })
}

/// The search path in effect on this thread.
pub fn search_path() -> SearchPath {
    CURRENT.with(|c| c.borrow().as_ref().map(|ctx| ctx.search_path.clone()).unwrap_or_default())
}

/// Whether `name` is the database of the session on this thread. Any name is outside a session.
pub fn is_current_database(name: &str) -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_none_or(|ctx| ctx.database.is_empty() || ctx.database == name))
}

/// Runs `f` with the search path replaced by `entries` (resolving a stored view's names as
/// at its creation). Names pinned outside it are not pinned in it.
pub fn with_search_path<R>(entries: &[String], f: impl FnOnce() -> R) -> R {
    with_names(entries, None, f)
}

/// Runs `f`, which analyzes a stored expression, with the search path it was stored with and
/// the objects its names stand for.
pub fn with_pins<R>(entries: &[String], pins: &Arc<Pins>, f: impl FnOnce() -> R) -> R {
    with_names(entries, Some(Arc::clone(pins)), f)
}

fn with_names<R>(entries: &[String], pins: Option<Arc<Pins>>, f: impl FnOnce() -> R) -> R {
    let mut ctx = current();
    ctx.search_path.entries = entries.to_vec();
    ctx.pins = pins;
    let _g = enter(ctx);
    f()
}

/// The relation the stored expression being analyzed calls `name`.
pub fn pinned_relation(name: &[String]) -> Option<u32> {
    CURRENT.with(|c| {
        let c = c.borrow();
        let pins = c.as_ref()?.pins.as_ref()?;
        pins.relations.iter().find(|(n, _)| n == name).map(|(_, oid)| *oid)
    })
}

/// Runs `f`, which prints a stored query, with the casts it was stored with.
pub fn with_casts<R>(pins: &Arc<Pins>, f: impl FnOnce() -> R) -> R {
    let _g = enter(Context { pins: Some(Arc::clone(pins)), ..current() });
    f()
}

/// Runs `f`, which analyzes an expression of another object than the stored query being analyzed (a domain's
/// CHECK constraint, a column's generation expression): the casts of that query are not its own.
pub fn without_casts<R>(f: impl FnOnce() -> R) -> R {
    let pins = CURRENT.with(|c| c.borrow().as_ref().and_then(|ctx| ctx.pins.clone()));
    let _g = pins.filter(|p| p.casts.is_some()).map(|p| {
        let pins = Pins { relations: p.relations.clone(), functions: p.functions.clone(), casts: None };
        enter(Context { pins: Some(Arc::new(pins)), ..current() })
    });
    f()
}

/// The user-defined cast from `source` to `target` among those the stored query being analyzed was stored with.
/// The outer `None`: no such query is analyzed.
pub fn pinned_cast(source: &Type, target: &Type) -> Option<Option<Arc<CastDef>>> {
    CURRENT.with(|c| {
        let c = c.borrow();
        let casts = c.as_ref()?.pins.as_ref()?.casts.as_ref()?;
        Some(casts.iter().find(|c| c.source == *source && c.target == *target).cloned())
    })
}

/// Runs `f`, in which the names in `functions` stand for those functions, whatever stored expression is
/// analyzed.
pub fn with_stand_ins<R>(functions: Vec<(Vec<String>, u32)>, f: impl FnOnce() -> R) -> R {
    let _g = enter(Context { stand_ins: Some(Arc::new(Pins { functions, ..Pins::default() })), ..current() });
    f()
}

/// The functions the stored expression being analyzed calls `name` (none: not pinned).
pub fn pinned_functions(name: &[String]) -> Vec<u32> {
    CURRENT.with(|c| {
        let c = c.borrow();
        let pins = c.iter().flat_map(|ctx| ctx.pins.iter().chain(&ctx.stand_ins));
        pins.flat_map(|p| &p.functions).filter(|(n, _)| n == name).map(|(_, oid)| *oid).collect()
    })
}

/// The name the object `oid` prints as under the search path in effect; `None` outside a
/// session.
pub fn reg_name(kind: RegKind, oid: u32) -> Option<String> {
    reg_names().map(|n| n.0.name(kind, oid))
}

/// The `reg*` value `text` names under the search path in effect; `None` outside a session.
pub fn read_reg(kind: RegKind, text: &str) -> Option<SqlResult<Value>> {
    reg_names().map(|n| n.0.read(kind, text))
}

/// The [`RegCatalog`] in effect on this thread.
pub fn reg_names() -> Option<RegNames> {
    CURRENT.with(|c| c.borrow().as_ref().and_then(|ctx| ctx.reg_names.clone()))
}

/// Whether `bytea_output` is `escape` on this thread.
pub fn bytea_escape() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|ctx| ctx.bytea_escape))
}

/// Runs `f` with the current user-type registry without cloning the context.
pub fn with_types<R>(f: impl FnOnce(&Registry) -> R) -> R {
    CURRENT.with(|c| match c.borrow().as_ref() {
        Some(ctx) => f(&ctx.types),
        None => f(&Registry::default()),
    })
}

/// Restores the previous context when dropped.
#[must_use = "the context is reset when the guard is dropped"]
pub struct Guard(Option<Context>);

impl Drop for Guard {
    fn drop(&mut self) {
        let prev = self.0.take();
        CURRENT.with(|c| *c.borrow_mut() = prev);
    }
}

/// Installs `ctx` on this thread until the returned guard is dropped.
pub fn enter(ctx: Context) -> Guard {
    Guard(CURRENT.with(|c| c.borrow_mut().replace(ctx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_nest_and_restore() {
        assert!(current().zone.is_utc());
        let ny = Zone::from_setting("America/New_York").expect("zone");
        {
            let _g = enter(Context { zone: ny.clone(), ..Context::default() });
            assert_eq!(current().zone, ny);
            {
                let _inner = enter(Context::default());
                assert!(current().zone.is_utc());
            }
            assert_eq!(current().zone, ny);
        }
        assert!(current().zone.is_utc());
    }
}
