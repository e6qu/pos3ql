#!/usr/bin/env python3
"""Raw wire-protocol probes against a running pos3ql server.

Python stdlib only. Checks the parts of the PostgreSQL frontend/backend
protocol that a cooperative client like psql never exercises: SSL/GSSENC
probes, protocol version negotiation (3.0 / 3.2 / unknown minor),
BackendKeyData cancel-key lengths, empty queries, oversized messages,
unknown message types, and CancelRequest handling.
"""

import http.client
import os
import socket
import struct
import subprocess
import sys
import time
import traceback

HOST = os.environ.get("POS3QL_HOST", "127.0.0.1")
PORT = int(os.environ.get("POS3QL_PORT", "5433"))

failures = []


def capture_stalled_server():
    pid = os.environ.get("POS3QL_SERVER_PID")
    if not sys.platform.startswith("linux") or not pid or not pid.isdecimal():
        print("native stack unavailable: Linux and POS3QL_SERVER_PID are required", flush=True)
    else:
        print("native stack at first timeout (arguments omitted)", flush=True)
        try:
            result = subprocess.run(
                ["sudo", "-n", "timeout", "--signal=TERM", "--kill-after=1s", "8s",
                 "gdb", "--nx", "--nh", "--quiet", "--batch",
                 "-ex", "set pagination off", "-ex", "set print frame-arguments none",
                 "-ex", "set print entry-values no", "-ex", "thread apply all bt", "-p", pid],
                stdout=sys.stdout, stderr=sys.stderr, close_fds=True, timeout=12, check=False,
            )
            if result.returncode:
                print(f"native stack capture failed with exit code {result.returncode}", flush=True)
        except (OSError, subprocess.TimeoutExpired) as error:
            print(f"native stack capture failed: {error}", flush=True)
    operations_port = os.environ.get("POS3QL_OPERATIONS_PORT")
    if operations_port:
        for endpoint in ("healthz", "readyz", "metrics"):
            connection = http.client.HTTPConnection("127.0.0.1", int(operations_port), timeout=1)
            try:
                connection.request("GET", f"/{endpoint}")
                response = connection.getresponse()
                print(endpoint, response.status, response.read(16384).decode(), flush=True)
            except (OSError, http.client.HTTPException) as error:
                print(f"{endpoint} diagnostic unavailable: {error}", flush=True)
            finally:
                connection.close()


def check(name, cond, detail=""):
    if cond:
        print(f"  ok  {name}")
    else:
        print(f"FAIL  {name} {detail}")
        failures.append(name)


def connect():
    s = socket.create_connection((HOST, PORT), timeout=5)
    s.settimeout(5)
    return s


def startup_payload(minor, user=b"postgres", parameters=()):
    body = struct.pack("!i", (3 << 16) | minor)
    body += b"user\x00" + user + b"\x00"
    for key, value in parameters:
        body += key.encode() + b"\x00" + value.encode() + b"\x00"
    body += b"\x00"
    return struct.pack("!i", len(body) + 4) + body


def read_message(s):
    header = recv_exact(s, 5)
    mtype = header[0:1]
    (length,) = struct.unpack("!i", header[1:5])
    payload = recv_exact(s, length - 4)
    return mtype, payload


def recv_exact(s, n):
    buf = b""
    while len(buf) < n:
        chunk = s.recv(n - len(buf))
        if not chunk:
            raise ConnectionError("EOF")
        buf += chunk
    return buf


def frontend_message(kind, payload=b""):
    return kind + struct.pack("!i", len(payload) + 4) + payload


def standby_status(end_lsn, reply_requested=False):
    return frontend_message(
        b"d",
        b"r" + struct.pack("!QQQQB", end_lsn, end_lsn, end_lsn, 0, int(reply_requested)),
    )


def simple_query(s, text):
    # A BEGIN joins the statements before it in the same Query message to its
    # transaction, as PostgreSQL's implicit block does; probes that roll back
    # send their setup in an earlier message.
    s.sendall(frontend_message(b"Q", text.encode() + b"\x00"))
    out = []
    while True:
        try:
            item = read_message(s)
        except (TimeoutError, ConnectionError):
            print(f"Failed executing {text!r}; received frames: {out!r}", flush=True)
            raise
        out.append(item)
        if item[0] == b"Z":
            return out


def simple_query_blocks(s, text):
    """Sends `text` as one Query message per transaction block: a BEGIN in a
    Query makes everything before it in that Query part of the block, so
    setup that must commit on its own goes in its own message, as psql
    sends each statement."""
    out = []
    parts = text.split("BEGIN; ")
    for index, part in enumerate(parts):
        query = part if index == 0 else "BEGIN; " + part
        if query.strip():
            out.extend(simple_query(s, query))
    return out


def read_until_ready(s):
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            return out


def row_description_type_oids(payload):
    (count,) = struct.unpack("!h", payload[:2])
    at = 2
    oids = []
    for _ in range(count):
        end = payload.index(b"\x00", at)
        at = end + 1
        _, _, oid, _, _, _ = struct.unpack("!ihihih", payload[at : at + 18])
        oids.append(oid)
        at += 18
    return oids


def row_description_formats(payload):
    (count,) = struct.unpack("!h", payload[:2])
    at = 2
    formats = []
    for _ in range(count):
        end = payload.index(b"\x00", at)
        at = end + 1
        formats.append(struct.unpack("!h", payload[at + 16 : at + 18])[0])
        at += 18
    return formats


def row_description_type_modifiers(payload):
    (count,) = struct.unpack("!h", payload[:2])
    at = 2
    type_modifiers = []
    for _ in range(count):
        end = payload.index(b"\x00", at)
        at = end + 1
        type_modifiers.append(struct.unpack("!i", payload[at + 12 : at + 16])[0])
        at += 18
    return type_modifiers


def start_extended(s, text, max_rows=0):
    parse = frontend_message(b"P", b"\x00" + text.encode() + b"\x00\x00\x00")
    bind = frontend_message(b"B", b"\x00\x00\x00\x00\x00\x00\x00\x00")
    execute = frontend_message(b"E", b"\x00" + struct.pack("!i", max_rows))
    s.sendall(parse + bind + execute + frontend_message(b"H"))


def drain_startup(s):
    """Reads messages until ReadyForQuery; returns dict of interesting ones."""
    seen = {}
    while True:
        mtype, payload = read_message(s)
        seen.setdefault(mtype, []).append(payload)
        if mtype == b"Z":
            return seen


def test_ssl_and_gssenc_probes():
    for code, name in [(80877103, "SSLRequest"), (80877104, "GSSENCRequest")]:
        s = connect()
        s.sendall(struct.pack("!ii", 8, code))
        answer = recv_exact(s, 1)
        check(f"{name} answered 'N'", answer == b"N", repr(answer))
        # The connection must still accept a normal startup afterwards.
        s.sendall(startup_payload(0))
        seen = drain_startup(s)
        check(f"startup after {name} reaches ReadyForQuery", b"Z" in seen)
        s.close()


def test_protocol_30():
    s = connect()
    s.sendall(startup_payload(0))
    seen = drain_startup(s)
    check("3.0: AuthenticationOk", b"R" in seen and seen[b"R"][0] == b"\x00\x00\x00\x00")
    check("3.0: no NegotiateProtocolVersion", b"v" not in seen)
    key_data = seen[b"K"][0]
    check("3.0: BackendKeyData has 4-byte key", len(key_data) == 8, f"len={len(key_data)}")
    params = {}
    for p in seen.get(b"S", []):
        k, v = p.rstrip(b"\x00").split(b"\x00", 1)
        params[k] = v
    check("3.0: server_encoding UTF8", params.get(b"server_encoding") == b"UTF8")
    check(
        "3.0: standard_conforming_strings on",
        params.get(b"standard_conforming_strings") == b"on",
    )
    s.close()


def test_protocol_32():
    s = connect()
    s.sendall(startup_payload(2))
    seen = drain_startup(s)
    check("3.2: AuthenticationOk", b"R" in seen)
    check("3.2: no NegotiateProtocolVersion", b"v" not in seen)
    key_data = seen[b"K"][0]
    check(
        "3.2: BackendKeyData key is 4..256 bytes and longer than 3.0's",
        8 < len(key_data) <= 260,
        f"len={len(key_data)}",
    )
    s.close()


def test_role_startup_defaults_database_and_options():
    setup = connect()
    setup.sendall(startup_payload(0))
    drain_startup(setup)
    result = simple_query(
        setup,
        "CREATE ROLE wire_startup_role LOGIN; "
        "ALTER ROLE wire_startup_role SET datestyle TO 'ISO, DMY'; "
        "ALTER ROLE wire_startup_role SET application_name TO 'role-default'",
    )
    check(
        "startup role defaults: catalog setup succeeds",
        not any(kind == b"E" for kind, _ in result),
        result,
    )

    role = connect()
    role.sendall(
        startup_payload(
            0,
            user=b"wire_startup_role",
            parameters=(
                ("database", "postgres"),
                ("options", "-c application_name=wire-option"),
            ),
        )
    )
    seen = drain_startup(role)
    parameters = {}
    for payload in seen.get(b"S", []):
        key, value = payload.rstrip(b"\x00").split(b"\x00", 1)
        parameters[key] = value
    check(
        "startup role defaults: catalog DateStyle reaches ParameterStatus",
        parameters.get(b"DateStyle") == b"ISO, DMY",
        parameters,
    )
    shown = simple_query(role, "SHOW application_name")
    row = next((payload for kind, payload in shown if kind == b"D"), None)
    check(
        "startup role defaults: explicit options override the role default",
        row is not None and text_row_fields(row) == ["wire-option"],
        shown,
    )
    role.close()

    missing = connect()
    missing.sendall(
        startup_payload(0, parameters=(("database", "missing_database"),))
    )
    kind, payload = read_message(missing)
    check(
        "startup database: unknown database is rejected as 3D000",
        kind == b"E" and b"C3D000" in payload,
        (kind, payload),
    )
    missing.close()

    malformed = connect()
    malformed.sendall(startup_payload(0, parameters=(("options", "-x ignored"),)))
    kind, payload = read_message(malformed)
    check(
        "startup options: unsupported option reports PostgreSQL syntax error",
        kind == b"E" and b"C42601" in payload,
        (kind, payload),
    )
    malformed.close()

    denied_setup = simple_query(
        setup,
        "CREATE ROLE wire_database_denied LOGIN; "
        "REVOKE CONNECT ON DATABASE postgres FROM PUBLIC",
    )
    check(
        "startup database ACL: setup succeeds",
        not any(kind == b"E" for kind, _ in denied_setup),
        denied_setup,
    )
    denied = connect()
    denied.sendall(
        startup_payload(
            0,
            user=b"wire_database_denied",
            parameters=(("database", "postgres"),),
        )
    )
    kind, payload = read_message(denied)
    check(
        "startup database ACL: CONNECT is enforced after authentication",
        kind == b"E" and b"C42501" in payload,
        (kind, payload),
    )
    denied.close()
    simple_query(
        setup,
        "GRANT CONNECT ON DATABASE postgres TO wire_database_denied; "
        "GRANT CONNECT ON DATABASE postgres TO PUBLIC",
    )
    admitted = connect()
    admitted.sendall(
        startup_payload(
            0,
            user=b"wire_database_denied",
            parameters=(("database", "postgres"),),
        )
    )
    admitted_messages = drain_startup(admitted)
    check(
        "startup database ACL: an explicit CONNECT grant admits the role",
        b"Z" in admitted_messages,
        admitted_messages,
    )
    admitted.close()

    simple_query(
        setup,
        "REVOKE CONNECT ON DATABASE postgres FROM wire_database_denied; "
        "DROP ROLE wire_startup_role; DROP ROLE wire_database_denied",
    )
    setup.close()


def test_aclitem_array_wire_identity():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE ROLE wire_acl_reader; "
        "CREATE TABLE wire_acl_target (visible text); "
        "GRANT SELECT (visible) ON wire_acl_target TO wire_acl_reader",
    )
    check(
        "aclitem wire: setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    messages = extended_binary_result(
        s,
        "SELECT attacl FROM pg_attribute "
        "WHERE attrelid = 'wire_acl_target'::regclass AND attname = 'visible'",
    )
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    error = next((payload for kind, payload in messages if kind == b"E"), None)
    check(
        "aclitem wire: Describe precedes the missing element send-function error",
        description is not None
        and row_description_type_oids(description) == [1034]
        and row_description_formats(description) == [1]
        and row is None
        and error is not None
        and b"C42883" in error
        and b"Mno binary output function available for type aclitem" in error,
        messages,
    )

    empty = extended_binary_result(
        s, "SELECT makeaclitem(10, 10, 'SELECT', false) WHERE false"
    )
    check(
        "aclitem wire: a zero-row scalar result never initializes its send function",
        any(kind == b"T" for kind, _ in empty)
        and any(kind == b"C" and payload == b"SELECT 0\x00" for kind, payload in empty)
        and not any(kind == b"E" for kind, _ in empty),
        empty,
    )
    null_scalar = extended_binary_result(s, "SELECT NULL::aclitem")
    check(
        "aclitem wire: a NULL scalar row still requires the missing type send function",
        any(kind == b"T" for kind, _ in null_scalar)
        and not any(kind == b"D" for kind, _ in null_scalar)
        and any(
            kind == b"E"
            and b"C42883" in payload
            and b"Mno binary output function available for type aclitem" in payload
            for kind, payload in null_scalar
        ),
        null_scalar,
    )
    null_array = extended_binary_result(s, "SELECT NULL::aclitem[]")
    check(
        "aclitem wire: a NULL array does not invoke the missing element send function",
        any(kind == b"T" for kind, _ in null_array)
        and any(
            kind == b"D" and payload == b"\x00\x01\xff\xff\xff\xff"
            for kind, payload in null_array
        )
        and not any(kind == b"E" for kind, _ in null_array),
        null_array,
    )

    declared = simple_query(
        s,
        "BEGIN; DECLARE wire_acl_cursor CURSOR FOR "
        "SELECT attacl FROM pg_attribute "
        "WHERE attrelid = 'wire_acl_target'::regclass AND attname = 'visible'",
    )
    check(
        "aclitem cursor: typed capture does not reject DECLARE",
        not any(kind == b"E" for kind, _ in declared),
        declared,
    )
    fetched = extended_binary_result(s, "FETCH ALL FROM wire_acl_cursor")
    description = next((payload for kind, payload in fetched if kind == b"T"), None)
    error = next((payload for kind, payload in fetched if kind == b"E"), None)
    check(
        "aclitem cursor: binary FETCH rejects at execution after Describe",
        description is not None
        and row_description_type_oids(description) == [1034]
        and row_description_formats(description) == [1]
        and error is not None
        and b"C42883" in error,
        fetched,
    )
    simple_query(s, "ROLLBACK")
    simple_query(s, "DROP TABLE wire_acl_target; DROP ROLE wire_acl_reader")
    s.close()


def test_view_column_acl_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE ROLE wire_view_column_reader; "
        "CREATE TABLE wire_view_column_base (visible text, hidden text); "
        "INSERT INTO wire_view_column_base VALUES ('shown', 'private'); "
        "CREATE VIEW wire_view_column_acl AS "
        "SELECT visible, hidden FROM wire_view_column_base; "
        "GRANT SELECT (visible) ON wire_view_column_acl TO wire_view_column_reader",
    )
    check(
        "view column ACL wire: setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    visible = simple_query(
        s,
        "SET ROLE wire_view_column_reader; "
        "SELECT visible FROM wire_view_column_acl",
    )
    hidden = simple_query(s, "SELECT hidden FROM wire_view_column_acl")
    reset = simple_query(
        s,
        "RESET ROLE; DROP VIEW wire_view_column_acl; "
        "DROP TABLE wire_view_column_base; DROP ROLE wire_view_column_reader",
    )
    check(
        "view column ACL wire: projected grant admits only its named output",
        first_text_row(visible) == "shown"
        and has_sqlstate(hidden, "42501")
        and not any(kind == b"E" for kind, _ in reset),
        (visible, hidden, reset),
    )
    s.close()


def test_view_check_option_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_check_option_base (value integer); "
        "CREATE VIEW wire_check_option WITH (check_option = local) AS "
        "SELECT value FROM wire_check_option_base WHERE value > 0; "
        "INSERT INTO wire_check_option VALUES (1)",
    )
    rejected_insert = simple_query(s, "INSERT INTO wire_check_option VALUES (-1)")
    rejected_update = simple_query(s, "UPDATE wire_check_option SET value = -1")
    catalog = simple_query(
        s,
        "SELECT check_option FROM information_schema.views "
        "WHERE table_name = 'wire_check_option'",
    )
    altered = simple_query(s, "ALTER VIEW wire_check_option SET (check_option = cascaded)")
    reset = simple_query(
        s,
        "DROP VIEW wire_check_option; DROP TABLE wire_check_option_base",
    )
    check(
        "view check-option wire: typed option rejects rows hidden by its predicate",
        not any(kind == b"E" for kind, _ in setup)
        and has_sqlstate(rejected_insert, "44000")
        and has_sqlstate(rejected_update, "44000")
        and first_text_row(catalog) == "LOCAL"
        and not any(kind == b"E" for kind, _ in altered)
        and not any(kind == b"E" for kind, _ in reset),
        (setup, rejected_insert, rejected_update, catalog, altered, reset),
    )
    s.close()


def test_unknown_minor_negotiates():
    s = connect()
    s.sendall(startup_payload(7))  # 3.7 does not exist
    seen = drain_startup(s)
    check("3.7: NegotiateProtocolVersion sent", b"v" in seen)
    if b"v" in seen:
        newest, n_opts = struct.unpack("!ii", seen[b"v"][0][:8])
        check("3.7: negotiated down to 3.2", newest == 2, f"newest={newest}")
        check("3.7: no unknown options reported", n_opts == 0)
    check("3.7: startup still completes", b"Z" in seen)
    s.close()


def test_unknown_protocol_option():
    s = connect()
    body = struct.pack("!i", 3 << 16)
    body += b"user\x00postgres\x00_pq_.made_up_option\x00yes\x00\x00"
    s.sendall(struct.pack("!i", len(body) + 4) + body)
    seen = drain_startup(s)
    check("_pq_ option: NegotiateProtocolVersion sent", b"v" in seen)
    if b"v" in seen:
        payload = seen[b"v"][0]
        _, n_opts = struct.unpack("!ii", payload[:8])
        check("_pq_ option: option named back", n_opts == 1 and b"_pq_.made_up_option" in payload)
    s.close()


def test_simple_query_and_empty():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    def q(text):
        body = text.encode() + b"\x00"
        s.sendall(b"Q" + struct.pack("!i", len(body) + 4) + body)
        out = []
        while True:
            mtype, payload = read_message(s)
            out.append((mtype, payload))
            if mtype == b"Z":
                return out

    out = q("SELECT 1")
    types = [m for m, _ in out]
    check("simple query: T D C Z", types == [b"T", b"D", b"C", b"Z"], types)
    datarow = out[1][1]
    check("simple query: value is text '1'", datarow == b"\x00\x01\x00\x00\x00\x011")

    out = q("")
    types = [m for m, _ in out]
    check("empty query: EmptyQueryResponse", types == [b"I", b"Z"], types)

    out = q("SELECT 'a'; SELECT 'b'")
    types = [m for m, _ in out]
    check(
        "multi-statement: two result sets, one ReadyForQuery",
        types == [b"T", b"D", b"C", b"T", b"D", b"C", b"Z"],
        types,
    )

    # No user name → error at startup is covered elsewhere; here: an
    # unknown frontend message type must produce an error and a close.
    s.sendall(b"@" + struct.pack("!i", 4))
    mtype, _ = read_message(s)
    check("unknown message type: ErrorResponse", mtype == b"E")
    tail = s.recv(1)
    check("unknown message type: connection closed", tail == b"")
    s.close()


def error_fields(payload):
    return {field[:1].decode(): field[1:].decode() for field in payload.split(b"\x00") if field}


def test_syntax_error_cursor_positions():
    # PostgreSQL 18.6 reports P as a 1-based character position in the whole
    # query string, and no internal position (p, q) for a top-level query.
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    out = simple_query(s, "SELECT 1; SELECT 'é' FROM WHERE; SELECT 2")
    errors = [error_fields(payload) for kind, payload in out if kind == b"E"]
    check("multi-statement syntax error: one error", [kind for kind, _ in out] == [b"E", b"Z"], out)
    check(
        "multi-statement syntax error: PostgreSQL fields",
        [(e.get("C"), e.get("M"), e.get("P"), e.get("p"), e.get("q")) for e in errors]
        == [("42601", 'syntax error at or near "WHERE"', "27", None, None)],
        errors,
    )
    s.sendall(
        frontend_message(b"P", "\x00SELECT 'ü' +\nFROM x\x00\x00\x00".encode())
        + frontend_message(b"S")
    )
    out = []
    while not out or out[-1][0] != b"Z":
        out.append(read_message(s))
    errors = [error_fields(payload) for kind, payload in out if kind == b"E"]
    check(
        "Parse syntax error: PostgreSQL fields",
        [(e.get("C"), e.get("M"), e.get("P")) for e in errors]
        == [("42601", 'syntax error at or near "FROM"', "14")],
        errors,
    )
    s.close()


def test_binary_cursor_fetches_binary_rows():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    out = simple_query(
        s,
        "BEGIN; DECLARE binary_probe BINARY CURSOR FOR SELECT 42::int4 AS answer; "
        "FETCH ALL FROM binary_probe; SELECT 43::int4 AS ordinary; COMMIT",
    )
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "binary cursor: FETCH describes binary int4",
        description is not None
        and row_description_type_oids(description) == [23]
        and row_description_formats(description) == [1],
        description,
    )
    check(
        "binary cursor: FETCH returns network-order int4",
        row == b"\x00\x01\x00\x00\x00\x04\x00\x00\x00*",
        row,
    )
    descriptions = [payload for kind, payload in out if kind == b"T"]
    rows = [payload for kind, payload in out if kind == b"D"]
    check(
        "binary cursor: later statements retain text output",
        len(descriptions) == 2
        and row_description_formats(descriptions[1]) == [0]
        and rows == [row, b"\x00\x01\x00\x00\x00\x0243"],
        out,
    )
    s.close()


def test_binary_cursor_preserves_type_modifier():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    out = simple_query(
        s,
        "BEGIN; DECLARE type_modifier_probe BINARY CURSOR FOR "
        "SELECT 'abc'::varchar(3) AS value; FETCH ALL FROM type_modifier_probe; COMMIT",
    )
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "binary cursor: FETCH preserves varchar typmod",
        description is not None
        and row_description_type_oids(description) == [1043]
        and row_description_type_modifiers(description) == [7]
        and row_description_formats(description) == [1],
        description,
    )
    check("binary cursor: FETCH preserves varchar bytes", row == b"\x00\x01\x00\x00\x00\x03abc", row)
    s.close()


def test_record_fields_preserve_type_modifiers():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    query = (
        "WITH source AS (SELECT ROW('abc'::varchar(5), 'label'::text COLLATE \"C\") AS q) "
        "SELECT (q).f1, (q).f2 FROM source"
    )
    parse = frontend_message(b"P", b"wire_record_meta_statement\x00" + query.encode() + b"\x00\x00\x00")
    bind = frontend_message(
        b"B",
        b"wire_record_meta_portal\x00wire_record_meta_statement\x00"
        + struct.pack("!hhhhh", 0, 0, 2, 1, 1),
    )
    describe = frontend_message(b"D", b"Pwire_record_meta_portal\x00")
    s.sendall(parse + bind + describe + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    check(
        "record fields retain OIDs, typmods, and binary formats",
        description is not None
        and row_description_type_oids(description) == [1043, 25]
        and row_description_type_modifiers(description) == [9, -1]
        and row_description_formats(description) == [1, 1],
        out,
    )
    s.close()


def test_binary_cursor_preserves_catalog_identity():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    out = simple_query(
        s,
        "BEGIN; DECLARE catalog_identity_probe BINARY CURSOR FOR "
        "SELECT '+(integer,integer)'::regoperator AS value; "
        "FETCH ALL FROM catalog_identity_probe; COMMIT",
    )
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "binary cursor: FETCH preserves regoperator identity",
        description is not None
        and row_description_type_oids(description) == [2204]
        and row_description_formats(description) == [1],
        description,
    )
    check(
        "binary cursor: FETCH returns the operator OID",
        row == b"\x00\x01\x00\x00\x00\x04\x00\x00\x02'",
        row,
    )
    s.close()


def test_fetch_honors_mixed_result_formats_independently_of_cursor_declaration():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    declared = simple_query(
        s,
        "BEGIN; DECLARE mixed_cursor CURSOR FOR "
        "SELECT 123.45::numeric(7,2) AS amount, 'abc'::text AS label",
    )
    check(
        "SQL cursor: ordinary declaration succeeds",
        not any(kind == b"E" for kind, _ in declared),
        declared,
    )
    parse = frontend_message(
        b"P",
        b"mixed_fetch_statement\x00FETCH ALL FROM mixed_cursor\x00\x00\x00",
    )
    bind = frontend_message(
        b"B",
        b"mixed_fetch_portal\x00mixed_fetch_statement\x00"
        + struct.pack("!hhhhh", 0, 0, 2, 1, 0),
    )
    describe = frontend_message(b"D", b"Pmixed_fetch_portal\x00")
    execute = frontend_message(b"E", b"mixed_fetch_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    numeric = struct.pack("!hhhhhh", 2, 0, 0, 2, 123, 4500)
    expected = b"\x00\x02" + struct.pack("!i", len(numeric)) + numeric
    expected += struct.pack("!i", 3) + b"abc"
    row = next((payload for kind, payload in out if kind == b"D"), None)
    description = next((payload for kind, payload in out if kind == b"T"), None)
    check(
        "SQL cursor: FETCH chooses binary numeric and text independently",
        description is not None
        and row_description_formats(description) == [1, 0]
        and row == expected
        and not any(kind == b"E" for kind, _ in out),
        out,
    )
    s.close()


def test_binary_portal_preserves_catalog_identity():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    parse = frontend_message(
        b"P",
        b"catalog_identity_statement\x00SELECT $1::regoperator AS value\x00"
        + struct.pack("!hi", 1, 2204),
    )
    bind = frontend_message(
        b"B",
        b"catalog_identity_portal\x00catalog_identity_statement\x00"
        + struct.pack("!hhh", 1, 1, 1)
        + struct.pack("!i", 4)
        + struct.pack("!i", 551)
        + struct.pack("!hh", 1, 1),
    )
    describe = frontend_message(b"D", b"Pcatalog_identity_portal\x00")
    execute = frontend_message(b"E", b"catalog_identity_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "binary portal: Bind retains regoperator result identity",
        description is not None
        and row_description_type_oids(description) == [2204]
        and row_description_formats(description) == [1],
        out,
    )
    check(
        "binary portal: Execute returns the bound operator OID",
        row == b"\x00\x01\x00\x00\x00\x04\x00\x00\x02'",
        row,
    )
    s.close()


def test_binary_portal_paging_retains_result_shape_and_format():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_paged_portal (id integer PRIMARY KEY, value varchar(3)); "
        "INSERT INTO wire_paged_portal VALUES (1, 'one'), (2, 'two'), (3, 'tri')",
    )
    check("binary portal paging setup", not any(kind == b"E" for kind, _ in setup), setup)
    transaction = simple_query(s, "BEGIN")
    check("binary portal paging transaction", not any(kind == b"E" for kind, _ in transaction), transaction)
    parse = frontend_message(
        b"P",
        b"paged_binary_statement\x00SELECT (wire_paged_portal).* FROM wire_paged_portal ORDER BY id\x00\x00\x00",
    )
    bind = frontend_message(
        b"B",
        b"paged_binary_portal\x00paged_binary_statement\x00" + struct.pack("!hhhhh", 0, 0, 2, 1, 1),
    )
    describe = frontend_message(b"D", b"Ppaged_binary_portal\x00")
    s.sendall(parse + bind + describe + frontend_message(b"S"))
    describe_out = []
    while True:
        item = read_message(s)
        describe_out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in describe_out if kind == b"T"), None)
    check(
        "binary paged portal Describe retains formats and varchar typmod",
        description is not None
        and row_description_type_oids(description) == [23, 1043]
        and row_description_type_modifiers(description) == [-1, 7]
        and row_description_formats(description) == [1, 1],
        describe_out,
    )

    expected_rows = [
        b"\x00\x02\x00\x00\x00\x04\x00\x00\x00\x01\x00\x00\x00\x03one",
        b"\x00\x02\x00\x00\x00\x04\x00\x00\x00\x02\x00\x00\x00\x03two",
        b"\x00\x02\x00\x00\x00\x04\x00\x00\x00\x03\x00\x00\x00\x03tri",
    ]
    for index, expected in enumerate(expected_rows):
        execute = frontend_message(b"E", b"paged_binary_portal\x00\x00\x00\x00\x01")
        s.sendall(execute + frontend_message(b"S"))
        out = []
        while True:
            item = read_message(s)
            out.append(item)
            if item[0] == b"Z":
                break
        row = next((payload for kind, payload in out if kind == b"D"), None)
        check(
            f"binary paged portal Execute {index + 1} retains row bytes and suspension",
            row == expected and [kind for kind, _ in out] == [b"D", b"s", b"Z"],
            out,
        )
    s.sendall(frontend_message(b"E", b"paged_binary_portal\x00\x00\x00\x00\x01") + frontend_message(b"S"))
    completed = []
    while True:
        item = read_message(s)
        completed.append(item)
        if item[0] == b"Z":
            break
    check(
        "binary paged portal detects exhaustion on the following Execute",
        [kind for kind, _ in completed] == [b"C", b"Z"]
        and completed[0][1] == b"SELECT 0\x00",
        completed,
    )
    s.close()


def test_portal_lifetime_and_execute_counts_match_postgresql():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    parse = frontend_message(
        b"P", b"idle_statement\x00SELECT generate_series(1,2)\x00\x00\x00"
    )
    bind = frontend_message(
        b"B", b"idle_portal\x00idle_statement\x00" + struct.pack("!hhh", 0, 0, 0)
    )
    s.sendall(parse + bind + frontend_message(b"S"))
    while read_message(s)[0] != b"Z":
        pass
    s.sendall(
        frontend_message(b"E", b"idle_portal\x00\x00\x00\x00\x01")
        + frontend_message(b"S")
    )
    expired = []
    while True:
        item = read_message(s)
        expired.append(item)
        if item[0] == b"Z":
            break
    error = next((payload for kind, payload in expired if kind == b"E"), b"")
    check(
        "portal lifetime: Sync destroys an idle transaction's portal",
        b"C34000\x00" in error,
        expired,
    )

    parse = frontend_message(
        b"P", b"paged_statement\x00SELECT generate_series(1,2)\x00\x00\x00"
    )
    bind = frontend_message(
        b"B", b"paged_portal\x00paged_statement\x00" + struct.pack("!hhh", 0, 0, 0)
    )
    execute = frontend_message(b"E", b"paged_portal\x00\x00\x00\x00\x01")
    s.sendall(parse + bind + execute + execute + execute + execute + frontend_message(b"S"))
    paged = []
    while True:
        item = read_message(s)
        paged.append(item)
        if item[0] == b"Z":
            break
    check(
        "portal paging: exact pages suspend, exhaustion and repeats report SELECT 0",
        [kind for kind, _ in paged]
        == [b"1", b"2", b"D", b"s", b"D", b"s", b"C", b"C", b"Z"]
        and [payload for kind, payload in paged if kind == b"C"]
        == [b"SELECT 0\x00", b"SELECT 0\x00"],
        paged,
    )
    s.close()


def test_paged_portal_capacity_is_a_named_error_not_a_disconnect():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    simple_query(s, "BEGIN")
    parse = frontend_message(
        b"P",
        # A set operation is not a retained shape, so this paged portal
        # buffers its whole result in portal_result_bytes.
        b"bounded_statement\x00SELECT repeat('x', 1024) || g FROM generate_series(1,100) g "
        b"UNION ALL SELECT 'end'\x00\x00\x00",
    )
    bind = frontend_message(
        b"B", b"bounded_portal\x00bounded_statement\x00" + struct.pack("!hhh", 0, 0, 0)
    )
    execute = frontend_message(b"E", b"bounded_portal\x00\x00\x00\x00\x01")
    s.sendall(parse + bind + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    error = next((payload for kind, payload in output if kind == b"E"), b"")
    check(
        "bounded portal: result capacity reports 54000 and keeps the connection",
        b"C54000\x00" in error
        and b"statement response exceeds portal_result_bytes" in error
        and output[-1][0] == b"Z",
        output,
    )
    s.close()


def test_unpaged_execute_streams_results_larger_than_the_send_buffer():
    # Only paged portals retain a bounded result; an unpaged Execute queues
    # its output for the client like a simple Query.
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    parse = frontend_message(
        b"P", b"\x00SELECT repeat('x', 1024) FROM generate_series(1,1000)\x00\x00\x00"
    )
    bind = frontend_message(b"B", b"\x00\x00" + struct.pack("!hhh", 0, 0, 0))
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    kinds = [kind for kind, _ in output]
    check(
        "unpaged Execute: a 1 MiB result arrives whole, without 54000",
        kinds == [b"1", b"2"] + [b"D"] * 1000 + [b"C", b"Z"]
        and output[-2][1] == b"SELECT 1000\x00",
        kinds[:5] + kinds[-3:],
    )
    s.close()


def test_named_portals_cannot_be_silently_rebound():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    simple_query(s, "BEGIN")
    parse = frontend_message(b"P", b"duplicate_portal_statement\x00SELECT 7\x00\x00\x00")
    bind = frontend_message(
        b"B",
        b"duplicate_portal\x00duplicate_portal_statement\x00" + struct.pack("!hhh", 0, 0, 0),
    )
    s.sendall(parse + bind + bind + frontend_message(b"S"))
    duplicate = []
    while True:
        item = read_message(s)
        duplicate.append(item)
        if item[0] == b"Z":
            break
    check(
        "named portal: duplicate Bind is 42P03",
        has_sqlstate(duplicate, "42P03")
        and any(b'Mcursor "duplicate_portal" already exists\x00' in payload for kind, payload in duplicate if kind == b"E")
        and duplicate[-1] == (b"Z", b"E"),
        duplicate,
    )
    execute = frontend_message(b"E", b"duplicate_portal\x00\x00\x00\x00\x00")
    s.sendall(execute + frontend_message(b"S"))
    original = []
    while True:
        item = read_message(s)
        original.append(item)
        if item[0] == b"Z":
            break
    check(
        "named portal: duplicate Bind leaves an aborted transaction",
        has_sqlstate(original, "25P02") and original[-1] == (b"Z", b"E"),
        original,
    )
    rollback = simple_query(s, "ROLLBACK")
    check("named portal: ROLLBACK recovers after duplicate Bind", rollback[-1] == (b"Z", b"I"), rollback)
    s.sendall(execute + frontend_message(b"S"))
    gone = []
    while True:
        item = read_message(s)
        gone.append(item)
        if item[0] == b"Z":
            break
    check("named portal: ROLLBACK releases the failed portal", has_sqlstate(gone, "34000") and gone[-1] == (b"Z", b"I"), gone)
    s.close()


def test_rows_from_binary_portal_retains_lockstep_shape_and_format():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    transaction = simple_query(s, "BEGIN")
    check("ROWS FROM portal paging transaction", not any(kind == b"E" for kind, _ in transaction), transaction)
    query = (
        "SELECT * FROM ROWS FROM (generate_series(1,2), "
        "unnest(ARRAY['x']::varchar(2)[])) WITH ORDINALITY "
        "AS r(series,label,ordinality) ORDER BY ordinality"
    )
    parse = frontend_message(
        b"P", b"rows_from_statement\x00" + query.encode() + b"\x00\x00\x00"
    )
    bind = frontend_message(
        b"B",
        b"rows_from_portal\x00rows_from_statement\x00"
        + struct.pack("!hhhhhh", 0, 0, 3, 1, 1, 1),
    )
    describe = frontend_message(b"D", b"Prows_from_portal\x00")
    s.sendall(parse + bind + describe + frontend_message(b"S"))
    described = []
    while True:
        item = read_message(s)
        described.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in described if kind == b"T"), None)
    check(
        "ROWS FROM portal Describe retains OIDs, typmod, and binary formats",
        description is not None
        and row_description_type_oids(description) == [23, 1043, 20]
        and row_description_type_modifiers(description) == [-1, 6, -1]
        and row_description_formats(description) == [1, 1, 1],
        described,
    )
    expected_rows = [
        b"\x00\x03\x00\x00\x00\x04\x00\x00\x00\x01\x00\x00\x00\x01x"
        b"\x00\x00\x00\x08\x00\x00\x00\x00\x00\x00\x00\x01",
        b"\x00\x03\x00\x00\x00\x04\x00\x00\x00\x02\xff\xff\xff\xff"
        b"\x00\x00\x00\x08\x00\x00\x00\x00\x00\x00\x00\x02",
    ]
    for index, expected in enumerate(expected_rows):
        execute = frontend_message(b"E", b"rows_from_portal\x00\x00\x00\x00\x01")
        s.sendall(execute + frontend_message(b"S"))
        output = []
        while True:
            item = read_message(s)
            output.append(item)
            if item[0] == b"Z":
                break
        row = next((payload for kind, payload in output if kind == b"D"), None)
        check(
            f"ROWS FROM binary portal page {index + 1} preserves NULL padding",
            row == expected and [kind for kind, _ in output] == [b"D", b"s", b"Z"],
            output,
        )
    s.sendall(frontend_message(b"E", b"rows_from_portal\x00\x00\x00\x00\x01") + frontend_message(b"S"))
    completed = []
    while True:
        item = read_message(s)
        completed.append(item)
        if item[0] == b"Z":
            break
    check(
        "ROWS FROM portal detects exhaustion on the following Execute",
        [kind for kind, _ in completed] == [b"C", b"Z"]
        and completed[0][1] == b"SELECT 0\x00",
        completed,
    )
    s.close()


def test_catalog_srf_identity_and_domain_wire_boundary():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE DOMAIN wire_srf_count AS integer CHECK (VALUE > 0); "
        "CREATE FUNCTION wire_srf_scalar(value wire_srf_count) RETURNS wire_srf_count "
        "LANGUAGE SQL AS 'SELECT $1'; "
        "CREATE FUNCTION wire_srf_record(value integer) "
        "RETURNS TABLE(number integer, source text) LANGUAGE SQL AS 'SELECT 1, ''integer'''; "
        "CREATE FUNCTION wire_srf_record(value wire_srf_count) "
        "RETURNS TABLE(label text, accepted boolean) LANGUAGE SQL AS 'SELECT ''domain'', true'; "
        "CREATE FUNCTION wire_srf_one(value wire_srf_count) "
        "RETURNS TABLE(label text) LANGUAGE SQL AS 'SELECT ''domain'''; "
        "CREATE TABLE wire_srf_input(value wire_srf_count); "
        "INSERT INTO wire_srf_input VALUES (1)",
    )
    check("catalog SRF raw-wire setup", not any(kind == b"E" for kind, _ in setup), setup)

    query = (
        "SELECT wire_srf_scalar(input.value), (wire_srf_record(input.value)).* "
        "FROM wire_srf_input AS input"
    )
    parse = frontend_message(
        b"P", b"wire_srf_statement\x00" + query.encode() + b"\x00\x00\x00"
    )
    bind = frontend_message(
        b"B",
        b"wire_srf_portal\x00wire_srf_statement\x00"
        + struct.pack("!hhhhhh", 0, 0, 3, 1, 1, 1),
    )
    describe = frontend_message(b"D", b"Pwire_srf_portal\x00")
    execute = frontend_message(b"E", b"wire_srf_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in output if kind == b"T"), None)
    row = next((payload for kind, payload in output if kind == b"D"), None)
    expected = (
        b"\x00\x03\x00\x00\x00\x04\x00\x00\x00\x01"
        b"\x00\x00\x00\x06domain\x00\x00\x00\x01\x01"
    )
    check(
        "catalog SRF Describe separates domain identity from wire representation",
        description is not None
        and row_description_type_oids(description) == [23, 25, 16]
        and row_description_formats(description) == [1, 1, 1],
        output,
    )
    check(
        "catalog SRF binary Result uses the domain overload and record shape",
        row == expected,
        row,
    )

    scalar_star = simple_query(s, "SELECT (wire_srf_one(1::wire_srf_count)).*")
    check(
        "single-column RETURNS TABLE is not a record expression",
        any(kind == b"E" for kind, _ in scalar_star) and has_sqlstate(scalar_star, "42809"),
        scalar_star,
    )
    s.close()


def test_bind_rejects_invalid_format_codes_and_lengths():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    parse = frontend_message(b"P", b"\x00SELECT $1\x00\x00\x00")
    invalid_format_bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 1, 2, 1) + struct.pack("!i", 1) + b"1" + struct.pack("!h", 0),
    )
    s.sendall(parse + invalid_format_bind + frontend_message(b"S"))
    out = [read_message(s), read_message(s), read_message(s)]
    check(
        "Bind rejects an unsupported parameter format code",
        [kind for kind, _ in out] == [b"1", b"E", b"Z"] and has_sqlstate(out, "08P01"),
        out,
    )

    parse = frontend_message(b"P", b"\x00SELECT $1\x00\x00\x00")
    invalid_length_bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 0, 1, 1) + struct.pack("!i", -2) + struct.pack("!h", 0),
    )
    s.sendall(parse + invalid_length_bind + frontend_message(b"S"))
    out = [read_message(s), read_message(s), read_message(s)]
    check(
        "Bind rejects a parameter length other than -1 or a byte count",
        [kind for kind, _ in out] == [b"1", b"E", b"Z"] and has_sqlstate(out, "08P01"),
        out,
    )
    s.close()


def test_bind_rejects_mismatched_result_format_count():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    parse = frontend_message(b"P", b"\x00SELECT 1\x00\x00\x00")
    mismatched_formats = frontend_message(
        b"B",
        b"\x00\x00"
        + struct.pack("!hhhhh", 0, 0, 2, 0, 1),
    )
    s.sendall(parse + mismatched_formats + frontend_message(b"S"))
    out = [read_message(s), read_message(s), read_message(s)]
    check(
        "Bind rejects result formats that do not match query columns",
        [kind for kind, _ in out] == [b"1", b"E", b"Z"]
        and has_sqlstate(out, "08P01")
        and b"bind message has 2 result formats but query has 1 columns" in out[1][1],
        out,
    )

    parse = frontend_message(b"P", b"\x00SELECT 1::int4, 2::int4\x00\x00\x00")
    matching_formats = frontend_message(
        b"B",
        b"\x00\x00"
        + struct.pack("!hhhhh", 0, 0, 2, 1, 0),
    )
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + matching_formats + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "Bind keeps each validated result format",
        row == b"\x00\x02\x00\x00\x00\x04\x00\x00\x00\x01\x00\x00\x00\x012",
        out,
    )
    s.close()


def test_cursor_hold_copy_boundary_preserves_snapshot_and_abort_cleanup():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(s, "CREATE TABLE wire_hold_copy(id integer); INSERT INTO wire_hold_copy VALUES (1),(2),(3); DECLARE survivor NO SCROLL CURSOR WITH HOLD FOR SELECT id FROM wire_hold_copy LIMIT 1")
    check("hold COPY: setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    for name, data, state in [("copy_held", b"4\n", None), ("copy_discarded", b"invalid\n", b"22P02")]:
        sql = f"DECLARE {name} NO SCROLL CURSOR WITH HOLD FOR SELECT id FROM wire_hold_copy; COPY wire_hold_copy FROM STDIN"
        s.sendall(frontend_message(b"Q", sql.encode() + b"\x00"))
        result = []
        while True:
            item = read_message(s)
            result.append(item)
            if item[0] in (b"G", b"Z"):
                break
        check("hold COPY: declaration reaches COPY input", result[-1][0] == b"G", result)
        if result[-1][0] != b"G":
            break
        s.sendall(frontend_message(b"d", data) + frontend_message(b"c"))
        while True:
            item = read_message(s)
            result.append(item)
            if item[0] == b"Z":
                break
        errors = [payload for kind, payload in result if kind == b"E"]
        check("hold COPY: transaction completes with the expected status",
              result[-1] == (b"Z", b"I")
              and (not errors if state is None else len(errors) == 1 and b"C" + state + b"\x00" in errors[0]), result)
        if state is None:
            fetched = simple_query(s, "FETCH ALL FROM copy_held; CLOSE copy_held")
            check("hold COPY: the declaration excludes rows inserted by later COPY",
                  not any(kind == b"E" for kind, _ in fetched)
                  and [text_row_fields(payload)[0] for kind, payload in fetched if kind == b"D"] == ["1", "2", "3"], fetched)
        else:
            absent = simple_query(s, "SELECT count(*) FROM pg_cursors WHERE name='copy_discarded'")
            check("hold COPY: abort closes the new cursor", first_text_row(absent) == "0", absent)
    survivor = simple_query(s, "FETCH ALL FROM survivor; CLOSE survivor")
    check("hold COPY: an earlier held cursor survives another transaction's abort", first_text_row(survivor) == "1", survivor)
    simple_query(s, "DROP TABLE wire_hold_copy")
    s.close()


def test_cursor_hold_commits_at_message_and_sync_boundaries():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(s, "CREATE TABLE wire_hold_input(id integer); INSERT INTO wire_hold_input VALUES (1),(2),(3)")
    failed = simple_query(s, "DECLARE discarded NO SCROLL CURSOR WITH HOLD FOR SELECT id FROM wire_hold_input; SELECT 1/0")
    removed = simple_query(s, "SELECT count(*) FROM pg_cursors WHERE name='discarded'")
    check("hold cursor: failed implicit query closes its new cursor",
          not any(kind == b"E" for kind, _ in setup)
          and any(kind == b"E" and b"C22012\x00" in payload for kind, payload in failed)
          and failed[-1] == (b"Z", b"I") and first_text_row(removed) == "0", failed + removed)
    declared = simple_query(s, "DECLARE held NO SCROLL CURSOR WITH HOLD FOR SELECT id FROM wire_hold_input LIMIT 2")
    first = simple_query(s, "BEGIN; FETCH NEXT FROM held; ROLLBACK")
    second = simple_query(s, "FETCH NEXT FROM held")
    simple_query(s, "CLOSE held")
    check("hold cursor: autocommit saves rows and a later rollback keeps position",
          not any(kind == b"E" for messages in (declared, first, second) for kind, _ in messages)
          and declared[-1] == (b"Z", b"I")
          and first_text_row(first) == "1" and first_text_row(second) == "2", declared + first + second)
    setup = simple_query(s,
        "CREATE TABLE wire_hold_gate(id integer); "
        "CREATE FUNCTION wire_hold_check() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN "
        "IF (SELECT count(*) FROM pg_cursors WHERE name='inspected') <> 1 THEN RAISE EXCEPTION 'cursor missing'; END IF; "
        "RAISE EXCEPTION 'cursor visible'; END $$; "
        "CREATE CONSTRAINT TRIGGER wire_hold_check AFTER INSERT ON wire_hold_gate DEFERRABLE INITIALLY DEFERRED "
        "FOR EACH ROW EXECUTE FUNCTION wire_hold_check()")
    inspected = simple_query(s, "DECLARE inspected CURSOR WITH HOLD FOR SELECT id FROM wire_hold_input; INSERT INTO wire_hold_gate VALUES (1)")
    check("hold cursor: implicit commit triggers see the connection's cursor catalog",
          not any(kind == b"E" for kind, _ in setup)
          and any(kind == b"E" and b"CP0001\x00" in payload and b"Mcursor visible\x00" in payload for kind, payload in inspected)
          and inspected[-1] == (b"Z", b"I"), setup + inspected)
    simple_query(s, "DROP TABLE wire_hold_gate; DROP FUNCTION wire_hold_check()")
    parse = frontend_message(b"P", b"hold_statement\x00DECLARE held SCROLL CURSOR WITH HOLD FOR SELECT id FROM wire_hold_input\x00\x00\x00")
    bind = frontend_message(b"B", b"\x00hold_statement\x00" + struct.pack("!hhh", 0, 0, 0))
    s.sendall(parse + bind + frontend_message(b"E", b"\x00" + struct.pack("!i", 0)) + frontend_message(b"S"))
    declared = []
    while True:
        item = read_message(s)
        declared.append(item)
        if item[0] == b"Z":
            break
    first = simple_query(s, "BEGIN; FETCH NEXT FROM held; ROLLBACK")
    last = simple_query(s, "FETCH LAST FROM held")
    cleanup = simple_query(s, "CLOSE held; DROP TABLE wire_hold_input")
    check("hold cursor: Sync commits the extended-protocol declaration",
          not any(kind == b"E" for messages in (declared, first, last, cleanup) for kind, _ in messages)
          and declared[-1] == (b"Z", b"I")
          and first_text_row(first) == "1" and first_text_row(last) == "3", declared + first + last + cleanup)
    s.close()


def test_cursor_preserves_declared_null_parameter_after_first_hundred():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    simple_query(s, "BEGIN")
    query = (
        "DECLARE wire_typed_cursor NO SCROLL CURSOR FOR "
        "SELECT pg_typeof($101)::text AS kind, $101 AS value"
    )
    parameter_count = 101
    parse = frontend_message(
        b"P", b"wire_typed_statement\x00" + query.encode() + b"\x00"
        + struct.pack("!h", parameter_count) + struct.pack("!i", 1082) * parameter_count,
    )
    bind = frontend_message(
        b"B", b"\x00wire_typed_statement\x00" + struct.pack("!hh", 0, parameter_count)
        + struct.pack("!i", -1) * parameter_count + struct.pack("!h", 0),
    )
    s.sendall(
        parse + bind + frontend_message(b"E", b"\x00" + struct.pack("!i", 0))
        + frontend_message(b"S")
    )
    opened = []
    while True:
        item = read_message(s)
        opened.append(item)
        if item[0] == b"Z":
            break
    check(
        "cursor captures all declared null parameter types",
        not any(kind == b"E" for kind, _ in opened)
        and (b"C", b"DECLARE CURSOR\x00") in opened,
        opened,
    )
    fetched = simple_query(s, "FETCH NEXT FROM wire_typed_cursor")
    description = next((payload for kind, payload in fetched if kind == b"T"), None)
    row = next((payload for kind, payload in fetched if kind == b"D"), None)
    check(
        "cursor retains date type for null $101 after opening command ends",
        description is not None and row_description_type_oids(description) == [25, 1082]
        and row == struct.pack("!hi", 2, 4) + b"date" + struct.pack("!i", -1),
        fetched,
    )
    simple_query(s, "ROLLBACK")
    s.close()


def test_nested_function_parameters_keep_their_declaration_over_wire_types():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE FUNCTION wire_parameter_scope(integer) RETURNS text LANGUAGE SQL "
        "AS 'SELECT pg_typeof($1)::text'; "
        "CREATE FUNCTION wire_positional_cursor(date) RETURNS refcursor LANGUAGE plpgsql AS $$ "
        "DECLARE c refcursor := 'wire_positional'; BEGIN "
        "OPEN c FOR SELECT pg_typeof($1)::text AS kind, $1 AS value; RETURN c; END $$; "
        "CREATE DOMAIN wire_argument_day AS date; "
        "CREATE FUNCTION wire_positional_domain(wire_argument_day) RETURNS refcursor LANGUAGE plpgsql AS $$ "
        "DECLARE c refcursor := 'wire_domain'; BEGIN "
        "OPEN c FOR SELECT pg_typeof($1)::text AS kind, $1 AS value; RETURN c; END $$; "
        "CREATE FUNCTION wire_dynamic_cursor(integer) RETURNS refcursor LANGUAGE plpgsql AS $$ "
        "DECLARE c refcursor := 'wire_dynamic'; d date; BEGIN "
        "OPEN c FOR EXECUTE 'SELECT pg_typeof($1)::text AS kind, $1 AS value' USING d; RETURN c; END $$",
    )
    check("nested parameter type fixture succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    for query, input_oid, expected, cursor_kind in [
        ("SELECT wire_parameter_scope($1::integer)", 20, "integer", None),
        ("SELECT wire_positional_cursor($1::date)", 25, "wire_positional", "date"),
        ("SELECT wire_positional_domain($1::wire_argument_day)", 25, "wire_domain", "wire_argument_day"),
        ("SELECT wire_dynamic_cursor($1::integer)", 20, "wire_dynamic", "date"),
    ]:
        simple_query(s, "BEGIN")
        parse = frontend_message(b"P", b"\x00" + query.encode() + b"\x00" + struct.pack("!hi", 1, input_oid))
        bind = frontend_message(b"B", b"\x00\x00" + struct.pack("!hhih", 0, 1, -1, 0))
        s.sendall(parse + bind + frontend_message(b"E", b"\x00" + struct.pack("!i", 0)) + frontend_message(b"S"))
        output = []
        while True:
            item = read_message(s)
            output.append(item)
            if item[0] == b"Z":
                break
        check("callee parameter declaration overrides caller Bind type", first_text_row(output) == expected, output)
        if cursor_kind is not None:
            output = simple_query(s, "FETCH NEXT FROM " + expected)
            description = next((payload for kind, payload in output if kind == b"T"), None)
            row = next((payload for kind, payload in output if kind == b"D"), None)
            check(
                "cursor preserves the declared null type and exposes its wire representation",
                description is not None and row_description_type_oids(description) == [25, 1082]
                and row == struct.pack("!hi", 2, len(cursor_kind)) + cursor_kind.encode() + struct.pack("!i", -1),
                output,
            )
        simple_query(s, "ROLLBACK")
    simple_query(s, "DROP FUNCTION wire_parameter_scope(integer); DROP FUNCTION wire_positional_cursor(date); "
                 "DROP FUNCTION wire_positional_domain(wire_argument_day); DROP FUNCTION wire_dynamic_cursor(integer); "
                 "DROP DOMAIN wire_argument_day")
    s.close()


def test_routine_contract_infers_untyped_parse_parameter():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE OR REPLACE FUNCTION wire_inferred_standard(value integer) "
        "RETURNS integer LANGUAGE SQL RETURN value + 1",
    )
    check(
        "routine parameter inference setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    query = "SELECT wire_inferred_standard($1)"
    parse = frontend_message(
        b"P",
        b"wire_inferred_statement\x00" + query.encode() + b"\x00" + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Swire_inferred_statement\x00")
    bind_body = b"wire_inferred_portal\x00wire_inferred_statement\x00"
    bind_body += struct.pack("!hh", 1, 1)
    bind_body += struct.pack("!hi", 1, 4) + struct.pack("!i", 41)
    bind_body += struct.pack("!hh", 1, 1)
    bind = frontend_message(b"B", bind_body)
    execute = frontend_message(b"E", b"wire_inferred_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + describe + bind + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    parameter_description = next((payload for kind, payload in output if kind == b"t"), None)
    row = next((payload for kind, payload in output if kind == b"D"), None)
    check(
        "routine declaration determines ParameterDescription OID",
        parameter_description == struct.pack("!hi", 1, 23),
        output,
    )
    check(
        "inferred routine parameter accepts binary integer Bind",
        not any(kind == b"E" for kind, _ in output)
        and row == b"\x00\x01\x00\x00\x00\x04" + struct.pack("!i", 42),
        output,
    )
    s.close()


def test_plpgsql_catalog_locals_extend_bind_and_result_contracts():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TYPE wire_local_state AS ENUM ('ready', 'done'); "
        "CREATE TYPE wire_local_pair AS (number integer, label text); "
        "CREATE DOMAIN wire_local_positive AS integer CHECK (VALUE > 0); "
        "CREATE FUNCTION wire_catalog_local(value wire_local_positive) RETURNS text "
        "LANGUAGE plpgsql AS 'DECLARE checked wire_local_positive := value; "
        "state wire_local_state := ''ready''; pair wire_local_pair; BEGIN "
        "checked := checked + 1; state := ''done''; "
        "pair := ROW(checked, state::text); "
        "RETURN pair.number::text || '':'' || pair.label; END'",
    )
    check(
        "catalog local raw-wire setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    domain_oid = int(
        first_text_row(
            simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_local_positive'")
        )
    )
    parse = frontend_message(
        b"P",
        b"wire_catalog_local_statement\x00SELECT wire_catalog_local($1)\x00"
        + struct.pack("!h", 0),
    )
    describe_statement = frontend_message(b"D", b"Swire_catalog_local_statement\x00")
    bind_body = b"wire_catalog_local_portal\x00wire_catalog_local_statement\x00"
    bind_body += struct.pack("!hh", 1, 1)
    bind_body += struct.pack("!hi", 1, 4) + struct.pack("!i", 4)
    bind_body += struct.pack("!hh", 1, 1)
    bind = frontend_message(b"B", bind_body)
    describe_portal = frontend_message(b"D", b"Pwire_catalog_local_portal\x00")
    execute = frontend_message(b"E", b"wire_catalog_local_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + describe_statement + bind + describe_portal + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    parameter_description = next((payload for kind, payload in output if kind == b"t"), None)
    description = next((payload for kind, payload in reversed(output) if kind == b"T"), None)
    row = next((payload for kind, payload in output if kind == b"D"), None)
    check(
        "catalog local Parse infers the domain parameter OID",
        parameter_description == struct.pack("!hi", 1, domain_oid),
        output,
    )
    check(
        "catalog local Bind and Result retain binary representations",
        not any(kind == b"E" for kind, _ in output)
        and description is not None
        and row_description_type_oids(description) == [25]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x065:done",
        output,
    )
    s.close()


def test_plpgsql_declaration_contracts_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TYPE wire_declaration_pair AS (id integer, label text); "
        "CREATE TABLE wire_declaration_rows (id integer, label text); "
        "INSERT INTO wire_declaration_rows VALUES (7, 'row'); "
        "CREATE FUNCTION wire_declaration_contract() RETURNS text LANGUAGE plpgsql AS "
        "'DECLARE typed_id wire_declaration_rows.id%TYPE := 7; "
        "table_row wire_declaration_rows%ROWTYPE; "
        "composite_row wire_declaration_pair%ROWTYPE; dynamic_row RECORD; "
        "dynamic_execute RECORD; fixed CONSTANT integer := 9; required integer NOT NULL := 4; "
        "BEGIN SELECT id, label INTO table_row FROM wire_declaration_rows WHERE id = typed_id; "
        "SELECT id, label INTO composite_row FROM wire_declaration_rows WHERE id = typed_id; "
        "SELECT id, label INTO dynamic_row FROM wire_declaration_rows WHERE id = typed_id; "
        "EXECUTE ''SELECT id, label FROM wire_declaration_rows WHERE id = 7'' INTO dynamic_execute; "
        "RETURN typed_id::text || '':'' || table_row.label || '':'' || composite_row.label || '':'' "
        "|| dynamic_row.label || '':'' || dynamic_execute.label || '':'' || fixed::text || '':'' "
        "|| required::text; END'",
    )
    check(
        "declaration-contract raw-wire setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    parse = frontend_message(
        b"P",
        b"wire_declaration_contract_statement\x00SELECT wire_declaration_contract()\x00"
        + struct.pack("!h", 0),
    )
    bind = frontend_message(
        b"B",
        b"wire_declaration_contract_portal\x00wire_declaration_contract_statement\x00"
        + struct.pack("!hhh", 0, 0, 0),
    )
    describe = frontend_message(b"D", b"Pwire_declaration_contract_portal\x00")
    execute = frontend_message(b"E", b"wire_declaration_contract_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in output if kind == b"T"), None)
    row = next((payload for kind, payload in output if kind == b"D"), None)
    check(
        "declaration contracts survive Parse, Bind, Describe, and portal execution",
        not any(kind == b"E" for kind, _ in output)
        and description is not None
        and row_description_type_oids(description) == [25]
        and row is not None
        and text_row_fields(row) == ["7:row:row:row:row:9:4"],
        output,
    )
    s.close()


def test_portal_describe_preserves_type_modifier():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    parse = frontend_message(b"P", b"\x00SELECT 'abc'::varchar(3) AS value\x00\x00\x00")
    bind = frontend_message(
        b"B",
        b"typed_portal\x00\x00" + struct.pack("!hhh", 0, 0, 1) + struct.pack("!h", 1),
    )
    describe = frontend_message(b"D", b"Ptyped_portal\x00")
    s.sendall(parse + bind + describe + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    check(
        "portal Describe preserves varchar typmod and result format",
        description is not None
        and row_description_type_oids(description) == [1043]
        and row_description_type_modifiers(description) == [7]
        and row_description_formats(description) == [1],
        out,
    )
    s.close()


def test_builtin_function_result_types_and_binary_json():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    parse = frontend_message(
        b"P",
        b"\x00SELECT jsonb_set('{\"a\": 1}'::jsonb, '{a}', '2'::jsonb), "
        b"json_strip_nulls('{\"a\": null}'::json), "
        b"'strict $.a[*]'::jsonpath\x00\x00\x00",
    )
    bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 0, 0, 3) + struct.pack("!hhh", 1, 1, 1),
    )
    describe = frontend_message(b"D", b"P\x00")
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "typed JSON functions preserve Describe OIDs and binary formats",
        description is not None
        and row_description_type_oids(description) == [3802, 114, 4072]
        and row_description_formats(description) == [1, 1, 1],
        out,
    )
    expected = (
        b"\x00\x03"
        + struct.pack("!i", len(b'\x01{\"a\": 2}'))
        + b'\x01{\"a\": 2}'
        + struct.pack("!i", len(b"{}"))
        + b"{}"
        + struct.pack("!i", len(b'\x01strict $.\"a\"[*]'))
        + b'\x01strict $.\"a\"[*]'
    )
    check("typed JSON functions preserve binary result bytes", row == expected, row)

    parse = frontend_message(b"P", b"\x00SELECT pg_typeof(7)\x00\x00\x00")
    bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 0, 0, 1) + struct.pack("!h", 1),
    )
    describe = frontend_message(b"D", b"P\x00")
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "pg_typeof preserves regtype Describe and binary format",
        description is not None
        and row_description_type_oids(description) == [2206]
        and row_description_formats(description) == [1],
        out,
    )
    check(
        "pg_typeof preserves referenced OID in binary result",
        row == b"\x00\x01\x00\x00\x00\x04\x00\x00\x00\x17",
        row,
    )
    simple_query(
        s,
        "CREATE TABLE wire_regtype_value (value regtype DEFAULT 'integer'::regtype); "
        "INSERT INTO wire_regtype_value DEFAULT VALUES",
    )
    parse = frontend_message(b"P", b"\x00SELECT value FROM wire_regtype_value\x00\x00\x00")
    bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 0, 0, 1) + struct.pack("!h", 1),
    )
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "stored regtype preserves Describe and binary result bytes",
        description is not None
        and row_description_type_oids(description) == [2206]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x04\x00\x00\x00\x17",
        out,
    )
    simple_query(
        s,
        "CREATE ROLE wire_catalog_role; "
        "CREATE SCHEMA wire_catalog_schema; "
        "CREATE TABLE wire_catalog_reference (id integer); "
        "CREATE TABLE wire_catalog_value ("
        "  relation_value regclass DEFAULT 'wire_catalog_reference'::regclass, "
        "  role_value regrole DEFAULT 'wire_catalog_role'::regrole, "
        "  schema_value regnamespace DEFAULT 'wire_catalog_schema'::regnamespace, "
        "  operator_value regoperator DEFAULT '+(integer,integer)'::regoperator"
        "); "
        "INSERT INTO wire_catalog_value DEFAULT VALUES",
    )
    relation_oid = int(
        first_text_row(
            simple_query(s, "SELECT oid FROM pg_class WHERE relname = 'wire_catalog_reference'")
        )
    )
    parse = frontend_message(b"P", b"\x00SELECT relation_value FROM wire_catalog_value\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "stored regclass preserves Describe and binary result bytes",
        description is not None
        and row_description_type_oids(description) == [2205]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x04" + struct.pack("!i", relation_oid),
        out,
    )
    parse = frontend_message(b"P", b"\x00SELECT operator_value FROM wire_catalog_value\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "stored regoperator preserves Describe and binary result bytes",
        description is not None
        and row_description_type_oids(description) == [2204]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x04" + struct.pack("!i", 551),
        out,
    )
    s.close()


def test_generate_series_result_types_and_binary_format():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    def run(text, expected_oid, expected_width=None):
        parse = frontend_message(b"P", b"\x00" + text.encode() + b"\x00\x00\x00")
        bind = frontend_message(b"B", b"\x00\x00" + struct.pack("!hhh", 0, 0, 1) + struct.pack("!h", 1))
        describe = frontend_message(b"D", b"P\x00")
        execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
        s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
        out = []
        while True:
            item = read_message(s)
            out.append(item)
            if item[0] == b"Z":
                break
        description = next((payload for kind, payload in out if kind == b"T"), None)
        rows = [payload for kind, payload in out if kind == b"D"]
        check(
            f"generate_series {expected_oid}: binary Result metadata",
            description is not None
            and row_description_type_oids(description) == [expected_oid]
            and row_description_formats(description) == [1]
            and len(rows) == 3
            and (
                expected_width is None
                or all(
                    len(row) == 6 + expected_width
                    and struct.unpack("!i", row[2:6])[0] == expected_width
                    for row in rows
                )
            ),
            out,
        )

    run("SELECT generate_series(1, 3)", 23, 4)
    run("SELECT generate_series(1, 3::bigint)", 20, 8)
    run(
        "SELECT generate_series('2000-01-01'::timestamp, '2000-01-03'::timestamp, '1 day'::interval)",
        1114,
        8,
    )
    run("SELECT generate_series(1.5::numeric, 2.5::numeric, 0.5::numeric)", 1700)
    s.close()


def test_parse_rejects_invalid_type_counts_and_trailing_bytes():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    negative_count = frontend_message(b"P", b"\x00SELECT 1\x00" + struct.pack("!h", -1))
    s.sendall(negative_count + frontend_message(b"S"))
    out = [read_message(s), read_message(s)]
    check(
        "Parse rejects a negative parameter-type count",
        [kind for kind, _ in out] == [b"E", b"Z"] and has_sqlstate(out, "08P01"),
        out,
    )

    trailing = frontend_message(b"P", b"\x00SELECT 1\x00\x00\x00x")
    s.sendall(trailing + frontend_message(b"S"))
    out = [read_message(s), read_message(s)]
    check(
        "Parse rejects trailing bytes",
        [kind for kind, _ in out] == [b"E", b"Z"] and has_sqlstate(out, "08P01"),
        out,
    )
    s.close()


def test_partition_move_deferred_constraints():
    connection = connect()
    connection.sendall(startup_payload(0))
    drain_startup(connection)
    setup = simple_query(connection,
        "DROP TABLE IF EXISTS wire_move_child CASCADE; "
        "DROP TABLE IF EXISTS wire_move_parent CASCADE; "
        "DROP TABLE IF EXISTS wire_move_source; "
        "CREATE TABLE wire_move_parent (id integer PRIMARY KEY); "
        "INSERT INTO wire_move_parent VALUES (1); "
        "CREATE TABLE wire_move_child (bucket integer, parent_id integer, "
        "CONSTRAINT wire_move_fk FOREIGN KEY (parent_id) REFERENCES wire_move_parent(id) "
        "DEFERRABLE INITIALLY DEFERRED) PARTITION BY RANGE (bucket); "
        "CREATE TABLE wire_move_low PARTITION OF wire_move_child FOR VALUES FROM (0) TO (10); "
        "CREATE TABLE wire_move_high PARTITION OF wire_move_child FOR VALUES FROM (10) TO (20); "
        "INSERT INTO wire_move_child VALUES (1, 1); "
        "CREATE TABLE wire_move_source (bucket integer, parent_id integer); "
        "INSERT INTO wire_move_source VALUES (11, 99)")
    check("partition move: setup", not any(kind == b"E" for kind, _ in setup), setup)
    for label, mutation in (
        ("UPDATE", "UPDATE wire_move_child SET bucket = 11, parent_id = 99"),
        ("MERGE", "MERGE INTO wire_move_child AS target USING wire_move_source AS source ON true "
         "WHEN MATCHED THEN UPDATE SET bucket = source.bucket, parent_id = source.parent_id"),
    ):
        simple_query(connection, "BEGIN")
        changed = simple_query(connection, mutation)
        check(f"partition move: {label} defers the foreign key check",
              not any(kind == b"E" for kind, _ in changed), changed)
        committed = simple_query(connection, "COMMIT")
        check(f"partition move: {label} commit rejects the new invalid row",
              has_sqlstate(committed, "23503"), committed)
        rows = simple_query(connection, "SELECT bucket, parent_id FROM wire_move_child")
        check(f"partition move: {label} failure restores the original row",
              [text_row_fields(payload) for kind, payload in rows if kind == b"D"] == [["1", "1"]], rows)
    valid = simple_query(connection, "BEGIN; UPDATE wire_move_child SET bucket = 11; COMMIT")
    check("partition move: a valid foreign key commits", not any(kind == b"E" for kind, _ in valid), valid)
    rows = simple_query(connection, "SELECT bucket, parent_id FROM wire_move_child")
    check("partition move: committed row is in the new partition",
          [text_row_fields(payload) for kind, payload in rows if kind == b"D"] == [["11", "1"]], rows)
    simple_query(connection, "DROP TABLE wire_move_child; DROP TABLE wire_move_source; DROP TABLE wire_move_parent")
    connection.close()


def test_replication_snapshot_lifetime():
    setup = connect()
    setup.sendall(startup_payload(0))
    drain_startup(setup)
    simple_query(setup, "DROP TABLE IF EXISTS wire_snapshot_source; "
                 "CREATE TABLE wire_snapshot_source (id integer); "
                 "INSERT INTO wire_snapshot_source VALUES (1)")
    for suffix, command in (("identify", "IDENTIFY_SYSTEM"), ("sql", "SELECT 1")):
        slot = f"wire_snapshot_{suffix}"
        simple_query(setup, "UPDATE wire_snapshot_source SET id = 1")
        exporter = connect()
        exporter.sendall(startup_payload(0, parameters=(("replication", "database"),)))
        drain_startup(exporter)
        exported = simple_query(exporter, f"CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput EXPORT_SNAPSHOT")
        fields = next((text_row_fields(payload) for kind, payload in exported if kind == b"D"), None)
        check(f"snapshot {suffix}: slot exports an identifier",
              fields is not None and len(fields) == 4 and fields[2] is not None, exported)
        if fields is None or len(fields) != 4 or fields[2] is None:
            exporter.close()
            continue
        identifier = fields[2].replace("'", "''")
        for label, begin, expected in (
            ("read committed", "BEGIN", "0A000"),
            ("after a query", "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1", "25001"),
            ("inside a savepoint", "BEGIN ISOLATION LEVEL REPEATABLE READ; SAVEPOINT snapshot_guard", "25001"),
        ):
            rejected = simple_query(setup, begin + "; SET TRANSACTION SNAPSHOT 'not-a-snapshot'")
            check(f"snapshot {suffix}: {label} rejects before name validation",
                  has_sqlstate(rejected, expected), rejected)
            simple_query(setup, "ROLLBACK")
        serializable = simple_query(setup, "BEGIN ISOLATION LEVEL SERIALIZABLE; "
                                     f"SET TRANSACTION SNAPSHOT '{identifier}'")
        check(f"snapshot {suffix}: serializable import rejects a non-serializable source",
              has_sqlstate(serializable, "0A000"), serializable)
        simple_query(setup, "ROLLBACK")
        peer = connect()
        peer.sendall(startup_payload(0, parameters=(("database", "template1"),)))
        drain_startup(peer)
        foreign = simple_query(peer, "BEGIN ISOLATION LEVEL REPEATABLE READ; "
                               f"SET TRANSACTION SNAPSHOT '{identifier}'")
        check(f"snapshot {suffix}: another database cannot import it",
              has_sqlstate(foreign, "0A000"), foreign)
        simple_query(peer, "ROLLBACK")
        peer.close()
        simple_query(setup, "UPDATE wire_snapshot_source SET id = 20")
        importer = connect()
        importer.sendall(startup_payload(0))
        drain_startup(importer)
        imported = simple_query(importer,
            "BEGIN ISOLATION LEVEL REPEATABLE READ; "
            f"SET TRANSACTION SNAPSHOT '{identifier}'; SELECT id FROM wire_snapshot_source")
        check(f"snapshot {suffix}: import preserves the original row",
              not any(kind == b"E" for kind, _ in imported) and first_text_row(imported) == "1", imported)
        expired = simple_query(exporter, command)
        check(f"snapshot {suffix}: next command succeeds",
              not any(kind == b"E" for kind, _ in expired), expired)
        late = simple_query(setup, "BEGIN ISOLATION LEVEL REPEATABLE READ; "
                            f"SET TRANSACTION SNAPSHOT '{identifier}'")
        expected_message = f'snapshot "{fields[2]}" does not exist'.encode()
        check(f"snapshot {suffix}: next command expires new imports",
              has_sqlstate(late, "42704")
              and any(kind == b"E" and b"M" + expected_message + b"\x00" in payload
                      for kind, payload in late), late)
        malformed = simple_query(setup, "ROLLBACK; BEGIN ISOLATION LEVEL REPEATABLE READ; "
                                 "SET TRANSACTION SNAPSHOT 'not-a-snapshot'")
        check(f"snapshot {suffix}: malformed names use a distinct SQLSTATE",
              has_sqlstate(malformed, "22023")
              and any(kind == b"E" and b'Minvalid snapshot identifier: "not-a-snapshot"\x00' in payload
                      for kind, payload in malformed), malformed)
        unknown = simple_query(setup, "ROLLBACK; BEGIN ISOLATION LEVEL REPEATABLE READ; "
                               "SET TRANSACTION SNAPSHOT 'ABC'")
        check(f"snapshot {suffix}: validly formed unissued names do not exist",
              has_sqlstate(unknown, "42704")
              and any(kind == b"E" and b'Msnapshot "ABC" does not exist\x00' in payload
                      for kind, payload in unknown), unknown)
        simple_query(setup, "ROLLBACK")
        retained = simple_query(importer, "SELECT id FROM wire_snapshot_source; COMMIT")
        check(f"snapshot {suffix}: successful import survives exporter expiration",
              not any(kind == b"E" for kind, _ in retained) and first_text_row(retained) == "1", retained)
        importer.close()
        exporter.close()
        dropped = simple_query(setup, f"SELECT pg_drop_replication_slot('{slot}')")
        check(f"snapshot {suffix}: slot cleanup succeeds", not any(kind == b"E" for kind, _ in dropped), dropped)
    simple_query(setup, "DROP TABLE wire_snapshot_source")
    setup.close()


def test_logical_replication_simple_query_mode():
    s = connect()
    s.sendall(startup_payload(0, parameters=(("replication", "database"),)))
    drain_startup(s)

    out = simple_query(s, "SELECT 1")
    check(
        "logical replication accepts ordinary simple SQL",
        [m for m, _ in out] == [b"T", b"D", b"C", b"Z"],
        [m for m, _ in out],
    )

    out = simple_query(s, "IDENTIFY_SYSTEM")
    types = [m for m, _ in out]
    check("logical IDENTIFY_SYSTEM result framing", types == [b"T", b"D", b"C", b"Z"], types)
    if types == [b"T", b"D", b"C", b"Z"]:
        check(
            "logical IDENTIFY_SYSTEM timeline is int8",
            row_description_type_oids(out[0][1]) == [25, 20, 25, 25],
            row_description_type_oids(out[0][1]),
        )
    s.close()


def test_pgoutput_composite_tuples_use_current_fields():
    # A stored composite whose type dropped an attribute and holds an enum
    # streams as record_out and record_send give it: current fields only,
    # the enum by label (measured on PostgreSQL 18.6).
    setup = connect()
    setup.sendall(startup_payload(0))
    drain_startup(setup)
    simple_query(
        setup,
        "DROP PUBLICATION IF EXISTS wire_composite_pub; "
        "DROP TABLE IF EXISTS wire_composite; "
        "DROP TYPE IF EXISTS wire_composite_row; "
        "DROP TYPE IF EXISTS wire_composite_mood; "
        "CREATE TYPE wire_composite_mood AS ENUM ('sad', 'ok', 'happy'); "
        "CREATE TYPE wire_composite_row AS (m wire_composite_mood, gone int, n text); "
        "ALTER TYPE wire_composite_row DROP ATTRIBUTE gone; "
        "CREATE TABLE wire_composite (id int, v wire_composite_row); "
        "CREATE PUBLICATION wire_composite_pub FOR TABLE wire_composite",
    )
    payloads = {}
    for binary in (False, True):
        slot = "wire_composite_binary" if binary else "wire_composite_text"
        stream = connect()
        stream.sendall(startup_payload(0, parameters=(("replication", "database"),)))
        drain_startup(stream)
        simple_query(stream, f"CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput NOEXPORT_SNAPSHOT")
        options = "proto_version '1', publication_names 'wire_composite_pub'"
        if binary:
            options += ", binary 'true'"
        stream.sendall(
            frontend_message(b"Q", f"START_REPLICATION SLOT {slot} LOGICAL 0/0 ({options})".encode() + b"\x00")
        )
        kind, payload = read_message(stream)
        check(f"pgoutput composite stream {slot} enters CopyBoth", kind == b"W", (kind, payload))
        simple_query(setup, f"INSERT INTO wire_composite VALUES ({int(binary)}, ROW('happy', 'x y'))")
        for _ in range(128):
            kind, payload = read_message(stream)
            if kind == b"d" and len(payload) > 25 and payload[:1] == b"w":
                if payload[25:26] == b"I":
                    payloads[binary] = payload[25:]
                if payload[25:26] == b"C":
                    stream.sendall(standby_status(struct.unpack("!Q", payload[9:17])[0]))
                    break
        stream.close()
        simple_query(setup, f"SELECT pg_drop_replication_slot('{slot}')")
    text = payloads.get(False, b"")
    check(
        "pgoutput text composite tuple is record_out of the current fields",
        text.endswith(b"t\x00\x00\x00\x0d(happy,\"x y\")"),
        text,
    )
    binary = payloads.get(True, b"")
    marker = binary.find(b"\x00\x00\x00\x02", len(binary) - 40)
    check(
        "pgoutput binary composite tuple is record_send of the current fields",
        marker > 0
        and binary[marker + 8:] == b"\x00\x00\x00\x05happy\x00\x00\x00\x19\x00\x00\x00\x03x y",
        binary,
    )
    simple_query(
        setup,
        "DROP PUBLICATION wire_composite_pub; DROP TABLE wire_composite; "
        "DROP TYPE wire_composite_row; DROP TYPE wire_composite_mood",
    )
    setup.close()


def test_pgoutput_startup_options_and_default_text_tuples():
    setup = connect()
    setup.sendall(startup_payload(0))
    drain_startup(setup)
    simple_query(
        setup,
        "DROP PUBLICATION IF EXISTS \"wire, replication\"; "
        "DROP PUBLICATION IF EXISTS wire_replication_pub; "
        "DROP PUBLICATION IF EXISTS wire_replication_projection_left, wire_replication_projection_right; "
        "DROP TABLE IF EXISTS wire_replication_two; "
        "DROP TABLE IF EXISTS wire_replication; "
        "DROP TABLE IF EXISTS wire_replication_projection; "
        "DROP TYPE IF EXISTS wire_replication_state; "
        "CREATE TYPE wire_replication_state AS ENUM ('ready'); "
        "CREATE TABLE wire_replication (id integer); "
        "CREATE TABLE wire_replication_two (id integer, state wire_replication_state); "
        "CREATE TABLE wire_replication_projection (id integer PRIMARY KEY, left_value text, right_value text); "
        "CREATE PUBLICATION wire_replication_pub FOR TABLE wire_replication WHERE (id > 0) "
        "WITH (publish = 'insert'); "
        "CREATE PUBLICATION \"wire, replication\" FOR TABLE wire_replication_two",
    )

    stream = connect()
    stream.sendall(startup_payload(0, parameters=(("replication", "database"),)))
    drain_startup(stream)
    simple_query(
        stream,
        "CREATE_REPLICATION_SLOT wire_replication_slot LOGICAL pgoutput NOEXPORT_SNAPSHOT",
    )
    stream.sendall(
        frontend_message(
            b"Q",
            b"START_REPLICATION SLOT wire_replication_slot LOGICAL 0/0 "
            b"(proto_version '1', publication_names 'wire_replication_pub,\"wire, replication\"')\x00",
        )
    )
    kind, payload = read_message(stream)
    check("pgoutput START_REPLICATION enters CopyBoth", kind == b"W", (kind, payload))

    # A client may ping a quiet publisher by requesting an immediate status
    # reply. The server must return the replication-protocol `k` envelope,
    # not an empty CopyData frame or a pgoutput plugin message.
    stream.sendall(standby_status(0, reply_requested=True))
    keepalive = None
    for _ in range(64):
        kind, payload = read_message(stream)
        if kind == b"d" and len(payload) == 18 and payload[:1] == b"k":
            keepalive = payload
            break
        if kind == b"d" and len(payload) > 25 and payload[:1] == b"w" and payload[25:26] == b"C":
            stream.sendall(standby_status(struct.unpack("!Q", payload[9:17])[0]))
    keepalive_end_lsn = struct.unpack("!Q", keepalive[1:9])[0] if keepalive else None
    check(
        "standby reply request receives a primary keepalive",
        keepalive is not None
        and keepalive[-1:] == b"\x01"
        and keepalive_end_lsn is not None,
        keepalive,
    )

    simple_query(
        setup,
        "BEGIN; INSERT INTO wire_replication VALUES (-42); INSERT INTO wire_replication VALUES (42); "
        "INSERT INTO wire_replication_two VALUES (7, 'ready'); COMMIT",
    )
    inserts = []
    plugins = []
    for _ in range(128):
        kind, payload = read_message(stream)
        if kind == b"d" and len(payload) > 25 and payload[:1] == b"w":
            plugins.append(payload[25:26])
            if payload[25:26] == b"I":
                inserts.append(payload)
        if kind == b"d" and len(payload) > 25 and payload[:1] == b"w" and payload[25:26] == b"C":
            end_lsn = struct.unpack("!Q", payload[9:17])[0]
            stream.sendall(standby_status(end_lsn))
            if len(inserts) == 2:
                break
    check(
        "pgoutput publication union emits both text tuples exactly once",
        len(inserts) == 2
        and any(payload.endswith(b"42") for payload in inserts)
        and not any(payload.endswith(b"-42") for payload in inserts)
        and any(payload.endswith(b"ready") and b"\x00\x00\x00\x01" in payload for payload in inserts),
        inserts,
    )
    check(
        "pgoutput Type precedes Relation for enum columns",
        any(plugins[index:index + 2] == [b"Y", b"R"] for index in range(len(plugins) - 1)),
        plugins,
    )

    stream.close()

    message_stream = connect()
    message_stream.sendall(
        startup_payload(0, parameters=(("replication", "database"),))
    )
    drain_startup(message_stream)
    simple_query(
        message_stream,
        "CREATE_REPLICATION_SLOT wire_replication_messages LOGICAL pgoutput NOEXPORT_SNAPSHOT",
    )
    message_stream.sendall(
        frontend_message(
            b"Q",
            b"START_REPLICATION SLOT wire_replication_messages LOGICAL 0/0 "
            b"(proto_version '4', publication_names 'wire_replication_pub', messages 'true')\x00",
        )
    )
    kind, payload = read_message(message_stream)
    check(
        "pgoutput messages=true enters CopyBoth",
        kind == b"W",
        (kind, payload),
    )
    emitted = simple_query(
        setup,
        "BEGIN; "
        "SELECT pg_logical_emit_message(true, 'wire-before', 'before'); "
        "INSERT INTO wire_replication VALUES (99); "
        "SELECT pg_logical_emit_message(true, 'wire-after', '\\x610062'::bytea); "
        "COMMIT",
    )
    check(
        "pg_logical_emit_message SQL calls commit with their transaction",
        not any(kind == b"E" for kind, _ in emitted),
        emitted,
    )
    message_tags = []
    logical_messages = []
    end_lsn = 0
    for _ in range(128):
        kind, payload = read_message(message_stream)
        if kind != b"d" or len(payload) <= 25 or payload[:1] != b"w":
            continue
        plugin = payload[25:]
        message_tags.append(plugin[:1])
        if plugin[:1] == b"M":
            flags = plugin[1]
            message_lsn = struct.unpack("!Q", plugin[2:10])[0]
            prefix_end = plugin.index(b"\x00", 10)
            content_length = struct.unpack(
                "!I", plugin[prefix_end + 1 : prefix_end + 5]
            )[0]
            content = plugin[prefix_end + 5 :]
            logical_messages.append(
                (flags, message_lsn, plugin[10:prefix_end], content_length, content)
            )
        if plugin[:1] == b"C":
            end_lsn = struct.unpack("!Q", payload[9:17])[0]
            message_stream.sendall(standby_status(end_lsn))
            break
    before_index = next(
        (index for index, message in enumerate(logical_messages) if message[2] == b"wire-before"),
        None,
    )
    after_index = next(
        (index for index, message in enumerate(logical_messages) if message[2] == b"wire-after"),
        None,
    )
    first_insert = next(
        (index for index, tag in enumerate(message_tags) if tag == b"I"), None
    )
    message_positions = [
        index for index, tag in enumerate(message_tags) if tag == b"M"
    ]
    check(
        "pgoutput logical messages preserve command order and binary content",
        before_index == 0
        and after_index == 1
        and first_insert is not None
        and len(message_positions) == 2
        and message_positions[0] < first_insert < message_positions[1]
        and logical_messages[0][0] == 1
        and logical_messages[0][3:] == (6, b"before")
        and logical_messages[1][0] == 1
        and logical_messages[1][3:] == (3, b"a\x00b")
        and all(message[1] > 0 for message in logical_messages),
        (message_tags, logical_messages),
    )

    emitted = simple_query(
        setup,
        "BEGIN; "
        "SELECT pg_logical_emit_message(false, 'wire-survives', 'rollback'); "
        "SELECT pg_logical_emit_message(true, 'wire-rolled-back', 'hidden'); "
        "ROLLBACK",
    )
    check(
        "nontransactional logical emit commits independently of the rolled-back transaction",
        not any(kind == b"E" for kind, _ in emitted),
        emitted,
    )
    message_stream.sendall(standby_status(end_lsn, reply_requested=True))
    nontransactional = None
    for _ in range(128):
        kind, payload = read_message(message_stream)
        if kind != b"d" or len(payload) <= 25 or payload[:1] != b"w":
            continue
        plugin = payload[25:]
        if plugin[:1] != b"M":
            continue
        prefix_end = plugin.index(b"\x00", 10)
        content_length = struct.unpack(
            "!I", plugin[prefix_end + 1 : prefix_end + 5]
        )[0]
        nontransactional = (
            plugin[1],
            plugin[10:prefix_end],
            content_length,
            plugin[prefix_end + 5 :],
        )
        break
    check(
        "nontransactional logical message survives outer rollback without a transaction envelope",
        nontransactional == (0, b"wire-survives", 8, b"rollback"),
        nontransactional,
    )
    monitoring = simple_query(
        setup,
        "SELECT slots.active, slots.active_pid IS NOT NULL, replication.state, "
        "replication.sent_lsn >= slots.confirmed_flush_lsn, statistics.total_txns >= 2, "
        "statistics.total_bytes > 0 "
        "FROM pg_replication_slots slots "
        "JOIN pg_stat_replication replication ON replication.pid = slots.active_pid "
        "JOIN pg_stat_replication_slots statistics "
        "ON statistics.slot_name = slots.slot_name::text "
        "WHERE slots.slot_name = 'wire_replication_messages'",
    )
    check(
        "logical replication monitoring reports the live sender and emitted transaction counters",
        [
            text_row_fields(payload)
            for kind, payload in monitoring
            if kind == b"D"
        ]
        == [["t", "t", "streaming", "t", "t", "t"]],
        monitoring,
    )
    message_stream.close()
    inactive = []
    inactive_rows = []
    for _ in range(50):
        inactive = simple_query(
            setup,
            "SELECT active, active_pid IS NULL FROM pg_replication_slots "
            "WHERE slot_name = 'wire_replication_messages'",
        )
        inactive_rows = [
            text_row_fields(payload) for kind, payload in inactive if kind == b"D"
        ]
        if inactive_rows == [["f", "t"]]:
            break
        time.sleep(0.02)
    check(
        "closing a logical stream clears its monitoring identity",
        inactive_rows == [["f", "t"]],
        inactive,
    )

    # Versions 3 and 4 add optional in-progress / two-phase capabilities, but
    # retain the ordinary committed-transaction message flow negotiated here.
    for proto_version in (3, 4):
        stream = connect()
        stream.sendall(startup_payload(0, parameters=(("replication", "database"),)))
        drain_startup(stream)
        slot = f"wire_replication_v{proto_version}"
        simple_query(
            stream,
            f"CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput NOEXPORT_SNAPSHOT",
        )
        stream.sendall(
            frontend_message(
                b"Q",
                (
                    f"START_REPLICATION SLOT {slot} LOGICAL 0/0 "
                    f"(proto_version '{proto_version}', publication_names 'wire_replication_pub')"
                ).encode()
                + b"\x00",
            )
        )
        kind, payload = read_message(stream)
        check(
            f"pgoutput protocol v{proto_version} enters CopyBoth",
            kind == b"W",
            (kind, payload),
        )
        stream.close()

    projection_publications = simple_query(
        setup,
        "CREATE PUBLICATION wire_replication_projection_left "
        "FOR TABLE wire_replication_projection (id, left_value); "
        "CREATE PUBLICATION wire_replication_projection_right "
        "FOR TABLE wire_replication_projection (id, right_value)",
    )
    check(
        "pgoutput projection-publication setup succeeds",
        not any(kind == b"E" for kind, _ in projection_publications),
        projection_publications,
    )
    rejected = connect()
    rejected.sendall(startup_payload(0, parameters=(("replication", "database"),)))
    drain_startup(rejected)
    simple_query(
        rejected,
        "CREATE_REPLICATION_SLOT wire_replication_projection_slot LOGICAL pgoutput NOEXPORT_SNAPSHOT",
    )
    rejected.sendall(
        frontend_message(
            b"Q",
            b"START_REPLICATION SLOT wire_replication_projection_slot LOGICAL 0/0 "
            b"(proto_version '4', publication_names 'wire_replication_projection_left,wire_replication_projection_right')\x00",
        )
    )
    rejection = [read_message(rejected), read_message(rejected)]
    check(
        "pgoutput rejects mismatched publication column lists before CopyBoth",
        [kind for kind, _ in rejection] == [b"E", b"Z"]
        and has_sqlstate(rejection, "0A000")
        and b"cannot use different column lists" in rejection[0][1],
        rejection,
    )
    rejected.close()
    setup.close()


def test_physical_replication_identify_system_mode():
    s = connect()
    s.sendall(startup_payload(0, parameters=(("replication", "true"),)))
    drain_startup(s)

    out = simple_query(s, "IDENTIFY_SYSTEM")
    types = [m for m, _ in out]
    check("physical IDENTIFY_SYSTEM result framing", types == [b"T", b"D", b"C", b"Z"], types)
    if types == [b"T", b"D", b"C", b"Z"]:
        check(
            "physical IDENTIFY_SYSTEM timeline is int8",
            row_description_type_oids(out[0][1]) == [25, 20, 25, 25],
            row_description_type_oids(out[0][1]),
        )

    out = simple_query(s, "SELECT 1")
    check(
        "physical replication does not accept ordinary SQL",
        [m for m, _ in out] == [b"E", b"Z"],
        [m for m, _ in out],
    )
    s.close()


def test_oversized_message_is_rejected():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    # Claim a Query far larger than any sane receive buffer.
    s.sendall(b"Q" + struct.pack("!i", 512 * 1024 * 1024))
    try:
        mtype, _ = read_message(s)
        closed = False
    except ConnectionError:
        closed = True
        mtype = None
    check(
        "oversized message: error or close, never a hang",
        closed or mtype in (b"E",),
        mtype,
    )
    s.close()


def test_startup_without_user():
    s = connect()
    body = struct.pack("!i", 3 << 16) + b"application_name\x00x\x00\x00"
    s.sendall(struct.pack("!i", len(body) + 4) + body)
    mtype, payload = read_message(s)
    check("startup without user: ErrorResponse", mtype == b"E")
    check("startup without user: SQLSTATE 28000", b"C28000" in payload, payload)
    s.close()


def test_cancel_request_closes_quietly():
    s = connect()
    s.sendall(struct.pack("!ii", 16, 80877102) + b"\x00" * 8)
    tail = s.recv(1)
    check("CancelRequest: closed without response", tail == b"")
    s.close()


def test_extended_copy():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    simple_query(
        s,
        "DROP TABLE IF EXISTS wire_copy; "
        "CREATE TABLE wire_copy (id integer, note text)",
    )

    start_extended(s, "COPY wire_copy FROM STDIN", max_rows=1)
    before = [read_message(s), read_message(s), read_message(s)]
    check(
        "extended COPY IN: ParseComplete, BindComplete, CopyInResponse",
        [kind for kind, _ in before] == [b"1", b"2", b"G"],
        [kind for kind, _ in before],
    )

    # A pipelined Sync received in copy mode is ignored. CopyDone completes
    # the command, and the client must send a later Sync for ReadyForQuery.
    s.sendall(
        frontend_message(b"S")
        + frontend_message(b"d", b"1\tone")
        + frontend_message(b"d", b"\n2\ttwo\n")
        + frontend_message(b"c")
        + frontend_message(b"H")
    )
    kind, payload = read_message(s)
    check(
        "extended COPY IN: CopyDone returns command count",
        kind == b"C" and payload == b"COPY 2\x00",
        (kind, payload),
    )
    s.settimeout(0.1)
    try:
        unexpected = read_message(s)
    except (TimeoutError, socket.timeout):
        unexpected = None
    check(
        "extended COPY IN: no ReadyForQuery before post-COPY Sync",
        unexpected is None,
        unexpected,
    )
    s.settimeout(5)
    s.sendall(frontend_message(b"S"))
    check("extended COPY IN: Sync returns ReadyForQuery", read_message(s)[0] == b"Z")

    rows = simple_query(s, "SELECT id, note FROM wire_copy ORDER BY id")
    check(
        "extended COPY IN: split CopyData chunks stored both rows",
        [kind for kind, _ in rows] == [b"T", b"D", b"D", b"C", b"Z"],
        [kind for kind, _ in rows],
    )

    start_extended(s, "COPY wire_copy FROM STDIN")
    while read_message(s)[0] != b"G":
        pass
    s.sendall(
        frontend_message(b"f", b"probe stopped the copy\x00")
        + frontend_message(b"H")
    )
    kind, payload = read_message(s)
    check(
        "extended COPY IN: CopyFail preserves reason and SQLSTATE",
        kind == b"E"
        and b"C57014\x00" in payload
        and b"probe stopped the copy" in payload,
        (kind, payload),
    )
    s.sendall(frontend_message(b"S"))
    kind, payload = read_message(s)
    check(
        "extended COPY IN: CopyFail recovers at Sync",
        kind == b"Z" and payload == b"I",
        (kind, payload),
    )

    start_extended(s, "COPY wire_copy TO STDOUT", max_rows=1)
    s.sendall(frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    kinds = [kind for kind, _ in out]
    check(
        "extended COPY OUT: max_rows does not suspend COPY",
        kinds == [b"1", b"2", b"H", b"d", b"d", b"c", b"C", b"Z"],
        kinds,
    )
    check(
        "extended COPY OUT: streams both rows",
        b"".join(payload for kind, payload in out if kind == b"d")
        == b"1\tone\n2\ttwo\n",
    )
    s.close()


def test_extension_lifecycle_over_raw_wire():
    if os.environ.get("POS3QL_EXTENSION_WIRE") != "1":
        return
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE SCHEMA wire_extension; "
        "CREATE EXTENSION pos3ql_ext VERSION '1.0' SCHEMA wire_extension CASCADE; "
        "ALTER EXTENSION pos3ql_ext UPDATE TO '2.0'",
    )
    tags = [payload.rstrip(b"\x00") for kind, payload in setup if kind == b"C"]
    check(
        "raw wire: extension create and transactional update complete",
        tags == [b"CREATE SCHEMA", b"CREATE EXTENSION", b"ALTER EXTENSION"]
        and not any(kind == b"E" for kind, _ in setup),
        setup,
    )

    query = (
        "SELECT extname, extversion, extrelocatable FROM pg_extension "
        "WHERE extname::text = $1"
    )
    parse = frontend_message(
        b"P", b"wire_extension_statement\x00" + query.encode() + b"\x00" + struct.pack("!hi", 1, 25)
    )
    value = b"pos3ql_ext"
    bind = frontend_message(
        b"B",
        b"wire_extension_portal\x00wire_extension_statement\x00"
        + struct.pack("!hhh", 1, 0, 1)
        + struct.pack("!i", len(value))
        + value
        + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Pwire_extension_portal\x00")
    execute = frontend_message(b"E", b"wire_extension_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "raw wire: extension catalogs retain PostgreSQL types through a named portal",
        description is not None
        and row_description_type_oids(description) == [19, 25, 16]
        and row is not None
        and text_row_fields(row) == ["pos3ql_ext", "2.0", "t"],
        out,
    )

    cleanup = simple_query(
        s,
        "DROP EXTENSION pos3ql_ext; DROP EXTENSION pos3ql_base; "
        "DROP SCHEMA wire_extension",
    )
    check(
        "raw wire: extension drop removes durable members without CASCADE",
        not any(kind == b"E" for kind, _ in cleanup),
        cleanup,
    )
    s.close()


def binary_array(element_oid, values):
    return binary_array_shaped(element_oid, [len(values)], [1], values)


def binary_array_shaped(element_oid, dimensions, lower_bounds, values):
    if len(dimensions) != len(lower_bounds):
        raise ValueError("array dimensions and lower bounds must align")
    count = 1
    for dimension in dimensions:
        count *= dimension
    if count != len(values):
        raise ValueError("array values do not match dimensions")
    body = struct.pack(
        "!iii", len(dimensions), int(any(value is None for value in values)), element_oid
    )
    for dimension, lower_bound in zip(dimensions, lower_bounds):
        body += struct.pack("!ii", dimension, lower_bound)
    for value in values:
        if value is None:
            body += struct.pack("!i", -1)
        else:
            body += struct.pack("!i", len(value)) + value
    return body


def binary_bit(bits):
    packed = bytearray((len(bits) + 7) // 8)
    for index, bit in enumerate(bits):
        if bit == "1":
            packed[index // 8] |= 0x80 >> (index % 8)
    return struct.pack("!i", len(bits)) + bytes(packed)


def binary_record(fields):
    body = struct.pack("!i", len(fields))
    for field_oid, value in fields:
        body += struct.pack("!ii", field_oid, -1 if value is None else len(value))
        if value is not None:
            body += value
    return body


def binary_int4_range(lower, upper):
    return (
        b"\x02"
        + struct.pack("!i", 4)
        + struct.pack("!i", lower)
        + struct.pack("!i", 4)
        + struct.pack("!i", upper)
    )


def binary_multirange(ranges):
    return struct.pack("!i", len(ranges)) + b"".join(
        struct.pack("!i", len(item)) + item for item in ranges
    )


def binary_tsvector(entries):
    body = struct.pack("!i", len(entries))
    for lexeme, positions in entries:
        body += lexeme.encode() + b"\x00" + struct.pack("!h", len(positions))
        body += b"".join(struct.pack("!H", position) for position in positions)
    return body


def binary_tsquery_and(left, right):
    lexeme = lambda value: b"\x01\x00\x00" + value.encode() + b"\x00"
    return struct.pack("!i", 3) + b"\x02\x02" + lexeme(right) + lexeme(left)


def test_full_text_binary_bind_result_and_malformed_input():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    vector = binary_tsvector([("fat", [0xC002]), ("rat", [0x8003])])
    query = binary_tsquery_and("fat", "rat")
    bound = extended_binary_parameter(s, "SELECT $1::tsvector::text", 3614, vector)
    check(
        "full-text wire: binary tsvector Bind uses PostgreSQL receive format",
        not any(kind == b"E" for kind, _ in bound)
        and first_text_row(bound) == "'fat':2A 'rat':3B",
        bound,
    )
    bound = extended_binary_parameter(s, "SELECT $1::tsquery::text", 3615, query)
    check(
        "full-text wire: binary tsquery Bind uses PostgreSQL receive format",
        not any(kind == b"E" for kind, _ in bound)
        and first_text_row(bound) == "'fat' & 'rat'",
        bound,
    )

    messages = extended_binary_result(
        s, "SELECT 'fat:2A rat:3B'::tsvector, 'fat & rat'::tsquery"
    )
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    expected = (
        struct.pack("!h", 2)
        + struct.pack("!i", len(vector))
        + vector
        + struct.pack("!i", len(query))
        + query
    )
    check(
        "full-text wire: binary Result exposes exact tsvector and tsquery formats",
        description is not None
        and row_description_type_oids(description) == [3614, 3615]
        and row_description_formats(description) == [1, 1]
        and row == expected,
        messages,
    )

    malformed = extended_binary_parameter(
        s, "SELECT $1::tsvector", 3614, struct.pack("!i", 1) + b"missing-nul"
    )
    check(
        "full-text wire: malformed binary tsvector is rejected as a whole",
        has_sqlstate(malformed, "22P03"),
        malformed,
    )
    s.close()


def extended_binary_parameter(s, text, oid, value):
    parse = frontend_message(
        b"P", b"\x00" + text.encode() + b"\x00" + struct.pack("!hi", 1, oid)
    )
    encoded_value = struct.pack("!i", -1) if value is None else struct.pack("!i", len(value)) + value
    bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 1, 1, 1) + encoded_value + struct.pack("!h", 0),
    )
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            return out


def extended_binary_result(s, text):
    parse = frontend_message(b"P", b"\x00" + text.encode() + b"\x00\x00\x00")
    bind = frontend_message(b"B", b"\x00\x00" + struct.pack("!hhh", 0, 0, 1) + struct.pack("!h", 1))
    describe = frontend_message(b"D", b"P\x00")
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            return out


def extended_text_parameter(s, text, oid, value):
    parse = frontend_message(
        b"P", b"\x00" + text.encode() + b"\x00" + struct.pack("!hi", 1, oid)
    )
    encoded_value = struct.pack("!i", -1) if value is None else struct.pack("!i", len(value)) + value
    bind = frontend_message(
        b"B",
        b"\x00\x00" + struct.pack("!hhh", 1, 0, 1) + encoded_value + struct.pack("!h", 0),
    )
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            return out


def first_text_row(messages):
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    if row is None or row[:2] != b"\x00\x01":
        return None
    (length,) = struct.unpack("!i", row[2:6])
    return row[6 : 6 + length].decode() if length >= 0 and len(row) == 6 + length else None


def text_row_fields(payload):
    """Decode one text-format DataRow without assuming a one-column result."""
    if len(payload) < 2:
        return None
    (count,) = struct.unpack("!h", payload[:2])
    at = 2
    fields = []
    for _ in range(count):
        if at + 4 > len(payload):
            return None
        (length,) = struct.unpack("!i", payload[at : at + 4])
        at += 4
        if length == -1:
            fields.append(None)
            continue
        if length < 0 or at + length > len(payload):
            return None
        fields.append(payload[at : at + length].decode())
        at += length
    return fields if at == len(payload) else None


def has_sqlstate(messages, state):
    return any(kind == b"E" and b"C" + state.encode() + b"\x00" in payload for kind, payload in messages)


def test_database_force_terminates_live_backends_with_fatal():
    admin = connect()
    admin.sendall(startup_payload(0))
    drain_startup(admin)
    setup = simple_query(admin, "CREATE DATABASE wire_force_database")
    check(
        "raw wire: FORCE database setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )

    victim = connect()
    victim.sendall(startup_payload(0, parameters=(("database", "wire_force_database"),)))
    drain_startup(victim)
    # Like PostgreSQL, an ordinary DROP waits five seconds for the backend to
    # leave before it reports the database in use.
    admin.settimeout(15)
    started = time.monotonic()
    blocked = simple_query(admin, "DROP DATABASE wire_force_database")
    waited = time.monotonic() - started
    admin.settimeout(5)
    check(
        "raw wire: ordinary DROP waits for, then reports, the live backend",
        has_sqlstate(blocked, "55006") and waited >= 4.5,
        (waited, blocked),
    )
    dropped = simple_query(admin, "DROP DATABASE wire_force_database WITH (FORCE)")
    check(
        "raw wire: DROP DATABASE FORCE completes",
        not any(kind == b"E" for kind, _ in dropped),
        dropped,
    )
    kind, payload = read_message(victim)
    check(
        "raw wire: FORCE terminates the backend with PostgreSQL FATAL 57P01",
        kind == b"E" and b"SFATAL\x00" in payload and b"C57P01\x00" in payload,
        (kind, payload),
    )
    victim.close()
    admin.close()


def test_configuration_reload_updates_existing_unoverridden_sessions():
    for cycle in range(32):
        print(f"reload/startup cycle {cycle}", flush=True)
        admin = connect()
        observer = connect()
        for connection in (admin, observer):
            connection.sendall(startup_payload(0))
            drain_startup(connection)

        changed = simple_query(admin, "ALTER SYSTEM SET application_name = 'wire-cluster-one'")
        reloaded = simple_query(admin, "SELECT pg_reload_conf()")
        observed = simple_query(observer, "SHOW application_name")
        check(
            "raw wire: reload reaches an existing session after the command boundary",
            not any(kind == b"E" for kind, _ in changed + reloaded + observed)
            and any(kind == b"D" and b"wire-cluster-one" in payload for kind, payload in observed),
            observed,
        )

        simple_query(observer, "SET application_name = 'wire-session'")
        simple_query(admin, "ALTER SYSTEM SET application_name = 'wire-cluster-two'")
        simple_query(admin, "SELECT pg_reload_conf()")
        observed = simple_query(observer, "SHOW application_name")
        check(
            "raw wire: reload preserves an explicit session SET",
            any(kind == b"D" and b"wire-session" in payload for kind, payload in observed),
            observed,
        )
        simple_query(admin, "ALTER SYSTEM RESET application_name")
        simple_query(admin, "SELECT pg_reload_conf()")
        observer.close()
        admin.close()

        fresh = connect()
        fresh.sendall(startup_payload(0))
        drain_startup(fresh)
        observed = simple_query(fresh, "SELECT 1")
        check(
            "raw wire: startup remains responsive after reload clients retire",
            first_text_row(observed) == "1", observed,
        )
        fresh.close()


def test_transaction_configuration_crosses_wire_message_boundaries():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    configured = simple_query(
        s,
        "SET SESSION CHARACTERISTICS AS TRANSACTION "
        "ISOLATION LEVEL SERIALIZABLE, READ ONLY, DEFERRABLE",
    )
    observed = simple_query(
        s,
        "SELECT current_setting('default_transaction_isolation'), "
        "current_setting('transaction_isolation'), "
        "current_setting('transaction_read_only'), "
        "current_setting('transaction_deferrable')",
    )
    row = next((payload for kind, payload in observed if kind == b"D"), None)
    check(
        "raw wire: session transaction defaults apply to the next message",
        not any(kind == b"E" for kind, _ in configured + observed)
        and row is not None
        and text_row_fields(row) == ["serializable", "serializable", "on", "on"],
        configured + observed,
    )
    current = simple_query(
        s,
        "BEGIN; SET TRANSACTION READ WRITE, NOT DEFERRABLE; "
        "SELECT current_setting('transaction_isolation'), "
        "current_setting('transaction_read_only'), "
        "current_setting('transaction_deferrable'); ROLLBACK",
    )
    row = next((payload for kind, payload in current if kind == b"D"), None)
    check(
        "raw wire: SET TRANSACTION changes only named current characteristics",
        not any(kind == b"E" for kind, _ in current)
        and row is not None
        and text_row_fields(row) == ["serializable", "off", "off"],
        current,
    )
    s.close()


def test_catalog_definition_oid_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_catalog_definition (id integer PRIMARY KEY, value text); "
        "CREATE INDEX wire_catalog_definition_value_idx ON wire_catalog_definition "
        "(value COLLATE \"C\" DESC NULLS LAST) INCLUDE (id) "
        "WITH (fillfactor=80, deduplicate_items=off) WHERE id > 0",
    )
    check("raw wire: catalog definition setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    index_oid = int(
        first_text_row(
            simple_query(
                s,
                "SELECT c.oid FROM pg_class c WHERE c.relname = 'wire_catalog_definition_value_idx'",
            )
        )
    )

    def query_oid(oid):
        parse = frontend_message(
            b"P", b"\x00SELECT pg_get_indexdef($1)\x00" + struct.pack("!hi", 1, 26)
        )
        bind = frontend_message(
            b"B",
            b"\x00\x00" + struct.pack("!hhh", 1, 1, 1) + struct.pack("!i", 4) + struct.pack("!I", oid) + struct.pack("!h", 0),
        )
        s.sendall(parse + bind + frontend_message(b"E", b"\x00\x00\x00\x00\x00") + frontend_message(b"S"))
        out = []
        while True:
            item = read_message(s)
            out.append(item)
            if item[0] == b"Z":
                return out

    definition = query_oid(index_oid)
    check(
        "raw wire: binary oid reaches executable pg_get_indexdef",
        first_text_row(definition)
        == "CREATE INDEX wire_catalog_definition_value_idx ON public.wire_catalog_definition USING btree "
        "(value COLLATE \"C\" DESC NULLS LAST) INCLUDE (id) "
        "WITH (fillfactor='80', deduplicate_items=off) WHERE (id > 0)",
        definition,
    )
    for missing_oid in (0x7FFFFFFF, 0x80000000, 0xFFFFFFFF):
        missing = query_oid(missing_oid)
        check(
            f"raw wire: unsigned missing index OID {missing_oid} returns NULL",
            not any(kind == b"E" for kind, _ in missing)
            and [payload for kind, payload in missing if kind == b"D"]
            == [b"\x00\x01\xff\xff\xff\xff"],
            missing,
        )
    overflow = extended_text_parameter(s, "SELECT pg_get_indexdef($1)", 26, b"4294967296")
    check("raw wire: OID above the unsigned range is loud", has_sqlstate(overflow, "22003"), overflow)
    s.close()


def test_row_trigger_body_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_trigger_target (id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_trigger_audit (id integer, observed integer); "
        "CREATE TABLE wire_trigger_side (id integer PRIMARY KEY, value integer); "
        "INSERT INTO wire_trigger_side VALUES (1, 10), (2, 20); "
        "CREATE FUNCTION wire_trigger_fn() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN NEW.value := NEW.value + 1; "
        "IF NEW.id = 1 THEN UPDATE wire_trigger_side SET value = NEW.value WHERE id = NEW.id; "
        "ELSE DELETE FROM wire_trigger_side WHERE id = NEW.id; END IF; "
        "INSERT INTO wire_trigger_audit VALUES (NEW.id, NEW.value); RETURN NEW; END'; "
        "CREATE TRIGGER wire_trigger BEFORE INSERT ON wire_trigger_target "
        "FOR EACH ROW WHEN (NEW.value > 0) EXECUTE FUNCTION wire_trigger_fn(); "
        "INSERT INTO wire_trigger_target VALUES (1, 4), (2, 4)",
    )
    check("raw wire: trigger body setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    check(
        "raw wire: trigger assignment is visible",
        first_text_row(simple_query(s, "SELECT value FROM wire_trigger_target")) == "5",
    )
    check(
        "raw wire: trigger-side insert is visible",
        first_text_row(simple_query(s, "SELECT observed FROM wire_trigger_audit")) == "5",
    )
    check(
        "raw wire: trigger-side update and delete are visible",
        first_text_row(simple_query(s, "SELECT value FROM wire_trigger_side WHERE id = 1")) == "5"
        and first_text_row(simple_query(s, "SELECT count(*) FROM wire_trigger_side WHERE id = 2")) == "0",
    )
    joined = simple_query(
        s,
        "CREATE TABLE wire_trigger_join_target (id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_trigger_join_source (id integer, delta integer); "
        "CREATE TABLE wire_trigger_join_driver (id integer PRIMARY KEY, value integer); "
        "INSERT INTO wire_trigger_join_target VALUES (1, 10), (2, 20); "
        "INSERT INTO wire_trigger_join_source VALUES (1, 2), (2, 3); "
        "INSERT INTO wire_trigger_join_driver VALUES (1, 5); "
        "CREATE FUNCTION wire_trigger_join_fn() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN UPDATE wire_trigger_join_target "
        "SET value = wire_trigger_join_target.value + wire_trigger_join_source.delta + NEW.value - OLD.value "
        "FROM wire_trigger_join_source "
        "WHERE wire_trigger_join_target.id = wire_trigger_join_source.id AND OLD.id = NEW.id; "
        "DELETE FROM wire_trigger_join_target USING wire_trigger_join_source "
        "WHERE wire_trigger_join_target.id = wire_trigger_join_source.id "
        "AND wire_trigger_join_source.delta = 3 AND OLD.value = 5 AND NEW.value = 7; "
        "RETURN NEW; END'; "
        "CREATE TRIGGER wire_trigger_join AFTER UPDATE ON wire_trigger_join_driver "
        "FOR EACH ROW EXECUTE FUNCTION wire_trigger_join_fn(); "
        "UPDATE wire_trigger_join_driver SET value = 7 WHERE id = 1",
    )
    check("raw wire: joined trigger DML setup succeeds", not any(kind == b"E" for kind, _ in joined), joined)
    check(
        "raw wire: joined trigger DML preserves typed OLD/NEW",
        first_text_row(simple_query(s, "SELECT id || ':' || value FROM wire_trigger_join_target ORDER BY id"))
        == "1:14",
    )
    s.close()


def test_plpgsql_procedure_output_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE PROCEDURE wire_plpgsql_output(IN value integer, INOUT total integer, OUT note text) "
        "LANGUAGE plpgsql AS 'DECLARE step integer := 0; BEGIN "
        "WHILE step < value LOOP step := step + 1; total := total + step; END LOOP; "
        "note := ''total:'' || total; END'",
    )
    check(
        "raw wire: PL/pgSQL procedure setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    called = simple_query(s, "CALL wire_plpgsql_output(3, 4, NULL)")
    description = next((payload for kind, payload in called if kind == b"T"), None)
    row = next((payload for kind, payload in called if kind == b"D"), None)
    check(
        "raw wire: CALL describes and returns typed PL/pgSQL output parameters",
        not any(kind == b"E" for kind, _ in called)
        and description is not None
        and row_description_type_oids(description) == [23, 25]
        and row is not None
        and text_row_fields(row) == ["10", "total:10"],
        called,
    )
    s.close()


def test_plpgsql_scalar_function_bind_and_result_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE FUNCTION wire_plpgsql_scalar(value integer) RETURNS integer "
        "LANGUAGE plpgsql AS 'DECLARE adjusted integer := value + 1; "
        "BEGIN IF adjusted > 41 THEN RETURN adjusted; END IF; RETURN 0; END'; "
        "CREATE FUNCTION wire_plpgsql_void() RETURNS void LANGUAGE plpgsql "
        "AS 'BEGIN RETURN; END'",
    )
    check(
        "raw wire: PL/pgSQL scalar function setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    parse = frontend_message(
        b"P",
        b"wire_plpgsql_scalar_statement\x00SELECT wire_plpgsql_scalar($1)\x00"
        + struct.pack("!hi", 1, 23),
    )
    bind = frontend_message(
        b"B",
        b"wire_plpgsql_scalar_portal\x00wire_plpgsql_scalar_statement\x00"
        + struct.pack("!hhh", 1, 0, 1)
        + struct.pack("!i", 2)
        + b"41"
        + struct.pack("!h", 1)
        + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Pwire_plpgsql_scalar_portal\x00")
    execute = frontend_message(b"E", b"wire_plpgsql_scalar_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "raw wire: Bind and portal execution preserve PL/pgSQL scalar typing",
        not any(kind == b"E" for kind, _ in out)
        and description is not None
        and row_description_type_oids(description) == [23]
        and row is not None
        and text_row_fields(row) == ["42"],
        out,
    )
    void_result = simple_query(s, "SELECT wire_plpgsql_void()")
    void_description = next((payload for kind, payload in void_result if kind == b"T"), None)
    check(
        "raw wire: PL/pgSQL void function retains the void result type",
        not any(kind == b"E" for kind, _ in void_result)
        and void_description is not None
        and row_description_type_oids(void_description) == [2278],
        void_result,
    )
    s.close()


def test_plpgsql_set_function_bind_and_portal_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE FUNCTION wire_plpgsql_series(limit_value integer) RETURNS SETOF integer "
        "LANGUAGE plpgsql AS 'DECLARE item integer; BEGIN "
        "FOR item IN 1..limit_value LOOP RETURN NEXT item * 2; END LOOP; RETURN; END'",
    )
    check(
        "raw wire: PL/pgSQL set function setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    parse = frontend_message(
        b"P",
        b"wire_plpgsql_series_statement\x00SELECT * FROM wire_plpgsql_series($1)\x00"
        + struct.pack("!hi", 1, 23),
    )
    bind = frontend_message(
        b"B",
        b"wire_plpgsql_series_portal\x00wire_plpgsql_series_statement\x00"
        + struct.pack("!hhh", 1, 0, 1)
        + struct.pack("!i", 1)
        + b"3"
        + struct.pack("!h", 1)
        + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Pwire_plpgsql_series_portal\x00")
    execute = frontend_message(b"E", b"wire_plpgsql_series_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    rows = [text_row_fields(payload) for kind, payload in out if kind == b"D"]
    check(
        "raw wire: Bind and portal execution preserve PL/pgSQL set rows",
        not any(kind == b"E" for kind, _ in out)
        and description is not None
        and row_description_type_oids(description) == [23]
        and rows == [["2"], ["4"], ["6"]],
        out,
    )
    s.close()


def test_plpgsql_dynamic_dml_bind_and_portal_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_plpgsql_dynamic_rows (value integer PRIMARY KEY); "
        "CREATE FUNCTION wire_plpgsql_dynamic(value integer) RETURNS integer "
        "LANGUAGE plpgsql AS 'DECLARE result_value integer; BEGIN "
        "EXECUTE ''INSERT INTO wire_plpgsql_dynamic_rows VALUES ($1) RETURNING value'' "
        "INTO STRICT result_value USING value; "
        "EXECUTE ''UPDATE wire_plpgsql_dynamic_rows SET value = $1 * 2 RETURNING value'' "
        "INTO STRICT result_value USING result_value; "
        "RETURN result_value; END'",
    )
    check(
        "raw wire: PL/pgSQL dynamic DML setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    parse = frontend_message(
        b"P",
        b"wire_plpgsql_dynamic_statement\x00SELECT wire_plpgsql_dynamic($1)\x00"
        + struct.pack("!hi", 1, 23),
    )
    bind = frontend_message(
        b"B",
        b"wire_plpgsql_dynamic_portal\x00wire_plpgsql_dynamic_statement\x00"
        + struct.pack("!hhh", 1, 0, 1)
        + struct.pack("!i", 2)
        + b"21"
        + struct.pack("!h", 1)
        + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Pwire_plpgsql_dynamic_portal\x00")
    execute = frontend_message(b"E", b"wire_plpgsql_dynamic_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "raw wire: dynamic PL/pgSQL DML preserves Bind and portal result typing",
        not any(kind == b"E" for kind, _ in out)
        and description is not None
        and row_description_type_oids(description) == [23]
        and row is not None
        and text_row_fields(row) == ["42"],
        out,
    )
    s.close()


def test_plpgsql_dynamic_catalog_utility_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE FUNCTION wire_plpgsql_dynamic_catalog() RETURNS integer "
        "LANGUAGE plpgsql AS 'BEGIN "
        "EXECUTE ''CREATE TABLE wire_plpgsql_dynamic_catalog_rows (value integer PRIMARY KEY)''; "
        "EXECUTE ''CREATE INDEX wire_plpgsql_dynamic_catalog_value_idx "
        "ON wire_plpgsql_dynamic_catalog_rows (value)''; "
        "EXECUTE ''CLUSTER wire_plpgsql_dynamic_catalog_rows "
        "USING wire_plpgsql_dynamic_catalog_value_idx''; "
        "EXECUTE ''CREATE SEQUENCE wire_plpgsql_dynamic_catalog_sequence START WITH 8''; "
        "RETURN 42; END'",
    )
    check(
        "raw wire: dynamic PL/pgSQL catalog utility setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    parse = frontend_message(
        b"P", b"wire_plpgsql_dynamic_catalog_statement\x00SELECT wire_plpgsql_dynamic_catalog()\x00\x00\x00"
    )
    bind = frontend_message(
        b"B",
        b"wire_plpgsql_dynamic_catalog_portal\x00wire_plpgsql_dynamic_catalog_statement\x00"
        + struct.pack("!hhh", 0, 0, 0),
    )
    describe = frontend_message(b"D", b"Pwire_plpgsql_dynamic_catalog_portal\x00")
    execute = frontend_message(b"E", b"wire_plpgsql_dynamic_catalog_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    row = next((payload for kind, payload in out if kind == b"D"), None)
    check(
        "raw wire: dynamic catalog utility preserves portal result typing",
        not any(kind == b"E" for kind, _ in out)
        and description is not None
        and row_description_type_oids(description) == [23]
        and row is not None
        and text_row_fields(row) == ["42"],
        out,
    )
    result = simple_query(
        s,
        "INSERT INTO wire_plpgsql_dynamic_catalog_rows "
        "VALUES (nextval('wire_plpgsql_dynamic_catalog_sequence')); "
        "SELECT * FROM wire_plpgsql_dynamic_catalog_rows",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "raw wire: dynamic catalog utility commits durable catalog objects",
        not any(kind == b"E" for kind, _ in result) and rows == [["8"]],
        result,
    )
    s.close()


def test_plpgsql_transaction_boundaries_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_plpgsql_transaction_log(value integer PRIMARY KEY); "
        "CREATE PROCEDURE wire_plpgsql_simple_transaction() LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_plpgsql_transaction_log VALUES (1); COMMIT; "
        "INSERT INTO wire_plpgsql_transaction_log VALUES (2); END'; "
        "CREATE PROCEDURE wire_plpgsql_extended_transaction() LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_plpgsql_transaction_log VALUES (3); COMMIT; "
        "INSERT INTO wire_plpgsql_transaction_log VALUES (4); END'; "
        "CREATE PROCEDURE wire_plpgsql_forbidden_transaction() LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_plpgsql_transaction_log VALUES (5); COMMIT; END'; "
        "CREATE TABLE wire_plpgsql_wait_target(id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_plpgsql_wait_log(phase text); "
        "INSERT INTO wire_plpgsql_wait_target VALUES (1, 10); "
        "CREATE PROCEDURE wire_plpgsql_wait_transaction() LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_plpgsql_wait_log VALUES (''before''); COMMIT; "
        "UPDATE wire_plpgsql_wait_target SET value = value + 1 WHERE id = 1; "
        "INSERT INTO wire_plpgsql_wait_log VALUES (''after''); END'",
    )
    check(
        "raw wire: transaction procedure setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )

    called = simple_query(s, "CALL wire_plpgsql_simple_transaction()")
    check(
        "raw wire: lone simple CALL crosses a real commit boundary",
        [kind for kind, _ in called] == [b"C", b"Z"],
        called,
    )

    query = "CALL wire_plpgsql_extended_transaction()"
    parse = frontend_message(b"P", b"\x00" + query.encode() + b"\x00\x00\x00")
    bind = frontend_message(b"B", b"\x00\x00\x00\x00\x00\x00\x00\x00")
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + execute + frontend_message(b"S"))
    extended = []
    while True:
        item = read_message(s)
        extended.append(item)
        if item[0] == b"Z":
            break
    check(
        "raw wire: lone extended CALL crosses a real commit boundary",
        [kind for kind, _ in extended] == [b"1", b"2", b"C", b"Z"],
        extended,
    )

    rejected = simple_query(s, "CALL wire_plpgsql_forbidden_transaction(); SELECT 1")
    check(
        "raw wire: multi-statement CALL rejects transaction termination",
        has_sqlstate(rejected, "2D000") and rejected[-1][0] == b"Z",
        rejected,
    )
    check(
        "raw wire: rejected boundary rolls back its procedure writes",
        first_text_row(
            simple_query(
                s,
                "SELECT string_agg(value::text, ',' ORDER BY value) "
                "FROM wire_plpgsql_transaction_log",
            )
        )
        == "1,2,3,4",
    )

    blocker = connect()
    blocker.sendall(startup_payload(0))
    drain_startup(blocker)
    locked = simple_query(
        blocker,
        "BEGIN; UPDATE wire_plpgsql_wait_target SET value = 20 WHERE id = 1",
    )
    check(
        "raw wire: concurrent transaction owns the procedure target row",
        not any(kind == b"E" for kind, _ in locked),
        locked,
    )
    # PostgreSQL's procedure waits for the row after its own COMMIT and then
    # continues at the waiting statement; the committed prefix is not rerun.
    s.sendall(frontend_message(b"Q", b"CALL wire_plpgsql_wait_transaction()\x00"))
    time.sleep(0.5)
    simple_query(blocker, "COMMIT")
    blocker.close()
    waited = read_until_ready(s)
    check(
        "raw wire: a post-boundary wait resumes at the waiting statement",
        [kind for kind, _ in waited] == [b"C", b"Z"],
        waited,
    )
    check(
        "raw wire: the resumed procedure ran its committed prefix once",
        first_text_row(
            simple_query(
                s,
                "SELECT count(*) FILTER (WHERE phase = 'before') || ':' || "
                "count(*) FILTER (WHERE phase = 'after') || ':' || "
                "(SELECT value FROM wire_plpgsql_wait_target WHERE id = 1) "
                "FROM wire_plpgsql_wait_log",
            )
        )
        == "1:1:21",
    )

    reset = simple_query(
        s,
        "TRUNCATE wire_plpgsql_wait_log; "
        "UPDATE wire_plpgsql_wait_target SET value = 10 WHERE id = 1",
    )
    check(
        "raw wire: extended wait setup succeeds",
        not any(kind == b"E" for kind, _ in reset),
        reset,
    )
    blocker = connect()
    blocker.sendall(startup_payload(0))
    drain_startup(blocker)
    simple_query(
        blocker,
        "BEGIN; UPDATE wire_plpgsql_wait_target SET value = 30 WHERE id = 1",
    )
    query = "CALL wire_plpgsql_wait_transaction()"
    parse = frontend_message(b"P", b"\x00" + query.encode() + b"\x00\x00\x00")
    bind = frontend_message(b"B", b"\x00\x00\x00\x00\x00\x00\x00\x00")
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + execute + frontend_message(b"S"))
    time.sleep(0.5)
    simple_query(blocker, "COMMIT")
    blocker.close()
    waited = read_until_ready(s)
    check(
        "raw wire: extended CALL resumes at the waiting statement",
        [kind for kind, _ in waited] == [b"1", b"2", b"C", b"Z"],
        waited,
    )
    check(
        "raw wire: extended CALL ran its committed prefix once",
        first_text_row(
            simple_query(
                s,
                "SELECT count(*) FILTER (WHERE phase = 'before') || ':' || "
                "count(*) FILTER (WHERE phase = 'after') || ':' || "
                "(SELECT value FROM wire_plpgsql_wait_target WHERE id = 1) "
                "FROM wire_plpgsql_wait_log",
            )
        )
        == "1:1:31",
    )
    s.close()


def test_trigger_function_replacement_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_replacement_target (id integer PRIMARY KEY); "
        "CREATE FUNCTION wire_replacement_gate() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN RETURN NEW; END'; "
        "CREATE TRIGGER wire_replacement_gate BEFORE INSERT ON wire_replacement_target "
        "FOR EACH ROW EXECUTE FUNCTION wire_replacement_gate()",
    )
    check("raw wire: replacement trigger setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    before = first_text_row(simple_query(s, "SELECT oid FROM pg_proc WHERE proname = 'wire_replacement_gate'"))
    after = first_text_row(
        simple_query(
            s,
            "CREATE OR REPLACE FUNCTION wire_replacement_gate() RETURNS trigger LANGUAGE plpgsql AS "
            "'BEGIN RETURN NULL; END'; "
            "INSERT INTO wire_replacement_target VALUES (1); "
            "SELECT oid || ':' || (SELECT count(*) FROM wire_replacement_target) "
            "FROM pg_proc WHERE proname = 'wire_replacement_gate'",
        )
    )
    check(
        "raw wire: replacing a trigger function preserves OID and dependency",
        before is not None and after == f"{before}:0",
        (before, after),
    )
    s.close()


def test_instead_of_view_trigger_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_view_base (id integer PRIMARY KEY, value integer); "
        "INSERT INTO wire_view_base VALUES (1, 10), (2, 20); "
        "CREATE VIEW wire_view AS SELECT id, value FROM wire_view_base; "
        "CREATE FUNCTION wire_view_write() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN IF TG_OP = ''INSERT'' THEN INSERT INTO wire_view_base VALUES (NEW.id, NEW.value); RETURN NEW; "
        "ELSIF TG_OP = ''UPDATE'' THEN UPDATE wire_view_base SET value = NEW.value WHERE id = OLD.id; RETURN NEW; "
        "END IF; DELETE FROM wire_view_base WHERE id = OLD.id; RETURN OLD; END'; "
        "CREATE TRIGGER wire_view_write INSTEAD OF INSERT OR UPDATE OR DELETE ON wire_view "
        "FOR EACH ROW EXECUTE FUNCTION wire_view_write(); "
        "INSERT INTO wire_view (value, id) SELECT value, id FROM (VALUES (30, 3)) supplied(value, id); "
        "UPDATE wire_view SET value = 21 WHERE id = 2; "
        "DELETE FROM wire_view WHERE id = 1; "
        "CREATE TABLE wire_view_source (id integer PRIMARY KEY, value integer); "
        "INSERT INTO wire_view_source VALUES (2, 200), (3, 300); "
        "UPDATE wire_view AS target SET value = source.value FROM wire_view_source AS source "
        "WHERE target.id = source.id; "
        "DELETE FROM wire_view AS target USING wire_view_source AS source "
        "WHERE target.id = source.id AND source.id = 2",
    )
    check("raw wire: INSTEAD OF view setup and DML complete", not any(kind == b"E" for kind, _ in setup), setup)
    check(
        "raw wire: INSTEAD OF view trigger changes only its base-table actions",
        first_text_row(simple_query(s, "SELECT string_agg(id::text || ':' || value::text, ',' ORDER BY id) FROM wire_view_base"))
        == "3:300",
    )
    s.close()


def test_statement_and_conflict_triggers_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_statement_target (id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_statement_audit (event text, value integer); "
        "CREATE FUNCTION wire_statement_note() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_statement_audit VALUES (''statement'', 0); RETURN NULL; END'; "
        "CREATE FUNCTION wire_conflict_note() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_statement_audit VALUES (''update'', NEW.value); RETURN NEW; END'; "
        "CREATE TRIGGER wire_statement_insert BEFORE INSERT ON wire_statement_target "
        "FOR EACH STATEMENT EXECUTE FUNCTION wire_statement_note(); "
        "CREATE TRIGGER wire_conflict_update BEFORE UPDATE OF value ON wire_statement_target "
        "FOR EACH ROW WHEN (NEW.value > OLD.value) EXECUTE FUNCTION wire_conflict_note(); "
        "INSERT INTO wire_statement_target VALUES (1, 1), (2, 2); "
        "INSERT INTO wire_statement_target VALUES (1, 5) "
        "ON CONFLICT (id) DO UPDATE SET value = excluded.value",
    )
    check("raw wire: statement and conflict trigger setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    check(
        "raw wire: statement trigger fires once and conflict update fires",
        first_text_row(simple_query(s, "SELECT count(*) FROM wire_statement_audit")) == "3",
    )
    check(
        "raw wire: conflict row trigger changes the durable target",
        first_text_row(simple_query(s, "SELECT value FROM wire_statement_target WHERE id = 1")) == "5",
    )
    s.close()


def test_subscription_definition_lifecycle_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    created = simple_query(
        s,
        "CREATE SUBSCRIPTION wire_subscription CONNECTION "
        "'postgresql://repl@127.0.0.1:5432/publisher?sslmode=disable&application_name=wire%20apply' "
        "PUBLICATION sales WITH (connect = false, slot_name = NONE)",
    )
    check(
        "raw wire: CREATE disabled subscription completes",
        any(kind == b"C" and payload == b"CREATE SUBSCRIPTION\x00" for kind, payload in created),
        created,
    )
    uri_catalog = simple_query(
        s,
        "SELECT subconninfo FROM pg_subscription WHERE subname = 'wire_subscription'",
    )
    check(
        "raw wire: URI subscription conninfo retains escaped catalog spelling",
        first_text_row(uri_catalog)
        == "postgresql://repl@127.0.0.1:5432/publisher?sslmode=disable&application_name=wire%20apply",
        uri_catalog,
    )
    altered = simple_query(
        s,
        "ALTER SUBSCRIPTION wire_subscription CONNECTION "
        "'host=127.0.0.2 port=5433 user=repl dbname=publisher sslmode=disable'; "
        "ALTER SUBSCRIPTION wire_subscription SET PUBLICATION inventory, sales WITH (refresh = false)",
    )
    check(
        "raw wire: ALTER subscription definition completes twice",
        sum(kind == b"C" and payload == b"ALTER SUBSCRIPTION\x00" for kind, payload in altered) == 2,
        altered,
    )
    catalog = simple_query(
        s,
        "SELECT subconninfo || '|' || subpublications::text FROM pg_subscription "
        "WHERE subname = 'wire_subscription'",
    )
    check(
        "raw wire: ALTER subscription changes catalog definition",
        first_text_row(catalog)
        == "host=127.0.0.2 port=5433 user=repl dbname=publisher sslmode=disable|{inventory,sales}",
        catalog,
    )
    lifecycle = simple_query(
        s,
        "BEGIN; "
        "ALTER SUBSCRIPTION wire_subscription SET (slot_name = wire_publisher_slot); "
        "ALTER SUBSCRIPTION wire_subscription ENABLE; "
        "ALTER SUBSCRIPTION wire_subscription REFRESH PUBLICATION WITH (copy_data = false); "
        "COMMIT",
    )
    check(
        "raw wire: one transaction publishes the complete subscription lifecycle",
        sum(kind == b"C" for kind, _payload in lifecycle) == 5,
        lifecycle,
    )
    lifecycle_catalog = simple_query(
        s,
        "SELECT subenabled::text || '|' || subslotname FROM pg_subscription "
        "WHERE subname = 'wire_subscription'",
    )
    check(
        "raw wire: lifecycle commands use the transaction-visible publisher slot",
        first_text_row(lifecycle_catalog) == "true|wire_publisher_slot",
        lifecycle_catalog,
    )
    s.close()


def test_catalog_aware_binary_bind_parameters():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    simple_query(
        s,
        "CREATE TYPE wire_binary_state AS ENUM ('ready', 'blocked'); "
        "CREATE DOMAIN wire_binary_positive AS integer CHECK (VALUE > 0); "
        "CREATE DOMAIN wire_binary_vector AS integer[]; "
        "CREATE DOMAIN wire_binary_required AS integer NOT NULL; "
        "CREATE TYPE wire_binary_coordinate AS (x integer, y integer); "
        "CREATE DOMAIN wire_binary_coordinate_domain AS wire_binary_coordinate; "
        "CREATE TABLE wire_binary_regclass (id integer, state wire_binary_state, positive wire_binary_positive, coordinate wire_binary_coordinate); "
        "INSERT INTO wire_binary_regclass VALUES (1, 'ready', 7, ROW(4,8)::wire_binary_coordinate); "
        "CREATE FUNCTION wire_binary_routine(value integer) RETURNS integer LANGUAGE SQL RETURN value; "
        "CREATE FUNCTION wire_binary_state_echo(value wire_binary_state) RETURNS wire_binary_state LANGUAGE SQL RETURN value; "
        "CREATE FUNCTION wire_binary_positive_echo(value wire_binary_positive) RETURNS wire_binary_positive LANGUAGE SQL RETURN value; "
        "CREATE FUNCTION wire_binary_coordinate_echo(value wire_binary_coordinate) RETURNS wire_binary_coordinate LANGUAGE SQL RETURN value; "
        "CREATE FUNCTION wire_binary_state_array_echo(value wire_binary_state[]) RETURNS wire_binary_state[] LANGUAGE SQL RETURN value; "
        "CREATE FUNCTION wire_binary_positive_array_echo(value wire_binary_positive[]) RETURNS wire_binary_positive[] LANGUAGE SQL RETURN value; "
        "CREATE FUNCTION wire_binary_coordinate_array_echo(value wire_binary_coordinate[]) RETURNS wire_binary_coordinate[] LANGUAGE SQL RETURN value",
    )

    enum_oid = int(first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_binary_state'")))
    domain_oid = int(first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_binary_positive'")))
    enum_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {enum_oid}"))
    )
    domain_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {domain_oid}"))
    )
    vector_oid = int(first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_binary_vector'")))
    vector_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {vector_oid}"))
    )
    required_domain_oid = int(
        first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_binary_required'"))
    )
    required_domain_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {required_domain_oid}"))
    )
    coordinate_domain_oid = int(
        first_text_row(
            simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_binary_coordinate_domain'")
        )
    )
    coordinate_oid = int(
        first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_binary_coordinate'"))
    )
    coordinate_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {coordinate_oid}"))
    )
    coordinate_domain_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {coordinate_domain_oid}"))
    )
    coordinate = binary_record([(23, struct.pack("!i", 4)), (23, struct.pack("!i", 8))])
    typed_record = binary_record(
        [
            (enum_oid, b"ready"),
            (domain_oid, struct.pack("!i", 7)),
            (coordinate_oid, coordinate),
        ]
    )
    for name, query in [
        (
            "cast fields",
            "SELECT ROW('ready'::wire_binary_state, 7::wire_binary_positive, "
            "ROW(4,8)::wire_binary_coordinate)",
        ),
        ("declared column fields", "SELECT ROW(state, positive, coordinate) FROM wire_binary_regclass"),
        (
            "routine result fields",
            "SELECT ROW(wire_binary_state_echo('ready'::wire_binary_state), "
            "wire_binary_positive_echo(7::wire_binary_positive), "
            "wire_binary_coordinate_echo(ROW(4,8)::wire_binary_coordinate))",
        ),
    ]:
        messages = extended_binary_result(s, query)
        description = next((payload for kind, payload in messages if kind == b"T"), None)
        row = next((payload for kind, payload in messages if kind == b"D"), None)
        check(
            f"binary Result ROW preserves {name} identities",
            description is not None
            and row_description_type_oids(description) == [2249]
            and row_description_formats(description) == [1]
            and row == b"\x00\x01" + struct.pack("!i", len(typed_record)) + typed_record,
            messages,
        )
    regclass_oid = int(
        first_text_row(simple_query(s, "SELECT oid FROM pg_class WHERE relname = 'wire_binary_regclass'"))
    )
    routine_oid = int(
        first_text_row(simple_query(s, "SELECT oid FROM pg_proc WHERE proname = 'wire_binary_routine'"))
    )
    namespace_oid = int(
        first_text_row(
            simple_query(s, "SELECT oid FROM pg_namespace WHERE nspname = 'public'")
        )
    )
    role_name = first_text_row(simple_query(s, "SELECT current_user"))
    role_oid = int(first_text_row(simple_query(s, "SELECT oid FROM pg_roles WHERE rolname = current_user")))
    cases = [
        ("unknown", "SELECT $1::text", 705, b"wire text", "wire text", None),
        ("regtype", "SELECT $1::regtype", 2206, struct.pack("!i", 23), "integer", None),
        (
            "regclass",
            "SELECT $1::regclass",
            2205,
            struct.pack("!i", regclass_oid),
            "wire_binary_regclass",
            None,
        ),
        ("regproc", "SELECT $1::regproc", 24, struct.pack("!i", routine_oid), "wire_binary_routine", None),
        (
            "regprocedure",
            "SELECT $1::regprocedure",
            2202,
            struct.pack("!i", routine_oid),
            "wire_binary_routine(integer)",
            None,
        ),
        (
            "regoperator",
            "SELECT $1::regoperator",
            2204,
            struct.pack("!i", 551),
            "+(integer,integer)",
            None,
        ),
        (
            "regtype array",
            "SELECT $1::regtype[]",
            2211,
            binary_array(2206, [struct.pack("!i", 23)]),
            "{integer}",
            None,
        ),
        (
            "regproc array",
            "SELECT $1::regproc[]",
            1008,
            binary_array(24, [struct.pack("!i", routine_oid)]),
            "{wire_binary_routine}",
            None,
        ),
        (
            "regprocedure array",
            "SELECT $1::regprocedure[]",
            2207,
            binary_array(2202, [struct.pack("!i", routine_oid)]),
            "{wire_binary_routine(integer)}",
            None,
        ),
        (
            "regoper array",
            "SELECT $1::regoper[]",
            2208,
            binary_array(2203, [struct.pack("!i", 551)]),
            "{pg_catalog.+}",
            None,
        ),
        (
            "regoperator array",
            "SELECT $1::regoperator[]",
            2209,
            binary_array(2204, [struct.pack("!i", 551)]),
            '{"+(integer,integer)"}',
            None,
        ),
        (
            "regclass array",
            "SELECT $1::regclass[]",
            2210,
            binary_array(2205, [struct.pack("!i", regclass_oid)]),
            "{wire_binary_regclass}",
            None,
        ),
        (
            "regnamespace array",
            "SELECT $1::regnamespace[]",
            4090,
            binary_array(4089, [struct.pack("!i", namespace_oid)]),
            "{public}",
            None,
        ),
        (
            "regrole array",
            "SELECT $1::regrole[]",
            4097,
            binary_array(4096, [struct.pack("!i", role_oid)]),
            "{" + role_name + "}",
            None,
        ),
        ("invalid regtype", "SELECT $1::regtype", 2206, b"\x00", None, "22P03"),
        ("int2vector", "SELECT $1::int2vector", 22,
         binary_array_shaped(21, [2], [0], [struct.pack("!h", 1), struct.pack("!h", -2)]), "1 -2", None),
        ("oidvector", "SELECT $1::oidvector", 30,
         binary_array_shaped(26, [2], [0], [struct.pack("!I", 9), struct.pack("!I", 10)]), "9 10", None),
        ("vector null flag without null values", "SELECT $1::oidvector", 30,
         struct.pack("!iiiiiii", 1, 1, 26, 1, 0, 4, 9), "9", None),
        ("vector generated element oid", "SELECT $1::oidvector", 30,
         binary_array_shaped(10000, [1], [0], [struct.pack("!I", 9)]), "9", None),
        ("vector wrong built-in element oid", "SELECT $1::oidvector", 30,
         binary_array_shaped(23, [1], [0], [struct.pack("!i", 9)]), None, "42804"),
        ("int2vector nonzero bound", "SELECT $1::int2vector", 22,
         binary_array_shaped(21, [1], [1], [struct.pack("!h", 1)]), None, "22P03"),
        ("oidvector nonzero bound", "SELECT $1::oidvector", 30,
         binary_array_shaped(26, [1], [8], [struct.pack("!I", 9)]), None, "22P03"),
        ("vector null element", "SELECT $1::oidvector", 30,
         binary_array_shaped(26, [1], [0], [None]), None, "22P03"),
        ("vector zero dimensions", "SELECT $1::oidvector", 30,
         struct.pack("!iii", 0, 0, 26), None, "22P03"),
        ("vector empty dimension", "SELECT $1::oidvector", 30,
         binary_array_shaped(26, [0], [0], []), None, "22P03"),
        ("vector overflowing bound", "SELECT $1::oidvector", 30,
         binary_array_shaped(26, [1], [2147483647], [struct.pack("!I", 9)]), None, "54000"),
        ("json", "SELECT $1::json", 114, b'{"b": 1, "a": 2}', '{"b": 1, "a": 2}', None),
        ("jsonb", "SELECT $1::jsonb", 3802, b'\x01{"b": 1, "a": 2}', '{"a": 2, "b": 1}', None),
        ("jsonpath", "SELECT $1::jsonpath", 4072, b'\x01strict $.a[*]', 'strict $."a"[*]', None),
        ("enum", "SELECT $1::wire_binary_state", enum_oid, b"ready", "ready", None),
        ("domain", "SELECT $1::wire_binary_positive", domain_oid, struct.pack("!i", 7), "7", None),
        ("routine enum", "SELECT wire_binary_state_echo($1)", enum_oid, b"ready", "ready", None),
        ("routine domain", "SELECT wire_binary_positive_echo($1)", domain_oid, struct.pack("!i", 7), "7", None),
        ("routine composite", "SELECT wire_binary_coordinate_echo($1)", coordinate_oid, coordinate, "(4,8)", None),
        (
            "routine enum array",
            "SELECT wire_binary_state_array_echo($1)",
            enum_array_oid,
            binary_array(enum_oid, [b"ready", b"blocked"]),
            "{ready,blocked}",
            None,
        ),
        (
            "routine domain array",
            "SELECT wire_binary_positive_array_echo($1)",
            domain_array_oid,
            binary_array(domain_oid, [struct.pack("!i", 3), struct.pack("!i", 5)]),
            "{3,5}",
            None,
        ),
        (
            "routine composite array",
            "SELECT wire_binary_coordinate_array_echo($1)",
            coordinate_array_oid,
            binary_array(coordinate_oid, [coordinate]),
            "{\"(4,8)\"}",
            None,
        ),
        (
            "composite domain",
            "SELECT $1::wire_binary_coordinate_domain",
            coordinate_domain_oid,
            coordinate,
            "(4,8)",
            None,
        ),
        (
            "enum array",
            "SELECT $1::wire_binary_state[]",
            enum_array_oid,
            binary_array(enum_oid, [b"ready", b"blocked"]),
            "{ready,blocked}",
            None,
        ),
        (
            "domain array",
            "SELECT $1::wire_binary_positive[]",
            domain_array_oid,
            binary_array(domain_oid, [struct.pack("!i", 3), struct.pack("!i", 5)]),
            "{3,5}",
            None,
        ),
        (
            "shaped domain array",
            "SELECT $1::wire_binary_positive[]",
            domain_array_oid,
            binary_array_shaped(
                domain_oid, [2], [-2], [struct.pack("!i", 3), struct.pack("!i", 5)]
            ),
            "[-2:-1]={3,5}",
            None,
        ),
        (
            "shaped integer array",
            "SELECT $1::integer[]",
            1007,
            binary_array_shaped(
                23,
                [2, 2],
                [2, 4],
                [struct.pack("!i", value) for value in [1, 2, 3, 4]],
            ),
            "[2:3][4:5]={{1,2},{3,4}}",
            None,
        ),
        (
            "shaped enum array",
            "SELECT $1::wire_binary_state[]",
            enum_array_oid,
            binary_array_shaped(enum_oid, [2, 2], [0, 5], [b"ready", b"blocked", b"blocked", b"ready"]),
            "[0:1][5:6]={{ready,blocked},{blocked,ready}}",
            None,
        ),
        (
            "array-valued domain array",
            "SELECT $1::wire_binary_vector[]",
            vector_array_oid,
            binary_array(vector_oid, [binary_array(23, [struct.pack("!i", 3), struct.pack("!i", 4)])]),
            '{"{3,4}"}',
            None,
        ),
        (
            "named composite array",
            "SELECT $1::wire_binary_coordinate[]",
            coordinate_array_oid,
            binary_array(coordinate_oid, [coordinate]),
            '{"(4,8)"}',
            None,
        ),
        (
            "composite domain array",
            "SELECT $1::wire_binary_coordinate_domain[]",
            coordinate_domain_array_oid,
            binary_array(coordinate_domain_oid, [coordinate]),
            '{"(4,8)"}',
            None,
        ),
        (
            "bit array",
            "SELECT $1::bit(5)[]",
            1561,
            binary_array(1560, [binary_bit("10110"), None, binary_bit("00111")]),
            "{10110,NULL,00111}",
            None,
        ),
        (
            "varbit array",
            "SELECT $1::varbit[]",
            1563,
            binary_array(1562, [binary_bit("1"), None, binary_bit("00111")]),
            "{1,NULL,00111}",
            None,
        ),
        (
            "unsigned oid array",
            "SELECT $1::oid[]",
            1028,
            binary_array(26, [struct.pack("!I", 1), None, struct.pack("!I", 4294967295)]),
            "{1,NULL,4294967295}",
            None,
        ),
        (
            "range array",
            "SELECT $1::int4range[]",
            3905,
            binary_array(3904, [binary_int4_range(1, 3), None, binary_int4_range(5, 7)]),
            '{"[1,3)",NULL,"[5,7)"}',
            None,
        ),
        (
            "multirange array",
            "SELECT $1::int4multirange[]",
            6150,
            binary_array(4451, [binary_multirange([binary_int4_range(1, 3)])]),
            '{"{[1,3)}"}',
            None,
        ),
        ("invalid enum", "SELECT $1::wire_binary_state", enum_oid, b"missing", None, "22P02"),
        ("invalid json", "SELECT $1::json", 114, b"{not json}", None, "22P02"),
        ("invalid jsonb", "SELECT $1::jsonb", 3802, b"\x01{not json}", None, "22P02"),
        ("invalid jsonpath version", "SELECT $1::jsonpath", 4072, b"\x02$", None, "22P03"),
        ("invalid jsonpath", "SELECT $1::jsonpath", 4072, b"\x01$.", None, "42601"),
        (
            "invalid domain",
            "SELECT $1::wire_binary_positive",
            domain_oid,
            struct.pack("!i", -1),
            None,
            "23514",
        ),
        (
            "invalid domain array",
            "SELECT $1::wire_binary_positive[]",
            domain_array_oid,
            binary_array(domain_oid, [struct.pack("!i", -1)]),
            None,
            "23514",
        ),
        ("null required domain", "SELECT $1::wire_binary_required", required_domain_oid, None, None, "23502"),
        (
            "null required domain-array element",
            "SELECT $1::wire_binary_required[]",
            required_domain_array_oid,
            binary_array(required_domain_oid, [None]),
            None,
            "23502",
        ),
    ]
    for name, text, oid, value, expected, state in cases:
        messages = extended_binary_parameter(s, text, oid, value)
        if expected is not None:
            check(
                f"binary Bind catalog {name}",
                first_text_row(messages) == expected,
                messages,
            )
        else:
            check(
                f"binary Bind catalog {name} rejects invalid value",
                has_sqlstate(messages, state),
                messages,
            )
    # A malformed composite body belongs to the binary input value, not the
    # surrounding COPY format. PostgreSQL exposes that distinction as 22P03.
    malformed_array = struct.pack("!iii", 1, 1, 23) + struct.pack("!ii", 1, 1) + struct.pack("!i", -2)
    messages = extended_binary_parameter(s, "SELECT $1::int4[]", 1007, malformed_array)
    check(
        "binary Bind malformed structured value has binary-input SQLSTATE",
        has_sqlstate(messages, "22P03"),
        messages,
    )
    record = binary_record(
        [
            (enum_oid, b"ready"),
            (domain_oid, struct.pack("!i", 7)),
            (domain_array_oid, binary_array(domain_oid, [struct.pack("!i", 3), struct.pack("!i", 5)])),
            (705, b"wire text"),
        ]
    )
    messages = extended_binary_parameter(s, "SELECT $1::record", 2249, record)
    check(
        "binary Bind record resolves nested catalog field types",
        first_text_row(messages) == '(ready,7,"{3,5}","wire text")',
        messages,
    )
    invalid_record = binary_record(
        [
            (enum_oid, b"ready"),
            (domain_oid, struct.pack("!i", -1)),
        ]
    )
    messages = extended_binary_parameter(s, "SELECT $1::record", 2249, invalid_record)
    check(
        "binary Bind record enforces nested domain constraints",
        has_sqlstate(messages, "23514"),
        messages,
    )
    null_domain_record = binary_record([(required_domain_oid, None)])
    messages = extended_binary_parameter(s, "SELECT $1::record", 2249, null_domain_record)
    check(
        "binary Bind record enforces nested domain not-null",
        has_sqlstate(messages, "23502"),
        messages,
    )
    # A domain over a composite remains a domain at the array wire boundary:
    # its array header names the domain OID while each element is a binary
    # record, never the stored composite text.
    query = "SELECT ARRAY[ROW(4,8)::wire_binary_coordinate]::wire_binary_coordinate_domain[]"
    parse = frontend_message(b"P", b"\x00" + query.encode() + b"\x00\x00\x00")
    bind = frontend_message(b"B", b"\x00\x00" + struct.pack("!hhh", 0, 0, 1) + struct.pack("!h", 1))
    describe = frontend_message(b"D", b"P\x00")
    execute = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    messages = []
    while True:
        item = read_message(s)
        messages.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    expected_array = binary_array(coordinate_domain_oid, [coordinate])
    check(
        "binary Result preserves composite-domain array identity and records",
        description is not None
        and row_description_type_oids(description) == [coordinate_domain_array_oid]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01" + struct.pack("!i", len(expected_array)) + expected_array,
        messages,
    )
    shaped_results = [
        ("collation visibility Boolean", "SELECT pg_collation_is_visible(100::oid)", 16, b"\x01"),
        ("qualified collation visibility Boolean", "SELECT pg_catalog.pg_collation_is_visible(100::oid)", 16, b"\x01"),
        ("language privilege Boolean", "SELECT has_language_privilege('sql','USAGE')", 16, b"\x01"),
        ("qualified language privilege Boolean", "SELECT pg_catalog.has_language_privilege('sql','USAGE')", 16, b"\x01"),
        ("empty int2vector", "SELECT ''::int2vector", 22,
         binary_array_shaped(21, [0], [0], [])),
        ("empty oidvector", "SELECT ''::oidvector", 30,
         binary_array_shaped(26, [0], [0], [])),
        ("oidvector zero-based values", "SELECT '9 10'::oidvector", 30,
         binary_array_shaped(26, [2], [0], [struct.pack("!I", 9), struct.pack("!I", 10)])),
        (
            "enum array shape",
            "SELECT '[0:1][5:6]={{ready,blocked},{blocked,ready}}'::wire_binary_state[]",
            enum_array_oid,
            binary_array_shaped(
                enum_oid, [2, 2], [0, 5], [b"ready", b"blocked", b"blocked", b"ready"]
            ),
        ),
        (
            "domain array shape",
            "SELECT '[-2:-1]={3,5}'::wire_binary_positive[]",
            domain_array_oid,
            binary_array_shaped(domain_oid, [2], [-2], [struct.pack("!i", 3), struct.pack("!i", 5)]),
        ),
    ]
    for name, query, oid, expected in shaped_results:
        messages = extended_binary_result(s, query)
        description = next((payload for kind, payload in messages if kind == b"T"), None)
        row = next((payload for kind, payload in messages if kind == b"D"), None)
        check(
            f"binary Result preserves {name}",
            description is not None
            and row_description_type_oids(description) == [oid]
            and row_description_formats(description) == [1]
            and row == b"\x00\x01" + struct.pack("!i", len(expected)) + expected,
            messages,
        )
    routine_results = [
        ("enum", "SELECT wire_binary_state_echo('ready'::wire_binary_state)", enum_oid, b"ready"),
        ("domain base", "SELECT wire_binary_positive_echo(7::wire_binary_positive)", 23, struct.pack("!i", 7)),
        ("composite", "SELECT wire_binary_coordinate_echo(ROW(4,8)::wire_binary_coordinate)", coordinate_oid, coordinate),
        (
            "enum array",
            "SELECT wire_binary_state_array_echo(ARRAY['ready'::wire_binary_state])",
            enum_array_oid,
            binary_array(enum_oid, [b"ready"]),
        ),
        (
            "domain array",
            "SELECT wire_binary_positive_array_echo(ARRAY[7::wire_binary_positive])",
            domain_array_oid,
            binary_array(domain_oid, [struct.pack("!i", 7)]),
        ),
        (
            "composite array",
            "SELECT wire_binary_coordinate_array_echo(ARRAY[ROW(4,8)::wire_binary_coordinate])",
            coordinate_array_oid,
            binary_array(coordinate_oid, [coordinate]),
        ),
    ]
    for name, query, oid, expected in routine_results:
        messages = extended_binary_result(s, query)
        description = next((payload for kind, payload in messages if kind == b"T"), None)
        row = next((payload for kind, payload in messages if kind == b"D"), None)
        check(
            f"binary Result describes routine {name}",
            description is not None
            and row_description_type_oids(description) == [oid]
            and row_description_formats(description) == [1]
            and row == b"\x00\x01" + struct.pack("!i", len(expected)) + expected,
            messages,
        )
    catalog_reference_results = [
        ("regtype", "SELECT ARRAY['integer'::regtype]", 2211, 2206, 23),
        ("regproc", "SELECT ARRAY['wire_binary_routine'::regproc]", 1008, 24, routine_oid),
        (
            "regprocedure",
            "SELECT ARRAY['wire_binary_routine(integer)'::regprocedure]",
            2207,
            2202,
            routine_oid,
        ),
        ("regoper", "SELECT ARRAY[551::regoper]", 2208, 2203, 551),
        (
            "regoperator",
            "SELECT ARRAY['+(integer,integer)'::regoperator]",
            2209,
            2204,
            551,
        ),
        (
            "regclass",
            "SELECT ARRAY['wire_binary_regclass'::regclass]",
            2210,
            2205,
            regclass_oid,
        ),
        ("regnamespace", "SELECT ARRAY['public'::regnamespace]", 4090, 4089, namespace_oid),
        ("regrole", "SELECT ARRAY[current_user::regrole]", 4097, 4096, role_oid),
    ]
    for name, query, array_oid, element_oid, value_oid in catalog_reference_results:
        messages = extended_binary_result(s, query)
        description = next((payload for kind, payload in messages if kind == b"T"), None)
        row = next((payload for kind, payload in messages if kind == b"D"), None)
        expected = binary_array(element_oid, [struct.pack("!i", value_oid)])
        check(
            f"binary Result preserves {name} array identity and element OID",
            description is not None
            and row_description_type_oids(description) == [array_oid]
            and row_description_formats(description) == [1]
            and row == b"\x00\x01" + struct.pack("!i", len(expected)) + expected,
            messages,
        )
    messages = extended_binary_result(s, "SELECT ARRAY[1::oid, 4294967295::oid]")
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    expected = binary_array(26, [struct.pack("!I", 1), struct.pack("!I", 4294967295)])
    check(
        "binary Result preserves unsigned oid array identity and values",
        description is not None
        and row_description_type_oids(description) == [1028]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01" + struct.pack("!i", len(expected)) + expected,
        messages,
    )
    range_array_results = [
        ("range", "SELECT ARRAY['[1,3)'::int4range]", 3905, 3904, binary_int4_range(1, 3)),
        (
            "multirange",
            "SELECT ARRAY['{[1,3)}'::int4multirange]",
            6150,
            4451,
            binary_multirange([binary_int4_range(1, 3)]),
        ),
    ]
    for name, query, array_oid, element_oid, value in range_array_results:
        messages = extended_binary_result(s, query)
        description = next((payload for kind, payload in messages if kind == b"T"), None)
        row = next((payload for kind, payload in messages if kind == b"D"), None)
        expected = binary_array(element_oid, [value])
        check(
            f"binary Result preserves {name} array identity and nested send form",
            description is not None
            and row_description_type_oids(description) == [array_oid]
            and row_description_formats(description) == [1]
            and row == b"\x00\x01" + struct.pack("!i", len(expected)) + expected,
            messages,
        )
    simple_query(
        s,
        "CREATE TABLE wire_routine_values (id integer, value integer); "
        "INSERT INTO wire_routine_values VALUES (1, 40), (2, 41); "
        "CREATE FUNCTION wire_values_from(integer) RETURNS SETOF integer LANGUAGE SQL "
        "AS 'SELECT value FROM wire_routine_values WHERE id >= $1'",
    )
    messages = extended_binary_parameter(
        s,
        "SELECT value FROM wire_values_from($1) AS values_from(value) ORDER BY value",
        23,
        struct.pack("!i", 1),
    )
    check(
        "binary Bind resolves a set-returning SQL function parameter",
        [first_text_row([message]) for message in messages if message[0] == b"D"] == ["40", "41"],
        messages,
    )
    messages = extended_binary_result(
        s,
        "SELECT wire_values_from(1), generate_series(10,12)",
    )
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    rows = [payload for kind, payload in messages if kind == b"D"]
    expected_rows = [
        b"\x00\x02\x00\x00\x00\x04" + struct.pack("!i", value)
        + b"\x00\x00\x00\x04" + struct.pack("!i", generated)
        for value, generated in [(40, 10), (41, 11)]
    ] + [
        b"\x00\x02\xff\xff\xff\xff\x00\x00\x00\x04" + struct.pack("!i", 12)
    ]
    check(
        "binary Result locksteps a catalog SRF without losing its integer type",
        description is not None
        and row_description_type_oids(description) == [23, 23]
        and row_description_formats(description) == [1, 1]
        and rows == expected_rows,
        messages,
    )
    s.close()


def test_catalog_aware_text_bind_parameters():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    simple_query(
        s,
        "CREATE TYPE wire_text_state AS ENUM ('ready', 'blocked'); "
        "CREATE DOMAIN wire_text_positive AS integer CHECK (VALUE > 0); "
        "CREATE DOMAIN wire_text_required AS integer NOT NULL; "
        "CREATE TABLE wire_text_regclass (id integer); "
        "CREATE FUNCTION wire_text_routine(value integer) RETURNS integer LANGUAGE SQL "
        "AS 'SELECT value'",
    )
    enum_oid = int(first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_text_state'")))
    domain_oid = int(first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_text_positive'")))
    enum_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {enum_oid}"))
    )
    domain_array_oid = int(
        first_text_row(simple_query(s, f"SELECT typarray FROM pg_type WHERE oid = {domain_oid}"))
    )
    required_domain_oid = int(
        first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_text_required'"))
    )
    cases = [
        ("integer identity", "SELECT pg_typeof($1)", 23, b"7", "integer", None),
        ("unknown", "SELECT $1::text", 705, b"wire text", "wire text", None),
        ("regtype", "SELECT $1::regtype", 2206, b"integer", "integer", None),
        ("regclass", "SELECT $1::regclass", 2205, b"wire_text_regclass", "wire_text_regclass", None),
        ("regproc", "SELECT $1::regproc", 24, b"wire_text_routine", "wire_text_routine", None),
        (
            "regprocedure",
            "SELECT $1::regprocedure",
            2202,
            b"wire_text_routine(integer)",
            "wire_text_routine(integer)",
            None,
        ),
        (
            "regoperator",
            "SELECT $1::regoperator",
            2204,
            b"+(integer,integer)",
            "+(integer,integer)",
            None,
        ),
        ("invalid regtype", "SELECT $1::regtype", 2206, b"not_a_type", None, "42704"),
        ("enum", "SELECT $1::wire_text_state", enum_oid, b"ready", "ready", None),
        ("domain", "SELECT $1::wire_text_positive", domain_oid, b"7", "7", None),
        ("enum array", "SELECT $1::wire_text_state[]", enum_array_oid, b"{ready,blocked}", "{ready,blocked}", None),
        ("domain array", "SELECT $1::wire_text_positive[]", domain_array_oid, b"{3,5}", "{3,5}", None),
        ("invalid UTF-8", "SELECT $1::text", 25, b"\xff", None, "22021"),
        ("invalid enum", "SELECT $1::wire_text_state", enum_oid, b"missing", None, "22P02"),
        ("invalid domain", "SELECT $1::wire_text_positive", domain_oid, b"-1", None, "23514"),
        ("invalid domain array", "SELECT $1::wire_text_positive[]", domain_array_oid, b"{3,-1}", None, "23514"),
        ("null required domain", "SELECT $1::wire_text_required", required_domain_oid, None, None, "23502"),
    ]
    for name, text, oid, value, expected, state in cases:
        messages = extended_text_parameter(s, text, oid, value)
        if expected is not None:
            check(f"text Bind catalog {name}", first_text_row(messages) == expected, messages)
        else:
            check(
                f"text Bind catalog {name} rejects invalid value",
                has_sqlstate(messages, state),
                messages,
            )
    s.close()


def test_domain_constraint_lifecycle_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE DOMAIN wire_domain_lifecycle AS integer; "
        "CREATE TABLE wire_domain_lifecycle_values (value wire_domain_lifecycle); "
        "INSERT INTO wire_domain_lifecycle_values VALUES (8); "
        "ALTER DOMAIN wire_domain_lifecycle ADD CONSTRAINT wire_domain_small "
        "CHECK (VALUE < 5) NOT VALID; "
        "ALTER DOMAIN wire_domain_lifecycle ADD CONSTRAINT wire_domain_wide "
        "CHECK (VALUE < 10); "
        "ALTER DOMAIN wire_domain_lifecycle ADD CONSTRAINT wire_domain_positive "
        "CHECK (VALUE > 0) NOT VALID; "
        "ALTER DOMAIN wire_domain_lifecycle VALIDATE CONSTRAINT wire_domain_positive",
    )
    check(
        "raw wire: domain lifecycle setup preserves independent validation",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    domain_oid = int(
        first_text_row(simple_query(s, "SELECT oid FROM pg_type WHERE typname = 'wire_domain_lifecycle'"))
    )
    rejected = extended_binary_parameter(
        s, "SELECT $1::wire_domain_lifecycle", domain_oid, struct.pack("!i", 9)
    )
    check(
        "raw wire: binary Bind applies a NOT VALID domain CHECK to new values",
        has_sqlstate(rejected, "23514"),
        rejected,
    )
    catalog = extended_binary_result(
        s,
        "SELECT convalidated FROM pg_constraint "
        "WHERE conname = 'wire_domain_positive' AND contypid = 'wire_domain_lifecycle'::regtype",
    )
    description = next((payload for kind, payload in catalog if kind == b"T"), None)
    row = next((payload for kind, payload in catalog if kind == b"D"), None)
    check(
        "raw wire: Describe and binary Result expose the validated domain constraint",
        description is not None
        and row_description_type_oids(description) == [16]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x01\x01",
        catalog,
    )
    validated = simple_query(
        s,
        "UPDATE wire_domain_lifecycle_values SET value = 4; "
        "ALTER DOMAIN wire_domain_lifecycle VALIDATE CONSTRAINT wire_domain_small",
    )
    check(
        "raw wire: domain validation completes after stored values are repaired",
        not any(kind == b"E" for kind, _ in validated),
        validated,
    )
    s.close()


def test_transition_tables_over_raw_simple_query():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_transition_target (id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_transition_audit (id integer, value integer); "
        "CREATE FUNCTION wire_transition_rows() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_transition_audit SELECT id, value FROM inserted_rows; RETURN NULL; END'; "
        "CREATE TRIGGER wire_transition_insert AFTER INSERT ON wire_transition_target "
        "REFERENCING NEW TABLE AS inserted_rows FOR EACH STATEMENT "
        "EXECUTE FUNCTION wire_transition_rows(); "
        "INSERT INTO wire_transition_target VALUES (1, 10), (2, 20)",
    )
    check("raw Query creates and executes a transition-table trigger", not any(m[0] == b"E" for m in setup), setup)
    rows = [
        text_row_fields(payload)
        for kind, payload in simple_query(s, "SELECT id, value FROM wire_transition_audit ORDER BY id")
        if kind == b"D"
    ]
    check("raw Query transition relation rows", rows == [["1", "10"], ["2", "20"]], rows)
    s.close()


def test_rewrite_rule_extended_query_returning_and_catalog_lifecycle():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_rule_source (id integer); "
        "CREATE TABLE wire_rule_sink (id integer); "
        "CREATE RULE wire_rule_redirect AS ON INSERT TO wire_rule_source DO INSTEAD "
        "INSERT INTO wire_rule_sink VALUES (NEW.id) RETURNING id",
    )
    check(
        "rewrite rule wire: setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )

    query = "INSERT INTO wire_rule_source VALUES ($1) RETURNING id"
    parse = frontend_message(
        b"P", b"wire_rule_statement\x00" + query.encode() + b"\x00" + struct.pack("!hi", 1, 23)
    )
    bind = frontend_message(
        b"B",
        b"wire_rule_portal\x00wire_rule_statement\x00"
        + struct.pack("!hhh", 1, 0, 1)
        + struct.pack("!i", 1)
        + b"7"
        + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Pwire_rule_portal\x00")
    execute = frontend_message(b"E", b"wire_rule_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    messages = []
    while True:
        item = read_message(s)
        messages.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    command = next((payload for kind, payload in messages if kind == b"C"), None)
    check(
        "rewrite rule wire: Describe preserves RETURNING integer identity",
        description is not None
        and row_description_type_oids(description) == [23]
        and row_description_formats(description) == [0],
        messages,
    )
    check(
        "rewrite rule wire: Bind and Execute return the rewritten row and command count",
        row is not None
        and text_row_fields(row) == ["7"]
        and command == b"INSERT 0 1\x00"
        and not any(kind == b"E" for kind, _ in messages),
        messages,
    )
    stored = simple_query(s, "SELECT id FROM wire_rule_sink")
    check(
        "rewrite rule wire: INSTEAD action is durable table state",
        [text_row_fields(payload) for kind, payload in stored if kind == b"D"] == [["7"]],
        stored,
    )

    lifecycle = simple_query(
        s,
        "ALTER RULE wire_rule_redirect ON wire_rule_source RENAME TO wire_rule_renamed; "
        "DROP RULE wire_rule_renamed ON wire_rule_source; "
        "SELECT count(*) FROM pg_rules WHERE tablename = 'wire_rule_source'",
    )
    check(
        "rewrite rule wire: ALTER and DROP update the PostgreSQL catalog",
        not any(kind == b"E" for kind, _ in lifecycle)
        and first_text_row(lifecycle) == "0",
        lifecycle,
    )
    s.close()


def test_merge_extended_portal_preserves_default_and_returning_shape():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_merge_target (id integer PRIMARY KEY, a integer DEFAULT 41, b integer DEFAULT 42); "
        "INSERT INTO wire_merge_target VALUES (1, 0, 0)",
    )
    check("merge wire: setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)

    query = (
        "MERGE INTO wire_merge_target AS target USING (VALUES ($1)) AS source(id) "
        "ON target.id = source.id WHEN MATCHED THEN UPDATE SET (a, b) = (DEFAULT, DEFAULT) "
        "RETURNING target.id, target.a, target.b"
    )
    parse = frontend_message(
        b"P", b"wire_merge_statement\x00" + query.encode() + b"\x00" + struct.pack("!hi", 1, 23)
    )
    bind = frontend_message(
        b"B",
        b"wire_merge_portal\x00wire_merge_statement\x00"
        + struct.pack("!hhh", 1, 0, 1)
        + struct.pack("!i", 1)
        + b"1"
        + struct.pack("!h", 0),
    )
    s.sendall(
        parse
        + bind
        + frontend_message(b"D", b"Pwire_merge_portal\x00")
        + frontend_message(b"E", b"wire_merge_portal\x00\x00\x00\x00\x00")
        + frontend_message(b"S")
    )
    messages = []
    while True:
        item = read_message(s)
        messages.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    command = next((payload for kind, payload in messages if kind == b"C"), None)
    check(
        "merge wire: extended portal retains DEFAULT update and RETURNING metadata",
        description is not None
        and row_description_type_oids(description) == [23, 23, 23]
        and row_description_formats(description) == [0, 0, 0]
        and row is not None
        and text_row_fields(row) == ["1", "41", "42"]
        and command == b"MERGE 1\x00",
        messages,
    )
    s.close()


def test_typed_trigger_query_program_over_raw_simple_query():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_local_target (id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_local_source (id integer PRIMARY KEY, delta integer); "
        "CREATE TABLE wire_local_audit (value integer); "
        "INSERT INTO wire_local_target VALUES (1, 5); "
        "INSERT INTO wire_local_source VALUES (1, 3); "
        "CREATE FUNCTION wire_local_program() RETURNS trigger LANGUAGE plpgsql AS "
        "'DECLARE change integer := NEW.value - OLD.value; selected_delta integer; "
        "BEGIN SELECT source.delta INTO selected_delta FROM wire_local_source source "
        "WHERE source.id = NEW.id; selected_delta := selected_delta + 1; "
        "PERFORM 1 FROM wire_local_source source WHERE source.id = NEW.id "
        "AND selected_delta = source.delta + 1; "
        "INSERT INTO wire_local_audit VALUES (selected_delta); "
        "NEW.value := NEW.value + change + selected_delta; RETURN NEW; END'; "
        "CREATE TRIGGER wire_local_before BEFORE UPDATE ON wire_local_target "
        "FOR EACH ROW EXECUTE FUNCTION wire_local_program(); "
        "UPDATE wire_local_target SET value = 7 WHERE id = 1",
    )
    check("raw wire: typed trigger query program setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    check(
        "raw wire: typed trigger query program updates NEW and local audit",
        first_text_row(simple_query(s, "SELECT value FROM wire_local_target")) == "13"
        and first_text_row(simple_query(s, "SELECT value FROM wire_local_audit")) == "4",
    )
    loop_setup = simple_query(
        s,
        "CREATE TABLE wire_loop_target (id integer PRIMARY KEY, value integer); "
        "CREATE FUNCTION wire_loop_program() RETURNS trigger LANGUAGE plpgsql AS "
        "'DECLARE item integer; total integer := 0; BEGIN "
        "FOR item IN REVERSE 5..1 BY 2 LOOP "
        "CONTINUE WHEN item = 3; total := total + item; EXIT WHEN item = 1; END LOOP; "
        "NEW.value := NEW.value + total; RETURN NEW; END'; "
        "CREATE TRIGGER wire_loop_before BEFORE INSERT ON wire_loop_target "
        "FOR EACH ROW EXECUTE FUNCTION wire_loop_program(); "
        "INSERT INTO wire_loop_target VALUES (1, 10)",
    )
    check("raw wire: numeric trigger loop setup succeeds", not any(kind == b"E" for kind, _ in loop_setup), loop_setup)
    check(
        "raw wire: numeric trigger loop control flow is visible",
        first_text_row(simple_query(s, "SELECT value FROM wire_loop_target")) == "16",
    )
    structured = simple_query(
        s,
        "CREATE TABLE wire_structured_loop_target (id integer PRIMARY KEY, value integer); "
        "CREATE FUNCTION wire_structured_loop_program() RETURNS trigger LANGUAGE plpgsql AS "
        "'DECLARE item integer := 0; total integer := 0; stop integer := 0; BEGIN "
        "WHILE item < 5 LOOP item := item + 1; CONTINUE WHEN item = 2; "
        "total := total + item; END LOOP; "
        "LOOP stop := stop + 1; CONTINUE WHEN stop = 1; total := total + stop; "
        "EXIT WHEN stop = 3; END LOOP; NEW.value := total; RETURN NEW; END'; "
        "CREATE TRIGGER wire_structured_loop_before BEFORE INSERT ON wire_structured_loop_target "
        "FOR EACH ROW EXECUTE FUNCTION wire_structured_loop_program(); "
        "INSERT INTO wire_structured_loop_target VALUES (1, 0)",
    )
    check("raw wire: structured trigger loop setup succeeds", not any(kind == b"E" for kind, _ in structured), structured)
    check(
        "raw wire: while and unconditional trigger loops are visible",
        first_text_row(simple_query(s, "SELECT value FROM wire_structured_loop_target")) == "18",
    )
    labelled = simple_query(
        s,
        "CREATE TABLE wire_labelled_loop_target (id integer PRIMARY KEY, value integer); "
        "CREATE FUNCTION wire_labelled_loop_program() RETURNS trigger LANGUAGE plpgsql AS "
        "'DECLARE round integer := 0; total integer := 0; BEGIN "
        "<<outer>> LOOP round := round + 1; EXIT outer WHEN round = 3; "
        "<<inner>> LOOP total := total + 1; CONTINUE outer; END LOOP; END LOOP; "
        "NEW.value := total; RETURN NEW; END'; "
        "CREATE TRIGGER wire_labelled_loop_before BEFORE INSERT ON wire_labelled_loop_target "
        "FOR EACH ROW EXECUTE FUNCTION wire_labelled_loop_program(); "
        "INSERT INTO wire_labelled_loop_target VALUES (1, 0)",
    )
    check("raw wire: labelled trigger loop setup succeeds", not any(kind == b"E" for kind, _ in labelled), labelled)
    check(
        "raw wire: parser-resolved labelled loop control is visible",
        first_text_row(simple_query(s, "SELECT value FROM wire_labelled_loop_target")) == "2",
    )
    records = simple_query(
        s,
        "CREATE TABLE wire_record_loop_target (id integer PRIMARY KEY, value integer); "
        "CREATE TABLE wire_record_loop_source (id integer PRIMARY KEY, delta integer); "
        "INSERT INTO wire_record_loop_source VALUES (1, 4), (2, 7); "
        "CREATE FUNCTION wire_record_loop_program() RETURNS trigger LANGUAGE plpgsql AS "
        "'DECLARE entry record; total integer := 0; BEGIN "
        "FOR entry IN SELECT id, delta FROM wire_record_loop_source ORDER BY id LOOP "
        "total := total + entry.id + entry.delta; END LOOP; NEW.value := total; RETURN NEW; END'; "
        "CREATE TRIGGER wire_record_loop_before BEFORE INSERT ON wire_record_loop_target "
        "FOR EACH ROW EXECUTE FUNCTION wire_record_loop_program(); "
        "INSERT INTO wire_record_loop_target VALUES (1, 0)",
    )
    check("raw wire: record trigger loop setup succeeds", not any(kind == b"E" for kind, _ in records), records)
    check(
        "raw wire: record trigger loop fields are visible",
        first_text_row(simple_query(s, "SELECT value FROM wire_record_loop_target")) == "14",
    )
    s.close()


def test_trigger_enablement_modes_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_trigger_modes (id integer PRIMARY KEY); "
        "CREATE FUNCTION wire_trigger_mode_fn() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN RETURN NEW; END'; "
        "CREATE TRIGGER wire_trigger_mode BEFORE INSERT ON wire_trigger_modes "
        "FOR EACH ROW EXECUTE FUNCTION wire_trigger_mode_fn(); "
        "ALTER TABLE wire_trigger_modes ENABLE REPLICA TRIGGER wire_trigger_mode; "
        "ALTER TABLE wire_trigger_modes ENABLE ALWAYS TRIGGER wire_trigger_mode",
    )
    check("raw wire: trigger mode DDL completes", not any(kind == b"E" for kind, _ in setup), setup)
    check(
        "raw wire: trigger mode reaches pg_trigger",
        first_text_row(
            simple_query(
                s,
                "SELECT tgenabled FROM pg_trigger WHERE tgname = 'wire_trigger_mode'",
            )
        )
        == "A",
    )
    disabled = simple_query(
        s,
        "ALTER TABLE wire_trigger_modes DISABLE TRIGGER wire_trigger_mode; "
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'wire_trigger_mode'",
    )
    check(
        "raw wire: disabled trigger mode reaches pg_trigger",
        first_text_row(disabled) == "D",
        disabled,
    )
    selectors = simple_query(
        s,
        "CREATE TRIGGER wire_trigger_mode_second BEFORE INSERT ON wire_trigger_modes "
        "FOR EACH ROW EXECUTE FUNCTION wire_trigger_mode_fn(); "
        "ALTER TABLE wire_trigger_modes DISABLE TRIGGER ALL; "
        "SELECT count(*) FROM pg_trigger WHERE tgrelid = 'wire_trigger_modes'::regclass "
        "AND tgenabled = 'D'; "
        "ALTER TABLE wire_trigger_modes ENABLE TRIGGER USER; "
        "SELECT count(*) FROM pg_trigger WHERE tgrelid = 'wire_trigger_modes'::regclass "
        "AND tgenabled = 'O'",
    )
    check(
        "raw wire: ALL and USER trigger selectors reach pg_trigger",
        [first_text_row([message]) for message in selectors if message[0] == b"D"] == ["2", "2"],
        selectors,
    )
    s.close()


def test_rewrite_rule_enablement_modes_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query(
        s,
        "CREATE TABLE wire_rule_modes_source (id integer); "
        "CREATE TABLE wire_rule_modes_audit (id integer); "
        "CREATE RULE wire_rule_modes_audit AS ON INSERT TO wire_rule_modes_source "
        "DO ALSO INSERT INTO wire_rule_modes_audit VALUES (NEW.id); "
        "ALTER TABLE wire_rule_modes_source DISABLE RULE wire_rule_modes_audit; "
        "INSERT INTO wire_rule_modes_source VALUES (1); "
        "ALTER TABLE wire_rule_modes_source ENABLE ALWAYS RULE wire_rule_modes_audit; "
        "INSERT INTO wire_rule_modes_source VALUES (2); "
        "SELECT ev_enabled FROM pg_rewrite WHERE rulename = 'wire_rule_modes_audit'; "
        "SELECT id FROM wire_rule_modes_audit; "
        "DROP TABLE wire_rule_modes_source; DROP TABLE wire_rule_modes_audit",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "raw wire: rewrite rule modes reach catalog and dispatch",
        not any(kind == b"E" for kind, _ in result) and rows == [["A"], ["2"]],
        result,
    )
    s.close()


def test_not_null_constraint_inheritance_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query(
        s,
        "CREATE TABLE wire_not_null_parent (id integer NOT NULL); "
        "CREATE TABLE wire_not_null_child (extra integer) INHERITS (wire_not_null_parent); "
        "ALTER TABLE wire_not_null_parent "
        "ALTER CONSTRAINT wire_not_null_parent_id_not_null NO INHERIT; "
        "SELECT connoinherit FROM pg_constraint "
        "WHERE conrelid = 'wire_not_null_parent'::regclass "
        "AND conname = 'wire_not_null_parent_id_not_null'; "
        "SELECT attnotnull FROM pg_attribute "
        "WHERE attrelid = 'wire_not_null_child'::regclass AND attname = 'id'; "
        "DROP TABLE wire_not_null_child; DROP TABLE wire_not_null_parent",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "raw wire: not-null constraint inheritance updates catalog provenance",
        not any(kind == b"E" for kind, _ in result) and rows == [["t"], ["t"]],
        result,
    )
    s.close()


def test_type_schema_moves_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE SCHEMA wire_moved_types; "
        "CREATE TYPE wire_moved_state AS ENUM ('ready', 'blocked'); "
        "CREATE TYPE wire_moved_point AS (x integer, y integer); "
        "CREATE TYPE wire_alterable_point AS (value integer); "
        "ALTER TYPE wire_alterable_point ALTER ATTRIBUTE value TYPE bigint; "
        "CREATE ROLE wire_composite_type_owner; "
        "ALTER TYPE wire_alterable_point OWNER TO wire_composite_type_owner; "
        "CREATE TABLE wire_moved_values (state wire_moved_state, point wire_moved_point, points wire_moved_point[]); "
        "INSERT INTO wire_moved_values VALUES ('ready', ROW(3,4)::wire_moved_point, ARRAY[ROW(5,6)::wire_moved_point]); "
        "ALTER TYPE wire_moved_state SET SCHEMA wire_moved_types; "
        "ALTER TYPE wire_moved_point SET SCHEMA wire_moved_types",
    )
    check("raw wire: type schema moves succeed", not any(kind == b"E" for kind, _ in setup), setup)
    check(
        "raw wire: moved types retain existing values",
        first_text_row(simple_query(s, "SELECT state::text || ':' || (point).x || ':' || (point).y FROM wire_moved_values"))
        == "ready:3:4",
    )
    check(
        "raw wire: moved composite arrays and backing catalog relation retain type identity",
        first_text_row(
            simple_query(
                s,
                "SELECT pg_typeof(points)::text || ':' || "
                "(SELECT atttypid::regtype::text FROM pg_attribute "
                "WHERE attrelid = 'wire_alterable_point'::regclass AND attname = 'value') "
                "FROM wire_moved_values",
            )
        )
        == "wire_moved_types.wire_moved_point[]:bigint",
    )
    check(
        "raw wire: ALTER TYPE OWNER resolves a named composite",
        first_text_row(
            simple_query(
                s,
                "SELECT pg_get_userbyid(typowner) FROM pg_type "
                "WHERE typname = 'wire_alterable_point'",
            )
        )
        == "wire_composite_type_owner",
    )
    cleanup = simple_query(
        s,
        "ALTER TYPE wire_alterable_point OWNER TO postgres; "
        "DROP ROLE wire_composite_type_owner",
    )
    check(
        "raw wire: named-composite owner cleanup succeeds",
        not any(kind == b"E" for kind, _ in cleanup),
        cleanup,
    )
    s.close()


def test_user_defined_aggregate_over_named_binary_portal():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE FUNCTION wire_aggregate_state(state bigint, value integer) "
        "RETURNS bigint LANGUAGE SQL AS 'SELECT coalesce(state, 0) + value'; "
        "CREATE FUNCTION wire_aggregate_final(state bigint) "
        "RETURNS bigint LANGUAGE SQL AS 'SELECT state * 2'; "
        "CREATE FUNCTION wire_aggregate_first_state(state anyelement, value anyelement) "
        "RETURNS anyelement LANGUAGE SQL AS 'SELECT coalesce(state, value)'; "
        "CREATE AGGREGATE wire_total(integer) "
        "(SFUNC = wire_aggregate_state, STYPE = bigint, FINALFUNC = wire_aggregate_final); "
        "CREATE AGGREGATE wire_first(anyelement) "
        "(SFUNC = wire_aggregate_first_state, STYPE = anyelement)",
    )
    check(
        "raw wire: user-defined aggregate setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    parse = frontend_message(
        b"P",
        b"wire_aggregate_statement\x00SELECT wire_total($1)\x00"
        + struct.pack("!hi", 1, 23),
    )
    bind = frontend_message(
        b"B",
        b"wire_aggregate_portal\x00wire_aggregate_statement\x00"
        + struct.pack("!hhh", 1, 1, 1)
        + struct.pack("!ii", 4, 7)
        + struct.pack("!hh", 1, 1),
    )
    describe = frontend_message(b"D", b"Pwire_aggregate_portal\x00")
    execute = frontend_message(b"E", b"wire_aggregate_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    messages = []
    while True:
        item = read_message(s)
        messages.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    data = next((payload for kind, payload in messages if kind == b"D"), None)
    check(
        "raw wire: aggregate portal preserves bigint binary result metadata",
        description is not None
        and row_description_type_oids(description) == [20]
        and row_description_formats(description) == [1],
        messages,
    )
    check(
        "raw wire: aggregate portal executes a binary int4 Bind",
        data == b"\x00\x01\x00\x00\x00\x08" + struct.pack("!q", 14),
        messages,
    )
    parse = frontend_message(
        b"P",
        b"wire_polymorphic_aggregate_statement\x00SELECT wire_first($1)\x00"
        + struct.pack("!hi", 1, 23),
    )
    bind = frontend_message(
        b"B",
        b"wire_polymorphic_aggregate_portal\x00wire_polymorphic_aggregate_statement\x00"
        + struct.pack("!hhh", 1, 1, 1)
        + struct.pack("!ii", 4, 9)
        + struct.pack("!hh", 1, 1),
    )
    describe = frontend_message(b"D", b"Pwire_polymorphic_aggregate_portal\x00")
    execute = frontend_message(b"E", b"wire_polymorphic_aggregate_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    messages = []
    while True:
        item = read_message(s)
        messages.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    data = next((payload for kind, payload in messages if kind == b"D"), None)
    check(
        "raw wire: polymorphic aggregate resolves Bind and Result as int4",
        description is not None
        and row_description_type_oids(description) == [23]
        and row_description_formats(description) == [1]
        and data == b"\x00\x01\x00\x00\x00\x04" + struct.pack("!i", 9),
        messages,
    )
    s.close()


def test_partitioned_tables_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_partition_parent (id integer PRIMARY KEY, note text) PARTITION BY RANGE (id); "
        "CREATE TABLE wire_partition_low PARTITION OF wire_partition_parent FOR VALUES FROM (0) TO (10); "
        "CREATE TABLE wire_partition_high PARTITION OF wire_partition_parent FOR VALUES FROM (10) TO (20); "
        "INSERT INTO wire_partition_parent VALUES (1, 'low')",
    )
    check("raw wire: partition DDL and routed insert complete", not any(kind == b"E" for kind, _ in setup), setup)
    moved = simple_query(
        s,
        "UPDATE wire_partition_parent SET id = 11, note = 'high' WHERE id = 1; "
        "SELECT id || ':' || note FROM wire_partition_parent",
    )
    check(
        "raw wire: partition-key update moves the physical row",
        first_text_row(moved) == "11:high",
        moved,
    )
    tree = simple_query(
        s,
        "CREATE TABLE wire_partition_tree (id integer, region integer) PARTITION BY RANGE (id); "
        "CREATE TABLE wire_partition_mid PARTITION OF wire_partition_tree FOR VALUES FROM (0) TO (100) PARTITION BY LIST (region); "
        "CREATE TABLE wire_partition_east PARTITION OF wire_partition_mid FOR VALUES IN (1); "
        "CREATE TABLE wire_partition_other (id integer, region integer); "
        "ALTER TABLE wire_partition_mid ATTACH PARTITION wire_partition_other DEFAULT; "
        "INSERT INTO wire_partition_tree VALUES (10, 1), (20, 2); "
        "ALTER TABLE wire_partition_mid DETACH PARTITION wire_partition_other; "
        "SELECT id || ':' || region FROM wire_partition_other",
    )
    check(
        "raw wire: subpartition attach and detach retain the physical row",
        first_text_row(tree) == "20:2",
        tree,
    )
    bound = simple_query(
        s,
        "SELECT relpartbound FROM pg_class WHERE relname = 'wire_partition_east'",
    )
    description = next(payload for kind, payload in bound if kind == b"T")
    check(
        "raw wire: partition bounds retain pg_node_tree metadata",
        row_description_type_oids(description) == [194]
        and first_text_row(bound) is not None,
        bound,
    )
    deparsed_bound = simple_query(
        s,
        "SELECT pg_get_expr(relpartbound,oid) FROM pg_class WHERE relname = 'wire_partition_east'",
    )
    check(
        "raw wire: partition bounds deparse through pg_get_expr",
        first_text_row(deparsed_bound) == "FOR VALUES IN (1)",
        deparsed_bound,
    )
    cleanup = simple_query(
        s,
        "DROP TABLE wire_partition_east, wire_partition_other, wire_partition_mid, wire_partition_tree",
    )
    check(
        "raw wire: partition hierarchy cleanup succeeds",
        not any(kind == b"E" for kind, _ in cleanup),
        cleanup,
    )
    s.close()


def test_table_lifecycle_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_lifecycle_parent (id integer) PARTITION BY RANGE (id); "
        "CREATE TABLE wire_lifecycle_child PARTITION OF wire_lifecycle_parent FOR VALUES FROM (0) TO (10); "
        "CREATE TYPE wire_lifecycle_row AS (id integer); "
        "CREATE TABLE wire_lifecycle_plain (id integer)",
    )
    storage = simple_query(
        s,
        "CREATE TABLE wire_lifecycle_storage (id integer) WITH (fillfactor = 80); "
        "ALTER TABLE wire_lifecycle_plain SET (fillfactor = 80); "
        "SELECT reloptions::text FROM pg_class WHERE relname = 'wire_lifecycle_plain'",
    )
    typed = simple_query(s, "CREATE TABLE wire_lifecycle_typed OF wire_lifecycle_row")
    detach = simple_query(
        s,
        "INSERT INTO wire_lifecycle_parent VALUES (4); "
        "ALTER TABLE wire_lifecycle_parent DETACH PARTITION wire_lifecycle_child CONCURRENTLY; "
        "SELECT count(*) FROM wire_lifecycle_parent",
    )
    detached_constraint = simple_query(
        s,
        "SELECT conname, contype, convalidated FROM pg_constraint "
        "WHERE conrelid = 'wire_lifecycle_child'::regclass",
    )
    detached_constraint_row = next(
        (payload for kind, payload in detached_constraint if kind == b"D"), None
    )
    inherited = simple_query(
        s,
        "CREATE TABLE wire_lifecycle_inherited (extra text) INHERITS (wire_lifecycle_plain); "
        "INSERT INTO wire_lifecycle_inherited VALUES (1, 'child'); "
        "UPDATE wire_lifecycle_plain SET id = 2 WHERE id = 1",
    )
    inherited_row = simple_query(s, "SELECT id FROM wire_lifecycle_inherited")
    inherited_catalog = simple_query(
        s,
        "SELECT inhseqno FROM pg_inherits WHERE inhrelid = 'wire_lifecycle_inherited'::regclass",
    )
    check(
        "raw wire: typed table, storage options, and concurrent detach are executable",
        not any(kind == b"E" for kind, _ in setup)
        and not any(kind == b"E" for kind, _ in storage)
        and first_text_row(storage) == "{fillfactor=80}"
        and not any(kind == b"E" for kind, _ in typed)
        and not any(kind == b"E" for kind, _ in detach)
        and first_text_row(detach) == "0"
        and not any(kind == b"E" for kind, _ in detached_constraint)
        and detached_constraint_row is not None
        and text_row_fields(detached_constraint_row)
        == ["wire_lifecycle_child_id_check", "c", "t"]
        and not any(kind == b"E" for kind, _ in inherited)
        and first_text_row(inherited_row) == "2"
        and first_text_row(inherited_catalog) == "1",
        setup
        + storage
        + typed
        + detach
        + detached_constraint
        + inherited
        + inherited_row
        + inherited_catalog,
    )
    cleanup = simple_query(
        s,
        "DROP TABLE wire_lifecycle_child, wire_lifecycle_parent, wire_lifecycle_plain, wire_lifecycle_storage, wire_lifecycle_typed CASCADE; "
        "DROP TYPE wire_lifecycle_row",
    )
    check(
        "raw wire: table lifecycle boundary fixtures clean up",
        not any(kind == b"E" for kind, _ in cleanup),
        cleanup,
    )
    s.close()


def test_attached_index_constraint_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_attached_index_constraint (id integer); "
        "CREATE UNIQUE INDEX wire_attached_index_constraint_idx "
        "ON wire_attached_index_constraint (id); "
        "ALTER TABLE wire_attached_index_constraint "
        "ADD CONSTRAINT wire_attached_index_constraint_pkey "
        "PRIMARY KEY USING INDEX wire_attached_index_constraint_idx",
    )
    catalog = simple_query(
        s,
        "SELECT conindid = (SELECT oid FROM pg_class WHERE relname = conname) "
        "FROM pg_constraint WHERE conname = 'wire_attached_index_constraint_pkey'",
    )
    blocked = simple_query(s, "DROP INDEX wire_attached_index_constraint_pkey")
    renamed = simple_query(
        s,
        "ALTER INDEX wire_attached_index_constraint_pkey "
        "RENAME TO wire_attached_index_constraint_primary; "
        "SELECT conname FROM pg_constraint "
        "WHERE conname = 'wire_attached_index_constraint_primary'",
    )
    check(
        "raw wire: attached index and constraint retain one identity",
        not any(kind == b"E" for kind, _ in setup)
        and first_text_row(catalog) == "t"
        and has_sqlstate(blocked, "2BP01")
        and not any(kind == b"E" for kind, _ in renamed)
        and first_text_row(renamed) == "wire_attached_index_constraint_primary",
        setup + catalog + blocked + renamed,
    )
    cleanup = simple_query(s, "DROP TABLE wire_attached_index_constraint")
    check(
        "raw wire: attached index fixture cleanup succeeds",
        not any(kind == b"E" for kind, _ in cleanup),
        cleanup,
    )
    s.close()


def test_deferred_constraint_commit_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_deferred_constraint (value integer, "
        "CONSTRAINT wire_deferred_key UNIQUE (value) DEFERRABLE INITIALLY DEFERRED); "
        "INSERT INTO wire_deferred_constraint VALUES (1); BEGIN",
    )
    check(
        "raw wire: deferred constraint setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    inserted = extended_binary_parameter(
        s,
        "INSERT INTO wire_deferred_constraint VALUES ($1)",
        23,
        struct.pack("!i", 1),
    )
    check(
        "raw wire: binary Bind can raise a deferred obligation",
        not any(kind == b"E" for kind, _ in inserted)
        and inserted[-1] == (b"Z", b"T"),
        inserted,
    )
    committed = simple_query(s, "COMMIT")
    check(
        "raw wire: commit reports the deferred SQLSTATE and leaves idle state",
        has_sqlstate(committed, "23505") and committed[-1] == (b"Z", b"I"),
        committed,
    )
    s.close()


def test_constraint_trigger_savepoint_and_partition_clone_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_constraint_trigger_target (id integer PRIMARY KEY); "
        "CREATE TABLE wire_constraint_trigger_audit (id integer); "
        "CREATE FUNCTION wire_constraint_trigger_fn() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_constraint_trigger_audit VALUES (NEW.id); RETURN NEW; END'; "
        "CREATE CONSTRAINT TRIGGER wire_constraint_trigger AFTER INSERT "
        "ON wire_constraint_trigger_target DEFERRABLE INITIALLY DEFERRED "
        "FOR EACH ROW EXECUTE FUNCTION wire_constraint_trigger_fn(); "
        "BEGIN; INSERT INTO wire_constraint_trigger_target VALUES (1); "
        "SAVEPOINT queued; SET CONSTRAINTS wire_constraint_trigger IMMEDIATE; "
        "ROLLBACK TO SAVEPOINT queued; COMMIT",
    )
    check(
        "raw wire: savepoint restores a completed constraint-trigger event",
        not any(kind == b"E" for kind, _ in setup)
        and first_text_row(simple_query(s, "SELECT id FROM wire_constraint_trigger_audit")) == "1",
        setup,
    )

    partition = simple_query(
        s,
        "CREATE TABLE wire_clone_root (id integer) PARTITION BY RANGE (id); "
        "CREATE TABLE wire_clone_low PARTITION OF wire_clone_root FOR VALUES FROM (0) TO (100); "
        "CREATE FUNCTION wire_clone_fn() RETURNS trigger LANGUAGE plpgsql AS "
        "'BEGIN INSERT INTO wire_constraint_trigger_audit VALUES (NEW.id); RETURN NEW; END'; "
        "CREATE TRIGGER wire_clone_after AFTER INSERT ON wire_clone_root "
        "FOR EACH ROW EXECUTE FUNCTION wire_clone_fn(); "
        "ALTER TABLE ONLY wire_clone_root DISABLE TRIGGER wire_clone_after; "
        "INSERT INTO wire_clone_root VALUES (2); "
        "ALTER TABLE wire_clone_low DISABLE TRIGGER wire_clone_after; "
        "INSERT INTO wire_clone_root VALUES (3)",
    )
    clone_rows = simple_query(
        s,
        "SELECT c.relname || ':' || t.tgenabled::text FROM pg_trigger t "
        "JOIN pg_class c ON c.oid = t.tgrelid WHERE t.tgname = 'wire_clone_after' "
        "ORDER BY c.relname",
    )
    check(
        "raw wire: ONLY and leaf clone firing modes are independent",
        not any(kind == b"E" for kind, _ in partition)
        and [first_text_row([message]) for message in clone_rows if message[0] == b"D"]
        == ["wire_clone_low:D", "wire_clone_root:D"]
        and first_text_row(
            simple_query(s, "SELECT string_agg(id::text, ',' ORDER BY id) FROM wire_constraint_trigger_audit")
        )
        == "1,2",
        partition + clone_rows,
    )
    s.close()


def test_row_security_over_named_statement_and_portal():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE ROLE wire_rls_client; "
        "CREATE TABLE wire_rls_target (id integer PRIMARY KEY, tenant text); "
        "INSERT INTO wire_rls_target VALUES (1, 'wire_rls_client'), (2, 'other'); "
        "ALTER TABLE wire_rls_target ENABLE ROW LEVEL SECURITY; "
        "CREATE POLICY wire_rls_rows ON wire_rls_target TO wire_rls_client "
        "USING (tenant = 'wire_rls_client'); "
        "GRANT SELECT ON wire_rls_target TO wire_rls_client; "
        "SET ROLE wire_rls_client",
    )
    check("raw wire: row-security setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    parse = frontend_message(
        b"P",
        b"wire_rls_statement\x00SELECT id FROM wire_rls_target ORDER BY id\x00\x00\x00",
    )
    bind = frontend_message(
        b"B",
        b"wire_rls_portal\x00wire_rls_statement\x00" + struct.pack("!hhh", 0, 0, 0),
    )
    describe = frontend_message(b"D", b"Pwire_rls_portal\x00")
    execute = frontend_message(b"E", b"wire_rls_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    check(
        "raw wire: named portal applies row security before returning rows",
        description is not None
        and row_description_type_oids(description) == [23]
        and [first_text_row([message]) for message in out if message[0] == b"D"] == ["1"],
        out,
    )
    s.close()


def test_nested_materialized_cte_named_portal():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(s, "CREATE SEQUENCE wire_cte_sequence")
    check("raw wire: CTE sequence setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    query = (
        "WITH outer_value AS MATERIALIZED ("
        "SELECT nextval('wire_cte_sequence') AS marker, $1::varchar(5) AS label) "
        "SELECT nested.left_marker, nested.right_marker, nested.label FROM ("
        "WITH inner_value AS MATERIALIZED (SELECT marker, label FROM outer_value) "
        "SELECT l.marker AS left_marker, r.marker AS right_marker, l.label "
        "FROM inner_value AS l CROSS JOIN inner_value AS r) AS nested"
    )
    parse = frontend_message(
        b"P",
        b"wire_cte_statement\x00" + query.encode() + b"\x00" + struct.pack("!hI", 1, 1043),
    )
    bind = frontend_message(
        b"B",
        b"wire_cte_portal\x00wire_cte_statement\x00"
        + struct.pack("!hh", 0, 1)
        + struct.pack("!i", 3)
        + b"abc"
        + struct.pack("!h", 0),
    )
    describe = frontend_message(b"D", b"Pwire_cte_portal\x00")
    execute = frontend_message(b"E", b"wire_cte_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    out = []
    while True:
        item = read_message(s)
        out.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in out if kind == b"T"), None)
    check(
        "raw wire: nested materialized CTE retains typed portal metadata and evaluates once",
        description is not None
        and row_description_type_oids(description) == [20, 20, 1043]
        and row_description_type_modifiers(description) == [-1, -1, 9]
        and [text_row_fields(payload) for kind, payload in out if kind == b"D"]
        == [["1", "1", "abc"]],
        out,
    )
    s.close()


def test_format_models_over_named_portal():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(s, "SET TimeZone='-05:00'")
    check("raw wire: formatting session setup succeeds", not any(kind == b"E" for kind, _ in setup), setup)
    query = (
        "SELECT to_number($1,$2)::text, to_char($3::timestamptz,$4), "
        "to_char(interval '2 years 3 mons 15 days 36:07:05.123456',$5)"
    )
    parse = frontend_message(
        b"P",
        b"wire_format_statement\x00"
        + query.encode()
        + b"\x00"
        + struct.pack("!hIIIII", 5, 25, 25, 1184, 25, 25),
    )
    values = [
        b"XIV",
        b"RN",
        b"2024-02-29 23:07:05.123456-05",
        b"YYYY-MM-DD HH24:MI:SS.US OF",
        b"YYYY|MM|DDD|DD|HH24|MI|SS.MS",
    ]
    body = b"wire_format_portal\x00wire_format_statement\x00" + struct.pack("!hh", 0, len(values))
    for value in values:
        body += struct.pack("!i", len(value)) + value
    body += struct.pack("!hhhh", 3, 1, 0, 1)
    bind = frontend_message(b"B", body)
    describe = frontend_message(b"D", b"Pwire_format_portal\x00")
    execute = frontend_message(b"E", b"wire_format_portal\x00\x00\x00\x00\x00")
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in output if kind == b"T"), None)
    row = next((payload for kind, payload in output if kind == b"D"), None)
    check(
        "raw wire: parsed format models retain text OIDs and requested formats",
        description is not None
        and row_description_type_oids(description) == [25, 25, 25]
        and row_description_formats(description) == [1, 0, 1],
        output,
    )
    check(
        "raw wire: named portal applies PostgreSQL numeric, zone, and interval models",
        row is not None
        and text_row_fields(row)
        == [
            "14",
            "2024-03-01 09:07:05.123456 +05",
            "0002|03|825|15|36|07|05.123",
        ],
        output,
    )
    s.close()


def test_table_sample_binary_bind_and_named_portal():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_sample_source (id integer PRIMARY KEY); "
        "INSERT INTO wire_sample_source SELECT value FROM generate_series(1,20) value",
    )
    check(
        "raw wire: TABLESAMPLE source setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    query = (
        "SELECT id FROM wire_sample_source "
        "TABLESAMPLE BERNOULLI ($1) REPEATABLE ($2) ORDER BY id"
    )
    parse = frontend_message(
        b"P",
        b"wire_sample_statement\x00" + query.encode() + b"\x00" + struct.pack("!h", 0),
    )
    bind_body = (
        b"wire_sample_portal\x00wire_sample_statement\x00"
        + struct.pack("!hhh", 2, 1, 1)
        + struct.pack("!h", 2)
        + struct.pack("!if", 4, 100.0)
        + struct.pack("!id", 8, 42.0)
        + struct.pack("!hh", 1, 1)
    )
    bind = frontend_message(b"B", bind_body)
    describe = frontend_message(b"D", b"Pwire_sample_portal\x00")
    execute_first = frontend_message(b"E", b"wire_sample_portal\x00" + struct.pack("!i", 7))
    execute_rest = frontend_message(b"E", b"wire_sample_portal\x00" + struct.pack("!i", 0))
    s.sendall(parse + bind + describe + execute_first + execute_rest + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in output if kind == b"T"), None)
    rows = [payload for kind, payload in output if kind == b"D"]
    check(
        "raw wire: inferred TABLESAMPLE parameters accept binary float4/float8 Bind values",
        not any(kind == b"E" for kind, _ in output)
        and description is not None
        and row_description_type_oids(description) == [23]
        and row_description_formats(description) == [1],
        output,
    )
    check(
        "raw wire: sampled named portal suspends and resumes without resampling",
        len(rows) == 20
        and b"s" in [kind for kind, _ in output]
        and rows[0] == b"\x00\x01\x00\x00\x00\x04" + struct.pack("!i", 1)
        and rows[-1] == b"\x00\x01\x00\x00\x00\x04" + struct.pack("!i", 20),
        output,
    )
    s.close()


def test_join_using_alias_grouping_quantifier_binary_portal():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_using_left (id integer, payload text); "
        "CREATE TABLE wire_using_right (id integer, payload text); "
        "INSERT INTO wire_using_left VALUES (1,'a'),(1,'b'),(2,'c'); "
        "INSERT INTO wire_using_right VALUES (1,'x'),(2,'y')",
    )
    check(
        "raw wire: JOIN USING alias source setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    query = (
        "SELECT merged.id, count(*) FROM wire_using_left "
        "JOIN wire_using_right USING (id) AS merged "
        "GROUP BY DISTINCT GROUPING SETS ((merged.id),(merged.id)) "
        "HAVING count(*) >= $1 ORDER BY merged.id USING >"
    )
    parse = frontend_message(
        b"P",
        b"wire_using_statement\x00" + query.encode() + b"\x00" + struct.pack("!h", 0),
    )
    bind_body = b"wire_using_portal\x00wire_using_statement\x00"
    bind_body += struct.pack("!hh", 1, 1)
    bind_body += struct.pack("!hiq", 1, 8, 1)
    bind_body += struct.pack("!hh", 1, 1)
    bind = frontend_message(b"B", bind_body)
    describe = frontend_message(b"D", b"Pwire_using_portal\x00")
    execute_first = frontend_message(b"E", b"wire_using_portal\x00" + struct.pack("!i", 1))
    execute_rest = frontend_message(b"E", b"wire_using_portal\x00" + struct.pack("!i", 0))
    s.sendall(parse + bind + describe + execute_first + execute_rest + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in output if kind == b"T"), None)
    rows = [payload for kind, payload in output if kind == b"D"]
    check(
        "raw wire: merged USING alias and grouping quantifier retain binary metadata",
        not any(kind == b"E" for kind, _ in output)
        and description is not None
        and row_description_type_oids(description) == [23, 20]
        and row_description_formats(description) == [1, 1],
        output,
    )
    check(
        "raw wire: merged grouping portal suspends and resumes in USING order",
        len(rows) == 2
        and b"s" in [kind for kind, _ in output]
        and rows[0]
        == b"\x00\x02\x00\x00\x00\x04"
        + struct.pack("!i", 2)
        + b"\x00\x00\x00\x08"
        + struct.pack("!q", 1)
        and rows[1]
        == b"\x00\x02\x00\x00\x00\x04"
        + struct.pack("!i", 1)
        + b"\x00\x00\x00\x08"
        + struct.pack("!q", 2),
        output,
    )
    s.close()


def test_catalog_operator_binary_bind_and_result_description():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE FUNCTION wire_catalog_operator(integer, integer) RETURNS text "
        "LANGUAGE SQL RETURN 'wire'; "
        "CREATE FUNCTION wire_prefix_operator(integer) RETURNS integer "
        "LANGUAGE SQL RETURN -$1; "
        "CREATE OPERATOR public.@+ (FUNCTION = wire_catalog_operator, "
        "LEFTARG = integer, RIGHTARG = integer); "
        "CREATE OPERATOR public.!! (FUNCTION = wire_prefix_operator, RIGHTARG = integer)",
    )
    check(
        "raw wire: catalog operator setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )
    query = "SELECT $1 OPERATOR(public.@+) $2, OPERATOR(public.!!) $3"
    parse = frontend_message(
        b"P", b"wire_operator_statement\x00" + query.encode() + b"\x00" + struct.pack("!h", 0)
    )
    bind_body = b"wire_operator_portal\x00wire_operator_statement\x00"
    bind_body += struct.pack("!hhhh", 3, 1, 1, 1)
    bind_body += struct.pack("!h", 3)
    bind_body += (
        struct.pack("!ii", 4, 7)
        + struct.pack("!ii", 4, 9)
        + struct.pack("!ii", 4, 11)
    )
    bind_body += struct.pack("!hhh", 2, 1, 1)
    bind = frontend_message(b"B", bind_body)
    describe = frontend_message(b"D", b"Pwire_operator_portal\x00")
    execute = frontend_message(b"E", b"wire_operator_portal\x00" + struct.pack("!i", 0))
    s.sendall(parse + bind + describe + execute + frontend_message(b"S"))
    output = []
    while True:
        item = read_message(s)
        output.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in output if kind == b"T"), None)
    row = next((payload for kind, payload in output if kind == b"D"), None)
    check(
        "raw wire: custom operator keeps inferred binary Bind and text Result identity",
        not any(kind == b"E" for kind, _ in output)
        and description is not None
        and row_description_type_oids(description) == [25, 23]
        and row_description_formats(description) == [1, 1]
        and row
        == b"\x00\x02\x00\x00\x00\x04wire\x00\x00\x00\x04"
        + struct.pack("!i", -11),
        output,
    )
    s.close()


def test_collation_and_conversion_extended_wire_metadata():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE COLLATION wire_byte_order (PROVIDER = libc, LOCALE = 'C'); "
        "CREATE DEFAULT CONVERSION wire_latin1_to_utf8 FOR 'LATIN1' TO 'UTF8' "
        "FROM pg_catalog.iso8859_1_to_utf8; "
        "CREATE TABLE wire_collated_values(value text COLLATE wire_byte_order); "
        "INSERT INTO wire_collated_values VALUES ('wire')",
    )
    check(
        "raw wire: collation and conversion setup succeeds",
        not any(kind == b"E" for kind, _ in setup),
        setup,
    )

    messages = extended_binary_result(
        s, "SELECT value COLLATE wire_byte_order FROM wire_collated_values"
    )
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    check(
        "raw wire: named collation retains text type and binary result metadata",
        not any(kind == b"E" for kind, _ in messages)
        and description is not None
        and row_description_type_oids(description) == [25]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x04wire",
        messages,
    )

    messages = extended_binary_result(
        s, "SELECT convert(decode('e9', 'hex'), 'LATIN1', 'UTF8')"
    )
    description = next((payload for kind, payload in messages if kind == b"T"), None)
    row = next((payload for kind, payload in messages if kind == b"D"), None)
    check(
        "raw wire: conversion retains bytea type and binary result metadata",
        not any(kind == b"E" for kind, _ in messages)
        and description is not None
        and row_description_type_oids(description) == [17]
        and row_description_formats(description) == [1]
        and row == b"\x00\x01\x00\x00\x00\x02\xc3\xa9",
        messages,
    )
    catalog = simple_query(
        s,
        "SELECT collprovider::text || '|' || collencoding::text FROM pg_collation "
        "WHERE collname = 'wire_byte_order'",
    )
    check(
        "raw wire: named collation is visible through pg_catalog",
        first_text_row(catalog) == "c|6",
        catalog,
    )
    s.close()


def test_event_trigger_introspection_extended_wire_contract():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    def describe(name, query, expected_oids):
        statement = (name + "_statement").encode()
        portal = (name + "_portal").encode()
        parse = frontend_message(
            b"P", statement + b"\x00" + query.encode() + b"\x00\x00\x00"
        )
        bind = frontend_message(
            b"B", portal + b"\x00" + statement + b"\x00" + struct.pack("!hhh", 0, 0, 0)
        )
        portal_description = frontend_message(b"D", b"P" + portal + b"\x00")
        execute = frontend_message(b"E", portal + b"\x00" + struct.pack("!i", 0))
        s.sendall(parse + bind + portal_description + execute + frontend_message(b"S"))
        messages = []
        while True:
            item = read_message(s)
            messages.append(item)
            if item[0] == b"Z":
                break
        description = next(
            (payload for kind, payload in messages if kind == b"T"), None
        )
        check(
            f"event-trigger wire: {name} Describe exposes PostgreSQL OIDs",
            description is not None
            and row_description_type_oids(description) == expected_oids
            and row_description_formats(description) == [0] * len(expected_oids),
            messages,
        )
        error = next((payload for kind, payload in messages if kind == b"E"), b"")
        check(
            f"event-trigger wire: {name} Execute rejects an absent trigger context",
            b"C0A000" in error and b"can only be called in an event trigger function" in error,
            messages,
        )

    describe(
        "ddl_commands",
        "SELECT * FROM pg_event_trigger_ddl_commands()",
        [26, 26, 23, 25, 25, 25, 25, 16, 32],
    )
    describe(
        "dropped_objects",
        "SELECT * FROM pg_event_trigger_dropped_objects()",
        [26, 26, 23, 16, 16, 16, 25, 25, 25, 25, 1009, 1009],
    )
    s.close()


def test_two_phase_transactions_extended_wire_contract():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    def execute(text):
        parse = frontend_message(b"P", b"\x00" + text.encode() + b"\x00\x00\x00")
        bind = frontend_message(b"B", b"\x00\x00" + struct.pack("!hhh", 0, 0, 0))
        run = frontend_message(b"E", b"\x00\x00\x00\x00\x00")
        s.sendall(parse + bind + run + frontend_message(b"S"))
        messages = []
        while True:
            item = read_message(s)
            messages.append(item)
            if item[0] == b"Z":
                return messages

    setup = simple_query(
        s,
        "CREATE TABLE wire_two_phase (id integer PRIMARY KEY, value text); "
        "INSERT INTO wire_two_phase VALUES (1, 'before')",
    )
    begin = execute("BEGIN")
    changed = execute("UPDATE wire_two_phase SET value = 'after' WHERE id = 1")
    prepared = execute("PREPARE TRANSACTION 'wire-two-phase'")
    check(
        "two-phase wire: extended PREPARE detaches the transaction",
        not any(kind == b"E" for messages in (setup, begin, changed, prepared) for kind, _ in messages)
        and next((payload for kind, payload in prepared if kind == b"C"), None)
        == b"PREPARE TRANSACTION\x00"
        and prepared[-1] == (b"Z", b"I"),
        setup + begin + changed + prepared,
    )

    catalog = extended_binary_result(s, "SELECT transaction FROM pg_prepared_xacts")
    description = next((payload for kind, payload in catalog if kind == b"T"), None)
    row = next((payload for kind, payload in catalog if kind == b"D"), None)
    check(
        "two-phase wire: pg_prepared_xacts exposes binary xid identity",
        description is not None
        and row_description_type_oids(description) == [28]
        and row_description_formats(description) == [1]
        and row is not None
        and len(row) == 10
        and row[:6] == b"\x00\x01\x00\x00\x00\x04",
        catalog,
    )
    hidden = simple_query(s, "SELECT value FROM wire_two_phase WHERE id = 1")
    committed = execute("COMMIT PREPARED 'wire-two-phase'")
    check(
        "two-phase wire: COMMIT PREPARED completes before the next query",
        not any(kind == b"E" for kind, _ in committed)
        and (b"C", b"COMMIT PREPARED\x00") in committed
        and committed[-1] == (b"Z", b"I"),
        committed,
    )
    visible = simple_query(s, "SELECT value FROM wire_two_phase WHERE id = 1")
    check(
        "two-phase wire: extended COMMIT PREPARED publishes retained work",
        first_text_row(hidden) == "before"
        and not any(kind == b"E" for kind, _ in committed)
        and next((payload for kind, payload in committed if kind == b"C"), None)
        == b"COMMIT PREPARED\x00"
        and first_text_row(visible) == "after",
        hidden + committed + visible,
    )
    s.close()


def test_large_object_fast_path_function_call_contract():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)

    def call(function_oid, arguments):
        payload = struct.pack("!ihhh", function_oid, 1, 1, len(arguments))
        for argument in arguments:
            payload += struct.pack("!i", len(argument)) + argument
        payload += struct.pack("!h", 1)
        s.sendall(frontend_message(b"F", payload))
        response = read_message(s)
        ready = read_message(s)
        check(
            f"large-object fast path: function {function_oid} ends its command cycle",
            ready[0] == b"Z",
            ready,
        )
        return response

    oid = 93001
    created = call(3457, [struct.pack("!I", oid), b"raw-fast-path"])
    check(
        "large-object fast path: lo_from_bytea returns binary OID",
        created == (b"V", struct.pack("!iI", 4, oid)),
        created,
    )
    fetched = call(3458, [struct.pack("!I", oid)])
    check(
        "large-object fast path: lo_get returns binary bytea",
        fetched == (b"V", struct.pack("!i", 13) + b"raw-fast-path"),
        fetched,
    )
    transaction = simple_query(s, "BEGIN")
    check(
        "large-object fast path: descriptor transaction begins",
        transaction[-1] == (b"Z", b"T"),
        transaction,
    )
    opened = call(952, [struct.pack("!I", oid), struct.pack("!i", 0x40000)])
    descriptor = struct.unpack("!i", opened[1][4:])[0]
    first = call(954, [struct.pack("!i", descriptor), struct.pack("!i", 8192)])
    exhausted = call(954, [struct.pack("!i", descriptor), struct.pack("!i", 8192)])
    closed = call(953, [struct.pack("!i", descriptor)])
    check(
        "large-object fast path: descriptor read reaches EOF and closes",
        first == (b"V", struct.pack("!i", 13) + b"raw-fast-path")
        and exhausted == (b"V", struct.pack("!i", 0))
        and closed == (b"V", struct.pack("!ii", 4, 0)),
        (opened, first, exhausted, closed),
    )
    committed = simple_query(s, "COMMIT")
    check(
        "large-object fast path: descriptor transaction commits",
        committed[-1] == (b"Z", b"I"),
        committed,
    )
    removed = simple_query(s, f"SELECT lo_unlink({oid}::oid)")
    check(
        "large-object fast path: implicit commits share SQL visibility",
        first_text_row(removed) == "1",
        removed,
    )
    s.close()


def test_transport_eof_releases_transaction_locks():
    setup = connect()
    setup.sendall(startup_payload(0))
    drain_startup(setup)
    created = simple_query(setup, "CREATE TABLE wire_eof_lock (id integer)")
    check(
        "transport EOF: lock fixture is created",
        not any(kind == b"E" for kind, _ in created),
        created,
    )
    setup.close()

    blocker = connect()
    blocker.sendall(startup_payload(0))
    drain_startup(blocker)
    locked = simple_query(
        blocker,
        "BEGIN; LOCK TABLE wire_eof_lock IN ACCESS EXCLUSIVE MODE",
    )
    check(
        "transport EOF: explicit transaction owns the table lock",
        not any(kind == b"E" for kind, _ in locked) and locked[-1] == (b"Z", b"T"),
        locked,
    )
    blocker.shutdown(socket.SHUT_WR)
    while blocker.recv(8192):
        pass
    blocker.close()

    observer = connect()
    observer.sendall(startup_payload(0))
    drain_startup(observer)
    released = simple_query(
        observer,
        "BEGIN; LOCK TABLE wire_eof_lock IN ACCESS EXCLUSIVE MODE NOWAIT; "
        "COMMIT; DROP TABLE wire_eof_lock",
    )
    check(
        "transport EOF: server rollback releases every transaction lock",
        not any(kind == b"E" for kind, _ in released) and released[-1] == (b"Z", b"I"),
        released,
    )
    observer.close()


def test_catalog_comments_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query(
        s,
        "CREATE TABLE wire_catalog_comment (id integer, category integer); "
        "ALTER TABLE wire_catalog_comment ADD CONSTRAINT wire_catalog_constraint "
        "CHECK (id > 0); "
        "CREATE POLICY wire_catalog_policy ON wire_catalog_comment FOR SELECT USING (true); "
        "CREATE STATISTICS wire_catalog_statistics (ndistinct) "
        "ON id, category FROM wire_catalog_comment; "
        "CREATE ROLE wire_catalog_comment_role; "
        "CREATE FOREIGN DATA WRAPPER wire_catalog_comment_fdw NO HANDLER NO VALIDATOR; "
        "CREATE SERVER wire_catalog_comment_server "
        "FOREIGN DATA WRAPPER wire_catalog_comment_fdw; "
        "CREATE FOREIGN TABLE wire_catalog_comment_foreign (id integer) "
        "SERVER wire_catalog_comment_server; "
        "CREATE TYPE wire_catalog_comment_mood AS ENUM ('low', 'high'); "
        "CREATE FUNCTION wire_catalog_comment_mood_text(wire_catalog_comment_mood) "
        "RETURNS text LANGUAGE SQL RETURN 'mood'; "
        "CREATE FUNCTION wire_catalog_comment_same(integer, integer) "
        "RETURNS boolean LANGUAGE SQL RETURN $1 = $2; "
        "CREATE FUNCTION wire_catalog_comment_compare(integer, integer) "
        "RETURNS integer LANGUAGE SQL RETURN 0; "
        "CREATE CAST (wire_catalog_comment_mood AS text) "
        "WITH FUNCTION wire_catalog_comment_mood_text(wire_catalog_comment_mood); "
        "CREATE OPERATOR === (FUNCTION = wire_catalog_comment_same, "
        "LEFTARG = integer, RIGHTARG = integer); "
        "CREATE OPERATOR FAMILY wire_catalog_comment_family USING btree; "
        "CREATE OPERATOR CLASS wire_catalog_comment_class FOR TYPE integer USING btree "
        "FAMILY wire_catalog_comment_family AS OPERATOR 3 ===, "
        "FUNCTION 1 wire_catalog_comment_compare(integer, integer)",
    )
    result += simple_query(
        s,
        "COMMENT ON POLICY wire_catalog_policy ON wire_catalog_comment IS 'wire policy'; "
        "COMMENT ON STATISTICS wire_catalog_statistics IS 'wire statistics'; "
        "COMMENT ON ROLE wire_catalog_comment_role IS 'wire role'; "
        "COMMENT ON FOREIGN DATA WRAPPER wire_catalog_comment_fdw IS 'wire wrapper'; "
        "COMMENT ON SERVER wire_catalog_comment_server IS 'wire server'; "
        "COMMENT ON FOREIGN TABLE wire_catalog_comment_foreign IS 'wire foreign table'; "
        "COMMENT ON ACCESS METHOD btree IS 'wire access method'; "
        "COMMENT ON PROCEDURAL LANGUAGE plpgsql IS 'wire language'; "
        "COMMENT ON CAST (wire_catalog_comment_mood AS text) IS 'wire cast'; "
        "COMMENT ON OPERATOR === (integer, integer) IS 'wire operator'; "
        "COMMENT ON OPERATOR FAMILY wire_catalog_comment_family USING btree "
        "IS 'wire operator family'; "
        "COMMENT ON OPERATOR CLASS wire_catalog_comment_class USING btree "
        "IS 'wire operator class'; "
        "COMMENT ON CONSTRAINT wire_catalog_constraint ON wire_catalog_comment "
        "IS 'wire constraint'",
    )
    result += simple_query(
        s,
        "SELECT obj_description(oid, 'pg_policy') FROM pg_policy "
        "WHERE polname = 'wire_catalog_policy'; "
        "SELECT obj_description(oid, 'pg_statistic_ext') FROM pg_statistic_ext "
        "WHERE stxname = 'wire_catalog_statistics'; "
        "SELECT shobj_description(oid, 'pg_authid') FROM pg_roles "
        "WHERE rolname = 'wire_catalog_comment_role'; "
        "SELECT obj_description(oid, 'pg_foreign_data_wrapper') FROM pg_foreign_data_wrapper "
        "WHERE fdwname = 'wire_catalog_comment_fdw'; "
        "SELECT obj_description(oid, 'pg_foreign_server') FROM pg_foreign_server "
        "WHERE srvname = 'wire_catalog_comment_server'; "
        "SELECT obj_description('wire_catalog_comment_foreign'::regclass); "
        "SELECT obj_description(oid, 'pg_am') FROM pg_am WHERE amname = 'btree'; "
        "SELECT obj_description(oid, 'pg_language') FROM pg_language WHERE lanname = 'plpgsql'; "
        "SELECT obj_description(oid, 'pg_cast') FROM pg_cast "
        "WHERE castsource = 'wire_catalog_comment_mood'::regtype "
        "AND casttarget = 'text'::regtype; "
        "SELECT obj_description(oid, 'pg_operator') FROM pg_operator "
        "WHERE oprname = '===' AND oprleft = 'integer'::regtype; "
        "SELECT obj_description(oid, 'pg_opfamily') FROM pg_opfamily "
        "WHERE opfname = 'wire_catalog_comment_family'; "
        "SELECT obj_description(oid, 'pg_opclass') FROM pg_opclass "
        "WHERE opcname = 'wire_catalog_comment_class'; "
        "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint "
        "WHERE conrelid = 'wire_catalog_comment'::regclass "
        "AND conname = 'wire_catalog_constraint'",
    )
    result += simple_query(
        s,
        "DROP OPERATOR CLASS wire_catalog_comment_class USING btree; "
        "DROP OPERATOR FAMILY wire_catalog_comment_family USING btree; "
        "DROP OPERATOR === (integer, integer); "
        "DROP CAST (wire_catalog_comment_mood AS text); "
        "DROP FUNCTION wire_catalog_comment_compare(integer, integer); "
        "DROP FUNCTION wire_catalog_comment_same(integer, integer); "
        "DROP FUNCTION wire_catalog_comment_mood_text(wire_catalog_comment_mood); "
        "DROP TYPE wire_catalog_comment_mood; "
        "DROP TABLE wire_catalog_comment CASCADE; "
        "DROP FOREIGN TABLE wire_catalog_comment_foreign; "
        "DROP SERVER wire_catalog_comment_server; "
        "DROP FOREIGN DATA WRAPPER wire_catalog_comment_fdw; "
        "DROP ROLE wire_catalog_comment_role",
    )
    rows = [text_row_fields(payload)[0] for kind, payload in result if kind == b"D"]
    check(
        "catalog comments: raw simple-query wire path preserves typed catalog comments",
        not any(kind == b"E" for kind, _ in result)
        and rows
        == [
            "wire policy",
            "wire statistics",
            "wire role",
            "wire wrapper",
            "wire server",
            "wire foreign table",
            "wire access method",
            "wire language",
            "wire cast",
            "wire operator",
            "wire operator family",
            "wire operator class",
            "wire constraint",
        ],
        result,
    )
    s.close()


def test_privilege_targets_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE ROLE wire_privilege_owner; "
        "CREATE ROLE wire_privilege_reader; "
        "CREATE SCHEMA wire_privilege_schema; "
        "GRANT USAGE, CREATE ON SCHEMA wire_privilege_schema "
        "TO wire_privilege_owner, wire_privilege_reader; "
        "SET ROLE wire_privilege_owner; "
        "CREATE TYPE wire_privilege_schema.wire_privilege_pair AS (value integer); "
        "CREATE FUNCTION wire_privilege_schema.wire_privilege_function() "
        "RETURNS integer LANGUAGE sql AS 'SELECT 7'; "
        "CREATE PROCEDURE wire_privilege_schema.wire_privilege_procedure() "
        "LANGUAGE sql AS 'SELECT 1'; "
        "RESET ROLE; "
        "REVOKE USAGE ON LANGUAGE sql FROM PUBLIC; "
        "GRANT USAGE ON LANGUAGE sql TO wire_privilege_reader; "
        "GRANT USAGE ON TYPE wire_privilege_schema.wire_privilege_pair TO wire_privilege_reader; "
        "REVOKE EXECUTE ON FUNCTION wire_privilege_schema.wire_privilege_function() FROM PUBLIC; "
        "REVOKE EXECUTE ON PROCEDURE wire_privilege_schema.wire_privilege_procedure() FROM PUBLIC; "
        "GRANT EXECUTE ON ALL PROCEDURES IN SCHEMA wire_privilege_schema "
        "TO wire_privilege_reader",
    )
    initial = simple_query(
        s,
        "SELECT has_language_privilege('wire_privilege_reader', 14::oid, 'USAGE'), "
        "has_type_privilege('wire_privilege_reader', 'wire_privilege_schema.wire_privilege_pair', 'USAGE'), "
        "has_function_privilege('wire_privilege_reader', "
        "'wire_privilege_schema.wire_privilege_function()', 'EXECUTE'), "
        "has_function_privilege('wire_privilege_reader', "
        "'wire_privilege_schema.wire_privilege_procedure()', 'EXECUTE'), "
        "lanacl IS NOT NULL FROM pg_language WHERE lanname = 'sql'",
    )
    reader_ddl = simple_query(
        s,
        "SET ROLE wire_privilege_reader; "
        "CREATE FUNCTION wire_privilege_schema.wire_privilege_sql_allowed() "
        "RETURNS integer LANGUAGE sql AS 'SELECT 9'; "
        "CREATE TABLE wire_privilege_schema.wire_privilege_values "
        "(value wire_privilege_schema.wire_privilege_pair); "
        "RESET ROLE; "
    )
    routine_changes = simple_query(
        s,
        "GRANT EXECUTE ON ALL ROUTINES IN SCHEMA wire_privilege_schema TO wire_privilege_reader; "
        "REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA wire_privilege_schema "
        "FROM wire_privilege_reader; "
        "SELECT has_function_privilege('wire_privilege_reader', "
        "'wire_privilege_schema.wire_privilege_function()', 'EXECUTE'), "
        "has_function_privilege('wire_privilege_reader', "
        "'wire_privilege_schema.wire_privilege_procedure()', 'EXECUTE')",
    )
    cleanup = simple_query(
        s,
        "DROP TABLE wire_privilege_schema.wire_privilege_values; "
        "DROP FUNCTION wire_privilege_schema.wire_privilege_sql_allowed(); "
        "DROP FUNCTION wire_privilege_schema.wire_privilege_function(); "
        "DROP PROCEDURE wire_privilege_schema.wire_privilege_procedure(); "
        "DROP TYPE wire_privilege_schema.wire_privilege_pair; "
        "REVOKE USAGE ON LANGUAGE sql FROM wire_privilege_reader; "
        "GRANT USAGE ON LANGUAGE sql TO PUBLIC; "
        "REVOKE USAGE, CREATE ON SCHEMA wire_privilege_schema "
        "FROM wire_privilege_owner, wire_privilege_reader; "
        "DROP SCHEMA wire_privilege_schema; "
        "DROP ROLE wire_privilege_reader; "
        "DROP ROLE wire_privilege_owner",
    )
    initial_rows = [text_row_fields(payload) for kind, payload in initial if kind == b"D"]
    routine_rows = [
        text_row_fields(payload) for kind, payload in routine_changes if kind == b"D"
    ]
    results = (setup, initial, reader_ddl, routine_changes, cleanup)
    check(
        "privilege targets: raw simple-query wire preserves language, composite, and routine ACLs",
        not any(kind == b"E" for result in results for kind, _ in result)
        and initial_rows == [["t", "t", "f", "t", "t"]]
        and routine_rows == [["f", "t"]],
        results,
    )
    s.close()


def test_generated_expression_lifecycle_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE TABLE wire_generated_lifecycle "
        "(a integer, b integer GENERATED ALWAYS AS (a + 1) STORED); "
        "INSERT INTO wire_generated_lifecycle (a) VALUES (2), (4); "
        "ALTER TABLE wire_generated_lifecycle "
        "ALTER COLUMN b SET EXPRESSION AS (a * 10)",
    )
    rewritten = simple_query(
        s,
        "SELECT a, b FROM wire_generated_lifecycle ORDER BY a",
    )
    set_default = simple_query(
        s,
        "ALTER TABLE wire_generated_lifecycle ALTER COLUMN b SET DEFAULT 7",
    )
    drop_default = simple_query(
        s,
        "ALTER TABLE wire_generated_lifecycle ALTER COLUMN b DROP DEFAULT",
    )
    add_identity = simple_query(
        s,
        "ALTER TABLE wire_generated_lifecycle ALTER COLUMN b SET NOT NULL; "
        "ALTER TABLE wire_generated_lifecycle "
        "ALTER COLUMN b ADD GENERATED ALWAYS AS IDENTITY",
    )
    drop_expression = simple_query(
        s,
        "ALTER TABLE wire_generated_lifecycle ALTER COLUMN b DROP EXPRESSION; "
        "UPDATE wire_generated_lifecycle SET b = 99 WHERE a = 2; "
        "INSERT INTO wire_generated_lifecycle VALUES (7, 8); "
        "SELECT a, b, attgenerated FROM wire_generated_lifecycle "
        "CROSS JOIN pg_attribute "
        "WHERE attrelid = 'wire_generated_lifecycle'::regclass AND attname = 'b' "
        "ORDER BY a; "
        "ALTER TABLE wire_generated_lifecycle ALTER COLUMN b DROP EXPRESSION IF EXISTS",
    )
    cleanup = simple_query(s, "DROP TABLE wire_generated_lifecycle")
    rewritten_rows = [text_row_fields(payload) for kind, payload in rewritten if kind == b"D"]
    dropped_rows = [
        text_row_fields(payload) for kind, payload in drop_expression if kind == b"D"
    ]
    results = (
        setup,
        rewritten,
        set_default,
        drop_default,
        add_identity,
        drop_expression,
        cleanup,
    )
    check(
        "generated expressions: raw wire preserves rewrites and typed DROP EXPRESSION transition",
        not any(kind == b"E" for result in (setup, rewritten, drop_expression, cleanup) for kind, _ in result)
        and has_sqlstate(set_default, "42601")
        and has_sqlstate(drop_default, "42601")
        and has_sqlstate(add_identity, "55000")
        and rewritten_rows == [["2", "20"], ["4", "40"]]
        and dropped_rows == [["2", "99", ""], ["4", "40", ""], ["7", "8", ""]]
        and any(kind == b"N" and b"is not a generated column, skipping" in payload for kind, payload in drop_expression),
        results,
    )
    s.close()


def test_sequence_rename_lifecycle_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query_blocks(
        s,
        "CREATE SCHEMA wire_sequence_rename_schema; "
        "CREATE SEQUENCE wire_sequence_rename_source START WITH 10 INCREMENT BY 2; "
        "CREATE TABLE wire_sequence_rename_default (id bigint DEFAULT nextval('wire_sequence_rename_source')); "
        "CREATE VIEW wire_sequence_rename_view AS WITH value AS MATERIALIZED (SELECT nextval('wire_sequence_rename_source') AS id) SELECT id FROM value; "
        "COMMENT ON SEQUENCE wire_sequence_rename_source IS 'wire renamed sequence'; "
        "SELECT nextval('wire_sequence_rename_source'); "
        "ALTER SEQUENCE wire_sequence_rename_source RENAME TO wire_sequence_rename_target; "
        "SELECT nextval('wire_sequence_rename_target'); "
        "INSERT INTO wire_sequence_rename_default DEFAULT VALUES RETURNING id; "
        "SELECT id FROM wire_sequence_rename_view; "
        "SELECT nextval('wire_sequence_rename_target')",
    ) + simple_query(
        s,
        "BEGIN; "
        "ALTER SEQUENCE wire_sequence_rename_target RENAME TO wire_sequence_rename_rollback; "
        "SELECT nextval('wire_sequence_rename_rollback'); "
        "ROLLBACK; "
        "SELECT nextval('wire_sequence_rename_target'); "
        "BEGIN; "
        "ALTER SEQUENCE wire_sequence_rename_target RESTART WITH 100; "
        "SELECT nextval('wire_sequence_rename_target'); "
        "ROLLBACK; "
        "SELECT nextval('wire_sequence_rename_target'); "
        "ALTER SEQUENCE wire_sequence_rename_target SET SCHEMA wire_sequence_rename_schema; "
        "ALTER SEQUENCE wire_sequence_rename_schema.wire_sequence_rename_target "
        "RENAME TO wire_sequence_rename_durable; "
        "SELECT nextval('wire_sequence_rename_schema.wire_sequence_rename_durable'); "
        "INSERT INTO wire_sequence_rename_default DEFAULT VALUES RETURNING id; "
        "SELECT obj_description('wire_sequence_rename_schema.wire_sequence_rename_durable'::regclass); "
        "DROP VIEW wire_sequence_rename_view; "
        "DROP TABLE wire_sequence_rename_default; "
        "DROP SEQUENCE wire_sequence_rename_schema.wire_sequence_rename_durable; "
        "DROP SCHEMA wire_sequence_rename_schema",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "sequence rename: raw wire preserves identity, rollback gaps, and comments",
        not any(kind == b"E" for kind, _ in result)
        and rows == [["10"], ["12"], ["14"], ["16"], ["18"], ["20"], ["22"], ["100"], ["24"], ["26"], ["28"], ["wire renamed sequence"]],
        result,
    )
    s.close()


def test_schema_rename_lifecycle_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query_blocks(
        s,
        "CREATE SCHEMA wire_schema_rename_source; "
        "CREATE TYPE wire_schema_rename_source.mood AS ENUM ('calm', 'storm'); "
        "CREATE SEQUENCE wire_schema_rename_source.ticket; "
        "CREATE TABLE wire_schema_rename_source.items ("
        "id bigint DEFAULT nextval('wire_schema_rename_source.ticket'), "
        "state wire_schema_rename_source.mood); "
        "CREATE VIEW wire_schema_rename_source.item_view AS "
        "SELECT id, state FROM wire_schema_rename_source.items; "
        "COMMENT ON SEQUENCE wire_schema_rename_source.ticket IS 'wire schema sequence'; "
        "ALTER SCHEMA wire_schema_rename_source RENAME TO wire_schema_rename_target; "
        "ALTER SCHEMA wire_schema_rename_target OWNER TO postgres; "
        "INSERT INTO wire_schema_rename_target.items(state) VALUES ('calm') RETURNING id; "
        "SELECT id, state FROM wire_schema_rename_target.item_view; "
        "SELECT 'storm'::wire_schema_rename_target.mood; "
        "SELECT obj_description('wire_schema_rename_target.ticket'::regclass)",
    ) + simple_query(
        s,
        "BEGIN; "
        "ALTER SCHEMA wire_schema_rename_target RENAME TO wire_schema_rename_rollback; "
        "INSERT INTO wire_schema_rename_rollback.items(state) VALUES ('storm'); "
        "ROLLBACK; "
        "INSERT INTO wire_schema_rename_target.items(state) VALUES ('storm') RETURNING id; "
        "DROP SCHEMA wire_schema_rename_target CASCADE",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "schema rename: raw wire preserves dependent catalog identities and rollback",
        not any(kind == b"E" for kind, _ in result)
        and rows == [["1"], ["1", "calm"], ["storm"], ["wire schema sequence"], ["3"]],
        result,
    )
    s.close()


def test_materialized_view_metadata_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query_blocks(
        s,
        "CREATE TABLE wire_matview_metadata_source (value integer); "
        "INSERT INTO wire_matview_metadata_source VALUES (7), (9); "
        "CREATE MATERIALIZED VIEW wire_matview_metadata (raw_value) "
        "USING heap WITH (fillfactor = 75) "
        "AS SELECT value FROM wire_matview_metadata_source; "
        "ALTER MATERIALIZED VIEW wire_matview_metadata "
        "ALTER COLUMN raw_value SET STATISTICS 61, SET (fillfactor = 80); "
        "ALTER MATERIALIZED VIEW wire_matview_metadata "
        "RENAME COLUMN raw_value TO measured; "
        "SELECT measured FROM wire_matview_metadata ORDER BY measured; "
        "SELECT attname, attstattarget FROM pg_attribute "
        "WHERE attrelid = 'wire_matview_metadata'::regclass AND attnum > 0; "
        "SELECT reloptions::text FROM pg_class "
        "WHERE oid = 'wire_matview_metadata'::regclass",
    ) + simple_query(
        s,
        "BEGIN; ALTER MATERIALIZED VIEW wire_matview_metadata "
        "SET (fillfactor = 90); ROLLBACK; "
        "SELECT reloptions::text FROM pg_class "
        "WHERE oid = 'wire_matview_metadata'::regclass; "
        "DROP MATERIALIZED VIEW wire_matview_metadata; "
        "DROP TABLE wire_matview_metadata_source",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "materialized view: raw wire retains typed metadata and rollback",
        not any(kind == b"E" for kind, _ in result)
        and rows == [["7"], ["9"], ["measured", "61"], ["{fillfactor=80}"], ["{fillfactor=80}"]],
        result,
    )
    s.close()


def test_view_output_columns_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query(
        s,
        "CREATE TABLE wire_view_output_source (value integer); "
        "INSERT INTO wire_view_output_source VALUES (7); "
        "CREATE VIEW wire_view_output (published_value) AS "
        "SELECT value FROM wire_view_output_source; "
        "INSERT INTO wire_view_output (published_value) VALUES (8); "
        "ALTER VIEW wire_view_output RENAME COLUMN published_value TO current_value; "
        "SELECT current_value FROM wire_view_output ORDER BY current_value; "
        "SELECT attname FROM pg_attribute "
        "WHERE attrelid = 'wire_view_output'::regclass AND attnum = 1; "
        "DROP VIEW wire_view_output; DROP TABLE wire_view_output_source",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "view output columns: raw wire retains declared names through DML and rename",
        not any(kind == b"E" for kind, _ in result)
        and rows == [["7"], ["8"], ["current_value"]],
        result,
    )
    s.close()


def test_catalog_backed_view_metadata_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    result = simple_query(
        s,
        "CREATE TABLE wire_schema_source (value integer); "
        "CREATE VIEW wire_schema_attributes AS SELECT attname, atttypid "
        "FROM pg_attribute WHERE attrelid = 'wire_schema_source'::regclass AND attnum > 0; "
        "CREATE VIEW wire_schema_columns AS SELECT column_name FROM information_schema.columns "
        "WHERE table_name = 'wire_schema_source'; "
        "SELECT attname, atttypid FROM wire_schema_attributes; "
        "SELECT column_name FROM wire_schema_columns; "
        "SELECT attname FROM pg_attribute WHERE attrelid = 'wire_schema_attributes'::regclass "
        "AND attnum > 0 ORDER BY attnum; "
        "DROP VIEW wire_schema_columns; DROP VIEW wire_schema_attributes; "
        "DROP TABLE wire_schema_source",
    )
    rows = [text_row_fields(payload) for kind, payload in result if kind == b"D"]
    check(
        "catalog-backed views: schema resolution does not construct or recursively describe rows",
        not any(kind == b"E" for kind, _ in result)
        and rows == [["value", "23"], ["value"], ["attname"], ["atttypid"]],
        result,
    )
    s.close()


def test_catalog_object_addresses_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    setup = simple_query(
        s,
        "CREATE SCHEMA wire_object_api; "
        "CREATE TABLE wire_object_api.items(id serial, value text)",
    )
    identify = simple_query(
        s,
        "SELECT (pg_identify_object('pg_class'::regclass, c.oid, 2)).* "
        "FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace "
        "WHERE n.nspname = 'wire_object_api' AND c.relname = 'items'",
    )
    identify_description = next(
        (payload for kind, payload in identify if kind == b"T"), None
    )
    reverse = simple_query(
        s,
        "SELECT (pg_get_object_address('table column', "
        "ARRAY['wire_object_api','items','value'], ARRAY[]::text[])).classid, "
        "(pg_get_object_address('table column', "
        "ARRAY['wire_object_api','items','value'], ARRAY[]::text[])).objsubid, "
        "pg_get_serial_sequence('wire_object_api.items', 'id')",
    )
    reverse_description = next(
        (payload for kind, payload in reverse if kind == b"T"), None
    )
    cleanup = simple_query(s, "DROP SCHEMA wire_object_api CASCADE")
    check(
        "catalog object addresses: raw wire exposes stable record metadata and round trips",
        not any(kind == b"E" for messages in (setup, identify, reverse, cleanup) for kind, _ in messages)
        and identify_description is not None
        and row_description_type_oids(identify_description) == [25, 25, 25, 25]
        and [text_row_fields(payload) for kind, payload in identify if kind == b"D"]
        == [["table column", "wire_object_api", "items", "wire_object_api.items.value"]]
        and reverse_description is not None
        and row_description_type_oids(reverse_description) == [26, 23, 25]
        and [text_row_fields(payload) for kind, payload in reverse if kind == b"D"]
        == [["1259", "2", "wire_object_api.items_id_seq"]],
        identify + reverse,
    )
    s.close()


def test_advisory_locks_over_raw_wire():
    s = connect()
    s.sendall(startup_payload(0))
    drain_startup(s)
    key = (1 << 40) + 73
    parse = frontend_message(
        b"P",
        b"\x00SELECT pg_backend_pid(), pg_try_advisory_lock($1), "
        b"pg_blocking_pids(pg_backend_pid())\x00" + struct.pack("!hi", 1, 20),
    )
    bind = frontend_message(
        b"B",
        b"\x00\x00"
        + struct.pack("!hhh", 1, 1, 1)
        + struct.pack("!i", 8)
        + struct.pack("!q", key)
        + struct.pack("!h", 0),
    )
    s.sendall(
        parse
        + bind
        + frontend_message(b"D", b"P\x00")
        + frontend_message(b"E", b"\x00\x00\x00\x00\x00")
        + frontend_message(b"S")
    )
    acquired = []
    while True:
        item = read_message(s)
        acquired.append(item)
        if item[0] == b"Z":
            break
    description = next((payload for kind, payload in acquired if kind == b"T"), None)
    values = text_row_fields(next(payload for kind, payload in acquired if kind == b"D"))
    held = simple_query(
        s,
        "SELECT classid,objid,objsubid,mode,granted,pid=pg_backend_pid() "
        "FROM pg_locks WHERE locktype='advisory'",
    )
    released = simple_query(s, f"SELECT pg_advisory_unlock({key})")
    check(
        "advisory locks: raw binary Bind, Describe, catalogs, and release agree",
        not any(kind == b"E" for messages in (acquired, held, released) for kind, _ in messages)
        and description is not None
        and row_description_type_oids(description) == [23, 16, 1007]
        and int(values[0]) > 0
        and values[1:] == ["t", "{}"]
        and text_row_fields(next(payload for kind, payload in held if kind == b"D"))
        == ["256", "73", "1", "ExclusiveLock", "t", "t"]
        and first_text_row(released) == "t",
        acquired + held + released,
    )
    s.close()


def main():
    tests = [v for k, v in sorted(globals().items()) if k.startswith("test_")]
    selected = os.environ.get("POS3QL_WIRE_PROBE")
    if selected:
        requested = frozenset(selected.split(","))
        tests = [test for test in tests if test.__name__ in requested]
        unknown = requested - {test.__name__ for test in tests}
        if unknown:
            raise SystemExit(f"unknown wire probe(s): {', '.join(sorted(unknown))}")
    for t in tests:
        print(t.__name__, flush=True)
        try:
            t()
        except Exception as error:
            traceback.print_exc()
            check(f"{t.__name__} raised {type(error).__name__}", False, str(error))
            if isinstance(error, TimeoutError):
                capture_stalled_server()
                print("stopping at the first transport timeout; inspect the server diagnostics", flush=True)
                break
    if failures:
        print(f"\n{len(failures)} wire probe(s) FAILED: {failures}")
        sys.exit(1)
    print("\nall wire probes passed")


if __name__ == "__main__":
    main()
