//! What the benchmarks of pgmig's `inspect` (#427) run: `inspect_scaling` and `benches/suite.rs`,
//! which includes this file by path.

/// The issue's schema of `n` tables, in one transaction.
pub fn tables(n: u32) -> String {
    let mut s = String::from("BEGIN;");
    for i in 1..=n {
        s += &table(i);
    }
    s + "COMMIT"
}

/// Table `i` of the issue's schema, which refers to the one before it, and its index.
pub fn table(i: u32) -> String {
    let fk = if i > 1 { format!(", prev_id bigint REFERENCES t{:04} (id)", i - 1) } else { String::new() };
    format!(
        "CREATE TABLE t{i:04} (id bigserial PRIMARY KEY, name text NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), amount numeric(12,2){fk});
         CREATE INDEX t{i:04}_name_idx ON t{i:04} (name);"
    )
}

/// The queries `inspect` sends, in its order.
pub fn queries() -> Vec<&'static str> {
    include_str!("catalog_inspect.sql").lines().filter(|l| !l.starts_with("-- ")).collect()
}

/// `inspect`'s lookup of the sequence behind table `i`'s key.
pub fn sequence_lookup(i: u32) -> String {
    format!(
        "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = to_regclass('public.t{i:04}_id_seq')"
    )
}
