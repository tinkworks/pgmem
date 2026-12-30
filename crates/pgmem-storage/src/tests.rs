//! Ports of the Go `storage` package tests. Where the Go engine's table-level conflict
//! detection deviated from Postgres, the port asserts Postgres' row-level behaviour instead
//! (see PARITY.md, "Deviations from pgmem-go").

use super::*;
use pgmem_catalog::{ColumnDef, TableDef};
use pgmem_types::Type;

#[test]
fn pgmem_database_oid_is_reserved() {
    let server = Database::new();
    let postgres = Arc::new(Database::new());
    let pgmem = Arc::new(Database::new());
    let postgres_oid = server.register_database("postgres", postgres).expect("register postgres");
    let pgmem_oid = server.register_database("pgmem", pgmem).expect("register pgmem");
    assert_eq!(pgmem_oid, 5);
    assert_ne!(postgres_oid, 5);
}

fn db_with_tables(names: &[&str], seed: &[(i32, &str)]) -> (Arc<Database>, Vec<Oid>) {
    let db = Arc::new(Database::new());
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    let mut oids = Vec::new();
    for name in names {
        let oid = tx.catalog_mut().alloc_oid();
        tx.catalog_mut()
            .create_table(TableDef {
                schema: "public".into(),
                oid,
                name: (*name).into(),
                columns: vec![ColumnDef::new("id", Type::Int4), ColumnDef::new("name", Type::Text)],
                constraints: vec![],
                indexes: vec![],
                matview: None,
                of_type: None,
                unlogged: false,
                replident: 'd',
                reloptions: Vec::new(),
                toast_reloptions: Vec::new(),
                has_toast_relation: false,
            })
            .expect("create");
        tx.created_table(oid);
        oids.push(oid);
    }
    for (id, name) in seed {
        tx.insert(oids[0], vec![Value::Int4(*id), Value::Text((*name).into())]);
    }
    tx.commit().expect("commit setup");
    (db, oids)
}

fn ids(tx: &Txn, oid: Oid) -> Vec<i32> {
    tx.scan(oid)
        .into_iter()
        .map(|(_, r)| match r[0] {
            Value::Int4(n) => n,
            _ => panic!("not int4"),
        })
        .collect()
}

fn committed_ids(db: &Arc<Database>, oid: Oid) -> Vec<i32> {
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    ids(&tx, oid)
}

#[test]
fn nested_snapshot_restores_outer_snapshot() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "alpha")]);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    let outer = tx.snapshot();

    let mut writer = db.begin(Isolation::ReadCommitted);
    writer.begin_statement().expect("begin");
    writer.insert(oids[0], row(2));
    writer.commit().expect("commit concurrent row");

    tx.begin_statement().expect("begin");
    let inner = tx.latest_snapshot();
    tx.enter_snapshot(outer.expect("snapshot"));
    tx.enter_snapshot(inner);
    assert_eq!(ids(&tx, oids[0]), [1, 2]);
    tx.leave_snapshot();
    assert_eq!(ids(&tx, oids[0]), [1]);
    tx.leave_snapshot();
    assert_eq!(ids(&tx, oids[0]), [1, 2]);
}

#[test]
fn in_entered_snapshot_reports_entered_and_nested_snapshots() {
    let (db, _oids) = db_with_tables(&["items"], &[]);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    assert!(!tx.in_entered_snapshot());
    let outer = tx.snapshot();
    tx.enter_snapshot(outer.expect("snapshot"));
    assert!(tx.in_entered_snapshot());
    let inner = tx.latest_snapshot();
    tx.enter_snapshot(inner);
    assert!(tx.in_entered_snapshot());
    tx.leave_snapshot();
    assert!(tx.in_entered_snapshot());
    tx.leave_snapshot();
    assert!(!tx.in_entered_snapshot());
}

fn row(id: i32) -> Row {
    vec![Value::Int4(id), Value::Null]
}

#[test]
fn txn_writes_not_visible_until_commit() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "alpha"), (2, "beta")]);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    tx.insert(oids[0], row(3));
    assert_eq!(ids(&tx, oids[0]), [1, 2, 3]);
    assert_eq!(committed_ids(&db, oids[0]), [1, 2]);
    tx.commit().expect("commit");
    assert_eq!(committed_ids(&db, oids[0]), [1, 2, 3]);
}

#[test]
fn rewrite_invalidates_expr_keys_only_after_commit() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "alpha")]);
    let table = oids[0];
    let rule_hash = 42;
    db.store_expr_keys(table, rule_hash, HashMap::from([(1, None)]));

    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    tx.rewrite(table, |row| row[0] = Value::Int4(2));

    assert!(db.expr_keys(table, rule_hash).contains_key(&1));
    tx.commit().expect("commit rewrite");
    assert!(db.expr_keys(table, rule_hash).is_empty());
}

#[test]
fn txn_rollback_discards() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "alpha"), (2, "beta")]);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    tx.insert(oids[0], row(99));
    for (id, _) in tx.scan(oids[0]) {
        tx.delete(oids[0], id);
    }
    assert!(tx.scan(oids[0]).is_empty());
    tx.rollback();
    assert_eq!(committed_ids(&db, oids[0]), [1, 2]);
}

/// Go snapshotted each table on first access. In Postgres that is REPEATABLE READ behaviour;
/// READ COMMITTED (the default) sees other transactions' commits at the next statement.
#[test]
fn txn_snapshot_isolation() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "alpha"), (2, "beta")]);
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    a.insert(oids[0], row(3));

    let mut rr = db.begin(Isolation::RepeatableRead);
    rr.begin_statement().expect("begin");
    let mut rc = db.begin(Isolation::ReadCommitted);
    rc.begin_statement().expect("begin");
    assert_eq!(ids(&rr, oids[0]).len(), 2);
    assert_eq!(ids(&rc, oids[0]).len(), 2);

    a.commit().expect("commit A");
    rr.begin_statement().expect("begin");
    rc.begin_statement().expect("begin");
    assert_eq!(ids(&rr, oids[0]).len(), 2, "repeatable read keeps its snapshot");
    assert_eq!(ids(&rc, oids[0]).len(), 3, "read committed sees the new commit");
    assert_eq!(committed_ids(&db, oids[0]).len(), 3);
}

#[test]
fn txn_rollback_is_idempotent() {
    let (db, _) = db_with_tables(&["items"], &[(1, "alpha")]);
    // Commit and rollback consume the transaction, so "rollback after commit" cannot be
    // expressed; an empty commit followed by a fresh rollback must both succeed.
    db.begin(Isolation::ReadCommitted).commit().expect("empty commit");
    db.begin(Isolation::ReadCommitted).rollback();
}

fn fresh(seed: &[i32]) -> (Arc<Database>, Oid, Txn) {
    let rows: Vec<(i32, &str)> = seed.iter().map(|n| (*n, "")).collect();
    let (db, oids) = db_with_tables(&["items"], &rows);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    (db, oids[0], tx)
}

#[test]
fn savepoint_rollback_undoes_only_post_savepoint_work() {
    let (_db, t, mut tx) = fresh(&[1, 2]);
    tx.insert(t, row(3));
    tx.savepoint("sp1");
    tx.insert(t, row(4));
    tx.insert(t, row(5));
    assert_eq!(tx.scan(t).len(), 5);
    tx.rollback_to("sp1").expect("rollback to");
    assert_eq!(ids(&tx, t), [1, 2, 3]);
}

#[test]
fn savepoint_nested_rollback_to() {
    let (_db, t, mut tx) = fresh(&[1, 2]);
    tx.savepoint("outer");
    tx.insert(t, row(3));
    tx.savepoint("inner");
    tx.insert(t, row(4));
    tx.rollback_to("outer").expect("rollback to outer");
    assert_eq!(tx.rollback_to("inner").expect_err("inner is gone").code, "3B001");
    assert_eq!(ids(&tx, t), [1, 2]);
}

#[test]
fn savepoint_release_pops() {
    let (_db, t, mut tx) = fresh(&[1, 2]);
    tx.savepoint("sp");
    tx.insert(t, row(99));
    tx.release("sp").expect("release");
    assert_eq!(tx.scan(t).len(), 3);
    let err = tx.rollback_to("sp").expect_err("released");
    assert_eq!(err.code, "3B001");
    assert_eq!(err.message, "savepoint \"sp\" does not exist");
}

#[test]
fn savepoint_unknown_name_errors() {
    let (_db, _t, mut tx) = fresh(&[1]);
    assert_eq!(tx.rollback_to("does-not-exist").expect_err("unknown").code, "3B001");
    assert_eq!(tx.release("does-not-exist").expect_err("unknown").code, "3B001");
}

/// Deviation from pgmem-go: concurrent inserts of different rows into one table both commit
/// in Postgres; Go's table-level check aborted the second.
#[test]
fn commit_conflict_two_concurrent_writes() {
    let (db, oids) = db_with_tables(&["items"], &[]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    a.insert(t, row(1));
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    b.insert(t, row(2));
    a.commit().expect("commit A");
    b.commit().expect("commit B: disjoint rows do not conflict");
    assert_eq!(committed_ids(&db, t), [1, 2]);
}

/// Two transactions updating the same row: the second COMMIT fails with 40001.
#[test]
fn commit_conflict_same_row_update() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    let id = a.scan(t)[0].0;
    a.update(t, id, row(10));
    b.update(t, id, row(20));
    a.commit().expect("commit A");
    let err = b.commit().expect_err("same row");
    assert_eq!(err.code, "40001");
    assert_eq!(committed_ids(&db, t), [10]);
}

#[test]
fn commit_no_conflict_one_side_read_only() {
    let (db, oids) = db_with_tables(&["items"], &[(0, "")]);
    let t = oids[0];
    let mut reader = db.begin(Isolation::RepeatableRead);
    reader.begin_statement().expect("begin");
    assert_eq!(reader.scan(t).len(), 1);
    let mut writer = db.begin(Isolation::ReadCommitted);
    writer.begin_statement().expect("begin");
    writer.insert(t, row(1));
    writer.commit().expect("writer commit");
    reader.begin_statement().expect("begin");
    assert_eq!(reader.scan(t).len(), 1);
    reader.commit().expect("reader commit");
}

#[test]
fn commit_no_conflict_disjoint_tables() {
    let (db, oids) = db_with_tables(&["a", "b"], &[]);
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    a.insert(oids[0], row(1));
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    b.insert(oids[1], row(2));
    a.commit().expect("commit A");
    b.commit().expect("commit B");
}

/// Deviation from pgmem-go: deleting one row while another transaction inserts a different
/// row does not conflict in Postgres.
#[test]
fn commit_conflict_detected_across_delete() {
    let (db, oids) = db_with_tables(&["items"], &[(1, ""), (2, "")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let second = a.scan(t)[1].0;
    a.delete(t, second);
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    b.insert(t, row(3));
    a.commit().expect("commit A");
    b.commit().expect("commit B");
    assert_eq!(committed_ids(&db, t), [1, 3]);
    // Deleting a row another transaction already deleted does conflict.
    let mut c = db.begin(Isolation::ReadCommitted);
    c.begin_statement().expect("begin");
    let mut d = db.begin(Isolation::ReadCommitted);
    d.begin_statement().expect("begin");
    let first = c.scan(t)[0].0;
    c.delete(t, first);
    d.delete(t, first);
    c.commit().expect("commit C");
    assert_eq!(d.commit().expect_err("double delete").code, "40001");
}

#[test]
fn ddl_is_transactional() {
    let (db, _) = db_with_tables(&["items"], &[]);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    tx.catalog_mut().drop_table(&pgmem_catalog::QualName::new("public", "items"));
    assert!(tx.catalog().table("public", "items").is_none());
    tx.rollback();
    assert!(db.current().catalog.table("public", "items").is_some());
}

#[test]
fn updated_rows_move_to_end_of_heap() {
    let (db, oids) = db_with_tables(&["items"], &[(1, ""), (2, ""), (3, "")]);
    let t = oids[0];
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    let first = tx.scan(t)[0].0;
    tx.update(t, first, row(1));
    tx.commit().expect("commit");
    assert_eq!(committed_ids(&db, t), [2, 3, 1]);
}

#[test]
fn sequences_are_not_transactional() {
    let db = Database::new();
    let seq = SequenceDef {
        schema: "public".into(),
        oid: 1,
        name: "s".into(),
        start: 1,
        increment: 1,
        min: 1,
        max: i64::MAX,
        cycle: false,
        data_type: pgmem_types::Type::Int8,
        cache: 1,
        owned_by: None,
        identity: false,
    };
    assert_eq!(db.nextval(&seq).ok(), Some(1));
    assert_eq!(db.nextval(&seq).ok(), Some(2));
    db.setval(&seq, 10, true).expect("setval");
    assert_eq!(db.nextval(&seq).ok(), Some(11));
    db.setval(&seq, 10, false).expect("setval");
    assert_eq!(db.nextval(&seq).ok(), Some(10));
}

#[test]
fn log_cnt_counts_down_from_32() {
    let db = Database::new();
    let mut seq = SequenceDef {
        schema: "public".into(),
        oid: 1,
        name: "s".into(),
        start: 1,
        increment: 1,
        min: 1,
        max: i64::MAX,
        cycle: false,
        data_type: pgmem_types::Type::Int8,
        cache: 1,
        owned_by: None,
        identity: false,
    };
    let draw = |seq: &SequenceDef, n: usize| -> Vec<i64> {
        (0..n)
            .map(|_| {
                db.nextval(seq).expect("nextval");
                db.sequence_log_count(seq)
            })
            .collect()
    };
    // As PostgreSQL 18 shows them when no checkpoint comes between.
    assert_eq!(db.sequence_log_count(&seq), 0);
    assert_eq!(draw(&seq, 3), [32, 31, 30]);
    assert_eq!(draw(&seq, 31).split_off(29), [0, 32]);
    db.setval(&seq, 10, true).expect("setval");
    assert_eq!(db.sequence_log_count(&seq), 0);
    // Never more than the values left before the limit, where a cycle starts over.
    (seq.oid, seq.max, seq.cycle) = (2, 3, true);
    assert_eq!(draw(&seq, 4), [2, 1, 0, 2]);
}

/// `items` with a unique index on `id` (index lookups and the commit-time recheck, #218).
fn db_with_unique_id() -> (Arc<Database>, Oid) {
    let (db, oids) = db_with_tables(&["items"], &[(1, "alpha"), (2, "beta")]);
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    let def = tx.catalog().table_by_oid(oids[0]).cloned().expect("items");
    let mut def = (*def).clone();
    def.indexes.push(pgmem_catalog::IndexDef {
        oid: 0,
        name: "items_id_key".into(),
        columns: vec![0],
        exprs: vec![],
        include: vec![],
        reloptions: vec![],
        clustered: false,
        stattargets: Vec::new(),
        replica: false,
        method: "btree".into(),
        opclasses: Vec::new(),
        key_options: Vec::new(),
        unique: true,
        primary: false,
        nulls_not_distinct: false,
        predicate: None,
        valid: true,
        ready: true,
    });
    let name = def.qualified();
    tx.catalog_mut().replace_table(&name, def);
    tx.commit().expect("add index");
    (db, oids[0])
}

fn lookup_ids(tx: &Txn, oid: Oid, id: i32) -> Vec<i32> {
    let def = tx.catalog().table_by_oid(oid).cloned().expect("table");
    tx.lookup_latest(&def, &[0], &[Value::Int4(id)])
        .into_iter()
        .map(|(_, r)| match r[0] {
            Value::Int4(n) => n,
            _ => panic!("not int4"),
        })
        .collect()
}

#[test]
fn lookup_sees_committed_pending_deleted_and_savepoint_state() {
    let (db, t) = db_with_unique_id();
    let mut tx = db.begin(Isolation::ReadCommitted);
    tx.begin_statement().expect("begin");
    assert_eq!(lookup_ids(&tx, t, 1), [1]);
    assert_eq!(lookup_ids(&tx, t, 3), Vec::<i32>::new());
    tx.insert(t, row(3));
    assert_eq!(lookup_ids(&tx, t, 3), [3], "a pending insert");
    tx.savepoint("sp");
    let committed_one = tx.scan(t).into_iter().find(|(_, r)| r[0] == Value::Int4(1)).expect("row 1").0;
    tx.delete(t, committed_one);
    let pending_three = tx.scan(t).into_iter().find(|(_, r)| r[0] == Value::Int4(3)).expect("row 3").0;
    tx.update(t, pending_three, row(4));
    assert_eq!(lookup_ids(&tx, t, 1), Vec::<i32>::new(), "a deleted committed row");
    assert_eq!(lookup_ids(&tx, t, 3), Vec::<i32>::new(), "an updated pending row's old key");
    assert_eq!(lookup_ids(&tx, t, 4), [4]);
    tx.rollback_to("sp").expect("rollback to");
    assert_eq!(lookup_ids(&tx, t, 1), [1], "restored by ROLLBACK TO");
    assert_eq!(lookup_ids(&tx, t, 3), [3]);
    assert_eq!(lookup_ids(&tx, t, 4), Vec::<i32>::new());
    tx.commit().expect("commit");
    let mut after = db.begin(Isolation::ReadCommitted);
    after.begin_statement().expect("begin");
    assert_eq!(lookup_ids(&after, t, 3), [3], "committed into the maintained index");
    assert_eq!(committed_ids(&db, t), [1, 2, 3]);
}

/// A commit applied in place must not change what an older snapshot sees.
#[test]
fn commit_leaves_an_open_snapshot_unchanged() {
    let (db, t) = db_with_unique_id();
    let mut reader = db.begin(Isolation::RepeatableRead);
    reader.begin_statement().expect("begin");
    assert_eq!(lookup_ids(&reader, t, 1), [1]);
    let mut writer = db.begin(Isolation::ReadCommitted);
    writer.begin_statement().expect("begin");
    let one = writer.scan(t)[0].0;
    writer.delete(t, one);
    writer.insert(t, row(5));
    writer.commit().expect("commit");
    reader.begin_statement().expect("begin");
    assert_eq!(ids(&reader, t), [1, 2]);
    assert_eq!(lookup_ids(&reader, t, 1), [1]);
    assert_eq!(lookup_ids(&reader, t, 5), Vec::<i32>::new());
    assert_eq!(committed_ids(&db, t), [2, 5]);
}

/// Concurrent inserts of one key: the later COMMIT fails with 23505 and changes nothing.
#[test]
fn commit_rechecks_unique_keys_committed_concurrently() {
    let (db, t) = db_with_unique_id();
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    a.insert(t, row(7));
    b.insert(t, row(8));
    b.insert(t, row(7));
    a.commit().expect("commit A");
    let err = b.commit().expect_err("duplicate key");
    assert_eq!(err.code, "23505");
    assert_eq!(err.message, "duplicate key value violates unique constraint \"items_id_key\"");
    assert_eq!(err.fields().and_then(|f| f.detail.as_deref()), Some("Key (id)=(7) already exists."));
    assert_eq!(err.fields().and_then(|f| f.constraint.as_deref()), Some("items_id_key"));
    assert_eq!(err.fields().and_then(|f| f.table.as_deref()), Some("items"));
    assert_eq!(committed_ids(&db, t), [1, 2, 7]);
    // A key freed by the committing transaction's own delete is not a duplicate.
    let mut c = db.begin(Isolation::ReadCommitted);
    c.begin_statement().expect("begin");
    let seven = c.scan(t).into_iter().find(|(_, r)| r[0] == Value::Int4(7)).expect("row 7").0;
    c.delete(t, seven);
    c.insert(t, row(7));
    c.commit().expect("delete and reinsert one key");
    assert_eq!(committed_ids(&db, t), [1, 2, 7]);
}

/// `commit_checked` shows the hook the latest committed rows the commit keeps and its own
/// inserts, and an error from it changes nothing (#317).
#[test]
fn commit_checked_sees_concurrent_commits_and_can_refuse() {
    let (db, t) = db_with_unique_id();
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    a.insert(t, row(7));
    let one = b.scan(t).into_iter().find(|(_, r)| r[0] == Value::Int4(1)).expect("row 1").0;
    b.delete(t, one);
    b.insert(t, row(9));
    a.commit().expect("commit A");
    let seen = std::cell::RefCell::new(Vec::new());
    let err = b
        .commit_checked(|_, table| {
            let key = |r: &Row| r[0].clone();
            let committed: Vec<_> = table.committed().map(|(_, r)| key(r)).collect();
            let inserted: Vec<_> = table.inserted().map(|(_, r)| key(r)).collect();
            let sevens = table.committed_with_key(&[0], &[Value::Int4(7)]).len();
            let ones = table.committed_with_key(&[0], &[Value::Int4(1)]).len();
            seen.borrow_mut().push((committed, inserted, sevens, ones));
            Err(SqlError::new(code::UNIQUE_VIOLATION, "refused"))
        })
        .expect_err("refused");
    assert_eq!(err.message, "refused");
    let int = Value::Int4;
    assert_eq!(seen.into_inner(), [(vec![int(2), int(7)], vec![int(9)], 1, 0)]);
    assert_eq!(committed_ids(&db, t), [1, 2, 7], "nothing of B applied");
}

/// #318 and #458 reviews: a statement that runs again keeps the unique keys its undone attempt
/// claimed, as Postgres does, and gives up those it does not insert after all.
#[test]
fn a_rerun_statement_gives_up_the_keys_it_does_not_repeat() {
    let (db, oids) = db_with_tables(&["items"], &[]);
    let t = oids[0];
    let key = || vec![("items_pkey".to_owned(), vec![Value::Int4(7).group_key()])];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    a.begin_restartable();
    a.insert(t, row(7));
    assert!(!a.claim_keys(t, key()).expect("claim"), "nobody else holds the key");
    assert!(a.undo_statement());
    let b = impatient(&db);
    assert!(b.claim_keys(t, key()).is_err(), "kept while the statement runs again");
    a.begin_restartable();
    a.claim_keys(t, key()).expect("still held");
    assert!(a.undo_statement());
    a.begin_restartable();
    a.end_restartable();
    assert!(!b.claim_keys(t, key()).expect("released when the statement ended"));
}

/// #318 review: a row this transaction replaced or deleted in the same statement is skipped,
/// not taken for a concurrent change (which would restart the statement forever).
#[test]
fn a_self_modified_row_is_skipped_not_restarted() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let own = a.insert(t, row(2));
    let committed = a.scan(t)[0].0;
    a.delete(t, own);
    a.delete(t, committed);
    let lock = |id| a.lock_row(t, "items", id, locks::RowLockMode::Update, LockWait::Block);
    assert!(!lock(own).expect("own insert"));
    assert!(!lock(committed).expect("own delete"));
}

/// #198: a statement's own changes made while it reads can be undone, unless a function wrote too.
#[test]
fn a_statement_side_can_be_undone() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let id = a.scan(t)[0].0;
    let change = |txn: &mut Txn| {
        txn.delete(t, id);
        txn.insert(t, row(2));
        Ok(())
    };
    a.begin_restartable();
    a.with_statement_side(change).expect("side");
    a.settle();
    assert_ne!(a.scan(t)[0].0, id);
    assert!(a.undo_statement());
    assert_eq!(a.scan(t).iter().map(|(id, _)| *id).collect::<Vec<_>>(), [id]);
    a.begin_restartable();
    a.with_side(change).expect("side");
    a.settle();
    assert!(!a.undo_statement());
}

/// #404: a statement that changed definitions and rewrote a table is undone when it restarts for a lock, and only then.
#[test]
fn a_statement_that_changed_definitions_is_undone_after_a_lock_wait() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let before = a.insert(t, row(2));
    let change = |a: &mut Txn| {
        a.begin_restartable();
        let new = a.catalog_mut().alloc_oid();
        a.created_table(new);
        a.insert(new, row(3));
        a.rewrite(t, |r| r[0] = Value::Int4(9));
        a.delete(t, before);
        new
    };
    let new = change(&mut a);
    assert!(a.restart_definitions().is_err_and(|e| e.code == code::STATEMENT_RESTART));
    assert!(a.undo_statement() && a.take_lock_restart());
    assert!(a.catalog_base().is_none(), "the statement had made the copy");
    assert!(a.scan(new).is_empty());
    assert_eq!(a.scan(t).iter().map(|(_, r)| r[0].clone()).collect::<Vec<_>>(), [Value::Int4(1), Value::Int4(2)]);
    change(&mut a);
    assert!(!a.undo_statement(), "it did not wait");
    change(&mut a);
    a.truncate(t);
    assert!(a.restart_definitions().is_ok(), "it cannot start over");
}

/// A transaction that fails instead of waiting.
fn impatient(db: &std::sync::Arc<Database>) -> Txn {
    let mut txn = db.begin(Isolation::ReadCommitted);
    txn.begin_statement().expect("begin");
    txn.set_wait_limits(WaitLimits { can_wait: false, ..WaitLimits::default() });
    txn
}

/// #458: a restarted statement's deletes hold up other transactions' checks until the rerun
/// has ended without repeating them; Postgres never undoes them in between.
#[test]
fn an_undone_delete_stays_claimed_until_the_statement_ends() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let id = a.scan(t)[0].0;
    a.begin_restartable();
    a.delete(t, id);
    assert!(a.undo_statement());
    let b = impatient(&db);
    assert_eq!(b.row_stays(t, id).expect_err("must wait").code, code::FEATURE_NOT_SUPPORTED);
    a.begin_restartable();
    a.end_restartable();
    assert!(b.row_stays(t, id).expect("not deleted after all"));
}

/// #458: a delete under a savepoint ends with it; one before it does not.
#[test]
fn rolling_back_to_a_savepoint_releases_the_deletes_after_it() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x"), (2, "y")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.begin_statement().expect("begin");
    let ids: Vec<RowId> = a.scan(t).iter().map(|(id, _)| *id).collect();
    a.delete(t, ids[0]);
    a.savepoint("s");
    a.delete(t, ids[1]);
    a.rollback_to("s").expect("rollback to");
    let b = impatient(&db);
    assert!(b.row_stays(t, ids[0]).is_err(), "still deleted");
    assert!(b.row_stays(t, ids[1]).expect("undone"));
    a.commit().expect("commit");
    assert!(!b.row_stays(t, ids[0]).expect("ended"));
}

/// Runs `f` on a transaction of backend `pid` in a thread, and returns once it waits for a lock.
fn waiting<T: Send + 'static>(
    db: &Arc<Database>,
    mut txn: Txn,
    pid: i32,
    f: impl FnOnce(Txn) -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    txn.set_backend_pid(pid);
    let thread = std::thread::spawn(move || f(txn));
    while db.waits.blockers_of(pid).is_none() {
        assert!(!thread.is_finished(), "backend {pid} doesn't wait");
        std::thread::yield_now();
    }
    thread
}

/// #484 review: six sessions wait to update one row, and each of them replaces it. Each follows it
/// through all the versions: the one it locks is the latest, never one that was replaced.
#[test]
fn a_waiter_follows_a_row_through_every_replacement() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mode = locks::RowLockMode::NoKeyUpdate;
    let mut holder = db.begin(Isolation::ReadCommitted);
    holder.begin_statement().expect("begin");
    let id = holder.scan(t)[0].0;
    assert!(holder.lock_row(t, "items", id, mode, LockWait::Block).expect("lock"));
    holder.update(t, id, row(1));
    let waiters: Vec<_> = (1..=6)
        .map(|pid| {
            let mut txn = db.begin(Isolation::ReadCommitted);
            txn.begin_statement().expect("begin");
            waiting(&db, txn, pid, move |mut txn| {
                let mut at = id;
                // As a session runs its statement again.
                while let Err(e) = txn.lock_row(t, "items", at, mode, LockWait::Block) {
                    assert_eq!(e.code, code::STATEMENT_RESTART);
                    txn.begin_statement().expect("begin");
                    at = txn.scan(t)[0].0;
                }
                let locked: Vec<RowId> = txn.held_rows.borrow().iter().map(|(_, id, _)| *id).collect();
                txn.update(t, at, row(1));
                txn.commit().expect("commit");
                (locked, at)
            })
        })
        .collect();
    holder.commit().expect("commit");
    for w in waiters {
        let (locked, latest) = w.join().expect("waiter");
        assert!(!locked.is_empty() && locked.iter().all(|id| *id == latest), "{locked:?}, not {latest}");
    }
}

/// #484 review: a foreign key check reads versions newer than the transaction's snapshot. When one
/// is replaced while it waits, it follows the row too, instead of locking the old version.
#[test]
fn a_foreign_key_check_follows_a_version_newer_than_its_snapshot() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut check = db.begin(Isolation::ReadCommitted);
    check.begin_statement().expect("begin");
    let id = check.scan(t)[0].0;
    let update = |id| {
        let mut txn = db.begin(Isolation::ReadCommitted);
        txn.begin_statement().expect("begin");
        assert!(txn.lock_row(t, "items", id, locks::RowLockMode::Update, LockWait::Block).expect("lock"));
        let new = txn.update(t, id, row(1));
        (txn, new)
    };
    let (first, second_version) = update(id);
    first.commit().expect("commit");
    let (second, third_version) = update(second_version);
    let check = waiting(&db, check, 1, move |txn| {
        let current = txn.lock_found(t, second_version, locks::RowLockMode::KeyShare).expect("lock");
        let locked: Vec<RowId> = txn.held_rows.borrow().iter().map(|(_, id, _)| *id).collect();
        (current, locked)
    });
    second.commit().expect("commit");
    assert_eq!(check.join().expect("check"), (false, vec![third_version]));
}

/// #458: a KEY SHARE lock on a row still protects it after another transaction updated it.
#[test]
fn a_key_share_lock_follows_the_row_through_an_update() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut child = db.begin(Isolation::ReadCommitted);
    child.begin_statement().expect("begin");
    let id = child.scan(t)[0].0;
    assert!(child.lock_found(t, id, locks::RowLockMode::KeyShare).expect("lock"));
    let mut other = db.begin(Isolation::ReadCommitted);
    other.begin_statement().expect("begin");
    let new = other.update(t, id, row(1));
    other.commit().expect("commit");
    assert!(impatient(&db).lock_found(t, new, locks::RowLockMode::Update).is_err(), "the child holds the new version");
    child.commit().expect("commit");
    assert!(impatient(&db).lock_found(t, new, locks::RowLockMode::Update).expect("free"));
}

/// #458 review: a KEY SHARE lock taken while another transaction is updating the row protects
/// the version that transaction commits.
#[test]
fn a_key_share_lock_reaches_the_version_being_written() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut updater = db.begin(Isolation::ReadCommitted);
    updater.begin_statement().expect("begin");
    let id = updater.scan(t)[0].0;
    let first = updater.update(t, id, row(1));
    let second = updater.update(t, first, row(1));
    let mut child = db.begin(Isolation::ReadCommitted);
    child.begin_statement().expect("begin");
    assert!(child.lock_found(t, id, locks::RowLockMode::KeyShare).expect("lock"));
    updater.commit().expect("commit");
    assert!(impatient(&db).lock_found(t, second, locks::RowLockMode::Update).is_err(), "the child holds the new version");
    child.commit().expect("commit");
    assert!(impatient(&db).lock_found(t, second, locks::RowLockMode::Update).expect("free"));
}

/// #458 review: giving up claims wakes their waiters when nothing else is released with them.
#[test]
fn giving_up_a_claim_wakes_its_waiter() {
    let (db, oids) = db_with_tables(&["items"], &[(1, "x")]);
    let t = oids[0];
    let mut a = db.begin(Isolation::ReadCommitted);
    a.set_backend_pid(1);
    a.begin_statement().expect("begin");
    let id = a.scan(t)[0].0;
    a.begin_restartable();
    a.claim_delete(t, id);
    assert!(a.undo_statement());
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = {
        let db = std::sync::Arc::clone(&db);
        std::thread::spawn(move || {
            let mut b = db.begin(Isolation::ReadCommitted);
            b.set_backend_pid(2);
            b.set_wait_limits(WaitLimits { deadlock_timeout: std::time::Duration::from_secs(600), ..WaitLimits::default() });
            b.begin_statement().expect("begin");
            tx.send(b.row_stays(t, id).expect("wait")).expect("send");
        })
    };
    while db.lock_waits().0.is_empty() {
        std::thread::yield_now();
    }
    a.begin_restartable();
    a.end_restartable();
    assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("woken"), "the row stays");
    waiter.join().expect("waiter");
}

/// A lock that keeps writers out restarts a statement that started before the last of them committed;
/// one that lets them in does not.
#[test]
fn a_lock_that_did_not_wait_restarts_for_rows_committed_since() {
    let (db, oids) = db_with_tables(&["t", "u"], &[]);
    let mut a = db.begin(Isolation::ReadCommitted);
    let start = |a: &mut Txn| {
        a.begin_statement().expect("begin");
        a.begin_restartable();
    };
    start(&mut a);
    let mut b = db.begin(Isolation::ReadCommitted);
    b.begin_statement().expect("begin");
    b.insert(oids[0], vec![Value::Int4(1), Value::Text("a".into())]);
    b.commit().expect("commit");
    let (row_exclusive, share) = (3, 5);
    a.locker().lock(oids[0], row_exclusive).expect("writers do not keep each other out");
    a.locker().lock(oids[1], share).expect("another table's rows");
    let err = a.locker().lock(oids[0], share).expect_err("the snapshot lacks the row");
    assert_eq!(err.code, code::STATEMENT_RESTART);
    assert!(a.undo_statement() && a.take_lock_restart());
    start(&mut a);
    a.locker().lock(oids[0], share).expect("the new snapshot has it");
    assert_eq!(ids(&a, oids[0]), [1]);
}
