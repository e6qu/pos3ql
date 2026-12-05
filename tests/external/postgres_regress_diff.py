#!/usr/bin/env python3
"""Run pinned PostgreSQL regression SQL against PostgreSQL and pos3ql.

The upstream files stay unmodified under vendor/.  This runner splits their
SQL at lexical boundaries, executes each statement against both engines, and
compares SQLSTATE, command status, result shape, and values as SQL orders them
(`result_diff.rows_agree`): heap order and tied rows are not promised.
"""

import argparse
import pathlib
import re
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import explain_format
from result_diff import rows_agree
from sql_script import split_sql

try:
    import psycopg
except ImportError:
    psycopg = None



def read_upstream(path, first_line, last_line):
    lines = pathlib.Path(path).read_text(encoding="utf-8").splitlines(keepends=True)
    if first_line < 1 or (last_line and last_line < first_line):
        raise ValueError(f"invalid source range {first_line}..{last_line} for {path}")
    if last_line:
        lines = lines[:last_line]
    lines = lines[first_line - 1:]
    # Preserve upstream line numbers in diagnostics even when the executable
    # manifest deliberately starts at a later statement boundary.
    kept = ["\n"] * (first_line - 1)
    in_copy = False
    for number, line in enumerate(lines, first_line):
        if in_copy:
            kept.append(line)
            if line.strip() == "\\.":
                in_copy = False
            continue
        if re.search(r"\bCOPY\b[\s\S]*\bFROM\s+stdin\s*;\s*$", line,
                     re.IGNORECASE):
            in_copy = True
            kept.append(line)
            continue
        if line.lstrip().startswith("\\"):
            command = line.lstrip().split(None, 1)[0]
            # These only change psql's display or describe a relation; neither
            # changes the SQL session exercised by the differential runner.
            if command not in {"\\pset", "\\x", "\\d"}:
                raise ValueError(f"{path}:{number}: unsupported psql command {command}")
            kept.append("\n")
        else:
            kept.append(line)
    return "".join(kept)


def run_one(cursor, sql, copy_data=None):
    try:
        if copy_data is None:
            cursor.execute(sql)
        else:
            with cursor.copy(sql) as copy:
                copy.write(copy_data.encode())
        status = cursor.statusmessage
        if cursor.description is None:
            return ("ok", status, None, None)
        names = tuple(column.name for column in cursor.description)
        return ("ok", status, names, cursor.fetchall())
    except Exception as error:
        state = getattr(error, "sqlstate", None) or "XXXXX"
        return ("err", state, str(error))


def results_match(postgres, pos3ql, sql, reference):
    """Whether two results agree; `reference` is a cursor on PostgreSQL for
    the existence check of a limited result's rows."""
    if postgres[0] == "err" or pos3ql[0] == "err":
        return postgres[0] == pos3ql[0] and postgres[1] == pos3ql[1]
    if postgres[1] != pos3ql[1] or postgres[2] != pos3ql[2]:
        return False
    if postgres[2] == ("QUERY PLAN",):
        # A plan and its figures are pos3ql's own; its format is PostgreSQL's.
        return explain_format.check([row[0] for row in pos3ql[3]])[1] is None

    def run_reference(query):
        result = run_one(reference, query)
        return result[3] if result[0] == "ok" else None
    return rows_agree(sql, postgres[2] or (), postgres[3], pos3ql[3], run_reference)


def summarize(result):
    if result[0] == "err":
        return f"ERROR {result[1]} {result[2].replace(chr(10), ' ')[:180]}"
    if result[3] is None:
        return result[1]
    return f"{result[1]} columns={result[2]!r} rows={result[3][:4]!r}"


def manifest_entries(path):
    entries = []
    ranges = {}
    for number, raw in enumerate(pathlib.Path(path).read_text().splitlines(), 1):
        if not raw or raw.startswith("#"):
            continue
        try:
            filename, first_line, last_line = raw.split("\t")
            first_line = int(first_line)
            last_line = int(last_line)
        except ValueError as error:
            raise ValueError(
                f"{path}:{number}: expected PATH<TAB>FIRST_LINE<TAB>LAST_LINE"
            ) from error
        if first_line < 1 or (last_line and last_line < first_line):
            raise ValueError(f"{path}:{number}: invalid range {first_line}..{last_line}")
        end = last_line or sys.maxsize
        for prior_start, prior_end in ranges.setdefault(filename, []):
            if first_line <= prior_end and prior_start <= end:
                raise ValueError(f"{path}:{number}: overlapping range for {filename}")
        ranges[filename].append((first_line, end))
        entries.append((filename, first_line, last_line))
    return entries


def manifest_shard(entries, index, count):
    """Keep every range from one upstream file in the same stable shard."""
    ordinals = {}
    selected = []
    for entry in entries:
        filename = entry[0]
        if filename not in ordinals:
            ordinals[filename] = len(ordinals)
        if ordinals[filename] % count == index:
            selected.append(entry)
    return selected


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--pg", type=int, required=True)
    parser.add_argument("--p3", type=int, required=True)
    parser.add_argument("--setup", required=True)
    parser.add_argument("--manifest", required=True)
    parser.add_argument("--max-print", type=int, default=30)
    parser.add_argument("--shard-index", type=int, default=0)
    parser.add_argument("--shard-count", type=int, default=1)
    parser.add_argument("--progress", action="store_true")
    args = parser.parse_args()
    if psycopg is None:
        print("psycopg is required", file=sys.stderr)
        return 2

    pg_conn = psycopg.connect(host="127.0.0.1", port=args.pg, user="postgres",
                              dbname="postgres", autocommit=True)
    p3_conn = psycopg.connect(host="127.0.0.1", port=args.p3, user="postgres",
                              dbname="postgres", autocommit=True)
    pg = pg_conn.cursor()
    p3 = p3_conn.cursor()
    if args.shard_count < 1 or not 0 <= args.shard_index < args.shard_count:
        parser.error("shard index must be in [0, shard count)")
    entries = manifest_shard(
        manifest_entries(args.manifest), args.shard_index, args.shard_count
    )
    sources = [(args.setup, 1, 0, False)] + [(*entry, True) for entry in entries]
    setup_total = 0
    upstream_total = 0
    mismatches = 0
    printed = 0
    try:
        for filename, first_line, last_line, upstream in sources:
            source = read_upstream(filename, first_line, last_line)
            for line, sql, copy_data in split_sql(source).statements:
                if upstream:
                    upstream_total += 1
                else:
                    setup_total += 1
                if args.progress:
                    print(f"RUN {filename}:{line}", flush=True)
                pg_result = run_one(pg, sql, copy_data)
                p3_result = run_one(p3, sql, copy_data)
                if results_match(pg_result, p3_result, sql, pg):
                    continue
                mismatches += 1
                if printed < args.max_print:
                    printed += 1
                    print(f"MISMATCH {filename}:{line}\nSQL: {sql[:800]}")
                    print(f"  PostgreSQL: {summarize(pg_result)}")
                    print(f"  pos3ql:     {summarize(p3_result)}")
    finally:
        pg_conn.close()
        p3_conn.close()
    print(
        f"TOTAL: {upstream_total} upstream statements + "
        f"{setup_total} setup statements  mismatches={mismatches}"
    )
    return 1 if mismatches else 0


if __name__ == "__main__":
    raise SystemExit(main())
