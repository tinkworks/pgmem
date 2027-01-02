//! Declarative partitioning: routing, partition constraints, row movement, sub-partitions,
//! ON CONFLICT, foreign keys to partitioned tables, COPY, ATTACH / DETACH and the catalogs.

use crate::support::{expect_code, message, setup, text_value, texts};

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

fn schema(c: &mut postgres::Client) {
    c.batch_execute(
        "CREATE TABLE ev (id int NOT NULL, region text NOT NULL, at date NOT NULL, v int DEFAULT 7, PRIMARY KEY (id, region, at))
           PARTITION BY LIST (region);
         CREATE TABLE ev_eu PARTITION OF ev FOR VALUES IN ('eu') PARTITION BY RANGE (at);
         CREATE TABLE ev_eu_24 PARTITION OF ev_eu FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
         CREATE TABLE ev_eu_25 PARTITION OF ev_eu FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
         CREATE TABLE ev_us PARTITION OF ev FOR VALUES IN ('us')",
    )
    .expect("schema");
}

#[test]
fn routing_and_constraints() {
    let (_db, mut c) = setup();
    schema(&mut c);
    assert_eq!(
        rows(
            &mut c,
            "INSERT INTO ev (id, region, at) VALUES (1, 'eu', '2024-03-01'), (2, 'us', '2024-03-01'), (3, 'eu', '2025-03-01') RETURNING tableoid::regclass::text, id::text, v::text"
        ),
        [["ev_eu_24", "1", "7"], ["ev_us", "2", "7"], ["ev_eu_25", "3", "7"]]
    );
    let e = expect_code(c.batch_execute("INSERT INTO ev VALUES (4, 'eu', '2027-03-01')"), "23514");
    assert_eq!(message(&e), "no partition of relation \"ev_eu\" found for row");
    let e = expect_code(c.batch_execute("INSERT INTO ev VALUES (4, 'mars', '2024-03-01')"), "23514");
    assert_eq!(message(&e), "no partition of relation \"ev\" found for row");
    let e = expect_code(c.batch_execute("INSERT INTO ev_us VALUES (4, 'eu', '2024-03-01')"), "23514");
    assert_eq!(message(&e), "new row for relation \"ev_us\" violates partition constraint");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM ev"), [["3"]]);
    assert_eq!(rows(&mut c, "SELECT string_agg(id::text, ',' ORDER BY id) FROM ev_eu"), [["1,3"]]);
    // Moving rows between partitions, through the partitioned table.
    assert_eq!(rows(&mut c, "UPDATE ev SET region = 'us' WHERE id = 3 RETURNING tableoid::regclass::text, id::text"), [["ev_us", "3"]]);
    assert_eq!(
        rows(
            &mut c,
            "UPDATE ev SET at = '2025-06-01' WHERE id = 1
             RETURNING tableoid::regclass::text, old.tableoid::regclass::text, new.tableoid::regclass::text"
        ),
        [["ev_eu_25", "ev_eu_24", "ev_eu_25"]]
    );
    let e = expect_code(c.batch_execute("UPDATE ev_us SET region = 'eu'"), "23514");
    assert_eq!(message(&e), "new row for relation \"ev_us\" violates partition constraint");
    // Unique keys are per partition and named after it.
    let e = expect_code(c.batch_execute("INSERT INTO ev VALUES (2, 'us', '2024-03-01')"), "23505");
    assert_eq!(message(&e), "duplicate key value violates unique constraint \"ev_us_pkey\"");
    assert_eq!(
        rows(
            &mut c,
            "INSERT INTO ev VALUES (2, 'us', '2024-03-01', 99) ON CONFLICT (id, region, at) DO UPDATE SET v = EXCLUDED.v RETURNING v::text"
        ),
        [["99"]]
    );
    let mut deleted = rows(&mut c, "DELETE FROM ev WHERE region = 'us' RETURNING tableoid::regclass::text, id::text");
    deleted.sort();
    assert_eq!(deleted, [["ev_us", "2"], ["ev_us", "3"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE ev ADD UNIQUE (v)"), "0A000");
    assert_eq!(message(&e), "unique constraint on partitioned table must include all partitioning columns");
}

#[test]
fn catalogs_and_ddl() {
    let (_db, mut c) = setup();
    schema(&mut c);
    assert_eq!(
        rows(
            &mut c,
            "SELECT relname::text, relkind::text, relispartition::text, coalesce(pg_get_expr(relpartbound, oid), '-') FROM pg_class WHERE relname LIKE 'ev%' AND relkind IN ('r', 'p') ORDER BY 1"
        ),
        [
            ["ev", "p", "false", "-"],
            ["ev_eu", "p", "true", "FOR VALUES IN ('eu')"],
            ["ev_eu_24", "r", "true", "FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')"],
            ["ev_eu_25", "r", "true", "FOR VALUES FROM ('2025-01-01') TO ('2026-01-01')"],
            ["ev_us", "r", "true", "FOR VALUES IN ('us')"],
        ]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_partkeydef('ev'::regclass), pg_get_partkeydef('ev_eu'::regclass)"),
        [["LIST (region)", "RANGE (at)"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT relid::text, coalesce(parentrelid::text, '-'), isleaf::text, level::text FROM pg_partition_tree('ev') ORDER BY level, relid::text"
        ),
        [
            ["ev", "-", "false", "0"],
            ["ev_eu", "ev", "false", "1"],
            ["ev_us", "ev", "true", "1"],
            ["ev_eu_24", "ev_eu", "true", "2"],
            ["ev_eu_25", "ev_eu", "true", "2"]
        ]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_partition_root('ev_eu_24')::text, pg_partition_ancestors('ev_eu_24')::text"),
        [["ev", "ev_eu_24"], ["ev", "ev_eu"], ["ev", "ev"]]
    );
    let e = expect_code(c.batch_execute("CREATE TABLE ev_x PARTITION OF ev FOR VALUES IN ('us', 'ca')"), "42P17");
    assert_eq!(message(&e), "partition \"ev_x\" would overlap partition \"ev_us\"");
    let e = expect_code(c.batch_execute("CREATE TABLE ev_x PARTITION OF ev_eu FOR VALUES IN ('x')"), "42P16");
    assert_eq!(message(&e), "invalid bound specification for a range partition");
    // New columns and indexes reach the partitions.
    c.batch_execute("ALTER TABLE ev ADD COLUMN note text DEFAULT 'n'; CREATE INDEX ev_v_idx ON ev (v)").expect("alter");
    c.batch_execute("INSERT INTO ev (id, region, at) VALUES (5, 'eu', '2024-04-04')").expect("insert");
    assert_eq!(rows(&mut c, "SELECT note FROM ev_eu_24"), [["n"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_indexes WHERE tablename = 'ev_us' AND indexdef LIKE '%(v)'"), [["1"]]);
    // DETACH makes a standalone table; ATTACH checks columns and existing rows.
    c.batch_execute("ALTER TABLE ev DETACH PARTITION ev_us").expect("detach");
    assert_eq!(rows(&mut c, "SELECT relispartition::text FROM pg_class WHERE relname = 'ev_us'"), [["false"]]);
    c.batch_execute("INSERT INTO ev_us VALUES (6, 'ca', '2024-01-01')").expect("standalone insert");
    let e = expect_code(c.batch_execute("ALTER TABLE ev ATTACH PARTITION ev_us FOR VALUES IN ('us')"), "23514");
    assert_eq!(message(&e), "partition constraint of relation \"ev_us\" is violated by some row");
    c.batch_execute("DELETE FROM ev_us; ALTER TABLE ev ATTACH PARTITION ev_us FOR VALUES IN ('us')").expect("attach");
    c.batch_execute("TRUNCATE ev").expect("truncate");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM ev"), [["0"]]);
    c.batch_execute("DROP TABLE ev").expect("drop");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_class WHERE relname LIKE 'ev%'"), [["0"]]);
}

#[test]
fn hash_partitions_foreign_keys_and_copy() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE acct (id int PRIMARY KEY) PARTITION BY HASH (id);
         CREATE TABLE acct0 PARTITION OF acct FOR VALUES WITH (MODULUS 4, REMAINDER 0);
         CREATE TABLE acct1 PARTITION OF acct FOR VALUES WITH (MODULUS 4, REMAINDER 1);
         CREATE TABLE acct2 PARTITION OF acct FOR VALUES WITH (MODULUS 4, REMAINDER 2);
         CREATE TABLE acct3 PARTITION OF acct FOR VALUES WITH (MODULUS 4, REMAINDER 3);
         INSERT INTO acct SELECT generate_series(1, 12);
         CREATE TABLE txn (acct int REFERENCES acct, amount int)",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT tableoid::regclass::text, string_agg(id::text, ',' ORDER BY id) FROM acct GROUP BY 1 ORDER BY 1"),
        [["acct0", "1,12"], ["acct1", "3,5,8,9,11"], ["acct2", "2"], ["acct3", "4,6,7,10"]]
    );
    c.batch_execute("INSERT INTO txn VALUES (5, 10)").expect("fk to a partitioned table");
    let e = expect_code(c.batch_execute("INSERT INTO txn VALUES (50, 10)"), "23503");
    assert_eq!(message(&e), "insert or update on table \"txn\" violates foreign key constraint \"txn_acct_fkey\"");
    expect_code(c.batch_execute("DELETE FROM acct WHERE id = 5"), "23503");
    let mut w = c.copy_in("COPY acct FROM STDIN").expect("copy in");
    std::io::Write::write_all(&mut w, b"13\n14\n").expect("write");
    assert_eq!(w.finish().expect("finish"), 2);
    assert_eq!(rows(&mut c, "SELECT tableoid::regclass::text FROM acct WHERE id >= 13 ORDER BY id"), [["acct2"], ["acct0"]]);
    let e = expect_code(c.batch_execute("COPY acct TO STDOUT"), "42809");
    assert_eq!(message(&e), "cannot copy from partitioned table \"acct\"");
}

/// Each index on the tables of `like`: name, relkind, relispartition, indisvalid, parent index.
fn index_state(c: &mut postgres::Client, like: &str) -> Vec<Vec<String>> {
    rows(
        c,
        &format!(
            "SELECT c.relname::text, c.relkind::text, c.relispartition::text, i.indisvalid::text,
                    coalesce((SELECT inhparent::regclass::text FROM pg_inherits WHERE inhrelid = c.oid), '-')
               FROM pg_class c JOIN pg_index i ON i.indexrelid = c.oid
              WHERE c.relnamespace = 'public'::regnamespace AND c.relname LIKE '{like}' ORDER BY 1"
        ),
    )
}

fn detail(e: &postgres::Error) -> Option<String> {
    e.as_db_error().and_then(|d| d.detail()).map(str::to_owned)
}

#[test]
fn create_index_on_only_and_attach_partition() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE m (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10);
         CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (10) TO (20);
         CREATE INDEX mi ON ONLY m (b)",
    )
    .expect("on only");
    assert_eq!(index_state(&mut c, "m%"), [["mi", "I", "false", "false", "-"]]);
    assert_eq!(rows(&mut c, "SELECT pg_get_indexdef('mi'::regclass)"), [["CREATE INDEX mi ON ONLY public.m USING btree (b)"]]);
    c.batch_execute("CREATE INDEX m1i ON m1 (b); ALTER INDEX mi ATTACH PARTITION m1i").expect("attach");
    assert_eq!(index_state(&mut c, "m%"), [["m1i", "i", "true", "true", "mi"], ["mi", "I", "false", "false", "-"]]);
    // Attaching again to the same parent is a no-op.
    c.batch_execute("ALTER INDEX mi ATTACH PARTITION m1i").expect("reattach");
    let e = {
        c.batch_execute("CREATE INDEX m2a ON m2 (a)").expect("m2a");
        expect_code(c.batch_execute("ALTER INDEX mi ATTACH PARTITION m2a"), "42P17")
    };
    assert_eq!(message(&e), "cannot attach index \"m2a\" as a partition of index \"mi\"");
    assert_eq!(detail(&e).as_deref(), Some("The index definitions do not match."));
    let e = {
        c.batch_execute("CREATE INDEX m1j ON m1 (b)").expect("m1j");
        expect_code(c.batch_execute("ALTER INDEX mi ATTACH PARTITION m1j"), "55000")
    };
    assert_eq!(message(&e), "cannot attach index \"m1j\" as a partition of index \"mi\"");
    assert_eq!(detail(&e).as_deref(), Some("Another index is already attached for partition \"m1\"."));
    let e = expect_code(c.batch_execute("ALTER INDEX mi ATTACH PARTITION mi"), "55000");
    assert_eq!(detail(&e).as_deref(), Some("Index \"mi\" is not an index on any partition of table \"m\"."));
    let e = expect_code(c.batch_execute("ALTER INDEX m ATTACH PARTITION m1i"), "42809");
    assert_eq!(message(&e), "\"m\" is not an index");
    let e = expect_code(c.batch_execute("ALTER INDEX m1i ATTACH PARTITION m1i"), "42809");
    assert_eq!(message(&e), "ALTER action ATTACH PARTITION cannot be performed on relation \"m1i\"");
    let e = expect_code(c.batch_execute("ALTER INDEX mi ATTACH PARTITION m1"), "42P17");
    assert_eq!(message(&e), "\"m1\" is not an index");
    expect_code(c.batch_execute("ALTER INDEX mi ATTACH PARTITION nope"), "42P01");
    let e = expect_code(c.batch_execute("DROP INDEX m1i"), "2BP01");
    assert_eq!(message(&e), "cannot drop index m1i because index mi requires it");
    // The last partition's index makes the parent valid.
    c.batch_execute("CREATE INDEX m2i ON m2 (b); ALTER INDEX mi ATTACH PARTITION m2i").expect("attach m2i");
    assert_eq!(rows(&mut c, "SELECT indisvalid::text FROM pg_index WHERE indexrelid = 'mi'::regclass"), [["true"]]);
    assert_eq!(
        rows(&mut c, "SELECT relid::text, coalesce(parentrelid::text, '-'), isleaf::text, level::text FROM pg_partition_tree('mi')"),
        [["mi", "-", "false", "0"], ["m1i", "mi", "true", "1"], ["m2i", "mi", "true", "1"]]
    );
    assert_eq!(rows(&mut c, "SELECT relid::text FROM pg_partition_ancestors('m1i')"), [["m1i"], ["mi"]]);
    assert_eq!(rows(&mut c, "SELECT pg_partition_root('m2i')::text"), [["mi"]]);
    // Dropping the parent drops the attached indexes, not the others.
    c.batch_execute("DROP INDEX mi").expect("drop parent");
    assert_eq!(
        rows(&mut c, "SELECT relname::text FROM pg_class WHERE relname LIKE 'm%' AND relkind IN ('i', 'I') ORDER BY 1"),
        [["m1j"], ["m2a"]]
    );
    // ON ONLY on a partitioned table without partitions is valid; on a plain table it is a plain index.
    c.batch_execute("CREATE TABLE e (a int) PARTITION BY LIST (a); CREATE INDEX ei ON ONLY e (a); CREATE TABLE t (a int); CREATE INDEX ti ON ONLY t (a)")
        .expect("empty");
    assert_eq!(index_state(&mut c, "%i"), [["ei", "I", "false", "true", "-"], ["ti", "i", "false", "true", "-"]]);
}

#[test]
fn partitioned_index_hierarchies() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20) PARTITION BY LIST (b);
         CREATE TABLE p21 PARTITION OF p2 FOR VALUES IN (1);
         CREATE TABLE p22 PARTITION OF p2 FOR VALUES IN (2);
         CREATE INDEX mine ON p1 (b);
         CREATE INDEX mine2 ON p1 (b);
         CREATE INDEX ON p (b)",
    )
    .expect("schema");
    // A regular CREATE INDEX adopts one matching index per partition and creates the rest.
    assert_eq!(
        index_state(&mut c, "%"),
        [
            ["mine", "i", "true", "true", "p_b_idx"],
            ["mine2", "i", "false", "true", "-"],
            ["p21_b_idx", "i", "true", "true", "p2_b_idx"],
            ["p22_b_idx", "i", "true", "true", "p2_b_idx"],
            ["p2_b_idx", "I", "true", "true", "p_b_idx"],
            ["p_b_idx", "I", "false", "true", "-"],
        ]
    );
    // Validity propagates up a multi-level hierarchy once every level is complete.
    c.batch_execute(
        "CREATE INDEX q ON ONLY p (a);
         CREATE INDEX q2 ON ONLY p2 (a);
         ALTER INDEX q ATTACH PARTITION q2;
         CREATE INDEX q1 ON p1 (a);
         ALTER INDEX q ATTACH PARTITION q1;
         CREATE INDEX q21 ON p21 (a);
         ALTER INDEX q2 ATTACH PARTITION q21",
    )
    .expect("levels");
    let e = {
        c.batch_execute("CREATE INDEX r0 ON ONLY p (a)").expect("r0");
        expect_code(c.batch_execute("ALTER INDEX r0 ATTACH PARTITION q2"), "55000")
    };
    assert_eq!(detail(&e).as_deref(), Some("Index \"q2\" is already attached to another index."));
    c.batch_execute("DROP INDEX r0").expect("drop r0");
    assert_eq!(
        index_state(&mut c, "q%"),
        [
            ["q", "I", "false", "false", "-"],
            ["q1", "i", "true", "true", "q"],
            ["q2", "I", "true", "false", "q"],
            ["q21", "i", "true", "true", "q2"],
        ]
    );
    c.batch_execute("CREATE INDEX q22 ON p22 (a); ALTER INDEX q2 ATTACH PARTITION q22").expect("q22");
    assert_eq!(
        rows(&mut c, "SELECT indisvalid::text FROM pg_index WHERE indexrelid IN ('q'::regclass, 'q2'::regclass)"),
        [["true"], ["true"]]
    );
    // ATTACH PARTITION adopts a matching index and creates the missing ones; DETACH unlinks them.
    c.batch_execute(
        "CREATE TABLE p3 (a int, b int); CREATE INDEX p3b ON p3 (b); ALTER TABLE p ATTACH PARTITION p3 FOR VALUES FROM (20) TO (30)",
    )
    .expect("attach");
    assert_eq!(index_state(&mut c, "p3%"), [["p3_a_idx", "i", "true", "true", "q"], ["p3b", "i", "true", "true", "p_b_idx"]]);
    c.batch_execute("ALTER TABLE p DETACH PARTITION p3").expect("detach");
    assert_eq!(index_state(&mut c, "p3%"), [["p3_a_idx", "i", "false", "true", "-"], ["p3b", "i", "false", "true", "-"]]);
    c.batch_execute("DROP INDEX p3b").expect("detached index drops");
    // A new partition gets an attached copy of an invalid parent index, which stays invalid.
    c.batch_execute("CREATE INDEX r ON ONLY p (a, b); CREATE TABLE p4 PARTITION OF p FOR VALUES FROM (40) TO (50)").expect("p4");
    assert_eq!(index_state(&mut c, "p4_a_b_idx"), [["p4_a_b_idx", "i", "true", "true", "r"]]);
    assert_eq!(rows(&mut c, "SELECT indisvalid::text FROM pg_index WHERE indexrelid = 'r'::regclass"), [["false"]]);
    // Two identical parent indexes get one partition index each.
    c.batch_execute("CREATE TABLE x (a int) PARTITION BY LIST (a); CREATE TABLE x1 PARTITION OF x FOR VALUES IN (1); CREATE INDEX ON x (a); CREATE INDEX ON x (a)")
        .expect("dupes");
    assert_eq!(
        index_state(&mut c, "x%"),
        [
            ["x1_a_idx", "i", "true", "true", "x_a_idx"],
            ["x1_a_idx1", "i", "true", "true", "x_a_idx1"],
            ["x_a_idx", "I", "false", "true", "-"],
            ["x_a_idx1", "I", "false", "true", "-"],
        ]
    );
}

#[test]
fn partitioned_key_indexes_are_attached() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE u (a int NOT NULL, b int NOT NULL, PRIMARY KEY (a)) PARTITION BY RANGE (a);
         CREATE TABLE u1 PARTITION OF u FOR VALUES FROM (0) TO (10);
         ALTER TABLE u ADD CONSTRAINT u_ab UNIQUE (a, b);
         CREATE TABLE u2 (a int NOT NULL, b int NOT NULL);
         ALTER TABLE u ATTACH PARTITION u2 FOR VALUES FROM (10) TO (20)",
    )
    .expect("schema");
    assert_eq!(
        index_state(&mut c, "u%"),
        [
            ["u1_a_b_key", "i", "true", "true", "u_ab"],
            ["u1_pkey", "i", "true", "true", "u_pkey"],
            ["u2_a_b_key", "i", "true", "true", "u_ab"],
            ["u2_pkey", "i", "true", "true", "u_pkey"],
            ["u_ab", "I", "false", "true", "-"],
            ["u_pkey", "I", "false", "true", "-"],
        ]
    );
    let e = expect_code(c.batch_execute("CREATE UNIQUE INDEX u_a ON ONLY u (a); ALTER INDEX u_a ATTACH PARTITION u1_pkey"), "55000");
    assert_eq!(detail(&e).as_deref(), Some("Index \"u1_pkey\" is already attached to another index."));
    let e = expect_code(c.batch_execute("DROP INDEX u1_pkey"), "2BP01");
    assert_eq!(message(&e), "cannot drop index u1_pkey because index u_pkey requires it");
}

fn hint(e: &postgres::Error) -> String {
    e.as_db_error().and_then(|d| d.hint()).unwrap_or_default().to_owned()
}

fn trigger_schema(c: &mut postgres::Client) {
    c.batch_execute(
        "CREATE TABLE log (n serial, name text, lvl text, tab text, op text, v text);
         CREATE FUNCTION lg() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             INSERT INTO log (name, lvl, tab, op, v) VALUES (TG_NAME, TG_LEVEL, TG_TABLE_NAME, TG_OP, CASE WHEN TG_LEVEL = 'ROW' AND TG_OP <> 'DELETE' THEN NEW.v END);
             IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
             RETURN NEW;
           END $$;
         CREATE FUNCTION bang() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v || '!' || TG_TABLE_NAME; RETURN NEW; END $$;
         CREATE TABLE pt (id int, v text) PARTITION BY RANGE (id);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (100) PARTITION BY RANGE (id);
         CREATE TABLE pt21 PARTITION OF pt2 FOR VALUES FROM (10) TO (50)",
    )
    .expect("trigger schema");
}

/// (table, trigger, parent trigger's table, tgenabled) of the triggers on pt*.
fn pt_triggers(c: &mut postgres::Client) -> Vec<Vec<String>> {
    rows(
        c,
        "SELECT t.tgrelid::regclass::text, t.tgname::text, coalesce((SELECT p.tgrelid::regclass::text FROM pg_trigger p WHERE p.oid = t.tgparentid), '-'), t.tgenabled::text
           FROM pg_trigger t WHERE t.tgrelid::regclass::text LIKE 'pt%' ORDER BY 1, 2",
    )
}

#[test]
fn row_triggers_clone_to_partitions_and_fire_on_the_leaf() {
    let (_db, mut c) = setup();
    trigger_schema(&mut c);
    c.batch_execute(
        "CREATE TRIGGER b BEFORE INSERT ON pt FOR EACH ROW EXECUTE FUNCTION bang();
         CREATE TRIGGER r AFTER INSERT OR UPDATE OR DELETE ON pt FOR EACH ROW EXECUTE FUNCTION lg();
         CREATE TRIGGER s AFTER INSERT OR UPDATE OR DELETE ON pt FOR EACH STATEMENT EXECUTE FUNCTION lg();
         CREATE TRIGGER ls AFTER INSERT OR UPDATE OR DELETE ON pt1 FOR EACH STATEMENT EXECUTE FUNCTION lg()",
    )
    .expect("triggers");
    // Row triggers are cloned to every partition, sub-partitions included; statement triggers stay.
    assert_eq!(
        pt_triggers(&mut c),
        [
            ["pt", "b", "-", "O"],
            ["pt", "r", "-", "O"],
            ["pt", "s", "-", "O"],
            ["pt1", "b", "pt", "O"],
            ["pt1", "ls", "-", "O"],
            ["pt1", "r", "pt", "O"],
            ["pt2", "b", "pt", "O"],
            ["pt2", "r", "pt", "O"],
            ["pt21", "b", "pt2", "O"],
            ["pt21", "r", "pt2", "O"],
        ]
    );
    // Row triggers fire once per row on the leaf; the parent's statement trigger fires once and
    // the leaf's statement triggers do not fire for statements on the parent.
    c.batch_execute(
        "INSERT INTO pt VALUES (1, 'a'), (11, 'b');
         UPDATE pt SET v = 'c' WHERE id = 11;
         DELETE FROM pt WHERE id = 1;
         INSERT INTO pt1 VALUES (2, 'x')",
    )
    .expect("dml");
    assert_eq!(
        rows(&mut c, "SELECT name, lvl, tab, op, coalesce(v, '-') FROM log ORDER BY n"),
        [
            ["r", "ROW", "pt1", "INSERT", "a!pt1"],
            ["r", "ROW", "pt21", "INSERT", "b!pt21"],
            ["s", "STATEMENT", "pt", "INSERT", "-"],
            ["r", "ROW", "pt21", "UPDATE", "c"],
            ["s", "STATEMENT", "pt", "UPDATE", "-"],
            ["r", "ROW", "pt1", "DELETE", "-"],
            ["s", "STATEMENT", "pt", "DELETE", "-"],
            ["r", "ROW", "pt1", "INSERT", "x!pt1"],
            ["ls", "STATEMENT", "pt1", "INSERT", "-"],
        ]
    );
    // Partitions created later get clones too, with the parent trigger's enabled state.
    c.batch_execute("ALTER TABLE pt DISABLE TRIGGER r; CREATE TABLE pt3 PARTITION OF pt FOR VALUES FROM (100) TO (200)").expect("pt3");
    assert_eq!(
        rows(&mut c, "SELECT tgname::text, tgenabled::text FROM pg_trigger WHERE tgrelid = 'pt3'::regclass ORDER BY 1"),
        [["b", "O"], ["r", "D"]]
    );
}

#[test]
fn partition_trigger_clones_follow_their_parent() {
    let (_db, mut c) = setup();
    trigger_schema(&mut c);
    c.batch_execute("CREATE TRIGGER r AFTER INSERT ON pt FOR EACH ROW EXECUTE FUNCTION lg()").expect("trigger");
    // A clone cannot be dropped, renamed or replaced by itself.
    let e = expect_code(c.batch_execute("DROP TRIGGER r ON pt1"), "2BP01");
    assert_eq!(message(&e), "cannot drop trigger r on table pt1 because trigger r on table pt requires it");
    assert_eq!(hint(&e), "You can drop trigger r on table pt instead.");
    let e = expect_code(c.batch_execute("DROP TRIGGER r ON pt21"), "2BP01");
    assert_eq!(message(&e), "cannot drop trigger r on table pt21 because trigger r on table pt2 requires it");
    let e = expect_code(c.batch_execute("ALTER TRIGGER r ON pt1 RENAME TO q"), "0A000");
    assert_eq!(message(&e), "cannot rename trigger \"r\" on table \"pt1\"");
    assert_eq!(hint(&e), "Rename the trigger on the partitioned table \"pt\" instead.");
    let e = expect_code(c.batch_execute("CREATE OR REPLACE TRIGGER r AFTER INSERT ON pt1 FOR EACH ROW EXECUTE FUNCTION lg()"), "42710");
    assert_eq!(message(&e), "trigger \"r\" for relation \"pt1\" is an internal or a child trigger");
    // A partition's own trigger with the name blocks creating (or renaming) the parent's.
    c.batch_execute("CREATE TRIGGER q AFTER INSERT ON pt21 FOR EACH ROW EXECUTE FUNCTION lg()").expect("own trigger");
    let e = expect_code(c.batch_execute("CREATE TRIGGER q AFTER INSERT ON pt FOR EACH ROW EXECUTE FUNCTION lg()"), "42710");
    assert_eq!(message(&e), "trigger \"q\" for relation \"pt21\" already exists");
    let e = expect_code(c.batch_execute("ALTER TRIGGER r ON pt RENAME TO q"), "42710");
    assert_eq!(message(&e), "trigger \"q\" for relation \"pt21\" already exists");
    // RENAME and ENABLE / DISABLE on the parent recurse to the clones only.
    c.batch_execute("ALTER TRIGGER r ON pt RENAME TO t; ALTER TABLE pt DISABLE TRIGGER ALL").expect("rename, disable");
    assert_eq!(
        pt_triggers(&mut c),
        [["pt", "t", "-", "D"], ["pt1", "t", "pt", "D"], ["pt2", "t", "pt", "D"], ["pt21", "q", "-", "O"], ["pt21", "t", "pt2", "D"]]
    );
    c.batch_execute("ALTER TABLE pt1 ENABLE TRIGGER t; ALTER TABLE pt ENABLE ALWAYS TRIGGER t").expect("enable");
    assert_eq!(
        pt_triggers(&mut c),
        [["pt", "t", "-", "A"], ["pt1", "t", "pt", "A"], ["pt2", "t", "pt", "A"], ["pt21", "q", "-", "O"], ["pt21", "t", "pt2", "A"]]
    );
    // CREATE OR REPLACE on the parent replaces the clones.
    c.batch_execute("CREATE OR REPLACE TRIGGER t BEFORE INSERT ON pt FOR EACH ROW EXECUTE FUNCTION bang()").expect("replace");
    assert_eq!(rows(&mut c, "SELECT DISTINCT tgtype::text FROM pg_trigger WHERE tgname = 't'"), [["7"]]);
    // DETACH drops the clones of the partition and its sub-partitions; ATTACH clones again.
    c.batch_execute("ALTER TABLE pt DETACH PARTITION pt2").expect("detach");
    assert_eq!(pt_triggers(&mut c), [["pt", "t", "-", "O"], ["pt1", "t", "pt", "O"], ["pt21", "q", "-", "O"]]);
    c.batch_execute("ALTER TABLE pt ATTACH PARTITION pt2 FOR VALUES FROM (10) TO (100)").expect("attach");
    assert_eq!(
        pt_triggers(&mut c),
        [["pt", "t", "-", "O"], ["pt1", "t", "pt", "O"], ["pt2", "t", "pt", "O"], ["pt21", "q", "-", "O"], ["pt21", "t", "pt2", "O"]]
    );
    // DROP TRIGGER on the parent drops the clones.
    c.batch_execute("DROP TRIGGER t ON pt").expect("drop");
    assert_eq!(pt_triggers(&mut c), [["pt21", "q", "-", "O"]]);
}

#[test]
fn attached_partition_gets_clones_mapped_by_column_name() {
    let (_db, mut c) = setup();
    trigger_schema(&mut c);
    c.batch_execute(
        "CREATE TRIGGER u AFTER INSERT OR UPDATE OF v ON pt FOR EACH ROW EXECUTE FUNCTION lg('x');
         CREATE TRIGGER w AFTER INSERT ON pt FOR EACH ROW WHEN (NEW.id > 150) EXECUTE FUNCTION lg();
         CREATE TABLE pt3 (v text, id int);
         CREATE TRIGGER own AFTER INSERT ON pt3 FOR EACH ROW EXECUTE FUNCTION lg();
         ALTER TABLE pt ATTACH PARTITION pt3 FOR VALUES FROM (100) TO (200)",
    )
    .expect("attach");
    assert_eq!(
        rows(
            &mut c,
            "SELECT tgname::text, (tgparentid <> 0)::text, coalesce(tgattr[0]::text, '-'), pg_get_triggerdef(oid) FROM pg_trigger WHERE tgrelid = 'pt3'::regclass AND tgname <> 'w' ORDER BY 1"
        ),
        [
            ["own", "false", "-", "CREATE TRIGGER own AFTER INSERT ON public.pt3 FOR EACH ROW EXECUTE FUNCTION lg()"],
            ["u", "true", "1", "CREATE TRIGGER u AFTER INSERT OR UPDATE OF v ON public.pt3 FOR EACH ROW EXECUTE FUNCTION lg('x')"],
        ]
    );
    c.batch_execute(
        "INSERT INTO pt VALUES (150, 'z'); UPDATE pt SET id = 151 WHERE id = 150; UPDATE pt SET v = 'y' WHERE id = 151;
         INSERT INTO pt VALUES (160, 'q')",
    )
    .expect("dml");
    assert_eq!(
        rows(&mut c, "SELECT name, tab, op, v FROM log ORDER BY n"),
        [
            ["own", "pt3", "INSERT", "z"],
            ["u", "pt3", "INSERT", "z"],
            ["u", "pt3", "UPDATE", "y"],
            ["own", "pt3", "INSERT", "q"],
            ["u", "pt3", "INSERT", "q"],
            ["w", "pt3", "INSERT", "q"]
        ]
    );
    // A clone that collides with a trigger of the table being attached fails the ATTACH.
    c.batch_execute("CREATE TABLE pt4 (id int, v text); CREATE TRIGGER u AFTER INSERT ON pt4 FOR EACH ROW EXECUTE FUNCTION lg()")
        .expect("pt4");
    let e = expect_code(c.batch_execute("ALTER TABLE pt ATTACH PARTITION pt4 FOR VALUES FROM (200) TO (300)"), "42710");
    assert_eq!(message(&e), "trigger \"u\" for relation \"pt4\" already exists");
    assert_eq!(rows(&mut c, "SELECT relispartition::text FROM pg_class WHERE relname = 'pt4'"), [["false"]]);
    // Triggers on plain tables are unaffected.
    c.batch_execute(
        "CREATE TABLE plain (id int, v text);
         CREATE TRIGGER p AFTER INSERT ON plain FOR EACH ROW EXECUTE FUNCTION lg();
         CREATE TRIGGER ps AFTER INSERT ON plain FOR EACH STATEMENT EXECUTE FUNCTION lg();
         DELETE FROM log; INSERT INTO plain VALUES (1, 'p')",
    )
    .expect("plain");
    assert_eq!(rows(&mut c, "SELECT name, tab, coalesce(v, '-') FROM log ORDER BY n"), [["p", "plain", "p"], ["ps", "plain", "-"]]);
}

#[test]
fn returning_of_moved_rows_sees_from_tables() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE pt (id int, v text) PARTITION BY RANGE (id);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (20);
         INSERT INTO pt VALUES (1, 'a'), (2, 'b'), (3, 'c');
         CREATE TABLE src (id int, w text);
         INSERT INTO src VALUES (1, 'x'), (2, 'y'), (3, 'z')",
    )
    .expect("schema");
    // The issue's repro: the row moves from pt1 to pt2.
    assert_eq!(rows(&mut c, "UPDATE pt SET id = 15 FROM src WHERE pt.id = src.id RETURNING pt.id, src.w").len(), 3);
    c.batch_execute("DELETE FROM pt; INSERT INTO pt VALUES (1, 'a'), (2, 'b')").expect("reset");
    assert_eq!(
        rows(&mut c, "UPDATE pt SET id = 15 FROM src WHERE pt.id = src.id AND src.id = 1 RETURNING pt.id::text, src.w"),
        vec![vec!["15", "x"]]
    );
    // Target columns, FROM columns, expressions mixing both, old / new, tableoid and src.*.
    assert_eq!(
        rows(
            &mut c,
            "UPDATE pt SET id = pt.id + 10, v = src.w FROM src WHERE pt.id = src.id
             RETURNING pt.tableoid::regclass::text, pt.id::text, pt.v || src.w, (src.id * 2)::text,
                       old.id::text, old.v, new.id::text, new.v, src.*"
        ),
        vec![vec!["pt2", "12", "yy", "4", "2", "b", "12", "y", "2", "y"]]
    );
    assert_eq!(rows(&mut c, "UPDATE pt p SET id = 3 FROM src s WHERE p.id = s.id + 13 RETURNING *"), vec![vec!["3", "a", "2", "y"]]);
    // Pin: a row that stays in its partition.
    assert_eq!(
        rows(&mut c, "UPDATE pt SET v = 'q' FROM src WHERE pt.id = src.id + 9 RETURNING pt.tableoid::regclass::text, pt.*, src.w, old.v"),
        vec![vec!["pt2", "12", "q", "z", "y"]]
    );
}

#[test]
fn returning_of_rows_moved_into_sub_partitions_sees_from_tables() {
    let (_db, mut c) = setup();
    schema(&mut c);
    c.batch_execute(
        "INSERT INTO ev (id, region, at, v) VALUES (1, 'us', '2024-03-01', 10), (2, 'eu', '2024-03-01', 20);
         CREATE TABLE moves (id int, region text, at date, note text);
         INSERT INTO moves VALUES (1, 'eu', '2025-06-01', 'to eu 25'), (2, 'us', '2024-03-01', 'to us')",
    )
    .expect("schema");
    assert_eq!(
        rows(
            &mut c,
            "WITH u AS (UPDATE ev SET region = m.region, at = m.at, v = ev.v + m.id FROM moves m WHERE ev.id = m.id
                        RETURNING ev.tableoid::regclass::text AS part, ev.id, ev.v, m.note, old.region AS was, new.at::text AS at)
             SELECT part, id::text, v::text, note, was, at FROM u ORDER BY id"
        ),
        vec![vec!["ev_eu_25", "1", "11", "to eu 25", "us", "2025-06-01"], vec!["ev_us", "2", "22", "to us", "eu", "2024-03-01"]]
    );
}

#[test]
fn partition_of_after_dropped_column() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE dp_ref (id int PRIMARY KEY);
         INSERT INTO dp_ref VALUES (1), (2);
         CREATE TABLE dp (a int NOT NULL, b int, c text DEFAULT 'dflt', r int REFERENCES dp_ref, e int CHECK (e > 0),
           PRIMARY KEY (a, c)) PARTITION BY LIST (a);
         CREATE TABLE dp1 PARTITION OF dp FOR VALUES IN (1);
         ALTER TABLE dp DROP COLUMN b;
         CREATE TABLE dp2 PARTITION OF dp FOR VALUES IN (2, 3) PARTITION BY LIST (a);
         CREATE TABLE dp2a PARTITION OF dp2 FOR VALUES IN (2);
         CREATE TABLE dp2b PARTITION OF dp2 FOR VALUES IN (3);
         CREATE INDEX dp_e_idx ON dp (e)",
    )
    .expect("schema");
    // A partition created before the DROP keeps the dropped slot; one created after has only
    // the live columns (sub-partitions too).
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attname::text, attnum::text, attisdropped::text FROM pg_attribute
              WHERE attrelid IN ('dp1'::regclass, 'dp2'::regclass, 'dp2b'::regclass) AND attnum > 0 ORDER BY 1, 3::int"
        ),
        [
            ["dp1", "a", "1", "false"],
            ["dp1", "........pg.dropped.2........", "2", "true"],
            ["dp1", "c", "3", "false"],
            ["dp1", "r", "4", "false"],
            ["dp1", "e", "5", "false"],
            ["dp2", "a", "1", "false"],
            ["dp2", "c", "2", "false"],
            ["dp2", "r", "3", "false"],
            ["dp2", "e", "4", "false"],
            ["dp2b", "a", "1", "false"],
            ["dp2b", "c", "2", "false"],
            ["dp2b", "r", "3", "false"],
            ["dp2b", "e", "4", "false"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT column_name::text, ordinal_position::text, coalesce(column_default::text, '-') FROM information_schema.columns
              WHERE table_name = 'dp2b' ORDER BY ordinal_position"
        ),
        [["a", "1", "-"], ["c", "2", "'dflt'::text"], ["r", "3", "-"], ["e", "4", "-"]]
    );
    // Cloned indexes and key / CHECK / foreign key constraints use the partition's attnums.
    assert_eq!(
        rows(
            &mut c,
            "SELECT indexrelid::regclass::text, array_to_string(indkey::int2[], ' ') FROM pg_index
              WHERE indrelid IN ('dp1'::regclass, 'dp2b'::regclass) ORDER BY 1"
        ),
        [["dp1_e_idx", "5"], ["dp1_pkey", "1 3"], ["dp2b_e_idx", "4"], ["dp2b_pkey", "1 2"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, conkey::text FROM pg_constraint
              WHERE conrelid IN ('dp1'::regclass, 'dp2b'::regclass) AND contype IN ('p', 'c', 'f') ORDER BY 1, 2"
        ),
        [
            ["dp1", "dp1_pkey", "{1,3}"],
            ["dp1", "dp_e_check", "{5}"],
            ["dp1", "dp_r_fkey", "{4}"],
            ["dp2b", "dp2b_pkey", "{1,2}"],
            ["dp2b", "dp_e_check", "{4}"],
            ["dp2b", "dp_r_fkey", "{3}"],
        ]
    );
    // Routing, defaults, RETURNING and SELECT * through the parent.
    assert_eq!(
        rows(&mut c, "INSERT INTO dp (a, r, e) VALUES (1, 1, 5), (2, 2, 6), (3, 1, 7) RETURNING tableoid::regclass::text, *"),
        [["dp1", "1", "dflt", "1", "5"], ["dp2a", "2", "dflt", "2", "6"], ["dp2b", "3", "dflt", "1", "7"]]
    );
    // Row movement both ways between layouts.
    assert_eq!(
        rows(&mut c, "UPDATE dp SET a = 3, c = 'm' WHERE a = 2 RETURNING tableoid::regclass::text, *"),
        [["dp2b", "3", "m", "2", "6"]]
    );
    assert_eq!(
        rows(&mut c, "UPDATE dp SET a = 1, e = 9 WHERE c = 'm' RETURNING tableoid::regclass::text, *"),
        [["dp1", "1", "m", "2", "9"]]
    );
    assert_eq!(
        rows(&mut c, "UPDATE dp SET a = 2, c = 'n' WHERE a = 1 AND c = 'dflt' RETURNING tableoid::regclass::text, *"),
        [["dp2a", "2", "n", "1", "5"]]
    );
    // Constraints check the right columns on the new layout.
    let e = expect_code(c.batch_execute("INSERT INTO dp (a, c, r, e) VALUES (3, 'fk', 9, 1)"), "23503");
    assert_eq!(message(&e), "insert or update on table \"dp2b\" violates foreign key constraint \"dp_r_fkey\"");
    expect_code(c.batch_execute("INSERT INTO dp (a, c, r, e) VALUES (3, 'ck', 1, 0)"), "23514");
    let e = expect_code(c.batch_execute("INSERT INTO dp (a, r, e) VALUES (3, 1, 1)"), "23505");
    assert_eq!(message(&e), "duplicate key value violates unique constraint \"dp2b_pkey\"");
    expect_code(c.batch_execute("DELETE FROM dp_ref WHERE id = 2"), "23503");
    let mut w = c.copy_in("COPY dp (a, c, r, e) FROM STDIN").expect("copy in");
    std::io::Write::write_all(&mut w, b"2\tcp\t1\t3\n").expect("write");
    assert_eq!(w.finish().expect("finish"), 1);
    // DETACH and ATTACH the sub-partitioned partition back.
    c.batch_execute("ALTER TABLE dp DETACH PARTITION dp2").expect("detach");
    assert_eq!(
        rows(&mut c, "SELECT tableoid::regclass::text, * FROM dp2 ORDER BY a, c"),
        [["dp2a", "2", "cp", "1", "3"], ["dp2a", "2", "n", "1", "5"], ["dp2b", "3", "dflt", "1", "7"]]
    );
    c.batch_execute("ALTER TABLE dp ATTACH PARTITION dp2 FOR VALUES IN (2, 3)").expect("attach");
    assert_eq!(
        rows(&mut c, "SELECT tableoid::regclass::text, * FROM dp ORDER BY a, c"),
        [["dp1", "1", "m", "2", "9"], ["dp2a", "2", "cp", "1", "3"], ["dp2a", "2", "n", "1", "5"], ["dp2b", "3", "dflt", "1", "7"],]
    );
    assert_eq!(rows(&mut c, "DELETE FROM dp WHERE a = 3 RETURNING tableoid::regclass::text, *"), [["dp2b", "3", "dflt", "1", "7"]]);
}

#[test]
fn add_column_default_sets_atthasmissing_on_partitions_not_the_parent() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE hm (a int, b int) PARTITION BY RANGE (a); CREATE TABLE hm1 PARTITION OF hm FOR VALUES FROM (0) TO (10);
         INSERT INTO hm VALUES (1, 1); ALTER TABLE hm ADD COLUMN c int DEFAULT 1;
         CREATE TABLE hm2 PARTITION OF hm FOR VALUES FROM (10) TO (20)",
    )
    .expect("setup");
    let q = "SELECT attrelid::regclass::text, atthasmissing FROM pg_attribute WHERE attrelid::regclass::text LIKE 'hm%' AND attname = 'c' ORDER BY 1";
    assert_eq!(
        texts(&mut c, q),
        [[Some("hm".into()), Some("f".into())], [Some("hm1".into()), Some("t".into())], [Some("hm2".into()), Some("f".into())]]
    );
    assert_eq!(text_value(&mut c, "SELECT c FROM hm"), Some("1".into()));
}

fn detail_text(e: &postgres::Error) -> String {
    e.as_db_error().and_then(|d| d.detail()).unwrap_or_default().to_owned()
}

#[test]
fn partition_column_options_and_inherited_names() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE pn (a int NOT NULL, b int, e int DEFAULT 7, CONSTRAINT pn_b_ck CHECK (b < 100)) PARTITION BY RANGE (a);
         CREATE TABLE pn1 PARTITION OF pn (e DEFAULT 42) FOR VALUES FROM (0) TO (10)",
    )
    .expect("partition with column options");
    // The partition's own default applies when inserting into it, the parent's through the parent.
    c.batch_execute("INSERT INTO pn1 (a, b) VALUES (1, 1); INSERT INTO pn (a, b) VALUES (2, 2)").expect("insert");
    assert_eq!(rows(&mut c, "SELECT a::text, e::text FROM pn ORDER BY a"), [["1", "42"], ["2", "7"]]);
    // A partition keeps the parent's NOT NULL constraint name.
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname FROM pg_constraint WHERE contype = 'n' AND conrelid IN ('pn'::regclass, 'pn1'::regclass) ORDER BY 1"
        ),
        [["pn", "pn_a_not_null"], ["pn1", "pn_a_not_null"]]
    );
    // A CHECK violated through the parent names the partition the row routed to.
    let e = expect_code(c.batch_execute("INSERT INTO pn VALUES (3, 200, 1)"), "23514");
    assert_eq!(message(&e), "new row for relation \"pn1\" violates check constraint \"pn_b_ck\"");
    assert_eq!(detail_text(&e), "Failing row contains (3, 200, 1).");
    // Neighbouring behaviour: no partition for the row is reported before CHECKs.
    let e = expect_code(c.batch_execute("INSERT INTO pn VALUES (30, 200, 1)"), "23514");
    assert_eq!(message(&e), "no partition of relation \"pn\" found for row");
}

#[test]
fn partition_of_column_options_without_types() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int NOT NULL, v text, w text) PARTITION BY RANGE (id);
         CREATE TABLE t_1 PARTITION OF t (v DEFAULT 'x') FOR VALUES FROM (1) TO (10);
         CREATE TABLE t_2 PARTITION OF t (w NOT NULL) FOR VALUES FROM (10) TO (20);
         CREATE TABLE t_3 PARTITION OF t (v DEFAULT 'x' NOT NULL) FOR VALUES FROM (20) TO (30)",
    )
    .expect("partition of with column options");
    assert_eq!(
        rows(
            &mut c,
            "SELECT c.relname, a.attname, a.attnotnull, pg_get_expr(d.adbin, d.adrelid)
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE c.relname IN ('t', 't_1', 't_2', 't_3') AND a.attnum > 0 ORDER BY 1, a.attnum"
        ),
        [
            ["t", "id", "t", "NULL"],
            ["t", "v", "f", "NULL"],
            ["t", "w", "f", "NULL"],
            ["t_1", "id", "t", "NULL"],
            ["t_1", "v", "f", "'x'::text"],
            ["t_1", "w", "f", "NULL"],
            ["t_2", "id", "t", "NULL"],
            ["t_2", "v", "f", "NULL"],
            ["t_2", "w", "t", "NULL"],
            ["t_3", "id", "t", "NULL"],
            ["t_3", "v", "t", "'x'::text"],
            ["t_3", "w", "f", "NULL"],
        ]
    );
    c.batch_execute("INSERT INTO t_1 (id) VALUES (5); INSERT INTO t (id) VALUES (6)").expect("insert");
    assert_eq!(rows(&mut c, "SELECT id::text, v, w FROM t ORDER BY id"), [["5", "x", "NULL"], ["6", "NULL", "NULL"]]);
}

#[test]
fn partition_column_option_constraints_and_errors() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int NOT NULL, v text, w text, n int) PARTITION BY RANGE (id);
         CREATE TABLE t_ck PARTITION OF t (v CHECK (v <> '')) FOR VALUES FROM (1) TO (10);
         CREATE TABLE t_ck_named PARTITION OF t (v CONSTRAINT my_ck CHECK (v <> '')) FOR VALUES FROM (10) TO (20);
         CREATE TABLE t_named PARTITION OF t (w CONSTRAINT my_nn NOT NULL) FOR VALUES FROM (20) TO (30)",
    )
    .expect("partition column checks and names");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, contype::text, conislocal::text, coninhcount::text, pg_get_constraintdef(oid)
             FROM pg_constraint
             WHERE conrelid IN ('t_ck'::regclass, 't_ck_named'::regclass, 't_named'::regclass)
             ORDER BY 1, 2"
        ),
        [
            ["t_ck", "t_ck_v_check", "c", "true", "0", "CHECK ((v <> ''::text))"],
            ["t_ck", "t_id_not_null", "n", "false", "1", "NOT NULL id"],
            ["t_ck_named", "my_ck", "c", "true", "0", "CHECK ((v <> ''::text))"],
            ["t_ck_named", "t_id_not_null", "n", "false", "1", "NOT NULL id"],
            ["t_named", "my_nn", "n", "true", "0", "NOT NULL w"],
            ["t_named", "t_id_not_null", "n", "false", "1", "NOT NULL id"],
        ]
    );
    let e = expect_code(c.batch_execute("INSERT INTO t_ck (id, v) VALUES (1, '')"), "23514");
    assert_eq!(message(&e), "new row for relation \"t_ck\" violates check constraint \"t_ck_v_check\"");

    // Column options can also add local key and foreign key constraints.
    c.batch_execute(
        "CREATE TABLE kp (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE kp1 PARTITION OF kp (b PRIMARY KEY) FOR VALUES FROM (0) TO (10);
         CREATE TABLE ku (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE ku1 PARTITION OF ku (b UNIQUE) FOR VALUES FROM (0) TO (10);
         CREATE TABLE kf (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE kref (id int PRIMARY KEY);
         CREATE TABLE kf1 PARTITION OF kf (b REFERENCES kref (id)) FOR VALUES FROM (0) TO (10)",
    )
    .expect("partition column key constraints");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, contype::text, conislocal::text, coninhcount::text, pg_get_constraintdef(oid)
             FROM pg_constraint
             WHERE conrelid IN ('kp1'::regclass, 'ku1'::regclass, 'kf1'::regclass)
             ORDER BY 1, 2"
        ),
        [
            ["kf1", "kf1_b_fkey", "f", "true", "0", "FOREIGN KEY (b) REFERENCES kref(id)"],
            ["kp1", "kp1_b_not_null", "n", "true", "0", "NOT NULL b"],
            ["kp1", "kp1_pkey", "p", "true", "0", "PRIMARY KEY (b)"],
            ["ku1", "ku1_b_key", "u", "true", "0", "UNIQUE (b)"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT c.relname, i.relname FROM pg_index x JOIN pg_class c ON c.oid = x.indrelid
             JOIN pg_class i ON i.oid = x.indexrelid WHERE c.relname IN ('kp1', 'ku1') ORDER BY 1, 2"
        ),
        [["kp1", "kp1_pkey"], ["ku1", "ku1_b_key"]]
    );

    // A generated column option is allowed only when the parent column is generated.
    c.batch_execute(
        "CREATE TABLE kg (a int, b int GENERATED ALWAYS AS (a * 2) STORED) PARTITION BY RANGE (a);
         CREATE TABLE kg1 PARTITION OF kg (b GENERATED ALWAYS AS (a * 2) STORED) FOR VALUES FROM (0) TO (10);
         CREATE TABLE kg2 PARTITION OF kg (b GENERATED ALWAYS AS (a * 3) STORED) FOR VALUES FROM (10) TO (20)",
    )
    .expect("partition generated columns");
    assert_eq!(
        rows(
            &mut c,
            "SELECT c.relname, a.attgenerated::text, pg_get_expr(d.adbin, d.adrelid)
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE c.relname IN ('kg1', 'kg2') AND a.attname = 'b' ORDER BY 1"
        ),
        [["kg1", "s", "(a * 2)"], ["kg2", "s", "(a * 3)"]]
    );

    let e = expect_code(
        c.batch_execute("CREATE TABLE t_gen PARTITION OF t (w GENERATED ALWAYS AS (upper(v)) STORED) FOR VALUES FROM (30) TO (40)"),
        "42611",
    );
    assert_eq!(message(&e), "child column \"w\" specifies generation expression");
    assert_eq!(hint(&e), "A child table column cannot be generated unless its parent column is.");
    let e = expect_code(
        c.batch_execute("CREATE TABLE t_id PARTITION OF t (id GENERATED ALWAYS AS IDENTITY) FOR VALUES FROM (40) TO (50)"),
        "0A000",
    );
    assert_eq!(message(&e), "identity columns are not supported on partitions");
    let e =
        expect_code(c.batch_execute("CREATE TABLE t_dup PARTITION OF t (v DEFAULT 'x', v NOT NULL) FOR VALUES FROM (50) TO (60)"), "42701");
    assert_eq!(message(&e), "column \"v\" specified more than once");
    let e = expect_code(c.batch_execute("CREATE TABLE t_bad PARTITION OF t (n DEFAULT 'x') FOR VALUES FROM (60) TO (70)"), "22P02");
    assert_eq!(message(&e), "invalid input syntax for type integer: \"x\"");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_class WHERE relname IN ('t_gen', 't_id', 't_dup', 't_bad')"), [["0"]]);
}

#[test]
fn partition_column_options_generated_defaults_and_not_null_copies() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a * 2) STORED) PARTITION BY RANGE (a);
         CREATE TABLE n (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE t (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE TABLE t_1 PARTITION OF t (id NOT NULL) FOR VALUES FROM (0) TO (10);
         CREATE TABLE t_2 PARTITION OF t FOR VALUES FROM (10) TO (20);
         CREATE TABLE tn (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE TABLE tn_1 PARTITION OF tn (id CONSTRAINT my_id_nn NOT NULL) FOR VALUES FROM (0) TO (10);
         CREATE TABLE ty (id int, v text) PARTITION BY RANGE (id);
         CREATE TABLE ty_1 PARTITION OF ty (id NOT NULL) FOR VALUES FROM (0) TO (10)",
    )
    .expect("schema");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, contype::text, conislocal::text, coninhcount::text, pg_get_constraintdef(oid)
             FROM pg_constraint
             WHERE conrelid IN ('t'::regclass, 't_1'::regclass, 't_2'::regclass, 'tn'::regclass, 'tn_1'::regclass,
                                'ty'::regclass, 'ty_1'::regclass)
             ORDER BY 1, 2"
        ),
        [
            ["t", "t_id_not_null", "n", "true", "0", "NOT NULL id"],
            ["t_1", "t_1_id_not_null", "n", "true", "1", "NOT NULL id"],
            ["t_2", "t_id_not_null", "n", "false", "1", "NOT NULL id"],
            ["tn", "tn_id_not_null", "n", "true", "0", "NOT NULL id"],
            ["tn_1", "my_id_nn", "n", "true", "1", "NOT NULL id"],
            ["ty_1", "ty_1_id_not_null", "n", "true", "0", "NOT NULL id"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attname, attnotnull::text, attislocal::text, attinhcount::text
             FROM pg_attribute
             WHERE attrelid IN ('t'::regclass, 't_1'::regclass, 't_2'::regclass) AND attnum > 0 ORDER BY 1, 2"
        ),
        [
            ["t", "id", "true", "true", "0"],
            ["t", "v", "false", "true", "0"],
            ["t_1", "id", "true", "false", "1"],
            ["t_1", "v", "false", "false", "1"],
            ["t_2", "id", "true", "false", "1"],
            ["t_2", "v", "false", "false", "1"],
        ]
    );
    let e = expect_code(c.batch_execute("ALTER TABLE t_1 DROP CONSTRAINT t_1_id_not_null"), "42P16");
    assert_eq!(message(&e), "cannot drop inherited constraint \"t_1_id_not_null\" of relation \"t_1\"");
    let e = expect_code(c.batch_execute("ALTER TABLE t_1 ALTER COLUMN id DROP NOT NULL"), "42P16");
    assert_eq!(message(&e), "column \"id\" is marked NOT NULL in parent table");

    // A generation expression and a default cannot be given on the same partition column, and
    // a generated parent rejects a child default instead.
    let e = expect_code(c.batch_execute("CREATE TABLE g_1 PARTITION OF g (b DEFAULT 1) FOR VALUES FROM (0) TO (10)"), "42611");
    assert_eq!(message(&e), "column \"b\" inherits from generated column but specifies default");
    assert_eq!(hint(&e), "");
    let e = expect_code(
        c.batch_execute("CREATE TABLE g_2 PARTITION OF g (b DEFAULT 1 GENERATED ALWAYS AS (a * 2) STORED) FOR VALUES FROM (10) TO (20)"),
        "42601",
    );
    assert_eq!(message(&e), "both default and generation expression specified for column \"b\" of table \"g_2\"");
    let e = expect_code(
        c.batch_execute("CREATE TABLE n_1 PARTITION OF n (b DEFAULT 1 GENERATED ALWAYS AS (a * 2) STORED) FOR VALUES FROM (0) TO (10)"),
        "42601",
    );
    assert_eq!(message(&e), "both default and generation expression specified for column \"b\" of table \"n_1\"");

    // Dropping the parent's NOT NULL drops the inherited partition copy but keeps a local one.
    c.batch_execute("ALTER TABLE t DROP CONSTRAINT t_id_not_null").expect("drop parent not null");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, contype::text, conislocal::text, coninhcount::text
             FROM pg_constraint
             WHERE conrelid IN ('t'::regclass, 't_1'::regclass, 't_2'::regclass) ORDER BY 1, 2"
        ),
        [["t_1", "t_1_id_not_null", "n", "true", "0"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attnotnull::text FROM pg_attribute
             WHERE attrelid IN ('t'::regclass, 't_1'::regclass, 't_2'::regclass) AND attname = 'id' ORDER BY 1"
        ),
        [["t", "false"], ["t_1", "true"], ["t_2", "false"]]
    );
    // DETACH makes a re-specified NOT NULL copy local like any other partition constraint.
    c.batch_execute(
        "CREATE TABLE e (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE TABLE e_1 PARTITION OF e (id NOT NULL) FOR VALUES FROM (0) TO (10);
         ALTER TABLE e DETACH PARTITION e_1",
    )
    .expect("detach");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, contype::text, conislocal::text, coninhcount::text
             FROM pg_constraint
             WHERE conrelid IN ('e'::regclass, 'e_1'::regclass) ORDER BY 1, 2"
        ),
        [["e", "e_id_not_null", "n", "true", "0"], ["e_1", "e_1_id_not_null", "n", "true", "0"]]
    );
}

fn not_null_constraints(c: &mut postgres::Client, pattern: &str) -> Vec<Vec<String>> {
    rows(
        c,
        &format!(
            "SELECT conrelid::regclass::text, conname, contype::text, conislocal::text, coninhcount::text
             FROM pg_constraint WHERE conrelid::regclass::text LIKE '{pattern}' ORDER BY 1, 2"
        ),
    )
}

fn id_not_null(c: &mut postgres::Client, pattern: &str) -> Vec<Vec<String>> {
    rows(
        c,
        &format!(
            "SELECT attrelid::regclass::text, attnotnull::text FROM pg_attribute
             WHERE attrelid::regclass::text LIKE '{pattern}' AND attname = 'id' ORDER BY 1"
        ),
    )
}

#[test]
fn partition_not_null_drop_and_set_transitions() {
    let (_db, mut c) = setup();
    // Parent NOT NULL, local unnamed and named copies, and an inherited-only partition.
    c.batch_execute(
        "CREATE TABLE s1 (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE TABLE s1_1 PARTITION OF s1 (id NOT NULL) FOR VALUES FROM (0) TO (10);
         CREATE TABLE s1_2 PARTITION OF s1 FOR VALUES FROM (10) TO (20);
         CREATE TABLE s1_3 PARTITION OF s1 (id CONSTRAINT my_id_nn NOT NULL) FOR VALUES FROM (20) TO (30)",
    )
    .expect("s1 schema");
    c.batch_execute("ALTER TABLE s1 ALTER COLUMN id DROP NOT NULL").expect("parent drop not null");
    assert_eq!(
        not_null_constraints(&mut c, "s1%"),
        [["s1_1", "s1_1_id_not_null", "n", "true", "0"], ["s1_3", "my_id_nn", "n", "true", "0"],]
    );
    assert_eq!(id_not_null(&mut c, "s1%"), [["s1", "false"], ["s1_1", "true"], ["s1_2", "false"], ["s1_3", "true"]]);
    c.batch_execute("ALTER TABLE s1 ALTER COLUMN id SET NOT NULL").expect("parent set not null");
    assert_eq!(
        not_null_constraints(&mut c, "s1%"),
        [
            ["s1", "s1_id_not_null", "n", "true", "0"],
            ["s1_1", "s1_1_id_not_null", "n", "true", "1"],
            ["s1_2", "s1_id_not_null", "n", "false", "1"],
            ["s1_3", "my_id_nn", "n", "true", "1"],
        ]
    );
    assert_eq!(id_not_null(&mut c, "s1%"), [["s1", "true"], ["s1_1", "true"], ["s1_2", "true"], ["s1_3", "true"]]);

    // Parent nullable, local copies; SET NOT NULL -> DROP NOT NULL -> SET NOT NULL.
    c.batch_execute(
        "CREATE TABLE s2 (id int, v text) PARTITION BY RANGE (id);
         CREATE TABLE s2_1 PARTITION OF s2 FOR VALUES FROM (0) TO (10);
         CREATE TABLE s2_2 PARTITION OF s2 (id NOT NULL) FOR VALUES FROM (10) TO (20);
         CREATE TABLE s2_3 PARTITION OF s2 (id CONSTRAINT my_id_nn NOT NULL) FOR VALUES FROM (20) TO (30)",
    )
    .expect("s2 schema");
    assert_eq!(
        not_null_constraints(&mut c, "s2%"),
        [["s2_2", "s2_2_id_not_null", "n", "true", "0"], ["s2_3", "my_id_nn", "n", "true", "0"]]
    );
    c.batch_execute("ALTER TABLE s2 ALTER COLUMN id SET NOT NULL").expect("s2 set not null");
    assert_eq!(
        not_null_constraints(&mut c, "s2%"),
        [
            ["s2", "s2_id_not_null", "n", "true", "0"],
            ["s2_1", "s2_id_not_null", "n", "false", "1"],
            ["s2_2", "s2_2_id_not_null", "n", "true", "1"],
            ["s2_3", "my_id_nn", "n", "true", "1"],
        ]
    );
    c.batch_execute("ALTER TABLE s2 ALTER COLUMN id DROP NOT NULL").expect("s2 drop not null");
    assert_eq!(
        not_null_constraints(&mut c, "s2%"),
        [["s2_2", "s2_2_id_not_null", "n", "true", "0"], ["s2_3", "my_id_nn", "n", "true", "0"]]
    );
    c.batch_execute("ALTER TABLE s2 ALTER COLUMN id SET NOT NULL").expect("s2 set not null again");
    assert_eq!(
        not_null_constraints(&mut c, "s2%"),
        [
            ["s2", "s2_id_not_null", "n", "true", "0"],
            ["s2_1", "s2_id_not_null", "n", "false", "1"],
            ["s2_2", "s2_2_id_not_null", "n", "true", "1"],
            ["s2_3", "my_id_nn", "n", "true", "1"],
        ]
    );

    // SET NOT NULL -> DROP CONSTRAINT parent's NOT NULL -> SET NOT NULL.
    c.batch_execute(
        "CREATE TABLE s3 (id int, v text) PARTITION BY RANGE (id);
         CREATE TABLE s3_1 PARTITION OF s3 FOR VALUES FROM (0) TO (10);
         CREATE TABLE s3_2 PARTITION OF s3 (id NOT NULL) FOR VALUES FROM (10) TO (20);
         ALTER TABLE s3 ALTER COLUMN id SET NOT NULL",
    )
    .expect("s3 set not null");
    assert_eq!(
        not_null_constraints(&mut c, "s3%"),
        [
            ["s3", "s3_id_not_null", "n", "true", "0"],
            ["s3_1", "s3_id_not_null", "n", "false", "1"],
            ["s3_2", "s3_2_id_not_null", "n", "true", "1"],
        ]
    );
    c.batch_execute("ALTER TABLE s3 DROP CONSTRAINT s3_id_not_null").expect("s3 drop parent constraint");
    assert_eq!(not_null_constraints(&mut c, "s3%"), [["s3_2", "s3_2_id_not_null", "n", "true", "0"]]);
    assert_eq!(id_not_null(&mut c, "s3%"), [["s3", "false"], ["s3_1", "false"], ["s3_2", "true"]]);
    c.batch_execute("ALTER TABLE s3 ALTER COLUMN id SET NOT NULL").expect("s3 set not null again");
    assert_eq!(
        not_null_constraints(&mut c, "s3%"),
        [
            ["s3", "s3_id_not_null", "n", "true", "0"],
            ["s3_1", "s3_id_not_null", "n", "false", "1"],
            ["s3_2", "s3_2_id_not_null", "n", "true", "1"],
        ]
    );
    assert_eq!(id_not_null(&mut c, "s3%"), [["s3", "true"], ["s3_1", "true"], ["s3_2", "true"]]);
}

#[test]
fn referenced_partitioned_table_error_names_the_partition() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE rp (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE rp1 PARTITION OF rp FOR VALUES FROM (0) TO (10);
         CREATE TABLE rp2 PARTITION OF rp FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (a);
         CREATE TABLE rp2a PARTITION OF rp2 FOR VALUES FROM (10) TO (15);
         CREATE TABLE rc (x int CONSTRAINT rc_fk REFERENCES rp (a));
         INSERT INTO rp VALUES (1), (12);
         INSERT INTO rc VALUES (1), (12)",
    )
    .expect("schema");
    let e = expect_code(c.batch_execute("DELETE FROM rp WHERE a = 1"), "23503");
    assert_eq!(message(&e), "update or delete on table \"rp1\" violates foreign key constraint \"rc_fk_1\" on table \"rc\"");
    assert_eq!(detail_text(&e), "Key (a)=(1) is still referenced from table \"rc\".");
    let e = expect_code(c.batch_execute("DELETE FROM rp WHERE a = 12"), "23503");
    assert_eq!(message(&e), "update or delete on table \"rp2a\" violates foreign key constraint \"rc_fk_3\" on table \"rc\"");
    let e = expect_code(c.batch_execute("DELETE FROM rp2a WHERE a = 12"), "23503");
    assert_eq!(message(&e), "update or delete on table \"rp2a\" violates foreign key constraint \"rc_fk_3\" on table \"rc\"");
    // A plain referenced table still names itself and the constraint as declared.
    c.batch_execute("CREATE TABLE pk (id int PRIMARY KEY); CREATE TABLE pkc (x int CONSTRAINT pkc_fk REFERENCES pk); INSERT INTO pk VALUES (1); INSERT INTO pkc VALUES (1)")
        .expect("plain");
    let e = expect_code(c.batch_execute("DELETE FROM pk"), "23503");
    assert_eq!(message(&e), "update or delete on table \"pk\" violates foreign key constraint \"pkc_fk\" on table \"pkc\"");
}

#[test]
fn new_partitions_reset_missing_defaults() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE mp (a int) PARTITION BY RANGE (a);
         CREATE TABLE mp1 PARTITION OF mp FOR VALUES FROM (0) TO (10);
         ALTER TABLE mp ADD COLUMN z int DEFAULT 5;
         CREATE TABLE mp2 PARTITION OF mp FOR VALUES FROM (10) TO (20)",
    )
    .expect("schema");
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, atthasmissing::text FROM pg_attribute WHERE attname = 'z' AND attrelid IN ('mp1'::regclass, 'mp2'::regclass) ORDER BY 1"
        ),
        [["mp1", "true"], ["mp2", "false"]]
    );
}

#[test]
fn drop_schema_cascade_notice() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA ds;
         CREATE TABLE ds.pt (a serial) PARTITION BY RANGE (a);
         CREATE TABLE ds.pt1 PARTITION OF ds.pt FOR VALUES FROM (0) TO (5);
         CREATE SEQUENCE ds.sq;
         CREATE TABLE ds.t2 (a int)",
    )
    .expect("schema");
    let mut raw = crate::support::RawConn::connect(&db, &mut c);
    // Dependents are listed in creation order, partitions are not listed (the table
    // drops them), and the list is the DETAIL.
    let r = raw.query("DROP SCHEMA ds");
    assert_eq!(r.errors, ["2BP01"]);
    let r = raw.query("DROP SCHEMA ds CASCADE");
    assert_eq!(
        r.notices,
        ["drop cascades to 3 other objects\ndrop cascades to table ds.pt\ndrop cascades to sequence ds.sq\ndrop cascades to table ds.t2"]
    );
    // One dependent: just the message.
    c.batch_execute("CREATE SCHEMA ds1; CREATE TABLE ds1.solo (a int)").expect("schema");
    let r = raw.query("DROP SCHEMA ds1 CASCADE");
    assert_eq!(r.notices, ["drop cascades to table ds1.solo"]);
}

#[test]
fn merge_into_partitioned_table() {
    let (_db, mut c) = setup();
    schema(&mut c);
    c.batch_execute("INSERT INTO ev VALUES (1, 'eu', '2024-03-01', 1), (2, 'us', '2024-03-01', 2), (3, 'eu', '2025-03-01', 3)")
        .expect("seed");
    // MATCHED UPDATE (in place and moving to another partition), DELETE, NOT MATCHED INSERT
    // routed to its leaf; RETURNING sees each row's leaf as tableoid.
    let mut out = rows(
        &mut c,
        "MERGE INTO ev t USING (VALUES (1, 'us'), (2, 'us'), (4, 'eu'), (3, 'eu')) s(id, r) ON t.id = s.id
           WHEN MATCHED AND s.id = 1 THEN UPDATE SET region = s.r, v = 10
           WHEN MATCHED AND s.id = 2 THEN UPDATE SET v = 20
           WHEN MATCHED AND s.id = 3 THEN DELETE
           WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.r, '2025-05-05')
           RETURNING merge_action(), t.tableoid::regclass::text, t.id::text, t.region, coalesce(old.v::text, '-'), coalesce(new.v::text, '-')",
    );
    out.sort();
    assert_eq!(
        out,
        [
            ["DELETE", "ev_eu_25", "3", "eu", "3", "-"],
            ["INSERT", "ev_eu_25", "4", "eu", "-", "7"],
            ["UPDATE", "ev_us", "1", "us", "1", "10"],
            ["UPDATE", "ev_us", "2", "us", "2", "20"],
        ]
    );
    assert_eq!(
        rows(&mut c, "SELECT tableoid::regclass::text, id::text, region, at::text, v::text FROM ev ORDER BY id"),
        [["ev_us", "1", "us", "2024-03-01", "10"], ["ev_us", "2", "us", "2024-03-01", "20"], ["ev_eu_25", "4", "eu", "2025-05-05", "7"]]
    );
    let e = expect_code(
        c.batch_execute("MERGE INTO ev t USING (VALUES (9, 'mars')) s(id, r) ON t.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.r, '2025-05-05')"),
        "23514",
    );
    assert_eq!(message(&e), "no partition of relation \"ev\" found for row");
    // NOT MATCHED BY SOURCE, DO NOTHING.
    let mut out = rows(
        &mut c,
        "MERGE INTO ev t USING (VALUES (1)) s(id) ON t.id = s.id WHEN NOT MATCHED BY SOURCE THEN DELETE RETURNING merge_action(), t.tableoid::regclass::text, t.id::text",
    );
    out.sort();
    assert_eq!(out, [["DELETE", "ev_eu_25", "4"], ["DELETE", "ev_us", "2"]]);
    let n = c.execute("MERGE INTO ev t USING (VALUES (1)) s(id) ON t.id = s.id WHEN MATCHED THEN DO NOTHING", &[]).expect("do nothing");
    assert_eq!(n, 0);
    // Unique keys are checked per partition (named after it).
    c.batch_execute("INSERT INTO ev VALUES (2, 'us', '2024-03-01')").expect("seed");
    let e =
        expect_code(c.batch_execute("MERGE INTO ev t USING (VALUES (1)) s(a) ON t.id = s.a WHEN MATCHED THEN UPDATE SET id = 2"), "23505");
    assert_eq!(message(&e), "duplicate key value violates unique constraint \"ev_us_pkey\"");
    // A target that is itself a partition: its constraint, then routing below it.
    c.batch_execute("INSERT INTO ev VALUES (5, 'eu', '2024-02-02')").expect("seed");
    let e = expect_code(
        c.batch_execute("MERGE INTO ev_eu t USING (VALUES (5)) s(id) ON t.id = s.id WHEN MATCHED THEN UPDATE SET region = 'us'"),
        "23514",
    );
    assert_eq!(message(&e), "new row for relation \"ev_eu\" violates partition constraint");
    let e = expect_code(
        c.batch_execute("MERGE INTO ev_eu t USING (VALUES (5)) s(id) ON t.id = s.id WHEN MATCHED THEN UPDATE SET at = '2030-01-01'"),
        "23514",
    );
    assert_eq!(message(&e), "no partition of relation \"ev_eu\" found for row");
    let e = expect_code(
        c.batch_execute("MERGE INTO ev_us t USING (VALUES (2)) s(id) ON t.id = s.id WHEN MATCHED THEN UPDATE SET region = 'eu'"),
        "23514",
    );
    assert_eq!(message(&e), "new row for relation \"ev_us\" violates partition constraint");
    assert_eq!(
        rows(
            &mut c,
            "MERGE INTO ev_eu t USING (VALUES (5)) s(id) ON t.id = s.id WHEN MATCHED THEN UPDATE SET at = '2025-02-02' RETURNING t.tableoid::regclass::text"
        ),
        [["ev_eu_25"]]
    );
}

#[test]
fn merge_returning_system_columns() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE mp (a int); INSERT INTO mp VALUES (1)").expect("setup");
    let mut out = rows(
        &mut c,
        "MERGE INTO mp p USING (VALUES (1), (2)) s(a) ON p.a = s.a WHEN MATCHED THEN UPDATE SET a = 3
           WHEN NOT MATCHED THEN INSERT VALUES (s.a) RETURNING p.tableoid::regclass::text, merge_action(), p.a::text",
    );
    out.sort();
    assert_eq!(out, [["mp", "INSERT", "2"], ["mp", "UPDATE", "3"]]);
}

#[test]
fn merge_into_partitioned_table_foreign_keys() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE ma (id int PRIMARY KEY) PARTITION BY HASH (id);
         CREATE TABLE ma0 PARTITION OF ma FOR VALUES WITH (MODULUS 2, REMAINDER 0);
         CREATE TABLE ma1 PARTITION OF ma FOR VALUES WITH (MODULUS 2, REMAINDER 1);
         INSERT INTO ma SELECT generate_series(1, 4);
         CREATE TABLE mt (acct int REFERENCES ma ON DELETE CASCADE);
         INSERT INTO mt VALUES (1), (2), (3)",
    )
    .expect("setup");
    assert_eq!(
        c.execute("MERGE INTO ma t USING (VALUES (1), (2), (9)) s(id) ON t.id = s.id WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (s.id)", &[])
            .expect("merge"),
        3
    );
    assert_eq!(rows(&mut c, "SELECT string_agg(acct::text, ',' ORDER BY acct) FROM mt"), [["3"]]);
    assert_eq!(rows(&mut c, "SELECT string_agg(id::text, ',' ORDER BY id) FROM ma"), [["3,4,9"]]);
}

/// A partition's copies of the parent's indexes are named after the partition, shortened like
/// Postgres' makeObjectName (on character boundaries), and numbered when taken.
#[test]
fn long_partition_index_names() {
    let (_db, mut c) = setup();
    let p61 = format!("{}1", "p".repeat(60));
    let pe = format!("p{}", "\u{e9}".repeat(30));
    c.batch_execute(&format!(
        "CREATE TABLE p (id int, k int, v int, PRIMARY KEY (id), UNIQUE (id, k)) PARTITION BY RANGE (id);
         CREATE INDEX ON p (v); CREATE INDEX ON p ((v + 1));
         CREATE TABLE {p61} PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE TABLE \"{pe}\" PARTITION OF p FOR VALUES FROM (10) TO (20)"
    ))
    .expect("create");
    let mut got: Vec<String> = texts(
        &mut c,
        "SELECT relname FROM pg_class WHERE relkind IN ('i', 'I') AND relname LIKE 'p%' AND relnamespace = 'public'::regnamespace",
    )
    .into_iter()
    .map(|mut r| r.remove(0).unwrap_or_default())
    .collect();
    got.sort();
    let p = |n: usize, rest: &str| format!("{}{rest}", "p".repeat(n));
    let e = |n: usize, rest: &str| format!("p{}{rest}", "\u{e9}".repeat(n));
    let mut want = vec![
        "p_expr_idx".to_owned(),
        "p_id_k_key".to_owned(),
        "p_pkey".to_owned(),
        "p_v_idx".to_owned(),
        p(54, "_expr_idx"),
        p(54, "_id_k_key"),
        p(57, "_v_idx"),
        p(58, "_pkey"),
        e(26, "_expr_idx"),
        e(26, "_id_k_key"),
        e(28, "_pkey"),
        e(28, "_v_idx"),
    ];
    want.sort();
    assert_eq!(got, want);
    // A taken name: the number joins the label.
    let q61 = format!("{}1", "q".repeat(60));
    c.batch_execute(&format!(
        "CREATE TABLE q (id int) PARTITION BY RANGE (id);
         CREATE TABLE {q61} PARTITION OF q FOR VALUES FROM (0) TO (10);
         CREATE TABLE {}_id_idx (x int);
         CREATE INDEX ON q (id)",
        "q".repeat(56)
    ))
    .expect("create q");
    assert_eq!(
        rows(&mut c, &format!("SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid = '{q61}'::regclass")),
        [[format!("{}_id_idx1", "q".repeat(55))]]
    );
}

/// A partition's copy of an expression index is named after the partition's table and the
/// index's keys/expressions (Postgres' `DefineIndex` / `AttachPartitionEnsureIndexes`), whether
/// the partition is created, attached, or exists before the parent index (#309).
#[test]
fn expression_index_partition_copy_names() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE INDEX ON t (lower(v));
         CREATE TABLE t_1 PARTITION OF t FOR VALUES FROM (1) TO (10);
         CREATE TABLE t_2 (id int NOT NULL, v text);
         ALTER TABLE t ATTACH PARTITION t_2 FOR VALUES FROM (10) TO (20)",
    )
    .expect("repro");
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('t_1'::regclass, 't_2'::regclass) ORDER BY 1"),
        [["t_1_lower_idx"], ["t_2_lower_idx"]]
    );

    // Multi-key, parenthesized non-function expressions, mixed column/expression keys, INCLUDE.
    c.batch_execute(
        "CREATE TABLE m (id int NOT NULL, v text, w text) PARTITION BY RANGE (id);
         CREATE INDEX ON m (lower(v), upper(w));
         CREATE INDEX ON m ((v || w));
         CREATE INDEX ON m (v, lower(w));
         CREATE INDEX ON m (lower(w)) INCLUDE (v);
         CREATE TABLE m_1 PARTITION OF m FOR VALUES FROM (1) TO (10)",
    )
    .expect("multi");
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid = 'm_1'::regclass ORDER BY 1"),
        [["m_1_expr_idx"], ["m_1_lower_upper_idx"], ["m_1_lower_v_idx"], ["m_1_v_lower_idx"]]
    );

    // An explicit parent index name does not name the partition copies.
    c.batch_execute(
        "CREATE TABLE e (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE INDEX my_explicit_name ON e (lower(v));
         CREATE TABLE e_1 PARTITION OF e FOR VALUES FROM (1) TO (10);
         CREATE TABLE e_2 (id int NOT NULL, v text);
         ALTER TABLE e ATTACH PARTITION e_2 FOR VALUES FROM (10) TO (20)",
    )
    .expect("explicit");
    assert_eq!(rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid = 'e'::regclass"), [["my_explicit_name"]]);
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('e_1'::regclass, 'e_2'::regclass) ORDER BY 1"),
        [["e_1_lower_idx"], ["e_2_lower_idx"]]
    );

    // A taken copy name gets the uniqueness suffix.
    c.batch_execute(
        "CREATE TABLE d (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE INDEX ON d (lower(v));
         CREATE TABLE d_1 (id int NOT NULL, v text);
         CREATE INDEX d_1_lower_idx ON d_1 (id);
         ALTER TABLE d ATTACH PARTITION d_1 FOR VALUES FROM (1) TO (10)",
    )
    .expect("collision");
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid = 'd_1'::regclass ORDER BY 1"),
        [["d_1_lower_idx"], ["d_1_lower_idx1"]]
    );

    // Creating the parent index after partitions exist recurses with the same naming.
    c.batch_execute(
        "CREATE TABLE a (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE TABLE a_1 PARTITION OF a FOR VALUES FROM (1) TO (10);
         CREATE TABLE a_2 PARTITION OF a FOR VALUES FROM (10) TO (20);
         CREATE INDEX ON a (lower(v));
         CREATE INDEX ON a ((v || 'x'))",
    )
    .expect("after");
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('a_1'::regclass, 'a_2'::regclass) ORDER BY 1"),
        [["a_1_expr_idx"], ["a_1_lower_idx"], ["a_2_expr_idx"], ["a_2_lower_idx"]]
    );

    // A unique index (not a constraint) uses the `_idx` label too.
    c.batch_execute(
        "CREATE TABLE u (id int NOT NULL, v text) PARTITION BY RANGE (id);
         CREATE UNIQUE INDEX ON u (id, v);
         CREATE TABLE u_1 PARTITION OF u FOR VALUES FROM (1) TO (10)",
    )
    .expect("unique");
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('u'::regclass, 'u_1'::regclass) ORDER BY 1"),
        [["u_1_id_v_idx"], ["u_id_v_idx"]]
    );
}

/// The copy of a foreign key referencing a partitioned table that each partition gets is
/// `<constraint>_<n>`, the constraint name cut to make room; violations name it.
#[test]
fn long_foreign_key_clone_names() {
    let (_db, mut c) = setup();
    let r61 = format!("{}1", "r".repeat(60));
    let fk = format!("{}g", "f".repeat(62));
    c.batch_execute(&format!(
        "CREATE TABLE r (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE {r61} PARTITION OF r FOR VALUES FROM (0) TO (10);
         CREATE TABLE f (rid int CONSTRAINT {fk} REFERENCES r);
         INSERT INTO r VALUES (1); INSERT INTO f VALUES (1)"
    ))
    .expect("create");
    let e = expect_code(c.batch_execute("DELETE FROM r"), "23503");
    assert_eq!(
        message(&e),
        format!("update or delete on table \"{r61}\" violates foreign key constraint \"{}_1\" on table \"f\"", "f".repeat(61))
    );
}

/// A partitioned table's indexes print `ON ONLY` (its partitions' do not), and each partition's
/// index is an inheritance child of the parent's (`pg_inherits`, `relispartition`, the
/// partition-tree functions) until the partition is detached (#287, #289).
#[test]
fn partitioned_index_definitions_and_links() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE c PARTITION OF p FOR VALUES FROM (1) TO (10);
         CREATE INDEX p_a_idx ON p (a);
         CREATE UNIQUE INDEX p_u ON p (a, b);
         ALTER TABLE p ADD PRIMARY KEY (a);
         CREATE INDEX p_b ON ONLY p (b);
         CREATE INDEX c_b ON c (b)",
    )
    .expect("schema");
    assert_eq!(
        rows(
            &mut c,
            "SELECT relname, relkind::text, left(relispartition::text, 1), pg_get_indexdef(oid) FROM pg_class
              WHERE relkind IN ('i', 'I') AND relnamespace = 'public'::regnamespace ORDER BY relname COLLATE \"C\""
        ),
        [
            ["c_a_b_idx", "i", "t", "CREATE UNIQUE INDEX c_a_b_idx ON public.c USING btree (a, b)"],
            ["c_a_idx", "i", "t", "CREATE INDEX c_a_idx ON public.c USING btree (a)"],
            ["c_b", "i", "f", "CREATE INDEX c_b ON public.c USING btree (b)"],
            ["c_pkey", "i", "t", "CREATE UNIQUE INDEX c_pkey ON public.c USING btree (a)"],
            ["p_a_idx", "I", "f", "CREATE INDEX p_a_idx ON ONLY public.p USING btree (a)"],
            ["p_b", "I", "f", "CREATE INDEX p_b ON ONLY public.p USING btree (b)"],
            ["p_pkey", "I", "f", "CREATE UNIQUE INDEX p_pkey ON ONLY public.p USING btree (a)"],
            ["p_u", "I", "f", "CREATE UNIQUE INDEX p_u ON ONLY public.p USING btree (a, b)"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, pg_get_constraintdef(oid) FROM pg_constraint
              WHERE contype = 'p' AND connamespace = 'public'::regnamespace ORDER BY 1"
        ),
        [["c", "PRIMARY KEY (a)"], ["p", "PRIMARY KEY (a)"]]
    );
    let links = "SELECT inhrelid::regclass::text, inhparent::regclass::text, inhseqno::text FROM pg_inherits
                  WHERE inhparent::regclass::text LIKE 'p%' ORDER BY inhrelid::regclass::text COLLATE \"C\"";
    assert_eq!(rows(&mut c, links), [["c", "p", "1"], ["c_a_b_idx", "p_u", "1"], ["c_a_idx", "p_a_idx", "1"], ["c_pkey", "p_pkey", "1"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_inherits WHERE inhparent = 'p_b'::regclass"), [["0"]]);
    c.batch_execute("ALTER INDEX p_b ATTACH PARTITION c_b").expect("attach index");
    assert_eq!(rows(&mut c, "SELECT inhrelid::regclass::text FROM pg_inherits WHERE inhparent = 'p_b'::regclass"), [["c_b"]]);
    assert_eq!(rows(&mut c, "SELECT left(relispartition::text, 1) FROM pg_class WHERE relname = 'c_b'"), [["t"]]);
    assert_eq!(
        rows(
            &mut c,
            "SELECT relid::text, coalesce(parentrelid::text, '-'), left(isleaf::text, 1), level::text FROM pg_partition_tree('p_b')"
        ),
        [["p_b", "-", "f", "0"], ["c_b", "p_b", "t", "1"]]
    );
    assert_eq!(rows(&mut c, "SELECT relid::text FROM pg_partition_ancestors('c_b')"), [["c_b"], ["p_b"]]);
    assert_eq!(rows(&mut c, "SELECT pg_partition_root('c_a_idx')::text"), [["p_a_idx"]]);
    c.batch_execute("ALTER TABLE p DETACH PARTITION c").expect("detach");
    assert_eq!(rows(&mut c, links), Vec::<Vec<String>>::new());
    assert_eq!(
        rows(&mut c, "SELECT relname, left(relispartition::text, 1) FROM pg_class WHERE relname IN ('c', 'c_a_idx', 'c_b') ORDER BY 1"),
        [["c", "f"], ["c_a_idx", "f"], ["c_b", "f"]]
    );
    // Sub-partitioned: the middle level's index is partitioned too.
    c.batch_execute(
        "CREATE TABLE r (a int) PARTITION BY LIST (a);
         CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1) PARTITION BY LIST (a);
         CREATE TABLE r11 PARTITION OF r1 FOR VALUES IN (1);
         CREATE INDEX r_a ON r (a)",
    )
    .expect("multi-level");
    assert_eq!(
        rows(
            &mut c,
            "SELECT relid::text, coalesce(parentrelid::text, '-'), left(isleaf::text, 1), level::text FROM pg_partition_tree('r_a')"
        ),
        [["r_a", "-", "f", "0"], ["r1_a_idx", "r_a", "f", "1"], ["r11_a_idx", "r1_a_idx", "t", "2"]]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_indexdef('r1_a_idx'::regclass), pg_get_indexdef('r11_a_idx'::regclass)"),
        [["CREATE INDEX r1_a_idx ON ONLY public.r1 USING btree (a)", "CREATE INDEX r11_a_idx ON public.r11 USING btree (a)"]]
    );
}

/// A partition's columns and the constraints cloned from its parent are inherited, not local:
/// `attislocal` / `conislocal` false and an inheritance count of one, whether the partition was
/// created as one or attached; DETACH makes them local again (#288).
#[test]
fn partition_columns_and_constraints_are_inherited() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE r (id int PRIMARY KEY);
         CREATE TABLE p (a int NOT NULL, b text, rid int REFERENCES r, CONSTRAINT ck CHECK (a > 0), UNIQUE (a, b))
           PARTITION BY RANGE (a);
         CREATE TABLE c PARTITION OF p FOR VALUES FROM (1) TO (10);
         CREATE TABLE c2 (a int NOT NULL, b text, rid int REFERENCES r, CONSTRAINT ck CHECK (a > 0), x int);
         ALTER TABLE c2 DROP COLUMN x;
         ALTER TABLE p ATTACH PARTITION c2 FOR VALUES FROM (10) TO (20);
         CREATE TABLE m PARTITION OF p FOR VALUES FROM (20) TO (40) PARTITION BY RANGE (a);
         CREATE TABLE mm PARTITION OF m FOR VALUES FROM (20) TO (30);
         CREATE TABLE c4 PARTITION OF p (b NOT NULL, CONSTRAINT own CHECK (a < 100)) FOR VALUES FROM (40) TO (50)",
    )
    .expect("schema");
    let atts = "SELECT attrelid::regclass::text, attname, left(attislocal::text, 1), attinhcount::text FROM pg_attribute
                 WHERE attrelid IN ('p'::regclass, 'c'::regclass, 'c2'::regclass, 'm'::regclass, 'mm'::regclass, 'c4'::regclass)
                   AND attnum > 0 AND NOT attisdropped ORDER BY attrelid::regclass::text COLLATE \"C\", attnum";
    let att = |t: &str, a: &str, l: &str, n: &str| vec![t.to_owned(), a.to_owned(), l.to_owned(), n.to_owned()];
    let mut want = Vec::new();
    for t in ["c", "c2", "c4", "m", "mm"] {
        for a in ["a", "b", "rid"] {
            want.push(att(t, a, "f", "1"));
        }
    }
    for a in ["a", "b", "rid"] {
        want.push(att("p", a, "t", "0"));
    }
    assert_eq!(rows(&mut c, atts), want);
    let cons = "SELECT conrelid::regclass::text, conname, contype::text, left(conislocal::text, 1), coninhcount::text FROM pg_constraint
                 WHERE conrelid IN ('c'::regclass, 'c2'::regclass, 'm'::regclass, 'mm'::regclass, 'c4'::regclass)
                 ORDER BY conrelid::regclass::text COLLATE \"C\", conname COLLATE \"C\"";
    let con = |t: &str, n: &str, ty: &str, l: &str, k: &str| vec![t.to_owned(), n.to_owned(), ty.to_owned(), l.to_owned(), k.to_owned()];
    assert_eq!(
        rows(&mut c, cons),
        [
            con("c", "c_a_b_key", "u", "f", "1"),
            con("c", "ck", "c", "f", "1"),
            con("c", "p_a_not_null", "n", "f", "1"),
            con("c", "p_rid_fkey", "f", "f", "1"),
            con("c2", "c2_a_b_key", "u", "f", "1"),
            con("c2", "c2_a_not_null", "n", "f", "1"),
            con("c2", "c2_rid_fkey", "f", "f", "1"),
            con("c2", "ck", "c", "f", "1"),
            con("c4", "c4_a_b_key", "u", "f", "1"),
            con("c4", "c4_b_not_null", "n", "t", "0"),
            con("c4", "ck", "c", "f", "1"),
            con("c4", "own", "c", "t", "0"),
            con("c4", "p_a_not_null", "n", "f", "1"),
            con("c4", "p_rid_fkey", "f", "f", "1"),
            con("m", "ck", "c", "f", "1"),
            con("m", "m_a_b_key", "u", "f", "1"),
            con("m", "p_a_not_null", "n", "f", "1"),
            con("m", "p_rid_fkey", "f", "f", "1"),
            con("mm", "ck", "c", "f", "1"),
            con("mm", "mm_a_b_key", "u", "f", "1"),
            con("mm", "p_a_not_null", "n", "f", "1"),
            con("mm", "p_rid_fkey", "f", "f", "1"),
        ]
    );
    // DETACH: the detached partition's own columns and constraints become local; its partitions
    // still inherit from it.
    c.batch_execute("ALTER TABLE p DETACH PARTITION c2; ALTER TABLE p DETACH PARTITION m").expect("detach");
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attname, left(attislocal::text, 1), attinhcount::text FROM pg_attribute
              WHERE attrelid IN ('c2'::regclass, 'm'::regclass, 'mm'::regclass) AND attnum > 0 AND NOT attisdropped
              ORDER BY attrelid::regclass::text COLLATE \"C\", attnum"
        ),
        [
            att("c2", "a", "t", "0"),
            att("c2", "b", "t", "0"),
            att("c2", "rid", "t", "0"),
            att("m", "a", "t", "0"),
            att("m", "b", "t", "0"),
            att("m", "rid", "t", "0"),
            att("mm", "a", "f", "1"),
            att("mm", "b", "f", "1"),
            att("mm", "rid", "f", "1"),
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, left(conislocal::text, 1), coninhcount::text FROM pg_constraint
              WHERE conrelid IN ('c2'::regclass, 'm'::regclass) ORDER BY conrelid::regclass::text COLLATE \"C\", conname COLLATE \"C\""
        ),
        [
            ["c2", "c2_a_b_key", "t", "0"],
            ["c2", "c2_a_not_null", "t", "0"],
            ["c2", "c2_rid_fkey", "t", "0"],
            ["c2", "ck", "t", "0"],
            ["m", "ck", "t", "0"],
            ["m", "m_a_b_key", "t", "0"],
            ["m", "p_a_not_null", "t", "0"],
            ["m", "p_rid_fkey", "t", "0"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname, left(conislocal::text, 1), coninhcount::text FROM pg_constraint WHERE conrelid = 'mm'::regclass AND contype = 'c'"
        ),
        [["ck", "f", "1"]]
    );
}

/// What a partition inherits it cannot drop, rename or retype on its own; its parent's ALTER
/// TABLE still reaches it (#288).
#[test]
fn partition_inherited_columns_and_constraints_are_protected() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE r (id int PRIMARY KEY);
         CREATE TABLE p (a int PRIMARY KEY, b int NOT NULL, rid int REFERENCES r, CONSTRAINT ck CHECK (b > 0), z int)
           PARTITION BY RANGE (a);
         CREATE TABLE c PARTITION OF p FOR VALUES FROM (1) TO (10)",
    )
    .expect("schema");
    let fails = [
        ("ALTER TABLE c DROP COLUMN b", "cannot drop inherited column \"b\""),
        ("ALTER TABLE c RENAME COLUMN b TO bb", "cannot rename inherited column \"b\""),
        ("ALTER TABLE c ALTER COLUMN b TYPE bigint", "cannot alter inherited column \"b\""),
        ("ALTER TABLE c ALTER COLUMN b DROP NOT NULL", "column \"b\" is marked NOT NULL in parent table"),
        ("ALTER TABLE c DROP CONSTRAINT ck", "cannot drop inherited constraint \"ck\" of relation \"c\""),
        ("ALTER TABLE c DROP CONSTRAINT c_pkey", "cannot drop inherited constraint \"c_pkey\" of relation \"c\""),
        ("ALTER TABLE c DROP CONSTRAINT p_rid_fkey", "cannot drop inherited constraint \"p_rid_fkey\" of relation \"c\""),
        ("ALTER TABLE c DROP CONSTRAINT p_b_not_null", "cannot drop inherited constraint \"p_b_not_null\" of relation \"c\""),
        ("ALTER TABLE c RENAME CONSTRAINT ck TO ck2", "cannot rename inherited constraint \"ck\""),
        ("ALTER TABLE c RENAME CONSTRAINT p_b_not_null TO nn", "cannot rename inherited constraint \"p_b_not_null\""),
    ];
    for (sql, msg) in fails {
        let e = expect_code(c.batch_execute(sql), "42P16");
        assert_eq!(message(&e), msg, "{sql}");
    }
    // Renaming an inherited foreign key or key constraint is allowed, and it stays inherited.
    c.batch_execute("ALTER TABLE c RENAME CONSTRAINT p_rid_fkey TO c_fk; ALTER TABLE c RENAME CONSTRAINT c_pkey TO c_key").expect("rename");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname, left(conislocal::text, 1), coninhcount::text FROM pg_constraint
              WHERE conrelid = 'c'::regclass AND contype IN ('f', 'p') ORDER BY 1"
        ),
        [["c_fk", "f", "1"], ["c_key", "f", "1"]]
    );
    // The parent's changes still apply to the partition.
    c.batch_execute(
        "ALTER TABLE p DROP COLUMN z;
         ALTER TABLE p RENAME COLUMN b TO bb;
         ALTER TABLE p ALTER COLUMN bb DROP NOT NULL;
         ALTER TABLE p DROP CONSTRAINT ck",
    )
    .expect("alter parent");
    assert_eq!(
        rows(
            &mut c,
            "SELECT attname, left(attnotnull::text, 1), left(attislocal::text, 1), attinhcount::text FROM pg_attribute
              WHERE attrelid = 'c'::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ),
        [["a", "t", "f", "1"], ["bb", "f", "f", "1"], ["rid", "f", "f", "1"]]
    );
    // Once detached, they are the table's own.
    c.batch_execute("ALTER TABLE p DETACH PARTITION c; ALTER TABLE c DROP COLUMN bb; ALTER TABLE c DROP CONSTRAINT c_fk")
        .expect("detached");
}

/// VALIDATE and DROP of a parent's NOT VALID check reach its partitions (#337), and a check
/// validated on one partition still validates on the rest when the parent is validated.
#[test]
fn not_valid_check_validate_and_drop_reach_partitions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (x int) PARTITION BY RANGE (x);
         CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (100);
         ALTER TABLE t ADD CONSTRAINT pgmig_not_null_x CHECK (x IS NOT NULL) NOT VALID",
    )
    .expect("schema");
    let cons = "SELECT conrelid::regclass::text, convalidated::text, conislocal::text, coninhcount::text, pg_get_constraintdef(oid)
                  FROM pg_constraint WHERE conname = 'pgmig_not_null_x' ORDER BY 1";
    assert_eq!(
        rows(&mut c, cons),
        [
            ["t", "false", "true", "0", "CHECK ((x IS NOT NULL)) NOT VALID"],
            ["t1", "false", "false", "1", "CHECK ((x IS NOT NULL)) NOT VALID"],
        ]
    );
    c.batch_execute("ALTER TABLE t VALIDATE CONSTRAINT pgmig_not_null_x").expect("validate parent");
    assert_eq!(
        rows(&mut c, cons),
        [["t", "true", "true", "0", "CHECK ((x IS NOT NULL))"], ["t1", "true", "false", "1", "CHECK ((x IS NOT NULL))"],]
    );
    c.batch_execute("ALTER TABLE t ALTER COLUMN x SET NOT NULL").expect("SET NOT NULL");
    c.batch_execute("ALTER TABLE t DROP CONSTRAINT pgmig_not_null_x").expect("drop check");
    assert_eq!(
        rows(&mut c, "SELECT conrelid::regclass::text FROM pg_constraint WHERE conname = 'pgmig_not_null_x' ORDER BY 1"),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attnotnull::text FROM pg_attribute WHERE attrelid IN ('t'::regclass, 't1'::regclass) AND attname = 'x' ORDER BY 1"
        ),
        [["t", "true"], ["t1", "true"]]
    );

    // One partition validated on its own, then the parent validates the rest and drops all copies.
    c.batch_execute(
        "CREATE TABLE pv (x int) PARTITION BY RANGE (x);
         CREATE TABLE pv1 PARTITION OF pv FOR VALUES FROM (0) TO (100);
         CREATE TABLE pv2 PARTITION OF pv FOR VALUES FROM (100) TO (200);
         ALTER TABLE pv ADD CONSTRAINT pv_ck CHECK (x > 0) NOT VALID",
    )
    .expect("partition-only validate schema");
    let states = "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint WHERE conname = 'pv_ck' ORDER BY 1";
    assert_eq!(rows(&mut c, states), [["pv", "false"], ["pv1", "false"], ["pv2", "false"]]);
    c.batch_execute("ALTER TABLE pv1 VALIDATE CONSTRAINT pv_ck").expect("validate partition");
    assert_eq!(rows(&mut c, states), [["pv", "false"], ["pv1", "true"], ["pv2", "false"]]);
    c.batch_execute("ALTER TABLE pv VALIDATE CONSTRAINT pv_ck").expect("validate parent");
    assert_eq!(rows(&mut c, states), [["pv", "true"], ["pv1", "true"], ["pv2", "true"]]);
    c.batch_execute("ALTER TABLE ONLY pv VALIDATE CONSTRAINT pv_ck").expect("only validate a validated check");
    c.batch_execute("ALTER TABLE pv DROP CONSTRAINT pv_ck").expect("drop already-validated check");
    assert_eq!(rows(&mut c, states), Vec::<Vec<String>>::new());

    // Multi-level partition tree.
    c.batch_execute(
        "CREATE TABLE mp (x int) PARTITION BY RANGE (x);
         CREATE TABLE mp1 PARTITION OF mp FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (x);
         CREATE TABLE mp1a PARTITION OF mp1 FOR VALUES FROM (0) TO (50);
         CREATE TABLE mp1b PARTITION OF mp1 FOR VALUES FROM (50) TO (100);
         ALTER TABLE mp ADD CONSTRAINT mck CHECK (x > 0) NOT VALID",
    )
    .expect("multi-level schema");
    let mstates = "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint WHERE conname = 'mck' ORDER BY 1";
    assert_eq!(rows(&mut c, mstates), [["mp", "false"], ["mp1", "false"], ["mp1a", "false"], ["mp1b", "false"]]);
    c.batch_execute("ALTER TABLE mp VALIDATE CONSTRAINT mck").expect("validate multi-level");
    assert_eq!(rows(&mut c, mstates), [["mp", "true"], ["mp1", "true"], ["mp1a", "true"], ["mp1b", "true"]]);
    c.batch_execute("ALTER TABLE mp DROP CONSTRAINT mck").expect("drop multi-level");
    assert_eq!(rows(&mut c, mstates), Vec::<Vec<String>>::new());

    // ONLY: VALIDATE is refused, DROP leaves the partition's copy as its own local constraint.
    c.batch_execute(
        "CREATE TABLE onlyp (x int) PARTITION BY RANGE (x);
         CREATE TABLE onlyc PARTITION OF onlyp FOR VALUES FROM (0) TO (100);
         ALTER TABLE onlyp ADD CONSTRAINT ock CHECK (x > 0) NOT VALID",
    )
    .expect("ONLY schema");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY onlyp VALIDATE CONSTRAINT ock"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    assert_eq!(
        rows(&mut c, "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint WHERE conname = 'ock' ORDER BY 1"),
        [["onlyc", "false"], ["onlyp", "false"]]
    );
    c.batch_execute("ALTER TABLE ONLY onlyp DROP CONSTRAINT ock").expect("drop parent only");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, convalidated::text, conislocal::text, coninhcount::text
               FROM pg_constraint WHERE conname = 'ock' ORDER BY 1"
        ),
        [["onlyc", "false", "true", "0"]]
    );
}

/// Parent VALIDATE/DROP also reaches a renamed foreign key copy and the partition copies of
/// index-backed key constraints (which have their own names and indexes).
#[test]
fn partition_parent_validates_and_drops_foreign_key_and_key_copies() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE fr (id int PRIMARY KEY);
         CREATE TABLE fp (id int, rid int) PARTITION BY RANGE (id);
         CREATE TABLE fp1 PARTITION OF fp FOR VALUES FROM (0) TO (100);
         ALTER TABLE fp ADD CONSTRAINT fp_fk FOREIGN KEY (rid) REFERENCES fr(id) NOT VALID;
         ALTER TABLE fp1 RENAME CONSTRAINT fp_fk TO child_fk",
    )
    .expect("fk schema");
    let fk = "SELECT conrelid::regclass::text, conname, convalidated::text FROM pg_constraint
                WHERE conrelid IN ('fp'::regclass, 'fp1'::regclass) AND contype = 'f' ORDER BY 1";
    assert_eq!(rows(&mut c, fk), [["fp", "fp_fk", "false"], ["fp1", "child_fk", "false"]]);
    c.batch_execute("ALTER TABLE fp VALIDATE CONSTRAINT fp_fk").expect("validate renamed fk");
    assert_eq!(rows(&mut c, fk), [["fp", "fp_fk", "true"], ["fp1", "child_fk", "true"]]);
    c.batch_execute("ALTER TABLE fp DROP CONSTRAINT fp_fk").expect("drop renamed fk");
    assert_eq!(rows(&mut c, fk), Vec::<Vec<String>>::new());

    c.batch_execute(
        "CREATE TABLE dp (id int, x int, PRIMARY KEY (id, x)) PARTITION BY RANGE (x);
         CREATE TABLE dp1 PARTITION OF dp FOR VALUES FROM (0) TO (100);
         ALTER TABLE dp DROP CONSTRAINT dp_pkey",
    )
    .expect("drop partitioned primary key");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname FROM pg_constraint
               WHERE conrelid IN ('dp'::regclass, 'dp1'::regclass) AND contype = 'p' ORDER BY 1"
        ),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('dp'::regclass, 'dp1'::regclass) ORDER BY 1"),
        Vec::<Vec<String>>::new()
    );
}

/// `ONLY` still drops or validates partition copies of foreign keys and key constraints, while
/// CHECK and NOT NULL copies stay local when `ONLY` is given.
#[test]
fn only_drop_and_validate_constraints_match_partition_rules() {
    let (_db, mut c) = setup();
    // ONLY DROP CONSTRAINT of a foreign key removes the partition copy.
    c.batch_execute(
        "CREATE TABLE ofk_r (id int PRIMARY KEY);
         CREATE TABLE ofk_p (id int, rid int) PARTITION BY RANGE (id);
         CREATE TABLE ofk_c PARTITION OF ofk_p FOR VALUES FROM (0) TO (100);
         ALTER TABLE ofk_p ADD CONSTRAINT ofk_fk FOREIGN KEY (rid) REFERENCES ofk_r(id) NOT VALID;
         ALTER TABLE ONLY ofk_p DROP CONSTRAINT ofk_fk",
    )
    .expect("only drop partitioned fk");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname FROM pg_constraint
               WHERE conrelid IN ('ofk_p'::regclass, 'ofk_c'::regclass) AND contype = 'f' ORDER BY 1"
        ),
        Vec::<Vec<String>>::new()
    );

    // ONLY DROP CONSTRAINT of a primary key or unique constraint removes partition copies and
    // their indexes.
    c.batch_execute(
        "CREATE TABLE ok_p (id int, x int, PRIMARY KEY (id, x), UNIQUE (x, id)) PARTITION BY RANGE (x);
         CREATE TABLE ok_c PARTITION OF ok_p FOR VALUES FROM (0) TO (100);
         ALTER TABLE ONLY ok_p DROP CONSTRAINT ok_p_pkey",
    )
    .expect("only drop partitioned pk");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname FROM pg_constraint
               WHERE conrelid IN ('ok_p'::regclass, 'ok_c'::regclass) AND contype IN ('p', 'u') ORDER BY 1"
        ),
        [["ok_c", "ok_c_x_id_key"], ["ok_p", "ok_p_x_id_key"]]
    );
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('ok_p'::regclass, 'ok_c'::regclass) ORDER BY 1"),
        [["ok_c_x_id_key"], ["ok_p_x_id_key"]]
    );
    c.batch_execute("ALTER TABLE ONLY ok_p DROP CONSTRAINT ok_p_x_id_key").expect("only drop partitioned unique");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname FROM pg_constraint
               WHERE conrelid IN ('ok_p'::regclass, 'ok_c'::regclass) AND contype IN ('p', 'u') ORDER BY 1"
        ),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        rows(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid IN ('ok_p'::regclass, 'ok_c'::regclass) ORDER BY 1"),
        Vec::<Vec<String>>::new()
    );

    // ONLY VALIDATE CONSTRAINT of a partitioned foreign key validates the partition copy too.
    c.batch_execute(
        "CREATE TABLE ovf_r (id int PRIMARY KEY);
         CREATE TABLE ovf_p (id int, rid int) PARTITION BY RANGE (id);
         CREATE TABLE ovf_c PARTITION OF ovf_p FOR VALUES FROM (0) TO (100);
         ALTER TABLE ovf_p ADD CONSTRAINT ovf_fk FOREIGN KEY (rid) REFERENCES ovf_r(id) NOT VALID",
    )
    .expect("partitioned fk schema");
    let fk = "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint WHERE conname = 'ovf_fk' ORDER BY 1";
    assert_eq!(rows(&mut c, fk), [["ovf_c", "false"], ["ovf_p", "false"]]);
    c.batch_execute("ALTER TABLE ONLY ovf_p VALIDATE CONSTRAINT ovf_fk").expect("only validate partitioned fk");
    assert_eq!(rows(&mut c, fk), [["ovf_c", "true"], ["ovf_p", "true"]]);

    // DROP CONSTRAINT of a NOT NULL constraint: without ONLY it reaches partitions; with ONLY
    // the partition keeps it as its own local constraint.
    c.batch_execute(
        "CREATE TABLE nn_p (x int NOT NULL, y int) PARTITION BY RANGE (y);
         CREATE TABLE nn_c PARTITION OF nn_p FOR VALUES FROM (0) TO (100);
         ALTER TABLE nn_p DROP CONSTRAINT nn_p_x_not_null",
    )
    .expect("drop partitioned not null");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname FROM pg_constraint
               WHERE conrelid IN ('nn_p'::regclass, 'nn_c'::regclass) AND contype = 'n' AND conname = 'nn_p_x_not_null' ORDER BY 1"
        ),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attnotnull::text FROM pg_attribute
               WHERE attrelid IN ('nn_p'::regclass, 'nn_c'::regclass) AND attname = 'x' ORDER BY 1"
        ),
        [["nn_c", "false"], ["nn_p", "false"]]
    );
    c.batch_execute(
        "CREATE TABLE onn_p (x int NOT NULL, y int) PARTITION BY RANGE (y);
         CREATE TABLE onn_c PARTITION OF onn_p FOR VALUES FROM (0) TO (100);
         ALTER TABLE ONLY onn_p DROP CONSTRAINT onn_p_x_not_null",
    )
    .expect("only drop partitioned not null");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, conislocal::text, coninhcount::text FROM pg_constraint
               WHERE conrelid IN ('onn_p'::regclass, 'onn_c'::regclass) AND contype = 'n' ORDER BY 1"
        ),
        [["onn_c", "onn_p_x_not_null", "true", "0"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attnotnull::text FROM pg_attribute
               WHERE attrelid IN ('onn_p'::regclass, 'onn_c'::regclass) AND attname = 'x' ORDER BY 1"
        ),
        [["onn_c", "true"], ["onn_p", "false"]]
    );
}

/// Parent VALIDATE/DROP of a NOT VALID check reaches regular inheritance children too.
#[test]
fn not_valid_check_validate_and_drop_reach_inherited_children() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE ip (x int);
         CREATE TABLE ic () INHERITS (ip);
         CREATE TABLE ig () INHERITS (ic);
         ALTER TABLE ip ADD CONSTRAINT ick CHECK (x > 0) NOT VALID",
    )
    .expect("schema");
    let states = "SELECT conrelid::regclass::text, convalidated::text, conislocal::text, coninhcount::text
                    FROM pg_constraint WHERE conname = 'ick' ORDER BY 1";
    assert_eq!(rows(&mut c, states), [["ic", "false", "false", "1"], ["ig", "false", "false", "1"], ["ip", "false", "true", "0"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY ip VALIDATE CONSTRAINT ick"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    c.batch_execute("ALTER TABLE ip VALIDATE CONSTRAINT ick").expect("validate inherited parent");
    assert_eq!(rows(&mut c, states), [["ic", "true", "false", "1"], ["ig", "true", "false", "1"], ["ip", "true", "true", "0"]]);
    c.batch_execute("ALTER TABLE ip DROP CONSTRAINT ick").expect("drop inherited check");
    assert_eq!(rows(&mut c, states), Vec::<Vec<String>>::new());
}

/// p (range k: p1 [0, 10), p2 [10, 20)) holding 1 a, 2 b, 3 c, 11 d, 12 e.
fn moving_schema(c: &mut postgres::Client) {
    c.batch_execute(
        "CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20);
         INSERT INTO p VALUES (1, 'a'), (2, 'b'), (3, 'c'), (11, 'd'), (12, 'e')",
    )
    .expect("schema");
}

#[test]
fn update_returns_moved_rows_in_scan_order() {
    let (_db, mut c) = setup();
    moving_schema(&mut c);
    // 2 moves to p2 and 12 to p1: each comes back where the scan reached it (#186).
    assert_eq!(
        rows(
            &mut c,
            "UPDATE p SET k = CASE k WHEN 2 THEN 15 WHEN 12 THEN 5 ELSE k END, v = v || '!'
             RETURNING k::text, v, tableoid::regclass::text"
        ),
        [["1", "a!", "p1"], ["15", "b!", "p2"], ["3", "c!", "p1"], ["11", "d!", "p2"], ["5", "e!", "p1"]]
    );
    // A moved row is stored in its new partition when the scan reaches it: 15 entered p2
    // before p2's own rows were rewritten.
    assert_eq!(
        rows(&mut c, "SELECT k::text, tableoid::regclass::text FROM p"),
        [["1", "p1"], ["3", "p1"], ["5", "p1"], ["15", "p2"], ["11", "p2"]]
    );
    // The scan of p2 does not see the rows moved into it.
    assert_eq!(
        rows(&mut c, "UPDATE p SET k = k + 10 WHERE k < 10 RETURNING k::text, tableoid::regclass::text"),
        [["11", "p2"], ["13", "p2"], ["15", "p2"]]
    );
    assert_eq!(rows(&mut c, "SELECT string_agg(k::text, ',') FROM p"), [["15,11,11,13,15"]]);
}

#[test]
fn update_moves_rows_through_sub_and_default_partitions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE m (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10) PARTITION BY LIST (b);
         CREATE TABLE m1x PARTITION OF m1 FOR VALUES IN (1);
         CREATE TABLE m1y PARTITION OF m1 FOR VALUES IN (2);
         CREATE TABLE md PARTITION OF m DEFAULT;
         INSERT INTO m VALUES (1, 1), (2, 2), (3, 1), (4, 2), (50, 1)",
    )
    .expect("schema");
    let all = "SELECT a::text, b::text, tableoid::regclass::text FROM m";
    assert_eq!(
        rows(&mut c, "UPDATE m SET b = 3 - b WHERE a < 4 RETURNING a::text, b::text, tableoid::regclass::text"),
        [["1", "2", "m1y"], ["3", "2", "m1y"], ["2", "1", "m1x"]]
    );
    assert_eq!(rows(&mut c, all), [["2", "1", "m1x"], ["4", "2", "m1y"], ["1", "2", "m1y"], ["3", "2", "m1y"], ["50", "1", "md"]]);
    // Into the default partition, scanned last: moved rows are not seen there again.
    assert_eq!(
        rows(&mut c, "UPDATE m SET a = a + 100 WHERE a IN (1, 4, 50) RETURNING a::text, tableoid::regclass::text"),
        [["104", "md"], ["101", "md"], ["150", "md"]]
    );
    assert_eq!(rows(&mut c, all), [["2", "1", "m1x"], ["3", "2", "m1y"], ["104", "2", "md"], ["101", "2", "md"], ["150", "1", "md"]]);
    // An UPDATE of the sub-partitioned table moves rows between its own partitions.
    assert_eq!(
        rows(&mut c, "UPDATE m1 SET b = 3 - b RETURNING a::text, b::text, tableoid::regclass::text"),
        [["2", "2", "m1y"], ["3", "1", "m1x"]]
    );
    assert_eq!(rows(&mut c, "SELECT string_agg(a::text, ',') FROM m"), [["3,2,104,101,150"]]);
    // A moved row's unique key is checked when it arrives.
    c.batch_execute(
        "CREATE TABLE w (k int UNIQUE) PARTITION BY RANGE (k);
         CREATE TABLE w1 PARTITION OF w FOR VALUES FROM (0) TO (10);
         CREATE TABLE w2 PARTITION OF w FOR VALUES FROM (10) TO (20);
         INSERT INTO w VALUES (1), (11)",
    )
    .expect("w");
    let e = expect_code(c.batch_execute("UPDATE w SET k = CASE k WHEN 1 THEN 11 ELSE 15 END"), "23505");
    assert_eq!(message(&e), "duplicate key value violates unique constraint \"w2_k_key\"");
}

#[test]
fn drop_schema_cascade_lists_partitioned_tables_not_partitions() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA dt;
         CREATE TABLE dt.r (k int);
         CREATE TABLE dt.a (id serial, k int) PARTITION BY RANGE (k);
         CREATE INDEX ON dt.a (k);
         CREATE TABLE dt.a1 PARTITION OF dt.a FOR VALUES FROM (0) TO (10);
         CREATE TABLE dt.a2 PARTITION OF dt.a FOR VALUES FROM (10) TO (20) PARTITION BY LIST (id);
         CREATE TABLE dt.a2x PARTITION OF dt.a2 FOR VALUES IN (1);
         CREATE TABLE dt.b (k int PRIMARY KEY) PARTITION BY LIST (k);
         CREATE TABLE dt.b1 PARTITION OF dt.b FOR VALUES IN (1);
         CREATE VIEW dt.vb1 AS SELECT * FROM dt.b1",
    )
    .expect("schema");
    // The partitioned tables are listed, not their partitions, indexes or owned sequences (#186).
    let mut raw = crate::support::RawConn::connect(&db, &mut c);
    let r = raw.query("DROP SCHEMA dt CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.notices,
        ["drop cascades to 4 other objects\ndrop cascades to table dt.r\ndrop cascades to table dt.a\n\
          drop cascades to table dt.b\ndrop cascades to view dt.vb1"]
    );
}

/// The trailing spaces of a `character(n)` key do not count: a row goes to the partition whose bound
/// is the value without them.
#[test]
fn character_keys_ignore_trailing_spaces() {
    let db = crate::support::TestDb::new();
    let mut c = db.connect();
    c.batch_execute(
        "CREATE TABLE l (k char(3), v int) PARTITION BY LIST (k); CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('a'); \
         CREATE TABLE r (k char(3), v int) PARTITION BY RANGE (k); \
         CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (MINVALUE) TO ('m'); CREATE TABLE r2 PARTITION OF r FOR VALUES FROM ('m') TO (MAXVALUE); \
         INSERT INTO l VALUES ('a', 1), ('a  ', 2); INSERT INTO l1 VALUES ('a', 3); \
         INSERT INTO r VALUES ('m', 1), (E'm\\t', 2), ('l', 3)",
    )
    .expect("setup");
    let rows = |c: &mut postgres::Client, sql: &str| -> Vec<(String, i32)> {
        c.query(sql, &[]).expect(sql).iter().map(|r| (r.get(0), r.get(1))).collect()
    };
    let l = rows(&mut c, "SELECT tableoid::regclass::text, v FROM l ORDER BY v");
    assert_eq!(l, [("l1".to_owned(), 1), ("l1".to_owned(), 2), ("l1".to_owned(), 3)]);
    let r = rows(&mut c, "SELECT tableoid::regclass::text, v FROM r ORDER BY v");
    assert_eq!(r, [("r2".to_owned(), 1), ("r2".to_owned(), 2), ("r1".to_owned(), 3)]);
    // The default partition may not take what the partition of 'a' would.
    let err = c.batch_execute("CREATE TABLE l0 PARTITION OF l DEFAULT; INSERT INTO l0 VALUES ('a', 4)").expect_err("wrong partition");
    assert_eq!(err.code().map(postgres::error::SqlState::code), Some("23514"));
}

/// Two list partitions may not have bounds that are equal as the key compares them: `'a'` and `'a  '`
/// of a `character`. Within one bound such a value counts once.
#[test]
fn list_bounds_overlap_as_the_key_compares_them() {
    let db = crate::support::TestDb::new();
    let mut c = db.connect();
    c.batch_execute("CREATE TABLE l (k char(3)) PARTITION BY LIST (k); CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('a')").expect("setup");
    let err = c.batch_execute("CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('b', 'a  ')").expect_err("overlap");
    let err = err.as_db_error().expect("a server error");
    assert_eq!((err.code().code(), err.message()), ("42P17", "partition \"l2\" would overlap partition \"l1\""));
    c.batch_execute("CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('b', 'b  ')").expect("one value twice");
}

/// A `character` parameter keeps the trailing spaces it is bound with, which count only where it is
/// one: `length($1)`, `$1::text` and `$1 = 'a'` see it without them. Pruning folds these too, and an
/// UPDATE or DELETE runs on the partitions it leaves only.
#[test]
fn padded_character_parameters_reach_the_partition_of_their_rows() {
    let db = crate::support::TestDb::new();
    let mut c = db.connect();
    c.batch_execute(
        "CREATE TABLE ch (k char(3), v int) PARTITION BY HASH (k); \
         CREATE TABLE ch0 PARTITION OF ch FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
         CREATE TABLE ch1 PARTITION OF ch FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
         CREATE TABLE tx (k text, v int) PARTITION BY LIST (k); CREATE TABLE tx1 PARTITION OF tx FOR VALUES IN ('a'); \
         CREATE TABLE txd PARTITION OF tx DEFAULT; \
         CREATE TABLE vc (k varchar(9), v int) PARTITION BY LIST (k); CREATE TABLE vc1 PARTITION OF vc FOR VALUES IN ('a'); \
         CREATE TABLE vcd PARTITION OF vc DEFAULT; \
         INSERT INTO ch VALUES ('a', 1), ('b', 2); INSERT INTO tx VALUES ('a', 1), ('b', 2), ('a  ', 3); INSERT INTO vc SELECT * FROM tx; \
         CREATE FUNCTION del(p bpchar) RETURNS SETOF int LANGUAGE plpgsql AS \
         'BEGIN RETURN QUERY DELETE FROM tx WHERE k = p::text AND length(p) = 1 RETURNING v; END'",
    )
    .expect("setup");
    let mut wrong = Vec::new();
    let mut check = |ty: &str, value: &str, table: &str, condition: &str, expected: &[i32]| {
        for (dml, from) in [("DELETE FROM", ""), ("UPDATE", " SET v = v")] {
            let sql = format!("PREPARE p({ty}) AS {dml} {table}{from} WHERE {condition} RETURNING v");
            c.batch_execute(&format!("BEGIN; {sql}")).expect(&sql);
            let mut rows: Vec<i32> = c
                .simple_query(&format!("EXECUTE p('{value}')"))
                .expect(&sql)
                .iter()
                .filter_map(|m| if let postgres::SimpleQueryMessage::Row(r) = m { r.get(0)?.parse().ok() } else { None })
                .collect();
            rows.sort_unstable();
            if rows != expected {
                wrong.push(format!("{sql}: {rows:?}, not {expected:?}"));
            }
            c.batch_execute("ROLLBACK; DEALLOCATE p").expect("rollback");
        }
    };
    for (table, condition, expected) in [
        ("ch", "k = $1", &[1][..]),
        ("ch", "k = $1 AND length($1) = 1", &[1]),
        ("ch", "k = $1 AND length($1) = 3", &[]),
        ("ch", "k = 'a' AND $1 = 'a'", &[1]),
        ("ch", "k = 'a' AND $1 IN ('a', 'c')", &[1]),
        ("tx", "k = $1", &[1]),
        ("tx", "k = $1::text", &[1]),
        ("tx", "k = $1::varchar::text", &[1]),
        ("tx", "k = $1 || ''", &[1]),
        ("tx", "k IN ($1::text, 'c')", &[1]),
        ("tx", "k = ANY (ARRAY[$1::text])", &[1]),
        ("tx", "k = 'a' AND $1 = 'a'", &[1]),
        ("tx", "k = 'a' AND $1 <> 'a'", &[]),
        ("tx", "k = 'a' AND $1::text = 'a  '", &[]),
        ("tx", "k = 'a  ' AND length($1) = 1", &[3]),
        ("vc", "k = $1::varchar", &[1]),
        ("vc", "k = 'a' AND length($1) = 1", &[1]),
    ] {
        check("bpchar", "a  ", table, condition, expected);
    }
    // A text has its spaces everywhere.
    check("text", "a  ", "tx", "k = $1 AND length($1) = 3", &[3]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let deleted: Vec<i32> = c.query("SELECT * FROM del('a  ')", &[]).expect("function").iter().map(|r| r.get(0)).collect();
    assert_eq!(deleted, [1]);
}

/// The view renames the key, and the partitions' columns are in another order than the table's: parameters of the
/// rows, of ON CONFLICT and of conditions stay with their columns, and nothing is stored outside the partitions.
#[test]
fn writes_through_a_view_reach_the_partitions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE vq (k int PRIMARY KEY, n int, s text DEFAULT 'd') PARTITION BY RANGE (k);
         CREATE TABLE vq1 (s text, n int, k int NOT NULL);
         ALTER TABLE vq ATTACH PARTITION vq1 FOR VALUES FROM (0) TO (10);
         CREATE TABLE vq2 PARTITION OF vq FOR VALUES FROM (10) TO (20);
         CREATE VIEW vv AS SELECT n AS k, k AS id FROM vq WHERE n < 100 WITH CHECK OPTION",
    )
    .expect("schema");
    let stored = |c: &mut postgres::Client| -> Vec<(String, i32, i32, String)> {
        let rows = c.query("SELECT tableoid::regclass::text, k, n, s FROM vq ORDER BY k", &[]).expect("rows");
        rows.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect()
    };
    let row = |part: &str, k: i32, n: i32| (part.to_owned(), k, n, "d".to_owned());

    let upsert = "INSERT INTO vv (id, k) VALUES ($1, $2), ($3, $4) ON CONFLICT (id) DO UPDATE SET k = excluded.k + $5 RETURNING id, k + $6";
    for (added, expected) in [(0, [(1, 6), (11, 7)]), (30, [(1, 36), (11, 37)])] {
        let r = c.query(upsert, &[&1, &5, &11, &6, &added, &1]).expect("upsert");
        assert_eq!(r.iter().map(|r| (r.get(0), r.get(1))).collect::<Vec<(i32, i32)>>(), expected);
    }
    assert_eq!(stored(&mut c), [row("vq1", 1, 35), row("vq2", 11, 36)]);

    // To the other partition, where the view's CHECK OPTION holds too.
    let update = "UPDATE vv SET id = $2, k = $3 WHERE id = $1 RETURNING old.id, new.id, k";
    expect_code(c.query(update, &[&1, &12, &100]), "44000");
    let r = c.query_one(update, &[&1, &12, &8]).expect("update");
    assert_eq!((r.get::<_, i32>(0), r.get::<_, i32>(1), r.get::<_, i32>(2)), (1, 12, 8));
    assert_eq!(stored(&mut c), [row("vq2", 11, 36), row("vq2", 12, 8)]);

    assert_eq!(c.execute("DELETE FROM vv WHERE id = $1 OR k = $2", &[&11, &8]).expect("delete"), 2);
    assert_eq!(stored(&mut c), []);
}

#[test]
fn on_conflict_update_does_not_move_a_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (a int PRIMARY KEY, b int) PARTITION BY RANGE (a);
         CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10);
         CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20);
         INSERT INTO q VALUES (1, 1)",
    )
    .expect("setup");
    // The partition itself fails the same way: not with `violates partition constraint`, as an UPDATE of it does.
    for target in ["q", "q1"] {
        let sql = format!("INSERT INTO {target} VALUES (1, 1) ON CONFLICT (a) DO UPDATE SET a = 12");
        let e = expect_code(c.batch_execute(&sql), "0A000");
        assert_eq!(message(&e), "invalid ON UPDATE specification");
        assert_eq!(detail(&e).as_deref(), Some("The result tuple would appear in a different partition than the original tuple."));
    }
    assert_eq!(rows(&mut c, "SELECT tableoid::regclass::text, a::text FROM q"), [["q1", "1"]]);
}

/// Each row moves before the next is looked at, so the first row that fails gives the error, whether it
/// cannot be moved or cannot be computed.
#[test]
fn update_reports_a_row_that_cannot_move_before_a_later_error() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE m (k int, v int, s text) PARTITION BY LIST (k);
         CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1, 2);
         CREATE TABLE m2 PARTITION OF m (s NOT NULL, UNIQUE (v)) FOR VALUES IN (3);
         INSERT INTO m VALUES (1, 8, 'a'), (2, 0, NULL), (3, 7, 'c')",
    )
    .expect("setup");
    let no_partition = "no partition of relation \"m\" found for row";
    let duplicate = "duplicate key value violates unique constraint \"m2_v_key\"";
    let null = "null value in column \"s\" of relation \"m2\" violates not-null constraint";
    for (set, expected, text) in [
        ("k = 9 + 1 / v", "23514", no_partition),
        ("k = 3, v = 7 + 0 / v", "23505", duplicate),
        // A later row without a partition does not hide what is wrong with the first.
        ("k = CASE v WHEN 8 THEN 3 ELSE 9 END, v = 7", "23505", duplicate),
        ("k = 3, s = CASE v WHEN 8 THEN NULL ELSE (1 / v)::text END", "23502", null),
        // The first row can move: the second row's error.
        ("k = 3 + 0 / v", "22012", "division by zero"),
        ("k = CASE v WHEN 8 THEN 3 ELSE 9 END", "23514", no_partition),
    ] {
        let e = expect_code(c.batch_execute(&format!("UPDATE m SET {set} WHERE k < 3")), expected);
        assert_eq!(message(&e), text, "{set}");
    }
    // Nothing moved.
    assert_eq!(
        rows(&mut c, "SELECT tableoid::regclass::text, k::text, v::text FROM m ORDER BY k"),
        [["m1", "1", "8"], ["m1", "2", "0"], ["m2", "3", "7"]]
    );
}

/// A bound prints as `get_const_expr` prints a constant without its type: only an `integer`, a `numeric` with a
/// decimal point and a `boolean` have no quotes, and no negative number. It has the key's type modifier.
#[test]
fn bounds_print_as_constants_of_the_key_type() {
    let (_db, mut c) = setup();
    c.batch_execute("SET timezone = 'UTC'; CREATE DOMAIN amount AS numeric(6,2)").expect("setup");
    let bound = "SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'p1'";
    for (column, key, values, printed) in [
        ("smallint", "k", "1, -1", "'1', '-1'"),
        ("integer", "k", "1, -1", "1, '-1'"),
        ("bigint", "k", "1, -1, NULL", "'1', '-1', NULL"),
        ("numeric", "k", "1, 1.5, -1, -1.5, 'NaN'", "'1', 1.5, '-1', '-1.5', 'NaN'"),
        ("real", "k", "1.5, 2", "'1.5', '2'"),
        ("double precision", "k", "1, 1.5, 1e30", "'1', '1.5', '1e+30'"),
        ("oid", "k", "1", "'1'"),
        ("boolean", "k", "true, false", "true, false"),
        ("text", "k", "'it''s', 1", "'it''s', '1'"),
        // With a type modifier. Values it makes equal are one.
        ("numeric(6,2)", "k", "1, 1.001, 2.345", "1.00, 2.35"),
        ("amount", "k", "1, 2.345", "'1.00', '2.35'"),
        ("numeric(6,2)[]", "k", "'{1,2.345}'", "'{1.00,2.35}'"),
        ("varchar(3)", "k", "'abc  ', 'de'", "'abc', 'de'"),
        ("char(3)", "k", "'a'", "'a  '"),
        ("timestamp(0)", "k", "'2024-01-01 00:00:00.6'", "'2024-01-01 00:00:01'"),
        ("timestamptz(0)", "k", "'2024-01-01 00:00:00.6+00'::timestamptz", "'2024-01-01 00:00:01+00'"),
        ("interval(0)", "k", "'1.6 s'", "'00:00:02'"),
        // An expression has the modifier its value has.
        ("numeric", "(k::numeric(6,2))", "1, 2.345", "1.00, 2.35"),
        ("numeric(6,2)", "(coalesce(k, k))", "1, 2.345", "1.00, 2.35"),
        ("numeric(6,2)", "(k + 1)", "1, 2.345", "'1', 2.345"),
    ] {
        let what = format!("{column} {key} IN ({values})");
        c.batch_execute(&format!(
            "CREATE TABLE p (k {column}) PARTITION BY LIST ({key}); CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({values})"
        ))
        .expect(&what);
        assert_eq!(rows(&mut c, bound), [[format!("FOR VALUES IN ({printed})")]], "{what}");
        c.batch_execute("DROP TABLE p").expect("drop");
    }
    c.batch_execute(
        "CREATE TABLE p (a bigint, b numeric(6,2)) PARTITION BY RANGE (a, b);
         CREATE TABLE p1 (a bigint, b numeric(6,2));
         ALTER TABLE p ATTACH PARTITION p1 FOR VALUES FROM (1, 1) TO (2, MAXVALUE)",
    )
    .expect("range");
    assert_eq!(rows(&mut c, bound), [["FOR VALUES FROM ('1', 1.00) TO ('2', MAXVALUE)"]]);
    let e = expect_code(c.batch_execute("CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (5, 1) TO (5, 1.001)"), "42P17");
    assert_eq!(detail(&e).as_deref(), Some("Specified lower bound ('5', 1.00) is greater than or equal to upper bound ('5', 1.00)."));
}

/// A bound that does not fit the key's type modifier is refused, and one that is rounded takes the rows that are.
#[test]
fn bounds_are_assigned_to_the_key_type_modifier() {
    let (_db, mut c) = setup();
    for (column, value, code, text) in [
        ("numeric(3,1)", "1000", "22003", "numeric field overflow"),
        ("varchar(3)", "'abcd'", "22001", "value too long for type character varying(3)"),
        ("varchar(3)", "'abcd'::text", "22001", "value too long for type character varying(3)"),
        ("char(3)", "'abcd'", "22001", "value too long for type character(3)"),
        ("bit(3)", "B'1'", "22026", "bit string length 1 does not match type bit(3)"),
    ] {
        c.batch_execute(&format!("CREATE TABLE p (k {column}) PARTITION BY LIST (k)")).expect(column);
        let e = expect_code(c.batch_execute(&format!("CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({value})")), code);
        assert_eq!(message(&e), text, "{column} {value}");
        c.batch_execute("DROP TABLE p").expect("drop");
    }
    c.batch_execute(
        "CREATE TABLE p (k numeric(6,2)) PARTITION BY LIST (k);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (2.345);
         INSERT INTO p VALUES (2.345)",
    )
    .expect("rounded");
    assert_eq!(rows(&mut c, "SELECT tableoid::regclass::text, k::text FROM p WHERE k = 2.35"), [["p1", "2.35"]]);
    let e = expect_code(c.batch_execute("CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2.351)"), "42P17");
    assert_eq!(message(&e), "partition \"p2\" would overlap partition \"p1\"");
}

/// A bound that no assignment cast converts to the type of the key (`transformPartitionBoundValue`, #922): the
/// error names the key part and points at the value.
#[test]
fn a_bound_of_another_type_than_the_key() {
    let (_db, mut c) = setup();
    c.batch_execute(
        r#"CREATE TABLE p (k numeric) PARTITION BY LIST (k);
           CREATE TABLE quoted ("My k" boolean) PARTITION BY LIST ("My k");
           CREATE TABLE r (a int, b date, t text) PARTITION BY RANGE (a, b, length(t), (a + 1));
           CREATE TABLE collated (k text[]) PARTITION BY LIST (k COLLATE "C");
           CREATE DOMAIN d AS int;
           CREATE TABLE domains (k d) PARTITION BY LIST (k);
           CREATE TABLE other (k numeric);"#,
    )
    .expect("setup");
    let mut fails = |sql: &str, value: &str, ty: &str, column: &str| {
        let e = expect_code(c.batch_execute(sql), "42804");
        let e = e.as_db_error().expect("db error");
        assert_eq!(e.message(), format!("specified value cannot be cast to type {ty} for column \"{column}\""), "{sql}");
        let at = sql.find(value).map(|i| postgres::error::ErrorPosition::Original(u32::try_from(i + 1).expect("short")));
        assert_eq!(e.position(), at.as_ref(), "{sql}");
    };
    fails("CREATE TABLE x PARTITION OF p FOR VALUES IN (1.5::text)", "1.5", "numeric", "k");
    fails("CREATE TABLE x PARTITION OF p FOR VALUES IN (1, 2, true)", "true", "numeric", "k");
    fails("CREATE TABLE x PARTITION OF p FOR VALUES IN (NULL::text)", "NULL", "numeric", "k");
    fails("ALTER TABLE p ATTACH PARTITION other FOR VALUES IN (1.5::text)", "1.5", "numeric", "k");
    // Only an explicit cast makes a boolean of an integer.
    fails("CREATE TABLE x PARTITION OF quoted FOR VALUES IN (1)", "1", "boolean", "My k");
    fails("CREATE TABLE x PARTITION OF collated FOR VALUES IN (7)", "7", "text[]", "k");
    fails("CREATE TABLE x PARTITION OF domains FOR VALUES IN ('1'::text)", "'1'", "d", "k");
    let range = |from: &str| format!("CREATE TABLE x PARTITION OF r FOR VALUES FROM ({from}) TO (9, '2030-01-01', 9, 9)");
    fails(&range("true, '2020-01-01', 1, 1"), "true", "integer", "a");
    fails(&range("1, 77, 1, 1"), "77", "date", "b");
    fails(&range("1, '2020-01-01', true, 1"), "true", "integer", "length(t)");
    fails(&range("1, '2020-01-01', 1, true"), "true", "integer", "(a + 1)");
}

/// The error points at the value itself, not at an equal one before it in the statement, and names a key that is
/// an expression on one line (#954).
#[test]
fn a_bound_of_another_type_among_equal_values() {
    let (_db, mut c) = setup();
    c.batch_execute(
        r#"CREATE TABLE r (a int, b date) PARTITION BY RANGE (a, b);
           CREATE TABLE other (a int, b date);
           CREATE COLLATION mine FROM "C";
           CREATE TABLE collated (a text COLLATE mine, n int, b date) PARTITION BY RANGE (a, n, b);
           CREATE TABLE plain (a text COLLATE mine, n int, b date);
           CREATE TABLE cases (k int) PARTITION BY RANGE ((CASE WHEN k > 0 THEN 1 END));
           CREATE TABLE nested (k int) PARTITION BY LIST ((CASE WHEN k > 0 THEN CASE k WHEN 1 THEN 2 END ELSE 3 END));"#,
    )
    .expect("setup");
    // `^` marks the value the error points at.
    let mut fails = |marked: &str, ty: &str, column: &str| {
        let at = marked.find('^').expect("a mark") + 1;
        let sql = marked.replace('^', "");
        let e = expect_code(c.batch_execute(&sql), "42804");
        let e = e.as_db_error().expect("db error");
        assert_eq!(e.message(), format!("specified value cannot be cast to type {ty} for column \"{column}\""), "{sql}");
        let at = postgres::error::ErrorPosition::Original(u32::try_from(at).expect("short"));
        assert_eq!(e.position(), Some(&at), "{sql}");
    };
    for bound in [
        "FROM (1, ^1) TO (9, '2030-01-01')",
        "FROM (1, '2020-01-01') TO (1, ^1)",
        "FROM (1, MINVALUE) TO (1, ^1)",
        "FROM (1+1, ^1) TO (9, '2030-01-01')",
        "FROM (1, (^1)) TO (9, '2030-01-01')",
        "FROM (1, ^1+1) TO (9, '2030-01-01')",
        "FROM (1, ^-1) TO (9, '2030-01-01')",
        "FROM (abs(1), ^abs(1)) TO (9, '2030-01-01')",
        "FROM (1, ^1::int) TO (9, '2030-01-01')",
    ] {
        fails(&format!("CREATE TABLE x PARTITION OF r FOR VALUES {bound}"), "date", "b");
        fails(&format!("CREATE TABLE x PARTITION OF r (a DEFAULT 1) FOR VALUES {bound}"), "date", "b");
        fails(&format!("ALTER TABLE r ATTACH PARTITION other FOR VALUES {bound}"), "date", "b");
    }
    // A user collation in another value of the bound.
    for bound in [
        "FROM ('a' COLLATE mine, 1, ^1) TO ('b', 1, '2030-01-01')",
        "FROM ('a', 1, '2020-01-01') TO ('b' COLLATE mine, 1, ^1)",
        "FROM ('a' COLLATE public.mine, 1, ^1) TO ('b' COLLATE mine, 1, '2030-01-01')",
    ] {
        fails(&format!("CREATE TABLE x PARTITION OF collated FOR VALUES {bound}"), "date", "b");
        fails(&format!("ALTER TABLE collated ATTACH PARTITION plain FOR VALUES {bound}"), "date", "b");
    }
    let case = "CASE WHEN (k > 0) THEN 1 ELSE NULL::integer END";
    fails("CREATE TABLE x PARTITION OF cases FOR VALUES FROM (^true) TO (1)", "integer", case);
    let case = "CASE WHEN (k > 0) THEN CASE k WHEN 1 THEN 2 ELSE NULL::integer END ELSE 3 END";
    fails("CREATE TABLE x PARTITION OF nested FOR VALUES IN (1, ^true)", "integer", case);
}

#[test]
fn a_bound_converted_by_a_users_assignment_cast() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE p (k numeric) PARTITION BY LIST (k)").expect("create");
    let create = "CREATE TABLE p1 PARTITION OF p FOR VALUES IN ('1.5'::text)";
    c.batch_execute("CREATE CAST (text AS numeric) WITH INOUT").expect("explicit cast");
    expect_code(c.batch_execute(create), "42804");
    c.batch_execute("DROP CAST (text AS numeric); CREATE CAST (text AS numeric) WITH INOUT AS ASSIGNMENT").expect("assignment cast");
    c.batch_execute(create).expect("a user's assignment cast converts the bound");
    c.batch_execute("INSERT INTO p1 VALUES (1.5)").expect("the value of the bound");
}
