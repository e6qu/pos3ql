"""Compare psql result tables whose row order SQL leaves unspecified as sets.

Row order is part of pos3ql's public interface only under an outer
`ORDER BY` (see PLAN.md, "The public interface"). A psql transcript prints
each result as an aligned table after the statement's echo (`psql -e`). This
module finds each table, finds the statement that produced it from the
source script, and sorts the table's records when that statement is a query
or `RETURNING` write without an outer `ORDER BY`. Every other table stays
byte for byte: `EXPLAIN`, `SHOW`, `FETCH`, meta-command output, any table
whose statement cannot be identified, and any table whose records cannot be
delimited. Equal-key rows under `ORDER BY` are still compared in order.
"""

import re
import sys
import unicodedata
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from result_diff import has_outer_order_by
from sql_script import split_sql


SEPARATOR = re.compile(r"-+(?:\+-+)*")
FOOTER = re.compile(r"\([0-9]+ rows?\)")
# Statements whose rows SQL returns in no specified order unless an outer
# ORDER BY says otherwise. `WITH` covers queries and data-modifying writes.
UNORDERED_KINDS = frozenset(("select", "values", "table", "with",
                             "insert", "update", "delete", "merge"))
FIRST_WORD = re.compile(r"[A-Za-z_]+")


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


def is_unordered(statement):
    match = FIRST_WORD.match(statement)
    return (match is not None and match.group(0).lower() in UNORDERED_KINDS
            and not has_outer_order_by(statement))


def statement_index(source):
    """Each echoed statement of `source`, whitespace collapsed, with whether
    its rows are unordered; the longest echo's length bounds a search."""
    entries = {}
    for _, statement, _ in split_sql(source).statements:
        echo = collapse(echoed_statement(statement))
        if echo:
            # Two statements with the same text classify the same way.
            entries[echo] = is_unordered(echoed_statement(statement))
    return entries, max((len(echo) for echo in entries), default=0)


def statement_before(lines, header, entries, longest):
    """The source statement whose echo ends right before line `header`.

    Returns its classification, or None when no statement's echo is a
    suffix of the preceding text (psql interpolated a variable, or the table
    came from a meta-command); the longest matching echo wins.
    """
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
    for echo, unordered in entries.items():
        if text.endswith(echo) and (len(text) == len(echo) or text[-len(echo) - 1] == " "):
            if best is None or len(echo) > len(best[0]):
                best = (echo, unordered)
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


def sort_unordered_tables(stdout, source):
    """`stdout` with the records of each unordered result table sorted."""
    entries, longest = statement_index(source)
    lines = stdout.split("\n")
    result = list(lines)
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
        rows = lines[at + 1:footer]
        grouped = records(rows, separator)
        count = int(lines[footer][1:].split(" ", 1)[0])
        header_fits = all(char_at_column(lines[at - 1], boundary) == "|"
                          for boundary in (index for index, char in enumerate(separator)
                                           if char == "+"))
        if (grouped is not None and len(grouped) == count and header_fits
                and statement_before(lines, at - 1, entries, longest)):
            result[at + 1:footer] = [line for record in sorted(grouped) for line in record]
        at = footer + 1
    return "\n".join(result)
