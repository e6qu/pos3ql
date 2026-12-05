#!/usr/bin/env python3
"""Compare psql data and diagnostics of every severity with their SQL source positions.

Result tables compare as SQL and PostgreSQL's interface specify them
(`result_order`: unordered rows as multisets, `EXPLAIN` output by its
format); every other byte of stdout is compared verbatim.

`sqlstate` compares each diagnostic's severity and SQLSTATE, `verbose` adds
its primary message and COPY context, and `full` adds every DETAIL, HINT,
QUERY and CONTEXT line and the error cursor (psql's `LINE n:` excerpt and
its caret line, which place the reported position in the statement)."""

import argparse
import json
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from result_order import normalize_tables
from sql_script import split_sql


START = re.compile(
    r"^(?:psql:(.+?):([0-9]+): )?(ERROR|WARNING|NOTICE|INFO|LOG|FATAL|PANIC|DEBUG[0-9]*):[ \t]*(.*)$"
)
AUXILIARY = re.compile(
    r"^(DETAIL|HINT|QUERY|CONTEXT|LOCATION|SCHEMA NAME|TABLE NAME|COLUMN NAME|"
    r"CONSTRAINT NAME|DATATYPE NAME):|^LINE [0-9]+:"
)
# The auxiliary fields `full` compares, each with its continuation lines.
FULL_FIELDS = ("detail", "hint", "query", "context", "cursor")
# CREATE TABLE repeating a constraint name fails pg_constraint's unique index,
# whose DETAIL names the new table's OID. Each server draws that OID from its
# own counter, so only that one number is masked, and only in that DETAIL.
CATALOG_NAME_KEY = (
    'duplicate key value violates unique constraint "pg_constraint_conrelid_contypid_conname_index"',
    re.compile(r"^(Key \(conrelid, contypid, conname\)=\()[0-9]+(, 0, )"),
)


# A maintenance command's VERBOSE report shows resource usage (`pg_rusage_show`)
# and CLUSTER's chosen scan. Both are the server's own figures and plan, so
# they are masked on both sides; the rest of each report is compared.
USAGE = re.compile(
    r"CPU: user: [0-9]+\.[0-9]{2} s, system: [0-9]+\.[0-9]{2} s, elapsed: [0-9]+\.[0-9]{2} s"
)
CLUSTER_SCAN = re.compile(
    r'^(clustering "[^"]*" using )(?:index scan on "[^"]*"|sequential scan and sort)$'
)


# The reports of VACUUM VERBOSE and ANALYZE VERBOSE, whose figures (and the
# lines PostgreSQL prints only for some figures) are each server's own.
FIGURE_REPORT = re.compile(
    r'^(?:finished (?:vacuuming|analyzing table) "|"[^"]*": scanned [0-9]+ of )'
)
FIGURE_ONLY_LINE = re.compile(r"^(?:new relfrozenxid|new relminmxid|tuples missed): ")
VACUUM_START = re.compile(r'^(?:aggressively )?vacuuming "')
# A TOAST table is named after its table's OID, which is each server's own.
TOAST_NAME = re.compile(r"(pg_toast\.pg_toast_)[0-9]+")
# A figure outside the quoted names the report is about.
FIGURE = re.compile(r'("[^"]*")|[0-9]+(?:\.[0-9]+)?')


def mask_figures(text):
    if FIGURE_REPORT.match(text):
        lines = [line for line in text.split("\n") if not FIGURE_ONLY_LINE.match(line)]
        return FIGURE.sub(lambda match: TOAST_NAME.sub(r"\1<oid>", match[1]) if match[1]
                          else "<n>", "\n".join(lines))
    if VACUUM_START.match(text):
        return TOAST_NAME.sub(r"\1<oid>", text)
    return CLUSTER_SCAN.sub(r"\1<scan>", USAGE.sub("CPU: <usage>", text))


def mask_server_oids(message, name, text):
    if name == "detail" and message == CATALOG_NAME_KEY[0]:
        masked, count = CATALOG_NAME_KEY[1].subn(r"\1<relation oid>\2", text)
        if count != 1:
            raise ValueError(f"catalog unique violation DETAIL has no relation OID: {text}")
        return masked
    return text


def copy_line_positions(source, filename):
    # psql can report a COPY error before or after draining its input. Associate
    # either position with this command, retaining every other source position.
    return {
        (str(filename), line): span.command_end_line
        for span in split_sql(source).copy_inputs
        for line in range(span.command_end_line, span.data_end_line + 1)
    }


def normalize_diagnostics(stderr, diagnostics, copy_positions, *, input_diagnostics):
    if diagnostics not in ("sqlstate", "verbose", "full"):
        raise ValueError(f"unknown corpus diagnostics {diagnostics}")
    if input_diagnostics not in ("sqlstate", "verbose"):
        raise ValueError(f"unknown input diagnostics {input_diagnostics}")
    if diagnostics != "sqlstate" and input_diagnostics != "verbose":
        raise ValueError(f"{diagnostics} comparison requires verbose input diagnostics")
    result = []
    current = None
    # The auxiliary field the current line continues, or None for the
    # primary message.
    field = None

    def finish():
        if current is None:
            return
        record = {key: value for key, value in current.items()
                  if key not in ("message", "fields")}
        if diagnostics == "verbose":
            record["message"] = mask_figures("\n".join(current["message"]))
            # A COPY line names the input line, column and value an error is about.
            copy_context = [line for line in current["fields"].get("context", [])
                            if line.startswith("COPY ")]
            if copy_context:
                record["copy_context"] = copy_context
        elif diagnostics == "full":
            record["message"] = mask_figures("\n".join(current["message"]))
            for name in FULL_FIELDS:
                if name in current["fields"]:
                    record[name] = mask_figures(mask_server_oids(
                        record["message"], name, "\n".join(current["fields"][name])))
        result.append(record)

    lines = stderr.split("\n")
    if lines[-1] == "":
        lines.pop()
    for line in lines:
        start = START.match(line)
        if start and (start[1] is not None or current is None or current["source"] is None):
            finish()
            source, number, severity, body = start.groups()
            # Notices and warnings carry an SQLSTATE like errors do, so every
            # severity is compared with the same rules.
            if input_diagnostics == "sqlstate":
                state = re.fullmatch(r"([0-9A-Z]{5})", body)
                message = []
            else:
                state = re.fullmatch(r"([0-9A-Z]{5}): (.*)", body)
                message = [state[2]] if state else []
            if state is None:
                raise ValueError(f"malformed {input_diagnostics} diagnostic: {line}")
            current = {
                "source": source,
                "line": (copy_positions.get((source, int(number)), int(number))
                         if number is not None else None),
                "severity": severity,
                "sqlstate": state[1],
                "message": message,
                "fields": {},
            }
            field = None
        elif line.startswith("psql:") or current is None:
            finish()
            current = None
            result.append({"client": line})
        elif auxiliary := AUXILIARY.match(line):
            # A cursor's `LINE n:` excerpt and its caret line are kept
            # verbatim: the caret's column is the reported position.
            field = auxiliary[1].lower() if auxiliary[1] else "cursor"
            if field == "cursor":
                current["fields"].setdefault(field, []).append(line)
            elif field in FULL_FIELDS:
                current["fields"].setdefault(field, []).append(
                    line[len(auxiliary[0]):].lstrip(" "))
            if field == "location":
                finish()
                current = None
        elif field is None:
            current["message"].append(line)
        elif field in FULL_FIELDS:
            current["fields"][field].append(line)
    finish()
    return result


def write_transcript(stdout, byte_count, stderr, diagnostics, copy_positions, output, *,
                     input_diagnostics, source):
    records = normalize_diagnostics(stderr, diagnostics, copy_positions,
                                    input_diagnostics=input_diagnostics)
    chunks = []
    copied = 0
    while chunk := stdout.read(64 * 1024):
        chunks.append(chunk)
        copied += len(chunk)
    if copied != byte_count:
        raise ValueError("corpus stdout changed while capturing its transcript")
    data = normalize_tables(
        b"".join(chunks).decode("utf-8", errors="surrogateescape"), source
    ).encode("utf-8", errors="surrogateescape")
    # Length framing keeps data that resembles these markers unambiguous.
    output.write(f"STDOUT {len(data)} bytes\n".encode())
    output.write(data)
    output.write(b"\nDIAGNOSTICS\n")
    for record in records:
        output.write((json.dumps(record, ensure_ascii=True) + "\n").encode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True)
    parser.add_argument("--stdout", type=Path, required=True)
    parser.add_argument("--stderr", type=Path, required=True)
    parser.add_argument("--diagnostics", choices=("sqlstate", "verbose", "full"), required=True)
    parser.add_argument("--input-diagnostics", choices=("sqlstate", "verbose"), required=True)
    arguments = parser.parse_args()
    try:
        source = Path(arguments.source).read_bytes().decode("utf-8", errors="surrogateescape")
        with arguments.stdout.open("rb") as stdout:
            write_transcript(
                stdout,
                arguments.stdout.stat().st_size,
                arguments.stderr.read_bytes().decode("utf-8", errors="surrogateescape"),
                arguments.diagnostics,
                copy_line_positions(source, arguments.source),
                sys.stdout.buffer,
                input_diagnostics=arguments.input_diagnostics,
                source=source,
            )
    except (OSError, ValueError) as error:
        parser.exit(1, f"FAIL: corpus transcript: {error}\n")


if __name__ == "__main__":
    main()
