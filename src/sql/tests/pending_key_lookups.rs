//! Unique checks read only the pending rows whose key may equal theirs, so a
//! bulk write into a keyed table checks in linear time, not quadratic.

use super::*;
use crate::storage::PENDING_KEY_ROWS_READ;

fn rows_read() -> u64 {
    PENDING_KEY_ROWS_READ.with(core::cell::Cell::get)
}

/// A whole-table pending pass reads every earlier row of the statement for
/// each inserted row: 79,800 reads for 400 rows and 319,600 for 800. The
/// pending key index reads only rows that may hold the key, so doubling the
/// rows at most doubles the reads; both transaction modes.
#[test]
fn bulk_inserts_read_pending_rows_linearly() {
    for mode in [
        crate::config::TransactionMode::Mvcc,
        crate::config::TransactionMode::Locking,
    ] {
        let mut config = test_config(&format!("pending-key-lookups-{mode:?}"));
        config.transaction_mode = mode;
        let mut budget = test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
        session.success(
            &mut engine,
            "CREATE TABLE keyed(id int PRIMARY KEY, n bigint UNIQUE, note text)",
            false,
        );
        let mut reads = [0; 2];
        for (position, (first, last)) in [(1, 400), (401, 1200)].into_iter().enumerate() {
            let before = rows_read();
            session.success(
                &mut engine,
                &format!(
                    "BEGIN; INSERT INTO keyed SELECT g, g * 2, 'r' || g \
                     FROM generate_series({first}, {last}) g; COMMIT"
                ),
                false,
            );
            reads[position] = rows_read() - before;
        }
        assert!(reads[0] <= 2 * 400, "{mode:?}: {reads:?}");
        assert!(reads[1] <= 2 * reads[0] + 16, "{mode:?}: {reads:?}");
        assert_eq!(
            data_rows(&session.success(&mut engine, "SELECT count(*) FROM keyed", true)),
            ["1200"],
            "{mode:?}"
        );
    }
}

/// The index keeps PostgreSQL's verdicts for the transaction's own pending
/// rows: a duplicate of one is 23505, a deleted or rekeyed row frees its key,
/// a savepoint rollback restores the older key, and NULLS NOT DISTINCT keys
/// collide while plain NULL keys do not.
#[test]
fn pending_keys_follow_own_writes_and_undo() {
    let mut config = test_config("pending-key-verdicts");
    config.transaction_mode = crate::config::TransactionMode::Mvcc;
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE owned(id int PRIMARY KEY, tag int UNIQUE NULLS NOT DISTINCT, free int UNIQUE)",
        false,
    );
    let mut run = |sql: &str, failing: bool| {
        if failing {
            session.success(&mut engine, "SAVEPOINT failing", false);
        }
        let output = session.execute(&mut engine, sql, false);
        let expected: &[&str] = if failing { &["23505"] } else { &[] };
        assert_eq!(error_sqlstates(&output), expected, "{sql}");
        if failing {
            session.success(&mut engine, "ROLLBACK TO SAVEPOINT failing", false);
        }
    };
    run(
        "BEGIN; INSERT INTO owned SELECT g, g, NULL FROM generate_series(1, 100) g",
        false,
    );
    run("INSERT INTO owned VALUES (50, 1000, NULL)", true);
    run("ROLLBACK", false);
    run(
        "BEGIN; INSERT INTO owned SELECT g, g, NULL FROM generate_series(1, 100) g",
        false,
    );
    run("DELETE FROM owned WHERE id = 5", false);
    run("INSERT INTO owned VALUES (5, 5, NULL)", false);
    run("UPDATE owned SET id = 1000 WHERE id = 6", false);
    run("INSERT INTO owned VALUES (6, 1006, NULL)", false);
    run("INSERT INTO owned VALUES (1000, 2000, NULL)", true);
    run("ROLLBACK", false);
    run(
        "BEGIN; INSERT INTO owned SELECT g, g, NULL FROM generate_series(1, 100) g",
        false,
    );
    run("SAVEPOINT moved", false);
    run("UPDATE owned SET id = 7001 WHERE id = 70", false);
    run("INSERT INTO owned VALUES (70, 3000, NULL)", false);
    run("ROLLBACK TO SAVEPOINT moved", false);
    run("INSERT INTO owned VALUES (70, 3001, NULL)", true);
    // One statement's own earlier row is pending too.
    run(
        "INSERT INTO owned VALUES (200, 200, NULL), (200, 201, NULL)",
        true,
    );
    run("INSERT INTO owned VALUES (7001, 3002, NULL)", false);
    // NULLS NOT DISTINCT: one NULL tag; plain UNIQUE: any number of NULLs.
    run("INSERT INTO owned VALUES (8001, NULL, NULL)", false);
    run("INSERT INTO owned VALUES (8002, NULL, NULL)", true);
    run("INSERT INTO owned VALUES (8003, 8003, NULL)", false);
    run("COMMIT", false);
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT count(*), count(tag), max(id) FROM owned",
            true
        )),
        ["103|102|8003"]
    );
}
