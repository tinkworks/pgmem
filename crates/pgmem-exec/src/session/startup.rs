//! Session start (`InitPostgres`, `process_startup_options`, `process_settings`): the
//! settings of `pg_db_role_setting` (ALTER ROLE / ALTER DATABASE ... SET) and those the
//! client sends in the startup packet, as `options` switches (`-c name=value`,
//! `--name=value`, and the other `postgres` ones) or as plain parameters, become the session's defaults.

use super::{Notice, Session, SessionDefaults, SessionEnv, isolation_of};
use pgmem_catalog::Catalog;
use pgmem_types::{SqlError, SqlResult, code};
use std::sync::Arc;

/// Startup packet parameters that are not settings.
fn is_connection_parameter(name: &str) -> bool {
    matches!(name, "user" | "database" | "replication" | "options") || name.starts_with("_pq_.")
}

/// `pg_split_opts`: the `options` string split at unescaped whitespace; a backslash makes the
/// next character literal.
pub fn split_options(options: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = options.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return out;
        }
        let mut word = String::new();
        while let Some(c) = chars.next_if(|c| !c.is_ascii_whitespace()) {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            } else {
                word.push(c);
            }
        }
        out.push(word);
    }
}

fn syntax_error(message: String) -> SqlError {
    SqlError::new(code::SYNTAX_ERROR, message)
}

/// `ParseLongOption`: `name=value` with dashes in the name read as underscores.
fn long_option(arg: &str, switch: &str) -> SqlResult<(String, String)> {
    match arg.split_once('=') {
        Some((name, value)) => Ok((name.replace('-', "_"), value.to_owned())),
        None => Err(syntax_error(format!("{switch}{arg} requires a value"))),
    }
}

/// The settings `-d level` stands for (`set_debug_options`).
fn debug_options(level: &str) -> Vec<(String, String)> {
    let digits = level.trim_start();
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let level = digits[..end].parse::<u32>().unwrap_or(0);
    let min_messages = if level > 0 { format!("debug{level}") } else { "notice".to_owned() };
    let mut out = vec![("log_min_messages".to_owned(), min_messages)];
    let more =
        [(2, "log_statement", "all"), (3, "debug_print_parse", "on"), (4, "debug_print_plan", "on"), (5, "debug_print_rewritten", "on")];
    out.extend(more.iter().filter(|(from, ..)| level >= *from).map(|(_, name, value)| ((*name).to_owned(), (*value).to_owned())));
    out
}

/// Whether a `postgres` switch takes an argument; `None` for one that does not exist.
fn takes_argument(switch: char) -> Option<bool> {
    match switch {
        'B' | 'c' | 'C' | 'D' | 'd' | 'f' | 'h' | 'k' | 'N' | 'p' | 'r' | 'S' | 't' | 'v' | 'W' | '-' => Some(true),
        'b' | 'E' | 'e' | 'F' | 'i' | 'j' | 'l' | 'n' | 'O' | 'P' | 's' | 'T' => Some(false),
        _ => None,
    }
}

/// The settings a switch and its argument stand for; `None` when the argument is not one the
/// switch knows. Switches only a standalone server reads set nothing.
fn switch_settings(switch: char, arg: &str) -> SqlResult<Option<Vec<(String, String)>>> {
    let set = |name: &str, value: &str| Ok(Some(vec![(name.to_owned(), value.to_owned())]));
    match switch {
        'c' => Ok(Some(vec![long_option(arg, "-c ")?])),
        '-' => Ok(Some(vec![long_option(arg, "--")?])),
        'd' => Ok(Some(debug_options(arg))),
        'B' => set("shared_buffers", arg),
        'e' => set("datestyle", "euro"),
        'F' => set("fsync", "false"),
        'h' => set("listen_addresses", arg),
        'i' => set("listen_addresses", "*"),
        'k' => set("unix_socket_directories", arg),
        'l' => set("ssl", "true"),
        'N' => set("max_connections", arg),
        'O' => set("allow_system_table_mods", "true"),
        'P' => set("ignore_system_indexes", "true"),
        'p' => set("port", arg),
        'S' => set("work_mem", arg),
        's' => set("log_statement_stats", "true"),
        'W' => set("post_auth_delay", arg),
        // set_plan_disabling_options, by the first letter.
        'f' => match arg.chars().next() {
            Some('b') => set("enable_bitmapscan", "false"),
            Some('h') => set("enable_hashjoin", "false"),
            Some('i') => set("enable_indexscan", "false"),
            Some('m') => set("enable_mergejoin", "false"),
            Some('n') => set("enable_nestloop", "false"),
            Some('o') => set("enable_indexonlyscan", "false"),
            Some('s') => set("enable_seqscan", "false"),
            Some('t') => set("enable_tidscan", "false"),
            _ => Ok(None),
        },
        // get_stats_option_name.
        't' if arg.starts_with("pa") => set("log_parser_stats", "true"),
        't' if arg.starts_with("pl") => set("log_planner_stats", "true"),
        't' if arg.starts_with('e') => set("log_executor_stats", "true"),
        't' => Ok(None),
        _ => Ok(Some(Vec::new())),
    }
}

/// The settings an `options` string sets, in order (`process_postgres_switches`), and the error
/// that ended it, if any: PostgreSQL applies each switch as it reads it, so an error in the
/// settings before it comes first.
pub fn parse_options(options: &str) -> (Vec<(String, String)>, Option<SqlError>) {
    let words = split_options(options);
    let mut out = Vec::new();
    let error = read_switches(&words, &mut out).err();
    (out, error)
}

/// `getopt` over the words: switches without an argument can share a word (`-es`), an argument
/// is the rest of the word or the next one, and `--` ends the switches. Words that are neither
/// are refused after the switches.
fn read_switches(words: &[String], out: &mut Vec<(String, String)>) -> SqlResult<()> {
    let mut stray = None;
    // What an error names: the last word that was read to its end.
    let mut last = "postgres";
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            stray = stray.or_else(|| words.next());
            break;
        }
        let Some(mut rest) = word.strip_prefix('-').filter(|r| !r.is_empty()) else {
            stray = stray.or(Some(word));
            continue;
        };
        while let Some(switch) = rest.chars().next() {
            rest = &rest[switch.len_utf8()..];
            if rest.is_empty() {
                last = word;
            }
            let arg = match takes_argument(switch) {
                None => return Err(invalid_argument(last)),
                Some(false) => "",
                Some(true) => {
                    last = if rest.is_empty() { words.next().ok_or_else(|| invalid_argument(word))? } else { word };
                    if rest.is_empty() { last } else { std::mem::take(&mut rest) }
                }
            };
            out.extend(switch_settings(switch, arg)?.ok_or_else(|| invalid_argument(last))?);
        }
    }
    stray.map_or(Ok(()), |word| Err(invalid_argument(word)))
}

fn invalid_argument(arg: &str) -> SqlError {
    syntax_error(format!("invalid command-line argument for server process: {arg}"))
        .with_hint("Try \"postgres --help\" for more information.")
}

pub(crate) fn is_superuser_fixed() -> SqlError {
    SqlError::new(code::CANT_CHANGE_RUNTIME_PARAM, "parameter \"is_superuser\" cannot be changed")
}

/// Validates a setting the client gives at session start (`set_config_option` in
/// `PGC_BACKEND` / `PGC_SU_BACKEND` context): backend parameters may be set now, server-level
/// ones may not, and superuser ones only by a role that may set them.
fn validate_client_setting(name: &str, raw: &str, current: Option<&str>, catalog: &Catalog, env: &SessionEnv) -> SqlResult<String> {
    let Some(def) = crate::settings::lookup(name) else { return validate_stored_setting(name, raw, current, catalog, env) };
    if !matches!(def.context, "backend" | "superuser-backend") {
        crate::settings::check_settable(def)?;
    }
    crate::roles::check_set_parameter(catalog, env, def)?;
    if matches!(def.context, "backend" | "superuser-backend") {
        return crate::settings::normalize(def, raw, current);
    }
    super::validate_setting(name, raw, current)
}

/// Validates a setting of `pg_db_role_setting` as a session starts. Who may set it was checked
/// when it was stored, but a role is checked again.
fn validate_stored_setting(name: &str, raw: &str, current: Option<&str>, catalog: &Catalog, env: &SessionEnv) -> SqlResult<String> {
    match name {
        // Reported but not in pg_settings (GUC_NO_SHOW_ALL), and internal.
        "is_superuser" => Err(is_superuser_fixed()),
        "role" => crate::roles::check_set_role(catalog, env, raw).map(|()| raw.to_owned()),
        "session_authorization" => crate::roles::check_session_authorization(catalog, env, raw).map(|()| raw.to_owned()),
        _ => super::validate_setting(name, raw, current),
    }
}

/// Parameters that are checked at session start but not changed: the login decides the session
/// user, and each transaction sets its isolation level.
fn is_only_checked(name: &str) -> bool {
    matches!(name, "session_authorization" | "transaction_isolation")
}

impl Session {
    /// Applies the settings a new session starts with, highest priority first: the startup
    /// packet's `options` and its other parameters (source `client`), then `ALTER ROLE ... IN
    /// DATABASE SET` (`database user`), `ALTER ROLE SET` (`user`), `ALTER DATABASE SET`
    /// (`database`) and `ALTER ROLE ALL SET` (`global`). They become the session defaults RESET
    /// restores. An invalid client setting is an error (the connection fails); an invalid stored
    /// one is skipped with a WARNING, left for [`Session::take_notices`].
    pub fn apply_startup(&mut self, params: &[(String, String)]) -> SqlResult<()> {
        let catalog = self.catalog_snapshot();
        let env = self.env();
        let mut defaults = SessionDefaults::new();
        let mut client = Vec::new();
        let mut options_error = None;
        if let Some((_, options)) = params.iter().find(|(k, _)| k == "options") {
            (client, options_error) = parse_options(options);
        }
        let plain = params.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).filter(|(k, _)| !is_connection_parameter(k));
        let options = client.len();
        client.extend(plain);
        for (i, (name, value)) in client.iter().enumerate() {
            if i == options {
                options_error.take().map_or(Ok(()), Err)?;
            }
            let key = name.to_ascii_lowercase();
            let current = defaults.get(&key).map(|(v, _)| v.clone()).or_else(|| self.setting_value(&key));
            let checked = validate_client_setting(&key, value, current.as_deref(), &catalog, &env);
            // psql and other libpq clients send the encoding of their locale. One pgmem cannot
            // convert to leaves UTF8, which ParameterStatus tells the client.
            if let Err(e) = &checked
                && key == "client_encoding"
                && e.code == code::FEATURE_NOT_SUPPORTED
            {
                self.pending_notices.push(Notice {
                    severity: "WARNING",
                    code: e.code,
                    message: format!("{}; client_encoding stays UTF8", e.message),
                });
                continue;
            }
            let checked = checked?;
            if !is_only_checked(&key) {
                defaults.insert(key, (checked, "client"));
            }
        }
        options_error.map_or(Ok(()), Err)?;
        let role = crate::roles::setting_role_oid(&catalog, &self.user);
        let database = self.database.as_str();
        let stored = [(database, role, "database user"), ("", role, "user"), (database, 0, "database"), ("", 0, "global")];
        for (db, role, source) in stored {
            for entry in catalog.db_role_setting(db, role) {
                let Some((name, value)) = entry.split_once('=') else { continue };
                let key = name.to_ascii_lowercase();
                let current = defaults.get(&key).map(|(v, _)| v.clone()).or_else(|| self.setting_value(&key));
                match validate_stored_setting(&key, value, current.as_deref(), &catalog, &env) {
                    // Checked even when a source of higher priority has set the parameter.
                    Ok(v) if !is_only_checked(&key) && defaults.get(&key).is_none_or(|(_, s)| *s == source) => {
                        defaults.insert(key, (v, source));
                    }
                    Ok(_) => {}
                    Err(e) => self.pending_notices.push(Notice { severity: "WARNING", code: e.code, message: e.message }),
                }
            }
        }
        for (k, (v, _)) in &defaults {
            self.settings.insert(k.clone(), v.clone());
        }
        if let Some((v, _)) = defaults.get("default_transaction_isolation") {
            self.default_isolation = isolation_of(v);
            self.settings.insert("transaction_isolation".into(), v.clone());
        }
        if let Some((v, _)) = defaults.get("default_transaction_read_only") {
            self.settings.insert("transaction_read_only".into(), v.clone());
        }
        self.session_defaults = Arc::new(defaults);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_split_and_parse() {
        assert_eq!(split_options("  -c a=b\\ c   --x-y=1 "), ["-c", "a=b c", "--x-y=1"]);
        assert_eq!(split_options("a\\\\b"), ["a\\b"]);
        let set = |options: &str| -> String {
            let (settings, error) = parse_options(options);
            assert!(error.is_none(), "{options}: {error:?}");
            settings.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("|")
        };
        assert_eq!(set("-c search_path=a,b --work-mem=2MB -cfoo.bar=x=y"), "search_path=a,b|work_mem=2MB|foo.bar=x=y");
        assert_eq!(
            set("-B 100 -S2MB -es -f s -fnx -tpa -t executor -W 0"),
            "shared_buffers=100|work_mem=2MB|datestyle=euro|log_statement_stats=true|enable_seqscan=false|enable_nestloop=false|log_parser_stats=true|log_executor_stats=true|post_auth_delay=0"
        );
        assert_eq!(set("-d 2 -dx"), "log_min_messages=debug2|log_statement=all|log_min_messages=notice");
        assert_eq!(set("-j -T -v 3 -r x --"), "");
    }

    /// The argument PostgreSQL names is the last one `getopt` finished.
    #[test]
    fn options_errors() {
        for (options, message) in [
            ("-c search_path", "-c search_path requires a value"),
            ("--work_mem", "--work_mem requires a value"),
            ("search_path=x", "invalid command-line argument for server process: search_path=x"),
            ("-c", "invalid command-line argument for server process: -c"),
            ("-e -f", "invalid command-line argument for server process: -f"),
            ("-f z", "invalid command-line argument for server process: z"),
            ("-t zz", "invalid command-line argument for server process: zz"),
            ("-ex", "invalid command-line argument for server process: -ex"),
            ("-xe", "invalid command-line argument for server process: postgres"),
            ("-e -xe", "invalid command-line argument for server process: -e"),
            ("x -Z", "invalid command-line argument for server process: -Z"),
            ("-- x", "invalid command-line argument for server process: x"),
            ("-", "invalid command-line argument for server process: -"),
        ] {
            let error = parse_options(options).1.expect(options);
            assert_eq!((error.code, error.message.as_str()), ("42601", message), "{options}");
        }
        // The switches before the error, and those after a stray word, are still read.
        assert_eq!(parse_options("x -e -Z").0, [("datestyle".to_owned(), "euro".to_owned())]);
    }

    /// Entries a PostgreSQL session start warns about; ALTER ROLE stores no such value today.
    #[test]
    fn invalid_stored_settings_are_skipped_with_a_warning() {
        let db = Arc::new(pgmem_storage::Database::new());
        let mut txn = db.begin(pgmem_storage::Isolation::ReadCommitted);
        let entries = ["work_mem=abc", "nosuch=1", "search_path=a b", "ignore_system_indexes=on", "is_superuser=on", "x.y=3"];
        txn.catalog_mut().set_db_role_setting("", 0, entries.map(str::to_owned).to_vec());
        txn.commit().expect("commit");
        let mut session = Session::new(db, Arc::new(super::super::ServerClock::default()), "u", "pgmem", 1);
        session.apply_startup(&[]).expect("startup");
        let warnings: Vec<_> = session.take_notices().into_iter().map(|n| (n.severity, n.code, n.message)).collect();
        let warning = |code, message: &str| ("WARNING", code, message.to_owned());
        assert_eq!(
            warnings,
            [
                warning("22023", "invalid value for parameter \"work_mem\": \"abc\""),
                warning("42704", "unrecognized configuration parameter \"nosuch\""),
                warning("22023", "invalid value for parameter \"search_path\": \"a b\""),
                warning("55P02", "parameter \"ignore_system_indexes\" cannot be set after connection start"),
                warning("55P02", "parameter \"is_superuser\" cannot be changed"),
            ]
        );
        assert_eq!(session.setting_value("x.y").as_deref(), Some("3"));
        assert_eq!(session.setting_value("work_mem").as_deref(), Some("4096"));
    }
}
