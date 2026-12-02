"""Unordered psql result tables compare as sets; everything else stays exact."""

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


def transcript(*parts):
    return "\n".join(parts) + "\n"


class ResultOrderTests(unittest.TestCase):
    def test_unordered_query_rows_sort_and_keep_length(self):
        source = "SELECT a FROM t;\n"
        stdout = transcript("SELECT a FROM t;", " a ", "---", " 2", " 1", " 3", "(3 rows)", "")
        sorted_stdout = ORDER.sort_unordered_tables(stdout, source)
        self.assertEqual(sorted_stdout,
                         transcript("SELECT a FROM t;", " a ", "---", " 1", " 2", " 3", "(3 rows)", ""))
        self.assertEqual(len(sorted_stdout), len(stdout))

    def test_two_orders_of_the_same_rows_compare_equal(self):
        source = "-- the rows\nSELECT a, b\n  FROM t;\n"
        first = transcript("-- the rows", "SELECT a, b", "  FROM t;", " a | b ", "---+---",
                           " 1 | x", " 2 | y", "(2 rows)", "")
        second = transcript("-- the rows", "SELECT a, b", "  FROM t;", " a | b ", "---+---",
                            " 2 | y", " 1 | x", "(2 rows)", "")
        self.assertEqual(ORDER.sort_unordered_tables(first, source),
                         ORDER.sort_unordered_tables(second, source))

    def test_outer_order_by_keeps_rows_in_order(self):
        source = "SELECT a FROM t ORDER BY b;\n"
        stdout = transcript("SELECT a FROM t ORDER BY b;", " a ", "---", " 2", " 1", "(2 rows)", "")
        self.assertEqual(ORDER.sort_unordered_tables(stdout, source), stdout)

    def test_nested_order_by_does_not_order_the_result(self):
        source = "SELECT a FROM (SELECT a FROM t ORDER BY a) s;\n"
        stdout = transcript("SELECT a FROM (SELECT a FROM t ORDER BY a) s;", " a ", "---",
                            " 2", " 1", "(2 rows)", "")
        self.assertIn(" 1\n 2\n", ORDER.sort_unordered_tables(stdout, source))

    def test_returning_writes_are_unordered_and_other_statements_are_exact(self):
        source = ("INSERT INTO t VALUES (2), (1) RETURNING a;\n"
                  "EXPLAIN (COSTS OFF) SELECT a FROM t;\n"
                  "FETCH 2 FROM c;\n"
                  "SHOW search_path;\n")
        stdout = transcript(
            "INSERT INTO t VALUES (2), (1) RETURNING a;", " a ", "---", " 2", " 1", "(2 rows)", "",
            "INSERT 0 2",
            "EXPLAIN (COSTS OFF) SELECT a FROM t;", "   QUERY PLAN   ", "----------------",
            " Seq Scan on t", " Filter", "(2 rows)", "",
            "FETCH 2 FROM c;", " a ", "---", " 2", " 1", "(2 rows)", "",
            "SHOW search_path;", " s ", "---", " b", " a", "(2 rows)", "",
        )
        result = ORDER.sort_unordered_tables(stdout, source)
        self.assertTrue(result.startswith(transcript(
            "INSERT INTO t VALUES (2), (1) RETURNING a;", " a ", "---", " 1", " 2")))
        self.assertTrue(result.endswith(stdout[stdout.index("INSERT 0 2"):]))

    def test_multi_line_cells_move_with_their_record(self):
        source = "SELECT a, b FROM t;\n"
        stdout = transcript(
            "SELECT a, b FROM t;",
            " a |  b  ", "---+-----",
            " 2 | z  +", "   | zz", " 1 | y", "(2 rows)", "",
        )
        self.assertEqual(ORDER.sort_unordered_tables(stdout, source), transcript(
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
        self.assertEqual(ORDER.sort_unordered_tables(inner_stdout, inner), transcript(
            "SELECT b, a FROM t;",
            "  b  | a ", "-----+---",
            " y   | 1", " z  +| 2", " zz  | ", "(2 rows)", "",
        ))

    def test_wide_characters_keep_column_boundaries(self):
        source = "SELECT a, b FROM t;\n"
        stdout = transcript("SELECT a, b FROM t;", "  a   | b ", "------+---",
                            " 日本 | 2", " ab   | 1", "(2 rows)", "")
        self.assertIn(" ab   | 1\n 日本 | 2\n", ORDER.sort_unordered_tables(stdout, source))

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
                self.assertEqual(ORDER.sort_unordered_tables(stdout, source), stdout)

    def test_indented_statements_are_found_whole(self):
        source = "SELECT a\n" + "".join(f"{' ' * 40}, {n}\n" for n in range(5)) + "  FROM t;\n"
        stdout = transcript(*source.rstrip("\n").split("\n"), " a ", "---", " 2", " 1", "(2 rows)", "")
        self.assertIn(" 1\n 2\n", ORDER.sort_unordered_tables(stdout, source))

    def test_tied_rows_under_order_by_compare_as_sets(self):
        source = "SELECT k, v FROM t ORDER BY k DESC NULLS LAST LIMIT 5;\n"
        echo = source.strip()
        stdout = transcript(echo, " k | v  ", "---+----", " 2 | b", " 2 | a", " 1 | d+",
                            " 1 | c", " 0 | e", "(5 rows)", "")
        self.assertEqual(ORDER.sort_unordered_tables(stdout, source), transcript(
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
                              ORDER.sort_unordered_tables(stdout, source))

    def test_order_by_expressions_and_input_columns_stay_exact(self):
        for order in ("k + 1", "t.k", "missing", "k, lower(v)"):
            with self.subTest(order=order):
                source = f"SELECT k, v FROM t ORDER BY {order};\n"
                echo = source.strip()
                stdout = transcript(echo, " k | v ", "---+---", " 1 | b", " 1 | a", "(2 rows)", "")
                self.assertEqual(ORDER.sort_unordered_tables(stdout, source), stdout)

    def test_order_keys_read_the_outer_clause(self):
        self.assertEqual(ORDER.order_keys(
            "SELECT a FROM (SELECT a FROM t ORDER BY b) s ORDER BY 1, \"x y\" COLLATE \"C\", "
            "a USING < OFFSET 2"), [1, "x y", "a"])
        self.assertEqual(ORDER.order_keys("SELECT 'order by' FROM t ORDER BY f(a)"), [None])

    def test_the_longest_echoed_statement_decides(self):
        source = "SELECT a FROM t;\nEXPLAIN SELECT a FROM t;\n"
        stdout = transcript("EXPLAIN SELECT a FROM t;", " QUERY PLAN ", "------------",
                            " Seq Scan", " Filter", "(2 rows)", "")
        self.assertEqual(ORDER.sort_unordered_tables(stdout, source), stdout)

if __name__ == "__main__":
    unittest.main()
