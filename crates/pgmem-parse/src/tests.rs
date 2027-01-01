use super::*;
use pgmem_ir::{Expr, IsolationLevel, Literal, SelectItem, SetExpr, TransactionModes};

fn one(sql: &str) -> Statement {
    parse_one(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn select_exprs(sql: &str) -> Vec<Expr> {
    match one(sql) {
        Statement::Query(q) => match q.body {
            SetExpr::Select(s) => s
                .projection
                .into_iter()
                .map(|i| match i {
                    SelectItem::Expr { expr, .. } => expr,
                    other => panic!("{other:?}"),
                })
                .collect(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn identifiers_fold_like_postgres() {
    let exprs = select_exprs(r#"SELECT Foo, "Bar", t.BAZ FROM t"#);
    assert_eq!(exprs[0], Expr::Column(vec!["foo".into()]));
    assert_eq!(exprs[1], Expr::Column(vec!["Bar".into()]));
    assert_eq!(exprs[2], Expr::Column(vec!["t".into(), "baz".into()]));
}

#[test]
fn negative_literals_fold() {
    let exprs = select_exprs("SELECT -2147483648, -1.5, $3");
    assert_eq!(exprs[0], Expr::Literal(Literal::Integer("-2147483648".into())));
    assert_eq!(exprs[1], Expr::Literal(Literal::Decimal("-1.5".into())));
    assert_eq!(exprs[2], Expr::Param(3));
}

#[test]
fn special_forms_become_functions() {
    let exprs = select_exprs("SELECT EXTRACT(year FROM now()), POSITION('b' IN 'abc'), TRIM(BOTH 'x' FROM 'xax'), CURRENT_TIMESTAMP");
    let names: Vec<String> = exprs
        .iter()
        .map(|e| match e {
            Expr::Function(f) => f.name.base().to_owned(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(names, ["extract", "position", "btrim", "current_timestamp"]);
}

#[test]
fn utility_statements() {
    assert!(matches!(one("BEGIN"), Statement::Transaction(TransactionStmt::Begin(_))));
    assert!(matches!(
        one("START TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
        Statement::Transaction(TransactionStmt::Begin(TransactionModes { isolation: Some(IsolationLevel::Serializable), .. }))
    ));
    let modes = |isolation, read_only, deferrable| TransactionModes { isolation, read_only, deferrable };
    assert_eq!(
        one("BEGIN WORK ISOLATION LEVEL READ UNCOMMITTED, READ WRITE NOT DEFERRABLE"),
        Statement::Transaction(TransactionStmt::Begin(modes(Some(IsolationLevel::ReadUncommitted), Some(false), Some(false))))
    );
    assert_eq!(
        one("SET LOCAL TRANSACTION READ ONLY NOT DEFERRABLE, DEFERRABLE"),
        Statement::Transaction(TransactionStmt::SetTransaction(modes(None, Some(true), Some(true))))
    );
    assert_eq!(
        one("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ DEFERRABLE"),
        Statement::Transaction(TransactionStmt::SetSessionCharacteristics(modes(Some(IsolationLevel::RepeatableRead), None, Some(true))))
    );
    for sql in ["SET TRANSACTION SNAPSHOT '1-1'", "SET LOCAL TRANSACTION SNAPSHOT '1-1'", "SET SESSION TRANSACTION SNAPSHOT '1-1'"] {
        assert!(parse_one(sql).is_ok(), "{sql}");
    }
    assert!(matches!(one("END"), Statement::Transaction(TransactionStmt::Commit { .. })));
    assert!(matches!(one("ABORT"), Statement::Transaction(TransactionStmt::Rollback { .. })));
    assert_eq!(one("ROLLBACK TO SAVEPOINT sp1"), Statement::Transaction(TransactionStmt::RollbackTo("sp1".into())));
    assert_eq!(
        one("COMMENT ON TABLE t IS 'x'"),
        Statement::Comment { target: pgmem_ir::CommentTarget::Table, name: pgmem_ir::ObjectName(vec!["t".into()]), text: Some("x".into()) }
    );
    assert_eq!(
        one("COMMENT ON COLUMN t.c IS NULL"),
        Statement::Comment {
            target: pgmem_ir::CommentTarget::Column,
            name: pgmem_ir::ObjectName(vec!["t".into(), "c".into()]),
            text: None
        }
    );
    assert_eq!(one("DISCARD ALL"), Statement::Discard(pgmem_ir::DiscardKind::All));
    assert!(matches!(one("SET search_path TO \"$user\", public"), Statement::Set { .. }));
    assert_eq!(one(""), Statement::Empty);
}

#[test]
fn database_ddl() {
    assert_eq!(one("CREATE DATABASE t1"), Statement::CreateDatabase { name: "t1".into(), template: None });
    assert_eq!(one("CREATE DATABASE t1 TEMPLATE t2"), Statement::CreateDatabase { name: "t1".into(), template: Some("t2".into()) });
    assert_eq!(one("CREATE DATABASE t1 WITH TEMPLATE t2"), Statement::CreateDatabase { name: "t1".into(), template: Some("t2".into()) });
    assert_eq!(one("DROP DATABASE t1"), Statement::DropDatabase { names: vec!["t1".into()], if_exists: false, force: false });
    assert_eq!(one("DROP DATABASE t1 WITH (FORCE)"), Statement::DropDatabase { names: vec!["t1".into()], if_exists: false, force: true });
    assert_eq!(
        one("DROP DATABASE IF EXISTS t1, t2 WITH (FORCE)"),
        Statement::DropDatabase { names: vec!["t1".into(), "t2".into()], if_exists: true, force: true }
    );
    for sql in [
        "CREATE DATABASE x TEMPLATE",
        "CREATE DATABASE x TEMPLATE =",
        "CREATE DATABASE x TEMPLATE 123",
        "CREATE DATABASE x TEMPLATE = 123",
        "DROP DATABASE x WITH ()",
        "DROP DATABASE x WITH (NOFORCE)",
        "DROP DATABASE x WITH (FORCE, FORCE)",
        "DROP DATABASE x WITH (FORCE) EXTRA",
    ] {
        assert!(parse(sql).is_err(), "malformed database clause accepted: {sql}");
    }
}

#[test]
fn fetch_and_move_directions() {
    use pgmem_ir::FetchDirection as D;
    let dir = |sql: &str| match one(sql) {
        Statement::Fetch { name, direction, is_move } => (name, direction, is_move),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(dir("FETCH c"), ("c".into(), D::Forward(Some(1)), false));
    assert_eq!(dir("FETCH 3 FROM c"), ("c".into(), D::Forward(Some(3)), false));
    assert_eq!(dir("FETCH -2 IN c"), ("c".into(), D::Forward(Some(-2)), false));
    assert_eq!(dir("FETCH PRIOR FROM c").1, D::Backward(Some(1)));
    assert_eq!(dir("FETCH LAST c").1, D::Absolute(-1));
    assert_eq!(dir("FETCH RELATIVE -2 FROM c").1, D::Relative(-2));
    assert_eq!(dir("FETCH BACKWARD ALL FROM c").1, D::Backward(None));
    assert_eq!(dir("FETCH FORWARD FROM c").1, D::Forward(Some(1)));
    assert_eq!(dir("MOVE ALL IN \"Cur\""), ("Cur".into(), D::Forward(None), true));
    assert_eq!(parse("FETCH ABSOLUTE FROM c").expect_err("count required").code, "42601");
}

#[test]
fn syntax_errors_map_to_42601() {
    let err = parse("SELEC 1").expect_err("bad sql");
    assert_eq!(err.code, "42601");
    assert_eq!(err.message, "syntax error at or near \"SELEC\"");
    let err = parse_one("SELECT 1; SELECT 2").expect_err("two statements");
    assert_eq!(err.code, "42601");
}

#[test]
fn insert_with_default_marker() {
    match one("INSERT INTO t (a, b) VALUES (DEFAULT, 1) RETURNING *") {
        Statement::Insert(i) => match i.source {
            pgmem_ir::InsertSource::Values(rows) => assert_eq!(rows[0][0], Expr::Default),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn create_table_constraints() {
    match one(
        "CREATE TABLE t (id serial PRIMARY KEY, email text NOT NULL UNIQUE, parent int REFERENCES t(id) ON DELETE CASCADE, CHECK (id > 0))",
    ) {
        Statement::CreateTable(ct) => {
            assert_eq!(ct.columns.len(), 3);
            assert_eq!(ct.columns[0].ty.name, "serial");
            assert_eq!(ct.constraints.len(), 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn rewrites_postgres_only_lock_syntax() {
    for sql in [
        "SELECT * FROM jobs FOR NO KEY UPDATE",
        "SELECT * FROM jobs FOR KEY SHARE OF jobs NOWAIT",
        "SELECT 'FOR NO KEY UPDATE' FROM jobs FOR UPDATE SKIP LOCKED",
        "DROP INDEX CONCURRENTLY IF EXISTS idx",
    ] {
        parse_one(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // Literals are untouched by the rewrite.
    match one("SELECT 'FOR NO KEY UPDATE'") {
        Statement::Query(q) => match &q.body {
            SetExpr::Select(s) => match &s.projection[0] {
                SelectItem::Expr { expr: Expr::Literal(Literal::String(v)), .. } => assert_eq!(v, "FOR NO KEY UPDATE"),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn typed_tables() {
    use pgmem_ir::AlterTableAction as A;
    let create = |sql: &str| match one(sql) {
        Statement::CreateTable(ct) => *ct,
        other => panic!("{sql}: {other:?}"),
    };
    let ct = create("CREATE TABLE t OF p");
    assert_eq!(ct.options.of_type.as_ref().map(|t| t.name.as_str()), Some("p"));
    assert!(ct.columns.is_empty() && ct.options.partition_of.is_none());
    let ct = create(
        "CREATE TEMP TABLE IF NOT EXISTS s.t OF \"S\".\"P\" (a PRIMARY KEY, b WITH OPTIONS DEFAULT 1 CHECK (b > 0), UNIQUE (a, b)) \
         PARTITION BY LIST (a)",
    );
    let of = ct.options.of_type.as_ref().expect("a type");
    assert_eq!((of.schema.as_deref(), of.name.as_str()), (Some("S"), "P"));
    assert_eq!((ct.columns.len(), ct.columns[1].constraints.len(), ct.constraints.len()), (2, 2, 1));
    assert!(ct.if_not_exists && ct.temporary && ct.options.partition_by.is_some());
    let actions = |sql: &str| match one(sql) {
        Statement::AlterTable(at) => at.actions,
        other => panic!("{sql}: {other:?}"),
    };
    assert!(
        matches!(actions("ALTER TABLE t OF s.p").as_slice(), [A::OfType(Some(ty))] if ty.name == "p" && ty.schema.as_deref() == Some("s"))
    );
    assert!(matches!(actions("ALTER TABLE t NOT OF").as_slice(), [A::OfType(None)]));
    for sql in ["CREATE TABLE t OF", "CREATE TABLE t OF p ()", "CREATE TABLE t OF p (a int)", "ALTER TABLE t OF"] {
        assert_eq!(parse_one(sql).expect_err(sql).code, "42601", "{sql}");
    }
}

#[test]
fn alter_type_attribute_actions() {
    use pgmem_ir::{AlterTypeAction, TypeAttributeAction as A};
    let actions = |sql: &str| match one(sql) {
        Statement::AlterType(at) => match at.action {
            AlterTypeAction::Attributes(a) => a,
            other => panic!("{sql}: {other:?}"),
        },
        other => panic!("{sql}: {other:?}"),
    };
    let a = actions(
        "ALTER TYPE p ADD ATTRIBUTE v text COLLATE \"C\" CASCADE, DROP ATTRIBUTE IF EXISTS z RESTRICT, DROP ATTRIBUTE y CASCADE, \
         ALTER ATTRIBUTE x SET DATA TYPE bigint COLLATE pg_catalog.\"POSIX\", ALTER ATTRIBUTE w TYPE int",
    );
    assert_eq!(a.len(), 5);
    assert!(matches!(&a[0], A::Add { name, collation: Some(c), cascade: true, .. } if name == "v" && c.base() == "C"));
    assert!(matches!(&a[1], A::Drop { name, if_exists: true, cascade: false } if name == "z"));
    assert!(matches!(&a[2], A::Drop { name, if_exists: false, cascade: true } if name == "y"));
    assert!(matches!(&a[3], A::AlterType { name, collation: Some(c), .. } if name == "x" && c.base() == "POSIX"));
    assert!(matches!(&a[4], A::AlterType { name, collation: None, cascade: false, .. } if name == "w"));
    assert!(
        matches!(one("ALTER TYPE p RENAME ATTRIBUTE a TO b CASCADE"), Statement::AlterType(at) if at.action == AlterTypeAction::RenameAttribute { from: "a".into(), to: "b".into(), cascade: true })
    );
    // gram.y has no USING, DEFAULT or IF NOT EXISTS for attributes, and no list after RENAME.
    for sql in [
        "ALTER TYPE p ALTER ATTRIBUTE x TYPE int USING x",
        "ALTER TYPE p ADD ATTRIBUTE x int DEFAULT 1",
        "ALTER TYPE p ADD ATTRIBUTE IF NOT EXISTS x int",
        "ALTER TYPE p ALTER ATTRIBUTE x",
        "ALTER TYPE p RENAME ATTRIBUTE a TO b, DROP ATTRIBUTE c",
    ] {
        assert_eq!(parse_one(sql).expect_err(sql).code, "42601", "{sql}");
    }
}

#[test]
fn comment_on_domain_constraint() {
    use pgmem_ir::{CommentTarget, ObjectName};
    let name = |parts: &[&str]| ObjectName(parts.iter().map(|p| (*p).to_owned()).collect());
    assert_eq!(
        one("COMMENT ON CONSTRAINT c ON DOMAIN s.d IS 'x'"),
        Statement::Comment { target: CommentTarget::DomainConstraint(name(&["s", "d"])), name: name(&["c"]), text: Some("x".into()) }
    );
    assert_eq!(
        one("COMMENT ON CONSTRAINT c ON t IS NULL"),
        Statement::Comment { target: CommentTarget::Constraint(name(&["t"])), name: name(&["c"]), text: None }
    );
}

#[test]
fn drop_index_keeps_the_concurrently_flag() {
    let flags = |sql: &str| -> Vec<bool> {
        parse(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .into_iter()
            .map(|s| match s {
                Statement::Drop(d) => d.concurrently,
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(flags("DROP INDEX CONCURRENTLY i"), [true]);
    assert_eq!(flags("DROP INDEX CONCURRENTLY IF EXISTS i"), [true]);
    assert_eq!(flags("DROP INDEX i"), [false]);
    // The flag belongs to its own statement, also when others need the rewrite.
    assert_eq!(flags("DROP INDEX a; DROP INDEX CONCURRENTLY b; DROP INDEX c"), [false, true, false]);
    assert_eq!(flags("DROP INDEX CONCURRENTLY a; DROP INDEX b"), [true, false]);
    // Other objects are never concurrent.
    assert_eq!(flags("DROP TABLE t; DROP INDEX CONCURRENTLY i; DROP VIEW v"), [false, true, false]);
}

#[test]
fn cluster_lowers_its_table_and_index() {
    let cluster = |sql: &str| match one(sql) {
        Statement::Cluster { table, index } => (table.to_string(), index),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(cluster("CLUSTER s.t USING \"I\""), ("s.t".into(), Some("I".into())));
    assert_eq!(cluster("CLUSTER VERBOSE t"), ("t".into(), None));
    assert_eq!(cluster("CLUSTER (VERBOSE) t USING i"), ("t".into(), Some("i".into())));
    assert_eq!(cluster("CLUSTER i ON s.t"), ("s.t".into(), Some("i".into())));
    assert!(matches!(one("CLUSTER"), Statement::Maintenance { in_block_ok: false, .. }));
}

#[test]
fn attribute_actions_mix_with_the_others() {
    use pgmem_ir::{AlterTableAction as A, ObjectType, StatisticsColumn};
    let Statement::AlterTable(at) =
        one("ALTER TABLE ONLY t ADD c numeric(5, 2), ALTER c SET STATISTICS DEFAULT, ALTER c DROP IDENTITY, ALTER CONSTRAINT k DEFERRABLE")
    else {
        panic!("not ALTER TABLE")
    };
    assert!(at.only);
    let [A::AddColumn { .. }, A::SetStatistics { column, target: -1 }, A::DropIdentity { .. }, A::AlterConstraint { .. }] =
        at.actions.as_slice()
    else {
        panic!("{:?}", at.actions)
    };
    assert_eq!(*column, StatisticsColumn::Name("c".into()));
    let Statement::AlterTable(at) = one("ALTER INDEX IF EXISTS s.i ALTER 2 SET STATISTICS 7, SET (fillfactor = 50)") else {
        panic!("not ALTER TABLE")
    };
    assert_eq!((at.object, at.if_exists, at.actions.len()), (ObjectType::Index, true, 2));
    assert_eq!(at.actions[0], A::SetStatistics { column: StatisticsColumn::Number(2), target: 7 });
}

#[test]
fn reindex_lowers_its_kind_name_and_concurrently() {
    use pgmem_ir::ReindexKind as K;
    let reindex = |sql: &str| match one(sql) {
        Statement::Reindex(r) => (r.kind, r.concurrently, r.name.map(|n| n.to_string())),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(reindex("REINDEX INDEX i"), (K::Index, false, Some("i".into())));
    assert_eq!(reindex("REINDEX INDEX CONCURRENTLY s.i"), (K::Index, true, Some("s.i".into())));
    assert_eq!(reindex("REINDEX TABLE CONCURRENTLY t"), (K::Table, true, Some("t".into())));
    assert_eq!(reindex("REINDEX (VERBOSE, CONCURRENTLY) TABLE t"), (K::Table, true, Some("t".into())));
    assert_eq!(reindex("REINDEX (CONCURRENTLY true) INDEX i"), (K::Index, true, Some("i".into())));
    assert_eq!(reindex("REINDEX (CONCURRENTLY false) INDEX i"), (K::Index, false, Some("i".into())));
    assert_eq!(reindex("REINDEX (CONCURRENTLY off) INDEX i"), (K::Index, false, Some("i".into())));
    assert_eq!(reindex("REINDEX SCHEMA CONCURRENTLY public"), (K::Schema, true, Some("public".into())));
    assert_eq!(reindex("REINDEX DATABASE db"), (K::Database, false, Some("db".into())));
    assert_eq!(reindex("REINDEX SYSTEM"), (K::System, false, None));
    assert!(parse_one("REINDEX INDEX").is_err());
    assert!(parse_one("REINDEX TABLE").is_err());
}

/// PostgreSQL expands `t.*` in a row into the columns of `t`; it must not pass for the whole row.
#[test]
fn a_star_in_a_row_is_refused() {
    for sql in [
        "SELECT ROW(t.*) FROM t",
        "SELECT x.* FROM t, LATERAL (VALUES (t.*)) x",
        "MERGE INTO t USING s ON t.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.*)",
    ] {
        assert_eq!(crate::parse(sql).expect_err(sql).code, "0A000", "{sql}");
    }
}

/// The thread parses other statements after a caught panic: what it was in the middle of is over.
#[test]
fn regression_a_panic_while_lowering_leaves_nothing_to_the_next_statement() {
    let refs = |sql: &str| format!("{:?}", parse_impl(sql, true).expect(sql));
    let sql = "SELECT a, f(b) FROM t";
    let before = refs(sql);
    std::panic::catch_unwind(|| in_clause("WHERE", || in_aggregate(|| panic!("boom")))).expect_err("a panic");
    assert_eq!(refs(sql), before);
}

/// sqlparser reads MySQL's `DELETE t FROM ...`; the messages and positions are PostgreSQL 18's.
#[test]
fn delete_without_from_fails_at_the_token_after_it() {
    for (sql, token, position) in [
        ("DELETE t", "t", 8),
        ("DELETE t;", "t", 8),
        ("DELETE t WHERE a = 1", "t", 8),
        ("DELETE t FROM t", "t", 8),
        ("DELETE s.t, u FROM t", "s", 8),
        ("DELETE s.t, u", "s", 8),
        ("DELETE \"t\"", "\"t\"", 8),
        ("DELETE ONLY t", "ONLY", 8),
        ("DELETE WHERE a", "WHERE", 8),
        ("DELETE 5", "5", 8),
        ("SELECT 'é'; DELETE t", "t", 20),
        ("WITH x AS (DELETE t RETURNING *) SELECT * FROM x", "t", 19),
        ("WITH x AS (SELECT 1) DELETE t", "t", 29),
        ("PREPARE q AS DELETE t", "t", 21),
        ("COPY (DELETE t) TO STDOUT", "t", 14),
        ("CREATE RULE r AS ON DELETE TO t DO DELETE t", "t", 43),
        ("DELETE t WHERE a = 10s", "t", 8),
        ("DELETE 't'", "'t'", 8),
        ("DELETE 'it''s'", "'it''s'", 8),
        ("DELETE 't', u", "'t'", 8),
        ("DELETE t.'x'", "t", 8),
        ("DELETE t.*", "t", 8),
        ("DELETE t.* FROM t", "t", 8),
        ("DELETE 't'.* FROM t", "'t'", 8),
        ("DELETE t, u.* FROM t", "t", 8),
        ("DELETE *", "*", 8),
        ("DELETE t.", "t", 8),
        ("DELETE t,", "t", 8),
        ("DELETE t, 5", "t", 8),
        ("SELECT 'é'; DELETE t.*", "t", 20),
        ("WITH x AS (DELETE t.* RETURNING *) SELECT * FROM x", "t", 19),
        ("WITH x AS (SELECT 1) DELETE t.*", "t", 29),
        ("PREPARE q AS DELETE t.*", "t", 21),
        ("EXPLAIN ANALYZE VERBOSE DELETE t.*", "t", 32),
        ("COPY (DELETE t.*) TO STDOUT", "t", 14),
        ("CREATE RULE r AS ON DELETE TO t DO DELETE t.*", "t", 43),
        ("CREATE RULE r AS ON DELETE TO t DO ALSO DELETE t.*", "t", 48),
        ("CREATE RULE r AS ON DELETE TO t DO INSTEAD (SELECT 1; DELETE 't')", "'t'", 62),
    ] {
        let e = parse(sql).expect_err(sql);
        assert_eq!((e.message.as_str(), e.position()), (format!("syntax error at or near \"{token}\"").as_str(), Some(position)), "{sql}");
    }
}

#[test]
fn a_list_after_another_delete_fails_where_it_is_wrong() {
    for (sql, token, position) in
        [("SELECT delete a, t.( FROM t", "(", 20), ("CREATE TABLE z (a int REFERENCES u ON DELETE CASCADE, 5)", "5", 55)]
    {
        let e = parse(sql).expect_err(sql);
        assert_eq!((e.message.as_str(), e.position()), (format!("syntax error at or near \"{token}\"").as_str(), Some(position)), "{sql}");
    }
}

#[test]
fn a_missing_name_after_delete_from_fails_where_it_is_missing() {
    for (sql, message, position) in [
        ("DELETE FROM 5", "syntax error at or near \"5\"", 13),
        ("DELETE FROM $1", "syntax error at or near \"$1\"", 13),
        ("DELETE FROM", "syntax error at end of input", 12),
        ("CREATE TRIGGER g AFTER DELETE ON 5 FOR EACH ROW EXECUTE FUNCTION f()", "syntax error at or near \"5\"", 34),
    ] {
        let e = parse(sql).expect_err(sql);
        assert_eq!((e.message.as_str(), e.position()), (message, Some(position)), "{sql}");
    }
}

#[test]
fn a_syntax_error_before_a_number_with_junk_comes_first() {
    for (sql, message, position) in [
        ("SELEC 10s", "syntax error at or near \"SELEC\"", 1),
        ("SELECT 1 1, 100_", "syntax error at or near \"1\"", 10),
        ("SELECT 10s, , 1", "trailing junk after numeric literal at or near \"10s\"", 8),
        ("SELECT 'x' 10s", "trailing junk after numeric literal at or near \"10s\"", 12),
        ("SELECT 'é'; SELECT 10s 'open", "trailing junk after numeric literal at or near \"10s\"", 20),
        ("SET work_mem = 10MB", "trailing junk after numeric literal at or near \"10MB\"", 16),
    ] {
        let e = parse(sql).expect_err(sql);
        assert_eq!((e.message.as_str(), e.position()), (message, Some(position)), "{sql}");
    }
}

/// The errors PostgreSQL 18 gives for `NOT VALID` in `CREATE TABLE`, each at the token after `^`.
#[test]
fn not_valid_in_create_table_is_refused_where_postgres_does() {
    let unique = "UNIQUE constraints cannot be marked NOT VALID";
    for (sql, code, message) in [
        ("CREATE TABLE t (a int, UNIQUE (a) ^NOT VALID)", "0A000", unique),
        ("CREATE TABLE t (a int, UNIQUE (a) ^DEFERRABLE NOT VALID)", "0A000", unique),
        ("CREATE TABLE t (a int, UNIQUE (a) ^NOT VALID WITH (fillfactor = 50))", "0A000", unique),
        ("CREATE TABLE t (a int, UNIQUE (a) WITH (fillfactor = 50) ^NOT VALID)", "0A000", unique),
        ("CREATE TABLE t (a int, UNIQUE (a) ^NOT VALID,, b int)", "0A000", unique),
        ("SELECT 1; CREATE TABLE t (a int, PRIMARY KEY (a) ^NOT VALID)", "0A000", "PRIMARY KEY constraints cannot be marked NOT VALID"),
        ("CREATE TABLE t (a int, EXCLUDE (a WITH =) ^NOT VALID)", "0A000", "EXCLUDE constraints cannot be marked NOT VALID"),
        ("CREATE TABLE t (\"é\" int, CHECK (\"é\" > 0) /* ü */ NOT /* x */ VALID, b int,\n UNIQUE (b) ^NOT VALID)", "0A000", unique),
        ("CREATE TABLE t (a int,^, UNIQUE (a) NOT VALID)", "42601", "syntax error at or near \",\""),
        ("CREATE TABLE t (a int CHECK (a < 100) NOT ^VALID)", "42601", "syntax error at or near \"VALID\""),
        ("CREATE TABLE t (a int REFERENCES u NOT ^valid, b int)", "42601", "syntax error at or near \"valid\""),
        ("CREATE TABLE t (exclude int NOT ^VALID)", "42601", "syntax error at or near \"VALID\""),
        ("CREATE TABLE t (a int, CHECK (a > 0) NOT VALID ^'é')", "42601", "syntax error at or near \"'é'\""),
        ("CREATE TABLE t (a int, FOREIGN KEY (a) REFERENCES u NOT VALID ^ON DELETE CASCADE)", "42601", "syntax error at or near \"ON\""),
        ("CREATE TABLE t (a int, CHECK (a > 0) NOT VALID NOT ^NULL)", "42601", "syntax error at or near \"NULL\""),
        ("CREATE TABLE t (a int, CHECK (a > 0) NOT VALID ^NOT IN)", "42601", "syntax error at or near \"NOT\""),
        ("CREATE TABLE t (a int, CHECK (a > 0) NOT VALID NO^)", "42601", "syntax error at or near \")\""),
        ("CREATE TABLE t (a int, UNIQUE (a) NOT VALID NOT ^NULL)", "42601", "syntax error at or near \"NULL\""),
        ("CREATE TABLE t (LIKE s ^NOT VALID)", "42601", "syntax error at or near \"NOT\""),
        ("CREATE TABLE t (a int CHECK (a > 0) NOT ^valid (1))", "42601", "syntax error at or near \"valid\""),
        ("CREATE TABLE t (a int DEFAULT CASE WHEN NOT valid(1) THEN 1 END NOT ^VALID)", "42601", "syntax error at or near \"VALID\""),
        ("CREATE TABLE t (a bool[] DEFAULT ARRAY[NOT valid(1)] NOT ^VALID)", "42601", "syntax error at or near \"VALID\""),
        ("CREATE TABLE t (a int, FOREIGN KEY (a) ^NOT VALID REFERENCES u)", "42601", "syntax error at or near \"NOT\""),
    ] {
        let at = sql.chars().position(|c| c == '^').and_then(|p| u32::try_from(p + 1).ok());
        let e = parse_one(&sql.replace('^', "")).err().unwrap_or_else(|| panic!("{sql}: no error"));
        assert_eq!((e.code.to_string().as_str(), e.message.as_str(), e.position()), (code, message, at), "{sql}");
    }
}

/// In a table constraint `NOT VALID` changes nothing, and a column can be called `valid`.
#[test]
fn not_valid_in_create_table_means_nothing() {
    for sql in [
        "CREATE TABLE t (a int, CHECK (a > 0) NOT VALID)",
        "CREATE TABLE t (a int, CHECK (a > 0) NOT VALID NO INHERIT)",
        "CREATE TABLE t (a int, FOREIGN KEY (a) REFERENCES u NOT VALID NOT VALID)",
        "CREATE TABLE t (a int, FOREIGN KEY (a) REFERENCES u DEFERRABLE NOT VALID INITIALLY DEFERRED)",
        "CREATE TEMP TABLE IF NOT EXISTS s.t (a int, NOT NULL a NOT VALID)",
        "CREATE TABLE t (valid bool, CONSTRAINT valid CHECK (NOT valid) NOT VALID)",
    ] {
        let without = sql.replace(" NOT VALID", "");
        assert_eq!(one(sql), one(&without), "{sql}");
    }
}

/// A `DEFAULT` can call a function named `valid` after `NOT`, outside parentheses.
#[test]
fn not_valid_in_a_default_is_an_expression() {
    for sql in [
        "CREATE TABLE t (a int DEFAULT CASE WHEN NOT valid(1) THEN 1 ELSE 2 END)",
        "CREATE TABLE t (a bool DEFAULT CASE WHEN true THEN CASE WHEN true THEN true END ELSE NOT valid(1) END NOT NULL)",
        "CREATE TABLE t (a bool[] DEFAULT ARRAY[NOT valid(1)], CHECK (a IS NOT NULL) NOT VALID)",
    ] {
        let renamed = sql.replace("valid(1)", "other(1)");
        assert_eq!(format!("{:?}", one(sql)).replace("\"valid\"", "\"other\""), format!("{:?}", one(&renamed)), "{sql}");
    }
}
