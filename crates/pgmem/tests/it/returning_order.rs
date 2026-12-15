//! RETURNING order of `UPDATE ... FROM` and `DELETE ... USING` (#322).
//!
//! SQL leaves it unspecified, but Postgres plans the shape a job queue uses (an `ORDER BY ...
//! LIMIT` subquery joined to the target's primary key) as a nested loop driven by the subquery,
//! so rows come back in the subquery's order, and clients rely on it. Every test here uses a
//! keyed target and a `LIMIT` subquery with `ORDER BY`, where Postgres 18 reliably picks that
//! plan; the heap order (2, 4) differs from the subquery's (4, 2).

use crate::support::{TestDb, setup};
use postgres::Client;

fn jobs() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE job (id int PRIMARY KEY, priority int NOT NULL, due bool NOT NULL, state text NOT NULL DEFAULT 'queued');
         INSERT INTO job (id, priority, due) VALUES (1, 9, false), (2, 5, true), (3, 1, true), (4, 7, true);",
    )
    .expect("fixture");
    (db, c)
}

fn ids(c: &mut Client, sql: &str) -> Vec<i32> {
    c.query(sql, &[]).expect(sql).iter().map(|r| r.get(0)).collect()
}

#[test]
fn update_from_limit_subquery_returns_in_subquery_order() {
    let (_db, mut c) = jobs();
    let got = ids(
        &mut c,
        "UPDATE job SET state = 'running'
         FROM (SELECT id FROM job WHERE due ORDER BY priority DESC LIMIT 2) next
         WHERE job.id = next.id RETURNING job.id",
    );
    assert_eq!(got, vec![4, 2]);
}

#[test]
fn update_from_cte_claim_returns_in_cte_order() {
    let (_db, mut c) = jobs();
    let got = ids(
        &mut c,
        "WITH next AS (SELECT id FROM job WHERE due AND state = 'queued' ORDER BY priority DESC, id LIMIT 2 FOR UPDATE SKIP LOCKED)
         UPDATE job SET state = 'running' FROM next WHERE job.id = next.id RETURNING job.id",
    );
    assert_eq!(got, vec![4, 2]);
}

#[test]
fn delete_using_limit_subquery_returns_in_subquery_order() {
    let (_db, mut c) = jobs();
    let got = ids(
        &mut c,
        "DELETE FROM job USING (SELECT id FROM job WHERE due ORDER BY priority DESC LIMIT 2) next
         WHERE job.id = next.id RETURNING job.id",
    );
    assert_eq!(got, vec![4, 2]);
    assert_eq!(ids(&mut c, "SELECT id FROM job ORDER BY id"), vec![1, 3]);
}

#[test]
fn update_from_ascending_subquery_returns_in_subquery_order() {
    let (_db, mut c) = jobs();
    let got = ids(
        &mut c,
        "UPDATE job SET priority = priority + 1
         FROM (SELECT id FROM job ORDER BY priority LIMIT 3) next
         WHERE job.id = next.id RETURNING job.id",
    );
    assert_eq!(got, vec![3, 2, 4]);
}
