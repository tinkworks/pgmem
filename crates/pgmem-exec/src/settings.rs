//! Configuration parameters (GUCs): their definitions as recorded from PostgreSQL 18's
//! `pg_settings`, value validation and normalization (`parse_and_validate_value`), the text
//! `SHOW` / `current_setting` print (`_ShowOption`, with units), and the context rules that
//! keep server-level parameters from changing.

use pgmem_types::{RegKind, SqlError, SqlResult, Type, code};
use std::sync::LazyLock;

/// One `pg_settings` row's metadata.
#[derive(Debug, Clone)]
pub struct Def {
    pub name: &'static str,
    pub unit: Option<&'static str>,
    pub category: &'static str,
    pub short_desc: Option<&'static str>,
    pub extra_desc: Option<&'static str>,
    pub context: &'static str,
    pub vartype: &'static str,
    pub min: Option<&'static str>,
    pub max: Option<&'static str>,
    pub enumvals: Vec<&'static str>,
    pub boot: Option<&'static str>,
}

const DATA: &str = include_str!("catalog_views/pg_settings.tsv");

static DEFS: LazyLock<Vec<Def>> = LazyLock::new(|| {
    DATA.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f: Vec<&'static str> = l.split('\t').collect();
            let opt = |i: usize| f.get(i).copied().filter(|v| *v != "\\N");
            let enumvals = opt(9)
                .map(|v| v.trim_start_matches('{').trim_end_matches('}').split(',').map(|s| s.trim_matches('"')).collect())
                .unwrap_or_default();
            Def {
                name: f[0],
                unit: opt(1),
                category: opt(2).unwrap_or(""),
                short_desc: opt(3),
                extra_desc: opt(4),
                context: opt(5).unwrap_or("user"),
                vartype: opt(6).unwrap_or("string"),
                min: opt(7),
                max: opt(8),
                enumvals,
                boot: opt(10),
            }
        })
        .collect()
});

/// Every parameter definition, by name.
pub fn defs() -> &'static [Def] {
    &DEFS
}

/// A parameter's definition (names are case-insensitive).
pub fn lookup(name: &str) -> Option<&'static Def> {
    DEFS.iter().find(|d| d.name.eq_ignore_ascii_case(name))
}

/// A placeholder (custom) parameter: `prefix.name`, any value, created on first SET.
pub fn is_custom(name: &str) -> bool {
    name.split_once('.').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
}

/// Parameters whose value is a list (`GUC_LIST_INPUT`): SET takes several values for them.
fn is_list(name: &str) -> bool {
    const LISTS: &[&str] = &[
        "createrole_self_grant",
        "datestyle",
        "debug_io_direct",
        "listen_addresses",
        "log_connections",
        "log_destination",
        "oauth_validator_libraries",
        "restrict_nonsystem_relation_kind",
        "synchronized_standby_slots",
        "synchronous_standby_names",
        "unix_socket_directories",
        "wal_consistency_checking",
    ];
    is_list_quote(name) || LISTS.iter().any(|l| l.eq_ignore_ascii_case(name))
}

/// List parameters whose elements are identifiers, quoted where they need it (`GUC_LIST_QUOTE`).
fn is_list_quote(name: &str) -> bool {
    const LISTS: &[&str] =
        &["local_preload_libraries", "search_path", "session_preload_libraries", "shared_preload_libraries", "temp_tablespaces"];
    LISTS.iter().any(|l| l.eq_ignore_ascii_case(name))
}

/// A SET statement's values as one setting string (`flatten_set_variable_args`): the elements of
/// a list joined with ", ", identifiers quoted; any other parameter takes one value.
pub fn flatten_values(name: &str, values: &[String]) -> SqlResult<String> {
    if values.len() > 1 && !is_list(name) {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("SET {name} takes only one argument")));
    }
    if is_list_quote(name) {
        return Ok(values.iter().map(|v| crate::deparse::pg::quote_ident(v)).collect::<Vec<_>>().join(", "));
    }
    Ok(values.join(", "))
}

/// `SplitIdentifierString`'s syntax check: comma-separated names, each double-quoted (`""`
/// escapes a quote) or a run of characters without whitespace or commas, with optional
/// whitespace around them. An empty string is an empty list.
pub fn is_identifier_list(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    let skip_ws = |c: &mut std::iter::Peekable<std::str::Chars>| while c.next_if(char::is_ascii_whitespace).is_some() {};
    skip_ws(&mut chars);
    if chars.peek().is_none() {
        return true;
    }
    loop {
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next() {
                    None => return false,
                    Some('"') if chars.next_if_eq(&'"').is_none() => break,
                    Some(_) => {}
                }
            }
        } else {
            let mut empty = true;
            while chars.next_if(|c| !c.is_ascii_whitespace() && *c != ',').is_some() {
                empty = false;
            }
            if empty {
                return false;
            }
        }
        skip_ws(&mut chars);
        match chars.next() {
            None => return true,
            Some(',') => skip_ws(&mut chars),
            Some(_) => return false,
        }
    }
}

/// The client encodings PostgreSQL knows, by its name for them, with their aliases as
/// `pg_char_to_encoding` compares them (lower case, letters and digits only).
const ENCODINGS: &[(&str, &[&str])] = &[
    ("BIG5", &["big5", "win950", "windows950"]),
    ("EUC_CN", &["euccn"]),
    ("EUC_JIS_2004", &["eucjis2004"]),
    ("EUC_JP", &["eucjp"]),
    ("EUC_KR", &["euckr"]),
    ("EUC_TW", &["euctw"]),
    ("GB18030", &["gb18030"]),
    ("GBK", &["gbk", "win936", "windows936"]),
    ("ISO_8859_5", &["iso88595"]),
    ("ISO_8859_6", &["iso88596"]),
    ("ISO_8859_7", &["iso88597"]),
    ("ISO_8859_8", &["iso88598"]),
    ("JOHAB", &["johab"]),
    ("KOI8R", &["koi8", "koi8r"]),
    ("KOI8U", &["koi8u"]),
    ("LATIN1", &["iso88591", "latin1"]),
    ("LATIN10", &["iso885916", "latin10"]),
    ("LATIN2", &["iso88592", "latin2"]),
    ("LATIN3", &["iso88593", "latin3"]),
    ("LATIN4", &["iso88594", "latin4"]),
    ("LATIN5", &["iso88599", "latin5"]),
    ("LATIN6", &["iso885910", "latin6"]),
    ("LATIN7", &["iso885913", "latin7"]),
    ("LATIN8", &["iso885914", "latin8"]),
    ("LATIN9", &["iso885915", "latin9"]),
    ("SHIFT_JIS_2004", &["shiftjis2004"]),
    ("SJIS", &["mskanji", "shiftjis", "sjis", "win932", "windows932"]),
    ("SQL_ASCII", &["sqlascii"]),
    ("UHC", &["uhc", "win949", "windows949"]),
    ("UTF8", &["unicode", "utf8"]),
    ("WIN1250", &["win1250", "windows1250"]),
    ("WIN1251", &["win", "win1251", "windows1251"]),
    ("WIN1252", &["win1252", "windows1252"]),
    ("WIN1253", &["win1253", "windows1253"]),
    ("WIN1254", &["win1254", "windows1254"]),
    ("WIN1255", &["win1255", "windows1255"]),
    ("WIN1256", &["win1256", "windows1256"]),
    ("WIN1257", &["win1257", "windows1257"]),
    ("WIN1258", &["abc", "tcvn", "tcvn5712", "vscii", "win1258", "windows1258"]),
    ("WIN866", &["alt", "win866", "windows866"]),
    ("WIN874", &["win874", "windows874"]),
];

/// `client_encoding`: UTF8, or SQL_ASCII (no conversion, so the same bytes). An encoding
/// PostgreSQL would convert to is refused with 0A000, an unknown one with 22023.
pub fn client_encoding(raw: &str) -> SqlResult<String> {
    let key: String = raw.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
    match ENCODINGS.iter().find(|(_, aliases)| aliases.contains(&key.as_str())).map(|(name, _)| *name) {
        Some(name @ ("UTF8" | "SQL_ASCII")) => Ok(name.to_owned()),
        Some(_) => Err(SqlError::feature_not_supported(format!("conversion to encoding \"{raw}\" is not supported by pgmem"))),
        None => Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"client_encoding\": \"{raw}\""))),
    }
}

pub fn unrecognized(name: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("unrecognized configuration parameter \"{name}\""))
}

fn invalid_value(def: &Def, value: &str) -> SqlError {
    SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{}\": \"{value}\"", def.name))
}

/// Parameters marked `GUC_NO_RESET | GUC_NO_RESET_ALL`: `RESET`, `SET ... = DEFAULT` and
/// `set_config(name, NULL)` fail, and `RESET ALL` skips them.
pub fn no_reset(def: &Def) -> bool {
    matches!(def.name, "transaction_deferrable" | "transaction_isolation" | "transaction_read_only")
}

/// Refuses resetting a `GUC_NO_RESET` parameter (`parameter "<name>" cannot be reset`).
pub fn check_resettable(def: &Def) -> SqlResult<()> {
    if no_reset(def) {
        return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, format!("parameter \"{}\" cannot be reset", def.name)));
    }
    Ok(())
}

/// Whether a session may change the parameter now (`set_config_option`'s context checks).
pub fn check_settable(def: &Def) -> SqlResult<()> {
    let msg = match def.context {
        "internal" => format!("parameter \"{}\" cannot be changed", def.name),
        "postmaster" => format!("parameter \"{}\" cannot be changed without restarting the server", def.name),
        "sighup" => format!("parameter \"{}\" cannot be changed now", def.name),
        "backend" | "superuser-backend" => format!("parameter \"{}\" cannot be set after connection start", def.name),
        _ => return Ok(()),
    };
    Err(SqlError::new(code::CANT_CHANGE_RUNTIME_PARAM, msg))
}

/// Size of one unit in a common base (bytes or microseconds), for parsing and printing.
fn unit_size(unit: &str) -> Option<(bool, f64)> {
    Some(match unit {
        "B" => (true, 1.0),
        "kB" => (true, 1024.0),
        "8kB" => (true, 8192.0),
        "16MB" => (true, 16.0 * 1_048_576.0),
        "MB" => (true, 1_048_576.0),
        "GB" => (true, 1_073_741_824.0),
        "TB" => (true, 1_099_511_627_776.0),
        "us" => (false, 1.0),
        "ms" => (false, 1000.0),
        "s" => (false, 1_000_000.0),
        "min" => (false, 60_000_000.0),
        "h" => (false, 3_600_000_000.0),
        "d" => (false, 86_400_000_000.0),
        _ => return None,
    })
}

const MEMORY_UNITS: &[&str] = &["TB", "GB", "MB", "kB", "B"];
const TIME_UNITS: &[&str] = &["d", "h", "min", "s", "ms", "us"];

/// `parse_int` / `parse_real` with an optional unit: the value in the parameter's base unit.
fn parse_number(def: &Def, raw: &str) -> SqlResult<f64> {
    let s = raw.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E'))).unwrap_or(s.len());
    let (num, unit) = (s[..split].trim(), s[split..].trim());
    // Hex / octal integer forms (0x10) are accepted by Postgres too.
    let mut value: f64 = if let Some(hex) = num.strip_prefix("0x").or_else(|| num.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).map_err(|_| invalid_value(def, raw))? as f64
    } else {
        num.parse().map_err(|_| invalid_value(def, raw))?
    };
    if !unit.is_empty() {
        let base = def.unit.and_then(unit_size).ok_or_else(|| invalid_value(def, raw))?;
        let given = unit_size(unit).filter(|g| g.0 == base.0).ok_or_else(|| {
            let valid =
                if base.0 { "\"B\", \"kB\", \"MB\", \"GB\", and \"TB\"" } else { "\"us\", \"ms\", \"s\", \"min\", \"h\", and \"d\"" };
            invalid_value(def, raw).with_hint(format!("Valid units for this parameter are {valid}."))
        })?;
        value = value * given.1 / base.1;
    }
    Ok(value)
}

/// Postgres' range-error message: `-5 ms is outside the valid range for parameter
/// "statement_timeout" (0 ms .. 2147483647 ms)`.
fn out_of_range(def: &Def, value: &str) -> SqlError {
    let u = def.unit.map(|u| format!(" {u}")).unwrap_or_default();
    SqlError::new(
        code::INVALID_PARAMETER_VALUE,
        format!(
            "{value}{u} is outside the valid range for parameter \"{}\" ({}{u} .. {}{u})",
            def.name,
            def.min.unwrap_or(""),
            def.max.unwrap_or("")
        ),
    )
}

/// `parse_bool`: true/false/yes/no/on/off/1/0 and unambiguous prefixes. Unlike the input of type
/// `boolean`, it takes no spaces around them.
pub fn parse_bool(s: &str) -> Option<bool> {
    let v = s.to_ascii_lowercase();
    if v.is_empty() {
        return None;
    }
    let prefix_of = |w: &str| w.starts_with(v.as_str());
    match v.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        "on" => Some(true),
        "of" | "off" => Some(false),
        _ if prefix_of("true") || prefix_of("yes") => Some(true),
        _ if prefix_of("false") || prefix_of("no") => Some(false),
        _ => None,
    }
}

/// The boolean spellings an enum parameter with the members `on` and `off` also accepts. They are
/// hidden: `pg_settings.enumvals` and the hint of an invalid value leave them out. Unlike
/// [`parse_bool`], prefixes do not count.
fn hidden_boolean(def: &Def, v: &str) -> Option<&'static str> {
    if !(def.enumvals.contains(&"on") && def.enumvals.contains(&"off")) {
        return None;
    }
    let is = |words: [&str; 3]| words.iter().any(|w| w.eq_ignore_ascii_case(v));
    if is(["true", "yes", "1"]) {
        Some("on")
    } else if is(["false", "no", "0"]) {
        Some("off")
    } else {
        None
    }
}

/// Validates a value and returns the form it is stored in: integers in the base unit,
/// booleans as on/off, enum members in their canonical spelling, DateStyle normalized.
pub fn normalize(def: &Def, raw: &str, current: Option<&str>) -> SqlResult<String> {
    match def.vartype {
        "bool" => parse_bool(raw)
            .map(|b| if b { "on" } else { "off" }.to_owned())
            .ok_or_else(|| SqlError::new(code::INVALID_PARAMETER_VALUE, format!("parameter \"{}\" requires a Boolean value", def.name))),
        "integer" => {
            let v = parse_number(def, raw)?.round();
            let (min, max): (f64, f64) =
                (def.min.and_then(|m| m.parse().ok()).unwrap_or(f64::MIN), def.max.and_then(|m| m.parse().ok()).unwrap_or(f64::MAX));
            #[allow(clippy::cast_possible_truncation)]
            let shown = (v as i64).to_string();
            if v < min || v > max {
                return Err(out_of_range(def, &shown));
            }
            Ok(shown)
        }
        "real" => {
            let v = parse_number(def, raw)?;
            let (min, max): (f64, f64) =
                (def.min.and_then(|m| m.parse().ok()).unwrap_or(f64::MIN), def.max.and_then(|m| m.parse().ok()).unwrap_or(f64::MAX));
            if v < min || v > max {
                return Err(out_of_range(def, &pgmem_types::text::format_float8(v)));
            }
            Ok(pgmem_types::text::format_float8(v))
        }
        "enum" => {
            def.enumvals
                .iter()
                .find(|e| e.eq_ignore_ascii_case(raw))
                .copied()
                .or_else(|| hidden_boolean(def, raw))
                // `on` is another name of its default method.
                .map(|e| if def.name == "wal_compression" && e == "on" { "pglz" } else { e })
                .map(str::to_owned)
                .ok_or_else(|| invalid_value(def, raw).with_hint(format!("Available values: {}.", def.enumvals.join(", "))))
        }
        _ if def.name == "DateStyle" => datestyle(def, raw, current),
        // Stored qualified, so that it does not depend on the search path.
        _ if def.name == "default_text_search_config" => crate::reg::text_search_object(raw, RegKind::Config)
            .and_then(|v| pgmem_types::text::encode(&v, &Type::Reg(RegKind::Config)))
            .map(|name| format!("pg_catalog.{name}"))
            .map_err(|_| invalid_value(def, raw)),
        _ => Ok(raw.to_owned()),
    }
}

/// `check_datestyle`: `ISO|SQL|Postgres|German` and `YMD|DMY|MDY` (with the European/US
/// aliases), each part optional; German alone implies DMY.
fn datestyle(def: &Def, raw: &str, current: Option<&str>) -> SqlResult<String> {
    let (mut style, mut order) = {
        let cur = current.unwrap_or("ISO, MDY");
        let mut parts = cur.split(',').map(str::trim);
        (parts.next().unwrap_or("ISO").to_owned(), parts.next().unwrap_or("MDY").to_owned())
    };
    let (mut have_style, mut have_order) = (false, false);
    let conflict = || invalid_value(def, raw).with_detail("Conflicting \"datestyle\" specifications.");
    for tok in raw.split([',', ' ']).map(str::trim).filter(|t| !t.is_empty()) {
        let up = tok.to_ascii_uppercase();
        let (is_style, val) = match up.as_str() {
            "ISO" => (true, "ISO"),
            "SQL" => (true, "SQL"),
            "POSTGRES" => (true, "Postgres"),
            "GERMAN" => (true, "German"),
            "YMD" => (false, "YMD"),
            "DMY" | "EURO" | "EUROPEAN" => (false, "DMY"),
            "MDY" | "US" | "NONEURO" | "NONEUROPEAN" => (false, "MDY"),
            "DEFAULT" => {
                style = "ISO".into();
                order = "MDY".into();
                continue;
            }
            _ => return Err(invalid_value(def, raw).with_detail(format!("Unrecognized key word: \"{tok}\"."))),
        };
        if is_style {
            if have_style && style != val {
                return Err(conflict());
            }
            have_style = true;
            style = val.to_owned();
        } else {
            if have_order && order != val {
                return Err(conflict());
            }
            have_order = true;
            order = val.to_owned();
        }
    }
    if have_style && !have_order && style == "German" {
        order = "DMY".into();
    }
    Ok(format!("{style}, {order}"))
}

/// `_ShowOption`: integers with a unit print in the largest unit that divides them evenly
/// (`4096` kB is `4MB`, `1500` ms stays `1500ms`).
pub fn show(def: Option<&Def>, stored: &str) -> String {
    let Some(def) = def else { return stored.to_owned() };
    if def.vartype != "integer" {
        return stored.to_owned();
    }
    let (Some(unit), Ok(v)) = (def.unit, stored.parse::<i64>()) else { return stored.to_owned() };
    if v <= 0 {
        return v.to_string();
    }
    let Some((memory, base)) = unit_size(unit) else { return stored.to_owned() };
    let total = v as f64 * base;
    let units = if memory { MEMORY_UNITS } else { TIME_UNITS };
    for u in units {
        let Some((_, size)) = unit_size(u) else { continue };
        if size < base {
            break;
        }
        if (total / size).fract() == 0.0 {
            #[allow(clippy::cast_possible_truncation)]
            return format!("{}{u}", (total / size) as i64);
        }
    }
    format!("{v}{unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_lists() {
        for ok in ["", " a , \"b c\"\"d\",e", "\"$user\", public"] {
            assert!(is_identifier_list(ok), "{ok}");
        }
        for bad in ["a b,c", "a,,b", "a,", "\"a"] {
            assert!(!is_identifier_list(bad), "{bad}");
        }
    }

    #[test]
    fn client_encodings() {
        assert_eq!(client_encoding("'utf-8'").expect("alias"), "UTF8");
        assert_eq!(client_encoding("sql_ascii").expect("no conversion"), "SQL_ASCII");
        assert_eq!(client_encoding("Latin-1").expect_err("conversion").code, "0A000");
        assert_eq!(client_encoding("zork").expect_err("unknown").code, "22023");
    }
}
