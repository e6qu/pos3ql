use super::*;

/// Expected plans were read from PostgreSQL 18.6 (`initdb --locale=C`).
/// Each test names its own data directory: tests run in parallel in one process.
fn setup(test: &str) -> (ConfiguredTransactionSession, Engine) {
    let config = test_config(&format!("explain-plan-nodes-{test}"));
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE pn_t (a int, b int); CREATE TABLE pn_u (a int, c text); \
         INSERT INTO pn_t SELECT g % 10, g FROM generate_series(1, 100) g; \
         INSERT INTO pn_u SELECT g, 'x' || g FROM generate_series(1, 20) g; \
         ANALYZE pn_t; ANALYZE pn_u",
        true,
    );
    (session, engine)
}

fn plan(
    session: &mut ConfiguredTransactionSession,
    engine: &mut Engine,
    options: &str,
    query: &str,
) -> Vec<String> {
    data_rows(&session.success(engine, &format!("EXPLAIN ({options}) {query}"), true))
}

/// Memory figures are pos3ql's own; the rest of each line is PostgreSQL's.
fn without_memory(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| match line.strip_suffix("kB") {
            Some(figure) => {
                let digits = figure.trim_end_matches(|c: char| c.is_ascii_digit());
                format!("{digits}NkB")
            }
            None => line,
        })
        .collect()
}

#[test]
fn locking_clauses_show_lock_rows_below_the_limit() {
    let (mut session, mut engine) = setup("locking_clauses_show_lock_rows_below_the_limit");
    let costs = "COSTS OFF";
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_t WHERE a = 1 FOR SHARE"
        ),
        [
            "LockRows",
            "  ->  Seq Scan on pn_t",
            "        Filter: (a = 1)"
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_t ORDER BY b LIMIT 1 FOR NO KEY UPDATE SKIP LOCKED"
        ),
        [
            "Limit",
            "  ->  LockRows",
            "        ->  Sort",
            "              Sort Key: b",
            "              ->  Seq Scan on pn_t",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM (SELECT * FROM pn_t FOR UPDATE) s"
        ),
        [
            "Subquery Scan on s",
            "  ->  LockRows",
            "        ->  Seq Scan on pn_t"
        ]
    );
    // A query without FROM has no rows to lock.
    assert_eq!(
        plan(&mut session, &mut engine, costs, "SELECT 1 FOR UPDATE"),
        ["Result"]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF",
            "SELECT * FROM pn_t WHERE a = 1 ORDER BY b OFFSET 3 LIMIT 4 FOR UPDATE"
        )
        .into_iter()
        .filter(|line| !line.contains("Sort Method"))
        .collect::<Vec<_>>(),
        [
            "Limit (actual rows=4.00 loops=1)",
            "  ->  LockRows (actual rows=7.00 loops=1)",
            "        ->  Sort (actual rows=7.00 loops=1)",
            "              Sort Key: b",
            "              ->  Seq Scan on pn_t (actual rows=10.00 loops=1)",
            "                    Filter: (a = 1)",
            "                    Rows Removed by Filter: 90",
        ]
    );
}

#[test]
fn analyzed_sorts_report_their_method() {
    let (mut session, mut engine) = setup("analyzed_sorts_report_their_method");
    let analyze = "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF";
    // A limit bounds the sort only past twice its rows.
    for (query, method) in [
        ("SELECT * FROM pn_t ORDER BY b", "quicksort"),
        (
            "SELECT * FROM pn_t ORDER BY b DESC LIMIT 3",
            "top-N heapsort",
        ),
        ("SELECT * FROM pn_t ORDER BY b LIMIT 50", "quicksort"),
        ("SELECT * FROM pn_t ORDER BY b LIMIT 49", "top-N heapsort"),
        (
            "SELECT * FROM pn_t ORDER BY b FETCH FIRST 3 ROWS WITH TIES",
            "quicksort",
        ),
        (
            "SELECT a, count(*) FROM pn_t GROUP BY a ORDER BY count(*) DESC, a LIMIT 2",
            "top-N heapsort",
        ),
        (
            "SELECT a FROM pn_t UNION SELECT a FROM pn_u ORDER BY 1 LIMIT 3",
            "top-N heapsort",
        ),
        (
            "SELECT generate_series(1, 10) g ORDER BY 1 DESC",
            "quicksort",
        ),
    ] {
        let lines = without_memory(plan(&mut session, &mut engine, analyze, query));
        assert!(
            lines
                .iter()
                .any(|line| line.trim_start() == format!("Sort Method: {method}  Memory: NkB")),
            "{query}: {lines:?}"
        );
    }
    // The bounded sort returns the rows a full sort would put first.
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT b FROM pn_t ORDER BY a DESC, b LIMIT 3 OFFSET 2",
            true
        )),
        ["29", "39", "49"]
    );
    let json = plan(
        &mut session,
        &mut engine,
        &format!("{analyze}, FORMAT JSON"),
        "SELECT * FROM pn_t WHERE a = 3 ORDER BY b",
    )
    .join("\n");
    assert!(json.contains("\"Sort Method\": \"quicksort\","), "{json}");
    assert!(json.contains("\"Sort Space Type\": \"Memory\""), "{json}");
}

#[test]
fn window_clauses_show_their_definitions_and_input_sorts() {
    let (mut session, mut engine) = setup("window_clauses_show_their_definitions_and_input_sorts");
    let costs = "COSTS OFF";
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a, sum(b) OVER () FROM pn_t"
        ),
        ["WindowAgg", "  Window: w1 AS ()", "  ->  Seq Scan on pn_t"]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a, sum(b) OVER (PARTITION BY a ORDER BY b NULLS FIRST) FROM pn_t ORDER BY a"
        ),
        [
            "WindowAgg",
            "  Window: w1 AS (PARTITION BY a ORDER BY b)",
            "  ->  Sort",
            "        Sort Key: a, b NULLS FIRST",
            "        ->  Seq Scan on pn_t",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a, sum(b) OVER (PARTITION BY a) FROM pn_t ORDER BY a, b"
        ),
        [
            "Incremental Sort",
            "  Sort Key: a, b",
            "  Presorted Key: a",
            "  ->  WindowAgg",
            "        Window: w1 AS (PARTITION BY a)",
            "        ->  Sort",
            "              Sort Key: a",
            "              ->  Seq Scan on pn_t",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a, row_number() OVER (ORDER BY b), rank() OVER (PARTITION BY a ORDER BY b) \
             FROM pn_t"
        ),
        [
            "WindowAgg",
            "  Window: w2 AS (ORDER BY b ROWS UNBOUNDED PRECEDING)",
            "  ->  Sort",
            "        Sort Key: b",
            "        ->  WindowAgg",
            "              Window: w1 AS (PARTITION BY a ORDER BY b ROWS UNBOUNDED PRECEDING)",
            "              ->  Sort",
            "                    Sort Key: a, b",
            "                    ->  Seq Scan on pn_t",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a, sum(b) OVER w, count(*) OVER (ORDER BY b ROWS BETWEEN 1 PRECEDING AND \
             CURRENT ROW) FROM pn_t WINDOW w AS (ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)"
        ),
        [
            "WindowAgg",
            "  Window: w AS (ORDER BY b ROWS BETWEEN '1'::bigint PRECEDING AND CURRENT ROW)",
            "  ->  Sort",
            "        Sort Key: b",
            "        ->  Seq Scan on pn_t",
        ]
    );
    assert_eq!(
        without_memory(plan(
            &mut session,
            &mut engine,
            "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF",
            "SELECT a, sum(b) OVER (PARTITION BY a) FROM pn_t ORDER BY b DESC LIMIT 4"
        )),
        [
            "Limit (actual rows=4.00 loops=1)",
            "  ->  Sort (actual rows=4.00 loops=1)",
            "        Sort Key: b DESC",
            "        Sort Method: top-N heapsort  Memory: NkB",
            "        ->  WindowAgg (actual rows=100.00 loops=1)",
            "              Window: w1 AS (PARTITION BY a)",
            "              Storage: Memory  Maximum Storage: NkB",
            "              ->  Sort (actual rows=100.00 loops=1)",
            "                    Sort Key: a",
            "                    Sort Method: quicksort  Memory: NkB",
            "                    ->  Seq Scan on pn_t (actual rows=100.00 loops=1)",
        ]
    );
}

#[test]
fn constant_false_conditions_keep_the_upper_nodes() {
    let (mut session, mut engine) = setup("constant_false_conditions_keep_the_upper_nodes");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT * FROM pn_t JOIN pn_u ON pn_t.b = pn_u.a WHERE false ORDER BY pn_t.b LIMIT 2"
        ),
        [
            "Limit",
            "  ->  Sort",
            "        Sort Key: pn_t.b",
            "        ->  Result",
            "              One-Time Filter: false",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF",
            "SELECT * FROM pn_t WHERE false FOR UPDATE"
        ),
        [
            "LockRows (actual rows=0.00 loops=1)",
            "  ->  Result (actual rows=0.00 loops=1)",
            "        One-Time Filter: false",
        ]
    );
}

#[test]
fn set_operation_sort_keys_name_the_first_branch_column() {
    let (mut session, mut engine) = setup("set_operation_sort_keys_name_the_first_branch_column");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT a AS x, b FROM pn_t tt UNION ALL SELECT a, a FROM pn_u ORDER BY 2 DESC, x"
        ),
        [
            "Sort",
            "  Sort Key: tt.b DESC, tt.a",
            "  ->  Append",
            "        ->  Seq Scan on pn_t tt",
            "        ->  Seq Scan on pn_u",
        ]
    );
}

#[test]
fn with_ties_without_order_by_points_at_with() {
    let (mut session, mut engine) = setup("with_ties_without_order_by_points_at_with");
    let query = "SELECT * FROM pn_t FETCH FIRST 2 ROWS WITH TIES";
    let bytes = session.execute(&mut engine, query, true);
    let position = (query.find("WITH").unwrap() + 1).to_string();
    let mut offset = 0;
    let mut fields = None;
    while offset < bytes.len() {
        let length = u32::from_be_bytes(bytes[offset + 1..offset + 5].try_into().unwrap()) as usize;
        if bytes[offset] == b'E' {
            let payload = &bytes[offset + 5..offset + 1 + length];
            let field = |key: u8| {
                payload
                    .split(|byte| *byte == 0)
                    .find(|value| value.first() == Some(&key))
                    .map(|value| String::from_utf8(value[1..].to_vec()).unwrap())
            };
            fields = Some((field(b'C'), field(b'M'), field(b'P')));
        }
        offset += 1 + length;
    }
    assert_eq!(
        fields,
        Some((
            Some("42601".to_owned()),
            Some("WITH TIES cannot be specified without ORDER BY clause".to_owned()),
            Some(position),
        ))
    );
}

#[test]
fn subqueries_run_as_numbered_init_plans_and_subplans() {
    let (mut session, mut engine) = setup("subqueries_run_as_numbered_init_plans_and_subplans");
    let costs = "COSTS OFF";
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT (SELECT count(*) FROM pn_u), a FROM pn_t \
             WHERE b > (SELECT count(*) FROM pn_u u2) ORDER BY b"
        ),
        [
            "Sort",
            "  Sort Key: pn_t.b",
            "  InitPlan 1",
            "    ->  Aggregate",
            "          ->  Seq Scan on pn_u",
            "  InitPlan 2",
            "    ->  Aggregate",
            "          ->  Seq Scan on pn_u u2",
            "  ->  Seq Scan on pn_t",
            "        Filter: (b > (InitPlan 2).col1)",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a FROM pn_t WHERE b = (SELECT max(b) FROM pn_t t2 \
             WHERE t2.a = pn_t.a + (SELECT count(*) FROM pn_u))"
        ),
        [
            "Seq Scan on pn_t",
            "  Filter: (b = (SubPlan 2))",
            "  SubPlan 2",
            "    ->  Aggregate",
            "          InitPlan 1",
            "            ->  Aggregate",
            "                  ->  Seq Scan on pn_u",
            "          ->  Seq Scan on pn_t t2",
            "                Filter: (a = (pn_t.a + (InitPlan 1).col1))",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_t WHERE a = 1 AND EXISTS (SELECT 1 FROM pn_u WHERE a > 5)"
        ),
        [
            "Result",
            "  One-Time Filter: (InitPlan 1).col1",
            "  InitPlan 1",
            "    ->  Seq Scan on pn_u",
            "          Filter: (a > 5)",
            "  ->  Seq Scan on pn_t",
            "        Filter: (a = 1)",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_t JOIN pn_u ON pn_t.b = pn_u.a \
             WHERE pn_t.b > (SELECT count(*) FROM pn_u)"
        )[2..5],
        [
            "  InitPlan 1",
            "    ->  Aggregate",
            "          ->  Seq Scan on pn_u pn_u_1",
        ]
    );
    // A new statement numbers its subplans afresh.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT a, (SELECT c FROM pn_u WHERE pn_u.a = pn_t.b) FROM pn_t"
        ),
        [
            "Seq Scan on pn_t",
            "  SubPlan 1",
            "    ->  Seq Scan on pn_u",
            "          Filter: (a = pn_t.b)",
        ]
    );
}

#[test]
fn explain_analyze_runs_plpgsql_calls_and_counts_their_rows() {
    let (mut session, mut engine) = setup("explain_analyze_runs_plpgsql_calls");
    session.success(
        &mut engine,
        "CREATE FUNCTION pn_f(x int) RETURNS int LANGUAGE plpgsql AS \
         $$ BEGIN RETURN x + 1; END $$",
        true,
    );
    let analyzed = "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF";
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            analyzed,
            "SELECT pn_f(a) FROM pn_t WHERE a < 3"
        ),
        [
            "Seq Scan on pn_t (actual rows=30.00 loops=1)",
            "  Filter: (a < 3)",
            "  Rows Removed by Filter: 70",
        ]
    );
    // The change loop qualifies each row once, across the attempts the
    // routine calls restart.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            analyzed,
            "DELETE FROM pn_u WHERE pn_f(a) > 18 RETURNING a"
        ),
        [
            "Delete on pn_u (actual rows=3.00 loops=1)",
            "  ->  Seq Scan on pn_u (actual rows=3.00 loops=1)",
            "        Filter: (pn_f(a) > 18)",
            "        Rows Removed by Filter: 17",
        ]
    );
}

#[test]
fn explain_simple_projection_keeps_visible_targets_and_sort_keys() {
    let (mut session, mut engine) = setup("explain_projection_display");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT repeat('x', 8192)"
        ),
        ["Result"]
    );
    let long_names = (1..=5)
        .map(|column| format!("{column} AS {}_{column}", "long_name".repeat(6)))
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            &format!("SELECT {long_names}")
        ),
        ["Result"]
    );
    let verbose = plan(&mut session, &mut engine, "VERBOSE, COSTS OFF", "SELECT 1");
    assert_eq!(verbose, ["Result", "  Output: 1"]);
    let sorted = plan(
        &mut session,
        &mut engine,
        "COSTS OFF",
        "SELECT g + 1 AS n FROM generate_series(1, 4) g ORDER BY n",
    );
    assert!(
        sorted
            .iter()
            .any(|line| line.trim_start() == "Sort Key: ((g + 1))"),
        "{sorted:?}"
    );
}

#[test]
fn explain_analyze_counts_a_wide_store_read_only_by_a_retained_cte() {
    let (mut session, mut engine) = setup("explain_analyze_retained_cte_storage");
    session.success(
        &mut engine,
        "CREATE FUNCTION pn_length(n int) RETURNS int LANGUAGE plpgsql AS \
         $$ BEGIN RETURN n; END $$",
        true,
    );
    let lines = plan(
        &mut session,
        &mut engine,
        "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF",
        "WITH wide AS MATERIALIZED (\
             SELECT repeat('x', 8192) || g::text AS payload FROM generate_series(1, 4) g\
         ), wrapped AS MATERIALIZED (SELECT pn_length(length(payload)) AS n FROM wide) \
         SELECT (SELECT n FROM wrapped LIMIT 1), (SELECT n FROM wrapped OFFSET 2 LIMIT 1)",
    );
    let stored = lines
        .windows(2)
        .find(|pair| pair[0].contains("CTE Scan on wide"))
        .and_then(|pair| {
            pair[1]
                .trim()
                .strip_prefix("Storage: Memory  Maximum Storage: ")
        })
        .and_then(|space| space.strip_suffix("kB"))
        .and_then(|kilobytes| kilobytes.parse::<usize>().ok());
    assert!(
        stored.is_some_and(|kilobytes| (33..=48).contains(&kilobytes)),
        "{lines:?}"
    );
}

#[test]
fn explain_analyze_counts_only_rows_pulled_by_quantified_comparisons() {
    let (mut session, mut engine) = setup("explain_analyze_quantified_comparisons");
    let analyzed = "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF";
    let first = "CASE WHEN pn_t.b = 1 THEN pn_t.b ELSE 1 / (pn_t.b - pn_t.b) END";
    session.success(
        &mut engine,
        "CREATE SEQUENCE pn_calls; SET enable_hashjoin = off; SET enable_mergejoin = off",
        true,
    );
    let check = |session: &mut ConfiguredTransactionSession, engine: &mut Engine, query: &str| {
        plan(
            session,
            engine,
            analyzed,
            &format!("SELECT 0 < ANY ({query})"),
        )
    };
    for (query, measured) in [
        (
            format!("SELECT {first} FROM pn_t"),
            &[
                "Materialize (actual rows=1.00 loops=1)",
                "Seq Scan on pn_t (actual rows=1.00 loops=1)",
            ][..],
        ),
        (
            format!("SELECT {first} FROM pn_t CROSS JOIN pn_u WHERE pn_u.a = 1"),
            &[
                "Nested Loop (actual rows=1.00 loops=1)",
                "Seq Scan on pn_t (actual rows=1.00 loops=1)",
                "Seq Scan on pn_u (actual rows=1.00 loops=1)",
            ],
        ),
        (
            "SELECT CASE WHEN b <= 2 THEN b + nextval('pn_calls') * 0 \
                         ELSE 1 / (b - b) END FROM pn_t ORDER BY b OFFSET 1"
                .into(),
            &[
                "Limit (actual rows=1.00 loops=1)",
                "Result (actual rows=2.00 loops=1)",
                "Sort (actual rows=2.00 loops=1)",
                "Sort Method: quicksort  Memory:",
                "Seq Scan on pn_t (actual rows=100.00 loops=1)",
            ],
        ),
        (
            "SELECT b FROM pn_t WHERE b = 1 UNION ALL SELECT 1 / (a - a) FROM pn_u".into(),
            &[
                "Append (actual rows=1.00 loops=1)",
                "Seq Scan on pn_t (actual rows=1.00 loops=1)",
                "Seq Scan on pn_u (never executed)",
            ],
        ),
    ] {
        let lines = check(&mut session, &mut engine, &query);
        for &expected in measured {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "missing {expected} in {lines:?}"
            );
        }
    }
}

#[test]
fn explain_plans_the_folded_statement() {
    let (mut session, mut engine) = setup("explain_plans_the_folded_statement");
    let costs = "COSTS OFF";
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_u WHERE a > 1 + 1 AND c <> upper('x') AND 1 = 1"
        ),
        [
            "Seq Scan on pn_u",
            "  Filter: ((a > 2) AND (c <> 'X'::text))"
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_u WHERE a IN (1, 1 + 1)"
        ),
        [
            "Seq Scan on pn_u",
            "  Filter: (a = ANY ('{1,2}'::integer[]))"
        ]
    );
    for statement in [
        "UPDATE pn_u SET c = 'y' WHERE 1 = 2",
        "DELETE FROM pn_u WHERE a = NULL",
    ] {
        let plan = plan(&mut session, &mut engine, costs, statement);
        assert_eq!(
            plan[1..],
            ["  ->  Result", "        One-Time Filter: false"],
            "{statement}"
        );
    }
}

#[test]
fn offset_zero_subqueries_keep_their_boundary_without_a_limit() {
    let (mut session, mut engine) = setup("offset_zero_subqueries");
    let costs = "COSTS OFF";
    // `limit_needed`: OFFSET 0 and LIMIT NULL leave no `Limit`.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_u OFFSET 0"
        ),
        ["Seq Scan on pn_u"]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM pn_u LIMIT NULL"
        ),
        ["Seq Scan on pn_u"]
    );
    // The subquery is not pulled up, and its trivial `Subquery Scan` is
    // removed, so the join's condition reads the subquery's own columns.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM (SELECT * FROM pn_u OFFSET 0) x, \
             (SELECT * FROM pn_u v OFFSET 0) y WHERE x.a < y.a"
        ),
        [
            "Nested Loop",
            "  Join Filter: (pn_u.a < v.a)",
            "  ->  Seq Scan on pn_u",
            "  ->  Materialize",
            "        ->  Seq Scan on pn_u v"
        ]
    );
    // A condition the subquery cannot take stays on its scan.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM (SELECT * FROM pn_u OFFSET 0) x WHERE x.a > 3"
        ),
        [
            "Subquery Scan on x",
            "  Filter: (x.a > 3)",
            "  ->  Seq Scan on pn_u"
        ]
    );
    let rows = data_rows(&session.success(
        &mut engine,
        "SELECT count(*) FROM (SELECT * FROM pn_u OFFSET 0) x, \
         (SELECT * FROM pn_u OFFSET 0) y WHERE x.a < y.a",
        true,
    ));
    assert_eq!(rows, ["190"]);
}

#[test]
fn with_queries_run_once_are_cte_init_plans() {
    let (mut session, mut engine) = setup("with_queries_run_once_are_cte_init_plans");
    let costs = "COSTS OFF";
    // Read once by default: inlined into the query.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "WITH c AS (SELECT * FROM pn_u) SELECT * FROM c"
        ),
        ["Seq Scan on pn_u"]
    );
    // Read twice: planned once, read by CTE Scans without a Materialize.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "WITH c AS (SELECT * FROM pn_u) SELECT * FROM c x, c y WHERE x.a < y.a"
        ),
        [
            "Nested Loop",
            "  Join Filter: (x.a < y.a)",
            "  CTE c",
            "    ->  Seq Scan on pn_u",
            "  ->  CTE Scan on c x",
            "  ->  CTE Scan on c y"
        ]
    );
    // NOT MATERIALIZED inlines both reads, the second renamed uniquely.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "WITH c AS NOT MATERIALIZED (SELECT * FROM pn_u) \
             SELECT * FROM c x, c y WHERE x.a < y.a"
        ),
        [
            "Nested Loop",
            "  Join Filter: (pn_u.a < pn_u_1.a)",
            "  ->  Seq Scan on pn_u",
            "  ->  Materialize",
            "        ->  Seq Scan on pn_u pn_u_1"
        ]
    );
    // The CTE takes the first subplan number.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "WITH c AS MATERIALIZED (SELECT * FROM pn_u) SELECT * FROM c WHERE a > (SELECT 1)"
        ),
        [
            "CTE Scan on c",
            "  Filter: (a > (InitPlan 2).col1)",
            "  CTE c",
            "    ->  Seq Scan on pn_u",
            "  InitPlan 2",
            "    ->  Result"
        ]
    );
    let analyzed = without_memory(plan(
        &mut session,
        &mut engine,
        "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) \
         SELECT * FROM r",
    ));
    let analyzed: Vec<_> = analyzed
        .into_iter()
        .filter(|line| !line.trim_start().starts_with("Storage:"))
        .collect();
    assert_eq!(
        analyzed,
        [
            "CTE Scan on r (actual rows=5.00 loops=1)",
            "  CTE r",
            "    ->  Recursive Union (actual rows=5.00 loops=1)",
            "          ->  Result (actual rows=1.00 loops=1)",
            "          ->  WorkTable Scan on r r_1 (actual rows=0.80 loops=5)",
            "                Filter: (n < 5)",
            "                Rows Removed by Filter: 0"
        ]
    );
}

#[test]
fn verbose_prints_each_nodes_target_list() {
    let (mut session, mut engine) = setup("verbose_prints_each_nodes_target_list");
    let verbose = "VERBOSE, COSTS OFF";
    // A scan under an aggregate returns its physical columns; an upper node
    // prints an expression its input computed in parentheses.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            verbose,
            "SELECT a, count(*) FROM pn_t GROUP BY a ORDER BY 2"
        ),
        [
            "Sort",
            "  Output: a, (count(*))",
            "  Sort Key: (count(*))",
            "  ->  HashAggregate",
            "        Output: a, count(*)",
            "        Group Key: pn_t.a",
            "        ->  Seq Scan on public.pn_t",
            "              Output: a, b",
        ]
    );
    // A sort's input computes the select list and its resjunk keys.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            verbose,
            "SELECT a + 1 FROM pn_t ORDER BY b"
        ),
        [
            "Sort",
            "  Output: ((a + 1)), b",
            "  Sort Key: pn_t.b",
            "  ->  Seq Scan on public.pn_t",
            "        Output: (a + 1), b",
        ]
    );
    // Locked rows carry their identities; a function scan prints its call.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            verbose,
            "SELECT b FROM pn_t LIMIT 2 FOR UPDATE"
        ),
        [
            "Limit",
            "  Output: b, ctid",
            "  ->  LockRows",
            "        Output: b, ctid",
            "        ->  Seq Scan on public.pn_t",
            "              Output: b, ctid",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            verbose,
            "SELECT g + 1 FROM generate_series(1, 3) g"
        ),
        [
            "Function Scan on pg_catalog.generate_series g",
            "  Output: (g + 1)",
            "  Function Call: generate_series(1, 3)",
        ]
    );
    // A DELETE's scan returns the row identity; RETURNING is the write's.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            verbose,
            "DELETE FROM pn_u WHERE a = 3 RETURNING c"
        ),
        [
            "Delete on public.pn_u",
            "  Output: c",
            "  ->  Seq Scan on public.pn_u",
            "        Output: ctid",
            "        Filter: (pn_u.a = 3)",
        ]
    );
}

#[test]
fn nested_with_queries_follow_the_run_once_rule() {
    let (mut session, mut engine) = setup("nested_with_queries_follow_the_run_once_rule");
    let costs = "COSTS OFF";
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM (WITH c AS MATERIALIZED (SELECT * FROM pn_t) SELECT * FROM c) s"
        ),
        ["CTE Scan on c", "  CTE c", "    ->  Seq Scan on pn_t"]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT * FROM (WITH c AS (SELECT * FROM pn_t) SELECT * FROM c) s"
        ),
        ["Seq Scan on pn_t"]
    );
    // A subquery reading only its own WITH query is uncorrelated.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT (WITH c AS MATERIALIZED (SELECT max(a) m FROM pn_t) SELECT m FROM c) \
             FROM pn_u LIMIT 1"
        ),
        [
            "Limit",
            "  InitPlan 2",
            "    ->  CTE Scan on c",
            "          CTE c",
            "            ->  Aggregate",
            "                  ->  Seq Scan on pn_t",
            "  ->  Seq Scan on pn_u",
        ]
    );
    // A subquery's list reads the query level around it.
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            costs,
            "SELECT (SELECT pn_u.a + count(*) FROM pn_t) FROM pn_u"
        ),
        [
            "Seq Scan on pn_u",
            "  SubPlan 1",
            "    ->  Aggregate",
            "          ->  Seq Scan on pn_t",
        ]
    );
}

#[test]
fn renamed_relations_print_their_new_names_in_conditions() {
    let (mut session, mut engine) = setup("renamed_relations_print_their_new_names_in_conditions");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "VERBOSE, COSTS OFF",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) \
             SELECT * FROM r"
        ),
        [
            "CTE Scan on r",
            "  Output: r.n",
            "  CTE r",
            "    ->  Recursive Union",
            "          ->  Result",
            "                Output: 1",
            "          ->  WorkTable Scan on r r_1",
            "                Output: (r_1.n + 1)",
            "                Filter: (r_1.n < 5)",
        ]
    );
}

#[test]
fn lateral_items_plan_with_their_outer_columns() {
    let (mut session, mut engine) = setup("lateral_items_plan_with_their_outer_columns");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT * FROM pn_u, LATERAL (SELECT pn_u.a + 1 AS z OFFSET 0) s"
        ),
        ["Nested Loop", "  ->  Seq Scan on pn_u", "  ->  Result"]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT * FROM pn_u, LATERAL (SELECT * FROM (SELECT b FROM pn_t \
             WHERE pn_t.a = pn_u.a) d OFFSET 0) s"
        ),
        [
            "Nested Loop",
            "  ->  Seq Scan on pn_u",
            "  ->  Seq Scan on pn_t",
            "        Filter: (a = pn_u.a)",
        ]
    );
}

#[test]
fn explain_execute_shows_custom_and_generic_plans() {
    let (mut session, mut engine) = setup("explain_execute_shows_custom_and_generic_plans");
    session.success(
        &mut engine,
        "PREPARE pn_q(int, text) AS SELECT b FROM pn_t WHERE b > $1 AND $2 = 'x'",
        true,
    );
    let mut explain = |sql: &str| {
        data_rows(&session.success(&mut engine, &format!("EXPLAIN (COSTS OFF) {sql}"), true))
    };
    assert_eq!(
        explain("EXECUTE pn_q(98, 'x')"),
        ["Seq Scan on pn_t", "  Filter: (b > 98)"]
    );
    assert_eq!(
        explain("EXECUTE pn_q(98, 'y')"),
        ["Result", "  One-Time Filter: false"]
    );
    session.success(
        &mut engine,
        "SET plan_cache_mode = force_generic_plan",
        true,
    );
    let mut explain = |sql: &str| {
        data_rows(&session.success(&mut engine, &format!("EXPLAIN (COSTS OFF) {sql}"), true))
    };
    assert_eq!(
        explain("EXECUTE pn_q(98, 'x')"),
        [
            "Result",
            "  One-Time Filter: ($2 = 'x'::text)",
            "  ->  Seq Scan on pn_t",
            "        Filter: (b > $1)",
        ]
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT generic_plans, custom_plans FROM pg_prepared_statements",
            true
        )),
        ["1|2"]
    );
}

#[test]
fn writing_with_queries_are_init_plans_of_any_main_statement() {
    let (mut session, mut engine) =
        setup("writing_with_queries_are_init_plans_of_any_main_statement");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "WITH w AS (DELETE FROM pn_t RETURNING *) INSERT INTO pn_t SELECT * FROM w"
        ),
        [
            "Insert on pn_t",
            "  CTE w",
            "    ->  Delete on pn_t pn_t_1",
            "          ->  Seq Scan on pn_t pn_t_1",
            "  ->  CTE Scan on w",
        ]
    );
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "VERBOSE, COSTS OFF",
            "WITH w AS (UPDATE pn_t SET b = 3 RETURNING a) SELECT * FROM w"
        ),
        [
            "CTE Scan on w",
            "  Output: w.a",
            "  CTE w",
            "    ->  Update on public.pn_t",
            "          Output: pn_t.a",
            "          ->  Seq Scan on public.pn_t",
            "                Output: 3, pn_t.ctid",
        ]
    );
}

#[test]
fn in_subqueries_with_inlined_with_queries_pull_up() {
    let (mut session, mut engine) = setup("in_subqueries_with_inlined_with_queries_pull_up");
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT b FROM pn_t WHERE b IN (WITH c AS (SELECT a FROM pn_u) SELECT a FROM c)"
        ),
        [
            "Hash Semi Join",
            "  Hash Cond: (pn_t.b = pn_u.a)",
            "  ->  Seq Scan on pn_t",
            "  ->  Hash",
            "        ->  Seq Scan on pn_u",
        ]
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT b FROM pn_t WHERE b IN \
             (WITH c AS (SELECT a FROM pn_u WHERE a > 15) SELECT a FROM c) ORDER BY b",
            true
        )),
        ["16", "17", "18", "19", "20"]
    );
}

#[test]
fn explain_prints_the_scan_pos3ql_runs_where_postgresql_may_run_it_in_parallel() {
    let (mut session, mut engine) = setup("parallel-candidates");
    assert_eq!(
        plan(&mut session, &mut engine, "COSTS OFF", "SELECT * FROM pn_t"),
        ["Seq Scan on pn_t"]
    );
    // PostgreSQL may plan a `Gather` here; pos3ql scans without workers.
    session.success(&mut engine, "SET min_parallel_table_scan_size = 0", true);
    assert_eq!(
        plan(&mut session, &mut engine, "COSTS OFF", "SELECT * FROM pn_t"),
        ["Seq Scan on pn_t"]
    );
}

#[test]
fn explain_prints_the_join_pos3ql_runs_where_postgresql_plans_another() {
    let (mut session, mut engine) = setup("unsearched-joins");
    session.success(
        &mut engine,
        "CREATE TABLE pn_k (id int PRIMARY KEY, k int, v text); \
         INSERT INTO pn_k SELECT g, g % 50, 'v' || g FROM generate_series(1, 1000) g; \
         CREATE TABLE pn_p (id int PRIMARY KEY, k int); \
         INSERT INTO pn_p SELECT g, g % 30 FROM generate_series(1, 600) g; \
         ANALYZE pn_k; ANALYZE pn_p",
        true,
    );
    // PostgreSQL 18 scans `pn_k` once (`remove_useless_self_joins`).
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT a.v, b.k FROM pn_k a JOIN pn_k b ON a.id = b.id WHERE b.k = 3"
        ),
        ["Seq Scan on pn_k b", "  Filter: (k = 3)"]
    );
    // A subquery reading one scan keeps both: pos3ql joins them.
    let self_join = plan(
        &mut session,
        &mut engine,
        "COSTS OFF",
        "SELECT a.v, (SELECT a.k) FROM pn_k a JOIN pn_k b ON a.id = b.id WHERE b.k = 3",
    );
    assert!(
        self_join
            .iter()
            .any(|line| line.contains("Seq Scan on pn_k a")),
        "{self_join:?}"
    );
    // Without the removal the join search plans it.
    session.success(&mut engine, "SET enable_self_join_elimination = off", true);
    assert_eq!(
        plan(
            &mut session,
            &mut engine,
            "COSTS OFF",
            "SELECT a.v, b.k FROM pn_k a JOIN pn_k b ON a.id = b.id WHERE b.k = 3"
        ),
        [
            "Hash Join",
            "  Hash Cond: (a.id = b.id)",
            "  ->  Seq Scan on pn_k a",
            "  ->  Hash",
            "        ->  Seq Scan on pn_k b",
            "              Filter: (k = 3)",
        ]
    );
    // PostgreSQL hashes `pn_p`; pos3ql's write join loops over its key.
    let write = plan(
        &mut session,
        &mut engine,
        "COSTS OFF",
        "UPDATE pn_k SET v = 'x' FROM pn_p WHERE pn_k.id = pn_p.id AND pn_p.k = 3",
    );
    assert_eq!(
        write.first().map(String::as_str),
        Some("Update on pn_k"),
        "{write:?}"
    );
}
