//! COPY FROM STDIN / TO STDOUT in text, CSV and binary formats, over both query protocols.

use crate::support::{RawConn, expect_code, message, setup, texts};
use std::io::{Read, Write};

fn copy_out(c: &mut postgres::Client, sql: &str) -> String {
    let mut out = String::new();
    c.copy_out(sql).expect("copy out").read_to_string(&mut out).expect("read copy data");
    out
}

fn copy_in(c: &mut postgres::Client, sql: &str, data: &str) -> Result<u64, postgres::Error> {
    copy_in_bytes(c, sql, data.as_bytes())
}

fn copy_in_bytes(c: &mut postgres::Client, sql: &str, data: &[u8]) -> Result<u64, postgres::Error> {
    let mut w = c.copy_in(sql)?;
    w.write_all(data).expect("write copy data");
    w.finish()
}

fn copy_context(e: &postgres::Error) -> Option<&str> {
    e.as_db_error().and_then(|d| d.where_())
}

#[test]
fn text_and_csv() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE items (id int PRIMARY KEY, name text, price numeric(8,2), added date, active bool DEFAULT true, note text)",
    )
    .expect("setup");
    let n = copy_in(
        &mut c,
        "COPY items (id, name, price, added, note) FROM STDIN",
        "1\tapple\t1.50\t2024-01-02\t\\N\n2\ttab\\there\t2\t2024-02-03\tline\\nbreak\n",
    )
    .expect("copy in");
    assert_eq!(n, 2);
    assert_eq!(
        copy_out(&mut c, "COPY items TO STDOUT"),
        "1\tapple\t1.50\t2024-01-02\tt\t\\N\n2\ttab\\there\t2.00\t2024-02-03\tt\tline\\nbreak\n"
    );
    let n = copy_in(
        &mut c,
        "COPY items (id, name, note) FROM STDIN WITH (FORMAT csv, HEADER true)",
        "id,name,note\n3,\"comma, \"\"quoted\"\"\",\n4,,\"\"\n",
    )
    .expect("csv in");
    assert_eq!(n, 2);
    assert_eq!(
        texts(&mut c, "SELECT name, note IS NULL, note FROM items WHERE id >= 3 ORDER BY id"),
        [[Some("comma, \"quoted\"".into()), Some("t".into()), None], [None, Some("f".into()), Some(String::new())]]
    );
    assert_eq!(
        copy_out(&mut c, "COPY items (id, name, note) TO STDOUT WITH (FORMAT csv, HEADER, FORCE_QUOTE (id))"),
        "id,name,note\n\"1\",apple,\n\"2\",tab\there,\"line\nbreak\"\n\"3\",\"comma, \"\"quoted\"\"\",\n\"4\",,\"\"\n"
    );
    assert_eq!(
        copy_out(&mut c, "COPY (SELECT id, upper(name) FROM items WHERE id < 3 ORDER BY id) TO STDOUT (DELIMITER '|', NULL 'NULL')"),
        "1|APPLE\n2|TAB\\tHERE\n"
    );
    // Legacy option syntax.
    assert_eq!(copy_out(&mut c, "COPY (SELECT 1 AS a, NULL AS b) TO STDOUT WITH CSV HEADER"), "a,b\n1,\n");
}

#[test]
fn binary_round_trip() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE src (id int8, label text, amount numeric, at timestamptz, tags text[], blob bytea);
         CREATE TABLE dst (LIKE src);
         INSERT INTO src VALUES (1, 'one', 12.5, '2024-05-06 07:08:09+00', '{a,b}', '\\x0102'), (2, NULL, -1, NULL, '{}', NULL)",
    )
    .expect("setup");
    let mut data = Vec::new();
    c.copy_out("COPY src TO STDOUT (FORMAT binary)").expect("binary out").read_to_end(&mut data).expect("read");
    assert!(data.starts_with(b"PGCOPY\n\xff\r\n\0"));
    let mut w = c.copy_in("COPY dst FROM STDIN (FORMAT binary)").expect("binary in");
    w.write_all(&data).expect("write");
    assert_eq!(w.finish().expect("finish"), 2);
    assert_eq!(texts(&mut c, "SELECT count(*) FROM (SELECT * FROM src EXCEPT SELECT * FROM dst) d"), [[Some("0".into())]]);
    let mut w = c.copy_in("COPY dst FROM STDIN (FORMAT binary)").expect("binary in");
    w.write_all(b"not binary").expect("write");
    let e = expect_code(w.finish(), "22P04");
    assert_eq!(message(&e), "COPY file signature not recognized");
}

/// PostgreSQL sends the binary file header in the first row's CopyData message (the trailer's,
/// without rows); psycopg parses the first message as header plus row.
#[test]
fn binary_copy_out_message_framing() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let header = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0";
    let r = raw.query("COPY (SELECT 1::int4 UNION ALL SELECT 2) TO STDOUT (FORMAT binary)");
    assert_eq!(r.copy_data.len(), 3);
    assert!(r.copy_data[0].starts_with(header));
    assert_eq!(r.copy_data[0].len(), header.len() + 2 + 4 + 4);
    assert_eq!(r.copy_data[2], (-1i16).to_be_bytes());
    let r = raw.query("COPY (SELECT 1 WHERE false) TO STDOUT (FORMAT binary)");
    assert_eq!(r.copy_data.len(), 1);
    assert_eq!(r.copy_data[0], [header.as_slice(), &(-1i16).to_be_bytes()].concat());
}

#[test]
fn defaults_triggers_and_where() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE log (id int GENERATED ALWAYS AS IDENTITY, msg text NOT NULL, level text DEFAULT 'info', len int GENERATED ALWAYS AS (length(msg)) STORED);
         CREATE TABLE audit (n int);
         CREATE FUNCTION count_rows() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit VALUES (1); RETURN NEW; END $$;
         CREATE TRIGGER log_ins AFTER INSERT ON log FOR EACH ROW EXECUTE FUNCTION count_rows()",
    )
    .expect("setup");
    assert_eq!(copy_in(&mut c, "COPY log (msg) FROM STDIN", "hello\nworld\n").expect("copy"), 2);
    // Rows the WHERE condition rejects (here also the NULL level) are not inserted.
    assert_eq!(copy_in(&mut c, "COPY log (msg, level) FROM STDIN WHERE level <> 'debug'", "a\twarn\nb\tdebug\nc\t\\N\n").expect("copy"), 1);
    assert_eq!(copy_in(&mut c, "COPY log (msg, level) FROM STDIN (FORMAT csv, DEFAULT '?')", "d,?\n").expect("copy"), 1);
    // Identity columns take the copied values (COPY does not check GENERATED ALWAYS).
    assert_eq!(copy_in(&mut c, "COPY log (id, msg) FROM STDIN", "100\texplicit\n").expect("copy"), 1);
    assert_eq!(
        texts(&mut c, "SELECT msg, level, len FROM log ORDER BY id"),
        [["hello", "info", "5"], ["world", "info", "5"], ["a", "warn", "1"], ["d", "info", "1"], ["explicit", "info", "8"]]
            .map(|r| r.map(|s| Some(s.to_owned())))
    );
    assert_eq!(texts(&mut c, "SELECT max(id) FROM log"), [[Some("100".into())]]);
    assert_eq!(texts(&mut c, "SELECT count(*) FROM audit"), [[Some("5".into())]]);
    assert_eq!(copy_out(&mut c, "COPY log TO STDOUT WITH (FORMAT csv)").lines().next(), Some("1,hello,info"));
    let e = expect_code(c.batch_execute("COPY log (len) FROM STDIN"), "42P10");
    assert_eq!(message(&e), "column \"len\" is a generated column");
    let e = expect_code(copy_in(&mut c, "COPY log (msg) FROM STDIN", "\\N\n"), "23502");
    assert!(message(&e).starts_with("null value in column \"msg\""));
    // ON_ERROR IGNORE skips rows whose values do not convert.
    assert_eq!(copy_in(&mut c, "COPY log (id, msg) FROM STDIN (ON_ERROR ignore)", "200\tok\nnope\tbad\n").expect("copy"), 1);
}

#[test]
fn errors() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int, b text); CREATE VIEW v AS SELECT * FROM t").expect("setup");
    let e = expect_code(copy_in(&mut c, "COPY t FROM STDIN", "1\n"), "22P04");
    assert_eq!(message(&e), "missing data for column \"b\"");
    let e = expect_code(copy_in(&mut c, "COPY t FROM STDIN", "1\tx\ty\n"), "22P04");
    assert_eq!(message(&e), "extra data after last expected column");
    let e = expect_code(copy_in(&mut c, "COPY t FROM STDIN", "x\ty\n"), "22P02");
    assert_eq!(message(&e), "invalid input syntax for type integer: \"x\"");
    let e = expect_code(copy_in(&mut c, "COPY t FROM STDIN (FORMAT csv)", "1,\"open\n"), "22P04");
    assert_eq!(message(&e), "unterminated CSV quoted field");
    let e = expect_code(copy_in(&mut c, "COPY t (a) FROM STDIN (FORMAT csv, HEADER match)", "b\n1\n"), "22P04");
    assert_eq!(message(&e), "column name mismatch in header line field 1: got \"b\", expected \"a\"");
    let cases = [
        ("COPY t FROM STDIN (FORMAT xml)", "22023", "COPY format \"xml\" not recognized"),
        ("COPY t FROM STDIN (bogus)", "42601", "option \"bogus\" not recognized"),
        ("COPY t FROM STDIN (FORMAT csv, FORMAT text)", "42601", "conflicting or redundant options"),
        ("COPY t FROM STDIN (DELIMITER ',,')", "0A000", "COPY delimiter must be a single one-byte character"),
        ("COPY t FROM STDIN (QUOTE '\"')", "0A000", "COPY QUOTE requires CSV mode"),
        ("COPY t FROM STDIN (FORMAT binary, NULL 'x')", "42601", "cannot specify NULL in BINARY mode"),
        ("COPY t TO STDOUT (FORMAT csv, FORCE_NOT_NULL (a))", "22023", "COPY FORCE_NOT_NULL cannot be used with COPY TO"),
        ("COPY t (a) TO STDOUT (FORMAT csv, FORCE_QUOTE (b))", "42P10", "FORCE_QUOTE column \"b\" not referenced by COPY"),
        ("COPY t TO STDOUT (FORMAT csv, FORCE_QUOTE (nope))", "42703", "column \"nope\" of relation \"t\" does not exist"),
        ("COPY t (nope) FROM STDIN", "42703", "column \"nope\" of relation \"t\" does not exist"),
        ("COPY t (a, a) FROM STDIN", "42701", "column \"a\" specified more than once"),
        ("COPY missing FROM STDIN", "42P01", "relation \"missing\" does not exist"),
        ("COPY v TO STDOUT", "42809", "cannot copy from view \"v\""),
        ("COPY t TO STDOUT WHERE a > 1", "42601", "WHERE clause not allowed with COPY TO"),
        ("COPY (INSERT INTO t VALUES (1)) TO STDOUT", "0A000", "COPY query must have a RETURNING clause"),
        ("COPY t TO 'relative.txt'", "42602", "relative path not allowed for COPY to file"),
    ];
    for (sql, code, msg) in cases {
        // Over the simple protocol: the error comes before any CopyIn / CopyOut response.
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(message(&e), msg, "{sql}");
    }
    // A failed COPY aborts the transaction block.
    c.batch_execute("BEGIN").expect("begin");
    expect_code(copy_in(&mut c, "COPY t FROM STDIN", "bad\tx\n"), "22P02");
    expect_code(c.batch_execute("SELECT 1"), "25P02");
    c.batch_execute("ROLLBACK").expect("rollback");
    assert_eq!(texts(&mut c, "SELECT count(*) FROM t"), [[Some("0".into())]]);
}

#[test]
fn copy_from_error_context() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE mood AS ENUM ('red', 'blue'); CREATE TABLE t (a int, b text, m mood)").expect("setup");
    let cases = [
        ("COPY t FROM STDIN", "x\tb\tred\n", "22P02", "COPY t, line 1, column a: \"x\""),
        ("COPY t FROM STDIN", "1\tb\tred\n2\tb\tgreen\n", "22P02", "COPY t, line 2, column m: \"green\""),
        ("COPY t FROM STDIN (FORMAT csv)", "1,b,\"bad\"\n", "22P02", "COPY t, line 1, column m: \"bad\""),
        ("COPY t FROM STDIN", "1\tb\tgre\\nen\n", "22P02", "COPY t, line 1, column m: \"gre\nen\""),
        ("COPY t FROM STDIN", "1\tb\tgre\"en\n", "22P02", "COPY t, line 1, column m: \"gre\"en\""),
        ("COPY t FROM STDIN", "1\tb\tred\textra\n", "22P04", "COPY t, line 1: \"1\tb\tred\textra\""),
        ("COPY t FROM STDIN", "1\n", "22P04", "COPY t, line 1: \"1\""),
        ("COPY t FROM STDIN (FORMAT csv)", "1,\"open\n", "22P04", "COPY t, line 1: \"1,\"open\n\""),
        ("COPY t (a) FROM STDIN (FORMAT csv, HEADER match)", "b\n1\n", "22P04", "COPY t, line 1: \"b\""),
        ("COPY t FROM STDIN (FORMAT csv, HEADER)", "a,b,m\n1,\"a\nb\",red\n2,b,green\n", "22P02", "COPY t, line 4, column m: \"green\""),
        ("COPY t FROM STDIN (DELIMITER '|', NULL 'NULL')", "1|b|green\n", "22P02", "COPY t, line 1, column m: \"green\""),
        ("COPY t (b, a, m) FROM STDIN", "b\tx\tred\n", "22P02", "COPY t, line 1, column a: \"x\""),
        ("COPY public.t FROM STDIN", "x\tb\tred\n", "22P02", "COPY t, line 1, column a: \"x\""),
    ];
    for (sql, data, code, context) in cases {
        let e = expect_code(copy_in(&mut c, sql, data), code);
        assert_eq!(copy_context(&e), Some(context), "{sql}");
    }
    let long = "x".repeat(120);
    let e = expect_code(copy_in(&mut c, "COPY t FROM STDIN", &format!("1\tb\t{long}\n")), "22P02");
    assert_eq!(copy_context(&e), Some(format!("COPY t, line 1, column m: \"{}...\"", "x".repeat(100)).as_str()));
    let e = expect_code(copy_in_bytes(&mut c, "COPY t FROM STDIN", b"1\t\xff\tred\n"), "22021");
    assert_eq!(copy_context(&e), Some("COPY t, line 1"));
    // Binary format names the column without the field's value.
    let row = |count: i16, fields: &[Option<&[u8]>]| -> Vec<u8> {
        let mut out = count.to_be_bytes().to_vec();
        for f in fields {
            match f {
                None => out.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(b) => {
                    out.extend_from_slice(&i32::try_from(b.len()).expect("field length").to_be_bytes());
                    out.extend_from_slice(b);
                }
            }
        }
        out
    };
    let mut binary = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
    binary.extend(row(3, &[Some(&1i32.to_be_bytes()), Some(b"b"), Some(b"green")]));
    binary.extend_from_slice(&(-1i16).to_be_bytes());
    let e = expect_code(copy_in_bytes(&mut c, "COPY t FROM STDIN (FORMAT binary)", &binary), "22P02");
    assert_eq!(copy_context(&e), Some("COPY t, line 1, column m"));
    let mut binary = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
    binary.extend(row(3, &[Some(&1i32.to_be_bytes()), Some(b"b"), Some(b"red")]));
    binary.extend(row(1, &[Some(&2i32.to_be_bytes())]));
    binary.extend_from_slice(&(-1i16).to_be_bytes());
    let e = expect_code(copy_in_bytes(&mut c, "COPY t FROM STDIN (FORMAT binary)", &binary), "22P04");
    assert_eq!(copy_context(&e), Some("COPY t, line 2"));
    // COPY TO does not attach a context to query errors.
    let e = expect_code(c.copy_out("COPY (SELECT 1 / 0) TO STDOUT").map(|_| ()), "22012");
    assert_eq!(copy_context(&e), None);
}

/// The COPY part of an error's context: PostgreSQL has the lines of a PL/pgSQL function before it.
fn copy_part(context: &str) -> Option<&str> {
    if context.starts_with("COPY ") { Some(context) } else { context.find("\nCOPY ").map(|i| &context[i + 1..]) }
}

/// Runs each COPY, which must fail with the SQLSTATE and the COPY context given.
fn check_contexts(c: &mut postgres::Client, cases: &[(&str, &str, &str, Option<&str>)]) {
    for (sql, data, code, context) in cases {
        let e = expect_code(copy_in(c, sql, data), code);
        assert_eq!(copy_context(&e).and_then(copy_part), *context, "{sql} {data:?}");
    }
}

#[test]
fn insert_error_context() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN pos AS int CHECK (VALUE > 0);
         CREATE DOMAIN filled AS int NOT NULL;
         CREATE TABLE t (a int PRIMARY KEY, b text NOT NULL, c int CHECK (c > 0), v varchar(3), d pos, n numeric(3,1),
             g int GENERATED ALWAYS AS (10 / c) STORED);
         CREATE TABLE f (a int, d filled);
         CREATE TABLE zero (a int, z int DEFAULT 1 / (random() * 0)::int);
         CREATE TABLE fk (a int REFERENCES t);
         CREATE TABLE late (a int UNIQUE DEFERRABLE);
         CREATE TABLE ex (a int, EXCLUDE USING btree (a WITH =))",
    )
    .expect("setup");
    let long = format!("1\t{}\t-1\n", "x".repeat(120));
    let clipped = format!("COPY t, line 1: \"1\t{}...\"", "x".repeat(98));
    check_contexts(
        &mut c,
        &[
            // The line as it was sent: escapes and quotes stay.
            ("COPY t (a, b, c) FROM STDIN", "1\tx\t1\n2\ty\\tz\t-1\n", "23514", Some("COPY t, line 2: \"2\ty\\tz\t-1\"")),
            ("COPY t (a, b, c) FROM STDIN", "1\tx\t1\r\n2\t\\N\t1\r\n", "23502", Some("COPY t, line 2: \"2\t\\N\t1\"")),
            ("COPY t (a, b, c) FROM STDIN", &long, "23514", Some(&clipped)),
            (
                "COPY t (a, b, c) FROM STDIN (FORMAT csv, HEADER)",
                "a,b,c\n1,\"x\n\"\"q\"\"\",1\n2,,1\n",
                "23502",
                Some("COPY t, line 4: \"2,,1\""),
            ),
            (
                "COPY t (a, b, c) FROM STDIN (FORMAT csv)",
                "1,\"x\n\"\"q\"\"\",-1\n",
                "23514",
                Some("COPY t, line 1: \"1,\"x\n\"\"q\"\"\",-1\""),
            ),
            // Lines WHERE leaves out count.
            ("COPY t (a, b, c) FROM STDIN WHERE a > 1", "1\tx\t-1\n2\ty\t-1\n", "23514", Some("COPY t, line 2: \"2\ty\t-1\"")),
            ("COPY t (a, b, c) FROM STDIN", "1\tx\t0\n", "22012", Some("COPY t, line 1: \"1\tx\t0\"")),
            ("COPY zero (a) FROM STDIN", "1\n", "22012", Some("COPY zero, line 1: \"1\"")),
            ("COPY zero FROM STDIN (DEFAULT '?')", "1\t?\n", "22012", Some("COPY zero, line 1, column z: \"?\"")),
            // Batches go into the indexes after their lines were read.
            ("COPY t (a, b, c) FROM STDIN", "1\tx\t1\n2\ty\t1\n1\tz\t1\n", "23505", Some("COPY t, line 3")),
            ("COPY ex FROM STDIN", "9\n9\n", "23P01", Some("COPY ex, line 2")),
            // Values are converted to the column's type as they are read.
            ("COPY t (a, b, v) FROM STDIN", "1\tx\tabc\n2\tx\tab\\tcd\n", "22001", Some("COPY t, line 2, column v: \"ab\tcd\"")),
            ("COPY t (b, d, a) FROM STDIN (FORMAT csv)", "x,\"-1\",1\n", "23514", Some("COPY t, line 1, column d: \"-1\"")),
            ("COPY t (a, b, n) FROM STDIN", "1\tx\t12345\n", "22003", Some("COPY t, line 1, column n: \"12345\"")),
            ("COPY f FROM STDIN", "1\t\\N\n", "23502", Some("COPY f, line 1, column d: null input")),
            // After the last row.
            ("COPY fk FROM STDIN", "9\n", "23503", None),
            ("COPY late FROM STDIN", "9\n9\n", "23505", None),
        ],
    );
    // Binary input has no text to show.
    let binary = |rows: &[[i32; 2]]| {
        let mut out = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
        for row in rows {
            out.extend(2i16.to_be_bytes());
            row.iter().for_each(|v| out.extend([4i32.to_be_bytes(), v.to_be_bytes()].concat()));
        }
        out.extend((-1i16).to_be_bytes());
        out
    };
    c.batch_execute("CREATE TABLE b (a int UNIQUE, c int CHECK (c > 0)); CREATE TABLE bd (a int, d pos)").expect("setup");
    for (table, rows, code, context) in [
        ("b", [[1, 1], [2, -1]], "23514", "COPY b, line 2"),
        ("b", [[1, 1], [1, 1]], "23505", "COPY b, line 2"),
        ("bd", [[1, 1], [2, -1]], "23514", "COPY bd, line 2, column d"),
    ] {
        let e = expect_code(copy_in_bytes(&mut c, &format!("COPY {table} FROM STDIN (FORMAT binary)"), &binary(&rows)), code);
        assert_eq!(copy_context(&e), Some(context));
    }
    // An INSERT has none, also after a COPY failed.
    let e = expect_code(c.batch_execute("INSERT INTO b VALUES (1, -1)"), "23514");
    assert_eq!(copy_context(&e), None);
}

/// PostgreSQL stores the rows one by one, each while its line is at hand, when a trigger or a
/// volatile function could look at the rows before.
#[test]
fn insert_error_context_row_by_row() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE v (a int UNIQUE, r float DEFAULT random(), s serial);
         CREATE TABLE inner_t (x int CHECK (x < 5));
         CREATE TABLE trg (a int UNIQUE, b text);
         CREATE FUNCTION check_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             IF NEW.b = 'raise' THEN RAISE EXCEPTION 'no'; END IF;
             IF NEW.b = 'nested' THEN INSERT INTO inner_t VALUES (1), (9); END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER x BEFORE INSERT ON trg FOR EACH ROW EXECUTE FUNCTION check_row()",
    )
    .expect("setup");
    check_contexts(
        &mut c,
        &[
            ("COPY v (a) FROM STDIN", "1\n1\n", "23505", Some("COPY v, line 2: \"1\"")),
            // The volatile default is not used; nextval does not count.
            ("COPY v (a, r) FROM STDIN", "1\t1\n1\t1\n", "23505", Some("COPY v, line 2")),
            ("COPY v (a, r) FROM STDIN (DEFAULT '?')", "1\t1\n1\t1\n", "23505", Some("COPY v, line 2: \"1\t1\"")),
            ("COPY v (a, r) FROM STDIN WHERE random() >= 0", "1\t1\n1\t1\n", "23505", Some("COPY v, line 2: \"1\t1\"")),
            ("COPY trg FROM STDIN", "1\tok\n1\tok\n", "23505", Some("COPY trg, line 2: \"1\tok\"")),
            ("COPY trg FROM STDIN", "1\tok\n2\traise\n", "P0001", Some("COPY trg, line 2: \"2\traise\"")),
            ("COPY trg FROM STDIN", "1\tok\n2\tok\n3\tnested\n", "23514", Some("COPY trg, line 3: \"3\tnested\"")),
        ],
    );
    // A disabled trigger still keeps PostgreSQL from batching.
    c.batch_execute("ALTER TABLE trg DISABLE TRIGGER x").expect("disable");
    check_contexts(&mut c, &[("COPY trg FROM STDIN", "1\tok\n1\tok\n", "23505", Some("COPY trg, line 2: \"1\tok\""))]);
    // AFTER triggers and statement triggers run outside the rows.
    let set_trigger = |c: &mut postgres::Client, trigger: &str| {
        c.batch_execute(&format!(
            "DROP TRIGGER x ON trg;
             CREATE OR REPLACE FUNCTION fail() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'no'; END $$;
             CREATE TRIGGER x {trigger} EXECUTE FUNCTION fail()"
        ))
        .expect("trigger");
    };
    set_trigger(&mut c, "AFTER INSERT ON trg FOR EACH ROW");
    check_contexts(&mut c, &[("COPY trg FROM STDIN", "1\tok\n2\tok\n", "P0001", None)]);
    // This one fails before PostgreSQL reads any data. It then answers both Syncs the postgres crate sends
    // for a COPY, and the crate reports the second ReadyForQuery as an unexpected message, sometimes instead
    // of the error. A simple Query has no Sync.
    set_trigger(&mut c, "BEFORE INSERT ON trg FOR EACH STATEMENT");
    let mut raw = RawConn::connect(&db, &mut c);
    raw.send(Some(b'Q'), b"COPY trg FROM STDIN\0");
    raw.send(Some(b'd'), b"1\tok\n2\tok\n");
    raw.send(Some(b'c'), &[]);
    let r = raw.reply();
    assert_eq!(r.errors, ["P0001"]);
    assert_eq!(r.error_contexts[0].as_deref().and_then(copy_part), None, "{:?}", r.error_contexts);
}

#[test]
fn insert_error_context_partitions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int, b int, CHECK (a <> 5), UNIQUE (a, b)) PARTITION BY LIST (b);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)",
    )
    .expect("setup");
    check_contexts(
        &mut c,
        &[
            ("COPY p FROM STDIN", "1\t1\n1\t3\n", "23514", Some("COPY p, line 2: \"1\t3\"")),
            ("COPY p FROM STDIN", "1\t1\n1\t2\n5\t1\n", "23514", Some("COPY p, line 3: \"5\t1\"")),
            ("COPY p FROM STDIN", "1\t1\n1\t2\n1\t1\n", "23505", Some("COPY p, line 3")),
            ("COPY p1 FROM STDIN", "1\t1\n1\t2\n", "23514", Some("COPY p1, line 2: \"1\t2\"")),
        ],
    );
    // Only the partition with a trigger stores its rows one by one.
    c.batch_execute(
        "CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER x BEFORE INSERT ON p1 FOR EACH ROW EXECUTE FUNCTION keep()",
    )
    .expect("trigger");
    check_contexts(
        &mut c,
        &[
            ("COPY p FROM STDIN", "1\t1\n1\t2\n1\t1\n", "23505", Some("COPY p, line 3: \"1\t1\"")),
            ("COPY p FROM STDIN", "1\t2\n1\t1\n1\t2\n", "23505", Some("COPY p, line 3")),
        ],
    );
}

#[test]
fn simple_query_protocol() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int, b text)").expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    // The statements after the COPY run once its data is in.
    let mut q = b"INSERT INTO t VALUES (0, 'zero'); COPY t FROM STDIN; SELECT count(*) FROM t".to_vec();
    q.push(0);
    raw.send(Some(b'Q'), &q);
    raw.send(Some(b'd'), b"1\tone\n2\t");
    raw.send(Some(b'd'), b"two\n");
    raw.send(Some(b'c'), &[]);
    let r = raw.reply();
    assert_eq!(r.tags, ["INSERT 0 1", "COPY 2", "SELECT 1"]);
    assert_eq!(r.values, [Some("3".to_owned())]);
    assert_eq!(r.status, b'I');
    // CopyFail rolls back the whole query string.
    let mut q = b"INSERT INTO t VALUES (9, 'nine'); COPY t FROM STDIN".to_vec();
    q.push(0);
    raw.send(Some(b'Q'), &q);
    raw.send(Some(b'd'), b"5\tfive\n");
    raw.send(Some(b'f'), b"client gave up\0");
    let r = raw.reply();
    assert_eq!(r.errors, ["57014"]);
    assert_eq!(r.tags, ["INSERT 0 1"]);
    assert_eq!(texts(&mut c, "SELECT count(*) FROM t"), [[Some("3".into())]]);
    // Postgres rejects a view as COPY FROM target once the copy has begun.
    c.batch_execute("CREATE VIEW v AS SELECT * FROM t").expect("view");
    let mut q = b"COPY v FROM STDIN".to_vec();
    q.push(0);
    raw.send(Some(b'Q'), &q);
    raw.send(Some(b'd'), b"1\tx\n");
    raw.send(Some(b'c'), &[]);
    assert_eq!(raw.reply().errors, ["42809"]);
    // CopyData after a COPY that failed is ignored.
    let mut q = b"COPY missing FROM STDIN".to_vec();
    q.push(0);
    raw.send(Some(b'Q'), &q);
    let r = raw.reply();
    assert_eq!(r.errors, ["42P01"]);
    raw.send(Some(b'd'), b"x\n");
    raw.send(Some(b'c'), &[]);
    assert_eq!(raw.simple_query("SELECT 1").0, ["SELECT 1"]);
    let mut q = b"COPY (SELECT 1) TO STDOUT".to_vec();
    q.push(0);
    raw.send(Some(b'Q'), &q);
    assert_eq!(raw.reply().tags, ["COPY 1"]);
}

/// The input function gets the column's modifier: the fields say what a bare number counts.
#[test]
fn interval_fields() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN days AS interval day;
         CREATE TABLE iv (a interval day, b interval minute to second, c interval day[], d days, e days[], f interval(1))",
    )
    .expect("setup");
    copy_in(&mut c, "COPY iv FROM STDIN", "1\t1:2\t{1,\"2\"}\t1\t{1}\t1.26\n1 day 2:00\t\\N\t\\N\t\\N\t\\N\t\\N\n").expect("text");
    copy_in(&mut c, "COPY iv (b, a, d) FROM STDIN (FORMAT csv)", "3:4,2,5\n").expect("csv");
    assert_eq!(copy_in(&mut c, "COPY iv (a) FROM STDIN WHERE a = '7 days'", "7\n8\n").expect("where"), 1);
    assert_eq!(
        copy_out(&mut c, "COPY iv TO STDOUT"),
        "1 day\t00:01:02\t{\"1 day\",\"2 days\"}\t1 day\t{\"1 day\"}\t00:00:01.3\n\
         1 day\t\\N\t\\N\t\\N\t\\N\t\\N\n\
         2 days\t00:03:04\t\\N\t5 days\t\\N\t\\N\n\
         7 days\t\\N\t\\N\t\\N\t\\N\t\\N\n"
    );
}

/// `1e-20000` was refused before the column's modifier could round it (#700).
#[test]
fn a_tiny_number_is_rounded_to_the_column() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE amounts (x numeric(10,2)); CREATE TABLE plain (x numeric)").expect("setup");
    assert_eq!(copy_in(&mut c, "COPY amounts FROM STDIN", "1e-20000\n-1e-20000\n").expect("copy in"), 2);
    assert_eq!(copy_out(&mut c, "COPY amounts TO STDOUT"), "0.00\n0.00\n");
    let e = copy_in(&mut c, "COPY plain FROM STDIN", "1e-20000\n").expect_err("no modifier");
    assert_eq!(message(&e), "value overflows numeric format");
}

/// The input function applies the column's modifier: WHERE sees the value as it would be stored, and a
/// value the modifier refuses is an error also in a row WHERE leaves out.
#[test]
fn where_sees_the_modifier() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN days AS interval day;
         CREATE TABLE n (id int, a numeric(5,1), iv interval day, c char(4), v varchar(3), ts timestamp(0), r numeric(5,1)[], d days,
             ds days[], b bit(3))",
    )
    .expect("setup");
    for (column, value, condition) in [
        ("a", "1.24", "a = 1.2"),
        ("iv", "1 day 2:00", "iv = '1 day'"),
        ("c", "ab", "octet_length(c) = 4"),
        ("v", "abc  ", "length(v) = 3"),
        ("ts", "2024-01-01 00:00:00.7", "ts = '2024-01-01 00:00:01'"),
        ("r", "{1.24,3.46}", "r = '{1.2,3.5}'"),
        ("d", "1 day 2:00", "d = '1 day'"),
        ("ds", "{1 day 2:00}", "ds[1] = '1 day'"),
    ] {
        let sql = format!("COPY n ({column}) FROM STDIN WHERE {condition}");
        assert_eq!(copy_in(&mut c, &sql, &format!("{value}\n")).expect("copy"), 1, "{sql}");
        let sql = format!("COPY n ({column}) FROM STDIN WHERE NOT ({condition})");
        assert_eq!(copy_in(&mut c, &sql, &format!("{value}\n")).expect("copy"), 0, "{sql}");
    }
    check_contexts(
        &mut c,
        &[
            ("COPY n (id, v) FROM STDIN WHERE id > 5", "1\tabcd\n", "22001", Some("COPY n, line 1, column v: \"abcd\"")),
            ("COPY n (id, a) FROM STDIN WHERE id > 5", "1\t1\n2\t12345\n", "22003", Some("COPY n, line 2, column a: \"12345\"")),
            ("COPY n (id, r) FROM STDIN WHERE id > 5", "1\t{12345}\n", "22003", Some("COPY n, line 1, column r: \"{12345}\"")),
            ("COPY n (id, b) FROM STDIN WHERE id > 5", "1\t10\n", "22026", Some("COPY n, line 1, column b: \"10\"")),
            // The fields of a line are read in order.
            ("COPY n (v, id) FROM STDIN", "abcd\tx\n", "22001", Some("COPY n, line 1, column v: \"abcd\"")),
        ],
    );
    // ON_ERROR ignore skips those rows.
    c.batch_execute("TRUNCATE n").expect("truncate");
    let rows = "1\tabcd\t1\n2\tabc\t12345\n3\tabc\t1.26\n";
    assert_eq!(copy_in(&mut c, "COPY n (id, v, a) FROM STDIN (ON_ERROR ignore)", rows).expect("ignore"), 1);
    assert_eq!(copy_in(&mut c, "COPY n (id, v, a) FROM STDIN (ON_ERROR ignore) WHERE a = 1.3", rows).expect("ignore, where"), 1);
    assert_eq!(copy_out(&mut c, "COPY n (id, v, a) TO STDOUT"), "3\tabc\t1.3\n3\tabc\t1.3\n");
    // Binary input is cut the same way.
    let mut binary = |value: &str| {
        let mut out = Vec::new();
        c.copy_out(&format!("COPY (SELECT 1, {value}::numeric) TO STDOUT (FORMAT binary)"))
            .expect("copy out")
            .read_to_end(&mut out)
            .expect("read copy data");
        copy_in_bytes(&mut c, "COPY n (id, a) FROM STDIN (FORMAT binary) WHERE a = 1.2", &out)
    };
    assert_eq!(binary("1.24").expect("binary"), 1);
    let e = expect_code(binary("12345"), "22003");
    assert_eq!(copy_context(&e), Some("COPY n, line 1, column a"));
    // Elements that are arrays themselves are not taken for inner dimensions.
    c.batch_execute(
        "CREATE DOMAIN ia AS int[];
         CREATE TABLE e (x ia[], v int2vector[], o oidvector[])",
    )
    .expect("arrays of arrays");
    let rows = "{\"{1,2}\",\"{3,4}\"}\t{\"1 2\",\"3 4\"}\t{\"4 5\"}\n{{\"{1}\"},{\"{2}\"}}\t\\N\t\\N\n";
    for options in ["", " (ON_ERROR ignore)"] {
        assert_eq!(copy_in(&mut c, &format!("COPY e FROM STDIN{options}"), rows).expect("copy"), 2, "{options}");
    }
}

/// The modifier of a domain over an array applies to an array of that domain, down to the innermost elements.
#[test]
fn modifiers_of_domains_over_arrays() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN va AS varchar(3)[];
         CREATE DOMAIN va2 AS va;
         CREATE DOMAIN vaa AS va[];
         CREATE DOMAIN na AS numeric(5,1)[];
         CREATE DOMAIN ca AS char(3)[];
         CREATE DOMAIN ds AS interval day[];
         CREATE TABLE t (v va[], v2 va2[], vaa vaa[], n na[], c ca[], d ds[])",
    )
    .expect("setup");
    for (column, value, stored) in [
        ("n", r#"{"{1.26,2.34}","{123.45,NULL}"}"#, r#"{"{1.3,2.3}","{123.5,NULL}"}"#),
        ("n", r#"{"{{1.26,2.34},{3.46,4}}"}"#, r#"{"{{1.3,2.3},{3.5,4.0}}"}"#),
        ("n", r#"{{"{1.26}","{2.34}"},{"{3.46}","{4}"}}"#, r#"{{"{1.3}","{2.3}"},{"{3.5}","{4.0}"}}"#),
        ("n", r#"{"[2:3]={1.26,2.34}"}"#, r#"{"[2:3]={1.3,2.3}"}"#),
        ("n", r#"{"{1.26}","{2.34,3}"}"#, r#"{"{1.3}","{2.3,3.0}"}"#),
        ("n", "{NULL}", "{NULL}"),
        ("n", "{}", "{}"),
        // Text input reads `\\` as one backslash. The quotes keep the blanks, which the modifier cuts.
        ("v", r#"{"{\\"abc  \\"}"}"#, r#"{"{abc}"}"#),
        ("v2", r#"{"{\\"abc  \\"}"}"#, r#"{"{abc}"}"#),
        ("c", r#"{"{a}"}"#, r#"{"{\"a  \"}"}"#),
        ("d", r#"{"{1 day 2:00}"}"#, r#"{"{\"1 day\"}"}"#),
    ] {
        c.batch_execute("TRUNCATE t").expect("truncate");
        assert_eq!(copy_in(&mut c, &format!("COPY t ({column}) FROM STDIN"), &format!("{value}\n")).expect("copy"), 1, "{value}");
        assert_eq!(texts(&mut c, &format!("SELECT {column}::text FROM t")), [[Some(stored.to_owned())]], "{value}");
    }
    for (column, value, code) in [
        ("v", r#"{"{abcd}"}"#, "22001"),
        ("v", r#"{{"{ab}"},{"{abcd}"}}"#, "22001"),
        ("v2", r#"{"{abcd}"}"#, "22001"),
        ("n", r#"{"{12345.6}"}"#, "22003"),
    ] {
        let e = expect_code(copy_in(&mut c, &format!("COPY t ({column}) FROM STDIN"), &format!("{value}\n")), code);
        assert_eq!(copy_context(&e), Some(&*format!("COPY t, line 1, column {column}: \"{value}\"")));
    }
    expect_code(copy_in(&mut c, "COPY t (vaa) FROM STDIN", "{\"{\\\\\"{abcd}\\\\\"}\"}\n"), "22001");
    // Binary input is cut the same way. The data names the element type by its OID.
    let na = c.query_one("SELECT 'na'::regtype::oid", &[]).expect("oid").get::<_, u32>(0);
    let array = |elem: u32, item: &[u8]| {
        // One dimension, no nulls, the element type, one element from 1, its length.
        let len = u32::try_from(item.len()).expect("length");
        [1, 0, elem, 1, 1, len].iter().flat_map(|n| n.to_be_bytes()).chain(item.iter().copied()).collect::<Vec<u8>>()
    };
    // `numeric` 1.26: two digits, weight 0, positive, scale 2.
    let digits: Vec<u8> = [2u16, 0, 0, 2, 1, 2600].iter().flat_map(|n| n.to_be_bytes()).collect();
    let value = array(na, &array(1700, &digits));
    let mut data = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0\0\x01".to_vec();
    data.extend(u32::try_from(value.len()).expect("length").to_be_bytes());
    data.extend(value);
    data.extend([0xff, 0xff]);
    c.batch_execute("TRUNCATE t").expect("truncate");
    assert_eq!(copy_in_bytes(&mut c, "COPY t (n) FROM STDIN (FORMAT binary)", &data).expect("binary"), 1);
    assert_eq!(texts(&mut c, "SELECT n::text FROM t"), [[Some(r#"{"{1.3}"}"#.to_owned())]]);
    // Binary output is what binary input reads.
    let mut copied = Vec::new();
    std::io::Read::read_to_end(&mut c.copy_out("COPY t (n) TO STDOUT (FORMAT binary)").expect("copy out"), &mut copied).expect("read");
    let stored: Vec<u8> = [2u16, 0, 0, 1, 1, 3000].iter().flat_map(|n| n.to_be_bytes()).collect();
    let value = array(na, &array(1700, &stored));
    assert!(copied.windows(value.len()).any(|w| w == value), "{copied:?}");
    // ON_ERROR ignore skips a refused row, and WHERE sees the rounded value.
    let rows = "{\"{12345.6}\"}\n{\"{1.26}\"}\n";
    let sql = "COPY t (n) FROM STDIN (ON_ERROR ignore) WHERE n[1] = '{1.3}'";
    assert_eq!(copy_in(&mut c, sql, rows).expect("ignore"), 1);
}

/// Arrays with other lower bounds, stacked by `ARRAY(SELECT ...)`, `array_agg` and `ARRAY[...]`, keep them in the binary format.
#[test]
fn binary_output_of_stacked_arrays_with_lower_bounds() {
    let (_srv, mut c) = setup();
    for sql in [
        "SELECT ARRAY(SELECT '[0:1]={1,2}'::int[])",
        "SELECT array_agg(x) FROM (VALUES ('[0:1]={1,2}'::int[])) v (x)",
        "SELECT ARRAY['[0:1]={1,2}'::int[]]",
    ] {
        let mut data = Vec::new();
        c.copy_out(&format!("COPY ({sql}) TO STDOUT (FORMAT binary)")).expect("binary out").read_to_end(&mut data).expect("read");
        // Two dimensions of `int4` (OID 23) without NULLs, each a length and a lower bound; then the elements with their sizes.
        let array: Vec<u8> = [2i32, 0, 23, 1, 1, 2, 0, 4, 1, 4, 2].iter().flat_map(|n| n.to_be_bytes()).collect();
        let mut expected = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
        expected.extend_from_slice(&1i16.to_be_bytes());
        expected.extend_from_slice(&44i32.to_be_bytes());
        expected.extend_from_slice(&array);
        expected.extend_from_slice(&(-1i16).to_be_bytes());
        assert_eq!(data, expected, "{sql}");
    }
}

/// An empty vector cast to an array has one dimension of length 0 in the binary format, where `{}` has none (#831).
#[test]
fn binary_output_of_an_empty_array_with_a_dimension() {
    let (_srv, mut c) = setup();
    for (sql, array) in [
        ("SELECT '{}'::int2[]", &[0i32, 0, 21][..]),
        ("SELECT ''::int2vector::int2[]", &[1, 0, 21, 0, 0]),
        ("SELECT ARRAY[''::int2vector::int2[]]", &[2, 0, 21, 1, 1, 0, 0]),
    ] {
        let mut data = Vec::new();
        c.copy_out(&format!("COPY ({sql}) TO STDOUT (FORMAT binary)")).expect("binary out").read_to_end(&mut data).expect("read");
        let array: Vec<u8> = array.iter().flat_map(|n| n.to_be_bytes()).collect();
        let mut expected = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0".to_vec();
        expected.extend_from_slice(&1i16.to_be_bytes());
        expected.extend_from_slice(&i32::try_from(array.len()).expect("small").to_be_bytes());
        expected.extend_from_slice(&array);
        expected.extend_from_slice(&(-1i16).to_be_bytes());
        assert_eq!(data, expected, "{sql}");
    }
}
