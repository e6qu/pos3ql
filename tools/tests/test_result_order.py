"""psql result tables compare as SQL specifies them; everything else stays exact."""

import importlib.util
import pathlib
import sys
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/external"))
SPEC = importlib.util.spec_from_file_location(
    "result_order", ROOT / "tests/external/result_order.py"
)
ORDER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ORDER)
EXPLAIN = ORDER.explain_format
DIFF = sys.modules["result_diff"]


def transcript(*parts):
    return "\n".join(parts) + "\n"


class ResultOrderTests(unittest.TestCase):
    def test_unordered_query_rows_sort_and_keep_length(self):
        source = "SELECT a FROM t;\n"
        stdout = transcript("SELECT a FROM t;", " a ", "---", " 2", " 1", " 3", "(3 rows)", "")
        sorted_stdout = ORDER.normalize_tables(stdout, source)
        self.assertEqual(sorted_stdout,
                         transcript("SELECT a FROM t;", " a ", "---", " 1", " 2", " 3", "(3 rows)", ""))
        self.assertEqual(len(sorted_stdout), len(stdout))

    def test_two_orders_of_the_same_rows_compare_equal(self):
        source = "-- the rows\nSELECT a, b\n  FROM t;\n"
        first = transcript("-- the rows", "SELECT a, b", "  FROM t;", " a | b ", "---+---",
                           " 1 | x", " 2 | y", "(2 rows)", "")
        second = transcript("-- the rows", "SELECT a, b", "  FROM t;", " a | b ", "---+---",
                            " 2 | y", " 1 | x", "(2 rows)", "")
        self.assertEqual(ORDER.normalize_tables(first, source),
                         ORDER.normalize_tables(second, source))

    def test_outer_order_by_keeps_rows_in_order(self):
        source = "SELECT a FROM t ORDER BY b;\n"
        stdout = transcript("SELECT a FROM t ORDER BY b;", " a ", "---", " 2", " 1", "(2 rows)", "")
        self.assertEqual(ORDER.normalize_tables(stdout, source), stdout)

    def test_nested_order_by_does_not_order_the_result(self):
        source = "SELECT a FROM (SELECT a FROM t ORDER BY a) s;\n"
        stdout = transcript("SELECT a FROM (SELECT a FROM t ORDER BY a) s;", " a ", "---",
                            " 2", " 1", "(2 rows)", "")
        self.assertIn(" 1\n 2\n", ORDER.normalize_tables(stdout, source))

    def test_returning_writes_are_unordered_and_other_statements_are_exact(self):
        source = ("INSERT INTO t VALUES (2), (1) RETURNING a;\n"
                  "FETCH 2 FROM c;\n"
                  "SHOW search_path;\n")
        stdout = transcript(
            "INSERT INTO t VALUES (2), (1) RETURNING a;", " a ", "---", " 2", " 1", "(2 rows)", "",
            "INSERT 0 2",
            "FETCH 2 FROM c;", " a ", "---", " 2", " 1", "(2 rows)", "",
            "SHOW search_path;", " s ", "---", " b", " a", "(2 rows)", "",
        )
        result = ORDER.normalize_tables(stdout, source)
        self.assertTrue(result.startswith(transcript(
            "INSERT INTO t VALUES (2), (1) RETURNING a;", " a ", "---", " 1", " 2")))
        self.assertTrue(result.endswith(stdout[stdout.index("INSERT 0 2"):]))

    def test_plans_compare_by_their_format(self):
        source = "EXPLAIN (COSTS OFF) SELECT a FROM t;\n"
        plan = transcript("EXPLAIN (COSTS OFF) SELECT a FROM t;", "     QUERY PLAN     ",
                          "--------------------", " Seq Scan on t", "   Filter: (a > 1)", "(2 rows)", "")
        other = transcript("EXPLAIN (COSTS OFF) SELECT a FROM t;", "          QUERY PLAN          ",
                           "------------------------------", " Index Only Scan using i on t",
                           "   Index Cond: (a > 1)", "   Heap Fetches: 0", "(3 rows)", "")
        normalized = ORDER.normalize_tables(plan, source)
        self.assertEqual(normalized, ORDER.normalize_tables(other, source))
        self.assertIn("QUERY PLAN (text): in PostgreSQL's format", normalized)
        wrong = transcript("EXPLAIN (COSTS OFF) SELECT a FROM t;", "   QUERY PLAN    ", "-----------------",
                           " Scan everything", "(1 row)", "")
        self.assertIn("not in PostgreSQL's format", ORDER.normalize_tables(wrong, source))

    def test_structured_plans_use_only_postgresql_names(self):
        json_plan = ['[', '  {', '    "Plan": {', '      "Node Type": "Seq Scan",',
                     '      "Relation Name": "t",', '      "Actual Rows": 1.00', '    },',
                     '    "Planning Time": 0.1', '  }', ']']
        self.assertEqual(EXPLAIN.check(json_plan), ("json", None))
        self.assertIn("field", EXPLAIN.check([line.replace("Relation Name", "Table")
                                              for line in json_plan])[1])
        self.assertIn("node", EXPLAIN.check([line.replace("Seq Scan", "Full Scan")
                                             for line in json_plan])[1])
        xml_plan = ['<explain xmlns="http://www.postgresql.org/2009/explain">', '  <Query>',
                    '    <Plan>', '      <Node-Type>Result</Node-Type>',
                    '      <Output>', '        <Item>1</Item>', '      </Output>', '    </Plan>',
                    '  </Query>', '</explain>']
        self.assertEqual(EXPLAIN.check(xml_plan), ("xml", None))
        self.assertIn("element", EXPLAIN.check([line.replace("Output", "Columns")
                                                for line in xml_plan])[1])
        yaml_plan = ['- Plan: ', '    Node Type: "Sort"', '    Sort Key: ', '      - "a"',
                     '    Plans: ', '      - Node Type: "Seq Scan"', '        Alias: "t"',
                     '  Planning Time: 0.010']
        self.assertEqual(EXPLAIN.check(yaml_plan), ("yaml", None))
        self.assertIn("field", EXPLAIN.check(yaml_plan + ['  Cost: 1'])[1])

    def test_text_plans_keep_postgresql_figures_layout(self):
        good = ["Hash Join  (cost=1.00..2.00 rows=3 width=8) (actual time=0.010..0.020 rows=3.00 loops=1)",
                "  Hash Cond: (a.x = b.y)", "  Buffers: shared hit=2",
                "  ->  Seq Scan on a (never executed)", "  ->  Hash", "        Buckets: 1024  Batches: 1",
                "        ->  Seq Scan on b", "  SubPlan 1", "    ->  Result", "Planning:",
                "  Buffers: shared hit=1", "Planning Time: 0.010 ms",
                "Trigger t_audit: time=0.010 calls=3", "Execution Time: 0.100 ms"]
        self.assertEqual(EXPLAIN.check(good), ("text", None))
        for line in ("  ->  Seq Scan on a (cost=1)", "  Rows Seen: 3", "  ->  Table Scan on a"):
            with self.subTest(line=line):
                self.assertIsNotNone(EXPLAIN.check(good[:1] + [line])[1])

    def test_limits_without_order_compare_count_and_membership(self):
        source = "SELECT a, b FROM t LIMIT 2;\n"
        derived = ORDER.derive_source(source)
        self.assertEqual(derived.count("\n"), source.count("\n"))
        added = ORDER.UNLIMITED_MARK + "SELECT a, b FROM t;"
        self.assertEqual(derived, "SELECT a, b FROM t LIMIT 2; " + added + "\n")

        def run(kept, every):
            return transcript(
                "SELECT a, b FROM t LIMIT 2;", " a | b  ", "---+----", *kept, "(2 rows)", "",
                added, " a | b  ", "---+----", *every, f"({len(every)} rows)", "")
        every = (" 1 | x", " 2 | yy", " 3 | z")
        first = ORDER.normalize_tables(run((" 1 | x", " 2 | yy"), every), derived)
        second = ORDER.normalize_tables(run((" 3 | z ", " 1 | x "), every), derived)
        self.assertEqual(first.split("\n")[:5], second.split("\n")[:5])
        self.assertIn("2 rows kept, each a row of the unlimited result", first)
        missing = ORDER.normalize_tables(run((" 4 | q", " 1 | x"), every), derived)
        self.assertIn("not all in the unlimited result", missing)

    def test_limits_inside_transactions_or_writes_add_no_query(self):
        for source in ("BEGIN;\nSELECT a FROM t LIMIT 1;\nCOMMIT;\n",
                       "SELECT nextval('s') FROM t LIMIT 1;\n",
                       "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) "
                       "SELECT n FROM r LIMIT 3;\n",
                       "INSERT INTO u SELECT a FROM t LIMIT 1 RETURNING a;\n"):
            with self.subTest(source=source):
                self.assertEqual(ORDER.derive_source(source), source)
        self.assertNotEqual(ORDER.derive_source("BEGIN;\nCOMMIT;\nSELECT a FROM t LIMIT 1;\n"),
                            "BEGIN;\nCOMMIT;\nSELECT a FROM t LIMIT 1;\n")

    def test_a_limit_cuts_only_its_last_tie_group(self):
        source = "SELECT k, v FROM t ORDER BY k LIMIT 3;\n"
        echo = source.strip()
        first = transcript(echo, " k | v ", "---+---", " 1 | a", " 2 | b", " 2 | c", "(3 rows)", "")
        second = transcript(echo, " k | v  ", "---+----", " 1 | a", " 2 | dd", " 2 | b", "(3 rows)", "")
        self.assertEqual(ORDER.normalize_tables(first, source), ORDER.normalize_tables(second, source))
        moved = transcript(echo, " k | v ", "---+---", " 1 | b", " 2 | a", " 2 | c", "(3 rows)", "")
        self.assertNotEqual(ORDER.normalize_tables(first, source),
                            ORDER.normalize_tables(moved, source))

    def test_multi_line_cells_move_with_their_record(self):
        source = "SELECT a, b FROM t;\n"
        stdout = transcript(
            "SELECT a, b FROM t;",
            " a |  b  ", "---+-----",
            " 2 | z  +", "   | zz", " 1 | y", "(2 rows)", "",
        )
        self.assertEqual(ORDER.normalize_tables(stdout, source), transcript(
            "SELECT a, b FROM t;",
            " a |  b  ", "---+-----",
            " 1 | y", " 2 | z  +", "   | zz", "(2 rows)", "",
        ))
        inner = "SELECT b, a FROM t;\n"
        inner_stdout = transcript(
            "SELECT b, a FROM t;",
            "  b  | a ", "-----+---",
            " z  +| 2", " zz  | ", " y   | 1", "(2 rows)", "",
        )
        self.assertEqual(ORDER.normalize_tables(inner_stdout, inner), transcript(
            "SELECT b, a FROM t;",
            "  b  | a ", "-----+---",
            " y   | 1", " z  +| 2", " zz  | ", "(2 rows)", "",
        ))

    def test_wide_characters_keep_column_boundaries(self):
        source = "SELECT a, b FROM t;\n"
        stdout = transcript("SELECT a, b FROM t;", "  a   | b ", "------+---",
                            " 日本 | 2", " ab   | 1", "(2 rows)", "")
        self.assertIn(" ab   | 1\n 日本 | 2\n", ORDER.normalize_tables(stdout, source))

    def test_unidentified_or_malformed_tables_stay_exact(self):
        source = "SELECT a FROM t;\n"
        cases = (
            # A statement psql echoed differently than the source holds it.
            transcript("SELECT a FROM u;", " a ", "---", " 2", " 1", "(2 rows)", ""),
            # Records that do not match the footer's count.
            transcript("SELECT a FROM t;", " a  ", "----", " 2 +", " 1", "(2 rows)", ""),
            # A row wider than its table.
            transcript("SELECT a FROM t;", " a ", "---", " 2 +", " 1", "(2 rows)", ""),
            # Meta-command output with no echoed statement before it.
            transcript("        Table \"public.t\"", " a ", "---", " 2", " 1", "(2 rows)", ""),
        )
        for stdout in cases:
            with self.subTest(stdout=stdout):
                self.assertEqual(ORDER.normalize_tables(stdout, source), stdout)

    def test_indented_statements_are_found_whole(self):
        source = "SELECT a\n" + "".join(f"{' ' * 40}, {n}\n" for n in range(5)) + "  FROM t;\n"
        stdout = transcript(*source.rstrip("\n").split("\n"), " a ", "---", " 2", " 1", "(2 rows)", "")
        self.assertIn(" 1\n 2\n", ORDER.normalize_tables(stdout, source))

    def test_tied_rows_under_order_by_compare_as_sets(self):
        source = "SELECT k, v FROM t ORDER BY k DESC NULLS LAST LIMIT 5;\n"
        echo = source.strip()
        stdout = transcript(echo, " k | v  ", "---+----", " 2 | b", " 2 | a", " 1 | d+",
                            " 1 | c", " 0 | e", "(5 rows)", "")
        self.assertEqual(ORDER.normalize_tables(stdout, source), transcript(
            echo, " k | v  ", "---+----", " 2 | a", " 2 | b", " 1 | c", " 1 | d+", " 0 | e",
            "(5 rows)", ""))

    def test_positional_and_quoted_keys_find_their_column(self):
        for order in ('2', '"V"'):
            with self.subTest(order=order):
                source = f'SELECT a, v AS "V" FROM t ORDER BY {order};\n'
                echo = source.strip()
                stdout = transcript(echo, " a | V ", "---+---", " y | 1", " x | 1", " z | 2",
                                    "(3 rows)", "")
                self.assertIn(" x | 1\n y | 1\n z | 2\n",
                              ORDER.normalize_tables(stdout, source))

    def test_order_by_input_columns_and_unmatched_expressions_stay_exact(self):
        for order in ("k + 1", "t.k", "missing", "k, lower(v)"):
            with self.subTest(order=order):
                source = f"SELECT k, v FROM t ORDER BY {order};\n"
                echo = source.strip()
                stdout = transcript(echo, " k | v ", "---+---", " 1 | b", " 1 | a", "(2 rows)", "")
                self.assertEqual(ORDER.normalize_tables(stdout, source), stdout)

    def test_order_by_select_list_expressions_find_their_column(self):
        source = "SELECT k + 1, v FROM t ORDER BY k + 1;\n"
        echo = source.strip()
        stdout = transcript(echo, " ?column? | v ", "----------+---", "        2 | b",
                            "        2 | a", "(2 rows)", "")
        self.assertIn(" a\n        2 | b\n", ORDER.normalize_tables(stdout, source))

    def test_order_keys_read_the_outer_clause(self):
        self.assertEqual(DIFF.order_keys(
            "SELECT a FROM (SELECT a FROM t ORDER BY b) s ORDER BY 1, \"x y\" COLLATE \"C\", "
            "a USING < OFFSET 2"), [1, "x y", "a"])
        self.assertEqual(DIFF.order_keys("SELECT 'order by' FROM t ORDER BY f(a)"),
                         [(("word", "f"), ("symbol", "("), ("word", "a"), ("symbol", ")"))])


if __name__ == "__main__":
    unittest.main()
