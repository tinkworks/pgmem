use crate::support::{TestDb, setup};
use postgres::Client;

fn lock_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE jobs (id int PRIMARY KEY, status text NOT NULL)").expect("CREATE");
    c.execute("INSERT INTO jobs (id, status) VALUES (1, 'queued'), (2, 'queued'), (3, 'done')", &[]).expect("INSERT");
    (db, c)
}

fn ids(c: &mut Client, sql: &str) -> Vec<i32> {
    c.query(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e:?}")).iter().map(|r| r.get(0)).collect()
}

#[test]
fn locking_for_update() {
    let (_db, mut c) = lock_setup();
    assert_eq!(ids(&mut c, "SELECT id FROM jobs WHERE status = 'queued' ORDER BY id FOR UPDATE"), vec![1, 2]);
}

#[test]
fn locking_for_update_skip_locked() {
    let (_db, mut c) = lock_setup();
    assert_eq!(ids(&mut c, "SELECT id FROM jobs WHERE status = 'queued' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"), vec![1]);
}

#[test]
fn locking_for_share() {
    let (_db, mut c) = lock_setup();
    assert_eq!(ids(&mut c, "SELECT id FROM jobs ORDER BY id FOR SHARE").len(), 3);
}

#[test]
fn locking_for_no_key_update() {
    let (_db, mut c) = lock_setup();
    assert_eq!(ids(&mut c, "SELECT id FROM jobs WHERE id = 1 FOR NO KEY UPDATE"), vec![1]);
}

#[test]
fn locking_for_key_share_of() {
    let (_db, mut c) = lock_setup();
    assert_eq!(ids(&mut c, "SELECT id FROM jobs WHERE id = 2 FOR KEY SHARE OF jobs NOWAIT"), vec![2]);
}

/// The tables inside a join with an alias are locked too, though only the locking clause can name them.
#[test]
fn locking_inside_an_aliased_join() {
    let (db, mut c) = lock_setup();
    c.batch_execute("CREATE TABLE runs (id int, n int); INSERT INTO runs VALUES (1, 7), (2, 8)").expect("CREATE");
    let mut other = db.connect();
    for (of, jobs_left, runs_left) in [("", vec![2, 3], vec![2]), ("OF j", vec![2, 3], vec![1, 2]), ("OF runs", vec![1, 2, 3], vec![2])] {
        c.batch_execute("BEGIN").expect("BEGIN");
        let sql = format!("SELECT k.id FROM (jobs j JOIN runs USING (id)) k WHERE k.n = 7 FOR UPDATE {of}");
        assert_eq!(ids(&mut c, &sql), vec![1], "{sql}");
        assert_eq!(ids(&mut other, "SELECT id FROM jobs ORDER BY id FOR UPDATE SKIP LOCKED"), jobs_left, "jobs: {sql}");
        assert_eq!(ids(&mut other, "SELECT id FROM runs ORDER BY id FOR UPDATE SKIP LOCKED"), runs_left, "runs: {sql}");
        c.batch_execute("COMMIT").expect("COMMIT");
    }
}
