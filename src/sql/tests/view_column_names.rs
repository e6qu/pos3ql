use super::*;

/// `pg_get_viewdef` and `pg_get_ruledef` name columns as ruleutils'
/// column passes do: an unaliased join that merges a column into a new
/// value renames every other column of the level named as a `USING`
/// column, an aliased join numbers its repeated names and pushes a merged
/// column's alias down, and a relation's alias list prints only when it
/// changes a name.
#[test]
fn deparsed_queries_name_columns_as_postgresql_does() {
    let config = test_config("deparsed-column-names");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE n1 (a int, d int); CREATE TABLE n2 (a int, d int); \
         CREATE TABLE n3 (a int, d int); CREATE TABLE nb (a bigint, d int); \
         CREATE TABLE n4 (a int, d int)",
        true,
    );
    let views: &[(&str, &str)] = &[
        (
            "SELECT n1.a AS a1, n3.a AS a3 FROM n1 FULL JOIN n2 USING (a), n3 \
             FULL JOIN nb USING (a)",
            " SELECT n1.a AS a1,\n    n3.a_1 AS a3\n   FROM (n1\n     FULL JOIN n2 USING (a)),\
             \n    (n3 n3(a_1, d)\n     FULL JOIN nb nb(a_1, d) USING (a_1));",
        ),
        (
            "SELECT n3.a, n1.d FROM n1 LEFT JOIN nb USING (a), n3",
            " SELECT n3.a_1 AS a,\n    n1.d\n   FROM (n1\n     LEFT JOIN nb USING (a)),\
             \n    n3 n3(a_1, d);",
        ),
        (
            "SELECT n3.a FROM n1 JOIN nb USING (a), n3",
            " SELECT n3.a\n   FROM (n1\n     JOIN nb USING (a)),\n    n3;",
        ),
        (
            "SELECT j.x, n3.a AS a3 FROM (n1 FULL JOIN n2 USING (a)) j(x), n3",
            " SELECT j.x,\n    n3.a AS a3\n   FROM (n1 n1(x, d)\
             \n     FULL JOIN n2 n2(x, d) USING (x)) j(x, d, d_1),\n    n3;",
        ),
        ("SELECT x.a FROM n3 x(a, d)", " SELECT a\n   FROM n3 x;"),
        (
            "SELECT j.p FROM (n1 JOIN n3 ON n1.a = n3.a) j(p, q)",
            " SELECT j.p\n   FROM (n1\n     JOIN n3 ON ((n1.a = n3.a))) j(p, q, a, d);",
        ),
        (
            "SELECT 1 AS one FROM (SELECT 1 AS a, 2 AS a) s",
            " SELECT 1 AS one\n   FROM ( SELECT 1 AS a,\n            2 AS a) s(a, a_1);",
        ),
        (
            "SELECT d AS a, a AS d FROM n3 ORDER BY a",
            " SELECT d AS a,\n    a AS d\n   FROM n3\n  ORDER BY n3.d;",
        ),
    ];
    for (query, expected) in views {
        session.success(&mut engine, &format!("CREATE VIEW nv AS {query}"), true);
        assert_eq!(
            data_rows(&session.success(&mut engine, "SELECT pg_get_viewdef('nv')", true)),
            [*expected],
            "{query}"
        );
        session.success(&mut engine, "DROP VIEW nv", true);
    }
    session.success(
        &mut engine,
        "CREATE RULE nr AS ON UPDATE TO n3 DO ALSO UPDATE n4 SET d = n1.d + new.a \
         FROM n1 FULL JOIN n2 USING (a) WHERE n4.a = n1.a",
        true,
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'nr'",
            true,
        )),
        [
            "CREATE RULE nr AS\n    ON UPDATE TO public.n3 DO  UPDATE n4 n4 SET d = (n1.d + new.a_1)\
             \n   FROM (n1\n     FULL JOIN n2 USING (a))\n  WHERE (n4.a_1 = n1.a);"
        ]
    );
}
