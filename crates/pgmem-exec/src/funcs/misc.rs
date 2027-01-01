//! Session, system-information, sequence and UUID functions.

use super::{Resolved, lenient, no_function, resolved, strict};
use crate::eval::EvalCtx;
use pgmem_types::{SqlError, SqlResult, Type, Value, code};

/// UUID, version and configuration functions.
fn resolve_uuid_settings(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    let n = args.len();
    match name {
        "gen_random_uuid" | "uuid_generate_v4" | "uuidv4" if n == 0 => {
            resolved(lenient("gen_random_uuid", gen_random_uuid), vec![], Type::Uuid)
        }
        "uuidv7" if n == 0 => resolved(lenient("uuidv7", uuidv7), vec![], Type::Uuid),
        "uuidv7" if n == 1 => resolved(lenient("uuidv7", uuidv7), vec![Type::Interval], Type::Uuid),
        "uuid_extract_version" if n == 1 => resolved(strict("uuid_extract_version", uuid_extract_version), vec![Type::Uuid], Type::Int2),
        "uuid_extract_timestamp" if n == 1 => {
            resolved(strict("uuid_extract_timestamp", uuid_extract_timestamp), vec![Type::Uuid], Type::Timestamptz)
        }
        "version" if n == 0 => {
            resolved(lenient("version", |_, _| Ok(Value::Text(crate::session::VERSION_STRING.to_owned()))), vec![], Type::Text)
        }
        "current_setting" if n == 1 || n == 2 => {
            let mut t = vec![Type::Text];
            if n == 2 {
                t.push(Type::Bool);
            }
            resolved(strict("current_setting", current_setting), t, Type::Text)
        }
        "set_config" if n == 3 => resolved(lenient("set_config", set_config), vec![Type::Text, Type::Text, Type::Bool], Type::Text),
        // `SEARCH BREADTH FIRST`'s depth (field 0 of the search record).
        "__pgmem_search_depth" if n == 1 => resolved(
            lenient("__pgmem_search_depth", |a, _| {
                Ok(match &a[0] {
                    Value::Record(_, fields) => fields.first().cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                })
            }),
            vec![args[0].clone()],
            Type::Int4,
        ),
        "__pgmem_current_of" if n == 3 => resolved(lenient("current_of", current_of), vec![Type::Text, Type::Tid, Type::Oid], Type::Bool),
        "hashtext" if n == 1 => resolved(
            strict("hashtext", |a, _| {
                #[allow(clippy::cast_possible_wrap)]
                Ok(Value::Int4(hash_bytes(a[0].as_str().unwrap_or("").as_bytes()) as i32))
            }),
            vec![Type::Text],
            Type::Int4,
        ),
        "merge_action" if n == 0 => resolved(
            lenient("merge_action", |_, ctx| {
                let a = ctx.state.merge_action.get();
                Ok(if a.is_empty() { Value::Null } else { Value::Text(a.to_owned()) })
            }),
            vec![],
            Type::Text,
        ),
        "pg_notify" if n == 2 => resolved(lenient("pg_notify", pg_notify), vec![Type::Text, Type::Text], Type::Void),
        "pg_notification_queue_usage" if n == 0 => {
            resolved(lenient("pg_notification_queue_usage", |_, _| Ok(Value::Float8(0.0))), vec![], Type::Float8)
        }
        _ => Ok(None),
    }
}

pub fn resolve(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    if let Some(r) = resolve_uuid_settings(name, args)? {
        return Ok(Some(r));
    }
    let err = || no_function(name, args);
    let n = args.len();
    match name {
        "session_user" if n == 0 => resolved(lenient("session_user", |_, c| Ok(Value::Text(c.env.user.clone()))), vec![], Type::Name),
        "current_user" | "user" | "current_role" if n == 0 => {
            resolved(lenient("current_user", |_, c| Ok(Value::Text(crate::roles::current_role(c.env)))), vec![], Type::Name)
        }
        "current_database" | "current_catalog" if n == 0 => {
            resolved(lenient("current_database", |_, c| Ok(Value::Text(c.env.database.clone()))), vec![], Type::Name)
        }
        "current_schema" if n == 0 => resolved(
            lenient("current_schema", |_, c| {
                Ok(c.txn.catalog().explicit_search_path().into_iter().next().map_or(Value::Null, Value::Text))
            }),
            vec![],
            Type::Name,
        ),
        "current_schemas" if n == 1 => resolved(
            strict("current_schemas", |a, c| {
                let catalog = c.txn.catalog();
                let names: Vec<String> = if a[0].as_bool() == Some(true) {
                    catalog
                        .search_path()
                        .into_iter()
                        .map(|e| match e {
                            pgmem_catalog::PathEntry::System => "pg_catalog".to_owned(),
                            pgmem_catalog::PathEntry::Schema(s) => s,
                        })
                        .collect()
                } else {
                    catalog.explicit_search_path()
                };
                Ok(Value::Array(names.into_iter().map(Value::Text).collect()))
            }),
            vec![Type::Bool],
            Type::array_of(Type::Name),
        ),
        "pg_my_temp_schema" if n == 0 => resolved(
            lenient("pg_my_temp_schema", |_, c| {
                let temp = format!("pg_temp_{}", c.env.backend_pid);
                Ok(Value::Oid(c.txn.catalog().namespace_oid(&temp).unwrap_or(0)))
            }),
            vec![],
            Type::Oid,
        ),
        "pg_is_other_temp_schema" if n == 1 => resolved(
            strict("pg_is_other_temp_schema", |a, c| {
                let mine = format!("pg_temp_{}", c.env.backend_pid);
                let oid = match &a[0] {
                    Value::Oid(o) | Value::Reg(_, o, _) => *o,
                    other => u32::try_from(other.as_i64().unwrap_or(0)).unwrap_or(0),
                };
                let other = c.txn.catalog().schema_by_oid(oid).is_some_and(|s| s.name.starts_with("pg_temp_") && s.name != mine);
                Ok(Value::Bool(other))
            }),
            vec![Type::Oid],
            Type::Bool,
        ),
        "pg_trigger_depth" if n == 0 => {
            resolved(lenient("pg_trigger_depth", |_, c| Ok(Value::Int4(c.state.trigger_depth.get()))), vec![], Type::Int4)
        }
        "pg_backend_pid" if n == 0 => resolved(lenient("pg_backend_pid", |_, c| Ok(Value::Int4(c.env.backend_pid))), vec![], Type::Int4),
        "nextval" if n == 1 => resolved(strict("nextval", nextval), vec![Type::Text], Type::Int8),
        "currval" if n == 1 => resolved(strict("currval", currval), vec![Type::Text], Type::Int8),
        "lastval" if n == 0 => resolved(lenient("lastval", lastval), vec![], Type::Int8),
        "setval" if n == 2 || n == 3 => {
            let mut t = vec![Type::Text, Type::Int8];
            if n == 3 {
                t.push(Type::Bool);
            }
            resolved(strict("setval", setval), t, Type::Int8)
        }
        "num_nulls" | "num_nonnulls" => {
            let f = if name == "num_nulls" {
                lenient("num_nulls", |a, _| Ok(Value::Int4(i32::try_from(a.iter().filter(|v| v.is_null()).count()).unwrap_or(0))))
            } else {
                lenient("num_nonnulls", |a, _| Ok(Value::Int4(i32::try_from(a.iter().filter(|v| !v.is_null()).count()).unwrap_or(0))))
            };
            resolved(f, args.to_vec(), Type::Int4)
        }
        // Advisory locks, shared by every session (`pgmem_storage::advisory`).
        "pg_advisory_lock"
        | "pg_advisory_xact_lock"
        | "pg_advisory_lock_shared"
        | "pg_advisory_xact_lock_shared"
        | "pg_try_advisory_lock"
        | "pg_try_advisory_xact_lock"
        | "pg_try_advisory_lock_shared"
        | "pg_try_advisory_xact_lock_shared"
        | "pg_advisory_unlock"
        | "pg_advisory_unlock_shared"
            if n == 1 || n == 2 =>
        {
            let f: crate::plan::ScalarFn = match name {
                "pg_advisory_lock" => |a, c| advisory_lock(a, c, false, false),
                "pg_advisory_xact_lock" => |a, c| advisory_lock(a, c, false, true),
                "pg_advisory_lock_shared" => |a, c| advisory_lock(a, c, true, false),
                "pg_advisory_xact_lock_shared" => |a, c| advisory_lock(a, c, true, true),
                "pg_try_advisory_lock" => |a, c| advisory_try(a, c, false, false),
                "pg_try_advisory_xact_lock" => |a, c| advisory_try(a, c, false, true),
                "pg_try_advisory_lock_shared" => |a, c| advisory_try(a, c, true, false),
                "pg_try_advisory_xact_lock_shared" => |a, c| advisory_try(a, c, true, true),
                "pg_advisory_unlock" => |a, c| advisory_unlock(a, c, false),
                _ => |a, c| advisory_unlock(a, c, true),
            };
            let ret = if name.starts_with("pg_try") || name.contains("unlock") { Type::Bool } else { Type::Void };
            let arg = if n == 1 { vec![Type::Int8] } else { vec![Type::Int4, Type::Int4] };
            resolved(strict(name_static(name), f), arg, ret)
        }
        "pg_advisory_unlock_all" if n == 0 => resolved(
            lenient("pg_advisory_unlock_all", |_, c| {
                c.txn.database().advisory_release(c.env.backend_pid, false);
                Ok(Value::Text(String::new()))
            }),
            vec![],
            Type::Void,
        ),
        // The statistics are never late, and read anew each time.
        "pg_stat_force_next_flush" | "pg_stat_clear_snapshot" if n == 0 => {
            resolved(lenient("pg_stat_force_next_flush", |_, _| Ok(Value::Text(String::new()))), vec![], Type::Void)
        }
        "pg_sleep" if n == 1 => resolved(strict("pg_sleep", pg_sleep), vec![Type::Float8], Type::Void),
        "pg_sleep_for" if n == 1 => resolved(strict("pg_sleep_for", pg_sleep_for), vec![Type::Interval], Type::Void),
        "pg_sleep_until" if n == 1 => resolved(strict("pg_sleep_until", pg_sleep_until), vec![Type::Timestamptz], Type::Void),
        "txid_current" | "pg_current_xact_id" if n == 0 => {
            resolved(lenient("txid_current", |_, c| Ok(Value::Int8(c.env.txid))), vec![], Type::Int8)
        }
        "pg_typeof" if n == 1 => {
            let name = match &args[0] {
                Type::Unknown => "unknown".to_owned(),
                t => t.name(),
            };
            let _ = err;
            resolved(lenient("pg_typeof", |a, _| Ok(a[0].clone())), vec![Type::Text], Type::Text).map(|r| {
                r.map(|mut r| {
                    r.func = lenient("pg_typeof", |a, _| Ok(a[0].clone()));
                    r.args = vec![Type::Text];
                    r.ret = Type::Text;
                    // The binder replaces the argument with the type name constant.
                    r.func.name = "pg_typeof";
                    let _ = &name;
                    r
                })
            })
        }
        "pg_column_size" if n == 1 => resolved(strict("pg_column_size", pg_column_size), args.to_vec(), Type::Int4),
        _ => Ok(None),
    }
}

/// `pg_column_size`: the datum's size as Postgres stores it in memory (fixed-width types, or
/// a 4-byte varlena header plus the data).
fn pg_column_size(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let n = match &a[0] {
        Value::Bool(_) => 1,
        Value::Int2(_) => 2,
        Value::Int4(_) | Value::Float4(_) | Value::Date(_) | Value::Oid(_) => 4,
        Value::Int8(_) | Value::Float8(_) | Value::Timestamp(_) | Value::Timestamptz(_) | Value::Time(_) => 8,
        Value::TimeTz(..) => 12,
        Value::Interval(_) | Value::Uuid(_) => 16,
        Value::Text(s) | Value::Json(s) => s.len() + 4,
        Value::Bytea(b) => b.len() + 4,
        // Short numeric: varlena header, 2-byte header, 2 bytes per base-10000 digit.
        Value::Numeric(n) => n.to_binary().len().saturating_sub(2),
        other => pgmem_types::text::encode(other, &other.natural_type())?.len() + 4,
    };
    Ok(Value::Int4(i32::try_from(n).unwrap_or(i32::MAX)))
}

fn name_static(name: &str) -> &'static str {
    match name {
        "pg_advisory_lock" => "pg_advisory_lock",
        "pg_advisory_xact_lock" => "pg_advisory_xact_lock",
        "pg_advisory_lock_shared" => "pg_advisory_lock_shared",
        "pg_advisory_xact_lock_shared" => "pg_advisory_xact_lock_shared",
        "pg_try_advisory_lock" => "pg_try_advisory_lock",
        "pg_try_advisory_xact_lock" => "pg_try_advisory_xact_lock",
        "pg_advisory_unlock" => "pg_advisory_unlock",
        "pg_try_advisory_lock_shared" => "pg_try_advisory_lock_shared",
        "pg_try_advisory_xact_lock_shared" => "pg_try_advisory_xact_lock_shared",
        _ => "pg_advisory_unlock_shared",
    }
}

fn gen_random_uuid(_: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| SqlError::internal(format!("gen_random_uuid: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(Value::Uuid(b))
}

/// Microseconds between the Unix epoch and 2000-01-01 (Postgres' timestamp epoch).
const UNIX_TO_PG_MICROS: i64 = 946_684_800_000_000;

/// `uuidv7([shift interval])`: a 48-bit Unix millisecond timestamp from the server clock, then
/// 12 bits of sub-millisecond precision (as Postgres 18 fills `rand_a`), then random bits.
fn uuidv7(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let mut now = ctx.env.clock.now_micros();
    if let Some(Value::Interval(iv)) = a.first() {
        now = super::datetime::tstz_add_interval(now, iv)?;
    }
    let unix_us = now + UNIX_TO_PG_MICROS;
    let ms = unix_us.div_euclid(1000);
    let sub_us = unix_us.rem_euclid(1000);
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| SqlError::internal(format!("uuidv7: {e}")))?;
    let ms_bytes = ms.to_be_bytes();
    b[..6].copy_from_slice(&ms_bytes[2..8]);
    // Sub-millisecond fraction scaled to 12 bits.
    let frac = u16::try_from(sub_us * 4096 / 1000).unwrap_or(0);
    b[6] = 0x70 | u8::try_from(frac >> 8).unwrap_or(0);
    b[7] = u8::try_from(frac & 0xff).unwrap_or(0);
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(Value::Uuid(b))
}

fn uuid_bytes(v: &Value) -> [u8; 16] {
    match v {
        Value::Uuid(b) => *b,
        _ => [0; 16],
    }
}

/// The version of an RFC 9562 (variant 10) UUID, else NULL.
fn uuid_extract_version(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let b = uuid_bytes(&a[0]);
    if b[8] & 0xc0 != 0x80 {
        return Ok(Value::Null);
    }
    Ok(Value::Int2(i16::from(b[6] >> 4)))
}

/// The timestamp of a version 1 or 7 UUID, else NULL.
fn uuid_extract_timestamp(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let b = uuid_bytes(&a[0]);
    if b[8] & 0xc0 != 0x80 {
        return Ok(Value::Null);
    }
    match b[6] >> 4 {
        7 => {
            let mut ms = [0u8; 8];
            ms[2..].copy_from_slice(&b[..6]);
            let unix_ms = i64::from_be_bytes(ms);
            Ok(Value::Timestamptz(unix_ms * 1000 - UNIX_TO_PG_MICROS))
        }
        1 => {
            // 60-bit count of 100ns intervals since 1582-10-15 (time_low, time_mid, time_hi).
            let low = u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            let mid = u64::from(u16::from_be_bytes([b[4], b[5]]));
            let hi = u64::from(u16::from_be_bytes([b[6] & 0x0f, b[7]]));
            let ticks = i64::try_from((hi << 48) | (mid << 32) | low).unwrap_or(0);
            // 1582-10-15 to 1970-01-01 is 12219292800 seconds.
            let unix_us = ticks / 10 - 12_219_292_800_000_000;
            Ok(Value::Timestamptz(unix_us - UNIX_TO_PG_MICROS))
        }
        _ => Ok(Value::Null),
    }
}

fn current_setting(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let name = a[0].as_str().unwrap_or("").to_ascii_lowercase();
    match ctx.state.setting(ctx.env, &name) {
        Some(v) => Ok(Value::Text(crate::settings::show(crate::settings::lookup(&name), &v))),
        None if a.get(1).and_then(Value::as_bool) == Some(true) => Ok(Value::Null),
        None => Err(crate::settings::unrecognized(&name)),
    }
}

/// `WHERE CURRENT OF cursor` for a target row (`ctid`, `tableoid`).
fn current_of(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let name = a[0].as_str().unwrap_or("");
    let cursor = ctx
        .env
        .objects
        .cursors
        .iter()
        .find(|c| c.name == name)
        .ok_or_else(|| SqlError::new(code::INVALID_CURSOR_NAME, format!("cursor \"{name}\" does not exist")))?;
    let Value::Oid(table) = a[2] else { return Ok(Value::Bool(false)) };
    let not_updatable = || {
        let table_name = ctx.txn.catalog().table_by_oid(table).map(|t| t.name.clone()).unwrap_or_default();
        SqlError::new("24000", format!("cursor \"{name}\" is not a simply updatable scan of table \"{table_name}\""))
    };
    // A cursor over a partitioned table or an inheritance parent is on a row of one of its
    // tables, and on none of the others.
    let below = cursor.tables.contains(&table);
    match &cursor.current {
        _ if !cursor.updatable => Err(not_updatable()),
        Some((t, ctid)) if *t == table => Ok(Value::Bool(*ctid == a[1])),
        Some(_) if below => Ok(Value::Bool(false)),
        Some(_) => Err(not_updatable()),
        None => Err(SqlError::new("24000", format!("cursor \"{name}\" is not positioned on a row"))),
    }
}

/// Postgres' `hash_bytes` (Bob Jenkins' lookup3, `hashfn.c`), as `hashtext` uses it.
pub(crate) fn hash_bytes(k: &[u8]) -> u32 {
    lookup3(k, 0, None).1
}

/// `hash_bytes_extended`: the 64-bit hash with a seed (partition routing).
pub(crate) fn hash_bytes_extended(k: &[u8], seed: u64) -> u64 {
    let (b, c) = lookup3(k, seed, None);
    (u64::from(b) << 32) | u64::from(c)
}

/// `hash_uint32_extended`.
pub(crate) fn hash_uint32_extended(k: u32, seed: u64) -> u64 {
    let (b, c) = lookup3(&[], seed, Some(k));
    (u64::from(b) << 32) | u64::from(c)
}

/// lookup3 over `k` (or, for `hash_uint32`, the single word `word`), seeded like the
/// `_extended` variants; returns (b, c).
fn lookup3(k: &[u8], seed: u64, word32: Option<u32>) -> (u32, u32) {
    fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
        *a = a.wrapping_sub(*c);
        *a ^= c.rotate_left(4);
        *c = c.wrapping_add(*b);
        *b = b.wrapping_sub(*a);
        *b ^= a.rotate_left(6);
        *a = a.wrapping_add(*c);
        *c = c.wrapping_sub(*b);
        *c ^= b.rotate_left(8);
        *b = b.wrapping_add(*a);
        *a = a.wrapping_sub(*c);
        *a ^= c.rotate_left(16);
        *c = c.wrapping_add(*b);
        *b = b.wrapping_sub(*a);
        *b ^= a.rotate_left(19);
        *a = a.wrapping_add(*c);
        *c = c.wrapping_sub(*b);
        *c ^= b.rotate_left(4);
        *b = b.wrapping_add(*a);
    }
    fn finish(a: &mut u32, b: &mut u32, c: &mut u32) {
        *c ^= *b;
        *c = c.wrapping_sub(b.rotate_left(14));
        *a ^= *c;
        *a = a.wrapping_sub(c.rotate_left(11));
        *b ^= *a;
        *b = b.wrapping_sub(a.rotate_left(25));
        *c ^= *b;
        *c = c.wrapping_sub(b.rotate_left(16));
        *a ^= *c;
        *a = a.wrapping_sub(c.rotate_left(4));
        *b ^= *a;
        *b = b.wrapping_sub(a.rotate_left(14));
        *c ^= *b;
        *c = c.wrapping_sub(b.rotate_left(24));
    }
    let word = |s: &[u8]| s.iter().enumerate().fold(0u32, |acc, (i, &x)| acc.wrapping_add(u32::from(x) << (8 * i)));
    #[allow(clippy::cast_possible_truncation)]
    let len = if word32.is_some() { 4 } else { k.len() as u32 };
    let init = 0x9e37_79b9u32.wrapping_add(len).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        #[allow(clippy::cast_possible_truncation)]
        {
            a = a.wrapping_add((seed >> 32) as u32);
            b = b.wrapping_add(seed as u32);
        }
        mix(&mut a, &mut b, &mut c);
    }
    if let Some(w) = word32 {
        a = a.wrapping_add(w);
        finish(&mut a, &mut b, &mut c);
        return (b, c);
    }
    let mut rest = k;
    while rest.len() >= 12 {
        a = a.wrapping_add(word(&rest[0..4]));
        b = b.wrapping_add(word(&rest[4..8]));
        c = c.wrapping_add(word(&rest[8..12]));
        mix(&mut a, &mut b, &mut c);
        rest = &rest[12..];
    }
    // The last 11 bytes; the lowest byte of c is reserved for the length.
    a = a.wrapping_add(word(&rest[..rest.len().min(4)]));
    if rest.len() > 4 {
        b = b.wrapping_add(word(&rest[4..rest.len().min(8)]));
    }
    if rest.len() > 8 {
        c = c.wrapping_add(word(&rest[8..]) << 8);
    }
    finish(&mut a, &mut b, &mut c);
    (b, c)
}

/// The advisory lock key of a bigint argument or a pair of int4 arguments.
fn advisory_key(a: &[Value]) -> pgmem_storage::advisory::AdvisoryKey {
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    match a {
        [k] => {
            let k = k.as_i64().unwrap_or(0);
            ((k >> 32) as u32, k as u32, 1)
        }
        [x, y, ..] => (x.as_i64().unwrap_or(0) as u32, y.as_i64().unwrap_or(0) as u32, 2),
        [] => (0, 0, 1),
    }
}

fn advisory_try(a: &[Value], ctx: &EvalCtx, shared: bool, xact: bool) -> SqlResult<Value> {
    Ok(Value::Bool(ctx.txn.database().advisory().try_lock(advisory_key(a), ctx.env.backend_pid, shared, xact)))
}

/// Waits for the lock, up to `lock_timeout` (0 = forever); a deadlock with row locks or
/// other advisory locks fails one session with `40P01`.
fn advisory_lock(a: &[Value], ctx: &EvalCtx, shared: bool, xact: bool) -> SqlResult<Value> {
    let ms: u64 = ctx.state.setting(ctx.env, "lock_timeout").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let limits =
        pgmem_storage::WaitLimits { lock_timeout: (ms > 0).then(|| std::time::Duration::from_millis(ms)), ..*ctx.txn.wait_limits() };
    ctx.txn.database().advisory_lock(advisory_key(a), ctx.env.backend_pid, shared, xact, &limits)?;
    Ok(Value::Text(String::new()))
}

fn advisory_unlock(a: &[Value], ctx: &EvalCtx, shared: bool) -> SqlResult<Value> {
    let released = ctx.txn.database().advisory_unlock(advisory_key(a), ctx.env.backend_pid, shared);
    if !released {
        let mode = if shared { "ShareLock" } else { "ExclusiveLock" };
        let message = format!("you don't own a lock of type {mode}");
        ctx.state.notices.borrow_mut().push(crate::session::Notice { severity: "WARNING", code: code::WARNING, message });
    }
    Ok(Value::Bool(released))
}

/// `pg_notify(channel, payload)`: queued for the transaction's commit.
fn pg_notify(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let channel = a[0].as_str().unwrap_or("");
    let payload = a[1].as_str().unwrap_or("");
    crate::portal::check_notify(channel, payload)?;
    ctx.state.notifies.borrow_mut().push((channel.to_owned(), payload.to_owned()));
    Ok(Value::Text(String::new()))
}

/// `set_config(name, value, is_local)`: validated now, applied to the session when the
/// statement completes (later calls in the same statement see it).
fn set_config(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Some(name) = a[0].as_str() else {
        return Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "SET requires parameter name"));
    };
    let name = name.to_ascii_lowercase();
    let raw = a[1].as_str().map(str::to_owned);
    let local = a[2].as_bool().unwrap_or(false);
    let current = ctx.state.setting(ctx.env, &name);
    if let Some(def) = crate::settings::lookup(&name) {
        crate::roles::check_set_parameter(ctx.txn.catalog(), ctx.env, def)?;
    }
    let stored = match raw {
        Some(raw) => crate::session::validate_setting(&name, &raw, current.as_deref())?,
        // A NULL value resets the parameter.
        None => {
            if let Some(def) = crate::settings::lookup(&name) {
                crate::settings::check_settable(def)?;
                crate::settings::check_resettable(def)?;
            } else if !crate::settings::is_custom(&name) {
                return Err(crate::settings::unrecognized(&name));
            }
            crate::session::default_settings()
                .get(&name)
                .cloned()
                .or_else(|| crate::settings::lookup(&name).and_then(|d| d.boot).map(str::to_owned))
                .unwrap_or_default()
        }
    };
    if name == "transaction_read_only" {
        let current = current.as_deref() == Some("on");
        let new = stored == "on";
        crate::session::check_read_only_transition(current, new, ctx.txn)?;
    }
    if name == "transaction_deferrable" {
        crate::session::check_deferrable(ctx.txn)?;
    }
    let shown = crate::settings::show(crate::settings::lookup(&name), &stored);
    ctx.state.settings.borrow_mut().push((name, stored, local));
    Ok(Value::Text(shown))
}

/// Resolves a sequence name argument (`'public.users_id_seq'`, `'"MySeq"'`, `'users_id_seq'::regclass`).
fn sequence(ctx: &EvalCtx, v: &Value) -> SqlResult<std::sync::Arc<pgmem_catalog::SequenceDef>> {
    let catalog = ctx.txn.catalog();
    let rel = match v {
        Value::Reg(_, oid, _) | Value::Oid(oid) => catalog.relation_by_oid(*oid),
        // All digits are an OID, as `regclassin` reads them.
        _ => match v.as_str().and_then(|s| s.trim().parse::<u32>().ok()) {
            Some(oid) => {
                let rel = catalog.relation_by_oid(oid);
                Some(rel.ok_or_else(|| SqlError::internal(format!("could not open relation with OID {oid}")))?)
            }
            None => crate::reg::relation_from_text(v.as_str().unwrap_or(""), catalog)?,
        },
    };
    match rel {
        Some(pgmem_catalog::Relation::Sequence(s)) => Ok(s),
        Some(other) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a sequence", other.name()))),
        None => Err(SqlError::undefined_table(&crate::reg::parse_qualified(v.as_str().unwrap_or(""))?.join("."))),
    }
}

/// Applies identifier folding to a possibly-qualified, possibly-quoted name in a string.
pub fn parse_qualified(raw: &str) -> String {
    let last = raw.rsplit('.').next().unwrap_or(raw).trim();
    if let Some(q) = last.strip_prefix('"').and_then(|s| s.strip_suffix('"')) { q.replace("\"\"", "\"") } else { last.to_lowercase() }
}

fn nextval(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let seq = sequence(ctx, &a[0])?;
    ctx.txn.lock_relation(seq.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    let v = ctx.txn.database().nextval(&seq)?;
    ctx.state.currval.borrow_mut().insert(seq.oid, v);
    Ok(Value::Int8(v))
}

fn currval(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let seq = sequence(ctx, &a[0])?;
    if let Some(v) = ctx.state.currval.borrow().get(&seq.oid) {
        return Ok(Value::Int8(*v));
    }
    ctx.env.currval.get(&seq.oid).map(|v| Value::Int8(*v)).ok_or_else(|| {
        SqlError::new(
            code::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("currval of sequence \"{}\" is not yet defined in this session", seq.name),
        )
    })
}

fn lastval(_: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    if let Some(v) = ctx.state.currval.borrow().values().last() {
        return Ok(Value::Int8(*v));
    }
    ctx.env
        .lastval
        .map(Value::Int8)
        .ok_or_else(|| SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "lastval is not yet defined in this session"))
}

fn sequence_by_oid(ctx: &EvalCtx, v: &Value) -> SqlResult<std::sync::Arc<pgmem_catalog::SequenceDef>> {
    let Value::Oid(oid) = v else { return Err(SqlError::internal("sequence OID expected")) };
    match ctx.txn.catalog().relation_by_oid(*oid) {
        Some(pgmem_catalog::Relation::Sequence(s)) => Ok(s),
        _ => Err(SqlError::internal(format!("could not open sequence {oid}"))),
    }
}

/// `SELECT last_value FROM seq`.
pub fn sequence_last_value(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let seq = sequence_by_oid(ctx, &a[0])?;
    Ok(Value::Int8(ctx.txn.database().sequence_state(&seq).0))
}

/// `SELECT log_cnt FROM seq`.
pub fn sequence_log_count(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let seq = sequence_by_oid(ctx, &a[0])?;
    Ok(Value::Int8(ctx.txn.database().sequence_log_count(&seq)))
}

/// `SELECT is_called FROM seq`.
pub fn sequence_is_called(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let seq = sequence_by_oid(ctx, &a[0])?;
    Ok(Value::Bool(ctx.txn.database().sequence_state(&seq).1))
}

fn setval(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let seq = sequence(ctx, &a[0])?;
    ctx.txn.lock_relation(seq.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    let v = a[1].as_i64().unwrap_or(0);
    let called = a.get(2).and_then(Value::as_bool).unwrap_or(true);
    ctx.txn.database().setval(&seq, v, called)?;
    if called {
        ctx.state.currval.borrow_mut().insert(seq.oid, v);
    }
    Ok(Value::Int8(v))
}

// ---------------------------------------------------------------------------------------------
// Enum support functions (enum.c). The first argument is the enum type's OID, added by the
// binder; the labels are read from the statement's type registry.
// ---------------------------------------------------------------------------------------------

fn enum_labels(a: &[Value]) -> SqlResult<(u32, Vec<pgmem_types::usertype::EnumLabel>)> {
    let Value::Oid(oid) = a[0] else { return Err(SqlError::internal("enum function without its type")) };
    let t = pgmem_types::usertype::lookup(oid).ok_or_else(|| SqlError::internal(format!("cache lookup failed for type {oid}")))?;
    match &t.kind {
        pgmem_types::usertype::UserKind::Enum { labels } => Ok((oid, labels.clone())),
        _ => Err(SqlError::internal(format!("type {} is not an enum", t.name))),
    }
}

/// An enum value the functions return, after `check_safe_enum_use`.
fn safe_enum(oid: u32, l: &pgmem_types::usertype::EnumLabel) -> SqlResult<Value> {
    pgmem_types::usertype::check_safe_enum_use(oid, l)?;
    Ok(Value::Enum(oid, l.oid))
}

pub fn enum_first(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (oid, labels) = enum_labels(a)?;
    labels.first().map_or(Ok(Value::Null), |l| safe_enum(oid, l))
}

pub fn enum_last(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (oid, labels) = enum_labels(a)?;
    labels.last().map_or(Ok(Value::Null), |l| safe_enum(oid, l))
}

/// `enum_range(e)`: every label; `enum_range(lo, hi)`: the labels from `lo` to `hi`
/// inclusive, a NULL bound meaning the first / last label.
pub fn enum_range(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (oid, labels) = enum_labels(a)?;
    let pos = |v: &Value| match v {
        Value::Enum(_, l) => labels.iter().position(|x| x.oid == *l),
        _ => None,
    };
    let (lo, hi) = match a.len() {
        2 => (0, labels.len()),
        _ => (pos(&a[1]).unwrap_or(0), pos(&a[2]).map_or(labels.len(), |p| p + 1)),
    };
    let items = if lo < hi { labels[lo..hi].iter().map(|l| safe_enum(oid, l)).collect::<SqlResult<_>>()? } else { Vec::new() };
    Ok(Value::Array(items))
}

fn pg_sleep(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Value::Float8(secs) = a[0] else { return Err(SqlError::internal("pg_sleep() of non-float8")) };
    sleep_for(secs, ctx)
}

/// `pg_sleep(extract(epoch FROM interval))`: a year is 365.25 days and a month 30 days.
fn pg_sleep_for(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Value::Interval(i) = &a[0] else { return Err(SqlError::internal("pg_sleep_for() of non-interval")) };
    const DAY: f64 = 86_400.0;
    let months = f64::from(i.months / 12) * 365.25 * DAY + f64::from(i.months % 12) * 30.0 * DAY;
    sleep_for(months + f64::from(i.days) * DAY + i.micros as f64 / 1e6, ctx)
}

/// Sleeps until `ts`, measured against the server clock (`Server::set_now`).
fn pg_sleep_until(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let Value::Timestamptz(ts) = a[0] else { return Err(SqlError::internal("pg_sleep_until() of non-timestamptz")) };
    sleep_for((ts as f64 - ctx.env.clock.now_micros() as f64) / 1e6, ctx)
}

/// Blocks the calling session for `secs` of wall time; zero, negative and NaN return at once.
/// `statement_timeout` and a cancel request end it with `57014`.
fn sleep_for(secs: f64, ctx: &EvalCtx) -> SqlResult<Value> {
    use std::time::Duration;
    if secs.is_nan() || secs <= 0.0 {
        return Ok(Value::Text(String::new()));
    }
    // Longer than any test could wait: also keeps `Duration` conversion in range.
    let want = Duration::from_secs_f64(secs.min(1e9));
    let ms: u64 = ctx.state.setting(ctx.env, "statement_timeout").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let timeout = (ms > 0).then(|| Duration::from_millis(ms));
    ctx.txn.sleep(timeout.map_or(want, |t| t.min(want)))?;
    if timeout.is_some_and(|t| t < want) {
        return Err(SqlError::new(code::QUERY_CANCELED, "canceling statement due to statement timeout"));
    }
    Ok(Value::Text(String::new()))
}

/// NULLIF of two `character(n)` values, or arrays of them: equal whatever their trailing spaces.
pub(crate) fn nullif_padded(args: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let [a, b] = args else { return Ok(Value::Null) };
    let key = |v: &Value| v.group_key().without_padding();
    Ok(if key(a) == key(b) { Value::Null } else { a.clone() })
}

/// GREATEST in the order of the collation in the first two arguments, ignoring NULLs.
pub(crate) fn greatest_collated(args: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    best_collated(args, std::cmp::Ordering::Greater)
}

/// LEAST in the order of the collation in the first two arguments, ignoring NULLs.
pub(crate) fn least_collated(args: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    best_collated(args, std::cmp::Ordering::Less)
}

fn best_collated(args: &[Value], wanted: std::cmp::Ordering) -> SqlResult<Value> {
    let Some((collation, values)) = args.split_at_checked(2) else { return Ok(Value::Null) };
    let Some(order) = crate::collation::Linguistic::from_args(collation) else { return Ok(Value::Null) };
    let mut best: Option<(&Value, Value)> = None;
    for v in values.iter().filter(|v| !v.is_null()) {
        let key = order.key(v);
        let better = match &best {
            None => true,
            Some((_, b)) => pgmem_types::compare_values(&key, b)? == wanted,
        };
        if better {
            best = Some((v, key));
        }
    }
    Ok(best.map_or(Value::Null, |(v, _)| v.clone()))
}
