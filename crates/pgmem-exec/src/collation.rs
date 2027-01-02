//! Collations: name lookup, `CREATE / ALTER / DROP COLLATION` (`collationcmds.c`) and what
//! depends on them. For a collation made by `CREATE COLLATION` pgmem keeps the catalog entry
//! only: text still compares bytewise under it, and values that a nondeterministic one calls
//! equal stay different. What the others do to comparison is in [`linguistic`].

pub(crate) mod imported;
mod linguistic;

pub(crate) use crate::bind::ddl::DEFAULT_COLLATION;
use crate::bind::ddl::{COLLATIONS, collatable, column_collation_oid};
use crate::catalog_views::{self as views, COLLATION_CLASS_OID, Dependent};
use crate::deparse::quote_ident;
use crate::eval::StatementState;
use crate::session::{Notice, QueryResult, SessionEnv};
pub(crate) use linguistic::{Linguistic, is_unlisted, keyed, unlisted_oid};
use pgmem_catalog::{Catalog, CollationDef, FIRST_USER_OID, Oid, PG_CATALOG, QualName, Relation, TypeDef, TypeDefKind};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, code};

/// `pg_enc2name_tbl`'s number of UTF8, the only encoding pgmem has.
const UTF8: i32 = 6;

/// The versions PostgreSQL 18 reports for collations of the libraries it was built with, which
/// differ between machines: those of the `postgres:18` image, as in [`imported`].
const ICU_VERSION: &str = "153.128";
const LIBC_VERSION: &str = "2.41";
const BUILTIN_VERSION: &str = "1";

/// The languages ICU has locale data for (`uloc_getAvailable`).
const ICU_LANGUAGES: &str = include_str!("icu_languages.tsv");

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

fn builtin(name: &str) -> Option<Oid> {
    COLLATIONS.iter().find(|(n, _)| *n == name).map(|(_, oid)| *oid).or_else(|| imported::find(name))
}

/// The collation a possibly qualified name finds through the search path.
pub(crate) fn find(cat: &Catalog, name: &ir::ObjectName) -> SqlResult<Option<Oid>> {
    cat.resolve(name, |schema, n| if schema == PG_CATALOG { builtin(n) } else { cat.find_collation(schema, n).map(|c| c.oid) })
}

pub(crate) fn missing(name: &ir::ObjectName) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("collation \"{name}\" for encoding \"UTF8\" does not exist"))
}

/// `get_collation_oid`.
pub(crate) fn lookup(cat: &Catalog, name: &ir::ObjectName) -> SqlResult<Oid> {
    find(cat, name)?.ok_or_else(|| missing(name))
}

/// The schema and name of a collation.
pub(crate) fn names(cat: &Catalog, oid: Oid) -> Option<(String, String)> {
    if let Some((n, _)) = COLLATIONS.iter().find(|(_, o)| *o == oid) {
        return Some((PG_CATALOG.to_owned(), (*n).to_owned()));
    }
    if let Some(c) = imported::by_oid(oid) {
        return Some((PG_CATALOG.to_owned(), c.name.to_owned()));
    }
    cat.collation_by_oid(oid).map(|c| (c.schema.clone(), c.name.clone()))
}

/// Whether the search path finds the collation by its bare name (`CollationIsVisible`).
pub(crate) fn visible(cat: &Catalog, oid: Oid) -> Option<bool> {
    let (_, name) = names(cat, oid)?;
    Some(find(cat, &ir::ObjectName(vec![name])).ok().flatten() == Some(oid))
}

/// The collation's quoted name, qualified unless visible (`generate_collation_name`).
pub(crate) fn display(cat: &Catalog, oid: Oid) -> Option<String> {
    let (schema, name) = names(cat, oid)?;
    Some(if visible(cat, oid)? { quote_ident(&name) } else { format!("{}.{}", quote_ident(&schema), quote_ident(&name)) })
}

/// The name in a stored `COLLATE` as ruleutils prints it.
pub(crate) fn display_name(cat: &Catalog, name: &ir::ObjectName) -> String {
    let found = find(cat, name).ok().flatten().and_then(|oid| display(cat, oid));
    found.unwrap_or_else(|| name.0.iter().map(|n| quote_ident(n)).collect::<Vec<_>>().join("."))
}

/// Qualifies a user collation's name, so that a stored expression keeps meaning it whatever the
/// search path.
pub(crate) fn canonicalize_name(name: &mut ir::ObjectName, added: &mut ir::SchemaAdded, cat: &Catalog) {
    if let Ok(Some(oid)) = find(cat, name)
        && let Some(c) = cat.collation_by_oid(oid)
    {
        added.0 |= name.0.len() == 1;
        *name = ir::ObjectName(vec![c.schema.clone(), c.name.clone()]);
    }
}

/// A name PostgreSQL would have imported from the machine's libc locales had it more of them than
/// the `postgres:18` image (`de_DE`, `de_DE.utf8`), which pgmem does not list.
fn other_machine(name: &ir::ObjectName) -> bool {
    let base = name.base();
    let locale = base.split(['.', '@']).next().unwrap_or(base);
    let regional = |(lang, region): (&str, &str)| {
        matches!(lang.len(), 2 | 3)
            && lang.bytes().all(|b| b.is_ascii_lowercase())
            && region.len() == 2
            && region.bytes().all(|b| b.is_ascii_uppercase())
    };
    name.schema().is_none_or(|s| s == PG_CATALOG) && (base.starts_with("C.") || locale.split_once('_').is_some_and(regional))
}

fn not_collatable(ty: &Type) -> SqlError {
    SqlError::datatype_mismatch(format!("collations are not supported by type {}", ty.name()))
}

/// Checks `expr COLLATE name` where `expr` has type `ty`.
pub(crate) fn check_expr(cat: &Catalog, ty: &Type, name: &ir::ObjectName) -> SqlResult<()> {
    if *ty != Type::Unknown && !collatable(ty) {
        return Err(not_collatable(ty));
    }
    match find(cat, name)? {
        None if !other_machine(name) => Err(missing(name)),
        _ => Ok(()),
    }
}

/// Resolves `COLLATE name` on a column of type `ty`: None for the default collation, unless it
/// overrides a domain's other one.
pub(crate) fn resolve_for_column(cat: &Catalog, ty: &Type, name: &ir::ObjectName) -> SqlResult<Option<Oid>> {
    let oid = lookup(cat, name)?;
    if !collatable(ty) {
        return Err(not_collatable(ty));
    }
    Ok((oid != DEFAULT_COLLATION || column_collation_oid(ty, None) != DEFAULT_COLLATION).then_some(oid))
}

// ---------------------------------------------------------------------------------------------
// ICU locales
// ---------------------------------------------------------------------------------------------

/// The BCP 47 key and value of an old-style ICU keyword (`colStrength=secondary`).
fn unicode_keyword(key: &str, value: &str) -> (String, String) {
    let (key, value) = (key.to_ascii_lowercase(), value.to_ascii_lowercase());
    let new_key = match key.as_str() {
        "collation" => "co",
        "colalternate" => "ka",
        "colbackwards" => "kb",
        "colcaselevel" => "kc",
        "colcasefirst" => "kf",
        "colnormalization" => "kk",
        "colnumeric" => "kn",
        "colstrength" => "ks",
        other => other,
    };
    let new_value = match (new_key, value.as_str()) {
        ("co", "phonebook") => "phonebk",
        ("co", "traditional") => "trad",
        ("co", "dictionary") => "dict",
        ("ka", "non-ignorable") => "noignore",
        ("ks", "primary") => "level1",
        ("ks", "secondary") => "level2",
        ("ks", "tertiary") => "level3",
        ("ks", "quaternary" | "quarternary") => "level4",
        ("ks", "identical") => "identic",
        (_, "yes") => "true",
        (_, "no") => "false",
        (_, v) => v,
    };
    (new_key.to_owned(), new_value.to_owned())
}

/// `uloc_toLanguageTag` for the locale names in use: the standard spelling of a language tag or
/// ICU locale ID, with its Unicode keywords in order. None for one that is not a locale ID.
fn language_tag(locale: &str) -> Option<String> {
    let (id, old_keywords) = locale.split_once('@').unwrap_or((locale, ""));
    // A libc-style codeset is ignored.
    let id = id.split('.').next().unwrap_or(id);
    let mut parts = id.split(['-', '_']).filter(|p| !p.is_empty()).peekable();
    let language = match parts.next().map(str::to_ascii_lowercase) {
        None => "und".to_owned(),
        Some(l) if l == "root" => "und".to_owned(),
        Some(l) if (2..=8).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphabetic()) => l,
        Some(_) => return None,
    };
    let mut tag = vec![language];
    let mut keywords: Vec<(String, String)> = Vec::new();
    while let Some(p) = parts.next_if(|p| p.len() > 1) {
        let alphabetic = p.bytes().all(|b| b.is_ascii_alphabetic());
        tag.push(match p.len() {
            4 if alphabetic => p[..1].to_ascii_uppercase() + &p[1..].to_ascii_lowercase(),
            2 if alphabetic => p.to_ascii_uppercase(),
            _ if p.eq_ignore_ascii_case("posix") => {
                keywords.push(("va".to_owned(), "posix".to_owned()));
                continue;
            }
            _ => p.to_ascii_lowercase(),
        });
    }
    let mut others = Vec::new();
    if parts.next_if(|p| p.eq_ignore_ascii_case("u")).is_some() {
        while let Some(key) = parts.next_if(|p| p.len() == 2) {
            let mut value = Vec::new();
            while let Some(v) = parts.next_if(|p| p.len() > 2) {
                value.push(v.to_ascii_lowercase());
            }
            keywords.push((key.to_ascii_lowercase(), value.join("-")));
        }
    }
    others.extend(parts.map(str::to_ascii_lowercase));
    keywords.extend(old_keywords.split(';').filter_map(|k| k.split_once('=')).map(|(k, v)| unicode_keyword(k.trim(), v.trim())));
    if !keywords.is_empty() {
        keywords.sort();
        keywords.dedup_by(|a, b| a.0 == b.0);
        tag.push("u".to_owned());
        for (key, value) in keywords {
            tag.push(key);
            // `true` is implied.
            if !value.is_empty() && value != "true" {
                tag.push(value);
            }
        }
    }
    tag.extend(others);
    Some(tag.join("-"))
}

/// Canonicalizes an ICU locale (`icu_language_tag`, `icu_validate_locale` at the default
/// `icu_validation_level`), with the NOTICE and WARNING messages Postgres sends.
fn icu_locale(locale: String, notices: &mut Vec<Notice>) -> String {
    let warning = |message: String| Notice { severity: "WARNING", code: code::INVALID_PARAMETER_VALUE, message };
    let tag = match language_tag(&locale) {
        Some(tag) => {
            if tag != locale {
                let message = format!("using standard form \"{tag}\" for ICU locale \"{locale}\"");
                notices.push(Notice { severity: "NOTICE", code: "00000", message });
            }
            tag
        }
        None => {
            notices.push(warning(format!("could not convert locale name \"{locale}\" to language tag: U_ILLEGAL_ARGUMENT_ERROR")));
            locale
        }
    };
    let language = tag.split('-').next().unwrap_or_default().to_ascii_lowercase();
    if !ICU_LANGUAGES.lines().any(|l| l == language) {
        notices.push(warning(format!("ICU locale \"{tag}\" has unknown language \"{language}\"")));
    }
    tag
}

// ---------------------------------------------------------------------------------------------
// CREATE COLLATION
// ---------------------------------------------------------------------------------------------

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

fn notice(code: &'static str, message: String) -> Notice {
    Notice { severity: "NOTICE", code, message }
}

fn invalid(message: String) -> SqlError {
    SqlError::new(code::INVALID_OBJECT_DEFINITION, message)
}

fn conflicting(detail: &str) -> SqlError {
    let e = SqlError::syntax("conflicting or redundant options");
    if detail.is_empty() { e } else { e.with_detail(detail) }
}

/// The options of a `CREATE COLLATION`, each given at most once.
#[derive(Default)]
struct Options<'a>(Vec<(&'a str, Option<&'a ir::CollationValue>)>);

impl<'a> Options<'a> {
    fn new(given: &'a [(String, Option<ir::CollationValue>)]) -> SqlResult<Options<'a>> {
        let mut out = Options::default();
        for (name, value) in given {
            if !matches!(name.as_str(), "from" | "locale" | "lc_collate" | "lc_ctype" | "provider" | "deterministic" | "rules" | "version")
            {
                return Err(SqlError::syntax(format!("collation attribute \"{name}\" not recognized")));
            }
            if out.has(name) {
                return Err(conflicting(""));
            }
            out.0.push((name, value.as_ref()));
        }
        if out.has("locale") && (out.has("lc_collate") || out.has("lc_ctype")) {
            return Err(conflicting("LOCALE cannot be specified together with LC_COLLATE or LC_CTYPE."));
        }
        if out.has("from") && out.0.len() != 1 {
            return Err(conflicting("FROM cannot be specified together with any other options."));
        }
        Ok(out)
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(n, _)| *n == name)
    }

    /// `defGetString`.
    fn text(&self, name: &str) -> SqlResult<Option<String>> {
        match self.0.iter().find(|(n, _)| *n == name) {
            None => Ok(None),
            Some((_, Some(ir::CollationValue::Text(s)))) => Ok(Some(s.clone())),
            Some((_, Some(ir::CollationValue::Name(n)))) => Ok(Some(n.to_string())),
            Some((_, None)) => Err(SqlError::syntax(format!("{name} requires a parameter"))),
        }
    }

    /// `defGetBoolean`: true when the option has no value.
    fn boolean(&self, name: &str) -> SqlResult<Option<bool>> {
        if self.0.iter().any(|(n, v)| *n == name && v.is_none()) {
            return Ok(Some(true));
        }
        let Some(text) = self.text(name)? else { return Ok(None) };
        match text.to_ascii_lowercase().as_str() {
            "true" | "on" | "1" => Ok(Some(true)),
            "false" | "off" | "0" => Ok(Some(false)),
            _ => Err(SqlError::syntax(format!("{name} requires a Boolean value"))),
        }
    }
}

fn required(value: Option<String>, name: &str) -> SqlResult<String> {
    value.ok_or_else(|| invalid(format!("parameter \"{name}\" must be specified")))
}

/// Whether a libc locale can exist: which ones do depends on the machine PostgreSQL runs on.
fn check_libc_locale(locale: &str) -> SqlResult<()> {
    if matches!(locale, "C" | "POSIX") || other_machine(&ir::ObjectName(vec![locale.to_owned()])) {
        return Ok(());
    }
    Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("could not create locale \"{locale}\": No such file or directory"))
        .with_detail(format!("The operating system could not find any locale data for the locale name \"{locale}\".")))
}

/// `get_collation_actual_version`.
fn actual_version(provider: char, locale: Option<&str>) -> Option<String> {
    match provider {
        'b' => Some(BUILTIN_VERSION.to_owned()),
        'i' => {
            // The locales with rules of their own have another version than the root's.
            let listed = locale.and_then(|l| imported::by_oid(imported::find(&format!("{l}-x-icu"))?)?.version);
            Some(listed.unwrap_or(ICU_VERSION).to_owned())
        }
        'c' if !locale.is_some_and(|l| l == "C" || l == "POSIX" || l.starts_with("C.")) => Some(LIBC_VERSION.to_owned()),
        _ => None,
    }
}

fn version_of(c: &CollationDef) -> Option<String> {
    actual_version(c.provider, c.collate.as_deref().or(c.locale.as_deref()))
}

/// `pg_collation_actual_version`: NULL for a collation without one, an error when none exists.
pub(crate) fn actual_version_by_oid(cat: &Catalog, oid: Oid) -> SqlResult<Option<String>> {
    match (oid, cat.collation_by_oid(oid)) {
        (_, Some(c)) => Ok(version_of(c)),
        (950 | 951 | DEFAULT_COLLATION, None) => Ok(None),
        (_, None) => match COLLATIONS.iter().find(|(_, o)| *o == oid) {
            Some((n, _)) => Ok(actual_version(if *n == "unicode" { 'i' } else { 'b' }, None)),
            None => match imported::by_oid(oid) {
                Some(c) => Ok(c.version.map(str::to_owned)),
                None => Err(SqlError::new(code::UNDEFINED_OBJECT, format!("collation with OID {oid} does not exist"))),
            },
        },
    }
}

/// The definition `FROM existing` copies: `oid`'s, without its name.
fn copied(cat: &Catalog, oid: Oid) -> SqlResult<CollationDef> {
    if let Some(c) = cat.collation_by_oid(oid) {
        return Ok(CollationDef { version: None, ..(**c).clone() });
    }
    let mut def = blank();
    let text = |s: &str| Some(s.to_owned());
    if let Some(c) = imported::by_oid(oid) {
        if let Some(locale) = c.libc {
            (def.encoding, def.collate, def.ctype) = (UTF8, text(locale), text(locale));
        } else {
            (def.provider, def.locale) = ('i', c.icu().map(str::to_owned));
        }
        return Ok(def);
    }
    let (_, name) = names(cat, oid).unwrap_or_default();
    match name.as_str() {
        "C" | "POSIX" => (def.collate, def.ctype) = (text(&name), text(&name)),
        "ucs_basic" => (def.provider, def.encoding, def.locale) = ('b', UTF8, text("C")),
        "pg_c_utf8" => (def.provider, def.encoding, def.locale) = ('b', UTF8, text("C.UTF-8")),
        "pg_unicode_fast" => (def.provider, def.encoding, def.locale) = ('b', UTF8, text("PG_UNICODE_FAST")),
        "unicode" => (def.provider, def.locale) = ('i', text("und")),
        _ => return Err(invalid(format!("collation \"{name}\" cannot be copied"))),
    }
    Ok(def)
}

fn blank() -> CollationDef {
    CollationDef {
        oid: 0,
        schema: String::new(),
        name: String::new(),
        provider: 'c',
        deterministic: true,
        encoding: -1,
        collate: None,
        ctype: None,
        locale: None,
        rules: None,
        version: None,
    }
}

/// The definition the options other than `FROM` describe (`DefineCollation`).
fn described(options: &Options, notices: &mut Vec<Notice>) -> SqlResult<CollationDef> {
    let mut def = blank();
    let provider = options.text("provider")?;
    def.deterministic = options.boolean("deterministic")?.unwrap_or(true);
    def.rules = options.text("rules")?;
    def.version = options.text("version")?;
    def.provider = match provider.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("libc") => 'c',
        Some("icu") => 'i',
        Some("builtin") => 'b',
        Some(_) => return Err(invalid(format!("unrecognized collation provider: {}", provider.unwrap_or_default()))),
    };
    let locale = options.text("locale")?;
    if def.provider == 'c' {
        def.collate = Some(required(options.text("lc_collate")?.or_else(|| locale.clone()), "lc_collate")?);
        def.ctype = Some(required(options.text("lc_ctype")?.or(locale), "lc_ctype")?);
    } else {
        let locale = required(locale, "locale")?;
        def.locale = Some(if def.provider == 'i' {
            icu_locale(locale, notices)
        } else {
            match locale.to_ascii_uppercase().as_str() {
                "C" => "C".to_owned(),
                "C.UTF-8" | "C.UTF8" => "C.UTF-8".to_owned(),
                "PG_UNICODE_FAST" => "PG_UNICODE_FAST".to_owned(),
                _ => {
                    let message = format!("invalid locale name \"{locale}\" for builtin provider");
                    return Err(SqlError::new(code::WRONG_OBJECT_TYPE, message));
                }
            }
        });
    }
    if !def.deterministic && def.provider != 'i' {
        return Err(SqlError::feature_not_supported("nondeterministic collations not supported with this provider"));
    }
    if def.rules.is_some() && def.provider != 'i' {
        return Err(invalid("ICU rules cannot be specified unless locale provider is ICU".to_owned()));
    }
    def.encoding = match def.provider {
        'c' => UTF8,
        'b' if def.locale.as_deref() != Some("C") => UTF8,
        _ => -1,
    };
    Ok(def)
}

/// The start of the messages about a name in use: the encoding is named when both collations
/// are for it.
fn taken(name: &str, encodings: (i32, i32)) -> String {
    let encoding = if encodings == (UTF8, UTF8) { " for encoding \"UTF8\"" } else { "" };
    format!("collation \"{name}\"{encoding} already exists")
}

pub(crate) fn create_collation(cc: &ir::CreateCollation, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let mut result = tag("CREATE COLLATION");
    let cat = txn.catalog().clone();
    let schema = cat.creation_schema(&cc.name)?;
    let name = cc.name.base().to_owned();
    let options = Options::new(&cc.options)?;
    let mut def = if options.has("from") {
        let from = match options.0.first() {
            Some((_, Some(ir::CollationValue::Name(n)))) => n.clone(),
            _ => ir::ObjectName(vec![options.text("from")?.unwrap_or_default()]),
        };
        copied(&cat, lookup(&cat, &from)?)?
    } else {
        described(&options, &mut result.notices)?
    };
    if def.version.is_none() {
        def.version = version_of(&def);
    }
    if let Some(old) = cat.find_collation(&schema, &name) {
        let text = taken(&name, (old.encoding, def.encoding));
        if cc.if_not_exists {
            result.notices.push(notice(code::DUPLICATE_OBJECT, format!("{text}, skipping")));
            return Ok(result);
        }
        return Err(SqlError::new(code::DUPLICATE_OBJECT, text));
    }
    for locale in def.collate.iter().chain(&def.ctype) {
        check_libc_locale(locale)?;
    }
    let oid = txn.catalog_mut().alloc_oid();
    txn.catalog_mut().put_collation(CollationDef { oid, schema, name, ..def });
    crate::roles::own_new(txn, env, oid);
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// ALTER / DROP COLLATION
// ---------------------------------------------------------------------------------------------

pub(crate) fn alter_collation(
    name: &ir::ObjectName,
    action: &ir::AlterCollationAction,
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    let mut result = tag("ALTER COLLATION");
    let cat = txn.catalog().clone();
    let Some(old) = cat.collation_by_oid(lookup(&cat, name)?) else {
        return Err(SqlError::feature_not_supported(format!("altering built-in collation \"{name}\" is not supported by pgmem")));
    };
    let free = |schema: &str, n: &str| match cat.find_collation(schema, n) {
        Some(c) => Err(SqlError::new(code::DUPLICATE_OBJECT, format!("{} in schema \"{schema}\"", taken(n, (c.encoding, UTF8))))),
        None => Ok(()),
    };
    let mut def = (**old).clone();
    match action {
        ir::AlterCollationAction::RefreshVersion => {
            let new = version_of(&def);
            result.notices.push(notice(
                "00000",
                match (&def.version, &new) {
                    (Some(old), Some(new)) if old != new => format!("changing version from {old} to {new}"),
                    _ => "version has not changed".to_owned(),
                },
            ));
            def.version = new;
        }
        ir::AlterCollationAction::RenameTo(new) => {
            free(&def.schema, new)?;
            def.name.clone_from(new);
        }
        ir::AlterCollationAction::SetSchema(schema) => {
            let schema = cat.target_schema(schema, &def.name)?;
            if schema == def.schema {
                return Ok(result);
            }
            free(&schema, &def.name)?;
            def.schema = schema;
        }
        ir::AlterCollationAction::OwnerTo(owner) => {
            crate::roles::set_owner(txn, env, def.oid, owner)?;
            return Ok(result);
        }
    }
    let moved = (def.schema.clone(), def.name.clone());
    txn.catalog_mut().put_collation(def);
    if moved != (old.schema.clone(), old.name.clone()) {
        crate::typeddl::rewrite_collation_refs(txn, (&old.schema, &old.name), (&moved.0, &moved.1));
    }
    Ok(result)
}

pub(crate) fn drop_collations(
    names: &[ir::ObjectName],
    if_exists: bool,
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let mut result = tag("DROP COLLATION");
    let mut found = Vec::new();
    for name in names {
        let oid = match find(txn.catalog(), name) {
            Err(e) if if_exists && e.code == code::INVALID_SCHEMA_NAME => {
                result.notices.push(notice("00000", format!("{}, skipping", e.message)));
                continue;
            }
            other => other?,
        };
        match oid {
            Some(oid) if imported::by_oid(oid).is_some() => {
                return Err(SqlError::feature_not_supported(format!("dropping built-in collation \"{name}\" is not supported by pgmem")));
            }
            Some(oid) if oid < FIRST_USER_OID => {
                let shown = display(txn.catalog(), oid).unwrap_or_default();
                return Err(SqlError::new(
                    code::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop collation {shown} because it is required by the database system"),
                ));
            }
            Some(oid) => found.push(oid),
            None if if_exists => result.notices.push(notice("00000", format!("collation \"{name}\" does not exist, skipping"))),
            None => return Err(missing(name)),
        }
    }
    let users = views::dependents_of(txn.catalog(), env, COLLATION_CLASS_OID, &found);
    if !users.is_empty() && !cascade {
        let shown = found.first().and_then(|oid| display(txn.catalog(), *oid)).unwrap_or_default();
        let lines: Vec<String> = users.iter().map(Dependent::line).collect();
        let mut e = crate::ddl::dependents_error("collation", &shown, lines);
        if found.len() > 1 {
            "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
        }
        return Err(e);
    }
    drop_with_users(&found, &users, txn, env, state)?;
    let dropped: Vec<String> = users.into_iter().map(|d| d.label).collect();
    if !dropped.is_empty() {
        result.notices.push(crate::ddl::cascade_notice(&dropped));
    }
    Ok(result)
}

/// Drops the collations and `users`, the objects that depend on them, without a notice.
pub(crate) fn drop_with_users(
    collations: &[Oid],
    users: &[Dependent],
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let notices = state.notices.borrow().len();
    // What depends on an object is listed after it.
    for user in users.iter().rev() {
        match attribute(txn.catalog(), user) {
            Some((ty, field)) => crate::typeddl::drop_attribute(txn, &ty, &field)?,
            None => drop_user(user, txn, env, state)?,
        }
    }
    state.notices.borrow_mut().truncate(notices);
    for oid in collations {
        txn.catalog_mut().drop_collation(*oid);
    }
    Ok(())
}

/// The composite type and name of the attribute `user` is, if it is one.
fn attribute(cat: &Catalog, user: &Dependent) -> Option<(QualName, String)> {
    let ty = cat.composite_by_relid(user.oid).filter(|_| user.class == views::CLASS_CLASS_OID)?;
    let attributes = ty.kind.attributes();
    let (field, _) = attributes.get(usize::try_from(user.sub).ok()?.checked_sub(1)?).filter(|(_, dropped)| !dropped)?;
    Some((QualName::new(&ty.schema, &ty.name), field.name.clone()))
}

/// Drops one object that uses a collation or function, other than an [`attribute`]; one that is already gone is left alone.
fn drop_user(user: &Dependent, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let slot = usize::try_from(user.sub).ok().and_then(|n| n.checked_sub(1));
    match user.class {
        views::CLASS_CLASS_OID => match (txn.catalog().relation_by_oid(user.oid), slot) {
            (Some(Relation::Table(t)), Some(slot)) => {
                let Some(column) = t.columns.get(slot).map(|c| c.name.clone()) else { return Ok(()) };
                let action = ir::AlterTableAction::DropColumn { name: column, if_exists: true, cascade: true };
                crate::ddl::alter_table_action(txn, &t.qualified(), &action, true, env, state)?;
            }
            (Some(rel), None) => {
                let object_type = match &rel {
                    Relation::Table(t) if t.matview.is_some() => ir::ObjectType::MaterializedView,
                    Relation::Table(_) => ir::ObjectType::Table,
                    Relation::View(_) => ir::ObjectType::View,
                    Relation::Sequence(_) => ir::ObjectType::Sequence,
                    Relation::Index { .. } => ir::ObjectType::Index,
                };
                let names = vec![ir::ObjectName(vec![rel.schema().to_owned(), rel.name().to_owned()])];
                let drop = ir::Drop { object_type, names, if_exists: true, cascade: true, concurrently: false, arrays: Vec::new() };
                crate::ddl::drop_objects(&drop, txn, env, state)?;
            }
            _ => {}
        },
        views::TYPE_CLASS_OID => {
            if let Some(t) = txn.catalog().type_by_oid(user.oid).cloned() {
                crate::typeddl::drop_one(txn, &t, true, &[], &mut Vec::new(), env, state)?;
            }
        }
        views::PROC_CLASS_OID => {
            // What depends on it went before.
            crate::functions::drop_all(txn, &[user.oid]);
        }
        views::CONSTRAINT_CLASS_OID => drop_constraint(user.oid, txn, env, state)?,
        views::ATTRDEF_CLASS_OID => {
            if let Some((table, column)) = views::default_column(txn.catalog(), env, user.oid) {
                crate::column_drop::drop_default(txn, &table, &column);
            }
        }
        crate::rls::POLICY_CLASS_OID => {
            txn.catalog_mut().drop_policy(user.oid);
        }
        views::REWRITE_CLASS_OID => {
            txn.catalog_mut().drop_rule(user.oid);
        }
        views::TRIGGER_CLASS_OID => {
            txn.catalog_mut().drop_comments(user.oid);
            txn.catalog_mut().drop_trigger(user.oid);
            crate::triggers::drop_clones_of(txn, user.oid);
        }
        crate::statistics::STATISTIC_EXT_CLASS_OID => {
            txn.catalog_mut().drop_statistics(user.oid);
        }
        crate::usercast::CAST_CLASS_OID => {
            txn.catalog_mut().drop_cast(user.oid);
        }
        views::EVENT_TRIGGER_CLASS_OID => {
            txn.catalog_mut().drop_event_trigger(user.oid);
        }
        views::EXTENSION_CLASS_OID => {
            let name = txn.catalog().extensions().find(|e| e.oid == user.oid).map(|e| e.name.clone());
            if let Some(name) = name {
                crate::extensions::drop_cascade(&name, txn, env, state)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Drops a CHECK constraint of a table or domain.
fn drop_constraint(oid: Oid, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let table = txn.catalog().tables().find(|t| t.constraints.iter().any(|c| c.oid == oid)).cloned();
    if let Some(t) = table {
        let name = t.constraints.iter().find(|c| c.oid == oid).map(|c| c.name.clone()).unwrap_or_default();
        let action = ir::AlterTableAction::DropConstraint { name, if_exists: true, cascade: true };
        crate::ddl::alter_table_action(txn, &t.qualified(), &action, true, env, state)?;
        return Ok(());
    }
    let checks_of = |t: &TypeDef| matches!(&t.kind, TypeDefKind::Domain { checks, .. } if checks.iter().any(|c| c.oid == oid));
    let domain = txn.catalog().types().find(|t| checks_of(t)).cloned();
    if let Some(domain) = domain {
        let mut def = (*domain).clone();
        if let TypeDefKind::Domain { checks, .. } = &mut def.kind {
            checks.retain(|c| c.oid != oid);
        }
        txn.catalog_mut().drop_comments(oid);
        txn.catalog_mut().replace_type(&QualName::new(&domain.schema, &domain.name), def);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::language_tag;

    /// Pairs recorded from PostgreSQL 18's NOTICEs.
    #[test]
    fn icu_locales_get_their_standard_form() {
        for (given, standard) in [
            ("en_US", "en-US"),
            ("@colStrength=secondary", "und-u-ks-level2"),
            ("de@collation=phonebook", "de-u-co-phonebk"),
            ("", "und"),
            ("root", "und"),
            ("EN-us-u-KN-true", "en-US-u-kn"),
            ("und-u-kn-ks-level1-kc", "und-u-kc-kn-ks-level1"),
            ("und-u-ks-level2-kn-true", "und-u-kn-ks-level2"),
            ("zh-hant-tw", "zh-Hant-TW"),
            ("fr_CA.UTF-8", "fr-CA"),
            ("nonsense-nowhere", "nonsense-nowhere"),
        ] {
            assert_eq!(language_tag(given).as_deref(), Some(standard), "{given}");
        }
        assert_eq!(language_tag("C"), None);
    }
}
