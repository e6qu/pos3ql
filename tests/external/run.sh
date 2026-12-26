#!/usr/bin/env bash
# External conformance suite for pos3ql.
#
# Everything here tests from the OUTSIDE: the newest psql client (18.x)
# over the real wire, raw-socket protocol probes, and the psycopg driver.
#
# Requirements: psql 18+ (brew install libpq), python3, cargo.
# Usage: tests/external/run.sh [--keep]

set -u
cd "$(dirname "$0")/../.." || exit
ROOT=$(pwd)
EXT=tests/external
KEEP=${1:-}
VENV=${POS3QL_VENV:-$ROOT/target/external-venv}

ensure_psycopg_venv() {
  python3 "$EXT/python_env.py" "$VENV"
}

PSQL=${POS3QL_PSQL:-/opt/homebrew/opt/libpq/bin/psql}

. "$EXT/liveness.sh"

select_port() { # explicit value, first automatic value, last automatic value
  claim_test_port "$1" "$2" "$3"
}

trap release_test_ports EXIT
S3_TEST_PORT=$(select_port "${POS3QL_S3_TEST_PORT:-}" 19311 19331) || exit 1
S3_TEST_BUCKET=pos3ql-external
S3_TEST_REGION=test-region
S3_TEST_ACCESS_KEY=pos3ql-test-access
S3_TEST_SECRET_KEY=pos3ql-test-secret
PG_PORT=$(select_port "${POS3QL_PG_PORT:-}" 15433 15463) || exit 1
OPERATIONS_PORT=$(select_port "${POS3QL_OPERATIONS_PORT:-}" 19340 19360) || exit 1
TORTURE_PG_PORT=$(select_port "${POS3QL_TORTURE_PG_PORT:-}" 15470 15490) || exit 1
# An externally managed publisher is an explicit fixture. When configured, its
# listener must already exist; otherwise this harness starts a local publisher.
if [[ -n "${POS3QL_SUBSCRIPTION_EXTERNAL_PUBLISHER_PORT:-}" ]]; then
  SUB_PG_PORT=$POS3QL_SUBSCRIPTION_EXTERNAL_PUBLISHER_PORT
  if ! nc -z 127.0.0.1 "$SUB_PG_PORT" >/dev/null 2>&1; then
    printf 'FAIL: external subscription publisher port %s is not listening\n' "$SUB_PG_PORT" >&2
    exit 1
  fi
else
SUB_PG_PORT=$(select_port "${POS3QL_SUBSCRIPTION_PG_PORT:-}" 15496 15516) || exit 1
fi
SUB_POS3QL_PORT=$(select_port "${POS3QL_SUBSCRIPTION_POS3QL_PORT:-}" 15542 15562) || exit 1
if [[ -n "${POS3QL_EXTERNAL_SUBSCRIBER_PORT:-}" ]]; then
  SUBSCRIBER_PG_PORT=$POS3QL_EXTERNAL_SUBSCRIBER_PORT
  if ! nc -z 127.0.0.1 "$SUBSCRIBER_PG_PORT" >/dev/null 2>&1; then
    printf 'FAIL: external subscriber port %s is not listening\n' "$SUBSCRIBER_PG_PORT" >&2
    exit 1
  fi
else
  SUBSCRIBER_PG_PORT=$(select_port "${POS3QL_SUBSCRIBER_PG_PORT:-}" 15564 15584) || exit 1
fi
STLS_PORT=$(select_port "${POS3QL_TLS_PORT:-}" 15520 15540) || exit 1

WORK=$(mktemp -d /tmp/pos3ql-external.XXXXXX)
PASS=0
FAIL=0
SERVER_CREDENTIALS_FILE="$WORK/object-store-credentials"
POS3QL_CREDENTIALS_FILE="$WORK/pos3ql-credentials"
WRITER_PROBE_GATE_FILE="$WORK/writer-probe.gate"

write_credentials() { # <path> <access key> <secret key> [session token]
  local path=$1 access=$2 secret=$3 token=${4:-}
  local temporary="${path}.tmp"
  umask 077
  {
    printf 'access_key = %s\n' "$access"
    printf 'secret_key = %s\n' "$secret"
    [[ -n "$token" ]] && printf 'session_token = %s\n' "$token"
  } > "$temporary"
  chmod 600 "$temporary"
  mv "$temporary" "$path"
}

write_credentials "$SERVER_CREDENTIALS_FILE" "$S3_TEST_ACCESS_KEY" "$S3_TEST_SECRET_KEY"
write_credentials "$POS3QL_CREDENTIALS_FILE" "$S3_TEST_ACCESS_KEY" "$S3_TEST_SECRET_KEY"

# The suite is sharded on CI so no job runs past its time budget:
# POS3QL_RUN_GROUPS selects a comma-separated subset of the step groups
# below, and unset (or "all") runs everything. The groups are independent —
# each talks to its own tables, server or bucket prefix — so any subset is
# a complete run of what it selects.
#   proto      psql golden files, protocol versions, raw wire probes,
#              the psycopg driver suite and the \copy round trip
#   streams    stalled result clients in object-store mode
#   dur        durability cycles on the main server: kill -9 recovery,
#              durable WAL rebuild, commit-durable-on-bucket, cold start
#   overlay    row-map pressure: 5000 rows through a 1024-entry map, plus
#              value-indexed uniqueness enforcement across the spill boundary
#   ingest     beyond-memtable ingest, paced compaction, cold starts
#   workers    sql_workers reloads between 1 and max_sql_workers under
#              mixed client load, then crash during reload and cold recovery
#              (POS3QL_WORKERS_SECONDS sizes the reload phase; for this group
#              alone POS3QL_WORKERS_TRANSACTION_MODE selects mvcc or locking)
#   torture    randomized crash torture against real PostgreSQL
#              (POS3QL_TORTURE_ROUNDS / POS3QL_TORTURE_SEED size one run,
#              so CI can split the depth across seeds)
#   tls        the durability cycle over HTTPS
#   subscription a real PostgreSQL logical publisher, transactional apply,
#              acknowledgement, and subscriber crash recovery
#   diff       the plain differential suite against PostgreSQL
#   spilldiff  the forced-spill differential suite against PostgreSQL
SELECTED_GROUPS=${POS3QL_RUN_GROUPS:-all}
want() { [[ "$SELECTED_GROUPS" == all || ",$SELECTED_GROUPS," == *",$1,"* ]]; }

# Every step reports its wall-clock cost so a slow CI shard names its
# culprit instead of being a 15-minute mystery.
STEP_TITLE=""
STEP_STARTED=0
step_close() {
  [[ -n "$STEP_TITLE" ]] && printf 'step time: %.1fs  (%s)\n' $((SECONDS - STEP_STARTED)) "$STEP_TITLE"
}
step() { step_close; STEP_TITLE=$1; STEP_STARTED=$SECONDS; printf '\n=== %s ===\n' "$1"; }
ok()   { PASS=$((PASS+1)); printf 'PASS: %s\n' "$1"; }
bad()  { FAIL=$((FAIL+1)); printf 'FAIL: %s\n' "$1"; }

# Start a pos3ql server and wait for it to answer. A listener already on the
# port is never ours — a server leaked by an earlier interrupted run would
# silently serve the whole suite while the fresh binary exits on its bind
# failure (under coverage that reads as the external layer contributing no
# profile). Refuse instead. And the probe succeeding only proves *a*
# server answered, so the started process must still be alive afterwards.
START_PID=0

start_pos3ql() { # <config> <log> <port>
  local conf=$1 log=$2 port=$3
  if nc -z 127.0.0.1 "$port" 2>/dev/null; then
    bad "port $port is already in use (stale pos3ql from an earlier run?) — kill it first"
    exit 1
  fi
  "$POS3QL_BIN" --config "$conf" >> "$log" 2>&1 &
  START_PID=$!
  for _ in {1..50}; do
    "$PSQL" -h 127.0.0.1 -p "$port" -U postgres -X -q -c "SELECT 1" >/dev/null 2>&1 && break
    sleep 0.1
  done
  if ! server_alive "$START_PID"; then
    bad "pos3ql under test exited at startup (see $log)"
    tail -10 "$log"
    exit 1
  fi
}

stop_pos3ql() { # <pid>
  local pid=$1
  kill "$pid" 2>/dev/null
  for _ in {1..50}; do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
  kill -9 "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
}

cleanup() {
  # Stop the base-port server gracefully and wait for it to exit before
  # returning. Under coverage the server flushes its profile on a clean
  # shutdown (a SIGKILL never would), and the caller reads target/ the moment
  # this script exits — so a fire-and-forget SIGTERM races the flush. Give it
  # up to five seconds to go, then force it.
  if [[ -n "${SERVER_PID:-}" ]]; then
    stop_pos3ql "$SERVER_PID"
  fi
  if [[ -n "${SUB_POS3QL_PID:-}" ]]; then
    stop_pos3ql "$SUB_POS3QL_PID"
  fi
  if [[ "${SUB_PG_STARTED:-false}" == true ]]; then
    "$SUB_PGBIN/pg_ctl" -D "$WORK/subscription-pgdata" stop -m immediate >/dev/null 2>&1 || true
    rm -rf "$SUB_PG_SOCK"
  fi
  if [[ -n "${PG_SUBSCRIBER_DATA:-}" && -x "${SUB_PGBIN:-}/pg_ctl" ]]; then
    "$SUB_PGBIN/pg_ctl" -D "$PG_SUBSCRIBER_DATA" stop -m immediate >/dev/null 2>&1 || true
  fi
  if [[ -n "${RECVLOGICAL_PID:-}" ]]; then
    kill "$RECVLOGICAL_PID" >/dev/null 2>&1 || true
  fi
  if [[ -n "${S3_TEST_PID:-}" ]]; then
    kill "$S3_TEST_PID" 2>/dev/null
    wait "$S3_TEST_PID" 2>/dev/null || true
  fi
  release_test_ports
  if [[ -n "${POS3QL_TEST_ARTIFACTS:-}" ]]; then
    mkdir -p "$POS3QL_TEST_ARTIFACTS"
    for artifact in server.log object-store.log object-audit.jsonl torture.out workers.out; do
      if [[ -f "$WORK/$artifact" ]]; then
        cp "$WORK/$artifact" "$POS3QL_TEST_ARTIFACTS/"
      fi
    done
    if [[ -d "$WORK/object-store" ]]; then
      cp -R "$WORK/object-store" "$POS3QL_TEST_ARTIFACTS/"
    fi
  fi
  if [[ "$KEEP" == "--keep" ]]; then
    printf 'work dir kept: %s\n' "$WORK"
  else
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT

step "toolchain versions"
"$PSQL" --version || { bad "psql missing"; exit 1; }

# POS3QL_BIN names the server to test (coverage passes its instrumented
# build); without it the suite builds and tests the release binary.
if [[ -n ${POS3QL_BIN:-} ]]; then
  step "use the supplied pos3ql binary"
  [[ -x $POS3QL_BIN ]] || { bad "POS3QL_BIN is not executable: $POS3QL_BIN"; exit 1; }
  ok "binary $POS3QL_BIN"
else
  step "build pos3ql (release)"
  cargo build --release -q || { bad "build"; exit 1; }
  ok "build"
  POS3QL_BIN=./target/release/pos3ql
fi

step "start S3-compatible test server"
python3 "$EXT/s3_test_server.py" --root "$WORK/object-store" --port "$S3_TEST_PORT" \
  --bucket "$S3_TEST_BUCKET" --region "$S3_TEST_REGION" \
  --access-key "$S3_TEST_ACCESS_KEY" --secret-key "$S3_TEST_SECRET_KEY" \
  --credentials-file "$SERVER_CREDENTIALS_FILE" --page-size 7 \
  --writer-probe-gate-file "$WRITER_PROBE_GATE_FILE" \
  --audit-file "$WORK/object-audit.jsonl" \
  --latency-ms "${POS3QL_TEST_S3_LATENCY_MS:-0}" \
  > "$WORK/object-store.log" 2>&1 &
S3_TEST_PID=$!
for _ in {1..50}; do
  if ! server_alive "$S3_TEST_PID"; then
    bad "S3-compatible fixture exited at startup (see $WORK/object-store.log)"
    tail -10 "$WORK/object-store.log"
    exit 1
  fi
  if nc -z 127.0.0.1 "$S3_TEST_PORT"; then
    break
  fi
  sleep 0.1
done
if ! server_alive "$S3_TEST_PID" || ! nc -z 127.0.0.1 "$S3_TEST_PORT"; then
  bad "S3-compatible fixture did not become ready"
  exit 1
fi
ok "S3-compatible test server (pid $S3_TEST_PID)"

write_main_config() { # <object prefix> [data directory name] [transaction mode]
  local object_prefix=$1
  local data_name=${2:-data}
  local transaction_mode=${3:-mvcc}
  local catalog_history=16MiB row_history=65536
  case "$transaction_mode" in
    mvcc) ;;
    locking) catalog_history=0; row_history=0 ;;
    *) bad "unknown transaction mode $transaction_mode"; exit 1 ;;
  esac
  cat > "$WORK/server.conf" <<EOF
transaction_mode = ${transaction_mode}
catalog_history_bytes = ${catalog_history}
row_history_slots = ${row_history}
listen_addr = 127.0.0.1:${PG_PORT}
operations_listen_addr = 127.0.0.1:${OPERATIONS_PORT}
operations_max_connections = 4
data_dir = ${WORK}/${data_name}
max_connections = 8
query_workspace_slots = 4
# Statement steps run on several SQL workers in every group; the workers
# group reloads sql_workers between 1 and max_sql_workers.
max_sql_workers = 4
sql_workers = 2
memtable_bytes = 16MiB
wal_bytes = 16MiB
object_store = on
object_store_endpoint = 127.0.0.1:${S3_TEST_PORT}
object_store_bucket = ${S3_TEST_BUCKET}
object_store_prefix = ${object_prefix}
object_store_region = ${S3_TEST_REGION}
object_store_credentials_file = ${POS3QL_CREDENTIALS_FILE}
wal_upload = on
wal_upload_sync = on
sql_arena_bytes = 32MiB
wal_buffer_bytes = 4MiB
max_tables = 64
max_indexes = 64
max_extended_statistics = 512
max_views = 64
max_materialized_views = 64
max_routines = 64
max_cursors = 24
max_casts = 64
max_operators = 64
max_operator_families = 64
max_operator_classes = 64
max_triggers = 64
max_publications = 64
# The spill-ingest scenario writes 24,000 rows; this is the fixed per-table
# capacity, not a cache bound, so it must cover the declared workload.
row_overlay_slots = 32768
row_work_bytes = 8MiB
row_work_leases = 128
execution_control_bytes = 256KiB
execution_control_leases = 256
definition_image_slots = 256
table_metadata_bytes = 64MiB
table_metadata_leases = 8192
statistics_bytes = 1MiB
statistics_leases = 1024
result_spool_bytes = 16MiB
result_spool_leases = 64
plan_build_bytes = 16MiB
plan_build_leases = 64
result_stream_bytes = 256KiB
result_stream_slots = 2
index_statistics_slots = 4096
trigger_event_spill_bytes = 64MiB
error_text_bytes = 1MiB
error_text_leases = 64
max_value_indexes = 64
max_prepared_transactions = 8
max_subscriptions = 2
subscription_relation_capacity = 16
subscription_arena_bytes = 256KiB
# A full scan of spilled rows stages them in the statement work arena (the
# streaming read path is a later stage); size it for the spilled dataset.
work_arena_bytes = 192MiB
# Smaller than one committed WAL batch can be (wal_buffer is 4MiB): the
# object-WAL recovery below proves segments larger than the response buffer
# stream back in ranged windows.
object_store_response_bytes = 256KiB
EOF
}

step "write config and start pos3ql"
main_transaction_mode=mvcc
if [[ "$SELECTED_GROUPS" == workers ]]; then
  main_transaction_mode=${POS3QL_WORKERS_TRANSACTION_MODE:-mvcc}
fi
write_main_config "run-$$/" data "$main_transaction_mode"
start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
SERVER_PID=$START_PID
ok "server up (pid $SERVER_PID)"

step "operational health, readiness, metrics and capacity"
if POS3QL_PORT=$PG_PORT POS3QL_OPERATIONS_PORT=$OPERATIONS_PORT \
    POS3QL_EXPECTED_QUERY_WORKSPACES=4 \
    POS3QL_WRITER_PROBE_GATE_FILE="$WRITER_PROBE_GATE_FILE" \
    python3 "$EXT/operations_probe.py" \
    > "$WORK/operations.out" 2>&1; then
  ok "operational HTTP endpoints"
else
  bad "operational HTTP endpoints"
  cat "$WORK/operations.out"
fi

step "atomic object-store credential rotation"
rotation_metrics=$(curl --fail --silent "http://127.0.0.1:${OPERATIONS_PORT}/metrics")
rotation_successes=$(awk '$1 == "pos3ql_object_store_credential_reload_successes_total" { print $2 }' <<< "$rotation_metrics")
rotation_failures=$(awk '$1 == "pos3ql_object_store_credential_reload_failures_total" { print $2 }' <<< "$rotation_metrics")
[[ "$rotation_successes" =~ ^[0-9]+$ && "$rotation_failures" =~ ^[0-9]+$ ]] || {
  bad "credential rotation counters are missing or invalid"
  exit 1
}
ROTATED_ACCESS=pos3ql-rotated-access
ROTATED_SECRET=pos3ql-rotated-secret
write_credentials "$POS3QL_CREDENTIALS_FILE" "$ROTATED_ACCESS" "$ROTATED_SECRET"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -c "SELECT pg_reload_conf()" >/dev/null
for _ in {1..50}; do
  [[ $(curl --silent --output /dev/null --write-out '%{http_code}' \
      "http://127.0.0.1:${OPERATIONS_PORT}/readyz") == 503 ]] && break
  sleep 0.05
done
failed_metrics=$(curl --fail --silent "http://127.0.0.1:${OPERATIONS_PORT}/metrics")
if [[ $'\n'"$failed_metrics"$'\n' == *$'\n'"pos3ql_object_store_credential_reload_failures_total $((rotation_failures + 1))"$'\n'* ]]; then
  ok "invalid candidate retained old credentials and made readiness explicit"
else
  bad "credential candidate failure was not observable"
fi

write_credentials "$SERVER_CREDENTIALS_FILE" "$ROTATED_ACCESS" "$ROTATED_SECRET"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -c "SELECT pg_reload_conf()" >/dev/null
for _ in {1..50}; do
  [[ $(curl --silent --output /dev/null --write-out '%{http_code}' \
      "http://127.0.0.1:${OPERATIONS_PORT}/readyz") == 200 ]] && break
  sleep 0.05
done
rotated_metrics=$(curl --fail --silent "http://127.0.0.1:${OPERATIONS_PORT}/metrics")
if [[ $'\n'"$rotated_metrics"$'\n' == *$'\n'"pos3ql_object_store_credential_reload_successes_total $((rotation_successes + 1))"$'\n'* ]] \
  && "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
       -c "CREATE TABLE credential_rotation (id int); INSERT INTO credential_rotation VALUES (1); CHECKPOINT"; then
  ok "new credentials validated, installed and used for durable work"
else
  bad "credential rotation did not complete"
fi

# Restore the fixture identity used by the rest of this broad external suite.
write_credentials "$SERVER_CREDENTIALS_FILE" "$S3_TEST_ACCESS_KEY" "$S3_TEST_SECRET_KEY"
write_credentials "$POS3QL_CREDENTIALS_FILE" "$S3_TEST_ACCESS_KEY" "$S3_TEST_SECRET_KEY"
kill -HUP "$SERVER_PID"
for _ in {1..50}; do
  restored_metrics=$(curl --fail --silent \
    "http://127.0.0.1:${OPERATIONS_PORT}/metrics")
  [[ $'\n'"$restored_metrics"$'\n' == *$'\n'"pos3ql_object_store_credential_reload_successes_total $((rotation_successes + 2))"$'\n'* ]] \
    && break
  sleep 0.05
done
if [[ $'\n'"$restored_metrics"$'\n' == *$'\n'"pos3ql_object_store_credential_reload_successes_total $((rotation_successes + 2))"$'\n'* ]]; then
  ok "SIGHUP reloaded the restored credentials"
else
  bad "SIGHUP credential reload was not observable"
fi

restart_main_server() { # <fixture name>
  local fixture=$1
  stop_pos3ql "$SERVER_PID"
  SERVER_PID=""
  write_main_config "run-$$-${fixture}/" "data-${fixture}"
  start_pos3ql "$WORK/server.conf" "$WORK/server-${fixture}.log" "$PG_PORT"
  SERVER_PID=$START_PID
}

psql_run() { # <name>
  local name=$1
  # psql writes echoed SQL and result rows to stdout but errors to stderr.
  # Their ordering after `2>&1` is scheduler-dependent, so compare each
  # stream against the corresponding portion of the established golden file.
  local expected_out="$WORK/$name.expected.out" expected_err="$WORK/$name.expected.err"
  # An error's cursor position follows it as psql's `LINE n:` and caret
  # lines, and its detail, hint, context and object-name lines are
  # diagnostics too.
  awk -v out="$expected_out" -v err="$expected_err" \
    '/^psql:/ { cursor = 1; print > err; next }
     cursor && (/^LINE [0-9]+: / || /^ *\^$/ || /^(DETAIL|HINT|QUERY|CONTEXT|SCHEMA NAME|TABLE NAME|COLUMN NAME|DATATYPE NAME|CONSTRAINT NAME):  /) { print > err; next }
     { cursor = 0; print > out }' \
    "$EXT/expected/$name.out"
  "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -a -q -P pager=off \
    -f "$EXT/sql/$name.sql" > "$WORK/$name.out" 2> "$WORK/$name.err"
  if diff -u "$expected_out" "$WORK/$name.out" > "$WORK/$name.diff" \
    && diff -u "$expected_err" "$WORK/$name.err" >> "$WORK/$name.diff"; then
    ok "psql golden: $name"
  else
    bad "psql golden: $name (see $WORK/$name.diff)"
    head -40 "$WORK/$name.diff"
  fi
}

if want proto; then

step "psql golden tests (SQL dialect over the wire)"
psql_run basic
psql_run errors
psql_run extended

step "protocol 3.0 and 3.2 with the newest psql"
for v in 3.0 3.2; do
  out=$(PGMAXPROTOCOLVERSION=$v "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -c "SELECT 'proto $v ok'" 2>&1)
  [[ "$out" == "proto $v ok" ]] && ok "psql protocol $v" || bad "psql protocol $v: $out"
done

step "raw wire-protocol probes (SSLRequest, negotiation, framing)"
restart_main_server wire
if POS3QL_PORT=$PG_PORT POS3QL_SERVER_PID=$SERVER_PID \
    POS3QL_OPERATIONS_PORT=$OPERATIONS_PORT \
    python3 "$EXT/wire_probe.py" > "$WORK/wire.out" 2>&1; then
  ok "wire probes"
else
  bad "wire probes"
  cat "$WORK/wire.out"
  tail -120 "$WORK/server-wire.log"
fi

step "driver test (psycopg 3, extended protocol with binary parameters)"
restart_main_server psycopg
ensure_psycopg_venv || exit 1
if POS3QL_PORT=$PG_PORT "$VENV/bin/python" - <<EOF > "$WORK/driver.out" 2>&1
import os, runpy, sys
sys.argv = ["driver_test.py"]
src = open("$EXT/driver_test.py").read().replace("port=5433", "port=$PG_PORT")
exec(compile(src, "driver_test.py", "exec"))
EOF
then
  ok "psycopg driver suite"
else
  bad "psycopg driver suite"; cat "$WORK/driver.out"
  tail -120 "$WORK/server-psycopg.log"
fi

step "COPY: client-side round trip through psql \\copy"
restart_main_server copy
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -c "CREATE TABLE copy_rt (id int, v text, w text)" \
  -c "INSERT INTO copy_rt VALUES (1, E'tab\\there', 'plain'), (2, E'nl\\nhere', NULL), (3, 'back\\slash', 'x')"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -c "\\copy copy_rt TO '$WORK/copy_rt.tsv'"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -c "CREATE TABLE copy_rt2 (id int, v text, w text)" \
  -c "\\copy copy_rt2 FROM '$WORK/copy_rt.tsv'"
out=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A \
  -c "SELECT count(*) FROM copy_rt2 t2 JOIN copy_rt t ON t.id = t2.id AND t.v = t2.v AND t.w IS NOT DISTINCT FROM t2.w" 2>&1)
[[ "$out" == "3" ]] && ok "psql \\copy round trip (escapes and NULLs intact)" \
  || bad "copy round trip: '$out'"

fi # proto

if want streams; then

step "stalled result clients do not stall other sessions (object-store mode)"
restart_main_server result-streams
ensure_psycopg_venv || exit 1
if "$VENV/bin/python" "$EXT/result_streams.py" --host 127.0.0.1 --p3 "$PG_PORT" \
    --storage-mode object-store --operations "127.0.0.1:${OPERATIONS_PORT}" \
    > "$WORK/result_streams.out" 2>&1; then
  ok "stalled result clients"
else
  bad "stalled result clients"
  cat "$WORK/result_streams.out"
  tail -120 "$WORK/server-result-streams.log"
fi

fi # streams

if want dur; then

if want proto || want streams; then
  step "isolate durability fixtures"
  stop_pos3ql "$SERVER_PID"
  rm -rf "$WORK/data"
  write_main_config "dur-$$/"
  start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
  SERVER_PID=$START_PID
fi

step "durability: kill -9, restart, data intact"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -v ON_ERROR_STOP=1 \
  -c "CREATE TABLE crashy (id int, v text)" \
  -c "INSERT INTO crashy VALUES (1,'pre-crash'),(2,'also here')" \
  -c "CREATE TABLE crashy_types (a int[], b bool[], c text[], m tsmultirange, r int4range, ip inet, mac macaddr)" \
  -c "INSERT INTO crashy_types VALUES ('{1,2}','{t,f}','{x}','{[2020-01-01,2020-02-01)}','[1,5)','2001:db8::1/64','08:00:2b:01:02:03')" \
  -c "CREATE TABLE crashy_seq (id serial, v int)" \
  -c "INSERT INTO crashy_seq(v) VALUES (1),(2),(3)" \
  -c "TRUNCATE crashy_seq" \
  -c "CREATE SCHEMA crashy_ns" \
  -c "CREATE TABLE crashy_ns.t (a int)" \
  -c "INSERT INTO crashy_ns.t VALUES (7)" \
  -c "CREATE VIEW crashy_ns.v AS SELECT a FROM crashy_ns.t" \
  -c "COMMENT ON TABLE crashy IS 'crash-comment'" \
  -c "COMMENT ON COLUMN crashy.v IS 'crash-col'" \
  -c "CREATE DOMAIN crashy_pos AS int CHECK (VALUE > 0)" \
  -c "CREATE DOMAIN crashy_small AS crashy_pos DEFAULT 7 CHECK (VALUE < 100)" \
  -c "CREATE TABLE crashy_dom (n crashy_small, ns crashy_small[])" \
  -c "INSERT INTO crashy_dom VALUES (42, ARRAY[1,2]::crashy_small[])" \
  -c "CREATE TYPE crashy_mood AS ENUM ('sad','ok','happy')" \
  -c "CREATE TABLE crashy_enum (id int, m crashy_mood, ms crashy_mood[])" \
  -c "INSERT INTO crashy_enum VALUES (1,'happy',ARRAY['happy','ok']::crashy_mood[]),(2,'sad',ARRAY['sad']::crashy_mood[])" \
  -c "ALTER TYPE crashy_mood RENAME VALUE 'happy' TO 'glad'" \
  -c "ALTER TYPE crashy_mood RENAME TO crashy_feeling" \
  -c "CREATE TYPE crashy_coordinate AS (x integer, y integer)" \
  -c "CREATE DOMAIN crashy_coordinate_value AS crashy_coordinate CHECK ((VALUE).x > 0)" \
  -c "CREATE DOMAIN crashy_coordinate_child AS crashy_coordinate_value CHECK ((VALUE).y < 10)" \
  -c "CREATE TABLE crashy_composites (direct crashy_coordinate, direct_values crashy_coordinate[], marked crashy_coordinate_value, marked_values crashy_coordinate_value[], child crashy_coordinate_child, child_values crashy_coordinate_child[])" \
  -c "INSERT INTO crashy_composites VALUES (ROW(1,2)::crashy_coordinate, ARRAY[ROW(3,4)::crashy_coordinate], ROW(5,6)::crashy_coordinate_value, ARRAY[ROW(7,8)::crashy_coordinate_value], ROW(9,9)::crashy_coordinate_child, ARRAY[ROW(8,8)::crashy_coordinate_child])" \
  -c "CREATE INDEX crashy_composite_field_idx ON crashy_composites (((direct).x))" \
  -c "CREATE VIEW crashy_composite_view AS SELECT (direct).x AS observed FROM crashy_composites" \
  -c "CREATE TABLE crashy_composite_rules (value crashy_coordinate, observed integer GENERATED ALWAYS AS ((value).x) STORED, CHECK ((value).x > 0))" \
  -c "INSERT INTO crashy_composite_rules(value) VALUES (ROW(6,7)::crashy_coordinate)" \
  -c "ALTER TYPE crashy_coordinate ADD ATTRIBUTE z integer" \
  -c "ALTER TYPE crashy_coordinate RENAME ATTRIBUTE x TO east" \
  -c "CREATE SCHEMA crashy_types" \
  -c "ALTER TYPE crashy_coordinate SET SCHEMA crashy_types" \
  -c "ALTER TYPE crashy_types.crashy_coordinate RENAME TO crashy_point" \
  || { bad "crash recovery fixture setup"; exit 1; }
# WAL upload is synchronous in durable mode. The trailing query still gives
# the event loop an ordinary turn before this broader crash/restart fixture;
# local recovery below replays the on-disk journal.
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -c "SELECT 1" >/dev/null
sleep 1
kill -9 $SERVER_PID 2>/dev/null; wait $SERVER_PID 2>/dev/null
start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
SERVER_PID=$START_PID
# A column's type is stored as a one-byte code; two families once shared codes,
# so an int4[]/bool[] column came back as a multirange with its values gone.
types=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
  -c "SELECT pg_typeof(a),pg_typeof(b),pg_typeof(c),pg_typeof(m),pg_typeof(r) FROM crashy_types" 2>&1)
want="integer[]|boolean[]|text[]|tsmultirange|int4range"
# A serial column's sequence position survives the crash even with the rows
# gone: a max-based scan would restart at 1 and reuse committed ids.
seq_id=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -c "INSERT INTO crashy_seq(v) VALUES (9) RETURNING id" 2>&1 | head -1)
[[ "$seq_id" == "4" ]] && ok "serial sequence survives restart" \
  || bad "serial sequence survives restart (got: $seq_id)"
# Schemas, their tables and their views survive the crash: the journal
# replays CREATE SCHEMA and the qualified objects, and the view still
# resolves under its stored creation path.
ns=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT (SELECT count(*) FROM crashy_ns.t), (SELECT a FROM crashy_ns.v), (SELECT count(*) FROM pg_namespace WHERE nspname = 'crashy_ns')" 2>&1)
[[ "$ns" == "1|7|1" ]] && ok "schema objects survive restart" \
  || bad "schema objects after restart: '$ns'"
[[ "$types" == "$want" ]] && ok "column types survive restart" \
  || bad "column types after restart: got '$types' want '$want'"
vals=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -c "SELECT a,b,c FROM crashy_types" 2>&1)
[[ "$vals" == "{1,2}|{t,f}|{x}" ]] && ok "array values survive restart" \
  || bad "array values after restart: '$vals'"
# Network address values survive the crash (the inet/macaddr row codec).
net=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -c "SELECT ip, mac FROM crashy_types" 2>&1)
[[ "$net" == "2001:db8::1/64|08:00:2b:01:02:03" ]] && ok "network values survive restart" \
  || bad "network values after restart: '$net'"
out=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -c "SELECT count(*) FROM crashy" 2>&1)
[[ "$out" == "2" ]] && ok "kill -9 recovery" || bad "kill -9 recovery: '$out'"
# A domain and its column identity + constraints survive the crash: the journal
# replays CREATE DOMAIN, and the domain still enforces and reports its name.
dom=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT pg_typeof(n), n, ns::text FROM crashy_dom" 2>&1)
# The domain's CHECK still enforces after replay (psql default verbosity prints
# the message, not the SQLSTATE, so match the message).
dom_bad=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -c "INSERT INTO crashy_dom(n) VALUES (-1)" 2>&1 | grep -c 'violates check constraint')
dom_array_bad=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -c "INSERT INTO crashy_dom VALUES (50, ARRAY[101]::crashy_small[])" 2>&1 | grep -c 'violates check constraint')
[[ "$dom" == "crashy_small|42|{1,2}" && "$dom_bad" -ge 1 && "$dom_array_bad" -ge 1 ]] && ok "domains survive restart" \
  || bad "domains after restart: '$dom' / '$dom_bad' / '$dom_array_bad'"
# An enum, its ordering, column identity and label enforcement survive the crash:
# the journal replays CREATE TYPE and the enum-typed column binds back to it.
enm=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT pg_typeof(m), string_agg(id::text, ',' ORDER BY m) FROM crashy_enum GROUP BY m ORDER BY m" 2>&1 | tr '\n' ';')
enm_bad=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -c "INSERT INTO crashy_enum VALUES (3,'bogus',NULL)" 2>&1 | grep -c 'invalid input value for enum')
[[ "$enm" == "crashy_feeling|2;crashy_feeling|1;" && "$enm_bad" -ge 1 ]] && ok "enums survive restart" \
  || bad "enums after restart: '$enm' / '$enm_bad'"
# A composite type and a domain over it preserve their separate identities
# through a physical attribute change and schema/name move.  The arrays prove
# that the same rewrite reaches nested row payloads, not merely column metadata.
composites=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT (direct).east,(direct).z IS NULL,(direct_values[1]).y,(marked).east,(marked_values[1]).y,(child).east,(child_values[1]).y FROM crashy_composites" 2>&1)
composite_dependents=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT (SELECT observed FROM crashy_composite_view),(SELECT observed FROM crashy_composite_rules),(SELECT position('((direct).east)' in indexdef) > 0 FROM pg_indexes WHERE indexname = 'crashy_composite_field_idx')" 2>&1)
if composite_error=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -v ON_ERROR_STOP=1 -v VERBOSITY=verbose \
  -c "INSERT INTO crashy_composites(marked) VALUES (ROW(-1,2,NULL)::crashy_types.crashy_point)" 2>&1); then
  composite_error="invalid composite-domain value was accepted"
fi
if composite_child_error=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -v ON_ERROR_STOP=1 -v VERBOSITY=verbose \
  -c "INSERT INTO crashy_composites(child) VALUES (ROW(1,12,NULL)::crashy_coordinate_child)" 2>&1); then
  composite_child_error="invalid child-domain value was accepted"
fi
[[ "$composites" == "1|t|4|5|8|9|8" && "$composite_dependents" == "1|6|t" && "$composite_error" == *23514* && "$composite_child_error" == *23514* ]] && ok "composite dependents survive restart and type move" \
  || bad "composite dependents after restart: '$composites' / '$composite_dependents' / '$composite_error' / '$composite_child_error'"
# Object comments survive the crash: the journal replays the COMMENT records.
cmt=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT obj_description('crashy'::regclass), col_description('crashy'::regclass, 2)" 2>&1)
[[ "$cmt" == "crash-comment|crash-col" ]] && ok "comments survive restart" \
  || bad "comments after restart: '$cmt'"

step "durable WAL upload: commit, wipe disk (no checkpoint), rebuild from object WAL"
# Commit without any CHECKPOINT, then destroy the local disk: recovery must
# come entirely from WAL segments synchronously acknowledged by object storage.
if ! "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -v ON_ERROR_STOP=1 \
  -c "CREATE TABLE waltest (id int, v text)" \
  -c "INSERT INTO waltest VALUES (10,'durable-a'),(20,'durable-b'),(30,'durable-c')"; then
  bad "durable WAL fixture setup"
  exit 1
fi
# One commit whose WAL batch (~600 KiB of row images, within the statement
# arena) exceeds the 256 KiB response buffer: its uploaded segment must
# still replay, in ranged windows, after the wipe.
if ! "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -v ON_ERROR_STOP=1 \
  -c "INSERT INTO waltest SELECT 1000 + g, repeat('w', 1024) FROM generate_series(1, 600) g"; then
  bad "durable WAL ranged-replay fixture setup"
  exit 1
fi
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -c "SELECT 1" >/dev/null
sleep 1
kill -9 $SERVER_PID 2>/dev/null; wait $SERVER_PID 2>/dev/null
rm -rf "$WORK/data"
start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
SERVER_PID=$START_PID
out=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -c "SELECT (SELECT string_agg(v, ',' ORDER BY id) FROM waltest WHERE id < 1000), (SELECT count(*) FROM waltest WHERE id >= 1000)" 2>&1)
[[ "$out" == "durable-a,durable-b,durable-c|600" ]] && ok "durable WAL upload recovers through direct S3-compatible storage (segments beyond the response buffer)" || bad "durable WAL recovery: '$out'"

step "commit-durable-on-bucket by default: ack, kill -9 at once, wipe, cold start"
# A config that says nothing but `object_store = on` gets the plan-of-record
# posture: the commit batch is published before acknowledgement, so the
# kill needs no drain pause and the wiped-disk recovery needs no checkpoint.
cat > "$WORK/rpo0.conf" <<EOF
transaction_mode = mvcc
catalog_history_bytes = 16MiB
row_history_slots = 65536
row_overlay_slots = 8192
row_work_bytes = 8MiB
row_work_leases = 128
execution_control_bytes = 256KiB
execution_control_leases = 256
definition_image_slots = 256
table_metadata_bytes = 64MiB
table_metadata_leases = 8192
statistics_bytes = 1MiB
statistics_leases = 1024
result_spool_bytes = 16MiB
result_spool_leases = 64
plan_build_bytes = 16MiB
plan_build_leases = 64
result_stream_bytes = 256KiB
result_stream_slots = 2
index_statistics_slots = 4096
trigger_event_spill_bytes = 64MiB
error_text_bytes = 1MiB
error_text_leases = 64
listen_addr = 127.0.0.1:$((PG_PORT + 2))
data_dir = ${WORK}/rpo0-data
object_store = on
object_store_endpoint = 127.0.0.1:${S3_TEST_PORT}
object_store_bucket = ${S3_TEST_BUCKET}
object_store_prefix = rpo0-$$/
object_store_region = ${S3_TEST_REGION}
object_store_access_key = ${S3_TEST_ACCESS_KEY}
object_store_secret_key = ${S3_TEST_SECRET_KEY}
EOF
start_pos3ql "$WORK/rpo0.conf" "$WORK/rpo0.log" $((PG_PORT + 2))
RPO0_PID=$START_PID
"$PSQL" -h 127.0.0.1 -p $((PG_PORT + 2)) -U postgres -X -q \
  -c "CREATE TABLE rpo0 (id int, v text)" \
  -c "INSERT INTO rpo0 VALUES (1,'acked-then-killed'),(2,'still-here')"
kill -9 $RPO0_PID 2>/dev/null; wait $RPO0_PID 2>/dev/null
rm -rf "$WORK/rpo0-data"
start_pos3ql "$WORK/rpo0.conf" "$WORK/rpo0.log" $((PG_PORT + 2))
RPO0_PID=$START_PID
out=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 2)) -U postgres -X -t -A \
  -c "SELECT string_agg(v, ',' ORDER BY id) FROM rpo0" 2>&1)
kill -9 $RPO0_PID 2>/dev/null; wait $RPO0_PID 2>/dev/null
[[ "$out" == "acked-then-killed,still-here" ]] \
  && ok "commit-durable-on-bucket by default (no drain pause, no checkpoint)" \
  || bad "commit-durable-on-bucket default: '$out'"

step "cold start: checkpoint, wipe the disk, rebuild from object storage"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -c "CHECKPOINT"
kill -9 $SERVER_PID 2>/dev/null; wait $SERVER_PID 2>/dev/null
rm -rf "$WORK/data"
start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
SERVER_PID=$START_PID
out=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -c "SELECT v FROM crashy ORDER BY id LIMIT 1" 2>&1)
[[ "$out" == "pre-crash" ]] && ok "cold start from bucket" || bad "cold start from bucket: '$out'"
# Schemas and their contents rebuild from the manifest alone (wiped disk).
ns=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT (SELECT count(*) FROM crashy_ns.t), (SELECT a FROM crashy_ns.v)" 2>&1)
[[ "$ns" == "1|7" ]] && ok "schema objects survive a cold start" \
  || bad "schema objects after cold start: '$ns'"
# The manifest and replayed object batches retain evolved composite layouts,
# direct-composite arrays, and arrays whose element is a domain over the same
# moved composite type.
composites=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT (direct).east,(direct).z IS NULL,(direct_values[1]).y,(marked).east,(marked_values[1]).y,(child).east,(child_values[1]).y FROM crashy_composites" 2>&1)
composite_dependents=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT (SELECT observed FROM crashy_composite_view),(SELECT observed FROM crashy_composite_rules),(SELECT position('((direct).east)' in indexdef) > 0 FROM pg_indexes WHERE indexname = 'crashy_composite_field_idx')" 2>&1)
if composite_error=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -v ON_ERROR_STOP=1 -v VERBOSITY=verbose \
  -c "INSERT INTO crashy_composites(marked) VALUES (ROW(-1,2,NULL)::crashy_types.crashy_point)" 2>&1); then
  composite_error="invalid composite-domain value was accepted"
fi
if composite_child_error=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -q \
  -v ON_ERROR_STOP=1 -v VERBOSITY=verbose \
  -c "INSERT INTO crashy_composites(child) VALUES (ROW(1,12,NULL)::crashy_coordinate_child)" 2>&1); then
  composite_child_error="invalid child-domain value was accepted"
fi
[[ "$composites" == "1|t|4|5|8|9|8" && "$composite_dependents" == "1|6|t" && "$composite_error" == *23514* && "$composite_child_error" == *23514* ]] && ok "composite dependents survive a cold start" \
  || bad "composite dependents after cold start: '$composites' / '$composite_dependents' / '$composite_error' / '$composite_child_error'"
# Object comments rebuild from the manifest alone (the `cmt` line), wiped disk.
cmt=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT obj_description('crashy'::regclass), col_description('crashy'::regclass, 2)" 2>&1)
[[ "$cmt" == "crash-comment|crash-col" ]] && ok "comments survive a cold start" \
  || bad "comments after cold start: '$cmt'"
# Domains rebuild from the manifest `dom2` line alone (wiped disk), including
# immediate parent identity and generated array identity.
dom=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT pg_typeof(n), n, ns::text FROM crashy_dom" 2>&1)
[[ "$dom" == "crashy_small|42|{1,2}" ]] && ok "domains survive a cold start" \
  || bad "domains after cold start: '$dom'"
# Enums rebuild from the manifest `enm` line alone (wiped disk); the enum-typed
# column binds back to it and still reports and enforces its type.
enm=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' -q \
  -c "SELECT pg_typeof(m), m, ms::text FROM crashy_enum WHERE id = 1" 2>&1)
[[ "$enm" == "crashy_feeling|glad|{glad,ok}" ]] && ok "enums survive a cold start" \
  || bad "enums after cold start: '$enm'"

fi # dur

if want overlay; then

step "two tables grow beyond one shared resident row pool"
# A row_overlay_slots budget far below the dataset holds only the working
# set, and reads, counts, updates, deletes and the cold start below all
# reach entry-less rows through the spill list.
cat > "$WORK/overlay.conf" <<EOF
transaction_mode = mvcc
catalog_history_bytes = 16MiB
row_history_slots = 65536
listen_addr = 127.0.0.1:$((PG_PORT + 3))
data_dir = ${WORK}/overlay-data
memtable_bytes = 512KiB
row_overlay_slots = 1024
row_work_bytes = 8MiB
row_work_leases = 128
execution_control_bytes = 256KiB
execution_control_leases = 256
definition_image_slots = 256
table_metadata_bytes = 64MiB
table_metadata_leases = 8192
statistics_bytes = 1MiB
statistics_leases = 1024
result_spool_bytes = 16MiB
result_spool_leases = 64
plan_build_bytes = 16MiB
plan_build_leases = 64
result_stream_bytes = 256KiB
result_stream_slots = 2
index_statistics_slots = 4096
trigger_event_spill_bytes = 64MiB
error_text_bytes = 1MiB
error_text_leases = 64
object_store = on
object_store_endpoint = 127.0.0.1:${S3_TEST_PORT}
object_store_bucket = ${S3_TEST_BUCKET}
object_store_prefix = overlay-$$/
object_store_region = ${S3_TEST_REGION}
object_store_access_key = ${S3_TEST_ACCESS_KEY}
object_store_secret_key = ${S3_TEST_SECRET_KEY}
work_arena_bytes = 96MiB
EOF
start_pos3ql "$WORK/overlay.conf" "$WORK/overlay.log" $((PG_PORT + 3))
OVERLAY_PID=$START_PID
# The scale table carries a PRIMARY KEY: the value index makes a
# uniqueness probe a hash seek against the committed rows rather than a scan of
# the whole spilled SST forest, so a constrained table spills and grows past its
# overlay without the old quadratic. This exercises the overlay/spill read path
# (count, point read, update, delete, cold start) over a constrained dataset far
# larger than the map.
"$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -q \
  -c "CREATE TABLE big (id int PRIMARY KEY, v text); CREATE TABLE peer_big (id int PRIMARY KEY, v text)"
# Each table grows to 5000 rows. Both batches share the same 1024 slots;
# checkpoints release saved entries before the next 1000-row combined batch.
for batch in 0 1 2 3 4 5 6 7 8 9; do
  "$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -q \
    -c "INSERT INTO big SELECT $batch * 500 + g, 'r' || ($batch * 500 + g) FROM generate_series(0, 499) g" \
    -c "INSERT INTO peer_big SELECT $batch * 500 + g, 'peer' || ($batch * 500 + g) FROM generate_series(0, 499) g" \
    -c "CHECKPOINT"
done
"$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -q \
  -c "DELETE FROM big WHERE id % 100 = 7" \
  -c "UPDATE big SET v = 'updated' WHERE id = 4321" \
  -c "CHECKPOINT"
out=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A -F'|' \
  -c "SELECT count(*), min(v) FILTER (WHERE id = 4321) FROM peer_big" 2>&1)
[[ "$out" == "5000|peer4321" ]] && ok "second table uses the same 1024-slot global pool" \
  || bad "shared overlay peer rows: '$out'"
out=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A -F'|' \
  -c "SELECT (SELECT count(*) FROM big), (SELECT v FROM big WHERE id = 4321), (SELECT count(*) FROM big WHERE id % 100 = 7), (SELECT v FROM big WHERE id = 2500)" 2>&1)
[[ "$out" == "4950|updated|0|r2500" ]] && ok "5000 saved rows with a 1024-slot global pool" \
  || bad "overlay row count: '$out'"
out=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A -F'|' \
  -c "BEGIN" \
  -c "INSERT INTO big VALUES (5001, 'resident')" \
  -c "UPDATE big SET v = 'resident-update' WHERE id = 4321" \
  -c "SELECT count(*), min(v) FILTER (WHERE id = 4321), min(v) FILTER (WHERE id = 5001) FROM big" \
  -c "ROLLBACK" 2>&1)
[[ "$out" == *"4951|resident-update|resident"* ]] \
  && ok "aggregate scan merges resident changes with spilled rows" \
  || bad "mixed resident and spilled scan: '$out'"

# Uniqueness must hold across the spill boundary: a duplicate of a key long
# evicted from the overlay must still be caught against its spilled row, not
# silently inserted. Now that the probe is a value-index seek, this runs
# at 5000 rows — far past the 1024 map — without the old quadratic cost.
"$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -q \
  -c "CREATE TABLE uniq (id int PRIMARY KEY, v text)"
for batch in 0 1 2 3 4 5 6 7 8 9; do
  "$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -q \
    -c "INSERT INTO uniq SELECT $batch * 500 + g, 'r' || ($batch * 500 + g) FROM generate_series(0, 499) g" \
    -c "CHECKPOINT"
done
dup_spilled=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A \
  -c "INSERT INTO uniq VALUES (5, 'dup')" 2>&1 | head -1)
dup_fresh=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A \
  -c "INSERT INTO uniq VALUES (99999, 'fresh')" 2>&1 | head -1)
uniq_count=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A \
  -c "SELECT count(*) FROM uniq" 2>&1)
[[ "$dup_spilled" == *"duplicate key value"* && "$dup_fresh" == "INSERT 0 1" && "$uniq_count" == "5001" ]] \
  && ok "uniqueness enforced across the spill boundary at scale" \
  || bad "spill-boundary uniqueness: dup='$dup_spilled' fresh='$dup_fresh' count='$uniq_count'"

# Commit more rows without requesting another checkpoint. Cold recovery must
# combine saved generations with any newer committed journal records.
"$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -q \
  -c "INSERT INTO big VALUES (5002, 'tail-big'); INSERT INTO peer_big VALUES (5002, 'tail-peer')"
kill -9 $OVERLAY_PID 2>/dev/null; wait $OVERLAY_PID 2>/dev/null
rm -rf "$WORK/overlay-data"
start_pos3ql "$WORK/overlay.conf" "$WORK/overlay.log" $((PG_PORT + 3))
OVERLAY_PID=$START_PID
out=$("$PSQL" -h 127.0.0.1 -p $((PG_PORT + 3)) -U postgres -X -t -A -F'|' \
  -c "SELECT (SELECT count(*) FROM big), (SELECT v FROM big WHERE id = 4321), (SELECT count(*) FROM peer_big), (SELECT v FROM peer_big WHERE id = 5002), (SELECT v FROM big WHERE id = 5002)" 2>&1 | head -1)
kill -9 $OVERLAY_PID 2>/dev/null; wait $OVERLAY_PID 2>/dev/null
[[ "$out" == "4951|updated|5001|tail-peer|tail-big" ]] && ok "wiped-disk recovery of both tables and newer committed rows" \
  || bad "overlay cold start: '$out'"

fi # overlay

if want ingest; then

step "ingest beyond memtable_bytes: rows spill to the bucket and read back"
# The Stage D milestone: sustained inserts well past the heap's capacity,
# with checkpoints spilling committed bytes to block SSTs. Reads (point and
# aggregate) then fetch spilled rows back through the cache tiers.
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -c "CREATE TABLE spilly (id serial, pad text)"
# ~24 MiB of row bytes against a 16 MiB memtable, in modest batches so the
# auto-checkpoint between messages can drain the heap.
for i in {1..24}; do
  "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q     -c "INSERT INTO spilly(pad) SELECT repeat('x', 1024) FROM generate_series(1, 1000)"     || { bad "spill ingest batch $i"; break; }
done
spill_count=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -c "SELECT count(*) FROM spilly" 2>&1)
[[ "$spill_count" == "24000" ]] && ok "ingest 1.5x memtable_bytes (24000 rows)"   || bad "ingest beyond memtable (count: $spill_count)"
spill_point=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -c "SELECT length(pad) FROM spilly WHERE id = 12345" 2>&1)
[[ "$spill_point" == "1024" ]] && ok "point read of a spilled row"   || bad "point read of a spilled row (got: $spill_point)"
# Deltas and tombstones across a cold start: delete a slice of spilled rows,
# update one, checkpoint (a delta SST with tombstones joins the table's list),
# wipe the disk, and rebuild from the bucket. The deleted rows must not
# resurrect from older SSTs; the update must win over its old version.
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -c "DELETE FROM spilly WHERE id BETWEEN 100 AND 599" \
  -c "UPDATE spilly SET pad = 'updated' WHERE id = 700" \
  -c "CHECKPOINT"
kill -9 $SERVER_PID 2>/dev/null; wait $SERVER_PID 2>/dev/null
rm -rf "$WORK/data"
start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
SERVER_PID=$START_PID
after=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
  -c "SELECT count(*), count(*) FILTER (WHERE id BETWEEN 100 AND 599), max(CASE WHEN id = 700 THEN pad END) FROM spilly" 2>&1)
[[ "$after" == "23500|0|updated" ]] && ok "delta SSTs + tombstones survive a cold start" \
  || bad "delta/tombstone cold start (got: $after)"
# Paced compaction: enough checkpointed delta cycles to cross the merge
# trigger several times over, with interleaved deletes and updates so merges
# see duplicates and tombstones. Every value must survive the merges, the
# repointed spilled rows must still point-read, and a final wiped-disk cold
# start must rebuild the merged lists from the manifest alone.
for i in {1..7}; do
  "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "INSERT INTO spilly(pad) SELECT repeat('m', 512) FROM generate_series(1, 200)" \
    -c "DELETE FROM spilly WHERE id BETWEEN $((23000 + i * 100)) AND $((23000 + i * 100 + 49))" \
    -c "UPDATE spilly SET pad = 'cycle-$i' WHERE id = 650" \
    -c "CHECKPOINT" \
    || { bad "paced merge cycle $i"; break; }
done
merged=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
  -c "SELECT count(*), (SELECT pad FROM spilly WHERE id = 650), (SELECT count(*) FROM spilly WHERE id BETWEEN 23100 AND 23749), (SELECT length(pad) FROM spilly WHERE id = 12345) FROM spilly" 2>&1)
[[ "$merged" == "24550|cycle-7|300|1024" ]] && ok "paced compaction keeps every row" \
  || bad "paced compaction (got: $merged)"
kill -9 $SERVER_PID 2>/dev/null; wait $SERVER_PID 2>/dev/null
rm -rf "$WORK/data"
start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
SERVER_PID=$START_PID
merged_cold=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
  -c "SELECT count(*), (SELECT pad FROM spilly WHERE id = 650) FROM spilly" 2>&1)
[[ "$merged_cold" == "24550|cycle-7" ]] && ok "merged SST lists survive a cold start" \
  || bad "merged-list cold start (got: $merged_cold)"
"$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q -v ON_ERROR_STOP=1 \
  -c "DROP TABLE spilly" >/dev/null || bad "DROP TABLE spilly failed"

fi # ingest

if want workers; then

step "SQL workers ($main_transaction_mode): crash during reload and recover from object storage"
ensure_psycopg_venv || exit 1
if P3_BIN="$POS3QL_BIN" P3_CONF="$WORK/server.conf" P3_PORT=$PG_PORT \
   P3_OPERATIONS_PORT=$OPERATIONS_PORT P3_LOG="$WORK/server.log" P3_INITIAL_PID=$SERVER_PID \
   "$VENV/bin/python" "$EXT/sql_workers_stress.py" \
     --seconds "${POS3QL_WORKERS_SECONDS:-20}" > "$WORK/workers.out" 2>&1; then
  wait "$SERVER_PID" 2>/dev/null || true
  ok "SQL workers ($(tr '\n' ' ' < "$WORK/workers.out"))"
else
  stop_pos3ql "$SERVER_PID"
  bad "SQL workers"
  tail -40 "$WORK/workers.out"
  printf '%s\n' '--- pos3ql server log after SQL worker stress ---'
  tail -80 "$WORK/server.log"
fi
SERVER_PID=""
if [[ "$SELECTED_GROUPS" != workers ]]; then
  start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
  SERVER_PID=$START_PID
fi

fi # workers

if want torture; then

step "crash torture: random DML + kill -9 + cold starts vs real PostgreSQL"
TORTURE_PGBIN="${POS3QL_PGBIN:-/opt/homebrew/opt/postgresql@18/bin}"
if [[ -n "${POS3QL_VENV:-}" && -x "$POS3QL_VENV/bin/python" && ( -x "$TORTURE_PGBIN/postgres" || -n "${POS3QL_REFERENCE_PG_HOST:-}" ) ]]; then
  # Local runs own a hermetic cluster. CI supplies the same PostgreSQL 18
  # service used by the other oracle jobs, avoiding a slow package download
  # before the bounded torture workload begins.
  TORTURE_PG_HOST=127.0.0.1
  TORTURE_OWNS_REFERENCE=true
  if [[ ! -x "$TORTURE_PGBIN/postgres" ]]; then
    TORTURE_PG_HOST=$POS3QL_REFERENCE_PG_HOST
    TORTURE_PG_PORT=${POS3QL_REFERENCE_PG_PORT:-5432}
    TORTURE_OWNS_REFERENCE=false
  fi
  if [[ $TORTURE_OWNS_REFERENCE == true ]]; then
  "$TORTURE_PGBIN/initdb" -D "$WORK/torture-pgdata" -U postgres -A trust \
    --encoding=UTF8 --lc-collate=C --lc-ctype=C >/dev/null 2>&1
  TORTURE_SOCK=$(mktemp -d /tmp/pos3ql-torture-sock.XXXX)
  "$TORTURE_PGBIN/pg_ctl" -D "$WORK/torture-pgdata" \
    -o "-p $TORTURE_PG_PORT -k $TORTURE_SOCK -c listen_addresses=127.0.0.1 -c timezone=UTC" \
    -l "$WORK/torture-pg.log" start >/dev/null
  fi
  if P3_BIN="$POS3QL_BIN" P3_CONF="$WORK/server.conf" \
     P3_PORT=$PG_PORT P3_DATADIR="$WORK/data" P3_LOG="$WORK/server.log" P3_INITIAL_PID=$SERVER_PID \
     PGHOST=$TORTURE_PG_HOST PGPORT=$TORTURE_PG_PORT PGUSER=postgres PGDATABASE=postgres \
     "$POS3QL_VENV/bin/python" tests/external/torture_diff.py \
       --rounds "${POS3QL_TORTURE_ROUNDS:-12}" --seed "${POS3QL_TORTURE_SEED:-20260723}" \
       > "$WORK/torture.out" 2>&1; then
    ok "crash torture ($(tail -1 "$WORK/torture.out"))"
  else
    bad "crash torture"
    tail -40 "$WORK/torture.out"
    printf '%s\n' '--- pos3ql server log after crash torture ---'
    tail -80 "$WORK/server.log"
    printf '%s\n' '--- final object-store mutations ---'
    tail -100 "$WORK/object-audit.jsonl"
  fi
  if [[ $TORTURE_OWNS_REFERENCE == true ]]; then
    "$TORTURE_PGBIN/pg_ctl" -D "$WORK/torture-pgdata" stop -m immediate >/dev/null 2>&1
    rm -rf "$TORTURE_SOCK"
  fi
  # The torture script may have restarted the server under its own pid.
  lsof -ti tcp:"$PG_PORT" -sTCP:LISTEN | xargs kill -9 2>/dev/null || true
  sleep 0.3
  start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
  SERVER_PID=$START_PID
else
  printf '%s\n' 'SKIP: torture needs POS3QL_VENV and a reference PostgreSQL'
fi

fi # torture

if want subscription; then

step "logical subscription apply from a real PostgreSQL publisher"
SUB_PG_STARTED=false
SUB_PGBIN="${POS3QL_PGBIN:-/opt/homebrew/opt/postgresql@18/bin}"
if [[ -x "$SUB_PGBIN/postgres" ]]; then
  if ! "$SUB_PGBIN/initdb" -D "$WORK/subscription-pgdata" -U postgres -A trust \
    --encoding=UTF8 --lc-collate=C --lc-ctype=C > "$WORK/subscription-initdb.log" 2>&1; then
    bad "logical subscription publisher initialization"
    tail -20 "$WORK/subscription-initdb.log"
  else
  SUB_PG_SOCK=$(mktemp -d /tmp/pos3ql-subscription-pgsock.XXXX)
  if ! "$SUB_PGBIN/pg_ctl" -D "$WORK/subscription-pgdata" \
    -o "-p $SUB_PG_PORT -k $SUB_PG_SOCK -c listen_addresses=127.0.0.1 -c wal_level=logical -c max_replication_slots=8 -c max_wal_senders=8 -c debug_logical_replication_streaming=immediate" \
    -l "$WORK/subscription-pg.log" start >/dev/null; then
    bad "logical subscription publisher start"
    tail -20 "$WORK/subscription-pg.log"
    rm -rf "$SUB_PG_SOCK"
  else
  SUB_PG_STARTED=true
  SUB_PSQL="$SUB_PGBIN/psql"
  if ! "$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -q \
    -c "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name LIKE 'subscription_apply%' OR slot_name LIKE 'pos3ql_%_sync'" \
    -c "DROP PUBLICATION IF EXISTS subscription_apply_pub, subscription_apply_pub_after_alter, subscription_apply_pub_columns_left, subscription_apply_pub_columns_right, subscription_mismatch_left, subscription_mismatch_right" \
    -c "DROP TABLE IF EXISTS subscription_target, subscription_refresh_target, subscription_typed, subscription_union_target, subscription_mismatch" \
    -c "DROP TYPE IF EXISTS subscription_pair" \
    -c "DROP TYPE IF EXISTS subscription_state" \
    -c "DROP DOMAIN IF EXISTS subscription_positive" \
    -c "CREATE TYPE subscription_state AS ENUM ('ready', 'done')" \
    -c "CREATE DOMAIN subscription_positive AS integer CHECK (VALUE > 0)" \
    -c "CREATE TYPE subscription_pair AS (label text, amount integer)" \
    -c "CREATE TABLE subscription_target (id int PRIMARY KEY, body text NOT NULL, publisher_only text)" \
    -c "CREATE TABLE subscription_refresh_target (id int PRIMARY KEY, body text NOT NULL)" \
    -c "CREATE TABLE subscription_typed (id int PRIMARY KEY, state subscription_state, positive subscription_positive, labels text[], span int4range, spans int4multirange, pair subscription_pair)" \
    -c "CREATE TABLE subscription_union_target (id int PRIMARY KEY, left_value text NOT NULL, right_value text NOT NULL, publisher_only text)" \
    -c "INSERT INTO subscription_target VALUES (-1, 'filtered', 'publisher'), (1, 'first', 'publisher'), (2, 'second', 'publisher')" \
    -c "INSERT INTO subscription_refresh_target VALUES (10, 'refresh-copy')" \
    -c "INSERT INTO subscription_typed VALUES (1, 'ready', 7, ARRAY['left','right'], '[1,4)', '{[1,3),[5,8)}', ROW('first', 9))" \
    -c "INSERT INTO subscription_union_target VALUES (-1, 'left-negative', 'right-negative', 'publisher'), (1, 'left-one', 'right-one', 'publisher')" \
    -c "CREATE PUBLICATION subscription_apply_pub FOR TABLE subscription_target (id, body) WHERE (id > 0), subscription_typed" \
    -c "CREATE PUBLICATION subscription_apply_pub_columns_left FOR TABLE subscription_union_target (id, left_value, right_value) WHERE (id > 0)" \
    -c "CREATE PUBLICATION subscription_apply_pub_columns_right FOR TABLE subscription_union_target (id, left_value, right_value) WHERE (id < 0)" \
    -c "CREATE PUBLICATION subscription_apply_pub_after_alter FOR TABLE subscription_refresh_target" \
    -c "CREATE TABLE subscription_mismatch (id int PRIMARY KEY, left_value text, right_value text)" \
    -c "CREATE PUBLICATION subscription_mismatch_left FOR TABLE subscription_mismatch (id, left_value)" \
    -c "CREATE PUBLICATION subscription_mismatch_right FOR TABLE subscription_mismatch (id, right_value)" \
    >/dev/null 2>&1; then
    bad "logical subscription publisher setup"
  elif ! "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "CREATE TYPE subscription_state AS ENUM ('ready', 'done')" \
    -c "CREATE DOMAIN subscription_positive AS integer CHECK (VALUE > 0)" \
    -c "CREATE TYPE subscription_pair AS (label text, amount integer)" \
    -c "CREATE TABLE subscription_target (id int PRIMARY KEY, body text NOT NULL, publisher_only text DEFAULT 'subscriber-default')" \
    -c "CREATE TABLE subscription_refresh_target (id int PRIMARY KEY, body text NOT NULL)" \
    -c "CREATE TABLE subscription_typed (id int PRIMARY KEY, state subscription_state, positive subscription_positive, labels text[], span int4range, spans int4multirange, pair subscription_pair)" \
    -c "CREATE TABLE subscription_union_target (id int PRIMARY KEY, left_value text NOT NULL, right_value text NOT NULL, publisher_only text DEFAULT 'subscriber-default')" \
    -c "CREATE TABLE subscription_trigger_audit (id int)" \
    -c "CREATE FUNCTION audit_subscription_copy() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN IF current_setting(''search_path'') <> '''' THEN RAISE EXCEPTION ''worker inherited a frontend path''; END IF; INSERT INTO public.subscription_trigger_audit VALUES (NEW.id); RETURN NEW; END'" \
    -c "CREATE TRIGGER subscription_copy_trigger BEFORE INSERT ON subscription_target FOR EACH ROW EXECUTE FUNCTION audit_subscription_copy()" \
    -c "ALTER TABLE subscription_target ENABLE REPLICA TRIGGER subscription_copy_trigger" \
    -c "CREATE SUBSCRIPTION subscription_apply CONNECTION 'host=127.0.0.1 port=$SUB_PG_PORT user=postgres dbname=postgres application_name=pos3ql_subscription_apply sslmode=disable' PUBLICATION subscription_apply_pub, subscription_apply_pub_columns_left, subscription_apply_pub_columns_right WITH (binary = true, streaming = parallel, failover = true)" \
    >/dev/null 2>&1; then
    bad "logical subscription subscriber setup"
  else
  subscription_rows() {
    "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT id, body FROM subscription_target ORDER BY id" 2>&1
  }
  subscription_wait() { # <expected rows>
    local expected=$1 actual=""
    for _ in {1..100}; do
      actual=$(subscription_rows)
      [[ "$actual" == "$expected" ]] && return 0
      sleep 0.1
    done
    printf '%s\n' "$actual"
    return 1
  }
  subscription_diagnostics() {
    printf '%s\n' '--- pos3ql subscription server log ---'
    tail -100 "$WORK/server.log"
    printf '%s\n' '--- PostgreSQL publisher log ---'
    tail -100 "$WORK/subscription-pg.log"
  }
  subscription_typed_row() {
    "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT id, state, positive, labels, span, spans, pair FROM subscription_typed ORDER BY id" 2>&1
  }
  subscription_union_rows() {
    "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT id, left_value, right_value, publisher_only FROM subscription_union_target ORDER BY id" 2>&1
  }
  subscription_union_wait() { # <expected rows>
    local expected=$1 actual=""
    for _ in {1..100}; do
      actual=$(subscription_union_rows)
      [[ "$actual" == "$expected" ]] && return 0
      sleep 0.1
    done
    printf '%s\n' "$actual"
    return 1
  }
  if subscription_wait $'1|first\n2|second'; then
    copied_default=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A \
      -c "SELECT string_agg(publisher_only, ',' ORDER BY id) FROM subscription_target")
    relation_state=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT count(*), min(srsubstate), bool_and(srsublsn IS NOT NULL) FROM pg_subscription_rel")
    trigger_rows=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A \
      -c "SELECT string_agg(id::text, ',' ORDER BY id) FROM subscription_trigger_audit")
    [[ "$copied_default" == "subscriber-default,subscriber-default" ]] \
      && ok "initial COPY applies publication projection and subscriber defaults" \
      || bad "initial COPY subscriber defaults (got $copied_default)"
    [[ "$relation_state" == "3|r|t" ]] \
      && ok "initial COPY publishes durable ready table states" \
      || bad "initial COPY table state (got $relation_state)"
    [[ "$trigger_rows" == "1,2" ]] \
      && ok "initial COPY uses replication-origin row triggers" \
      || bad "initial COPY trigger rows (got $trigger_rows)"
    typed_row=$(subscription_typed_row)
    [[ "$typed_row" == '1|ready|7|{left,right}|[1,4)|{[1,3),[5,8)}|(first,9)' ]] \
      && ok "binary initial COPY preserves enum, domain, array, range, multirange, and composite values" \
      || bad "binary initial COPY typed values (got $typed_row)"
    if subscription_union_wait $'-1|left-negative|right-negative|subscriber-default\n1|left-one|right-one|subscriber-default'; then
      ok "initial COPY combines filters across overlapping publications"
    else
      bad "initial COPY overlapping publication filters (got $(subscription_union_rows))"
      subscription_diagnostics
    fi
    slot_flags=$("$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT two_phase, failover FROM pg_replication_slots WHERE slot_name = 'subscription_apply'")
    [[ "$slot_flags" == "f|t" ]] \
      && ok "managed publisher slot retains explicit two-phase and failover properties" \
      || bad "managed publisher slot properties (got $slot_flags)"
  else
    bad "filtered initial COPY (got $(subscription_rows))"
    subscription_diagnostics
  fi
  if ! "$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -q \
    -c "UPDATE subscription_typed SET state = 'done', positive = 8, labels = ARRAY['changed'], span = '[2,6)', spans = '{[2,6)}', pair = ROW('second', 10) WHERE id = 1" \
    >/dev/null 2>&1; then
    bad "binary logical subscription typed update"
  else
    typed_row=""
    for _ in {1..100}; do
      typed_row=$(subscription_typed_row)
      [[ "$typed_row" == '1|done|8|{changed}|[2,6)|{[2,6)}|(second,10)' ]] && break
      sleep 0.1
    done
    [[ "$typed_row" == '1|done|8|{changed}|[2,6)|{[2,6)}|(second,10)' ]] \
      && ok "binary pgoutput update preserves every catalog-resolved structured value" \
      || bad "binary pgoutput typed update (got $typed_row)"
  fi
  if ! "$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -q \
    -c "BEGIN; INSERT INTO subscription_target VALUES (-2, 'also-filtered', 'publisher'), (3, 'streamed', 'publisher'); INSERT INTO subscription_union_target VALUES (2, 'left-two', 'right-two', 'publisher'); SAVEPOINT rolled_back; INSERT INTO subscription_target VALUES (6, 'aborted-subtransaction', 'publisher'); ROLLBACK TO SAVEPOINT rolled_back; INSERT INTO subscription_target VALUES (7, 'committed-subtransaction', 'publisher'); COMMIT" \
    >/dev/null 2>&1; then
    bad "logical subscription publisher transaction"
  elif subscription_wait $'1|first\n2|second\n3|streamed\n7|committed-subtransaction' \
    && subscription_union_wait $'-1|left-negative|right-negative|subscriber-default\n1|left-one|right-one|subscriber-default\n2|left-two|right-two|subscriber-default'; then
    trigger_rows=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A \
      -c "SELECT string_agg(id::text, ',' ORDER BY id) FROM subscription_trigger_audit")
    [[ "$trigger_rows" == "1,2,3,7" ]] \
      && ok "streamed apply preserves filters, triggers, and subtransaction abort scope" \
      || bad "subscription stream trigger rows (got $trigger_rows)"
  else
    bad "subscription initial stream (got $(subscription_rows))"
    subscription_diagnostics
  fi
  if ! "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "ALTER SUBSCRIPTION subscription_apply SET PUBLICATION subscription_apply_pub, subscription_apply_pub_columns_left, subscription_apply_pub_columns_right, subscription_apply_pub_after_alter" \
    -c "ALTER SUBSCRIPTION subscription_apply CONNECTION 'host=127.0.0.1 port=$SUB_PG_PORT user=postgres dbname=postgres application_name=pos3ql_subscription_rebound sslmode=disable'" \
    >/dev/null 2>&1; then
    bad "logical subscription definition alteration"
  else
    refresh_rows=""
    for _ in {1..100}; do
      refresh_rows=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
        -c "SELECT id, body FROM subscription_refresh_target ORDER BY id" 2>&1)
      [[ "$refresh_rows" == "10|refresh-copy" ]] && break
      sleep 0.1
    done
    relation_state=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT count(*), min(srsubstate), bool_and(srsublsn IS NOT NULL) FROM pg_subscription_rel")
    [[ "$refresh_rows" == "10|refresh-copy" && "$relation_state" == "4|r|t" ]] \
      && ok "publication refresh copies only the newly subscribed table and records both states" \
      || bad "publication refresh (rows $refresh_rows, state $relation_state)"
  fi
  if ! "$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -q \
    -c "INSERT INTO subscription_target VALUES (4, 'after-alter', 'publisher')" >/dev/null 2>&1; then
    bad "logical subscription post-alter publisher transaction"
  elif subscription_wait $'1|first\n2|second\n3|streamed\n4|after-alter\n7|committed-subtransaction'; then
    ok "subscription reconnects from its committed altered definition"
  else
    bad "subscription post-alter apply (got $(subscription_rows))"
    subscription_diagnostics
  fi
  kill -9 $SERVER_PID 2>/dev/null; wait $SERVER_PID 2>/dev/null
  start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
  SERVER_PID=$START_PID
  if subscription_wait $'1|first\n2|second\n3|streamed\n4|after-alter\n7|committed-subtransaction'; then
    if ! "$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -q \
      -c "INSERT INTO subscription_target VALUES (5, 'after-crash', 'publisher'); INSERT INTO subscription_union_target VALUES (3, 'left-three', 'right-three', 'publisher')" >/dev/null 2>&1; then
    bad "logical subscription post-crash publisher transaction"
    elif subscription_wait $'1|first\n2|second\n3|streamed\n4|after-alter\n5|after-crash\n7|committed-subtransaction' \
      && subscription_union_wait $'-1|left-negative|right-negative|subscriber-default\n1|left-one|right-one|subscriber-default\n2|left-two|right-two|subscriber-default\n3|left-three|right-three|subscriber-default'; then
      slot_lsn=$("$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -t -A \
        -c "SELECT confirmed_flush_lsn <> '0/0'::pg_lsn FROM pg_replication_slots WHERE slot_name = 'subscription_apply'")
      [[ "$slot_lsn" == "t" ]] && ok "subscription crash recovery resumes from durable acknowledgement" \
        || bad "subscription publisher acknowledgement was not durable (got $slot_lsn)"
    else
      bad "subscription post-crash apply (got $(subscription_rows))"
    fi
  else
    bad "subscription local WAL recovery (got $(subscription_rows))"
    subscription_diagnostics
  fi
  # PostgreSQL's DROP SUBSCRIPTION drops the publisher slot before it
  # returns, so the slot is checked once, without waiting.
  if ! drop_output=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "DROP SUBSCRIPTION subscription_apply" 2>&1); then
    bad "managed subscription drop: $drop_output"
  else
    publisher_slot_count=$("$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -t -A \
      -c "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'subscription_apply'")
    local_subscription_count=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A \
      -c "SELECT count(*) FROM pg_subscription WHERE subname = 'subscription_apply'")
    [[ "$publisher_slot_count" == "0" && "$local_subscription_count" == "0" \
      && "$drop_output" == 'NOTICE:  dropped replication slot "subscription_apply" on publisher' ]] \
      && ok "managed subscription drop removes the publisher slot and local catalog object" \
      || bad "managed subscription cleanup (publisher $publisher_slot_count, local $local_subscription_count, output $drop_output)"
  fi
  # A table published with different column lists fails CREATE
  # SUBSCRIPTION itself, as PostgreSQL's fetch_table_list does.
  mismatch_output=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "CREATE TABLE subscription_mismatch (id int PRIMARY KEY, left_value text, right_value text)" \
    -c "CREATE SUBSCRIPTION subscription_mismatch CONNECTION 'host=127.0.0.1 port=$SUB_PG_PORT user=postgres dbname=postgres sslmode=disable' PUBLICATION subscription_mismatch_left, subscription_mismatch_right" 2>&1)
  mismatch_slots=$("$SUB_PSQL" -h 127.0.0.1 -p "$SUB_PG_PORT" -U postgres -X -t -A \
    -c "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'subscription_mismatch'")
  [[ "$mismatch_output" == 'ERROR:  cannot use different column lists for table "public.subscription_mismatch" in different publications' \
    && "$mismatch_slots" == "0" ]] \
    && ok "CREATE SUBSCRIPTION rejects different column lists for one table" \
    || bad "CREATE SUBSCRIPTION column lists (output $mismatch_output, slots $mismatch_slots)"
  fi
  fi
  fi
else
  bad "logical subscription apply needs POS3QL_PGBIN with a PostgreSQL publisher"
fi

step "logical subscription apply from a pos3ql publisher"
cat > "$WORK/subscription-pos3ql.conf" <<EOF
transaction_mode = mvcc
catalog_history_bytes = 16MiB
row_history_slots = 65536
listen_addr = 127.0.0.1:${SUB_POS3QL_PORT}
data_dir = ${WORK}/subscription-pos3ql-data
max_connections = 6
memtable_bytes = 8MiB
wal_bytes = 8MiB
object_store = on
object_store_endpoint = 127.0.0.1:${S3_TEST_PORT}
object_store_bucket = ${S3_TEST_BUCKET}
object_store_prefix = subscription-publisher-$$/
object_store_region = ${S3_TEST_REGION}
object_store_access_key = ${S3_TEST_ACCESS_KEY}
object_store_secret_key = ${S3_TEST_SECRET_KEY}
wal_upload = on
wal_upload_sync = on
sql_arena_bytes = 32MiB
wal_buffer_bytes = 2MiB
max_tables = 16
max_indexes = 16
max_extended_statistics = 128
max_views = 16
max_materialized_views = 16
max_routines = 16
max_casts = 16
max_operators = 16
max_operator_families = 16
max_operator_classes = 16
max_triggers = 16
max_publications = 16
row_overlay_slots = 4096
row_work_bytes = 8MiB
row_work_leases = 128
execution_control_bytes = 256KiB
execution_control_leases = 256
definition_image_slots = 256
table_metadata_bytes = 64MiB
table_metadata_leases = 8192
statistics_bytes = 1MiB
statistics_leases = 1024
result_spool_bytes = 16MiB
result_spool_leases = 64
plan_build_bytes = 16MiB
plan_build_leases = 64
result_stream_bytes = 256KiB
result_stream_slots = 2
index_statistics_slots = 4096
trigger_event_spill_bytes = 64MiB
error_text_bytes = 1MiB
error_text_leases = 64
max_value_indexes = 16
max_replication_slots = 8
work_arena_bytes = 16MiB
EOF
start_pos3ql "$WORK/subscription-pos3ql.conf" "$WORK/subscription-pos3ql.log" "$SUB_POS3QL_PORT"
SUB_POS3QL_PID=$START_PID
if ! "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
  -c "CREATE TABLE pos3ql_subscription_target (id int PRIMARY KEY, body text NOT NULL, publisher_only text)" \
  -c "INSERT INTO pos3ql_subscription_target VALUES (-1, 'filtered', 'private'), (1, 'snapshot', 'private')" \
  -c "CREATE PUBLICATION pos3ql_subscription_pub FOR TABLE pos3ql_subscription_target (id, body) WHERE (id > 0)" \
  >/dev/null 2>&1; then
  bad "pos3ql logical publisher setup"
elif ! "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
  -c "CREATE TABLE pos3ql_subscription_target (id int PRIMARY KEY, body text NOT NULL, publisher_only text DEFAULT 'subscriber-default')" \
  -c "CREATE SUBSCRIPTION pos3ql_subscription CONNECTION 'host=127.0.0.1 port=$SUB_POS3QL_PORT user=postgres dbname=postgres application_name=pos3ql_to_pos3ql sslmode=disable' PUBLICATION pos3ql_subscription_pub" \
  >/dev/null 2>&1; then
  bad "pos3ql logical subscriber setup"
else
  pos3ql_subscription_rows() {
    "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -t -A -F'|' \
      -c "SELECT id, body, publisher_only FROM pos3ql_subscription_target ORDER BY id" 2>&1
  }
  pos3ql_subscription_wait() {
    local expected=$1 actual=""
    for _ in {1..100}; do
      actual=$(pos3ql_subscription_rows)
      [[ "$actual" == "$expected" ]] && return 0
      sleep 0.1
    done
    printf '%s\n' "$actual"
    return 1
  }
  if pos3ql_subscription_wait "1|snapshot|subscriber-default"; then
    ok "pos3ql publisher exports and copies one filtered projected snapshot"
  else
    bad "pos3ql publisher initial snapshot (got $(pos3ql_subscription_rows))"
    tail -60 "$WORK/subscription-pos3ql.log"
    tail -60 "$WORK/server.log"
  fi
  if ! "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
    -c "INSERT INTO pos3ql_subscription_target VALUES (-2, 'filtered-stream', 'private'), (2, 'stream', 'private')" \
    >/dev/null 2>&1; then
    bad "pos3ql logical publisher transaction"
  elif pos3ql_subscription_wait $'1|snapshot|subscriber-default\n2|stream|subscriber-default'; then
    ok "pos3ql publisher hands the snapshot frontier to pgoutput exactly"
  else
    bad "pos3ql publisher steady stream (got $(pos3ql_subscription_rows))"
  fi
  if "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "DROP SUBSCRIPTION pos3ql_subscription" >/dev/null 2>&1; then
    pos3ql_slot_count=$("$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -t -A \
      -c "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'pos3ql_subscription'")
    [[ "$pos3ql_slot_count" == "0" ]] \
      && ok "pos3ql managed publisher slot cleanup completes" \
      || bad "pos3ql managed publisher slot cleanup (got $pos3ql_slot_count)"
  else
    bad "pos3ql managed subscription drop"
  fi

  if ! "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
    -c "CREATE TABLE pos3ql_subscription_mismatch (id int PRIMARY KEY, body text NOT NULL)" \
    -c "INSERT INTO pos3ql_subscription_mismatch VALUES (1, 'incompatible')" \
    -c "CREATE PUBLICATION pos3ql_subscription_mismatch_pub FOR TABLE pos3ql_subscription_mismatch" \
    >"$WORK/subscription-mismatch-publisher.out" 2>&1; then
    bad "subscription mismatch publisher setup"
    cat "$WORK/subscription-mismatch-publisher.out"
  elif ! "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "CREATE TABLE pos3ql_subscription_mismatch (id int PRIMARY KEY)" \
    -c "CREATE SUBSCRIPTION pos3ql_subscription_mismatch CONNECTION 'host=127.0.0.1 port=$SUB_POS3QL_PORT user=postgres dbname=postgres application_name=pos3ql_mismatch sslmode=disable' PUBLICATION pos3ql_subscription_mismatch_pub" \
    >"$WORK/subscription-mismatch-subscriber.out" 2>&1; then
    bad "subscription mismatch subscriber setup"
    cat "$WORK/subscription-mismatch-subscriber.out"
  else
  mismatch_count=0
  for _ in {1..100}; do
    mismatch_count=$(grep -c 'pos3ql_subscription_mismatch.*invalid published column list' "$WORK/server.log" || true)
    [[ "$mismatch_count" == "1" ]] && break
    sleep 0.1
  done
  sleep 0.3
  mismatch_count_after=$(grep -c 'pos3ql_subscription_mismatch.*invalid published column list' "$WORK/server.log" || true)
  stop_pos3ql "$SERVER_PID"
  start_pos3ql "$WORK/server.conf" "$WORK/server.log" "$PG_PORT"
  SERVER_PID=$START_PID
  # Like PostgreSQL's table synchronization, the restarted worker tries the
  # copy again and reports the same failure.
  mismatch_count_restarted=0
  for _ in {1..100}; do
    mismatch_count_restarted=$(grep -c 'pos3ql_subscription_mismatch.*invalid published column list' "$WORK/server.log" || true)
    [[ "$mismatch_count_restarted" == "2" ]] && break
    sleep 0.1
  done
  if [[ "$mismatch_count" == "1" && "$mismatch_count_after" == "1" && "$mismatch_count_restarted" == "2" ]]; then
    ok "subscription schema failure is actionable and reported again after restart"
  else
    bad "subscription schema failure persistence (counts $mismatch_count/$mismatch_count_after/$mismatch_count_restarted)"
    tail -60 "$WORK/server.log"
  fi
  "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -X -q \
    -c "DROP SUBSCRIPTION pos3ql_subscription_mismatch" >/dev/null 2>&1
  fi
fi

step "logical publication consumed by a real PostgreSQL 18 subscriber"
PG_SUBSCRIBER_DATA="$WORK/postgresql-subscriber-data"
PG_SUBSCRIBER_STARTED=false
PG_SUBSCRIBER_AVAILABLE=false
if [[ -n "${POS3QL_EXTERNAL_SUBSCRIBER_PORT:-}" ]]; then
  PG_SUBSCRIBER_DATA=""
  PG_SUBSCRIBER_AVAILABLE=true
elif ! "$SUB_PGBIN/initdb" -D "$PG_SUBSCRIBER_DATA" -U postgres -A trust \
  --encoding=UTF8 --lc-collate=C --lc-ctype=C > "$WORK/postgresql-subscriber-initdb.log" 2>&1; then
  bad "PostgreSQL subscriber initialization"
  tail -20 "$WORK/postgresql-subscriber-initdb.log"
elif ! "$SUB_PGBIN/pg_ctl" -D "$PG_SUBSCRIBER_DATA" \
  -o "-p $SUBSCRIBER_PG_PORT -c listen_addresses=127.0.0.1 -c unix_socket_directories=$WORK" \
  -l "$WORK/postgresql-subscriber.log" start >/dev/null; then
  bad "PostgreSQL subscriber start"
  tail -20 "$WORK/postgresql-subscriber.log"
else
  PG_SUBSCRIBER_STARTED=true
  PG_SUBSCRIBER_AVAILABLE=true
fi
if [[ "$PG_SUBSCRIBER_AVAILABLE" == true ]]; then
  PG_SUBSCRIBER_PSQL="$SUB_PGBIN/psql"
  postgresql_subscriber_log() {
    if [[ -n "${POS3QL_EXTERNAL_SUBSCRIBER_CONTAINER:-}" ]]; then
      docker logs "$POS3QL_EXTERNAL_SUBSCRIBER_CONTAINER" 2>&1 | tail -80
    else
      tail -80 "$WORK/postgresql-subscriber.log"
    fi
  }
  for _ in {1..50}; do
    "$PG_SUBSCRIBER_PSQL" -h 127.0.0.1 -p "$SUBSCRIBER_PG_PORT" -U postgres -X -q \
      -c "SELECT 1" >/dev/null 2>&1 && break
    sleep 0.1
  done
  if ! "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
    -c "CREATE TABLE postgresql_subscriber_target (id int PRIMARY KEY, body text NOT NULL, publisher_only text)" \
    -c "INSERT INTO postgresql_subscriber_target VALUES (-1, 'filtered', 'private'), (1, 'snapshot', 'private')" \
    -c "CREATE PUBLICATION postgresql_subscriber_pub FOR TABLE postgresql_subscriber_target (id, body) WHERE (id > 0)" \
    >"$WORK/postgresql-subscriber-publisher.out" 2>&1; then
    bad "PostgreSQL subscriber publisher setup"
    cat "$WORK/postgresql-subscriber-publisher.out"
  elif ! "$PG_SUBSCRIBER_PSQL" -h 127.0.0.1 -p "$SUBSCRIBER_PG_PORT" -U postgres -X -q \
    -c "CREATE TABLE postgresql_subscriber_target (id int PRIMARY KEY, body text NOT NULL, publisher_only text DEFAULT 'subscriber-default')" \
    -c "CREATE SUBSCRIPTION postgresql_subscriber CONNECTION 'host=127.0.0.1 port=$SUB_POS3QL_PORT user=postgres dbname=postgres application_name=postgresql_subscriber sslmode=disable' PUBLICATION postgresql_subscriber_pub WITH (binary = true, streaming = parallel)" \
    >"$WORK/postgresql-subscriber-create.out" 2>&1; then
    bad "real PostgreSQL subscription creation"
    cat "$WORK/postgresql-subscriber-create.out"
    postgresql_subscriber_log
    tail -80 "$WORK/subscription-pos3ql.log"
  else
    postgresql_subscription_rows() {
      "$PG_SUBSCRIBER_PSQL" -h 127.0.0.1 -p "$SUBSCRIBER_PG_PORT" -U postgres -X -t -A -F'|' \
        -c "SELECT id, body, publisher_only FROM postgresql_subscriber_target ORDER BY id" 2>&1
    }
    postgresql_subscription_wait() {
      local expected=$1 actual=""
      for _ in {1..100}; do
        actual=$(postgresql_subscription_rows)
        [[ "$actual" == "$expected" ]] && return 0
        sleep 0.1
      done
      printf '%s\n' "$actual"
      return 1
    }
    postgresql_subscription_ready() {
      local state=""
      for _ in {1..100}; do
        state=$("$PG_SUBSCRIBER_PSQL" -h 127.0.0.1 -p "$SUBSCRIBER_PG_PORT" -U postgres -X -t -A \
          -c "SELECT srsubstate FROM pg_subscription_rel" 2>&1)
        [[ "$state" == "r" ]] && return 0
        sleep 0.1
      done
      printf '%s\n' "$state"
      return 1
    }
    if postgresql_subscription_wait "1|snapshot|subscriber-default"; then
      ok "PostgreSQL 18 subscriber imports a filtered projected pos3ql snapshot"
    else
      bad "PostgreSQL 18 subscriber initial copy (got $(postgresql_subscription_rows))"
      postgresql_subscriber_log
      tail -80 "$WORK/subscription-pos3ql.log"
    fi
    if postgresql_subscription_ready; then
      ok "PostgreSQL 18 subscriber completes tablesync lifecycle"
    else
      bad "PostgreSQL 18 subscriber tablesync lifecycle"
      postgresql_subscriber_log
      tail -80 "$WORK/subscription-pos3ql.log"
    fi
    if ! "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
      -c "INSERT INTO postgresql_subscriber_target VALUES (-2, 'filtered-stream', 'private'), (2, 'stream', 'private')" \
      -c "UPDATE postgresql_subscriber_target SET body = 'updated' WHERE id = 1" \
      -c "DELETE FROM postgresql_subscriber_target WHERE id = 2" >/dev/null 2>&1; then
      bad "pos3ql transaction for PostgreSQL subscriber"
    elif postgresql_subscription_wait "1|updated|subscriber-default"; then
      ok "PostgreSQL 18 subscriber applies pos3ql inserts, updates, deletes, and row filters"
    else
      bad "PostgreSQL 18 subscriber steady stream (got $(postgresql_subscription_rows))"
      postgresql_subscriber_log
      tail -80 "$WORK/subscription-pos3ql.log"
    fi
    PG_RECVLOGICAL="$SUB_PGBIN/pg_recvlogical"
    RECVLOGICAL_SLOT=postgresql_tool_slot
    RECVLOGICAL_OUTPUT="$WORK/pg-recvlogical.out"
    if [[ ! -x "$PG_RECVLOGICAL" ]]; then
      bad "PostgreSQL pg_recvlogical binary is unavailable"
    elif ! "$PG_RECVLOGICAL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres \
      -d postgres -S "$RECVLOGICAL_SLOT" -P pgoutput --create-slot \
      >"$WORK/pg-recvlogical-create.out" 2>&1; then
      bad "pg_recvlogical creates a pos3ql logical slot"
      cat "$WORK/pg-recvlogical-create.out"
    else
      "$PG_RECVLOGICAL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres \
        -d postgres -S "$RECVLOGICAL_SLOT" --start --no-loop -f - \
        -o proto_version=4 -o publication_names=postgresql_subscriber_pub -o messages=true \
        >"$RECVLOGICAL_OUTPUT" 2>"$WORK/pg-recvlogical.log" &
      RECVLOGICAL_PID=$!
      sleep 0.2
      "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
        -c "SELECT pg_logical_emit_message(false, 'pg-recvlogical-message', 'tool-visible')" \
        -c "INSERT INTO postgresql_subscriber_target VALUES (3, 'pg-recvlogical-stream', 'private')" \
        >/dev/null 2>&1
      recvlogical_found=false
      for _ in {1..100}; do
        if [[ -f "$RECVLOGICAL_OUTPUT" ]] \
          && grep -a -q "pg-recvlogical-stream" "$RECVLOGICAL_OUTPUT" \
          && grep -a -q "pg-recvlogical-message" "$RECVLOGICAL_OUTPUT" \
          && grep -a -q "tool-visible" "$RECVLOGICAL_OUTPUT"; then
          recvlogical_found=true
          break
        fi
        sleep 0.1
      done
      kill "$RECVLOGICAL_PID" >/dev/null 2>&1 || true
      wait "$RECVLOGICAL_PID" >/dev/null 2>&1 || true
      RECVLOGICAL_PID=""
      if [[ "$recvlogical_found" == true ]]; then
        ok "PostgreSQL pg_recvlogical consumes rows and logical messages from pos3ql pgoutput"
      else
        bad "pg_recvlogical pgoutput stream"
        cat "$WORK/pg-recvlogical.log"
      fi
      if "$PG_RECVLOGICAL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres \
        -d postgres -S "$RECVLOGICAL_SLOT" --drop-slot \
        >"$WORK/pg-recvlogical-drop.out" 2>&1; then
        ok "PostgreSQL pg_recvlogical drops its pos3ql slot"
      else
        bad "pg_recvlogical drops its pos3ql slot"
        cat "$WORK/pg-recvlogical-drop.out"
      fi
    fi
    if ! "$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -q \
      -c "TRUNCATE postgresql_subscriber_target" >/dev/null 2>&1; then
      bad "pos3ql truncate for PostgreSQL subscriber"
    elif postgresql_subscription_wait ""; then
      ok "PostgreSQL 18 subscriber applies a pos3ql truncate"
    else
      bad "PostgreSQL 18 subscriber truncate (got $(postgresql_subscription_rows))"
      postgresql_subscriber_log
      tail -80 "$WORK/subscription-pos3ql.log"
    fi
    if "$PG_SUBSCRIBER_PSQL" -h 127.0.0.1 -p "$SUBSCRIBER_PG_PORT" -U postgres -X -q \
      -c "DROP SUBSCRIPTION postgresql_subscriber" >/dev/null 2>&1; then
      postgresql_slot_count=$("$PSQL" -h 127.0.0.1 -p "$SUB_POS3QL_PORT" -U postgres -X -t -A \
        -c "SELECT count(*) FROM pg_replication_slots WHERE slot_name = 'postgresql_subscriber'")
      [[ "$postgresql_slot_count" == "0" ]] \
        && ok "PostgreSQL subscriber drop removes its pos3ql publisher slot" \
        || bad "PostgreSQL subscriber slot cleanup (got $postgresql_slot_count)"
    else
      bad "PostgreSQL subscriber drop"
    fi
  fi
fi
if [[ "$PG_SUBSCRIBER_AVAILABLE" == true && "$SUB_PG_STARTED" == true ]]; then
  step "reordered partition subscribers compared with PostgreSQL 18"
  if ensure_psycopg_venv && "$VENV/bin/python" "$EXT/subscription_partition_diff.py" \
    --publisher "$SUB_PG_PORT" --control "$SUBSCRIBER_PG_PORT" --candidate "$SUB_POS3QL_PORT"; then
    ok "reordered subscriber COPY, generated values, UPDATE moves and DELETE match PostgreSQL"
  else
    bad "reordered partition subscriber comparison"
    postgresql_subscriber_log
    tail -80 "$WORK/subscription-pos3ql.log"
  fi
fi
if [[ "$PG_SUBSCRIBER_AVAILABLE" == true && "$SUB_PG_STARTED" == true ]]; then
  step "replica-role apply compared with PostgreSQL 18"
  if ensure_psycopg_venv && "$VENV/bin/python" "$EXT/subscription_replica_role_diff.py" \
    --publisher "$SUB_PG_PORT" --control "$SUBSCRIBER_PG_PORT" --candidate "$SUB_POS3QL_PORT"; then
    ok "PostgreSQL-published orphans, skipped foreign key actions, replica triggers and PL/pgSQL calls match PostgreSQL"
  else
    bad "PostgreSQL-published replica-role apply comparison"
    postgresql_subscriber_log
    tail -80 "$WORK/subscription-pos3ql.log"
  fi
fi
if [[ "$PG_SUBSCRIBER_AVAILABLE" == true ]]; then
  step "replica-role apply from a pos3ql publisher compared with PostgreSQL 18"
  if ensure_psycopg_venv && "$VENV/bin/python" "$EXT/subscription_replica_role_diff.py" \
    --publisher "$SUB_POS3QL_PORT" --control "$SUBSCRIBER_PG_PORT" --candidate "$PG_PORT"; then
    ok "pos3ql-published orphans, skipped foreign key actions, replica triggers and PL/pgSQL calls match PostgreSQL"
  else
    bad "pos3ql-published replica-role apply comparison"
    if [[ $(uname -s) == Linux ]] && command -v gdb >/dev/null; then
      for pid in "$SUB_POS3QL_PID" "$SERVER_PID"; do
        if server_alive "$pid"; then
          printf 'Subscription server stack for PID %s\n' "$pid"
          POS3QL_SERVER_PID="$pid" PYTHONPATH="$EXT" PYTHONDONTWRITEBYTECODE=1 \
            python3 -c 'from wire_probe import capture_stalled_server; capture_stalled_server()'
        fi
      done
    fi
    postgresql_subscriber_log
    tail -80 "$WORK/subscription-pos3ql.log"
    tail -80 "$WORK/server.log"
  fi
fi
if [[ "$SUB_PG_STARTED" == true ]]; then
  "$SUB_PGBIN/pg_ctl" -D "$WORK/subscription-pgdata" stop -m immediate >/dev/null
  rm -rf "$SUB_PG_SOCK"
  SUB_PG_STARTED=false
fi
if [[ "$PG_SUBSCRIBER_STARTED" == true ]]; then
  "$SUB_PGBIN/pg_ctl" -D "$PG_SUBSCRIBER_DATA" stop -m immediate >/dev/null
  PG_SUBSCRIBER_DATA=""
fi
stop_pos3ql "$SUB_POS3QL_PID"
SUB_POS3QL_PID=""

fi # subscription

if want tls; then

step "object-store TLS is covered by the direct S3 client unit suite"
if cargo test --lib object_store::http::tests::tls_round_trip >/dev/null; then
  ok "S3-compatible test server TLS round trip"
else
  bad "S3-compatible test server TLS round trip"
fi
# --- Server-side TLS: the client connects over TLS (no object store needed) --
step "server-side TLS: psql connects with sslmode=require"
mkdir -p "$WORK/server-tls"
openssl req -x509 -newkey rsa:2048 -keyout "$WORK/server-tls/key.pem" \
  -out "$WORK/server-tls/cert.pem" -days 30 -nodes -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" 2>/dev/null
cat > "$WORK/server-tls.conf" <<EOF
transaction_mode = mvcc
catalog_history_bytes = 16MiB
row_history_slots = 65536
row_overlay_slots = 8192
row_work_bytes = 8MiB
row_work_leases = 128
execution_control_bytes = 256KiB
execution_control_leases = 256
definition_image_slots = 256
table_metadata_bytes = 64MiB
table_metadata_leases = 8192
statistics_bytes = 1MiB
statistics_leases = 1024
result_spool_bytes = 16MiB
result_spool_leases = 64
plan_build_bytes = 16MiB
plan_build_leases = 64
result_stream_bytes = 256KiB
result_stream_slots = 2
index_statistics_slots = 4096
trigger_event_spill_bytes = 64MiB
error_text_bytes = 1MiB
error_text_leases = 64
listen_addr = 127.0.0.1:${STLS_PORT}
data_dir = ${WORK}/server-tls-data
object_store = off
sql_arena_bytes = 32MiB
work_arena_bytes = 64MiB
tls_on = on
tls_cert_file = ${WORK}/server-tls/cert.pem
tls_key_file = ${WORK}/server-tls/key.pem
EOF
start_pos3ql "$WORK/server-tls.conf" "$WORK/server-tls.log" "${STLS_PORT}"
STLS_PID=$START_PID
# A query under sslmode=require only completes if the server negotiated TLS
# (psql aborts if the SSLRequest is declined), so this both runs SQL over the
# encrypted link and proves it is encrypted.
enc=$("$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=require" -X -t -A -c "SELECT 'ok'" 2>&1)
tls_stats=$("$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=require" -X -t -A \
  -c "SELECT ssl AND version IN ('TLSv1.2','TLSv1.3') AND cipher IS NOT NULL AND bits IN (128,256) FROM pg_stat_ssl WHERE pid=pg_backend_pid()" 2>&1)
# A plaintext client must still connect (the SSLRequest is declined with 'N').
plain=$("$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=disable" -X -t -A -c "SELECT 'plain'" 2>&1)
plain_stats=$("$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=disable" -X -t -A \
  -c "SELECT NOT ssl AND version IS NULL AND cipher IS NULL AND bits IS NULL FROM pg_stat_ssl WHERE pid=pg_backend_pid()" 2>&1)
# A large result (>64KiB, the send buffer) exercises the streaming drain through
# the session: its bytes must match the same query over plaintext exactly.
"$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=require" -X -q \
  -c "CREATE TABLE stls (n int, s text)" \
  -c "INSERT INTO stls SELECT g, repeat('x',100) FROM generate_series(1,5000) g" >/dev/null 2>&1
big_tls=$("$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=require" -X -t -A -c "SELECT n, s FROM stls ORDER BY n" 2>&1 | md5sum | cut -d' ' -f1)
big_plain=$("$PSQL" "host=127.0.0.1 port=${STLS_PORT} user=postgres sslmode=disable" -X -t -A -c "SELECT n, s FROM stls ORDER BY n" 2>&1 | md5sum | cut -d' ' -f1)
kill -9 $STLS_PID 2>/dev/null; wait $STLS_PID 2>/dev/null
if [[ "$enc" == "ok" && "$tls_stats" == "t" && "$plain" == "plain" && "$plain_stats" == "t" && "$big_tls" == "$big_plain" && -n "$big_tls" ]]; then
  ok "server-side TLS (live statistics, plaintext coexistence, streaming byte-exact)"
else
  bad "server-side TLS (enc=$enc tls_stats=$tls_stats plain=$plain plain_stats=$plain_stats tls_md5=$big_tls plain_md5=$big_plain)"
  tail -10 "$WORK/server-tls.log"
fi

fi # tls

if want diff; then

step "differential vs real PostgreSQL 18 (when installed)"
if [[ -n "${POS3QL_REFERENCE_PG_HOST:-}" || -x "${POS3QL_PGBIN:-/opt/homebrew/opt/postgresql@18/bin}/postgres" ]]; then
  if (set -o pipefail; tests/external/differential.sh 2>&1 | tee "$WORK/differential.out"); then
    ok "differential suite ($(sed -n 's/^passed: \([0-9]*\) .*/\1/p' "$WORK/differential.out") checks passed)"
  else
    bad "differential suite"
    grep -A 32 -B 2 '^FAIL:' "$WORK/differential.out" | head -80 || true
    tail -30 "$WORK/differential.out"
  fi
else
  printf '%s\n' 'SKIP: real PostgreSQL 18 not installed'
fi

fi # diff

if want spilldiff; then

step "forced-spill differential: the whole suite with a 256KiB memtable over the bucket"
ensure_psycopg_venv || exit 1
# Every corpus and sqllogictest block runs against a pos3ql whose memtable is
# three orders of magnitude under the dataset churn, so ordinary queries
# continuously spill, checkpoint (paced merges included), and read rows back
# through the cache tiers — while the reference PostgreSQL sees plain SQL.
# Pure-SQL semantics must be indistinguishable from the in-memory run.
if [[ -n "${POS3QL_REFERENCE_PG_HOST:-}" || -x "${POS3QL_PGBIN:-/opt/homebrew/opt/postgresql@18/bin}/postgres" ]]; then
  if (set -o pipefail; POS3QL_DIFF_OBJECT_STORE=on POS3QL_DIFF_MEMTABLE=256KiB POS3QL_DIFF_OBJECT_STORE_PREFIX="spilldiff-$$/" POS3QL_EXTRA_CONF="object_store_endpoint = 127.0.0.1:${S3_TEST_PORT}
object_store_bucket = ${S3_TEST_BUCKET}
object_store_region = ${S3_TEST_REGION}
object_store_access_key = ${S3_TEST_ACCESS_KEY}
object_store_secret_key = ${S3_TEST_SECRET_KEY}
wal_upload = on
wal_upload_sync = on
work_arena_bytes = 192MiB" tests/external/differential.sh 2>&1 | tee "$WORK/spilldiff.out"); then
    ok "forced-spill differential ($(sed -n 's/^passed: \([0-9]*\) .*/\1/p' "$WORK/spilldiff.out") checks passed)"
  else
    bad "forced-spill differential"
    grep -A 32 -B 2 '^FAIL:' "$WORK/spilldiff.out" | head -80 || true
    tail -30 "$WORK/spilldiff.out"
  fi
else
  printf '%s\n' 'SKIP: forced-spill differential needs real PostgreSQL 18'
fi

fi # spilldiff

step "summary"
printf 'groups: %s\n' "$SELECTED_GROUPS"
printf 'passed: %s  failed: %s\n' "$PASS" "$FAIL"
[[ $FAIL -eq 0 ]]
