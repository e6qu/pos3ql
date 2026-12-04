use super::*;

fn rows(engine: &mut Engine, budget: &mut Budget, sql: &str) -> Vec<String> {
    let output = run_with(engine, budget, sql);
    assert!(
        error_sqlstates(&output).is_empty(),
        "{sql}: {}",
        String::from_utf8_lossy(&output)
    );
    data_rows(&output)
}

#[test]
fn builtin_conversions_rules_and_system_constraints_are_listed() {
    let config = test_config("builtin-catalog-objects");
    let mut budget = test_engine_budget(&config, test_engine_budget_bytes(1 << 27));
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*), min(oid), max(oid) FROM pg_conversion"
        ),
        ["128|4402|4531"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT obj_description(4402, 'pg_conversion'), pg_describe_object('pg_conversion'::regclass, 4402, 0)"
        ),
        ["conversion for KOI8R to MULE_INTERNAL|conversion koi8_r_to_mic"]
    );
    let output = run_with(
        &mut engine,
        &mut budget,
        "DROP CONVERSION pg_catalog.utf8_to_iso_8859_1",
    );
    assert_eq!(error_sqlstates(&output), ["2BP01"]);
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*), count(*) FILTER (WHERE rulename = '_RETURN'), \
             count(*) FILTER (WHERE ev_qual = '<>') FROM pg_rewrite"
        ),
        ["82|80|81"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT pg_get_ruledef(12109, true), pg_describe_object('pg_rewrite'::regclass, 12108, 0)"
        ),
        [
            "CREATE RULE pg_settings_n AS\n    ON UPDATE TO pg_settings DO INSTEAD NOTHING;|rule pg_settings_u on view pg_settings"
        ]
    );
    // Pretty view text breaks before every output column, unlike the plain one.
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT pg_get_viewdef('pg_roles'::regclass, true) <> pg_get_viewdef('pg_roles'::regclass)"
        ),
        ["t"]
    );
    assert_eq!(
        error_sqlstates(&run_with(
            &mut engine,
            &mut budget,
            "SELECT pg_get_viewdef('pg_roles'::regclass, 80)"
        )),
        ["0A000"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*), pg_get_constraintdef(min(oid)) FROM pg_constraint \
             WHERE contype = 'n' AND connamespace = 11"
        ),
        ["82|NOT NULL oid"]
    );
}

#[test]
fn deferrable_keys_list_their_recheck_triggers() {
    let config = test_config("deferrable-key-triggers");
    let mut budget = test_engine_budget(&config, test_engine_budget_bytes(1 << 27));
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    rows(
        &mut engine,
        &mut budget,
        "CREATE TABLE ut (a int PRIMARY KEY DEFERRABLE, b int UNIQUE DEFERRABLE INITIALLY DEFERRED, \
         c int UNIQUE)",
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT left(tgname, 7), tgfoid::regproc, tgtype, tgenabled, tgisinternal, tginitdeferred \
             FROM pg_trigger WHERE tgrelid = 'ut'::regclass ORDER BY tgname"
        ),
        [
            "PK_Cons|unique_key_recheck|21|O|t|f",
            "Unique_|unique_key_recheck|21|O|t|t"
        ]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT regexp_replace(pg_get_triggerdef(oid, true), '\\d+', 'N') FROM pg_trigger \
             WHERE tgrelid = 'ut'::regclass AND tgname LIKE 'PK%'"
        ),
        [
            "CREATE CONSTRAINT TRIGGER \"PK_ConstraintTrigger_N\" AFTER INSERT OR UPDATE ON ut \
             DEFERRABLE INITIALLY IMMEDIATE FOR EACH ROW EXECUTE FUNCTION unique_key_recheck()"
        ]
    );
    // The recheck always fires: switching it off is refused, not ignored.
    assert_eq!(
        error_sqlstates(&run_with(
            &mut engine,
            &mut budget,
            "ALTER TABLE ut DISABLE TRIGGER ALL"
        )),
        ["0A000"]
    );
    rows(
        &mut engine,
        &mut budget,
        "ALTER TABLE ut ENABLE TRIGGER ALL",
    );
    rows(
        &mut engine,
        &mut budget,
        "ALTER TABLE ut DROP CONSTRAINT ut_b_key",
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*) FROM pg_trigger WHERE tgrelid = 'ut'::regclass"
        ),
        ["1"]
    );
}

#[test]
fn created_partitions_copy_parent_plain_unique_indexes() {
    let config = test_config("partition-unique-copies");
    let mut budget = test_engine_budget(&config, test_engine_budget_bytes(1 << 27));
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    rows(
        &mut engine,
        &mut budget,
        "CREATE TABLE pp (a int) PARTITION BY RANGE (a); \
         CREATE UNIQUE INDEX pp_a_idx ON pp (a); \
         CREATE TABLE pp1 PARTITION OF pp (CONSTRAINT pp1_u UNIQUE (a)) FOR VALUES FROM (0) TO (10)",
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT c.relname, i.inhparent::regclass FROM pg_class c \
             LEFT JOIN pg_inherits i ON i.inhrelid = c.oid \
             WHERE c.relname LIKE 'pp1%' ORDER BY 1"
        ),
        ["pp1|pp", "pp1_a_idx|pp_a_idx", "pp1_u|NULL"]
    );
    rows(
        &mut engine,
        &mut budget,
        "ALTER TABLE pp1 DROP CONSTRAINT pp1_u",
    );
}
