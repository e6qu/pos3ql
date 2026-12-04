use super::*;

// PostgreSQL 18 output; see
// tests/external/differential_exact/1038_heap_reloptions.sql and
// 1037_enum_routine_bodies.sql.
const RELOPTIONS: [&str; 3] = [
    "d1|{fillfactor=070,\"autovacuum_vacuum_scale_factor= 0.5 \"}|{autovacuum_enabled=off}",
    "d2|{parallel_workers=3,vacuum_index_cleanup=auto,fillfactor=50}|NULL",
    "dm|{toast_tuple_target=200}|NULL",
];
const ROUTINES: [&str; 1] = ["zz|b3|{zz,b3}"];
const DEFINITION: &str = "CREATE OR REPLACE FUNCTION public.f2(x e DEFAULT 'zz'::e)\n \
                          RETURNS e[]\n LANGUAGE sql\nRETURN ARRAY[x, 'b3'::e]\n";

/// Every heap storage parameter keeps its written value and order, and an
/// SQL-standard routine body and parameter default keep naming the enum
/// members renamed after them, across journal replay and checkpoint
/// recovery.
#[test]
fn reloptions_and_bound_routine_labels_survive_recovery() {
    for checkpoint in [false, true] {
        let name = format!("bound-definitions-{checkpoint}");
        let mut config = test_config(&name);
        config.object_store_on = true;
        config.object_store_sim = true;
        config.wal_upload = true;
        config.wal_upload_sync = true;
        config.object_store_bucket = format!("{name}-{}", std::process::id());
        crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        let reloptions = "SELECT c.relname, c.reloptions, t.reloptions FROM pg_class c \
                          LEFT JOIN pg_class t ON t.oid = c.reltoastrelid \
                          WHERE c.relname IN ('d1', 'd2', 'dm') ORDER BY 1";
        let routines = "SELECT f1(), f3(), f2()";
        let definition = "SELECT pg_get_functiondef('f2'::regproc)";
        {
            let mut budget = test_engine_budget(&config, test_engine_budget_bytes(1 << 29));
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
            session.success(
                &mut engine,
                "CREATE TABLE d1 (a text) WITH (fillfactor='070', \
                   autovacuum_vacuum_scale_factor=' 0.5 ', toast.autovacuum_enabled=off); \
                 CREATE TABLE d2 (a int) WITH (parallel_workers=3, vacuum_index_cleanup=AUTO); \
                 CREATE MATERIALIZED VIEW dm WITH (toast_tuple_target=200) \
                   AS SELECT 'x'::text AS x; \
                 ALTER TABLE d2 SET (fillfactor=50); \
                 CREATE TYPE e AS ENUM ('a', 'b'); \
                 CREATE FUNCTION f1() RETURNS e LANGUAGE SQL RETURN 'a'::e; \
                 CREATE FUNCTION f2(x e DEFAULT 'a') RETURNS e[] LANGUAGE SQL \
                   RETURN ARRAY[x, 'b'::e]; \
                 CREATE FUNCTION f3() RETURNS e LANGUAGE SQL BEGIN ATOMIC SELECT 'b'::e; END; \
                 ALTER TYPE e RENAME VALUE 'a' TO 'zz'",
                false,
            );
            if checkpoint {
                assert!(engine.checkpoint().unwrap());
            }
            session.success(&mut engine, "ALTER TYPE e RENAME VALUE 'b' TO 'b3'", false);
            assert_eq!(
                data_rows(&session.success(&mut engine, reloptions, false)),
                RELOPTIONS
            );
            assert_eq!(
                data_rows(&session.success(&mut engine, routines, false)),
                ROUTINES
            );
            engine.commit_wal().unwrap();
        }
        std::fs::remove_dir_all(&config.data_dir).unwrap();
        {
            let mut budget = test_engine_budget(&config, test_engine_budget_bytes(1 << 29));
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
            assert_eq!(
                data_rows(&session.success(&mut engine, reloptions, false)),
                RELOPTIONS
            );
            assert_eq!(
                data_rows(&session.success(&mut engine, routines, false)),
                ROUTINES
            );
            assert_eq!(
                data_rows(&session.success(&mut engine, definition, false)),
                [DEFINITION]
            );
        }
        std::fs::remove_dir_all(&config.data_dir).unwrap();
        crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    }
}
