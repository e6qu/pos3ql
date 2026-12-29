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
        ["147|145|146"]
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
    // A view requires its `_RETURN` rule; the other built-in rules are fixed.
    for (sql, sqlstate) in [
        ("DROP RULE \"_RETURN\" ON pg_settings", "2BP01"),
        (
            "DROP RULE \"_RETURN\" ON information_schema.tables",
            "2BP01",
        ),
        ("DROP RULE nope ON pg_settings", "42704"),
        ("DROP RULE pg_settings_u ON pg_settings", "0A000"),
        (
            "CREATE RULE r1 AS ON INSERT TO pg_class DO INSTEAD NOTHING",
            "42501",
        ),
    ] {
        assert_eq!(
            error_sqlstates(&run_with(&mut engine, &mut budget, sql)),
            [sqlstate],
            "{sql}"
        );
    }
    rows(
        &mut engine,
        &mut budget,
        "DROP RULE IF EXISTS nope ON pg_class",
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
fn information_schema_relations_are_catalog_relations() {
    let config = test_config("information-schema-relations");
    let mut budget = test_engine_budget(&config, test_engine_budget_bytes(1 << 27));
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*), count(*) FILTER (WHERE relkind = 'v'), \
             count(*) FILTER (WHERE relacl IS NULL) FROM pg_class \
             WHERE relnamespace = 'information_schema'::regnamespace"
        ),
        ["69|65|7"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*) FROM pg_type WHERE typnamespace = 'information_schema'::regnamespace"
        ),
        ["148"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*) FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class \
             WHERE c.relnamespace = 'information_schema'::regnamespace"
        ),
        ["65"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT 'information_schema.tables'::regclass::oid, 13381::regclass, \
             13383::regtype, 13382::regtype, \
             pg_describe_object('pg_rewrite'::regclass, 13384, 0)"
        ),
        [
            "13510|information_schema.columns|information_schema.columns|\
             information_schema.columns[]|rule _RETURN on view information_schema.columns"
        ]
    );
    // Their row types are read by name as well, qualified or on the path.
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT 'information_schema.sql_features'::regtype::oid, \
             'information_schema.columns[]'::regtype, \
             'information_schema._sql_parts'::regtype::oid, to_regtype('tables'), \
             to_regtype('information_schema.__pg_user_mappings')"
        ),
        ["13478|information_schema.columns[]|13487|NULL|information_schema._pg_user_mappings[]"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SET search_path = information_schema; \
             SELECT 'tables'::regtype::oid, '_tables'::regtype, 'tables[]'::regtype::oid; \
             RESET search_path"
        ),
        ["13512|tables[]|13511"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT (pg_identify_object('pg_type'::regclass, 13512, 0)).identity, \
             (pg_identify_object('pg_type'::regclass, 13511, 0)).identity"
        ),
        ["information_schema.tables|information_schema.tables[]"]
    );
    assert_eq!(
        error_sqlstates(&run_with(
            &mut engine,
            &mut budget,
            "SELECT 'information_schema._tables[]'::regtype"
        )),
        ["42704"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*) FROM pg_views WHERE schemaname = 'information_schema' \
             AND definition LIKE ' SELECT%'"
        ),
        ["65"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT count(*), count(*) FILTER (WHERE is_supported = 'YES') \
             FROM information_schema.sql_features"
        ),
        ["755|459"]
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT supported_value FROM information_schema.sql_sizing WHERE sizing_id = 100"
        ),
        ["1664"]
    );
    let views = rows(
        &mut engine,
        &mut budget,
        "SELECT viewname FROM pg_views WHERE schemaname = 'information_schema' ORDER BY viewname",
    );
    assert_eq!(views.len(), 65);
    for view in views {
        assert_eq!(
            rows(
                &mut engine,
                &mut budget,
                &format!("SELECT count(*) FROM information_schema.\"{view}\"")
            )
            .len(),
            1,
            "{view}"
        );
    }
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
    // A disabled recheck keeps the conflicting row, as in PostgreSQL; once
    // enabled again, a further duplicate is rejected.
    rows(
        &mut engine,
        &mut budget,
        "ALTER TABLE ut DISABLE TRIGGER ALL; \
         INSERT INTO ut VALUES (1, 1, 1), (1, 1, 2)",
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT string_agg(tgenabled::text, ',' ORDER BY tgname), \
             (SELECT count(*) FROM ut) FROM pg_trigger WHERE tgrelid = 'ut'::regclass"
        ),
        ["D,D|2"]
    );
    rows(
        &mut engine,
        &mut budget,
        "ALTER TABLE ut ENABLE TRIGGER ALL; DELETE FROM ut WHERE c = 2",
    );
    assert_eq!(
        error_sqlstates(&run_with(
            &mut engine,
            &mut budget,
            "INSERT INTO ut VALUES (1, 3, 3)"
        )),
        ["23505"]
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
    // The partition builds its parent's indexes before its own keys, so a
    // duplicate names the copy, as in PostgreSQL.
    let output = run_with(&mut engine, &mut budget, "INSERT INTO pp VALUES (1), (1)");
    assert!(
        String::from_utf8_lossy(&output).contains("unique constraint \"pp1_a_idx\""),
        "{}",
        String::from_utf8_lossy(&output)
    );
    rows(
        &mut engine,
        &mut budget,
        "ALTER TABLE pp1 DROP CONSTRAINT pp1_u",
    );
    // A partition's own key equivalent to an inherited one is a second
    // constraint, not merged into the clone.
    rows(
        &mut engine,
        &mut budget,
        "CREATE TABLE qq (a int UNIQUE, b int) PARTITION BY RANGE (a); \
         CREATE TABLE qq1 PARTITION OF qq (UNIQUE (a)) FOR VALUES FROM (0) TO (10); \
         CREATE TABLE rr (a int, b int, UNIQUE (a, b)) PARTITION BY RANGE (a); \
         CREATE TABLE rr1 PARTITION OF rr (PRIMARY KEY (a, b)) FOR VALUES FROM (0) TO (10)",
    );
    assert_eq!(
        rows(
            &mut engine,
            &mut budget,
            "SELECT conname, conparentid <> 0 FROM pg_constraint \
             WHERE conrelid = 'qq1'::regclass AND contype = 'u' ORDER BY 1"
        ),
        ["qq1_a_key|t", "qq1_a_key1|f"]
    );
    let output = run_with(
        &mut engine,
        &mut budget,
        "INSERT INTO rr VALUES (1, 1), (1, 1)",
    );
    assert!(
        String::from_utf8_lossy(&output).contains("unique constraint \"rr1_a_b_key\""),
        "{}",
        String::from_utf8_lossy(&output)
    );
}
