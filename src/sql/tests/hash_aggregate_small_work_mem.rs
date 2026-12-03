//! PostgreSQL's aset.c may hand a hash aggregate the memory context of an
//! earlier one built under `work_mem` below 1MB, chunk limit and all. pos3ql
//! sizes every hash aggregate's contexts as fresh ones, so such a later
//! aggregate runs, with pos3ql's own memory figures.

use super::compatibility_diagnostics::with_engine;
use super::*;

/// The rows after the statistics go in by 1000, under the test
/// transaction's row limit.
const SETUP: [&str; 9] = [
    "CREATE TABLE reuse (a int) WITH (autovacuum_enabled = off)",
    "INSERT INTO reuse SELECT i % 20 FROM generate_series(1, 200) i",
    "ANALYZE reuse",
    "INSERT INTO reuse SELECT (i * 7919) % 5000 FROM generate_series(201, 1200) i",
    "INSERT INTO reuse SELECT (i * 7919) % 5000 FROM generate_series(1201, 2200) i",
    "INSERT INTO reuse SELECT (i * 7919) % 5000 FROM generate_series(2201, 3200) i",
    "INSERT INTO reuse SELECT (i * 7919) % 5000 FROM generate_series(3201, 4200) i",
    "INSERT INTO reuse SELECT (i * 7919) % 5000 FROM generate_series(4201, 5200) i",
    "INSERT INTO reuse SELECT (i * 7919) % 5000 FROM generate_series(5201, 6200) i",
];

fn session(engine: &mut Engine, budget: &mut Budget, guc: &GucState, sql: &str) -> Vec<u8> {
    run_with_guc(engine, budget, sql, 32 << 20, guc)
}

#[test]
fn a_hash_aggregate_after_a_small_work_mem_one_runs_in_the_same_session() {
    with_engine("hash-aggregate-small-work-mem", |engine, budget| {
        for sql in SETUP {
            assert!(
                error_sqlstates(&run_with(engine, budget, sql)).is_empty(),
                "{sql}"
            );
        }
        let query = "SELECT DISTINCT a FROM reuse";
        for (work_mem, earlier) in [
            ("64kB", "EXPLAIN (COSTS OFF) SELECT DISTINCT a FROM reuse"),
            ("512kB", "EXPLAIN (COSTS OFF) SELECT DISTINCT a FROM reuse"),
            ("64kB", "SELECT DISTINCT a FROM reuse LIMIT 1"),
        ] {
            let guc = GucState::new();
            session(
                engine,
                budget,
                &guc,
                &format!("SET work_mem = '{work_mem}'"),
            );
            session(engine, budget, &guc, earlier);
            session(engine, budget, &guc, "SET work_mem = '64kB'");
            session(engine, budget, &guc, "SET hash_mem_multiplier = 1");
            let output = session(engine, budget, &guc, query);
            assert!(
                error_sqlstates(&output).is_empty(),
                "after {earlier} at {work_mem}"
            );
            assert_eq!(data_rows(&output).len(), 5000);
            let analyzed = session(
                engine,
                budget,
                &guc,
                "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT DISTINCT a FROM reuse",
            );
            assert!(error_sqlstates(&analyzed).is_empty());
            assert!(
                data_rows(&analyzed)
                    .iter()
                    .any(|line| line.starts_with("HashAggregate")),
                "{:?}",
                data_rows(&analyzed)
            );
        }
    });
}
