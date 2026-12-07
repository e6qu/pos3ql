//! `USING` joins whose merged columns need a coercion, nested in
//! parenthesized joins, as PostgreSQL 18.6 reads and reports them.

use super::compatibility_diagnostics::{diagnostics, with_engine};
use super::*;

#[test]
fn merged_columns_read_the_side_postgresql_chooses_coerced() {
    with_engine("using-join-coercions", |engine, budget| {
        for sql in [
            "CREATE TABLE cd (d date, n numeric(10,1), v varchar(5))",
            "CREATE TABLE ct (d timestamp, n numeric, v text)",
            "INSERT INTO cd VALUES ('2024-01-02', 1.5, 'ab'), ('2024-01-03', 2.5, 'cd')",
            "INSERT INTO ct VALUES ('2024-01-02', 1.50, 'ab'), ('2024-01-04', 3, 'ef')",
        ] {
            run_with(engine, budget, sql);
        }
        let rows = |engine: &mut Engine, budget: &mut Budget, sql: &str| {
            data_rows(&run_with(engine, budget, sql))
        };
        // The date side converts to the merged timestamp type.
        assert_eq!(
            rows(engine, budget, "SELECT d FROM cd JOIN ct USING (d)"),
            ["2024-01-02 00:00:00"]
        );
        // An inner join reads the side that needs no coercion: the
        // unconstrained numeric keeps its own scale.
        assert_eq!(
            rows(engine, budget, "SELECT n FROM cd JOIN ct USING (n)"),
            ["1.50"]
        );
        // A full join's COALESCE converts each side; of two string types
        // the first one written stays.
        assert_eq!(
            rows(
                engine,
                budget,
                "SELECT d, pg_typeof(v) FROM cd FULL JOIN ct USING (d, v) ORDER BY d"
            ),
            [
                "2024-01-02 00:00:00|character varying",
                "2024-01-03 00:00:00|character varying",
                "2024-01-04 00:00:00|character varying",
            ]
        );
        // The sides' shared type modifier is the merged column's.
        run_with(
            engine,
            budget,
            "CREATE VIEW cv AS SELECT n FROM cd JOIN cd c2 USING (n)",
        );
        assert_eq!(
            rows(
                engine,
                budget,
                "SELECT format_type(atttypid, atttypmod) FROM pg_attribute \
                 WHERE attrelid = 'cv'::regclass AND attnum = 1"
            ),
            ["numeric(10,1)"]
        );
    });
}

#[test]
fn nested_coerced_using_joins_plan_in_the_join_search() {
    with_engine("nested-using-coercions", |engine, budget| {
        for sql in [
            "CREATE TABLE na (a int, x int)",
            "CREATE TABLE nb (a bigint, y int)",
            "CREATE TABLE nn (a numeric, w int)",
            "INSERT INTO na SELECT g, g FROM generate_series(1, 300) g",
            "INSERT INTO nb SELECT g, g FROM generate_series(100, 400) g",
            "INSERT INTO nn SELECT g, g FROM generate_series(200, 500) g",
            "ANALYZE na, nb, nn",
        ] {
            run_with(engine, budget, sql);
        }
        let query = "SELECT count(*), sum(a) FROM na JOIN (nb JOIN nn USING (a)) j USING (a)";
        let plan = data_rows(&run_with(
            engine,
            budget,
            &format!("EXPLAIN (COSTS OFF) {query}"),
        ));
        // Each cross-type equality hashes its operands cast to the type
        // PostgreSQL compares them as.
        assert!(
            plan.iter().all(|line| !line.contains("Nested Loop")),
            "{plan:?}"
        );
        assert!(
            plan.iter()
                .any(|line| line.contains("Hash Cond: ((nb.a)::numeric = nn.a)")),
            "{plan:?}"
        );
        assert_eq!(data_rows(&run_with(engine, budget, query)), ["101|25250"]);
    });
}

#[test]
fn merged_columns_without_an_equality_operator_fail_with_its_hint() {
    with_engine("using-join-operators", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE TABLE oj (j json, p point, t text, i int)",
        );
        let hint = " hint: No operator matches the given name and argument types. \
                    You might need to add explicit type casts.";
        for (sql, message) in [
            ("SELECT * FROM oj JOIN oj o2 USING (j)", "json = json"),
            ("SELECT * FROM oj JOIN oj o2 USING (p)", "point = point"),
            (
                "SELECT * FROM oj JOIN (SELECT t AS i FROM oj) s USING (i)",
                "integer = text",
            ),
        ] {
            assert_eq!(
                diagnostics(&run_with(engine, budget, sql)),
                [format!(
                    "ERROR 42883 operator does not exist: {message}{hint}"
                )],
                "{sql}"
            );
        }
    });
}

#[test]
fn hidden_join_names_report_postgresql_errors() {
    with_engine("hidden-join-names", |engine, budget| {
        run_with(engine, budget, "CREATE TABLE ha (a int, x int)");
        run_with(engine, budget, "CREATE TABLE hb (a int, y int)");
        // A `USING ... AS` alias is no range-table entry: hidden inside an
        // aliased join it is missing, without a detail.
        assert_eq!(
            diagnostics(&run_with(
                engine,
                budget,
                "SELECT u.a FROM (ha JOIN hb USING (a) AS u) j"
            )),
            ["ERROR 42P01 missing FROM-clause entry for table \"u\" @8"]
        );
        // A relation hidden at any depth is an invalid reference.
        assert_eq!(
            diagnostics(&run_with(
                engine,
                budget,
                "SELECT ha.x FROM ((ha JOIN hb USING (a)) j1 JOIN hb h2 USING (a)) j2"
            )),
            [
                "ERROR 42P01 invalid reference to FROM-clause entry for table \"ha\" @8 \
                 detail: There is an entry for table \"ha\", but it cannot be referenced \
                 from this part of the query."
            ]
        );
    });
}
