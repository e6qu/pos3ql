//! postgres_fdw's remote command text, cursor scans, batches and connection
//! cache, against a scripted PostgreSQL server that records each command.

use super::*;
use crate::sql::foreign::test_server::{Log, scripted_server};

fn commands(log: &Log) -> Vec<Vec<String>> {
    log.lock().unwrap().clone()
}

#[test]
fn postgres_fdw_caches_connections_and_spells_its_remote_commands() {
    let (port, log) = scripted_server();
    let (mut engine, mut budget) = test_engine();
    let setup = run_with(
        &mut engine,
        &mut budget,
        &format!(
            "CREATE EXTENSION postgres_fdw; \
             CREATE SERVER scripted FOREIGN DATA WRAPPER postgres_fdw \
               OPTIONS (host '127.0.0.1', port '{port}', dbname 'remote', \
                        sslmode 'disable', fetch_size '2'); \
             CREATE USER MAPPING FOR CURRENT_USER SERVER scripted OPTIONS (user 'remote'); \
             CREATE FOREIGN TABLE ft (id integer) SERVER scripted \
               OPTIONS (schema_name 'public', table_name 'ft', batch_size '2')"
        ),
    );
    assert!(
        !message_types(&setup).contains(&b'E'),
        "{}",
        String::from_utf8_lossy(&setup)
    );
    // A condition kept local leaves the aggregates here, over the rows.
    let scanned = run_with(
        &mut engine,
        &mut budget,
        "SELECT sum(id) FROM ft WHERE random() < 2",
    );
    assert_eq!(data_rows(&scanned), ["10"]);
    let scanned = run_with(
        &mut engine,
        &mut budget,
        "SELECT count(*) FROM ft WHERE random() < 2",
    );
    assert_eq!(data_rows(&scanned), ["5"]);
    let inserted = run_with(
        &mut engine,
        &mut budget,
        "INSERT INTO ft VALUES (1), (2), (3)",
    );
    assert!(
        String::from_utf8_lossy(&inserted).contains("INSERT 0 3"),
        "{}",
        String::from_utf8_lossy(&inserted)
    );
    let cached = run_with(
        &mut engine,
        &mut budget,
        "SELECT server_name, user_name, valid, used_in_xact, remote_backend_pid \
         FROM postgres_fdw_get_connections()",
    );
    assert_eq!(data_rows(&cached), ["scripted|postgres|t|f|4242"]);
    let configure = [
        "SET search_path = pg_catalog",
        "SET timezone = 'UTC'",
        "SET datestyle = ISO",
        "SET intervalstyle = postgres",
        "SET extra_float_digits = 3",
    ];
    let scan = |cursor: u32| {
        [
            format!("DECLARE c{cursor} CURSOR FOR\nSELECT id FROM public.ft"),
            format!("FETCH 2 FROM c{cursor}"),
            format!("FETCH 2 FROM c{cursor}"),
            format!("FETCH 2 FROM c{cursor}"),
            format!("CLOSE c{cursor}"),
        ]
    };
    let mut expected: Vec<String> = configure.iter().map(|text| text.to_string()).collect();
    for query in ["SELECT id FROM public.ft", "SELECT NULL FROM public.ft"] {
        expected.push("START TRANSACTION ISOLATION LEVEL REPEATABLE READ".into());
        expected.extend(scan(1).map(|command| command.replace("SELECT id FROM public.ft", query)));
        expected.push("COMMIT TRANSACTION".into());
    }
    expected.push("START TRANSACTION ISOLATION LEVEL REPEATABLE READ".into());
    expected.push("INSERT INTO public.ft(id) VALUES ($1), ($2)".into());
    expected.push("INSERT INTO public.ft(id) VALUES ($1)".into());
    expected.push("COMMIT TRANSACTION".into());
    assert_eq!(commands(&log), [expected]);

    // A server change closes the idle connection; the next use reopens it.
    let altered = run_with(
        &mut engine,
        &mut budget,
        "ALTER SERVER scripted OPTIONS (ADD keep_connections 'off'); \
         SELECT server_name FROM postgres_fdw_get_connections()",
    );
    assert!(data_rows(&altered).is_empty());
    let returning = run_with(
        &mut engine,
        &mut budget,
        "INSERT INTO ft VALUES (7) RETURNING id",
    );
    assert_eq!(data_rows(&returning), ["7"]);
    let after = commands(&log);
    assert_eq!(after.len(), 2);
    assert_eq!(
        after[1][configure.len() + 1],
        "INSERT INTO public.ft(id) VALUES ($1) RETURNING id"
    );
    let closed = run_with(
        &mut engine,
        &mut budget,
        "SELECT count(*) FROM postgres_fdw_get_connections()",
    );
    assert_eq!(data_rows(&closed), ["0"]);
}

#[test]
fn foreign_tables_refuse_merge_and_transition_tables() {
    let (mut engine, mut budget) = test_engine();
    let setup = run_with(
        &mut engine,
        &mut budget,
        "CREATE FOREIGN DATA WRAPPER refusing; \
         CREATE SERVER refusing_server FOREIGN DATA WRAPPER refusing; \
         CREATE FOREIGN TABLE refused (id integer) SERVER refusing_server; \
         CREATE FUNCTION refused_audit() RETURNS trigger LANGUAGE plpgsql \
           AS $$ BEGIN RETURN NULL; END $$",
    );
    assert!(!message_types(&setup).contains(&b'E'));
    for (statement, expected) in [
        (
            "MERGE INTO refused USING (VALUES (1)) v(x) ON id = x WHEN MATCHED THEN DELETE",
            "cannot execute MERGE on relation \"refused\"",
        ),
        (
            "CREATE TRIGGER refused_audit AFTER INSERT ON refused REFERENCING NEW TABLE AS n \
             FOR EACH STATEMENT EXECUTE FUNCTION refused_audit()",
            "Triggers on foreign tables cannot have transition tables.",
        ),
        (
            "ALTER SERVER refusing_server OPTIONS (ADD a '1', ADD a '2')",
            "option \"a\" provided more than once",
        ),
    ] {
        let output = run_with(&mut engine, &mut budget, statement);
        let rendered = String::from_utf8_lossy(&output);
        assert!(rendered.contains(expected), "{statement}: {rendered}");
    }
}

/// The scripted server and an engine with a foreign table `ft (id integer)`
/// on it.
fn scripted_table() -> (Log, Engine, Budget) {
    let (port, log) = scripted_server();
    let (mut engine, mut budget) = test_engine();
    let setup = run_with(
        &mut engine,
        &mut budget,
        &format!(
            "CREATE EXTENSION postgres_fdw; \
             CREATE SERVER scripted FOREIGN DATA WRAPPER postgres_fdw \
               OPTIONS (host '127.0.0.1', port '{port}', dbname 'remote', sslmode 'disable'); \
             CREATE USER MAPPING FOR CURRENT_USER SERVER scripted OPTIONS (user 'remote'); \
             CREATE FOREIGN TABLE ft (id integer, note text) SERVER scripted \
               OPTIONS (schema_name 'public', table_name 'ft')"
        ),
    );
    assert!(
        !message_types(&setup).contains(&b'E'),
        "{}",
        String::from_utf8_lossy(&setup)
    );
    (log, engine, budget)
}

/// The statements after the session setup and transaction start.
fn remote_statements(log: &Log) -> Vec<String> {
    commands(log)
        .concat()
        .into_iter()
        .filter(|command| {
            !command.starts_with("SET ")
                && !command.starts_with("START TRANSACTION")
                && !command.starts_with("FETCH ")
                && !command.starts_with("CLOSE ")
                && command != "COMMIT TRANSACTION"
        })
        .collect()
}

#[test]
fn postgres_fdw_pushes_conditions_order_and_limit_and_modifies_directly() {
    let (log, mut engine, mut budget) = scripted_table();
    // Shipped conditions, order and limit are the server's work: the
    // scripted server applies none of them, so every row it sends arrives.
    let pushed = run_with(
        &mut engine,
        &mut budget,
        "SELECT id FROM ft WHERE id > 2 AND note <> 'x' ORDER BY id DESC LIMIT 2 OFFSET 1",
    );
    assert_eq!(data_rows(&pushed), ["0", "1", "2", "3", "4"]);
    // A volatile condition stays local and keeps the limit here.
    let local = run_with(
        &mut engine,
        &mut budget,
        "SELECT id FROM ft WHERE random() < 2 AND id = 3 LIMIT 2",
    );
    assert_eq!(data_rows(&local), ["0", "1"]);
    let updated = run_with(
        &mut engine,
        &mut budget,
        "UPDATE ft SET id = id + 1 WHERE id = 3",
    );
    assert!(String::from_utf8_lossy(&updated).contains("UPDATE 2"));
    let deleted = run_with(
        &mut engine,
        &mut budget,
        "DELETE FROM ft WHERE note IS NULL",
    );
    assert!(String::from_utf8_lossy(&deleted).contains("DELETE 3"));
    let by_row = run_with(
        &mut engine,
        &mut budget,
        "DELETE FROM ft WHERE id = 4 AND random() < 2",
    );
    assert!(
        String::from_utf8_lossy(&by_row).contains("DELETE 5"),
        "{}",
        String::from_utf8_lossy(&by_row)
    );
    let mut expected = vec![
        "DECLARE c1 CURSOR FOR\nSELECT id FROM public.ft WHERE ((id > 2)) AND ((note <> 'x')) \
         ORDER BY id DESC NULLS FIRST LIMIT 2::bigint OFFSET 1::bigint"
            .to_string(),
        "DECLARE c1 CURSOR FOR\nSELECT id FROM public.ft WHERE ((id = 3))".to_string(),
        "UPDATE public.ft SET id = (id + 1) WHERE ((id = 3))".to_string(),
        "DELETE FROM public.ft WHERE ((note IS NULL))".to_string(),
        "DECLARE c1 CURSOR FOR\nSELECT ctid FROM public.ft WHERE ((id = 4)) FOR UPDATE".to_string(),
    ];
    expected.extend((0..5).map(|_| "DELETE FROM public.ft WHERE ctid = $1".to_string()));
    assert_eq!(remote_statements(&log), expected);
}

#[test]
fn direct_modify_ships_returning_columns_and_projects_the_returned_rows() {
    let (log, mut engine, mut budget) = scripted_table();
    let updated = run_with(
        &mut engine,
        &mut budget,
        "UPDATE ft SET note = 'y' WHERE id > 3 RETURNING id * 10, 'k'",
    );
    assert_eq!(data_rows(&updated), ["40|k", "50|k"]);
    assert!(String::from_utf8_lossy(&updated).contains("UPDATE 2"));
    // No column read: the tag's rows each project the list once.
    let counted = run_with(
        &mut engine,
        &mut budget,
        "DELETE FROM ft WHERE id = 9 RETURNING 7",
    );
    assert_eq!(data_rows(&counted), ["7", "7", "7"]);
    // A data-modifying WITH query captures the returned rows.
    let captured = run_with(
        &mut engine,
        &mut budget,
        "WITH w AS (UPDATE ft SET note = 'z' WHERE id > 3 RETURNING id) SELECT sum(id) FROM w",
    );
    assert_eq!(data_rows(&captured), ["9"]);
    assert_eq!(
        remote_statements(&log),
        [
            "UPDATE public.ft SET note = 'y'::text WHERE ((id > 3)) RETURNING id",
            "DELETE FROM public.ft WHERE ((id = 9))",
            "UPDATE public.ft SET note = 'z'::text WHERE ((id > 3)) RETURNING id",
        ]
    );
}

#[test]
fn grouped_queries_ship_their_aggregates() {
    let (log, mut engine, mut budget) = scripted_table();
    let grouped = run_with(
        &mut engine,
        &mut budget,
        "SELECT count(*) AS n FROM ft WHERE id > 1 HAVING count(*) > 1 LIMIT 3",
    );
    assert_eq!(
        data_rows(&grouped),
        ["42"],
        "{}",
        String::from_utf8_lossy(&grouped)
    );
    assert_eq!(
        remote_statements(&log),
        [
            "DECLARE c1 CURSOR FOR\nSELECT count(*) FROM public.ft WHERE ((id > 1)) \
          HAVING ((count(*) > 1))"
        ]
    );
    // A window's and DISTINCT's order, and expression keys, ship.
    for query in [
        "SELECT id, row_number() OVER (ORDER BY id DESC) FROM ft",
        "SELECT DISTINCT id FROM ft",
        "SELECT id FROM ft ORDER BY id % 3 DESC",
    ] {
        let rows = run_with(&mut engine, &mut budget, query);
        assert!(
            !message_types(&rows).contains(&b'E'),
            "{query}: {}",
            String::from_utf8_lossy(&rows)
        );
    }
    let statements = remote_statements(&log);
    assert_eq!(
        statements[1..],
        [
            "DECLARE c1 CURSOR FOR\nSELECT id FROM public.ft ORDER BY id DESC NULLS FIRST",
            "DECLARE c1 CURSOR FOR\nSELECT id FROM public.ft ORDER BY id ASC NULLS LAST",
            "DECLARE c1 CURSOR FOR\nSELECT id FROM public.ft ORDER BY (id % 3) DESC NULLS FIRST",
        ]
    );
    let plan = run_with(
        &mut engine,
        &mut budget,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT count(*) FROM ft LIMIT 1",
    );
    assert_eq!(
        data_rows(&plan),
        [
            "Limit",
            "  Output: (count(*))",
            "  ->  Foreign Scan",
            "        Output: (count(*))",
            "        Relations: Aggregate on (public.ft)",
            "        Remote SQL: SELECT count(*) FROM public.ft",
        ]
    );
}

#[test]
fn explain_verbose_shows_postgres_fdw_remote_sql() {
    let (_log, mut engine, mut budget) = scripted_table();
    let plan = |engine: &mut Engine, budget: &mut Budget, sql: &str| {
        data_rows(&run_with(
            engine,
            budget,
            &format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"),
        ))
    };
    assert_eq!(
        plan(
            &mut engine,
            &mut budget,
            "SELECT note FROM ft WHERE id < 3 AND random() > 0.5"
        ),
        [
            "Foreign Scan on public.ft",
            "  Output: note",
            "  Filter: (random() > '0.5'::double precision)",
            "  Remote SQL: SELECT note FROM public.ft WHERE ((id < 3))",
        ]
    );
    assert_eq!(
        plan(
            &mut engine,
            &mut budget,
            "SELECT id FROM ft ORDER BY note LIMIT 3"
        ),
        [
            "Foreign Scan on public.ft",
            "  Output: id, note",
            "  Remote SQL: SELECT id, note FROM public.ft ORDER BY note ASC NULLS LAST LIMIT 3::bigint",
        ]
    );
    assert_eq!(
        plan(
            &mut engine,
            &mut budget,
            "UPDATE ft SET note = 'y' WHERE id = 1"
        ),
        [
            "Update on public.ft",
            "  ->  Foreign Update on public.ft",
            "        Remote SQL: UPDATE public.ft SET note = 'y'::text WHERE ((id = 1))",
        ]
    );
    // A direct command ships the columns its RETURNING list reads.
    assert_eq!(
        plan(
            &mut engine,
            &mut budget,
            "DELETE FROM ft WHERE id = 1 RETURNING note, upper(note), tableoid::regclass"
        ),
        [
            "Delete on public.ft",
            "  Output: note, upper(note), (tableoid)::regclass",
            "  ->  Foreign Delete on public.ft",
            "        Remote SQL: DELETE FROM public.ft WHERE ((id = 1)) RETURNING note",
        ]
    );
    // RETURNING of the old or new image changes the rows one at a time.
    assert_eq!(
        plan(
            &mut engine,
            &mut budget,
            "UPDATE ft SET id = 2 WHERE id = 1 RETURNING old.id, new.id, 1"
        ),
        [
            "Update on public.ft",
            "  Output: old.id, new.id, 1",
            "  Remote SQL: UPDATE public.ft SET id = $2 WHERE ctid = $1 RETURNING id",
            "  ->  Foreign Scan on public.ft",
            "        Output: 2, ctid, ft.*",
            "        Remote SQL: SELECT id, note, ctid FROM public.ft WHERE ((id = 1)) FOR UPDATE",
        ]
    );
    assert_eq!(
        plan(
            &mut engine,
            &mut budget,
            "DELETE FROM ft WHERE id = 1 AND random() < 2 RETURNING note"
        ),
        [
            "Delete on public.ft",
            "  Output: note",
            "  Remote SQL: DELETE FROM public.ft WHERE ctid = $1 RETURNING note",
            "  ->  Foreign Scan on public.ft",
            "        Output: ctid",
            "        Filter: (random() < '2'::double precision)",
            "        Remote SQL: SELECT ctid FROM public.ft WHERE ((id = 1)) FOR UPDATE",
        ]
    );
    assert_eq!(
        plan(&mut engine, &mut budget, "INSERT INTO ft VALUES (1, 'a')"),
        [
            "Insert on public.ft",
            "  Remote SQL: INSERT INTO public.ft(id, note) VALUES ($1, $2)",
            "  Batch Size: 1",
            "  ->  Result",
            "        Output: 1, 'a'::text",
        ]
    );
}

#[test]
fn foreign_scans_fetch_batches_as_the_plan_reads_them() {
    let (log, mut engine, mut budget) = scripted_table();
    let setup = run_with(
        &mut engine,
        &mut budget,
        "ALTER FOREIGN TABLE ft OPTIONS (ADD fetch_size '2')",
    );
    assert!(!message_types(&setup).contains(&b'E'));
    // A limit kept local reads one batch, then closes the cursor.
    let limited = run_with(
        &mut engine,
        &mut budget,
        "SELECT id FROM ft WHERE pg_typeof(id) IS NOT NULL LIMIT 1",
    );
    assert_eq!(data_rows(&limited), ["0"]);
    // A window's second pass reads the fetched rows again.
    let windowed = run_with(
        &mut engine,
        &mut budget,
        "SELECT id, count(*) OVER () FROM ft WHERE pg_typeof(id) IS NOT NULL ORDER BY id LIMIT 1",
    );
    assert_eq!(data_rows(&windowed), ["0|5"]);
    let fetches: Vec<String> = commands(&log)
        .concat()
        .into_iter()
        .filter(|command| {
            command.starts_with("DECLARE")
                || command.starts_with("FETCH")
                || command.starts_with("CLOSE")
        })
        .map(|command| command.lines().next().unwrap().to_string())
        .collect();
    assert_eq!(
        fetches,
        [
            "DECLARE c1 CURSOR FOR",
            "FETCH 2 FROM c1",
            "CLOSE c1",
            "DECLARE c1 CURSOR FOR",
            "FETCH 2 FROM c1",
            "FETCH 2 FROM c1",
            "FETCH 2 FROM c1",
            "CLOSE c1",
        ]
    );
}

#[test]
fn foreign_insert_batches_wait_through_routine_calls() {
    let (log, mut engine, mut budget) = scripted_table();
    let setup = run_with(
        &mut engine,
        &mut budget,
        "ALTER FOREIGN TABLE ft OPTIONS (ADD batch_size '3'); \
         CREATE FUNCTION label(i integer) RETURNS text LANGUAGE plpgsql \
           AS $$BEGIN RETURN 'p' || i; END$$",
    );
    assert!(
        !message_types(&setup).contains(&b'E'),
        "{}",
        String::from_utf8_lossy(&setup)
    );
    let inserted = run_with(
        &mut engine,
        &mut budget,
        "INSERT INTO ft SELECT i, label(i) FROM generate_series(1, 4) i",
    );
    assert!(
        String::from_utf8_lossy(&inserted).contains("INSERT 0 4"),
        "{}",
        String::from_utf8_lossy(&inserted)
    );
    // The calls pause the statement after each row; the queued rows still
    // go out as full batches and the remainder at the end.
    let batches: Vec<usize> = remote_statements(&log)
        .iter()
        .filter(|command| command.starts_with("INSERT "))
        .map(|command| command.matches("($").count())
        .collect();
    assert_eq!(batches, [3, 1]);
}

#[test]
fn direct_modification_admits_statement_triggers_and_sets_generated_columns() {
    let (log, mut engine, mut budget) = scripted_table();
    let setup = run_with(
        &mut engine,
        &mut budget,
        "CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql \
           AS $$BEGIN RETURN NULL; END$$; \
         CREATE TRIGGER noted BEFORE UPDATE ON ft \
           FOR EACH STATEMENT EXECUTE FUNCTION noted(); \
         CREATE FOREIGN TABLE fg (id integer, g integer GENERATED ALWAYS AS (id * 2) STORED) \
           SERVER scripted OPTIONS (schema_name 'public', table_name 'fg')",
    );
    assert!(
        !message_types(&setup).contains(&b'E'),
        "{}",
        String::from_utf8_lossy(&setup)
    );
    run_with(
        &mut engine,
        &mut budget,
        "UPDATE ft SET note = 'y' WHERE id = 3",
    );
    let modified: Vec<String> = remote_statements(&log)
        .into_iter()
        .filter(|command| command.starts_with("UPDATE "))
        .collect();
    assert_eq!(
        modified,
        ["UPDATE public.ft SET note = 'y'::text WHERE ((id = 3))"]
    );
    let explained = run_with(
        &mut engine,
        &mut budget,
        "EXPLAIN (VERBOSE, COSTS OFF) UPDATE fg SET id = id + 1 WHERE id = 3",
    );
    assert!(
        data_rows(&explained).iter().any(|line| {
            line.contains("UPDATE public.fg SET id = $2, g = DEFAULT WHERE ctid = $1")
        }),
        "{}",
        String::from_utf8_lossy(&explained)
    );
}

#[test]
fn postgres_fdw_sends_initplan_values_as_parameters() {
    let (log, mut engine, mut budget) = scripted_table();
    let rows = run_with(
        &mut engine,
        &mut budget,
        "SELECT id FROM ft WHERE id = (SELECT 3) OR note = (SELECT 'a')",
    );
    assert!(
        !message_types(&rows).contains(&b'E'),
        "{}",
        String::from_utf8_lossy(&rows)
    );
    assert_eq!(
        remote_statements(&log),
        ["DECLARE c1 CURSOR FOR\nSELECT id FROM public.ft \
          WHERE (((id = $1::integer) OR (note = $2::text)))"]
    );
}

#[test]
fn explain_prints_joins_over_foreign_scans_as_pos3ql_runs_them() {
    let (_log, mut engine, mut budget) = scripted_table();
    for query in [
        "EXPLAIN (COSTS OFF) SELECT a.id FROM ft a JOIN ft b ON a.id = b.id",
        "EXPLAIN (COSTS OFF) SELECT x FROM (VALUES (3)) v(x) WHERE x IN (SELECT id FROM ft)",
        "EXPLAIN (COSTS OFF) SELECT * FROM (SELECT id FROM ft LIMIT 3) s \
         JOIN (VALUES (1)) v(x) ON s.id = v.x",
    ] {
        let rows = run_with(&mut engine, &mut budget, query);
        assert!(error_sqlstates(&rows).is_empty(), "{query}");
        assert!(
            data_rows(&rows)
                .iter()
                .any(|line| line.contains("Foreign Scan on ft")),
            "{query}: {:?}",
            data_rows(&rows)
        );
    }
}
