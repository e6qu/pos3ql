"""Compare psql result tables whose row order SQL leaves unspecified as sets.

Row order is part of pos3ql's public interface only under an outer
`ORDER BY` (see PLAN.md, "The public interface"). A psql transcript prints
each result as an aligned table after the statement's echo (`psql -e`). This
module finds each table, finds the statement that produced it from the
source script, and sorts the table's records when that statement is a query
or `RETURNING` write without an outer `ORDER BY`. Under an outer `ORDER BY`
whose every key is an output column (a position, or a bare name that matches
exactly one column heading), records with equal key cells may come in either
order, so each such run of records is sorted. Every other table stays byte
for byte: `EXPLAIN`, `SHOW`, `FETCH`, meta-command output, `ORDER BY` keys
that are expressions or input columns, any table whose statement cannot be
identified, and any table whose records cannot be delimited.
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


def tokens(sql):
    """`sql`'s tokens as (depth, kind, text): kind is `word`, `quoted` (a
    double-quoted identifier, unescaped), `number`, `string` or `symbol`.
    Comments and whitespace are dropped."""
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


ORDER_END = frozenset(("limit", "offset", "fetch", "for"))
KEY_MODIFIERS = frozenset(("asc", "desc", "nulls", "using", "collate"))


def order_keys(statement):
    """The outer `ORDER BY` keys of `statement` as output columns: a 1-based
    position or a column name, or None for a key that is anything else."""
    found = tokens(statement)
    start = None
    for at in range(len(found) - 1):
        if (found[at][0] == 0 and found[at][1:] == ("word", "order")
                and found[at + 1][0] == 0 and found[at + 1][1:] == ("word", "by")):
            start = at + 2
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
                keys.append(None)
            item = []
            if ends_clause:
                break
        else:
            item.append((depth, kind, text))
    return keys


def classify(statement):
    """How a statement's result rows compare: `True` as a set, a list of
    `ORDER BY` keys to compare tied runs as sets, or None for exactly."""
    match = FIRST_WORD.match(statement)
    if match is None or match.group(0).lower() not in UNORDERED_KINDS:
        return None
    if not has_outer_order_by(statement):
        return True
    keys = order_keys(statement)
    return keys if keys and None not in keys else None


def statement_index(source):
    """Each echoed statement of `source`, whitespace collapsed, with whether
    its rows are unordered; the longest echo's length bounds a search."""
    entries = {}
    for _, statement, _ in split_sql(source).statements:
        echo = collapse(echoed_statement(statement))
        if echo:
            # Two statements with the same text classify the same way.
            entries[echo] = classify(echoed_statement(statement))
    return entries, max((len(echo) for echo in entries), default=0)


def statement_before(lines, header, entries, longest):
    """The source statement whose echo ends right before line `header`.

    Returns its classification (see `classify`), or None when no statement's echo is a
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


def key_columns(keys, header, separator):
    """Column indexes of `keys` in a table, or None when a key names no
    single output column."""
    names = [cell_text(header, span).strip() for span in column_spans(separator)]
    columns = []
    for key in keys:
        if isinstance(key, int):
            if not 1 <= key <= len(names):
                return None
            columns.append(key - 1)
        elif names.count(key) == 1:
            columns.append(names.index(key))
        else:
            return None
    return columns


def sort_ties(grouped, columns, separator):
    """`grouped` with each run of records whose key cells are equal sorted."""
    spans = column_spans(separator)

    # A span's last position holds only padding or the continuation `+`.
    def key(record):
        return tuple(tuple(cell_text(line, (spans[column][0], spans[column][1] - 1)).strip()
                           for line in record) for column in columns)
    result = []
    run = []
    for record in grouped:
        if run and key(run[0]) != key(record):
            result.extend(sorted(run))
            run = []
        run.append(record)
    result.extend(sorted(run))
    return result


def sort_unordered_tables(stdout, source):
    """`stdout` with the records of each unordered result table sorted, and
    tied records of each ordered one."""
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
        how = (statement_before(lines, at - 1, entries, longest)
               if grouped is not None and len(grouped) == count and header_fits else None)
        if how is True:
            result[at + 1:footer] = [line for record in sorted(grouped) for line in record]
        elif how is not None:
            columns = key_columns(how, lines[at - 1], separator)
            if columns is not None:
                result[at + 1:footer] = [line for record in sort_ties(grouped, columns, separator)
                                         for line in record]
        at = footer + 1
    return "\n".join(result)
