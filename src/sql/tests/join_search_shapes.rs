use super::*;

/// Join shapes the join search does not model run as the executor's own
/// join instead of failing. Results were read from PostgreSQL 18.6
/// (`initdb --locale=C`).
#[test]
fn join_shapes_outside_the_search_model_run() {
    let config = test_config("join-search-shapes");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success_script(
        &mut engine,
        "CREATE TABLE ja (k int, x int);
CREATE TABLE jb (k int, y int);
CREATE TABLE jc (k int, z int);
CREATE TABLE jd (k int primary key, w int);
INSERT INTO ja SELECT g % 20, g FROM generate_series(1, 60) g;
INSERT INTO jb SELECT g % 25, g FROM generate_series(1, 50) g;
INSERT INTO jc SELECT g % 15, g FROM generate_series(1, 45) g;
INSERT INTO jd SELECT g, g * 2 FROM generate_series(1, 30) g;
ANALYZE ja;
ANALYZE jb;
ANALYZE jc;
ANALYZE jd;",
        true,
    );
    for (query, expected) in [
        (
            "SELECT count(*), sum(k), sum(x), sum(y) FROM ja FULL JOIN jb USING (k)",
            "130|1360|3660|3135",
        ),
        (
            "SELECT count(*), sum(k) FROM (ja JOIN jb USING (k)) JOIN jc USING (k)",
            "270|1890",
        ),
        (
            "SELECT count(*), sum(k) FROM ja JOIN (jb JOIN jc USING (k)) USING (k)",
            "270|1890",
        ),
        (
            "SELECT count(*), sum(k) FROM (ja NATURAL JOIN jb) \
             NATURAL JOIN (jc JOIN jd USING (k))",
            "252|1890",
        ),
        (
            "SELECT count(*), sum(k) FROM ((ja JOIN jb USING (k)) JOIN jc USING (k)) \
             FULL JOIN jd USING (k)",
            "286|2250",
        ),
        (
            "SELECT count(*) FROM jd d1 JOIN jd d2 ON d1.k = d2.k \
             LEFT JOIN ja ON ja.k = d2.w WHERE d1.w > 10",
            "33",
        ),
        (
            "SELECT count(*) FROM jd d1 JOIN jd d2 ON d1.k = d2.k \
             AND d1.w = 5 + d2.w - 5 WHERE d2.w < 40",
            "19",
        ),
        (
            "SELECT count(*) FROM ja WHERE EXISTS (SELECT 1 FROM jb JOIN jc \
             ON jb.k = jc.k WHERE jb.k = ja.k OR jc.z = ja.x)",
            "55",
        ),
        (
            "SELECT count(*) FROM ja LEFT JOIN (jb LEFT JOIN jc ON jb.k = jc.k) \
             ON ja.k = jb.k AND jc.z IS NULL",
            "75",
        ),
        (
            "SELECT count(*) FROM ja WHERE ja.k IN (SELECT jb.k FROM jb WHERE jb.y > ja.x) \
             AND NOT EXISTS (SELECT 1 FROM jc WHERE jc.k = ja.k AND jc.z > ja.x)",
            "10",
        ),
    ] {
        assert_eq!(
            data_rows(&session.success(&mut engine, query, true)),
            [expected],
            "{query}"
        );
        session.explain_prints_own_plan(&mut engine, query);
    }
}
