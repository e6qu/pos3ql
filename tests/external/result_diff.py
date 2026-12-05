#!/usr/bin/env python3
"""Comparison primitives shared by PostgreSQL differential drivers.

Row order is public only under an outer `ORDER BY` (PLAN.md, "The public
interface"). Results compare by what SQL specifies:

- Without an outer `ORDER BY`, the rows compare as a multiset; when an outer
  `LIMIT`, `FETCH FIRST` or `OFFSET` also keeps only some of them, only their
  count compares, and each row the server returned must exist in the
  reference's result without that clause.
- Under an outer `ORDER BY` whose keys are output columns, the key cells
  compare in order and each run of rows with equal keys (a tie group) as a
  multiset. A limit or offset can cut a tie group, so the rows it keeps of
  the last (or first) group compare like an unordered limited result.
- Under an `ORDER BY` whose keys are not output columns the rows compare
  exactly unless the caller (SQLLogicTest) asks for multisets.
"""

import datetime
import re
from typing import NamedTuple
import unittest


def sql_tokens(sql):
    """`sql`'s tokens as (depth, kind, text): kind is `word`, `quoted` (a
    double-quoted identifier, unescaped), `number`, `string` or `symbol`.
    Comments and whitespace are dropped; words are lowercased."""
    found = []
    depth = 0
    index = 0
    length = len(sql)
    while index < length:
        char = sql[index]
        following = sql[index + 1] if index + 1 < length else ""
        if char.isspace():
            index += 1
        elif char == "-" and following == "-":
            end = sql.find("\n", index)
            index = length if end < 0 else end + 1
        elif char == "/" and following == "*":
            nesting = 0
            while index < length:
                if sql.startswith("/*", index):
                    nesting += 1
                    index += 2
                elif sql.startswith("*/", index):
                    nesting -= 1
                    index += 2
                    if nesting == 0:
                        break
                else:
                    index += 1
        elif char == "'":
            end = index + 1
            while end < length:
                if sql[end] == "'" and end + 1 < length and sql[end + 1] == "'":
                    end += 2
                elif sql[end] == "'":
                    break
                else:
                    end += 1
            found.append((depth, "string", sql[index:end + 1]))
            index = end + 1
        elif char == '"':
            end = index + 1
            while end < length:
                if sql[end] == '"' and end + 1 < length and sql[end + 1] == '"':
                    end += 2
                elif sql[end] == '"':
                    break
                else:
                    end += 1
            found.append((depth, "quoted", sql[index + 1:end].replace('""', '"')))
            index = end + 1
        elif char == "$" and (tag := re.match(r"\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$", sql[index:])):
            end = sql.find(tag.group(0), index + len(tag.group(0)))
            end = length if end < 0 else end + len(tag.group(0))
            found.append((depth, "string", sql[index:end]))
            index = end
        elif char.isalpha() or char == "_":
            end = index + 1
            while end < length and (sql[end].isalnum() or sql[end] in "_$"):
                end += 1
            found.append((depth, "word", sql[index:end].lower()))
            index = end
        elif char.isdigit():
            end = index + 1
            while end < length and (sql[end].isalnum() or sql[end] == "."):
                end += 1
            found.append((depth, "number", sql[index:end]))
            index = end
        else:
            if char == "(":
                found.append((depth, "symbol", char))
                depth += 1
            elif char == ")":
                depth = max(0, depth - 1)
                found.append((depth, "symbol", char))
            else:
                found.append((depth, "symbol", char))
            index += 1
    return found


def has_outer_order_by(sql):
    """Whether a statement has an ORDER BY at parenthesis depth zero.

    The scanner recognizes SQL quoting and comments so text or nested window
    clauses cannot make an unordered result look ordered.
    """
    found = sql_tokens(sql)
    return any(first[0] == 0 and first[1:] == ("word", "order")
               and second[0] == 0 and second[1:] == ("word", "by")
               for first, second in zip(found, found[1:]))


# Statements whose rows SQL returns in no specified order unless an outer
# ORDER BY says otherwise. `WITH` covers queries and data-modifying writes.
QUERY_KINDS = frozenset(("select", "values", "table"))
WRITE_KINDS = frozenset(("insert", "update", "delete", "merge"))
ORDER_END = frozenset(("limit", "offset", "fetch", "for"))
KEY_MODIFIERS = frozenset(("asc", "desc", "nulls", "using", "collate"))
SELECT_LIST_END = frozenset(("from", "where", "group", "having", "window", "order", "limit",
                             "offset", "fetch", "for", "union", "intersect", "except", "into"))


class RowOrder(NamedTuple):
    """How SQL orders a statement's result rows.

    `keys` holds the outer ORDER BY's keys (an int position, a str name or
    a tuple of tokens for an expression), or None without one. `limited`
    means a LIMIT or FETCH FIRST without WITH TIES keeps only the first rows;
    `offset` that an OFFSET skips some.
    """
    keys: tuple | None
    limited: bool
    offset: bool


def main_statement(found):
    """The kind of `found`'s main statement (the one after a WITH list), or
    None when it starts with another word."""
    first = next((token for token in found if token[1] != "symbol" or token[2] != "("), None)
    if first is None or first[1] != "word":
        return None
    if first[2] != "with":
        return first[2]
    for depth, kind, text in found:
        if depth == 0 and kind == "word" and text in QUERY_KINDS | WRITE_KINDS:
            return text
    return None


def order_keys(sql, found=None):
    """The outer `ORDER BY` keys of `sql`: a 1-based position, a column
    name, or the key expression's tokens (without their depth)."""
    found = sql_tokens(sql) if found is None else found
    start = None
    for at in range(len(found) - 1):
        if (found[at][0] == 0 and found[at][1:] == ("word", "order")
                and found[at + 1][0] == 0 and found[at + 1][1:] == ("word", "by")):
            start = at + 2
    if start is None:
        return None
    keys = []
    item = []
    for depth, kind, text in found[start:] + [(0, "symbol", ";")]:
        ends_clause = depth == 0 and ((kind == "word" and text in ORDER_END)
                                      or (kind == "symbol" and text == ";"))
        if ends_clause or (depth == 0 and kind == "symbol" and text == ","):
            plain = []
            for token in item:
                if token[0] == 0 and token[1] == "word" and token[2] in KEY_MODIFIERS:
                    break
                plain.append(token)
            if len(plain) == 1 and plain[0][1] == "number" and plain[0][2].isdigit():
                keys.append(int(plain[0][2]))
            elif len(plain) == 1 and plain[0][1] in ("word", "quoted"):
                keys.append(plain[0][2])
            else:
                keys.append(tuple(token[1:] for token in plain))
            item = []
            if ends_clause:
                break
        else:
            item.append((depth, kind, text))
    return keys


def row_order(sql):
    """`sql`'s [`RowOrder`], or None when its rows compare exactly: it is not
    a query or a write returning rows (`EXPLAIN`, `SHOW`, `FETCH`, ...)."""
    found = sql_tokens(sql)
    kind = main_statement(found)
    if kind not in QUERY_KINDS | WRITE_KINDS:
        return None
    outer = [text for depth, token_kind, text in found if depth == 0 and token_kind == "word"]
    with_ties = any(first == "with" and second == "ties" for first, second in zip(outer, outer[1:]))
    limited = ("limit" in outer or "fetch" in outer) and not with_ties
    offset = "offset" in outer
    # An ORDER BY in a write orders the rows it reads, not the rows it returns.
    keys = None if kind in WRITE_KINDS else order_keys(sql, found)
    return RowOrder(None if keys is None else tuple(keys), limited, offset)


def select_items(sql):
    """The outer select list's items as (tokens, alias), or None when the
    main statement has no select list; a `*` item is ("*",) tokens."""
    found = sql_tokens(sql)
    start = None
    for at, (depth, kind, text) in enumerate(found):
        if depth == 0 and kind == "word" and text == "select":
            start = at + 1
            break
    if start is None:
        return None
    at = start
    if at < len(found) and found[at][1:] in (("word", "distinct"), ("word", "all")):
        at += 1
        if found[at - 1][2] == "distinct" and at < len(found) and found[at][1:] == ("word", "on"):
            at += 1
            depth = found[at][0]
            at += 1
            while at < len(found) and found[at][0] > depth:
                at += 1
            at += 1
    items = []
    item = []
    for depth, kind, text in found[at:] + [(0, "symbol", ";")]:
        if depth == 0 and ((kind == "word" and text in SELECT_LIST_END)
                           or (kind == "symbol" and text in (",", ";"))):
            tokens = tuple(token[1:] for token in item)
            alias = None
            if len(tokens) >= 3 and tokens[-2] == ("word", "as") and tokens[-1][0] in ("word", "quoted"):
                alias = tokens[-1][1]
                tokens = tokens[:-2]
            items.append((tokens, alias))
            item = []
            if kind != "symbol" or text != ",":
                break
        else:
            item.append((depth, kind, text))
    return items


def key_columns(sql, keys, names):
    """The output column index of each ORDER BY key, given the result's
    column `names`, or None when a key is not an output column: positions,
    names that match exactly one column, and expressions written as a select
    list item (before any `*`) resolve."""
    items = select_items(sql)
    columns = []
    for key in keys:
        if isinstance(key, int):
            if not 1 <= key <= len(names):
                return None
            columns.append(key - 1)
        elif isinstance(key, str) and list(names).count(key) == 1:
            columns.append(list(names).index(key))
        elif items is not None and len(items) == len(names):
            matches = [index for index, (tokens, _) in enumerate(items)
                       if tokens == (key if isinstance(key, tuple) else (("word", key),))]
            if len(matches) != 1 or any(tokens == (("symbol", "*"),) or tokens[-1:] == (("symbol", "*"),)
                                        for tokens, _ in items[:matches[0]]):
                return None
            columns.append(matches[0])
        else:
            return None
    return columns


def unlimited(sql):
    """`sql` without its outer LIMIT, OFFSET and FETCH FIRST clauses, for a
    read-only query, else None: the rows a limited result must come from."""
    found = sql_tokens(sql)
    if main_statement(found) not in QUERY_KINDS:
        return None
    words = {text for _, kind, text in found if kind == "word"}
    if words & (WRITE_KINDS | {"nextval", "setval", "for", "into", "random"}):
        return None
    # Cut at the first outer LIMIT, OFFSET or FETCH: each runs to the end
    # but for another of them.
    pattern = re.compile(r"\b(limit|offset|fetch)\b", re.IGNORECASE)
    depth_zero = {text for depth, kind, text in found if depth == 0 and kind == "word"}
    if not depth_zero & {"limit", "offset", "fetch"}:
        return None
    # Find the clause in the text at depth zero, outside quotes and comments.
    depth = 0
    index = 0
    quote = None
    while index < len(sql):
        char = sql[index]
        if quote:
            if char == quote:
                quote = None
        elif char in "'\"":
            quote = char
        elif sql.startswith("--", index) or sql.startswith("/*", index):
            return None
        elif char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
        elif depth == 0 and (match := pattern.match(sql, index)) and (
                index == 0 or not (sql[index - 1].isalnum() or sql[index - 1] == "_")):
            return sql[:index].rstrip() + (";" if sql.rstrip().endswith(";") else "")
        index += 1
    return None


def cell_key(value):
    """Produce a collision-free comparison key for a decoded wire value."""
    if value is None:
        return ("null",)
    if isinstance(value, (bytes, bytearray, memoryview)):
        return ("bytes", bytes(value))
    if isinstance(value, (datetime.datetime, datetime.date, datetime.time)):
        # psycopg may materialize the identical UTC wire value with either
        # datetime.timezone.utc or ZoneInfo("Etc/UTC"). The temporal value,
        # not the client-side timezone object's implementation, is observable.
        return (type(value).__module__, type(value).__qualname__, value.isoformat())
    if isinstance(value, tuple):
        return ("tuple", tuple(cell_key(item) for item in value))
    if isinstance(value, list):
        return ("list", tuple(cell_key(item) for item in value))
    return (type(value).__module__, type(value).__qualname__, repr(value))


def rows_key(rows, ordered):
    """Compare rows exactly when order is specified, otherwise as a multiset."""
    if rows is None:
        return None
    result = [tuple(cell_key(value) for value in row) for row in rows]
    if not ordered:
        result.sort(key=repr)
    return result


MATCH = "match"
DIFFER = "differ"
# The rows agree as far as the two results can tell; the caller must check
# that each returned row exists in the reference's unlimited result.
CHECK_EXISTENCE = "check existence"


def tie_runs(rows, columns):
    """`rows` split into runs of equal `columns` cells."""
    runs = []
    for row in rows:
        key = tuple(cell_key(row[column]) for column in columns)
        if runs and runs[-1][0] == key:
            runs[-1][1].append(row)
        else:
            runs.append((key, [row]))
    return runs


def compare_rows(sql, names, reference, rows, *, unresolved_keys="exact"):
    """Whether `rows` agree with `reference` as SQL orders `sql`'s result
    (see the module comment): MATCH, DIFFER, or CHECK_EXISTENCE.
    `unresolved_keys` is "exact" or "multiset": how rows under an ORDER BY
    whose keys are not output columns compare."""
    if reference is None or rows is None:
        return MATCH if reference is None and rows is None else DIFFER
    order = row_order(sql)
    if order is None:
        return MATCH if rows_key(reference, True) == rows_key(rows, True) else DIFFER
    if order.keys is None:
        if rows_key(reference, False) == rows_key(rows, False):
            return MATCH
        if order.limited or order.offset:
            return CHECK_EXISTENCE if len(reference) == len(rows) else DIFFER
        return DIFFER
    columns = key_columns(sql, order.keys, names)
    if columns is None:
        ordered = unresolved_keys == "exact"
        return MATCH if rows_key(reference, ordered) == rows_key(rows, ordered) else DIFFER
    expected = tie_runs(reference, columns)
    actual = tie_runs(rows, columns)
    if [(key, len(run)) for key, run in expected] != [(key, len(run)) for key, run in actual]:
        return DIFFER
    result = MATCH
    for at, ((_, first), (_, second)) in enumerate(zip(expected, actual)):
        if rows_key(first, False) == rows_key(second, False):
            continue
        cut = (order.limited and at == len(expected) - 1) or (order.offset and at == 0)
        if not cut:
            return DIFFER
        result = CHECK_EXISTENCE
    return result


def rows_exist(full, rows):
    """Whether each of `rows` is a distinct row of the multiset `full`."""
    remaining = {}
    for row in full:
        key = repr(tuple(cell_key(value) for value in row))
        remaining[key] = remaining.get(key, 0) + 1
    for row in rows:
        key = repr(tuple(cell_key(value) for value in row))
        if remaining.get(key, 0) == 0:
            return False
        remaining[key] -= 1
    return True


def rows_agree(sql, names, reference, rows, run_reference, *, unresolved_keys="exact"):
    """Whether `rows` agree with the `reference` rows of `sql` (see
    [`compare_rows`]); `run_reference(query)` runs a query on the reference
    and returns its rows, or None when it fails, for the existence check of
    a limited result."""
    verdict = compare_rows(sql, names, reference, rows, unresolved_keys=unresolved_keys)
    if verdict != CHECK_EXISTENCE:
        return verdict == MATCH
    whole = unlimited(sql)
    if whole is None:
        return False
    full = run_reference(whole)
    return full is not None and rows_exist(full, rows)


class ResultDiffTests(unittest.TestCase):
    def test_outer_order_by_ignores_quoted_and_nested_words(self):
        self.assertTrue(has_outer_order_by("SELECT 'order by' FROM data ORDER BY id"))
        self.assertTrue(has_outer_order_by("SELECT * FROM data -- order by\nORDER BY id"))
        self.assertFalse(has_outer_order_by("SELECT row_number() OVER (ORDER BY id) FROM data"))
        self.assertFalse(has_outer_order_by("SELECT * FROM (SELECT * FROM data ORDER BY id) AS nested"))

    def test_ordered_rows_preserve_order(self):
        first = [(1,), (2,)]
        second = [(2,), (1,)]
        self.assertNotEqual(rows_key(first, ordered=True), rows_key(second, ordered=True))
        self.assertEqual(rows_key(first, ordered=False), rows_key(second, ordered=False))

    def test_cell_keys_preserve_null_type_and_bytes_identity(self):
        self.assertNotEqual(cell_key(None), cell_key("None"))
        self.assertNotEqual(cell_key(1), cell_key("1"))
        self.assertNotEqual(cell_key(b"x"), cell_key("x"))

    def test_temporal_keys_ignore_equivalent_timezone_implementation(self):
        plain_utc = datetime.datetime(2020, 1, 1, tzinfo=datetime.timezone.utc)
        class EquivalentUtc(datetime.tzinfo):
            def utcoffset(self, value):
                return datetime.timedelta(0)
            def dst(self, value):
                return datetime.timedelta(0)
        alternate_utc = datetime.datetime(2020, 1, 1, tzinfo=EquivalentUtc())
        self.assertEqual(cell_key(plain_utc), cell_key(alternate_utc))

    def test_tie_groups_compare_as_multisets_and_keys_in_order(self):
        sql = "SELECT k, v FROM t ORDER BY k"
        reference = [(1, "a"), (1, "b"), (2, "c")]
        self.assertEqual(compare_rows(sql, ("k", "v"), reference, [(1, "b"), (1, "a"), (2, "c")]), MATCH)
        self.assertEqual(compare_rows(sql, ("k", "v"), reference, [(2, "c"), (1, "a"), (1, "b")]), DIFFER)
        self.assertEqual(compare_rows(sql, ("k", "v"), reference, [(1, "a"), (1, "c"), (2, "b")]), DIFFER)

    def test_expression_keys_resolve_through_the_select_list(self):
        sql = "SELECT lower(v), k + 1 AS n FROM t ORDER BY k + 1 DESC, lower(v)"
        self.assertEqual(key_columns(sql, row_order(sql).keys, ("lower", "n")), [1, 0])
        sql = "SELECT *, k + 1 FROM t ORDER BY k + 1"
        self.assertIsNone(key_columns(sql, row_order(sql).keys, ("k", "?column?")))
        sql = "SELECT k FROM t ORDER BY v"
        self.assertIsNone(key_columns(sql, row_order(sql).keys, ("k",)))

    def test_limits_compare_counts_and_ask_for_existence(self):
        sql = "SELECT k FROM t LIMIT 2"
        self.assertEqual(compare_rows(sql, ("k",), [(1,), (2,)], [(3,), (1,)]), CHECK_EXISTENCE)
        self.assertEqual(compare_rows(sql, ("k",), [(1,), (2,)], [(3,)]), DIFFER)
        sql = "SELECT k, v FROM t ORDER BY k LIMIT 3"
        reference = [(1, "a"), (2, "b"), (2, "c")]
        self.assertEqual(compare_rows(sql, ("k", "v"), reference, [(1, "a"), (2, "d"), (2, "b")]),
                         CHECK_EXISTENCE)
        self.assertEqual(compare_rows(sql, ("k", "v"), [(1, "a"), (1, "b"), (2, "c")],
                                      [(1, "a"), (1, "d"), (2, "c")]), DIFFER)
        sql = "SELECT k, v FROM t ORDER BY k FETCH FIRST 3 ROWS WITH TIES"
        self.assertEqual(compare_rows(sql, ("k", "v"), reference, [(1, "a"), (2, "d"), (2, "b")]),
                         DIFFER)
        self.assertTrue(rows_exist([(1,), (2,), (2,)], [(2,), (2,)]))
        self.assertFalse(rows_exist([(1,), (2,)], [(2,), (2,)]))

    def test_unlimited_removes_only_an_outer_clause_of_a_read_only_query(self):
        self.assertEqual(unlimited("SELECT a FROM (SELECT a FROM t LIMIT 3) s LIMIT 1 OFFSET 2;"),
                         "SELECT a FROM (SELECT a FROM t LIMIT 3) s;")
        self.assertIsNone(unlimited("SELECT nextval('s') FROM t LIMIT 1"))
        self.assertIsNone(unlimited("SELECT a FROM t"))
        self.assertIsNone(unlimited("SELECT a FROM t LIMIT 1 FOR UPDATE"))

    def test_returning_rows_are_unordered_whatever_the_write_reads(self):
        sql = "INSERT INTO t SELECT a FROM s ORDER BY a RETURNING a"
        self.assertEqual(row_order(sql), RowOrder(None, False, False))
        self.assertEqual(compare_rows(sql, ("a",), [(1,), (2,)], [(2,), (1,)]), MATCH)


if __name__ == "__main__":
    unittest.main()
