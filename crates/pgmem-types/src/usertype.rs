//! User-defined types: enums, domains, ranges and composite types (including table row types).
//!
//! [`Type`] and [`Value`] identify a user type by OID only, so they stay small and their
//! identity survives `ALTER TYPE`. The definitions live in a [`Registry`] built from the
//! running transaction's catalog and installed with the session context (see
//! [`crate::context`]); text and binary I/O, ordering and type names look them up there, the
//! way Postgres consults the syscache.

use crate::{SqlError, SqlResult, Type, Value, code};
use std::any::Any;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// `record`: the type of `ROW(...)` and of rows without a named composite type.
pub const RECORD_OID: u32 = 2249;
/// `record[]`.
pub const RECORD_ARRAY_OID: u32 = 2287;

/// One enum label. Labels are kept in sort order; `sort` is Postgres' `enumsortorder`.
#[derive(Clone, Debug, PartialEq)]
pub struct EnumLabel {
    pub oid: u32,
    pub sort: f32,
    pub label: String,
}

/// One attribute of a composite type.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// Tells the attribute from every other one its type has or had, whatever they are called (what
    /// `attnum` does in PostgreSQL). 0 in a record.
    pub id: u32,
    pub name: String,
    pub ty: Type,
    pub typmod: i32,
    /// The collation's OID when `COLLATE` names another than the type's default (`attcollation`).
    pub collation: Option<u32>,
    /// The array dimensions the attribute was declared with (`attndims`).
    pub ndims: i16,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UserKind {
    /// Labels in sort order.
    Enum { labels: Vec<EnumLabel> },
    /// The constraints (CHECK expressions, DEFAULT) are catalog-level; the executor enforces
    /// them. Only what I/O needs is here.
    /// `collation` is `typcollation` (0 for a base type without collations).
    Domain { base: Type, typmod: i32, not_null: bool, collation: u32 },
    /// `relid` is the table a row type belongs to, or the `pg_class` entry (relkind `c`) of a
    /// `CREATE TYPE ... AS (...)` type.
    Composite { fields: Vec<Field>, relid: u32 },
    /// `CREATE TYPE ... AS RANGE`; `multirange` is the OID of its multirange type.
    Range { subtype: Type, multirange: u32 },
    /// The multirange type of the range type `range`.
    Multirange { subtype: Type, range: u32 },
}

/// A user-defined cast (`pg_cast` rows with a user OID).
#[derive(Clone, Debug, PartialEq)]
pub struct CastDef {
    pub oid: u32,
    pub source: Type,
    pub target: Type,
    /// The conversion function, None for binary-coercible and I/O-conversion casts.
    pub function: Option<u32>,
    /// `castcontext`: `i`, `a` or `e`.
    pub context: char,
    /// `castmethod`: `f` (function), `b` (binary) or `i` (I/O conversion).
    pub method: char,
    /// The number of arguments of the conversion function (1 to 3).
    pub function_args: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserType {
    pub oid: u32,
    /// The OID of `_name`, the type's array type.
    pub array_oid: u32,
    pub name: String,
    /// The schema the type lives in.
    pub schema: String,
    pub kind: UserKind,
}

impl UserType {
    pub fn label(&self, label_oid: u32) -> Option<&EnumLabel> {
        match &self.kind {
            UserKind::Enum { labels } => labels.iter().find(|l| l.oid == label_oid),
            _ => None,
        }
    }

    pub fn fields(&self) -> &[Field] {
        match &self.kind {
            UserKind::Composite { fields, .. } => fields,
            _ => &[],
        }
    }

    /// The `Type` this definition describes.
    pub fn as_type(&self) -> Type {
        match self.kind {
            UserKind::Enum { .. } => Type::Enum(self.oid),
            UserKind::Domain { .. } => Type::Domain(self.oid),
            UserKind::Composite { .. } => Type::Composite(self.oid),
            UserKind::Range { .. } => Type::Range(self.oid),
            UserKind::Multirange { .. } => Type::Multirange(self.oid),
        }
    }
}

/// Where a [`Registry`] finds the types it was not given: the running statement's catalog. Asked
/// for one type at a time, so that a statement does not pay for the types it does not use.
pub trait TypeSource: Any + Send + Sync + std::fmt::Debug {
    fn by_oid(&self, oid: u32) -> Option<Arc<UserType>>;
    fn by_name(&self, schema: &str, name: &str) -> Option<Arc<UserType>>;
    /// The element type OID of a user type's array type.
    fn array_element(&self, array_oid: u32) -> Option<u32>;
    /// The row types of the direct parents of the table of row type `child`.
    fn row_parents(&self, child: u32) -> Vec<u32>;
    /// The composite type that the table of row type `row` was created `OF`.
    fn typed_as(&self, row: u32) -> Option<u32>;
}

/// The user types visible to a statement, by OID (and array OID).
#[derive(Clone, Debug, Default)]
pub struct Registry {
    source: Option<Arc<dyn TypeSource>>,
    /// The types given one by one, which come before the source's.
    types: HashMap<u32, Arc<UserType>>,
    /// Array type OID → element type OID.
    arrays: HashMap<u32, u32>,
    /// Enum labels the running transaction added that it may not use yet (Postgres'
    /// `uncommitted_enum_values`, see [`check_safe_enum_use`]).
    uncommitted_enum_values: HashSet<u32>,
    /// Where the installed extensions that provide a builtin type keep it: `typname` → schema.
    extension_types: HashMap<&'static str, String>,
}

impl PartialEq for Registry {
    fn eq(&self, other: &Registry) -> bool {
        let same_source = match (&self.source, &other.source) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        same_source
            && self.types == other.types
            && self.uncommitted_enum_values == other.uncommitted_enum_values
            && self.extension_types == other.extension_types
    }
}

impl Registry {
    pub fn new(types: impl IntoIterator<Item = Arc<UserType>>) -> Registry {
        let mut r = Registry::default();
        for t in types {
            if t.array_oid != 0 {
                r.arrays.insert(t.array_oid, t.oid);
            }
            r.types.insert(t.oid, t);
        }
        r
    }

    /// The types of `source`.
    pub fn from_source(source: Arc<dyn TypeSource>) -> Registry {
        Registry { source: Some(source), ..Registry::default() }
    }

    /// The source, if it is a `T` and all the types are the source's.
    pub fn only_source<T: TypeSource>(&self) -> Option<&T> {
        let source: &dyn Any = self.source.as_deref().filter(|_| self.types.is_empty())?;
        source.downcast_ref()
    }

    /// Whether `labels` are the enum label OIDs that the running transaction may not use yet.
    pub fn has_uncommitted_enum_values(&self, labels: &HashSet<u32>) -> bool {
        self.uncommitted_enum_values == *labels
    }

    /// Adds a type, for a statement that uses it before the catalog has it.
    #[must_use]
    pub fn with_type(mut self, t: UserType) -> Registry {
        self.arrays.insert(t.array_oid, t.oid);
        self.types.insert(t.oid, Arc::new(t));
        self
    }

    /// Marks these enum label OIDs as added by the running transaction and not yet usable.
    #[must_use]
    pub fn with_uncommitted_enum_values(mut self, labels: impl IntoIterator<Item = u32>) -> Registry {
        self.uncommitted_enum_values.extend(labels);
        self
    }

    /// Records the schema of an installed extension's builtin type (`citext`, `hstore`).
    #[must_use]
    pub fn with_extension_types(mut self, types: impl IntoIterator<Item = (&'static str, String)>) -> Registry {
        self.extension_types.extend(types);
        self
    }

    fn inherits_from(&self, child: u32, parent: u32) -> bool {
        let direct = self.source.as_ref().map(|s| s.row_parents(child)).unwrap_or_default();
        direct.iter().any(|p| *p == parent || self.inherits_from(*p, parent))
    }

    fn row_converts(&self, from: u32, to: u32) -> bool {
        self.inherits_from(from, to) || self.source.as_ref().and_then(|s| s.typed_as(from)) == Some(to)
    }

    pub fn get(&self, oid: u32) -> Option<Arc<UserType>> {
        self.types.get(&oid).cloned().or_else(|| self.source.as_ref()?.by_oid(oid))
    }

    /// The type called `name` in `schema`.
    fn named(&self, schema: &str, name: &str) -> Option<Arc<UserType>> {
        let given = self.types.values().find(|t| t.schema == schema && t.name == name);
        given.cloned().or_else(|| self.source.as_ref()?.by_name(schema, name))
    }

    /// The element type OID of a user type's array type.
    pub fn array_element(&self, array_oid: u32) -> Option<u32> {
        self.arrays.get(&array_oid).copied().or_else(|| self.source.as_ref()?.array_element(array_oid))
    }
}

/// The row types of the system relations, the same for every statement: kept apart so a
/// statement's registry is not built with them.
static SYSTEM: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();

/// Sets the types every statement can use besides its registry's (once; later calls do nothing).
pub fn init_system_types(types: &[Arc<UserType>]) {
    SYSTEM.get_or_init(|| Registry::new(types.iter().cloned()));
}

/// Looks a user type up in the current context's registry (or among blessed record shapes).
pub fn lookup(oid: u32) -> Option<Arc<UserType>> {
    if is_blessed(oid) {
        return blessed(oid);
    }
    crate::context::with_types(|r| r.get(oid)).or_else(|| SYSTEM.get()?.get(oid))
}

/// Whether a value of the row type `from` is one of the composite type `to` too: `from`'s table inherits, directly
/// or not, from `to`'s (`typeInheritsFrom`), or is a typed table of `to` (`typeIsOfTypedTable`).
pub fn row_converts(from: u32, to: u32) -> bool {
    crate::context::with_types(|r| r.row_converts(from, to))
}

/// Anonymous record types with field names are given OIDs from here up, like Postgres'
/// `BlessTupleDesc` typmods: a whole-row reference to a subquery keeps its column names for
/// `row_to_json` and friends, while the value's SQL type stays `record`.
pub const BLESSED_BASE: u32 = 0xF000_0000;

static BLESSED: std::sync::Mutex<Vec<Arc<UserType>>> = std::sync::Mutex::new(Vec::new());

pub fn is_blessed(oid: u32) -> bool {
    oid >= BLESSED_BASE
}

/// The OID of the anonymous record shape with these fields (interned).
pub fn bless(fields: Vec<Field>) -> u32 {
    let mut all = BLESSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(i) = all.iter().position(|t| t.fields() == fields.as_slice()) {
        return BLESSED_BASE + u32::try_from(i).unwrap_or(0);
    }
    let oid = BLESSED_BASE + u32::try_from(all.len()).unwrap_or(0);
    all.push(Arc::new(UserType {
        oid,
        array_oid: 0,
        name: "record".into(),
        schema: "pg_catalog".into(),
        kind: UserKind::Composite { fields, relid: 0 },
    }));
    oid
}

fn blessed(oid: u32) -> Option<Arc<UserType>> {
    let all = BLESSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    all.get(usize::try_from(oid - BLESSED_BASE).ok()?).cloned()
}

/// `format_type`'s name for a user type: schema-qualified when the search path doesn't find
/// it by name (`TypeIsVisible`).
pub fn type_name(oid: u32) -> String {
    if is_blessed(oid) {
        return "record".to_owned();
    }
    let Some(t) = lookup(oid) else { return "???".to_owned() };
    if type_visible(&t) { quote_ident(&t.name) } else { format!("{}.{}", quote_ident(&t.schema), quote_ident(&t.name)) }
}

/// `format_type`'s name for a builtin type an extension provides: schema-qualified when the
/// extension's schema is not on the search path (or another type of that name comes first).
/// A type whose extension is not installed prints bare.
pub fn extension_type_name(typname: &'static str) -> String {
    let Some(schema) = crate::context::with_types(|r| r.extension_types.get(typname).cloned()) else { return typname.to_owned() };
    let visible = crate::context::with_types(|r| {
        for s in search_schemas() {
            if s == schema {
                return true;
            }
            if r.named(&s, typname).is_some() {
                return false;
            }
        }
        false
    });
    if visible { typname.to_owned() } else { format!("{}.{typname}", quote_ident(&schema)) }
}

/// The schemas an unqualified type name is looked up in, in order.
fn search_schemas() -> Vec<String> {
    let path = crate::context::search_path();
    let mut schemas: Vec<String> = Vec::new();
    if let Some(temp) = &path.temp_schema {
        schemas.push(temp.clone());
    }
    if !path.entries.iter().any(|e| e == "pg_catalog") {
        schemas.push("pg_catalog".into());
    }
    for e in &path.entries {
        schemas.push(match e.as_str() {
            "$user" => path.user.clone(),
            "pg_temp" => continue,
            other => other.to_owned(),
        });
    }
    schemas
}

/// `TypeIsVisible`: whether the search path finds `t` by its bare name.
pub fn type_visible(t: &UserType) -> bool {
    let schemas = search_schemas();
    crate::context::with_types(|reg| {
        for s in &schemas {
            if s == "pg_catalog" {
                if t.schema == *s {
                    return true;
                }
                if crate::Type::from_sql_name(&t.name).is_some() || system_type_named(s, &t.name) {
                    return false;
                }
                continue;
            }
            if let Some(found) = reg.named(s, &t.name) {
                return found.oid == t.oid;
            }
        }
        false
    })
}

/// Whether a system relation `schema.name` has a row type.
fn system_type_named(schema: &str, name: &str) -> bool {
    name.starts_with("pg_") && SYSTEM.get().is_some_and(|r| r.named(schema, name).is_some())
}

/// A user type's `pg_type.typname`.
pub fn raw_type_name(oid: u32) -> String {
    lookup(oid).map_or_else(|| "???".to_owned(), |t| t.name.clone())
}

/// `quote_identifier` for type names (keywords aside).
fn quote_ident(s: &str) -> String {
    let plain = s.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain { s.to_owned() } else { format!("\"{}\"", s.replace('"', "\"\"")) }
}

/// The OID of a user type's array type (0 when unknown).
pub fn array_oid(oid: u32) -> u32 {
    lookup(oid).map_or(0, |t| t.array_oid)
}

/// A user type or a user type's array type, by OID (for Parse parameter OIDs).
pub fn type_for_oid(oid: u32) -> Option<Type> {
    let find = |r: &Registry| {
        if let Some(t) = r.get(oid) {
            return Some(t.as_type());
        }
        let elem = r.array_element(oid)?;
        r.get(elem).map(|t| Type::array_of(t.as_type()))
    };
    crate::context::with_types(find).or_else(|| find(SYSTEM.get()?))
}

/// A domain's base type and typmod, following domains over domains.
/// The schema a user type (or table row type) lives in.
pub fn schema_of(oid: u32) -> Option<String> {
    lookup(oid).map(|t| t.schema.clone())
}

/// A domain's `typcollation`.
pub fn domain_collation(oid: u32) -> Option<u32> {
    match &lookup(oid)?.kind {
        UserKind::Domain { collation, .. } => Some(*collation),
        _ => None,
    }
}

pub fn domain_base(oid: u32) -> Option<(Type, i32)> {
    let t = lookup(oid)?;
    match &t.kind {
        UserKind::Domain { base: Type::Domain(inner), typmod, .. } => {
            let (b, m) = domain_base(*inner)?;
            Some((b, if *typmod >= 0 { *typmod } else { m }))
        }
        UserKind::Domain { base, typmod, .. } => Some((base.clone(), *typmod)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------------------------

/// `enum_in` (and `enum_recv`).
pub fn parse_enum(s: &str, type_oid: u32) -> SqlResult<Value> {
    let t = lookup(type_oid).ok_or_else(|| SqlError::internal(format!("cache lookup failed for type {type_oid}")))?;
    let UserKind::Enum { labels } = &t.kind else { return Err(SqlError::internal(format!("type {} is not an enum", t.name))) };
    let l = labels
        .iter()
        .find(|l| l.label == s)
        .ok_or_else(|| SqlError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input value for enum {}: \"{s}\"", t.name)))?;
    check_safe_enum_use(type_oid, l)?;
    Ok(Value::Enum(type_oid, l.oid))
}

/// `check_safe_enum_use`: a label added by `ALTER TYPE ... ADD VALUE` in the running
/// transaction cannot be used until that transaction commits (its OID could end up in an
/// index whose type rolls back), unless the transaction also created the type (at top
/// level, and the label was added at top level: `EnumTypeUncommitted`).
pub fn check_safe_enum_use(type_oid: u32, label: &EnumLabel) -> SqlResult<()> {
    if !crate::context::with_types(|r| r.uncommitted_enum_values.contains(&label.oid)) {
        return Ok(());
    }
    Err(SqlError::new(
        code::UNSAFE_NEW_ENUM_VALUE_USAGE,
        format!("unsafe use of new value \"{}\" of enum type {}", label.label, type_name(type_oid)),
    )
    .with_hint("New enum values must be committed before they can be used."))
}

/// `enum_out`.
pub fn enum_label(type_oid: u32, label_oid: u32) -> SqlResult<String> {
    lookup(type_oid)
        .and_then(|t| t.label(label_oid).map(|l| l.label.clone()))
        .ok_or_else(|| SqlError::new(code::INVALID_BINARY_REPRESENTATION, format!("invalid internal value for enum: {label_oid}")))
}

/// `enum_cmp`: labels order by `enumsortorder`.
pub fn compare_enum(type_oid: u32, a: u32, b: u32) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let sort = |t: &UserType, l: u32| t.label(l).map_or(f32::MAX, |x| x.sort);
    match lookup(type_oid) {
        Some(t) => sort(&t, a).total_cmp(&sort(&t, b)),
        None => a.cmp(&b),
    }
}

// ---------------------------------------------------------------------------------------------
// Composite (record) text I/O, as rowtypes.c's record_in / record_out
// ---------------------------------------------------------------------------------------------

fn malformed(s: &str, detail: &str) -> SqlError {
    SqlError::new(code::INVALID_TEXT_REPRESENTATION, format!("malformed record literal: \"{s}\"")).with_detail(detail)
}

/// `record_in` for a named composite type.
pub fn parse_record(s: &str, type_oid: u32) -> SqlResult<Value> {
    let t = lookup(type_oid).ok_or_else(|| SqlError::internal(format!("cache lookup failed for type {type_oid}")))?;
    let fields = t.fields();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if chars.get(i) != Some(&'(') {
        return Err(malformed(s, "Missing left parenthesis."));
    }
    i += 1;
    let mut values = Vec::with_capacity(fields.len());
    for (n, field) in fields.iter().enumerate() {
        if n > 0 {
            // The previous column ended at a comma; anything else means too few columns.
            match chars.get(i) {
                Some(',') => i += 1,
                Some(')') => return Err(malformed(s, "Too few columns.")),
                _ => return Err(malformed(s, "Unexpected end of input.")),
            }
        }
        if matches!(chars.get(i), Some(',' | ')')) {
            values.push(Value::Null);
            continue;
        }
        let mut buf = String::new();
        let mut in_quote = false;
        loop {
            let Some(&c) = chars.get(i) else { return Err(malformed(s, "Unexpected end of input.")) };
            if !in_quote && (c == ',' || c == ')') {
                break;
            }
            i += 1;
            match c {
                '\\' => {
                    let Some(&next) = chars.get(i) else { return Err(malformed(s, "Unexpected end of input.")) };
                    buf.push(next);
                    i += 1;
                }
                '"' if !in_quote => in_quote = true,
                '"' if chars.get(i) == Some(&'"') => {
                    buf.push('"');
                    i += 1;
                }
                '"' => in_quote = false,
                other => buf.push(other),
            }
        }
        values.push(crate::typmod::input(&buf, &field.ty, field.typmod)?);
    }
    match chars.get(i) {
        Some(')') => i += 1,
        Some(',') => return Err(malformed(s, "Too many columns.")),
        _ => return Err(malformed(s, "Unexpected end of input.")),
    }
    if chars[i..].iter().any(|c| !c.is_whitespace()) {
        return Err(malformed(s, "Junk after right parenthesis."));
    }
    Ok(Value::Record(type_oid, values))
}

/// The type field `n` of a record is printed as.
pub(crate) fn field_type(declared: Option<&UserType>, n: usize, v: &Value) -> Type {
    declared.and_then(|t| t.fields().get(n).map(|f| f.ty.clone())).unwrap_or_else(|| v.natural_type())
}

pub(crate) fn record_field_needs_quotes(s: &str) -> bool {
    s.is_empty() || s.chars().any(|c| matches!(c, '"' | '\\' | '(' | ')' | ',') || c.is_whitespace())
}

/// `record_out`: fields that are empty or contain quotes, backslashes, parentheses, commas or
/// whitespace are double-quoted, with `"` and `\` doubled inside.
pub fn format_record(type_oid: u32, values: &[Value]) -> SqlResult<String> {
    let declared = lookup(type_oid);
    let mut out = String::from("(");
    for (n, v) in values.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        if v.is_null() {
            continue;
        }
        let text = crate::text::render(v, &field_type(declared.as_deref(), n, v))?;
        if record_field_needs_quotes(&text) {
            out.push('"');
            for c in text.chars() {
                if c == '"' || c == '\\' {
                    out.push(c);
                }
                out.push(c);
            }
            out.push('"');
        } else {
            out.push_str(&text);
        }
    }
    out.push(')');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{self, Context};
    use crate::datetime::IntervalRange;

    fn registry() -> Arc<Registry> {
        let mood = UserType {
            oid: 20000,
            array_oid: 20001,
            name: "mood".into(),
            schema: "public".into(),
            kind: UserKind::Enum {
                labels: vec![
                    EnumLabel { oid: 20002, sort: 1.0, label: "sad".into() },
                    EnumLabel { oid: 20004, sort: 1.5, label: "meh".into() },
                    EnumLabel { oid: 20003, sort: 2.0, label: "happy".into() },
                ],
            },
        };
        let address = UserType {
            oid: 20010,
            array_oid: 20011,
            name: "address".into(),
            schema: "public".into(),
            kind: UserKind::Composite {
                fields: vec![
                    Field { id: 1, name: "street".into(), ty: Type::Text, typmod: -1, collation: None, ndims: 0 },
                    Field { id: 2, name: "zip".into(), ty: Type::Int4, typmod: -1, collation: None, ndims: 0 },
                ],
                relid: 0,
            },
        };
        Arc::new(Registry::new([Arc::new(mood), Arc::new(address)]))
    }

    #[test]
    fn enums_parse_and_order_by_sort_order() {
        let _g = context::enter(Context { types: registry(), ..Context::default() });
        assert_eq!(parse_enum("happy", 20000).ok(), Some(Value::Enum(20000, 20003)));
        let err = parse_enum("Happy", 20000).expect_err("case matters");
        assert_eq!((err.code, err.message.as_str()), ("22P02", "invalid input value for enum mood: \"Happy\""));
        assert_eq!(compare_enum(20000, 20004, 20003), Ordering::Less);
        assert_eq!(compare_enum(20000, 20002, 20004), Ordering::Less);
        assert_eq!(type_for_oid(20001), Some(Type::array_of(Type::Enum(20000))));
    }

    #[test]
    fn records_round_trip_like_postgres() {
        let _g = context::enter(Context { types: registry(), ..Context::default() });
        let v = parse_record("(\"Elm, Rd\",)", 20010).expect("parse");
        assert_eq!(v, Value::Record(20010, vec![Value::Text("Elm, Rd".into()), Value::Null]));
        assert_eq!(format_record(20010, &[Value::Text("Elm, Rd".into()), Value::Null]).ok().as_deref(), Some("(\"Elm, Rd\",)"));
        assert_eq!(format_record(20010, &[Value::Text("a\"b".into()), Value::Int4(1)]).ok().as_deref(), Some("(\"a\"\"b\",1)"));
        assert_eq!(format_record(20010, &[Value::Text(String::new()), Value::Int4(1)]).ok().as_deref(), Some("(\"\",1)"));
        let err = parse_record("(a,b)", 20010).expect_err("bad int");
        assert_eq!(err.message, "invalid input syntax for type integer: \"b\"");
        assert_eq!(parse_record("(a)", 20010).expect_err("few").detail(), Some("Too few columns."));
        assert_eq!(parse_record("(a,1,2)", 20010).expect_err("many").detail(), Some("Too many columns."));
        assert_eq!(parse_record("a,1", 20010).expect_err("paren").detail(), Some("Missing left parenthesis."));
    }

    /// `record_in` and `record_recv` give each field's input function the attribute's modifier.
    #[test]
    fn fields_are_read_with_their_modifiers() {
        let day = IntervalRange(IntervalRange::DAY).typmod(IntervalRange::FULL_PRECISION);
        let field = |id, name: &str, ty, typmod| Field { id, name: name.into(), ty, typmod, collation: None, ndims: 0 };
        let fields = vec![
            field(1, "a", Type::Interval, day),
            field(2, "b", Type::Numeric, crate::typmod::numeric_typmod(3, 1)),
            field(3, "c", Type::Varchar, crate::typmod::varchar_typmod(2)),
        ];
        let ty = UserType {
            oid: 20020,
            array_oid: 20021,
            name: "ct".into(),
            schema: "public".into(),
            kind: UserKind::Composite { fields, relid: 0 },
        };
        let _g = context::enter(Context { types: Arc::new(Registry::new([Arc::new(ty)])), ..Context::default() });
        let v = parse_record("(1,1.26,ab)", 20020).expect("parse");
        let Value::Record(oid, values) = &v else { panic!("{v:?}") };
        assert_eq!(format_record(*oid, values).ok().as_deref(), Some("(\"1 day\",1.3,ab)"));
        assert_eq!(parse_record("(,,abc)", 20020).expect_err("too long").code, "22001");

        let read = |values: Vec<Value>| {
            let sent = crate::binary::encode(&Value::Record(20020, values), &Type::Composite(20020)).expect("encode");
            crate::binary::decode(&sent, &Type::Composite(20020))
        };
        let uncut = crate::Interval { months: 0, days: 1, micros: 7_200_000_000 };
        let sent = vec![Value::Interval(uncut), Value::Numeric(crate::Numeric::parse("1.26").expect("numeric")), Value::Text("ab".into())];
        assert_eq!(read(sent).ok(), Some(v));
        assert_eq!(read(vec![Value::Null, Value::Null, Value::Text("abc".into())]).expect_err("too long").code, "22001");
    }
}
