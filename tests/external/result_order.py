"""Normalize psql result tables to what SQL and PostgreSQL's interface specify.

A psql transcript prints each result as an aligned table after the
statement's echo (`psql -e`). This module finds each table, finds the
statement that produced it from the source script, and rewrites the table
so that both servers' transcripts compare only the public interface (see
PLAN.md, "The public interface", and `result_diff`):

- A query or `RETURNING` write without an outer `ORDER BY` has its records
  sorted: its rows compare as a multiset.
- Under an outer `ORDER BY` whose keys are output columns (a position, a
  name matching one column heading, or an expression written as a select
  list item), each run of records with equal key cells is sorted.
- When an outer `LIMIT`, `FETCH FIRST` or `OFFSET` keeps only some rows of
  a query without `ORDER BY`, its records are replaced by their count and
  whether each is a row of the same query run without the clause, which
  `derive_source` adds to the script right after it and whose own result
  compares as a multiset. Under an `ORDER BY`, the tie group such a clause
  cuts compares by its keys and count.
- An `EXPLAIN` result (a single `QUERY PLAN` column) is replaced by whether
  it has PostgreSQL's format (`explain_format`): plans and their figures
  are pos3ql's own.

Every other table stays byte for byte: `SHOW`, `FETCH`, meta-command output,
`ORDER BY` keys that are not output columns, any table whose statement
cannot be identified, and any table whose records cannot be delimited.
"""

import re
import sys
import unicodedata
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import explain_format
from result_diff import key_columns as resolve_key_columns, main_statement, row_order, sql_tokens
from result_diff import unlimited
from sql_script import split_sql


SEPARATOR = re.compile(r"-+(?:\+-+)*")
FOOTER = re.compile(r"\([0-9]+ rows?\)")
# A statement the script adds after a limited query, on the same line so
# every source position stays where it was.
UNLIMITED_MARK = "/* pos3ql: the rows the query above keeps some of */ "


def echoed_statement(statement):
    """The text psql echoes for `statement` as `split_sql` returns it.

    psql drops whitespace, `--` comments and meta-command lines that come
    before a statement's first token; everything after it is echoed.
    """
    lines = statement.split("\n")
    while lines:
        first = lines[0].strip()
        if first == "" or first.startswith("--") or first.startswith("\\"):
            lines.pop(0)
        else:
            break
    return "\n".join(lines)


def collapse(text):
    return " ".join(text.split())


TRANSACTION_START = ("begin", "start")
TRANSACTION_END = ("commit", "end", "rollback", "abort")


def derive_source(source):
    """`source` with each limited read-only query without `ORDER BY` outside a
    transaction block followed, on its last line, by the same query without
    the limit: the rows a limited result must come from. An error from the
    added query cannot abort a transaction there."""
    pieces = []
    at = 0
    in_transaction = False
    for _, statement, _ in split_sql(source).statements:
        start = source.find(statement, at)
        if start < 0:
            raise ValueError("a statement of the script is not in its source")
        end = start + len(statement)
        pieces.append(source[at:end])
        at = end
        echoed = echoed_statement(statement)
        words = [text for _, kind, text in sql_tokens(echoed)[:3] if kind == "word"]
        first = words[0] if words else ""
        if first in TRANSACTION_START and words[1:2] != ["transaction"] or first == "start":
            in_transaction = True
        elif first in TRANSACTION_END and not (first == "rollback" and "to" in words):
            in_transaction = False
        elif first == "prepare" and words[1:2] == ["transaction"]:
            in_transaction = False
        order = row_order(echoed)
        if (in_transaction or order is None or order.keys is not None
                or not (order.limited or order.offset)):
            continue
        whole = unlimited(echoed)
        if whole is not None and "recursive" not in {text for _, _, text in sql_tokens(echoed)}:
            pieces.append(" " + UNLIMITED_MARK + collapse(whole).rstrip(";") + ";")
    pieces.append(source[at:])
    return "".join(pieces)


def statement_index(source):
    """Each echoed statement of `source`, whitespace collapsed, mapped to its
    text; the longest echo's length bounds a search."""
    entries = {}
    for _, statement, _ in split_sql(source).statements:
        echo = collapse(echoed_statement(statement))
        if echo:
            entries[echo] = echoed_statement(statement)
    return entries, max((len(echo) for echo in entries), default=0)


def statement_before(lines, header, entries, longest):
    """The source statement whose echo ends right before line `header`, or
    None when no statement's echo is a suffix of the preceding text (psql
    interpolated a variable, or the table came from a meta-command); the
    longest matching echo wins."""
    tail = []
    length = 0
    at = header - 1
    # Measured as collapsed, as the echoes are: indentation does not count.
    while at >= 0 and length <= longest + 1:
        tail.insert(0, lines[at])
        length += len(collapse(lines[at])) + 1
        at -= 1
    text = collapse("\n".join(tail))
    best = None
    for echo, statement in entries.items():
        if text.endswith(echo) and (len(text) == len(echo) or text[-len(echo) - 1] == " "):
            if best is None or len(echo) > len(best[0]):
                best = (echo, statement)
    return None if best is None else best[1]


def display_columns(line):
    """The display column at which each character of `line` starts, and the
    line's display width, as psql measures them (wide characters take two
    columns, combining marks none)."""
    starts = []
    column = 0
    for char in line:
        starts.append(column)
        if unicodedata.combining(char):
            continue
        column += 2 if unicodedata.east_asian_width(char) in ("W", "F") else 1
    return starts, column


def char_at_column(line, column):
    starts, width = display_columns(line)
    if column >= width:
        return None
    for index, start in enumerate(starts):
        if start == column:
            return line[index]
    return None


def records(rows, separator):
    """`rows` grouped into records, or None when the layout is not the one
    aligned output gives.

    A cell whose value continues on the next line ends with a `+` in its
    trailing padding position, which a value never fills: just before an
    inner column's `|`, or the separator's last position.
    """
    boundaries = [index for index, char in enumerate(separator) if char == "+"]
    width = len(separator)
    grouped = []
    current = []
    for row in rows:
        if (not row.startswith(" ") and row != "") or display_columns(row)[1] > width:
            return None
        if any(char_at_column(row, boundary) not in ("|", None) for boundary in boundaries):
            return None
        current.append(row)
        continues = any(char_at_column(row, boundary - 1) == "+" for boundary in boundaries)
        continues = continues or char_at_column(row, width - 1) == "+"
        if not continues:
            grouped.append(current)
            current = []
    if current:
        return None
    return grouped


def column_spans(separator):
    """Each column's display span, padding included, from the separator."""
    spans = []
    start = 0
    for index, char in enumerate(separator + "+"):
        if char == "+":
            spans.append((start, index))
            start = index + 1
    return spans


def cell_text(line, span):
    """The text of `line` within display columns `span`."""
    starts, _ = display_columns(line)
    begin, end = span
    return "".join(char for char, start in zip(line, starts) if begin <= start < end)


def record_cells(record, spans):
    """Each cell's value in `record`, its lines joined: a span's last
    position holds only padding or the continuation `+`."""
    return tuple("\n".join(cell_text(line, (span[0], span[1] - 1)).strip() for line in record)
                 for span in spans)


def tie_runs(grouped, columns, spans):
    """`grouped` split into runs of records whose key cells are equal."""
    runs = []
    for record in grouped:
        key = tuple(record_cells(record, spans)[column] for column in columns)
        if runs and runs[-1][0] == key:
            runs[-1][1].append(record)
        else:
            runs.append((key, [record]))
    return runs


def kept_rows(cells, whole):
    """How limited rows `cells` compare: their count, and whether each is a
    distinct row of the unlimited result's cells `whole` (None when that
    result is missing)."""
    if whole is None:
        return f"{len(cells)} rows kept; the unlimited query returned no rows to check them"
    remaining = list(whole)
    for row in cells:
        if row not in remaining:
            return f"{len(cells)} rows kept; not all in the unlimited result: {row!r}"
        remaining.remove(row)
    return f"{len(cells)} rows kept, each a row of the unlimited result"


class Table:
    """One aligned result table: the line numbers of its heading, separator
    and footer, and its records."""

    def __init__(self, lines, separator_at, footer_at, grouped):
        self.heading = separator_at - 1
        self.separator = separator_at
        self.footer = footer_at
        self.grouped = grouped
        self.spans = column_spans(lines[separator_at])
        self.names = [cell_text(lines[self.heading], span).strip() for span in self.spans]

    def cells(self):
        return [record_cells(record, self.spans) for record in self.grouped]


def find_tables(lines):
    """Every aligned table of `lines`, with None records when they cannot be
    delimited."""
    tables = []
    at = 1
    while at < len(lines):
        separator = lines[at]
        if not SEPARATOR.fullmatch(separator) or not lines[at - 1].startswith(" "):
            at += 1
            continue
        footer = at + 1
        while footer < len(lines) and not FOOTER.fullmatch(lines[footer]):
            footer += 1
        if footer == len(lines):
            break
        grouped = records(lines[at + 1:footer], separator)
        count = int(lines[footer][1:].split(" ", 1)[0])
        header_fits = all(char_at_column(lines[at - 1], boundary) == "|"
                          for boundary in (index for index, char in enumerate(separator)
                                           if char == "+"))
        if grouped is None or len(grouped) != count or not header_fits:
            grouped = None
        tables.append(Table(lines, at, footer, grouped))
        at = footer + 1
    return tables


def explain_lines(table):
    """`table` replaced by whether its plan has PostgreSQL's format."""
    # A plan line keeps its indentation: psql pads a left-aligned text
    # value with one space.
    span = table.spans[0]
    values = ["\n".join(cell_text(line, (span[0] + 1, span[1] - 1)).rstrip() for line in record)
              for record in table.grouped]
    kind, error = explain_format.check(values)
    if error is None:
        return [f"QUERY PLAN ({kind}): in PostgreSQL's format"]
    return [f"QUERY PLAN ({kind}): not in PostgreSQL's format at {error}"]


def canonical(table, cells):
    """`table`'s heading and its records `cells` without psql's alignment,
    which depends on every value of a column: the lines of a table whose
    rows the two servers may choose differently."""
    def line(values):
        return " | ".join(value.replace("\n", "\\n") for value in values)
    return [line(table.names), "---"] + [cell if isinstance(cell, str) else line(cell)
                                         for cell in cells]


def normalize_tables(stdout, source):
    """`stdout` with each table rewritten as the module comment says."""
    entries, longest = statement_index(source)
    lines = stdout.split("\n")
    tables = find_tables(lines)
    replacements = []
    for index, table in enumerate(tables):
        if table.grouped is None:
            continue
        if table.names == ["QUERY PLAN"]:
            replacements.append((table.heading, table.footer + 1, explain_lines(table)))
            continue
        statement = statement_before(lines, table.heading, entries, longest)
        order = None if statement is None else row_order(statement)
        if order is None:
            continue
        whole = None
        if order.keys is None and (order.limited or order.offset) and index + 1 < len(tables):
            following = tables[index + 1]
            added = statement_before(lines, following.heading, entries, longest)
            expected = unlimited(statement)
            if (following.grouped is not None and added is not None and expected is not None
                    and collapse(added) == collapse(UNLIMITED_MARK + expected.rstrip(";") + ";")):
                whole = following.cells()
        replacement = normalized_records(table, statement, order, whole)
        if replacement is not None:
            replacements.append(replacement)
    result = list(lines)
    for start, end, replacement in reversed(replacements):
        result[start:end] = replacement
    return "\n".join(result)


def normalized_records(table, statement, order, whole):
    """`(start, end, lines)`: the lines `table`'s lines `start..end` compare
    as, or None to keep it exact."""
    if order.keys is None:
        if order.limited or order.offset:
            return table.heading, table.footer, canonical(table, [kept_rows(table.cells(), whole)])
        return (table.separator + 1, table.footer,
                [line for record in sorted(table.grouped) for line in record])
    columns = resolve_key_columns(statement, order.keys, table.names)
    if columns is None:
        return None
    runs = tie_runs(table.grouped, columns, table.spans)
    cut = [(order.limited and at == len(runs) - 1) or (order.offset and at == 0)
           for at in range(len(runs))]
    if not any(flag and len(run) > 1 for flag, (_, run) in zip(cut, runs)):
        return (table.separator + 1, table.footer,
                [line for _, run in runs for record in sorted(run) for line in record])
    cells = []
    for flag, (key, run) in zip(cut, runs):
        run_cells = sorted(record_cells(record, table.spans) for record in run)
        if flag and len(run) > 1:
            cells.append(f"tie group {list(key)!r}: {len(run)} rows kept")
        else:
            cells.extend(run_cells)
    return table.heading, table.footer, canonical(table, cells)


def main():
    if len(sys.argv) != 3:
        sys.exit("usage: result_order.py SOURCE DERIVED: write SOURCE with each limited query's "
                 "unlimited rows added")
    source = Path(sys.argv[1]).read_bytes().decode("utf-8", errors="surrogateescape")
    Path(sys.argv[2]).write_bytes(derive_source(source).encode("utf-8", errors="surrogateescape"))


if __name__ == "__main__":
    main()
