//! Catalog metadata for the built-in extensions pgmem implements: the member types,
//! functions and casts `CREATE EXTENSION` installs (and `DROP EXTENSION` / `ALTER EXTENSION
//! SET SCHEMA` maintain). The definitions follow the PostgreSQL 18 extension scripts.

use pgmem_catalog::{Catalog, ExtCastDef, ExtFunctionDef, ExtTypeDef, Oid};
use pgmem_storage::Txn;
use pgmem_types::Type;

const CSTRING: Oid = 2275;
const INTERNAL: Oid = 2281;
const C_LANG: &str = "c";
const INTERNAL_LANG: &str = "internal";

#[allow(clippy::too_many_arguments)]
fn add_fn(
    txn: &mut Txn,
    ext: &str,
    schema: &str,
    name: &str,
    args: &[Oid],
    ret: Oid,
    lang: &str,
    volatility: char,
    strict: bool,
    parallel: char,
    returns_set: bool,
    rows: f64,
    src: &str,
    bin: Option<&str>,
) -> Oid {
    let oid = txn.catalog_mut().alloc_oid();
    // C functions cost 1; a set-returning one estimates `rows` results.
    let rows = if returns_set { rows } else { 0.0 };
    txn.catalog_mut().put_ext_function(ExtFunctionDef {
        oid,
        extension: ext.to_owned(),
        schema: schema.to_owned(),
        name: name.to_owned(),
        arg_oids: args.to_vec(),
        ret_oid: ret,
        language: lang.to_owned(),
        volatility,
        strict,
        parallel,
        returns_set,
        cost: 1.0,
        rows,
        src: src.to_owned(),
        bin: bin.map(str::to_owned),
    });
    oid
}

fn add_cast(txn: &mut Txn, ext: &str, source: Type, target: Type, function: Option<Oid>, context: char, method: char) -> Oid {
    let oid = txn.catalog_mut().alloc_oid();
    txn.catalog_mut().put_ext_cast(ExtCastDef { oid, extension: ext.to_owned(), source, target, function, context, method });
    oid
}

fn add_type(txn: &mut Txn, ext: &str, schema: &str, name: &str, ty: Type, oid: Oid, array_oid: Oid) {
    txn.catalog_mut().put_ext_type(ExtTypeDef {
        oid,
        array_oid,
        extension: ext.to_owned(),
        schema: schema.to_owned(),
        name: name.to_owned(),
        ty,
    });
}

/// Registers the built-in members of extension `ext`.
pub(crate) fn register(ext: &str, schema: &str, txn: &mut Txn) {
    match ext {
        "citext" => register_citext(schema, txn),
        "hstore" => register_hstore(schema, txn),
        "pgcrypto" => register_pgcrypto(schema, txn),
        "uuid-ossp" => register_uuid_ossp(schema, txn),
        "pg_trgm" => register_pg_trgm(schema, txn),
        _ => {}
    }
}

fn register_citext(schema: &str, txn: &mut Txn) {
    let ext = "citext";
    let citext = Type::CiText.oid();
    add_type(txn, ext, schema, "citext", Type::CiText, pgmem_types::CITEXT_OID, pgmem_types::CITEXT_OID + 1);
    let bin = Some("$libdir/citext");
    // Type I/O functions.
    add_fn(txn, ext, schema, "citextin", &[CSTRING], citext, INTERNAL_LANG, 'i', true, 's', false, 0.0, "textin", None);
    add_fn(txn, ext, schema, "citextout", &[citext], CSTRING, INTERNAL_LANG, 'i', true, 's', false, 0.0, "textout", None);
    add_fn(txn, ext, schema, "citextrecv", &[INTERNAL], citext, INTERNAL_LANG, 's', true, 's', false, 0.0, "textrecv", None);
    add_fn(txn, ext, schema, "citextsend", &[citext], Type::Bytea.oid(), INTERNAL_LANG, 's', true, 's', false, 0.0, "textsend", None);
    // Cast functions.
    let citext_bpchar =
        add_fn(txn, ext, schema, "citext", &[Type::Bpchar.oid()], citext, INTERNAL_LANG, 'i', true, 's', false, 0.0, "rtrim1", None);
    let citext_bool =
        add_fn(txn, ext, schema, "citext", &[Type::Bool.oid()], citext, INTERNAL_LANG, 'i', true, 's', false, 0.0, "booltext", None);
    let citext_inet =
        add_fn(txn, ext, schema, "citext", &[Type::Inet.oid()], citext, INTERNAL_LANG, 'i', true, 's', false, 0.0, "network_show", None);
    // Comparison and indexing support.
    for name in ["citext_eq", "citext_ne", "citext_lt", "citext_le", "citext_gt", "citext_ge"] {
        add_fn(txn, ext, schema, name, &[citext, citext], Type::Bool.oid(), C_LANG, 'i', true, 's', false, 0.0, name, bin);
    }
    add_fn(txn, ext, schema, "citext_cmp", &[citext, citext], Type::Int4.oid(), C_LANG, 'i', true, 's', false, 0.0, "citext_cmp", bin);
    add_fn(txn, ext, schema, "citext_hash", &[citext], Type::Int4.oid(), C_LANG, 'i', true, 's', false, 0.0, "citext_hash", bin);
    add_fn(txn, ext, schema, "citext_smaller", &[citext, citext], citext, C_LANG, 'i', true, 's', false, 0.0, "citext_smaller", bin);
    add_fn(txn, ext, schema, "citext_larger", &[citext, citext], citext, C_LANG, 'i', true, 's', false, 0.0, "citext_larger", bin);
    add_fn(
        txn,
        ext,
        schema,
        "texticlike",
        &[citext, citext],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticlike",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticnlike",
        &[citext, citext],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticnlike",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticregexeq",
        &[citext, citext],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticregexeq",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticregexne",
        &[citext, citext],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticregexne",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticlike",
        &[citext, Type::Text.oid()],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticlike",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticnlike",
        &[citext, Type::Text.oid()],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticnlike",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticregexeq",
        &[citext, Type::Text.oid()],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticregexeq",
        None,
    );
    add_fn(
        txn,
        ext,
        schema,
        "texticregexne",
        &[citext, Type::Text.oid()],
        Type::Bool.oid(),
        INTERNAL_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "texticregexne",
        None,
    );
    for name in ["citext_pattern_lt", "citext_pattern_le", "citext_pattern_gt", "citext_pattern_ge"] {
        add_fn(txn, ext, schema, name, &[citext, citext], Type::Bool.oid(), C_LANG, 'i', true, 's', false, 0.0, name, bin);
    }
    add_fn(
        txn,
        ext,
        schema,
        "citext_pattern_cmp",
        &[citext, citext],
        Type::Int4.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "citext_pattern_cmp",
        bin,
    );
    add_fn(
        txn,
        ext,
        schema,
        "citext_hash_extended",
        &[citext, Type::Int8.oid()],
        Type::Int8.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "citext_hash_extended",
        bin,
    );

    // Casts from citext--1.4.sql.
    add_cast(txn, ext, Type::CiText, Type::Text, None, 'i', 'b');
    add_cast(txn, ext, Type::CiText, Type::Varchar, None, 'i', 'b');
    add_cast(txn, ext, Type::CiText, Type::Bpchar, None, 'a', 'b');
    add_cast(txn, ext, Type::Text, Type::CiText, None, 'a', 'b');
    add_cast(txn, ext, Type::Varchar, Type::CiText, None, 'a', 'b');
    add_cast(txn, ext, Type::Bpchar, Type::CiText, Some(citext_bpchar), 'a', 'f');
    add_cast(txn, ext, Type::Bool, Type::CiText, Some(citext_bool), 'a', 'f');
    add_cast(txn, ext, Type::Inet, Type::CiText, Some(citext_inet), 'a', 'f');
}

fn register_hstore(schema: &str, txn: &mut Txn) {
    let ext = "hstore";
    let hstore = Type::HStore.oid();
    let text = Type::Text.oid();
    let text_arr = Type::array_of(Type::Text).oid();
    add_type(txn, ext, schema, "hstore", Type::HStore, pgmem_types::HSTORE_OID, pgmem_types::HSTORE_OID + 1);
    let bin = Some("$libdir/hstore");
    add_fn(txn, ext, schema, "hstore_in", &[CSTRING], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_in", bin);
    add_fn(txn, ext, schema, "hstore_out", &[hstore], CSTRING, C_LANG, 'i', true, 's', false, 0.0, "hstore_out", bin);
    add_fn(txn, ext, schema, "hstore_recv", &[INTERNAL], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_recv", bin);
    add_fn(txn, ext, schema, "hstore_send", &[hstore], Type::Bytea.oid(), C_LANG, 'i', true, 's', false, 0.0, "hstore_send", bin);
    add_fn(
        txn,
        ext,
        schema,
        "hstore_subscript_handler",
        &[INTERNAL],
        INTERNAL,
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "hstore_subscript_handler",
        bin,
    );
    add_fn(txn, ext, schema, "hstore", &[text, text], hstore, C_LANG, 'i', false, 's', false, 0.0, "hstore_from_text", bin);
    add_fn(txn, ext, schema, "hstore", &[text_arr, text_arr], hstore, C_LANG, 'i', false, 's', false, 0.0, "hstore_from_arrays", bin);
    let from_array = add_fn(txn, ext, schema, "hstore", &[text_arr], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_from_array", bin);
    add_fn(txn, ext, schema, "fetchval", &[hstore, text], text, C_LANG, 'i', true, 's', false, 0.0, "hstore_fetchval", bin);
    add_fn(txn, ext, schema, "exist", &[hstore, text], Type::Bool.oid(), C_LANG, 'i', true, 's', false, 0.0, "hstore_exists", bin);
    add_fn(txn, ext, schema, "defined", &[hstore, text], Type::Bool.oid(), C_LANG, 'i', true, 's', false, 0.0, "hstore_defined", bin);
    add_fn(txn, ext, schema, "delete", &[hstore, text], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_delete", bin);
    add_fn(txn, ext, schema, "delete", &[hstore, text_arr], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_delete_array", bin);
    add_fn(txn, ext, schema, "delete", &[hstore, hstore], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_delete_hstore", bin);
    add_fn(txn, ext, schema, "hs_concat", &[hstore, hstore], hstore, C_LANG, 'i', true, 's', false, 0.0, "hstore_concat", bin);
    add_fn(
        txn,
        ext,
        schema,
        "hs_contains",
        &[hstore, hstore],
        Type::Bool.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "hstore_contains",
        bin,
    );
    add_fn(
        txn,
        ext,
        schema,
        "hs_contained",
        &[hstore, hstore],
        Type::Bool.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "hstore_contained",
        bin,
    );
    let to_json =
        add_fn(txn, ext, schema, "hstore_to_json", &[hstore], Type::Json.oid(), C_LANG, 'i', true, 's', false, 0.0, "hstore_to_json", bin);
    let to_jsonb = add_fn(
        txn,
        ext,
        schema,
        "hstore_to_jsonb",
        &[hstore],
        Type::Jsonb.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "hstore_to_jsonb",
        bin,
    );
    add_fn(txn, ext, schema, "hstore_to_array", &[hstore], text_arr, C_LANG, 'i', true, 's', false, 0.0, "hstore_to_array", bin);
    add_fn(txn, ext, schema, "hstore_to_matrix", &[hstore], text_arr, C_LANG, 'i', true, 's', false, 0.0, "hstore_to_matrix", bin);
    add_fn(txn, ext, schema, "akeys", &[hstore], text_arr, C_LANG, 'i', true, 's', false, 0.0, "hstore_akeys", bin);
    add_fn(txn, ext, schema, "avals", &[hstore], text_arr, C_LANG, 'i', true, 's', false, 0.0, "hstore_avals", bin);
    add_fn(txn, ext, schema, "skeys", &[hstore], text, C_LANG, 'i', true, 's', true, 1000.0, "hstore_skeys", bin);
    add_fn(txn, ext, schema, "svals", &[hstore], text, C_LANG, 'i', true, 's', true, 1000.0, "hstore_svals", bin);
    for name in ["hstore_eq", "hstore_ne", "hstore_gt", "hstore_ge", "hstore_lt", "hstore_le"] {
        add_fn(txn, ext, schema, name, &[hstore, hstore], Type::Bool.oid(), C_LANG, 'i', true, 's', false, 0.0, name, bin);
    }
    add_fn(txn, ext, schema, "hstore_cmp", &[hstore, hstore], Type::Int4.oid(), C_LANG, 'i', true, 's', false, 0.0, "hstore_cmp", bin);
    add_fn(txn, ext, schema, "hstore_hash", &[hstore], Type::Int4.oid(), C_LANG, 'i', true, 's', false, 0.0, "hstore_hash", bin);
    add_fn(
        txn,
        ext,
        schema,
        "hstore_hash_extended",
        &[hstore, Type::Int8.oid()],
        Type::Int8.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "hstore_hash_extended",
        bin,
    );
    add_cast(txn, ext, Type::array_of(Type::Text), Type::HStore, Some(from_array), 'e', 'f');
    add_cast(txn, ext, Type::HStore, Type::Json, Some(to_json), 'e', 'f');
    add_cast(txn, ext, Type::HStore, Type::Jsonb, Some(to_jsonb), 'e', 'f');
}

fn register_pgcrypto(schema: &str, txn: &mut Txn) {
    let ext = "pgcrypto";
    let text = Type::Text.oid();
    let bytea = Type::Bytea.oid();
    let bin = Some("$libdir/pgcrypto");
    add_fn(txn, ext, schema, "digest", &[text, text], bytea, C_LANG, 'i', true, 's', false, 0.0, "pg_digest", bin);
    add_fn(txn, ext, schema, "digest", &[bytea, text], bytea, C_LANG, 'i', true, 's', false, 0.0, "pg_digest", bin);
    add_fn(txn, ext, schema, "hmac", &[text, text, text], bytea, C_LANG, 'i', true, 's', false, 0.0, "pg_hmac", bin);
    add_fn(txn, ext, schema, "hmac", &[bytea, bytea, text], bytea, C_LANG, 'i', true, 's', false, 0.0, "pg_hmac", bin);
    add_fn(txn, ext, schema, "crypt", &[text, text], text, C_LANG, 'i', true, 's', false, 0.0, "pg_crypt", bin);
    add_fn(txn, ext, schema, "gen_salt", &[text], text, C_LANG, 'v', true, 's', false, 0.0, "pg_gen_salt", bin);
    add_fn(txn, ext, schema, "gen_salt", &[text, Type::Int4.oid()], text, C_LANG, 'v', true, 's', false, 0.0, "pg_gen_salt_rounds", bin);
    add_fn(txn, ext, schema, "gen_random_bytes", &[Type::Int4.oid()], bytea, C_LANG, 'v', true, 's', false, 0.0, "pg_random_bytes", bin);
    add_fn(txn, ext, schema, "gen_random_uuid", &[], Type::Uuid.oid(), C_LANG, 'v', false, 's', false, 0.0, "pg_random_uuid", bin);
}

fn register_uuid_ossp(schema: &str, txn: &mut Txn) {
    let ext = "uuid-ossp";
    let uuid = Type::Uuid.oid();
    let text = Type::Text.oid();
    let bin = Some("$libdir/uuid-ossp");
    for name in ["uuid_nil", "uuid_ns_dns", "uuid_ns_url", "uuid_ns_oid", "uuid_ns_x500"] {
        add_fn(txn, ext, schema, name, &[], uuid, C_LANG, 'i', true, 's', false, 0.0, name, bin);
    }
    for name in ["uuid_generate_v1", "uuid_generate_v1mc", "uuid_generate_v4"] {
        add_fn(txn, ext, schema, name, &[], uuid, C_LANG, 'v', true, 's', false, 0.0, name, bin);
    }
    for name in ["uuid_generate_v3", "uuid_generate_v5"] {
        add_fn(txn, ext, schema, name, &[uuid, text], uuid, C_LANG, 'i', true, 's', false, 0.0, name, bin);
    }
}

fn register_pg_trgm(schema: &str, txn: &mut Txn) {
    let ext = "pg_trgm";
    let text = Type::Text.oid();
    let arr = Type::array_of(Type::Text).oid();
    let bin = Some("$libdir/pg_trgm");
    add_fn(txn, ext, schema, "show_limit", &[], Type::Float4.oid(), C_LANG, 's', true, 's', false, 0.0, "show_limit", bin);
    add_fn(txn, ext, schema, "set_limit", &[Type::Float4.oid()], Type::Float4.oid(), C_LANG, 'v', true, 'u', false, 0.0, "set_limit", bin);
    add_fn(txn, ext, schema, "show_trgm", &[text], arr, C_LANG, 'i', true, 's', false, 0.0, "show_trgm", bin);
    add_fn(txn, ext, schema, "similarity", &[text, text], Type::Float4.oid(), C_LANG, 'i', true, 's', false, 0.0, "similarity", bin);
    add_fn(
        txn,
        ext,
        schema,
        "word_similarity",
        &[text, text],
        Type::Float4.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "word_similarity",
        bin,
    );
    add_fn(
        txn,
        ext,
        schema,
        "strict_word_similarity",
        &[text, text],
        Type::Float4.oid(),
        C_LANG,
        'i',
        true,
        's',
        false,
        0.0,
        "strict_word_similarity",
        bin,
    );
}

/// True when an unqualified reference to `f` finds this extension function (Postgres'
/// `FunctionIsVisible`: the first schema on the search path with the same name and argument
/// types holds it).
pub(crate) fn function_visible(catalog: &Catalog, f: &ExtFunctionDef) -> bool {
    let temp = pgmem_types::context::search_path().temp_schema;
    for e in catalog.search_path() {
        match e {
            pgmem_catalog::PathEntry::System => {
                if crate::catalog_views::builtin_procs().iter().any(|p| p.name == f.name && p.args == f.arg_oids) {
                    return false;
                }
            }
            pgmem_catalog::PathEntry::Schema(s) if temp.as_deref() == Some(s.as_str()) => {}
            pgmem_catalog::PathEntry::Schema(s) => {
                if catalog.ext_functions().any(|g| g.schema == s && g.name == f.name && g.arg_oids == f.arg_oids) {
                    return s == f.schema;
                }
                if catalog
                    .functions()
                    .any(|g| g.schema == s && g.name == f.name && g.input_types().iter().map(Type::oid).eq(f.arg_oids.iter().copied()))
                {
                    return s == f.schema;
                }
            }
        }
    }
    false
}

/// Rust-side mapping used to tell whether a builtin implementation name belongs to an
/// extension (and therefore must only resolve when that extension is installed and visible).
pub(crate) fn is_extension_builtin(name: &str) -> bool {
    matches!(
        name,
        "digest"
            | "hmac"
            | "crypt"
            | "gen_salt"
            | "gen_random_bytes"
            | "uuid_nil"
            | "uuid_ns_dns"
            | "uuid_ns_url"
            | "uuid_ns_oid"
            | "uuid_ns_x500"
            | "uuid_generate_v1"
            | "uuid_generate_v1mc"
            | "uuid_generate_v3"
            | "uuid_generate_v4"
            | "uuid_generate_v5"
            | "show_limit"
            | "set_limit"
            | "show_trgm"
            | "similarity"
            | "word_similarity"
            | "strict_word_similarity"
            | "hstore"
            | "akeys"
            | "skeys"
            | "avals"
            | "svals"
            | "exist"
            | "defined"
            | "delete"
            | "hstore_to_json"
            | "hstore_to_jsonb"
    )
}

/// The extension function matching `name` and argument OIDs, in `schema` when qualified or
/// visible on the search path when unqualified.
pub(crate) fn resolve<'a>(catalog: &'a Catalog, name: &pgmem_ir::ObjectName, arg_oids: &[Oid]) -> Option<&'a ExtFunctionDef> {
    let base = name.base();
    let matches = |f: &&ExtFunctionDef| f.name == base && f.arg_oids == arg_oids;
    if name.0.len() > 1 {
        let schema = catalog.resolve_schema_name(&name.0[name.0.len() - 2]);
        return catalog.ext_functions().find(|f| matches(f) && f.schema == schema);
    }
    catalog.ext_functions().find(|f| matches(f) && function_visible(catalog, f))
}

/// `name` qualified by its schema when `f` is not visible on the current search path.
pub(crate) fn deparse_name(catalog: &Catalog, f: &ExtFunctionDef) -> Option<String> {
    (!function_visible(catalog, f)).then(|| f.schema.clone())
}

/// The schema to qualify a deparsed extension function call with (none when the search
/// path finds it, or when a pg_catalog builtin with the same signature shadows it).
pub(crate) fn deparse_schema(catalog: &Catalog, name: &str, arg_oids: &[Oid]) -> Option<String> {
    if crate::catalog_views::builtin_procs().iter().any(|p| p.name == name && p.args == arg_oids) {
        return None;
    }
    let def = catalog.ext_functions().find(|f| f.name == name && f.arg_oids == arg_oids)?;
    deparse_name(catalog, def)
}

/// The `OPERATOR(schema.op)` name ruleutils prints for an extension operator not visible on
/// the current search path.
pub(crate) fn deparse_operator(catalog: &Catalog, op: &str, left: Option<&Type>, right: &Type) -> String {
    // The extension's operators take its type as their left argument (citext ~~ text,
    // hstore -> text, pg_trgm's text % text); a cast on the other side would resolve to a
    // pg_catalog operator instead.
    let _ = right;
    let ext = match left {
        Some(Type::CiText) => {
            const CITE: &[&str] =
                &["=", "<>", "<", "<=", ">", ">=", "~", "~*", "!~", "!~*", "~~", "~~*", "!~~", "!~~*", "~<~", "~<=~", "~>=~", "~>~"];
            CITE.contains(&op).then_some("citext")
        }
        Some(Type::HStore) => {
            const HSTORE: &[&str] = &["->", "?", "?|", "?&", "-", "||", "@>", "<@", "#<#", "#<=#", "#>#", "#>=#", "=", "<>", "@", "~"];
            HSTORE.contains(&op).then_some("hstore")
        }
        Some(t) if t.is_string() => {
            const TRGM: &[&str] = &["%", "<%", "%>", "<->", "<<->", "<->>", "<<%", "%>>", "<<<->", "<->>>"];
            TRGM.contains(&op).then_some("pg_trgm")
        }
        _ => None,
    };
    let Some(ext) = ext else { return op.to_owned() };
    let Some(schema) = catalog.extension(ext).map(|e| e.schema.as_str()) else { return op.to_owned() };
    let visible = catalog.search_path().iter().any(|e| matches!(e, pgmem_catalog::PathEntry::Schema(s) if s == schema));
    if visible { op.to_owned() } else { format!("OPERATOR({}.{})", crate::funcs::string::quote_ident(schema), op) }
}

/// `format_type` for an extension type: schema-qualified unless the search path finds it.
pub(crate) fn type_display(catalog: &Catalog, t: &ExtTypeDef, array: bool) -> String {
    let visible = catalog.any_type_visible(&t.schema, &t.name);
    let base = if visible {
        crate::funcs::string::quote_ident(&t.name)
    } else {
        format!("{}.{}", crate::funcs::string::quote_ident(&t.schema), crate::funcs::string::quote_ident(&t.name))
    };
    if array { format!("{base}[]") } else { base }
}
