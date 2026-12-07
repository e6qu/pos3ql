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

fn candidates_compared() -> u64 {
    crate::sql::exec::constraints::KEY_CANDIDATES_COMPARED.with(core::cell::Cell::get)
}

/// Expression and partial unique indexes and exclusion constraints compare a
/// written row only with rows that may share its key: committed rows the
/// index's value binding names and pending rows the pending key index names.
/// A whole-table pass compares each inserted row with every earlier one:
/// 79,800 comparisons for 400 rows.
#[test]
fn evaluated_keys_compare_candidates_linearly() {
    let config = test_config("evaluated-pending-keys");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE evaluated(id int, name text, code int, active bool, \
         EXCLUDE USING btree (id WITH =)); \
         CREATE UNIQUE INDEX evaluated_lower ON evaluated (lower(name)); \
         CREATE UNIQUE INDEX evaluated_active ON evaluated (code) WHERE active",
        false,
    );
    let mut compared = [0; 2];
    for (position, (first, last)) in [(1, 400), (401, 1200)].into_iter().enumerate() {
        let before = candidates_compared();
        session.success(
            &mut engine,
            &format!(
                "BEGIN; INSERT INTO evaluated SELECT g, 'Name' || g, \
                 CASE WHEN g % 2 = 0 THEN g ELSE g % 7 END, g % 2 = 0 \
                 FROM generate_series({first}, {last}) g; COMMIT"
            ),
            false,
        );
        compared[position] = candidates_compared() - before;
    }
    // Inactive rows share seven codes; the partial index holds none of them.
    assert!(compared[0] <= 3 * 400, "{compared:?}");
    assert!(compared[1] <= 2 * compared[0] + 16, "{compared:?}");
    assert_eq!(
        data_rows(&session.success(&mut engine, "SELECT count(*) FROM evaluated", true)),
        ["1200"]
    );
}

/// The evaluated keys keep PostgreSQL's verdicts against committed and own
/// pending rows: equal expression keys collide whatever the case, a partial
/// index ignores rows outside its predicate, an exclusion's equality
/// element collides, and deletes, updates and savepoint rollbacks free or
/// restore keys.
#[test]
fn evaluated_keys_follow_committed_and_own_rows() {
    let config = test_config("evaluated-pending-verdicts");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE judged(id int, name text, code int, active bool, \
         EXCLUDE USING btree (id WITH =)); \
         CREATE UNIQUE INDEX judged_lower ON judged (lower(name)); \
         CREATE UNIQUE INDEX judged_active ON judged (code) WHERE active; \
         INSERT INTO judged SELECT g, 'N' || g, g, g % 2 = 0 FROM generate_series(1, 50) g",
        false,
    );
    let mut run = |sql: &str, expected: &[&str]| {
        if !expected.is_empty() {
            session.success(&mut engine, "SAVEPOINT failing", false);
        }
        let output = session.execute(&mut engine, sql, false);
        assert_eq!(error_sqlstates(&output), expected, "{sql}");
        if !expected.is_empty() {
            session.success(&mut engine, "ROLLBACK TO SAVEPOINT failing", false);
        }
    };
    run("BEGIN", &[]);
    // Committed rows.
    run(
        "INSERT INTO judged VALUES (100, 'n7', 1000, false)",
        &["23505"],
    );
    run(
        "INSERT INTO judged VALUES (100, 'x100', 4, true)",
        &["23505"],
    );
    run("INSERT INTO judged VALUES (100, 'x100', 3, true)", &[]);
    run(
        "INSERT INTO judged VALUES (7, 'x7', 3000, false)",
        &["23P01"],
    );
    // Own pending rows.
    run(
        "INSERT INTO judged SELECT g, 'P' || g, g, true FROM generate_series(200, 300) g",
        &[],
    );
    run(
        "INSERT INTO judged VALUES (400, 'p250', 4000, false)",
        &["23505"],
    );
    run(
        "INSERT INTO judged VALUES (400, 'x400', 250, true)",
        &["23505"],
    );
    run("INSERT INTO judged VALUES (400, 'x400', 250, false)", &[]);
    run(
        "INSERT INTO judged VALUES (250, 'x250', 5000, false)",
        &["23P01"],
    );
    run(
        "INSERT INTO judged VALUES (500, 'x500', 3, true)",
        &["23505"],
    );
    // One statement's own earlier row.
    run(
        "INSERT INTO judged VALUES (600, 'Same', 600, true), (601, 'SAME', 601, true)",
        &["23505"],
    );
    run(
        "INSERT INTO judged VALUES (600, 'a', 600, true), (600, 'b', 601, true)",
        &["23P01"],
    );
    // Deleted, rekeyed and restored keys.
    run("DELETE FROM judged WHERE id = 260", &[]);
    run("INSERT INTO judged VALUES (260, 'p260', 260, true)", &[]);
    run(
        "UPDATE judged SET name = 'moved', code = 9000, id = 9000 WHERE id = 270",
        &[],
    );
    run("INSERT INTO judged VALUES (270, 'P270', 270, true)", &[]);
    run("SAVEPOINT moved", &[]);
    run(
        "UPDATE judged SET name = 'gone', active = false, id = 9100 WHERE id = 280",
        &[],
    );
    run("INSERT INTO judged VALUES (280, 'p280', 280, true)", &[]);
    run("ROLLBACK TO SAVEPOINT moved", &[]);
    run(
        "INSERT INTO judged VALUES (9200, 'p280', 9200, false)",
        &["23505"],
    );
    run(
        "INSERT INTO judged VALUES (280, 'x280', 9300, false)",
        &["23P01"],
    );
    run(
        "INSERT INTO judged VALUES (9400, 'x9400', 280, true)",
        &["23505"],
    );
    run("COMMIT", &[]);
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT count(*), count(*) FILTER (WHERE active), max(id) FROM judged",
            true
        )),
        ["154|128|9000"]
    );
}

/// Text keys hash by their bytes because every collation is deterministic:
/// like PostgreSQL, providers other than ICU refuse nondeterministic ones.
#[test]
fn nondeterministic_collations_are_rejected() {
    let config = test_config("nondeterministic-collations");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    let output = session.execute(
        &mut engine,
        "CREATE COLLATION loose (PROVIDER = libc, LOCALE = 'C', DETERMINISTIC = false)",
        false,
    );
    assert_eq!(error_sqlstates(&output), ["0A000"]);
    session.success(
        &mut engine,
        "CREATE COLLATION strict (PROVIDER = libc, LOCALE = 'C', DETERMINISTIC = true)",
        false,
    );
}

fn key_table_walks() -> u64 {
    crate::sql::exec::constraints::KEY_TABLE_WALKS.with(core::cell::Cell::get)
}

const BOUND_KEY_TABLES: &str = "CREATE TABLE ex_expr(a int, b int, \
     EXCLUDE USING btree ((a % 1000) WITH =) WHERE (b > 0)); \
     CREATE TABLE ex_range(r int, lo int, hi int, \
     EXCLUDE USING gist (int4range(r, r, '[]') WITH =, int4range(lo, hi) WITH &&) \
     WHERE (r > 0)); \
     CREATE TABLE nnd(a int, b int, c int, UNIQUE NULLS NOT DISTINCT (a, b)); \
     CREATE UNIQUE INDEX nnd_cb ON nnd ((c % 2000), b) NULLS NOT DISTINCT WHERE a > 0; \
     CREATE TABLE deferred(a int, b int, \
     CONSTRAINT deferred_x EXCLUDE USING btree ((a % 100) WITH =) DEFERRABLE INITIALLY DEFERRED, \
     CONSTRAINT deferred_u UNIQUE NULLS NOT DISTINCT (b) DEFERRABLE INITIALLY DEFERRED)";

/// Exclusion constraints over expressions or with a predicate, and NULL keys
/// of `NULLS NOT DISTINCT` unique keys, are held by value bindings: a write
/// compares only the rows that may share its key and never reads the whole
/// table, so a bulk insert checks in linear time.
#[test]
fn evaluated_exclusion_and_null_keys_probe_bindings() {
    let config = test_config("bound-key-probes");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(&mut engine, BOUND_KEY_TABLES, false);
    let walks = key_table_walks();
    let mut compared = [0; 2];
    for (position, (first, last)) in [(1, 400), (401, 1200)].into_iter().enumerate() {
        let before = candidates_compared();
        for insert in [
            "INSERT INTO ex_expr SELECT g, g % 3 - 1",
            "INSERT INTO ex_range SELECT g / 4, g * 10, g * 10 + 5",
            "INSERT INTO nnd SELECT g, CASE WHEN g % 2 = 0 THEN g END, g",
        ] {
            session.success(
                &mut engine,
                &format!("{insert} FROM generate_series({first}, {last}) g"),
                false,
            );
        }
        compared[position] = candidates_compared() - before;
    }
    assert_eq!(key_table_walks(), walks);
    assert!(compared[1] <= 2 * compared[0] + 64, "{compared:?}");
    let mut run = |sql: &str, expected: &[&str]| {
        let output = session.execute(&mut engine, sql, false);
        assert_eq!(error_sqlstates(&output), expected, "{sql}");
    };
    // Committed keys, rows outside a predicate, and one statement's rows.
    run("INSERT INTO ex_expr VALUES (1001, 1)", &["23P01"]);
    run("INSERT INTO ex_expr VALUES (1003, 1)", &[]);
    run("INSERT INTO ex_expr VALUES (2003, 0)", &[]);
    run(
        "INSERT INTO ex_expr VALUES (1999, 1), (2999, 1)",
        &["23P01"],
    );
    run("INSERT INTO ex_range VALUES (1, 42, 43)", &["23P01"]);
    run("INSERT INTO ex_range VALUES (0, 15, 18)", &[]);
    run(
        "INSERT INTO ex_range VALUES (6, 1, 2), (6, 1, 3)",
        &["23P01"],
    );
    run("INSERT INTO nnd VALUES (1, NULL, 5001)", &["23505"]);
    run("INSERT INTO nnd VALUES (5001, NULL, 201)", &["23505"]);
    run("INSERT INTO nnd VALUES (-1, NULL, 201)", &[]);
    run(
        "INSERT INTO nnd VALUES (NULL, NULL, 7001), (NULL, NULL, 7002)",
        &["23505"],
    );
    // Arbiters.
    run(
        "INSERT INTO ex_expr VALUES (1002, 2) ON CONFLICT DO NOTHING; \
         INSERT INTO nnd VALUES (3, NULL, 9003) ON CONFLICT (a, b) DO UPDATE SET c = 1903; \
         INSERT INTO nnd VALUES (9005, NULL, 1005) ON CONFLICT ((c % 2000), b) WHERE a > 0 \
         DO UPDATE SET c = 1905",
        &[],
    );
    assert_eq!(key_table_walks(), walks);
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT count(*) FROM ex_expr WHERE a = 1002 AND b = 2; \
             SELECT a, c FROM nnd WHERE a IN (3, 1005, 9005) ORDER BY a",
            false
        )),
        ["0", "3|1903", "1005|1905"]
    );
}

/// The bindings of evaluated exclusion keys and `NULLS NOT DISTINCT` NULL
/// keys survive a restart, a checkpoint and a cold read from object storage,
/// deferred keys are checked at commit, and none of it reads the whole table.
#[test]
fn bound_keys_survive_restart_checkpoint_and_cold_reads() {
    // (object storage, checkpoint, cold read)
    for (stored, checkpoint, cold) in [
        (false, false, false),
        (true, false, true),
        (true, true, false),
        (true, true, true),
    ] {
        let name = format!("bound-key-recovery-{stored}-{checkpoint}-{cold}");
        let mut config = test_config(&name);
        config.object_store_on = stored;
        config.object_store_sim = stored;
        config.wal_upload = stored;
        config.wal_upload_sync = stored;
        config.object_store_bucket = format!("{name}-{}", std::process::id());
        if stored {
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
        let mut budget = test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
        session.success(&mut engine, BOUND_KEY_TABLES, false);
        session.success(
            &mut engine,
            "INSERT INTO ex_expr SELECT g, g % 3 - 1 FROM generate_series(1, 300) g; \
             INSERT INTO ex_range SELECT g / 4, g * 10, g * 10 + 5 \
             FROM generate_series(1, 300) g; \
             INSERT INTO nnd SELECT g, CASE WHEN g % 2 = 0 THEN g END, g \
             FROM generate_series(1, 300) g; \
             INSERT INTO deferred VALUES (1, NULL), (2, 2)",
            false,
        );
        if checkpoint {
            assert!(engine.checkpoint().unwrap());
        }
        if stored {
            engine.commit_wal().unwrap();
        }
        drop(session);
        drop(engine);
        if cold {
            std::fs::remove_dir_all(&config.data_dir).unwrap();
        }
        let mut budget = test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
        let walks = key_table_walks();
        let mut run = |sql: &str, expected: &[&str]| {
            let output = session.execute(&mut engine, sql, false);
            assert_eq!(error_sqlstates(&output), expected, "{name}: {sql}");
        };
        run("INSERT INTO ex_expr VALUES (1002, 1)", &["23P01"]);
        run("INSERT INTO ex_expr VALUES (1003, 1)", &[]);
        run("INSERT INTO ex_range VALUES (1, 42, 43)", &["23P01"]);
        run("INSERT INTO ex_range VALUES (0, 15, 18)", &[]);
        run("INSERT INTO nnd VALUES (1, NULL, 5001)", &["23505"]);
        run("INSERT INTO nnd VALUES (5001, NULL, 201)", &["23505"]);
        run(
            "INSERT INTO nnd VALUES (3, NULL, 9003) ON CONFLICT (a, b) DO UPDATE SET c = 1903",
            &[],
        );
        // A deferred key is checked at commit; a later write that
        // replaced the conflicting row version leaves nothing to check.
        run(
            "BEGIN; INSERT INTO deferred VALUES (101, 3), (3, NULL); \
             UPDATE deferred SET a = 4 WHERE a = 101; \
             UPDATE deferred SET b = 5 WHERE a = 3; COMMIT",
            &[],
        );
        run(
            "BEGIN; INSERT INTO deferred VALUES (102, 6); COMMIT",
            &["23P01"],
        );
        run(
            "BEGIN; INSERT INTO deferred VALUES (6, NULL); COMMIT",
            &["23505"],
        );
        assert_eq!(key_table_walks(), walks, "{name}");
        assert_eq!(
            data_rows(&session.success(
                &mut engine,
                "SELECT c FROM nnd WHERE a = 3; SELECT count(*) FROM deferred",
                false
            )),
            ["1903", "4"],
            "{name}"
        );
        drop(session);
        drop(engine);
        if stored {
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
        std::fs::remove_dir_all(&config.data_dir).unwrap();
    }
}
