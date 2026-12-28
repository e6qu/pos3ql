#!/usr/bin/env bash
# CI differential conformance: run the SQL corpora and the generative fuzzer
# against a REAL PostgreSQL and against pos3ql, and diff. Unlike
# differential.sh (which spins up its own hermetic Postgres), this expects an
# already-running PostgreSQL — a GitHub Actions `postgres:` service — reached
# via the standard PG* env vars, so it works headless on CI runners.
# Usage: bash tests/external/ci_diff.sh /absolute/path/to/pos3ql /absolute/evidence-dir
#
# Env:
#   PGHOST / PGPORT / PGUSER   PostgreSQL to diff against (default 127.0.0.1 / 5432 / postgres)
#   P3_PORT                    port pos3ql should listen on (default 15599)
#   P3_OPERATIONS_PORT         pos3ql's operations endpoint port (default 15597)
#   SLT_LIMIT                  max sqllogictest blocks per file (default 20000 = all vendored)
#   SLT_UNSUPPORTED_BUDGET     maximum unsupported blocks per shard (ratchet)
#   FUZZ_COUNT / FUZZ_SEED     generative fuzz statements / seed (default 20000 / 1)
#   FUZZ_BUDGET                allowed fuzz divergences before failing (ratchet; default 0)
#   FUZZ_UNSUPPORTED_BUDGET    allowed unsupported generated statements (default 0)
#   RUN_CORE / RUN_CORPUS / RUN_AUX / RUN_SLT / RUN_FUZZ
#                              select deterministic phase groups
#   AUXILIARY_PHASE            selected auxiliary phase (default all)
#   POSTGRES_REGRESS_SHARD(S)  selected upstream regression file slice
#   FAST_CORPUS_SHARD(S)       selected curated-corpus file slice
#   EXACT_ONLY                 exact-diagnostics fixtures to run: names or
#                              number prefixes separated by spaces (default all)
#   EXACT_SHARD(S)             selected exact-diagnostics fixture slice: the
#                              fixtures whose sorted ordinal is EXACT_SHARD
#                              modulo EXACT_SHARDS (default 0 of 1)
#   FUZZ_START                 first ordinal in the seeded fuzz sequence
#
# Gating steps (a failure fails CI): wire probe, psycopg driver, the curated
# differential SQL corpus, and the sqllogictest replay. The fuzzer is gated by
# FUZZ_BUDGET so its known edge-case divergences can be ratcheted to zero.

set -u
if [[ $# != 2 || "$1" != /* || ! -f "$1" || ! -x "$1" || "$2" != /* ]]; then
  printf '%s\n' 'usage: ci_diff.sh /absolute/path/to/executable-pos3ql /absolute/evidence-dir' >&2
  exit 2
fi
P3_BIN=$1
EVIDENCE=$2
mkdir -p "$EVIDENCE" || exit 1
cd "$(dirname "$0")/../.." || exit
EXT=tests/external
DIFFERENTIAL_TRANSACTION_CONFIG=$(< "$EXT/differential-capacities.conf") || exit 1
VENV=${POS3QL_VENV:-target/external-venv}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/pos3ql-ci-diff.XXXXXX")

PGHOST=${PGHOST:-127.0.0.1}
PGPORT=${PGPORT:-5432}
PGUSER=${PGUSER:-postgres}
export PGHOST PGPORT PGUSER
P3_PORT=${P3_PORT:-15599}
P3_OPERATIONS_PORT=${P3_OPERATIONS_PORT:-15597}
SLT_LIMIT=${SLT_LIMIT:-20000}
SLT_UNSUPPORTED_BUDGET=${SLT_UNSUPPORTED_BUDGET:-0}
FUZZ_COUNT=${FUZZ_COUNT:-20000}
FUZZ_SEED=${FUZZ_SEED:-1}
FUZZ_BUDGET=${FUZZ_BUDGET:-0}
FUZZ_UNSUPPORTED_BUDGET=${FUZZ_UNSUPPORTED_BUDGET:-0}
# Sharding, so each CI job fits a wall-clock cap while total coverage is
# preserved: the sqllogictest replay splits each file's query blocks across
# SLT_QUERY_SHARDS shards (this run does shard SLT_QUERY_SHARD, 0-based) — every
# shard runs all files and all statement/DDL blocks, only the read-only query
# blocks are divided, which balances even a single huge file. RUN_FAST /
# RUN_SLT / RUN_FUZZ gate the deterministic and two slow phases independently.
# Defaults run everything in one shard, matching the unsharded behavior.
SLT_QUERY_SHARD=${SLT_QUERY_SHARD:-0}
SLT_QUERY_SHARDS=${SLT_QUERY_SHARDS:-1}
RUN_FAST=${RUN_FAST:-1}
RUN_SLT=${RUN_SLT:-1}
RUN_FUZZ=${RUN_FUZZ:-1}
RUN_CORE=${RUN_CORE:-$RUN_FAST}
RUN_CORPUS=${RUN_CORPUS:-$RUN_FAST}
RUN_AUX=${RUN_AUX:-$RUN_FAST}
AUXILIARY_PHASE=${AUXILIARY_PHASE:-all}
POSTGRES_REGRESS_SHARD=${POSTGRES_REGRESS_SHARD:-0}
POSTGRES_REGRESS_SHARDS=${POSTGRES_REGRESS_SHARDS:-1}
FAST_CORPUS_SHARD=${FAST_CORPUS_SHARD:-0}
FAST_CORPUS_SHARDS=${FAST_CORPUS_SHARDS:-1}
FAST_CORPUS_ONLY=${FAST_CORPUS_ONLY:-}
FAST_CORPUS_EXCLUDE=${FAST_CORPUS_EXCLUDE:-}
EXACT_ONLY=${EXACT_ONLY:-}
EXACT_SHARD=${EXACT_SHARD:-0}
EXACT_SHARDS=${EXACT_SHARDS:-1}
FUZZ_START=${FUZZ_START:-0}
if ! [[ "$EXACT_SHARD" =~ ^[0-9]+$ && "$EXACT_SHARDS" =~ ^[1-9][0-9]*$ ]] \
    || (( EXACT_SHARD >= EXACT_SHARDS )); then
  echo "EXACT_SHARD must be in [0, EXACT_SHARDS)" >&2
  exit 1
fi
if ! [[ "$FAST_CORPUS_SHARD" =~ ^[0-9]+$ && "$FAST_CORPUS_SHARDS" =~ ^[1-9][0-9]*$ ]] \
    || (( FAST_CORPUS_SHARD >= FAST_CORPUS_SHARDS )); then
  echo "FAST_CORPUS_SHARD must be in [0, FAST_CORPUS_SHARDS)" >&2
  exit 1
fi
if ! [[ "$FAST_CORPUS_ONLY" =~ ^[A-Za-z0-9_]*$ \
    && "$FAST_CORPUS_EXCLUDE" =~ ^[A-Za-z0-9_]*$ ]] \
    || [[ -n "$FAST_CORPUS_ONLY" && -n "$FAST_CORPUS_EXCLUDE" ]]; then
  echo "FAST_CORPUS_ONLY and FAST_CORPUS_EXCLUDE must be safe names and cannot both be set" >&2
  exit 1
fi
if ! [[ "$EXACT_ONLY" =~ ^[A-Za-z0-9_\ ]*$ ]]; then
  echo "EXACT_ONLY must be fixture names or number prefixes separated by spaces" >&2
  exit 1
fi
case "$AUXILIARY_PHASE" in
  all|pg_regress|exact|copy|types|listen|composites) ;;
  *)
    echo "AUXILIARY_PHASE must be all, pg_regress, exact, copy, types, listen, or composites" >&2
    exit 1
    ;;
esac
if ! [[ "$POSTGRES_REGRESS_SHARD" =~ ^[0-9]+$ \
    && "$POSTGRES_REGRESS_SHARDS" =~ ^[1-9][0-9]*$ ]] \
    || (( POSTGRES_REGRESS_SHARD >= POSTGRES_REGRESS_SHARDS )); then
  echo "POSTGRES_REGRESS_SHARD must be in [0, POSTGRES_REGRESS_SHARDS)" >&2
  exit 1
fi
EXTENSION_CONTROL_ROOT=${POS3QL_EXTENSION_CONTROL_PATH:-$PWD/$EXT/extensions}
REFERENCE_EXTENSION_CONTROL_ROOT=${POS3QL_REFERENCE_EXTENSION_CONTROL_PATH:-$PWD/$EXT/extensions}
# Both servers search PostgreSQL's built-in packages first (`$system`, where
# contrib's postgres_fdw is installed), then the test packages.
EXTENSION_CONTROL_PATH="\$system:$EXTENSION_CONTROL_ROOT"
REFERENCE_EXTENSION_CONTROL_PATH="\$system:$REFERENCE_EXTENSION_CONTROL_ROOT"
# The server splits PGOPTIONS on whitespace and honours only backslash
# escapes, so quotes would become part of a value.
pgoptions_value() {
  local value=${1//\\/\\\\}
  value=${value// /\\ }
  printf '%s' "${value//$'\t'/\\$'\t'}"
}
REFERENCE_PGOPTIONS="-c timezone=UTC -c extension_control_path=$(pgoptions_value "$REFERENCE_EXTENSION_CONTROL_PATH")"

PASS=0 FAIL=0
ok()  { PASS=$((PASS+1)); echo "PASS: $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL: $1"; }

. "$EXT/liveness.sh"

cleanup() {
  local status=$?
  if (( status != 0 )); then
    mkdir -p "$EVIDENCE/diagnostics" || status=1
    local diagnostic
    for diagnostic in "$WORK"/*.pg "$WORK"/*.p3 "$WORK"/*.diff \
        "$WORK"/*.stderr "$WORK"/*.out "$WORK"/*.log; do
      [[ -f "$diagnostic" ]] || continue
      cp "$diagnostic" "$EVIDENCE/diagnostics/" || status=1
    done
  fi
  if (( status != 0 )) && [[ -f "$WORK/p3.log" ]]; then
    printf '%s\n' 'pos3ql log after differential failure:' >&2
    tail -80 "$WORK/p3.log" >&2
  fi
  [[ -n "${P3_PID:-}" ]] && kill "$P3_PID" 2>/dev/null
  rm -rf "$WORK"
  trap - EXIT
  exit "$status"
}
trap cleanup EXIT

# --- psycopg venv (the differential/fuzz scripts need it) -------------------
python3 "$EXT/python_env.py" "$VENV" || exit 1
PY="$VENV/bin/python"

if "$PY" "$EXT/result_diff.py" >/dev/null; then
  ok "differential result comparator"
else
  bad "differential result comparator"
  exit 1
fi

# This suite owns its PostgreSQL service. Clear cluster-wide roles and user
# objects so a root-cause rerun observes the same oracle as the first run.
# Keep the bootstrap public schema: catalog-reference binary values contain
# its OID, so replacing the schema would manufacture a cross-cluster mismatch.
printf '%s\n' 'Resetting the PostgreSQL oracle'
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 >/dev/null <<'SQL'
SET client_min_messages = warning;
DO $$
DECLARE extension_name text;
BEGIN
  FOR extension_name IN
    SELECT extname FROM pg_extension WHERE extname <> 'plpgsql'
  LOOP
    EXECUTE format('DROP EXTENSION %I CASCADE', extension_name);
  END LOOP;
END
$$;
DO $$
DECLARE
  object record;
  routine_identity text;
  routine_identities text[];
BEGIN
  FOR object IN
    SELECT c.relkind, c.relname
      FROM pg_class c
     WHERE c.relnamespace = 'public'::regnamespace
       AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
  LOOP
    EXECUTE format(
      'DROP %s IF EXISTS public.%I CASCADE',
      CASE object.relkind
        WHEN 'v' THEN 'VIEW'
        WHEN 'm' THEN 'MATERIALIZED VIEW'
        WHEN 'S' THEN 'SEQUENCE'
        WHEN 'f' THEN 'FOREIGN TABLE'
        ELSE 'TABLE'
      END,
      object.relname
    );
  END LOOP;
  SELECT array_agg(p.oid::regprocedure::text ORDER BY p.oid)
    INTO routine_identities
    FROM pg_proc p
   WHERE p.pronamespace = 'public'::regnamespace;
  FOREACH routine_identity IN ARRAY coalesce(routine_identities, ARRAY[]::text[])
  LOOP
    EXECUTE format('DROP ROUTINE IF EXISTS %s CASCADE', routine_identity);
  END LOOP;
  FOR object IN
    SELECT t.typname, t.typtype
      FROM pg_type t
      LEFT JOIN pg_class c ON c.oid = t.typrelid
     WHERE t.typnamespace = 'public'::regnamespace
       AND t.typelem = 0
       AND (t.typrelid = 0 OR c.relkind = 'c')
  LOOP
    EXECUTE format(
      'DROP %s IF EXISTS public.%I CASCADE',
      CASE object.typtype WHEN 'd' THEN 'DOMAIN' ELSE 'TYPE' END,
      object.typname
    );
  END LOOP;
END
$$;
DO $$
DECLARE schema_name text;
BEGIN
  FOR schema_name IN
    SELECT nspname FROM pg_namespace
     WHERE nspname <> 'public'
       AND nspname <> 'information_schema'
       AND nspname !~ '^pg_'
  LOOP
    EXECUTE format('DROP SCHEMA %I CASCADE', schema_name);
  END LOOP;
END
$$;
DO $$
DECLARE role_name text;
BEGIN
  FOR role_name IN
    SELECT rolname FROM pg_roles
     WHERE rolname <> current_user AND rolname !~ '^pg_'
  LOOP
    EXECUTE format('DROP OWNED BY %I CASCADE', role_name);
    EXECUTE format('DROP ROLE %I', role_name);
  END LOOP;
END
$$;
SQL

# --- start pos3ql (object storage off: this suite is pure SQL semantics) ----
printf 'pos3ql executable: %s\n' "$P3_BIN"
cat > "$WORK/p3.conf" <<EOF
listen_addr = 127.0.0.1:${P3_PORT}
operations_listen_addr = 127.0.0.1:${P3_OPERATIONS_PORT}
operations_max_connections = 2
data_dir = ${WORK}/p3data
query_workspace_slots = 4
max_sql_workers = 4
sql_workers = 3
object_store = off
log_format = text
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
max_value_indexes = 64
max_prepared_transactions = 8
${DIFFERENTIAL_TRANSACTION_CONFIG}
memtable_bytes = 256MiB
extension_control_path = ${EXTENSION_CONTROL_PATH}
EOF
printf '%s\n' 'Starting pos3ql'
: > "$WORK/p3.log"
"$P3_BIN" --config "$WORK/p3.conf" >> "$WORK/p3.log" 2>&1 &
P3_PID=$!

# A query's output, with a failure marker appended when psql fails, so a
# server that errors where another returns rows (or both error) is never
# mistaken for a match: the marker carries the server's first error line.
capture() { # psql command...
  local output status errors
  errors=$(mktemp "$WORK/capture.XXXXXX")
  output=$("$@" 2>"$errors")
  status=$?
  printf '%s' "$output"
  if (( status != 0 )); then
    printf '\n<psql failed (%s): %s>' "$status" "$(grep -m1 -E 'ERROR:|FATAL:' "$errors")"
  fi
  rm -f "$errors"
}
capture_failed() { # captured output
  [[ "$1" == *'<psql failed ('* ]]
}

wait_up() { # host port
  for _ in $(seq 1 100); do
    psql -h "$1" -p "$2" -U "$PGUSER" -d postgres -tAc "SELECT 1" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  return 1
}
wait_p3() {
  for _ in $(seq 1 100); do
    if ! server_alive "$P3_PID"; then
      echo "pos3ql process $P3_PID exited during startup"
      tail -40 "$WORK/p3.log"
      return 1
    fi
    # The listener binds before recovery. A startup SQL probe can otherwise
    # connect and block beyond the polling loop's entire deadline.
    if grep -q '^startup complete:.*accepting connections$' "$WORK/p3.log" \
      && psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -tAc "SELECT 1" \
        >/dev/null 2>&1; then
      printf '%s\n' 'pos3ql startup complete; SQL probe passed'
      return 0
    fi
    sleep 0.1
  done
  return 1
}
wait_up "$PGHOST" "$PGPORT" || { echo "PostgreSQL not reachable on $PGHOST:$PGPORT"; exit 1; }
wait_p3 || { echo "pos3ql not reachable on 127.0.0.1:$P3_PORT"; exit 1; }
echo "reference: $(psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -tAc 'SHOW server_version')"
# pos3ql publishes logical changes from every write. A reference below
# `wal_level = logical` warns on CREATE PUBLICATION, and the corpora compare
# warnings, so the oracle must run at pos3ql's level.
reference_wal_level=$(psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -tAc 'SHOW wal_level' 2>&1)
if [[ "$reference_wal_level" != logical ]]; then
  printf 'FAIL: the PostgreSQL reference must run with wal_level = logical (found %s)\n' \
    "$reference_wal_level"
  exit 1
fi

restart_p3() {
  kill "$P3_PID" 2>/dev/null
  wait "$P3_PID" 2>/dev/null
  : > "$WORK/p3.log"
  "$P3_BIN" --config "$WORK/p3.conf" >> "$WORK/p3.log" 2>&1 &
  P3_PID=$!
  wait_p3 && return 0
  echo "pos3ql did not restart on 127.0.0.1:$P3_PORT"
  return 1
}

restart_p3_fresh() {
  kill "$P3_PID" 2>/dev/null
  wait "$P3_PID" 2>/dev/null
  rm -rf "${WORK}/p3data"
  : > "$WORK/p3.log"
  "$P3_BIN" --config "$WORK/p3.conf" >> "$WORK/p3.log" 2>&1 &
  P3_PID=$!
  wait_p3 && return 0
  echo "pos3ql did not restart on 127.0.0.1:$P3_PORT"
  return 1
}

if [[ "$RUN_CORE" == 1 ]]; then
# --- raw wire-protocol probes ----------------------------------------------
echo "=== wire protocol probes ==="
if POS3QL_PORT=$P3_PORT POS3QL_EXTENSION_WIRE=1 \
  python3 "$EXT/wire_probe.py" > "$WORK/wire.out" 2>&1; then
  ok "wire probes"
else bad "wire probes"; cat "$WORK/wire.out"; fi

# --- stalled result clients (raw sockets plus a concurrent psycopg session) --
restart_p3_fresh || exit 1
echo "=== stalled result clients (real PostgreSQL vs pos3ql) ==="
if "$PY" "$EXT/result_streams.py" --host 127.0.0.1 --p3 "$P3_PORT" \
  --pg "$PGPORT" --user "$PGUSER" --storage-mode local \
  --operations "127.0.0.1:${P3_OPERATIONS_PORT}" > "$WORK/result_streams.out" 2>&1; then
  ok "stalled result clients"
else bad "stalled result clients"; cat "$WORK/result_streams.out"; fi

# --- SQL cursor execution timing: the PostgreSQL reference, then pos3ql ---
echo "=== SQL cursor execution (real PostgreSQL vs pos3ql) ==="
if "$PY" "$EXT/cursor_execution.py" --host "$PGHOST" --port "$PGPORT" \
  --user "$PGUSER" --database postgres --output "$WORK/cursor-pg.json" \
  > "$WORK/cursor_execution.out" 2>&1; then
  ok "SQL cursor execution reference"
else bad "SQL cursor execution reference"; cat "$WORK/cursor_execution.out"; fi
restart_p3_fresh || exit 1
if "$PY" "$EXT/cursor_execution.py" --host 127.0.0.1 --port "$P3_PORT" \
  --user "$PGUSER" --database postgres --output "$WORK/cursor-p3.json" \
  > "$WORK/cursor_execution_p3.out" 2>&1; then
  ok "SQL cursor execution pos3ql"
else bad "SQL cursor execution pos3ql"; cat "$WORK/cursor_execution_p3.out"; fi

# --- psycopg driver (extended protocol, binary params) ---------------------
restart_p3_fresh || exit 1
echo "=== psycopg driver ==="
if POS3QL_PORT=$P3_PORT "$PY" - <<EOF > "$WORK/driver.out" 2>&1
import sys
sys.argv = ["driver_test.py"]
src = open("$EXT/driver_test.py").read().replace("port=5433", "port=$P3_PORT")
exec(compile(src, "driver_test.py", "exec"))
EOF
then ok "psycopg driver"; else bad "psycopg driver"; cat "$WORK/driver.out"; fi

# --- architecture-excluded native hooks reject before catalog publication --
native_boundary_output=$(psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -Atq -v VERBOSITY=verbose 2>&1 <<'SQL'
CREATE OR REPLACE TRANSFORM FOR integer LANGUAGE plpgsql
  (TO SQL WITH FUNCTION pg_catalog.int4recv(internal),
   FROM SQL WITH FUNCTION pg_catalog.int4recv(internal));
DROP TRANSFORM IF EXISTS FOR integer LANGUAGE plpgsql;
CREATE FUNCTION native_window(integer) RETURNS integer LANGUAGE sql WINDOW RETURN $1;
CREATE FUNCTION transformed(integer) RETURNS integer LANGUAGE sql
  TRANSFORM FOR TYPE integer RETURN $1;
CREATE FUNCTION supported(integer) RETURNS integer LANGUAGE sql
  SUPPORT pg_catalog.array_unnest_support RETURN $1;
CREATE FUNCTION linked(integer) RETURNS integer LANGUAGE c
  AS 'untrusted-library', 'entrypoint';
CREATE TRUSTED PROCEDURAL LANGUAGE native_language
  HANDLER pg_catalog.plpgsql_call_handler;
CREATE LANGUAGE handlerless_language;
ALTER LANGUAGE plpgsql RENAME TO mutated_language;
DROP LANGUAGE IF EXISTS plpgsql CASCADE;
LOAD 'untrusted-library';
SELECT 'CATALOG|' || count(*) FROM pg_proc
 WHERE proname IN ('native_window', 'transformed', 'supported', 'linked');
SELECT 'CATALOG|' || count(*) FROM pg_language
 WHERE lanname IN ('native_language', 'handlerless_language', 'mutated_language');
SQL
)
native_boundary_status=$?
native_boundary_errors=$(printf '%s\n' "$native_boundary_output" | grep -c 'ERROR:  0A000:')
native_boundary_catalog=$(printf '%s\n' "$native_boundary_output" | grep '^CATALOG|' || true)
if [[ $native_boundary_status -eq 0 && $native_boundary_errors -eq 11 \
      && "$native_boundary_catalog" == $'CATALOG|0\nCATALOG|0' ]]; then
  ok "native hook DDL has explicit catalog-atomic architecture boundaries"
else
  bad "native hook DDL rejection boundary"
  printf '%s\n' "$native_boundary_output"
fi

# --- postgres_fdw scan/import, typed values, driver Bind, and restart -------
restart_p3_fresh || exit 1
echo "=== PostgreSQL foreign-data vertical slice ==="
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 -q -c 'CREATE EXTENSION IF NOT EXISTS postgres_fdw' \
  > "$WORK/foreign_extension.out" 2>&1
cat > "$WORK/foreign_catalog.sql" <<'SQL'
SET client_min_messages = warning;
CREATE EXTENSION IF NOT EXISTS postgres_fdw;
CREATE FOREIGN DATA WRAPPER pos3ql_catalog_fdw
  HANDLER postgres_fdw_handler VALIDATOR postgres_fdw_validator;
CREATE SERVER pos3ql_catalog_a TYPE 'postgresql' VERSION '18'
  FOREIGN DATA WRAPPER pos3ql_catalog_fdw OPTIONS (host '127.0.0.1', port '5432');
CREATE SERVER pos3ql_catalog_b FOREIGN DATA WRAPPER pos3ql_catalog_fdw
  OPTIONS (host '127.0.0.2');
CREATE USER MAPPING FOR CURRENT_USER SERVER pos3ql_catalog_a OPTIONS (user 'before');
CREATE USER MAPPING FOR CURRENT_USER SERVER pos3ql_catalog_b OPTIONS (user 'second');
CREATE FOREIGN TABLE pos3ql_catalog_foreign (
  id integer OPTIONS (column_name 'remote_id'), label text
) SERVER pos3ql_catalog_a OPTIONS (schema_name 'public', table_name 'source');
BEGIN;
SAVEPOINT before_foreign_change;
ALTER FOREIGN DATA WRAPPER pos3ql_catalog_fdw NO HANDLER;
ALTER SERVER pos3ql_catalog_a VERSION 'changed';
ALTER USER MAPPING FOR CURRENT_USER SERVER pos3ql_catalog_a OPTIONS (SET user 'after');
ALTER FOREIGN TABLE pos3ql_catalog_foreign OPTIONS (SET table_name 'changed');
ROLLBACK TO SAVEPOINT before_foreign_change;
COMMIT;
SELECT w.fdwname, w.fdwhandler <> 0, s.srvname, s.srvversion,
       u.umoptions::text, f.ftoptions::text, a.attfdwoptions::text
  FROM pg_foreign_data_wrapper w
  JOIN pg_foreign_server s ON s.srvfdw = w.oid
  JOIN pg_user_mapping u ON u.umserver = s.oid
  JOIN pg_foreign_table f ON f.ftserver = s.oid
  JOIN pg_attribute a ON a.attrelid = f.ftrelid AND a.attname = 'id'
 WHERE w.fdwname = 'pos3ql_catalog_fdw';
ALTER SERVER pos3ql_catalog_a RENAME TO pos3ql_catalog_a_renamed;
ALTER FOREIGN DATA WRAPPER pos3ql_catalog_fdw RENAME TO pos3ql_catalog_fdw_renamed;
SELECT w.fdwname, s.srvname
  FROM pg_foreign_table f JOIN pg_foreign_server s ON s.oid = f.ftserver
  JOIN pg_foreign_data_wrapper w ON w.oid = s.srvfdw;
DROP SERVER pos3ql_catalog_a_renamed CASCADE;
DROP FOREIGN DATA WRAPPER pos3ql_catalog_fdw_renamed CASCADE;
SELECT count(*) FROM pg_foreign_data_wrapper WHERE fdwname LIKE 'pos3ql_catalog_%';
SQL
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -Atq \
  -v ON_ERROR_STOP=1 -f "$WORK/foreign_catalog.sql" \
  > "$WORK/foreign_catalog_reference.out" 2>&1
foreign_catalog_reference_status=$?
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -Atq \
  -v ON_ERROR_STOP=1 -f "$WORK/foreign_catalog.sql" \
  > "$WORK/foreign_catalog_pos3ql.out" 2>&1
foreign_catalog_pos3ql_status=$?
if [[ $foreign_catalog_reference_status -eq 0 && $foreign_catalog_pos3ql_status -eq 0 ]] \
  && cmp -s "$WORK/foreign_catalog_reference.out" "$WORK/foreign_catalog_pos3ql.out"; then
  ok "foreign-data DDL, catalogs, savepoints and dependency cascades match PostgreSQL"
else
  bad "foreign-data catalog lifecycle"
  diff -u "$WORK/foreign_catalog_reference.out" "$WORK/foreign_catalog_pos3ql.out" || true
fi
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 > "$WORK/foreign_reference.out" 2>&1 <<'SQL'
DROP TABLE IF EXISTS public.pos3ql_fdw_source CASCADE;
DROP TYPE IF EXISTS public.pos3ql_fdw_pair CASCADE;
CREATE TYPE public.pos3ql_fdw_pair AS (code integer, label text);
CREATE TABLE public.pos3ql_fdw_source (
  id integer,
  scores integer[],
  pair public.pos3ql_fdw_pair,
  note text
);
INSERT INTO public.pos3ql_fdw_source VALUES
  (2, ARRAY[3,4], ROW(20,'two')::public.pos3ql_fdw_pair, 'second'),
  (1, ARRAY[1,2], ROW(10,'one')::public.pos3ql_fdw_pair, 'first'),
  (3, ARRAY[5,NULL], ROW(30,NULL)::public.pos3ql_fdw_pair, NULL);
SQL
foreign_reference_status=$?
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 > "$WORK/foreign_pos3ql.out" 2>&1 <<SQL
CREATE TYPE public.pos3ql_fdw_pair AS (code integer, label text);
CREATE EXTENSION IF NOT EXISTS postgres_fdw;
CREATE SERVER reference_server FOREIGN DATA WRAPPER postgres_fdw
  OPTIONS (host '$PGHOST', port '$PGPORT', dbname 'postgres', sslmode 'disable');
CREATE USER MAPPING FOR CURRENT_USER SERVER reference_server OPTIONS (user '$PGUSER');
IMPORT FOREIGN SCHEMA public LIMIT TO (pos3ql_fdw_source)
  FROM SERVER reference_server INTO public;
SQL
foreign_pos3ql_status=$?
foreign_reference=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
  -X -At -F '|' -v ON_ERROR_STOP=1 \
  -c "SELECT id,scores::text,pair::text,note FROM pos3ql_fdw_source ORDER BY id")
foreign_pos3ql=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -At -F '|' -v ON_ERROR_STOP=1 \
  -c "SELECT id,scores::text,pair::text,note FROM pos3ql_fdw_source ORDER BY id")
if [[ $foreign_reference_status -eq 0 && $foreign_pos3ql_status -eq 0 ]] \
    && ! capture_failed "$foreign_reference" && ! capture_failed "$foreign_pos3ql" \
    && [[ "$foreign_pos3ql" == "$foreign_reference" ]]; then
  ok "foreign schema import and typed scan match PostgreSQL"
else
  bad "foreign schema import and typed scan"
  cat "$WORK/foreign_reference.out" "$WORK/foreign_pos3ql.out"
  printf 'reference:\n%s\npos3ql:\n%s\n' "$foreign_reference" "$foreign_pos3ql"
fi
if P3_PORT="$P3_PORT" "$PY" - <<'PY' > "$WORK/foreign_driver.out" 2>&1
import os
import psycopg

with psycopg.connect(host="127.0.0.1", port=int(os.environ["P3_PORT"]),
                     user="postgres", dbname="postgres") as connection:
    with connection.cursor(binary=True) as cursor:
        cursor.execute(
            "SELECT id,scores FROM pos3ql_fdw_source WHERE id >= %s ORDER BY id",
            (2,),
        )
        assert cursor.fetchall() == [(2, [3, 4]), (3, [5, None])]
PY
then
  ok "foreign scan accepts extended-protocol Bind and binary Result"
else
  bad "foreign scan driver behavior"
  cat "$WORK/foreign_driver.out"
fi
foreign_session_pool=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -Atq -v ON_ERROR_STOP=1 <<SQL
CREATE SERVER reference_server_second FOREIGN DATA WRAPPER postgres_fdw
  OPTIONS (host '$PGHOST', port '$PGPORT', dbname 'postgres', sslmode 'disable',
           application_name 'pos3ql-second');
CREATE USER MAPPING FOR CURRENT_USER SERVER reference_server_second
  OPTIONS (user '$PGUSER');
CREATE FOREIGN TABLE pos3ql_fdw_source_second (
  id integer,
  scores integer[],
  pair public.pos3ql_fdw_pair,
  note text
) SERVER reference_server_second
  OPTIONS (schema_name 'public', table_name 'pos3ql_fdw_source');
BEGIN;
SELECT count(*) FROM pos3ql_fdw_source;
SELECT count(*) FROM pos3ql_fdw_source_second;
SAVEPOINT both_foreign_sessions;
INSERT INTO pos3ql_fdw_source (id, scores, pair, note)
  VALUES (1001, ARRAY[1], ROW(1,'first')::public.pos3ql_fdw_pair, 'first');
INSERT INTO pos3ql_fdw_source_second (id, scores, pair, note)
  VALUES (1002, ARRAY[2], ROW(2,'second')::public.pos3ql_fdw_pair, 'second');
ROLLBACK TO SAVEPOINT both_foreign_sessions;
COMMIT;
SELECT count(*) FROM pos3ql_fdw_source WHERE id >= 1000;
DROP FOREIGN TABLE pos3ql_fdw_source_second;
DROP SERVER reference_server_second CASCADE;
SQL
)
if [[ "$foreign_session_pool" == $'3\n3\n0' ]]; then
  ok "foreign session pool isolates endpoints and broadcasts savepoint state"
else
  bad "foreign session pool transaction behavior"
  printf 'pos3ql:\n%s\n' "$foreign_session_pool"
fi
foreign_mutation=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -Atq -v ON_ERROR_STOP=1 <<'SQL'
BEGIN;
INSERT INTO pos3ql_fdw_source (id, scores, pair, note)
  VALUES (4, ARRAY[7,8], ROW(40,'four')::public.pos3ql_fdw_pair, 'quote '' is data')
  RETURNING id, pair::text, note;
SAVEPOINT discard_foreign_insert;
INSERT INTO pos3ql_fdw_source (id, scores, pair, note)
  VALUES (5, ARRAY[9], ROW(50,'discard')::public.pos3ql_fdw_pair, 'discard');
ROLLBACK TO SAVEPOINT discard_foreign_insert;
UPDATE pos3ql_fdw_source
  SET note = note || ' updated'
  WHERE id = 4
  RETURNING id, note;
SAVEPOINT discard_foreign_delete;
DELETE FROM pos3ql_fdw_source WHERE id = 4 RETURNING id, note;
ROLLBACK TO SAVEPOINT discard_foreign_delete;
COMMIT;
SELECT id, pair::text, note FROM pos3ql_fdw_source WHERE id >= 4 ORDER BY id;
SQL
)
foreign_mutation_reference=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
  -X -Atq -F '|' -v ON_ERROR_STOP=1 \
  -c "SELECT id, pair::text, note FROM public.pos3ql_fdw_source WHERE id >= 4 ORDER BY id")
if [[ "$foreign_mutation" == $'4|(40,four)|quote \' is data\n4|quote \' is data updated\n4|quote \' is data updated\n4|(40,four)|quote \' is data updated' \
      && "$foreign_mutation_reference" == $'4|(40,four)|quote \' is data updated' ]]; then
  ok "foreign INSERT, UPDATE and DELETE use Bind, RETURNING, commit and savepoint boundaries"
else
  bad "foreign mutation transaction behavior"
  printf 'pos3ql:\n%s\nreference:\n%s\n' "$foreign_mutation" "$foreign_mutation_reference"
fi
# A remote error keeps its DETAIL, HINT and CONTEXT. The reference runs the
# same statements through its own postgres_fdw loopback server.
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -q -v ON_ERROR_STOP=1 \
  > "$WORK/foreign_errors_setup.out" 2>&1 <<SQL
DROP SCHEMA IF EXISTS pos3ql_fdw_loop CASCADE;
DROP SERVER IF EXISTS pos3ql_fdw_loopback CASCADE;
DROP TABLE IF EXISTS public.pos3ql_fdw_checked, public.pos3ql_fdw_raising;
DROP FUNCTION IF EXISTS public.pos3ql_fdw_raise();
CREATE TABLE public.pos3ql_fdw_checked (id integer PRIMARY KEY, note text CHECK (note <> 'bad'));
INSERT INTO public.pos3ql_fdw_checked VALUES (1, 'one');
CREATE FUNCTION public.pos3ql_fdw_raise() RETURNS trigger LANGUAGE plpgsql AS
  \$\$ BEGIN RAISE EXCEPTION 'refused' USING DETAIL = 'remote detail', HINT = 'remote hint'; END \$\$;
CREATE TABLE public.pos3ql_fdw_raising (id integer);
CREATE TRIGGER refuse BEFORE INSERT ON public.pos3ql_fdw_raising
  FOR EACH ROW EXECUTE FUNCTION public.pos3ql_fdw_raise();
CREATE EXTENSION IF NOT EXISTS postgres_fdw;
CREATE SERVER pos3ql_fdw_loopback FOREIGN DATA WRAPPER postgres_fdw
  OPTIONS (host '$PGHOST', port '$PGPORT', dbname 'postgres');
CREATE USER MAPPING FOR CURRENT_USER SERVER pos3ql_fdw_loopback OPTIONS (user '$PGUSER');
CREATE SCHEMA pos3ql_fdw_loop;
IMPORT FOREIGN SCHEMA public LIMIT TO (pos3ql_fdw_checked, pos3ql_fdw_raising)
  FROM SERVER pos3ql_fdw_loopback INTO pos3ql_fdw_loop;
SQL
foreign_errors_setup_status=$?
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -q -v ON_ERROR_STOP=1 \
  >> "$WORK/foreign_errors_setup.out" 2>&1 <<'SQL'
CREATE SCHEMA pos3ql_fdw_loop;
IMPORT FOREIGN SCHEMA public LIMIT TO (pos3ql_fdw_checked, pos3ql_fdw_raising)
  FROM SERVER reference_server INTO pos3ql_fdw_loop;
SQL
foreign_errors_setup_status=$((foreign_errors_setup_status + $?))
for side in reference pos3ql; do
  if [[ $side == reference ]]; then host=$PGHOST port=$PGPORT; else host=127.0.0.1 port=$P3_PORT; fi
  psql -h "$host" -p "$port" -U "$PGUSER" -d postgres -X -q -v VERBOSITY=verbose \
    > "$WORK/foreign_errors_$side.out" 2>&1 <<'SQL'
INSERT INTO pos3ql_fdw_loop.pos3ql_fdw_checked VALUES (1, 'duplicate');
INSERT INTO pos3ql_fdw_loop.pos3ql_fdw_checked VALUES (2, 'bad');
INSERT INTO pos3ql_fdw_loop.pos3ql_fdw_raising VALUES (1);
SELECT id, note FROM pos3ql_fdw_loop.pos3ql_fdw_checked ORDER BY id;
SQL
done
# Every line but the source location must match, the remote command
# postgres_fdw reports included.
if [[ $foreign_errors_setup_status -eq 0 ]] \
  && diff -u <(grep -Ev '^LOCATION:' "$WORK/foreign_errors_reference.out") \
             <(grep -Ev '^LOCATION:' "$WORK/foreign_errors_pos3ql.out") \
  && grep -q '^DETAIL:  remote detail' "$WORK/foreign_errors_pos3ql.out" \
  && grep -q '^CONTEXT:  PL/pgSQL function public.pos3ql_fdw_raise() line 1 at RAISE' \
       "$WORK/foreign_errors_pos3ql.out"; then
  ok "foreign server errors keep their DETAIL, HINT and CONTEXT"
else
  bad "foreign server error fields"
  cat "$WORK/foreign_errors_setup.out" "$WORK/foreign_errors_reference.out" "$WORK/foreign_errors_pos3ql.out"
fi
# postgres_fdw's connection cache, cursor scans, INSERT text and batches:
# PostgreSQL's own postgres_fdw loopback and pos3ql reach the same remote
# tables on the reference server, each run after a fresh remote setup.
for side in reference pos3ql; do
  if [[ $side == reference ]]; then host=$PGHOST port=$PGPORT; else host=127.0.0.1 port=$P3_PORT; fi
  psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -q -v ON_ERROR_STOP=1 \
    -f "$EXT/foreign-connection-cache-remote.sql" > "$WORK/foreign_cache_setup_$side.out" 2>&1 \
    || echo "remote setup failed" >> "$WORK/foreign_cache_$side.out"
  psql -h "$host" -p "$port" -U "$PGUSER" -d postgres -X -v VERBOSITY=verbose \
    -v fdw_host="$PGHOST" -v fdw_port="$PGPORT" -v fdw_user="$PGUSER" \
    -f "$EXT/foreign-connection-cache.sql" >> "$WORK/foreign_cache_$side.out" 2>&1
done
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -q \
  -c 'DROP SCHEMA fdw_cache_remote CASCADE' > /dev/null 2>&1
if diff -u <(grep -Ev '^LOCATION:' "$WORK/foreign_cache_reference.out") \
           <(grep -Ev '^LOCATION:' "$WORK/foreign_cache_pos3ql.out") \
  && grep -q 'remote SQL command: COMMIT TRANSACTION' "$WORK/foreign_cache_pos3ql.out" \
  && ! grep -q 'remote setup failed' "$WORK/foreign_cache_reference.out"; then
  ok "postgres_fdw connection cache, cursors, INSERT text and batches match PostgreSQL"
else
  bad "postgres_fdw connection cache, cursors, INSERT text and batches"
fi
# postgres_fdw's pushed-down scans, direct and row-by-row UPDATE/DELETE,
# their EXPLAIN VERBOSE plans and COMMIT PREPARED invalidation, against
# PostgreSQL's own loopback. The script's second client (`\!`) reaches the
# side under test through PGHOST/PGPORT.
for side in reference pos3ql; do
  if [[ $side == reference ]]; then host=$PGHOST port=$PGPORT; else host=127.0.0.1 port=$P3_PORT; fi
  psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -q -v ON_ERROR_STOP=1 \
    -f "$EXT/foreign-pushdown-remote.sql" > "$WORK/foreign_pushdown_setup_$side.out" 2>&1 \
    || echo "remote setup failed" >> "$WORK/foreign_pushdown_$side.out"
  PGHOST=$host PGPORT=$port psql -h "$host" -p "$port" -U "$PGUSER" -d postgres -X \
    -v VERBOSITY=verbose -v fdw_host="$PGHOST" -v fdw_port="$PGPORT" -v fdw_user="$PGUSER" \
    -f "$EXT/foreign-pushdown.sql" >> "$WORK/foreign_pushdown_$side.out" 2>&1
done
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -q \
  -c 'DROP SCHEMA fdw_push_remote CASCADE' > /dev/null 2>&1
if diff -u <(grep -Ev '^LOCATION:' "$WORK/foreign_pushdown_reference.out") \
           <(grep -Ev '^LOCATION:' "$WORK/foreign_pushdown_pos3ql.out") \
  && grep -q 'Remote SQL: UPDATE fdw_push_remote.t SET q = (q + 1) WHERE ((id = 3))' \
       "$WORK/foreign_pushdown_pos3ql.out" \
  && grep -q '^ fdw_prepared$' "$WORK/foreign_pushdown_pos3ql.out" \
  && ! grep -q 'remote setup failed' "$WORK/foreign_pushdown_reference.out"; then
  ok "postgres_fdw pushdown, direct modification and EXPLAIN VERBOSE match PostgreSQL"
else
  bad "postgres_fdw pushdown, direct modification and EXPLAIN VERBOSE"
fi
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -Atq -F '|' \
  -v ON_ERROR_STOP=1 -f "$EXT/foreign-procedural-subtransactions.sql" \
  > "$WORK/foreign_subtransaction_reference.out" 2>&1
foreign_subtransaction_reference_status=$?
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -Atq -F '|' \
  -v ON_ERROR_STOP=1 -f "$EXT/foreign-procedural-subtransactions.sql" \
  > "$WORK/foreign_subtransaction_pos3ql.out" 2>&1
foreign_subtransaction_pos3ql_status=$?
if [[ $foreign_subtransaction_reference_status -eq 0 && $foreign_subtransaction_pos3ql_status -eq 0 ]] \
  && diff -u "$WORK/foreign_subtransaction_reference.out" "$WORK/foreign_subtransaction_pos3ql.out" \
  && [[ "$(cat "$WORK/foreign_subtransaction_reference.out")" == $'1002|kept handler\n0' ]]; then
  ok "procedural catches mirror first-use and nested foreign savepoints"
else
  bad "foreign procedural subtransaction cleanup"
  cat "$WORK/foreign_subtransaction_reference.out" "$WORK/foreign_subtransaction_pos3ql.out"
fi
# The same remote table is a plain partition in PostgreSQL and a foreign
# partition in pos3ql.
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -q -v ON_ERROR_STOP=1 \
  -c 'DROP TABLE IF EXISTS public.pos3ql_fdw_mixed' \
  -c 'CREATE TABLE public.pos3ql_fdw_mixed (id integer, note text)' \
  > "$WORK/foreign_mixed_setup.out" 2>&1
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -q -v ON_ERROR_STOP=1 \
  -c 'IMPORT FOREIGN SCHEMA public LIMIT TO (pos3ql_fdw_mixed) FROM SERVER reference_server INTO public' \
  >> "$WORK/foreign_mixed_setup.out" 2>&1
for side in reference pos3ql; do
  if [[ $side == reference ]]; then host=$PGHOST port=$PGPORT; else host=127.0.0.1 port=$P3_PORT; fi
  psql -h "$host" -p "$port" -U "$PGUSER" -d postgres -X -Atq -F '|' \
    -v ON_ERROR_STOP=1 -f "$EXT/foreign-row-progress.sql" \
    > "$WORK/foreign_row_progress_$side.out" 2>&1 || echo "status $?" >> "$WORK/foreign_row_progress_$side.out"
done
# The reference must run the whole script: no error and no failed status.
if diff -u "$WORK/foreign_row_progress_reference.out" "$WORK/foreign_row_progress_pos3ql.out" \
  && ! grep -Eq '^(status |psql:.*ERROR)' "$WORK/foreign_row_progress_reference.out"; then
  ok "foreign writes keep changed rows across routine calls"
else
  bad "foreign write row progress"
fi
# PostgreSQL refuses MERGE when a result relation is a foreign partition.
foreign_mixed_merge=$(psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -q 2>&1 <<'SQL'
BEGIN;
CREATE TABLE fdw_merge_parent (id integer, note text) PARTITION BY RANGE (id);
ALTER TABLE fdw_merge_parent ATTACH PARTITION pos3ql_fdw_mixed FOR VALUES FROM (0) TO (2000);
MERGE INTO fdw_merge_parent USING (VALUES (1)) v(x) ON id = x
  WHEN MATCHED THEN UPDATE SET note = 'm';
ROLLBACK;
SQL
)
if [[ "$foreign_mixed_merge" == *'ERROR:  cannot execute MERGE on relation "pos3ql_fdw_mixed"'*'DETAIL:  This operation is not supported for foreign tables.'* ]]; then
  ok "MERGE over a foreign partition fails as in PostgreSQL"
else
  bad "MERGE over a foreign partition"
  printf '%s\n' "$foreign_mixed_merge"
fi
# PostgreSQL refuses MERGE into a foreign table and a transition table on
# a foreign table's trigger. Both sides run them on a foreign table.
for side in reference pos3ql; do
  if [[ $side == reference ]]; then host=$PGHOST port=$PGPORT; else host=127.0.0.1 port=$P3_PORT; fi
  psql -h "$host" -p "$port" -U "$PGUSER" -d postgres -X -q -v VERBOSITY=verbose \
    > "$WORK/foreign_refusals_$side.out" 2>&1 <<'SQL'
MERGE INTO pos3ql_fdw_loop.pos3ql_fdw_checked AS target
USING (VALUES (1, 'merged')) AS source(id, note) ON target.id = source.id
WHEN MATCHED THEN UPDATE SET note = source.note;
CREATE FUNCTION pos3ql_fdw_refused_audit() RETURNS trigger LANGUAGE plpgsql
  AS $$ BEGIN RETURN NULL; END $$;
CREATE TRIGGER refused_audit AFTER INSERT ON pos3ql_fdw_loop.pos3ql_fdw_checked
  REFERENCING NEW TABLE AS new_rows
  FOR EACH STATEMENT EXECUTE FUNCTION pos3ql_fdw_refused_audit();
DROP FUNCTION pos3ql_fdw_refused_audit();
SQL
done
if diff -u <(grep -Ev '^LOCATION:' "$WORK/foreign_refusals_reference.out") \
           <(grep -Ev '^LOCATION:' "$WORK/foreign_refusals_pos3ql.out") \
  && grep -q 'cannot execute MERGE on relation' "$WORK/foreign_refusals_pos3ql.out"; then
  ok "foreign MERGE and transition tables are refused as in PostgreSQL"
else
  bad "foreign MERGE and transition table refusals"
fi
if printf '6\tCOPY from pos3ql\n' | psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -v ON_ERROR_STOP=1 -c 'COPY pos3ql_fdw_source (id, note) FROM STDIN' \
  > "$WORK/foreign_copy_in.out" 2>&1; then
  foreign_copy=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
    -X -Atq -v ON_ERROR_STOP=1 -c 'COPY (SELECT id, note FROM pos3ql_fdw_source ORDER BY id) TO STDOUT')
  foreign_copy_reference=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
    -X -Atq -v ON_ERROR_STOP=1 -c 'COPY (SELECT id, note FROM public.pos3ql_fdw_source ORDER BY id) TO STDOUT')
  if ! capture_failed "$foreign_copy" && ! capture_failed "$foreign_copy_reference" \
    && [[ "$foreign_copy" == "$foreign_copy_reference" ]]; then
    ok "foreign COPY FROM and query-form export keep remote rows and text framing"
  else
    bad "foreign COPY row parity"
    printf 'pos3ql:\n%s\nreference:\n%s\n' "$foreign_copy" "$foreign_copy_reference"
  fi
else
  bad "foreign COPY FROM"
  cat "$WORK/foreign_copy_in.out"
fi
if P3_PORT="$P3_PORT" PGHOST="$PGHOST" PGPORT="$PGPORT" PGUSER="$PGUSER" "$PY" - <<'PY' \
  > "$WORK/foreign_copy_binary.out" 2>&1
import os
import psycopg

p3 = dict(host="127.0.0.1", port=int(os.environ["P3_PORT"]),
          user=os.environ["PGUSER"], dbname="postgres")
reference = dict(host=os.environ["PGHOST"], port=int(os.environ["PGPORT"]),
                 user=os.environ["PGUSER"], dbname="postgres")

with psycopg.connect(**p3) as connection:
    with connection.cursor() as cursor:
        with cursor.copy("COPY pos3ql_fdw_source (id, note) FROM STDIN WITH (FORMAT BINARY)") as copy:
            copy.set_types(["int4", "text"])
            copy.write_row((7, "binary COPY"))

def copy_bytes(connection_info):
    with psycopg.connect(**connection_info) as connection:
        with connection.cursor() as cursor:
            with cursor.copy("COPY (SELECT id, note FROM public.pos3ql_fdw_source ORDER BY id) TO STDOUT WITH (FORMAT BINARY)") as copy:
                return b"".join(bytes(part) for part in iter(copy.read, b""))

assert copy_bytes(p3) == copy_bytes(reference)

with psycopg.connect(**reference, autocommit=True) as connection:
    with connection.cursor() as cursor:
        cursor.execute("CREATE FOREIGN DATA WRAPPER copy_export_oracle")
        cursor.execute("CREATE SERVER copy_export_oracle FOREIGN DATA WRAPPER copy_export_oracle")
        cursor.execute("CREATE FOREIGN TABLE copy_export_oracle (id integer, note text) SERVER copy_export_oracle")
    try:
        for settings, table in [(reference, "copy_export_oracle"), (p3, "public.pos3ql_fdw_source")]:
            with psycopg.connect(**settings, autocommit=True) as target:
                with target.cursor() as cursor:
                    try:
                        with cursor.copy("COPY " + table + " TO STDOUT") as copy:
                            for _ in copy:
                                pass
                    except psycopg.Error as error:
                        assert error.sqlstate == "42809", (table, error.sqlstate)
                    else:
                        raise AssertionError((table, "foreign table-form export was accepted"))
    finally:
        with connection.cursor() as cursor:
            cursor.execute("DROP FOREIGN TABLE copy_export_oracle")
            cursor.execute("DROP SERVER copy_export_oracle")
            cursor.execute("DROP FOREIGN DATA WRAPPER copy_export_oracle")
PY
then
  ok "foreign binary query export and table-form rejection match PostgreSQL"
else
  bad "foreign binary COPY framing"
  cat "$WORK/foreign_copy_binary.out"
fi
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 > "$WORK/foreign_privilege_setup.out" 2>&1 <<SQL
CREATE ROLE pos3ql_fdw_reader;
CREATE ROLE pos3ql_fdw_observer;
GRANT USAGE ON FOREIGN SERVER reference_server TO pos3ql_fdw_reader, pos3ql_fdw_observer;
CREATE USER MAPPING FOR pos3ql_fdw_reader SERVER reference_server OPTIONS (user '$PGUSER');
GRANT SELECT (id) ON pos3ql_fdw_source TO pos3ql_fdw_reader;
SQL
foreign_privilege_setup_status=$?
foreign_allowed=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -Atq -v ON_ERROR_STOP=1 \
  -c 'SET ROLE pos3ql_fdw_reader; SELECT id FROM pos3ql_fdw_source ORDER BY id')
if psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 \
  -c 'SET ROLE pos3ql_fdw_reader; SELECT note FROM pos3ql_fdw_source' \
  > "$WORK/foreign_privilege_denied.out" 2>&1; then
  foreign_denied_status=0
else
  foreign_denied_status=$?
fi
if psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 \
  -c "SET ROLE pos3ql_fdw_reader; \
      MERGE INTO pos3ql_fdw_source AS target \
      USING (VALUES (1)) AS source(id) ON target.id = source.id \
      WHEN MATCHED THEN UPDATE SET note = 'forbidden'" \
  > "$WORK/foreign_merge_privilege_denied.out" 2>&1; then
  foreign_merge_denied_status=0
else
  foreign_merge_denied_status=$?
fi
foreign_hidden=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -Atq -v ON_ERROR_STOP=1 \
  -c "SET ROLE pos3ql_fdw_observer; SELECT bool_and(umoptions IS NULL) \
      FROM pg_user_mappings WHERE srvname = 'reference_server'")
foreign_mapping_denied=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -Atq -v ON_ERROR_STOP=1 -v VERBOSITY=verbose \
  -c 'SET ROLE pos3ql_fdw_observer; SELECT count(*) FROM pg_user_mapping')
if [[ $foreign_privilege_setup_status -eq 0 && "$foreign_allowed" == $'1\n2\n3\n4\n6\n7' \
      && $foreign_denied_status -ne 0 && $foreign_merge_denied_status -ne 0 \
      && "$foreign_hidden" == t \
      && "$foreign_mapping_denied" == *'42501: permission denied for table pg_user_mapping'* ]] \
    && capture_failed "$foreign_mapping_denied"; then
  ok "foreign scans, MERGE and user-mapping metadata enforce privileges"
else
  bad "foreign scan and mapping privilege behavior"
  cat "$WORK/foreign_privilege_setup.out" "$WORK/foreign_privilege_denied.out" \
    "$WORK/foreign_merge_privilege_denied.out"
  printf 'allowed:\n%s\nhidden:\n%s\nprivate mapping:\n%s\n' \
    "$foreign_allowed" "$foreign_hidden" "$foreign_mapping_denied"
fi
restart_p3 || exit 1
foreign_recovered=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -X -At -F '|' -v ON_ERROR_STOP=1 \
  -c "SELECT id,scores::text,pair::text,note FROM pos3ql_fdw_source ORDER BY id")
if ! capture_failed "$foreign_recovered" && [[ "$foreign_recovered" == "$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
  -X -At -F '|' -v ON_ERROR_STOP=1 \
  -c "SELECT id,scores::text,pair::text,note FROM pos3ql_fdw_source ORDER BY id")" ]]; then
  ok "foreign metadata and typed scans survive WAL restart"
else
  bad "foreign metadata restart recovery"
  printf 'reference:\n%s\nrecovered:\n%s\n' "$foreign_reference" "$foreign_recovered"
fi
if psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 -c 'TRUNCATE pos3ql_fdw_source' > "$WORK/foreign_truncate.out" 2>&1 \
  && [[ $(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -Atq \
      -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM public.pos3ql_fdw_source') == 0 ]]; then
  ok "foreign TRUNCATE changes only the remote relation"
else
  bad "foreign TRUNCATE"
  cat "$WORK/foreign_truncate.out"
fi
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 -c 'DROP TABLE public.pos3ql_fdw_source; DROP TYPE public.pos3ql_fdw_pair' \
  > "$WORK/foreign_cleanup.out" 2>&1 || {
    bad "clean foreign-data PostgreSQL fixture"
    cat "$WORK/foreign_cleanup.out"
  }

# --- PostgreSQL 18.4 pg_dump plain-format restore --------------------------
restart_p3_fresh || exit 1
echo "=== PostgreSQL 18.4 plain dump restore ==="
# PostgreSQL 18 added \restrict guards to plain dumps. Ubuntu's client package
# can lag the server image, so remove only those two client-side guard lines;
# every SQL and COPY byte produced by pg_dump is fed through unchanged.
sed -e '/^\\restrict /d' -e '/^\\unrestrict /d' \
  tests/data/postgresql-18.4-plain-dump.sql |
  psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
    -v ON_ERROR_STOP=1 > "$WORK/pg_dump_restore.out" 2>&1
restore_status=$?
if [[ $restore_status -ne 0 ]]; then
  bad "PostgreSQL 18.4 plain dump restores"; tail -40 "$WORK/pg_dump_restore.out"
else
  # Restart before observing the result: table definitions, owned identity
  # sequences, setval positions, views, matviews, indexes and data must all
  # come back through WAL replay rather than surviving only in memory.
  restart_p3 || exit 1
  dump_observed=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -At -F '|' \
    -v ON_ERROR_STOP=1 -c "
      SELECT count(*) FROM app.entry;
      SELECT state,n FROM app.entry_counts ORDER BY state;
      INSERT INTO app.entry(parent_id,state,note,payload,tags,amount)
        VALUES (1,'sad','third','{\"c\":3}',ARRAY['x','y'],3)
        RETURNING id,doubled;
      SELECT nextval('app.ticket_seq');
    ")
  expected_dump_observed=$'2\nsad|1\nhappy|1\n3|6\nINSERT 0 1\n30'
  if [[ "$dump_observed" == "$expected_dump_observed" ]]; then
    ok "PostgreSQL 18.4 plain dump restores and survives restart"
  else
    bad "PostgreSQL 18.4 plain dump restore result"
    printf 'expected:\n%s\nobserved:\n%s\n' "$expected_dump_observed" "$dump_observed"
  fi
fi

# --- extension-aware pg_dump, restored by vanilla PostgreSQL 18 ------------
restart_p3_fresh || exit 1
echo "=== SQL extension pg_dump round trip ==="
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 > "$WORK/extension_setup.out" 2>&1 <<'SQL'
CREATE SCHEMA extension_dump;
CREATE EXTENSION pos3ql_ext VERSION '1.0' SCHEMA extension_dump CASCADE;
ALTER EXTENSION pos3ql_ext UPDATE TO '2.0';
INSERT INTO extension_dump.extension_rows VALUES (1, 'extension member', true);
INSERT INTO extension_dump.extension_config VALUES
  ('user row', false),
  ('built in row', true);
SQL
extension_setup_status=$?
pg_dump -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  --no-owner -f "$WORK/extension.sql" > "$WORK/extension_dump.out" 2>&1
extension_dump_status=$?
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 \
  -c 'DROP EXTENSION IF EXISTS pos3ql_ext CASCADE; DROP EXTENSION IF EXISTS pos3ql_base CASCADE; DROP SCHEMA IF EXISTS extension_dump CASCADE' \
  > "$WORK/extension_reference_clean.out" 2>&1
PGOPTIONS="$REFERENCE_PGOPTIONS" \
  psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
    -v ON_ERROR_STOP=1 -f "$WORK/extension.sql" \
    > "$WORK/extension_restore.out" 2>&1
extension_restore_status=$?
if [[ $extension_setup_status -ne 0 || $extension_dump_status -ne 0 || $extension_restore_status -ne 0 ]]; then
  bad "SQL extension pg_dump restores into PostgreSQL 18"
  tail -40 "$WORK/extension_setup.out"
  tail -40 "$WORK/extension_dump.out"
  tail -40 "$WORK/extension_restore.out"
else
  extension_observed=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
    -X -At -F '|' -v ON_ERROR_STOP=1 -c "
      SELECT e.extname,e.extversion,n.nspname
        FROM pg_extension e JOIN pg_namespace n ON n.oid=e.extnamespace
       WHERE e.extname IN ('pos3ql_base','pos3ql_ext') ORDER BY e.extname;
      SELECT count(*) FROM extension_dump.extension_rows;
      SELECT key,built_in FROM extension_dump.extension_config ORDER BY key;
      SELECT extension_dump.extension_identity('restored');
      SELECT value FROM extension_dump.extension_snapshot;
      SELECT count(*) FROM pg_foreign_data_wrapper WHERE fdwname='extension_member_wrapper';
      SELECT count(*) FROM pg_foreign_server WHERE srvname='extension_member_server';
      SELECT count(*) FROM pg_foreign_table WHERE ftrelid='extension_dump.extension_member_foreign'::regclass;
      SELECT count(*) FROM pg_event_trigger WHERE evtname='extension_member_event';
    ")
  expected_extension_observed=$'pos3ql_base|1.0|extension_dump\npos3ql_ext|2.0|extension_dump\n0\nuser row|f\nrestored\n42\n1\n1\n1\n1'
  if [[ "$extension_observed" == "$expected_extension_observed" ]]; then
    ok "SQL extension definitions and configuration rows survive pg_dump into PostgreSQL 18"
  else
    bad "SQL extension pg_dump round-trip result"
    printf 'expected:\n%s\nobserved:\n%s\n' \
      "$expected_extension_observed" "$extension_observed"
  fi
fi
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 \
  -c 'DROP EXTENSION IF EXISTS pos3ql_ext CASCADE; DROP EXTENSION IF EXISTS pos3ql_base CASCADE; DROP SCHEMA IF EXISTS extension_dump CASCADE' \
  > "$WORK/extension_reference_cleanup.out" 2>&1 || {
    bad "clean SQL extension pg_dump fixture from PostgreSQL"
    tail -40 "$WORK/extension_reference_cleanup.out"
  }

# --- outbound pg_dump, restored by vanilla PostgreSQL 18 -------------------
# The inbound and outbound fixtures are independent durability boundaries.
# Reclaim the first fixture before constructing the second so the configured
# table bound measures each supported workload rather than test accumulation.
restart_p3_fresh || exit 1
echo "=== pos3ql outbound pg_dump round trip ==="
psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 > "$WORK/outbound_setup.out" 2>&1 <<'SQL'
CREATE SCHEMA outbound_dump;
CREATE ROLE outbound_reader;
CREATE TYPE outbound_dump.mood AS ENUM ('ok', 'great');
CREATE TYPE outbound_dump.location AS (x integer, y integer);
CREATE TYPE outbound_dump.metadata AS (code varchar(3) COLLATE "C");
CREATE COLLATION outbound_dump.byte_order (PROVIDER = libc, LOCALE = 'C');
CREATE DEFAULT CONVERSION outbound_dump.latin1_to_utf8
  FOR 'LATIN1' TO 'UTF8' FROM pg_catalog.iso8859_1_to_utf8;
COMMENT ON COLLATION outbound_dump.byte_order IS 'dumped collation';
COMMENT ON CONVERSION outbound_dump.latin1_to_utf8 IS 'dumped conversion';
CREATE TEXT SEARCH PARSER outbound_dump.default_copy (
  START = prsd_start, GETTOKEN = prsd_nexttoken, END = prsd_end,
  HEADLINE = prsd_headline, LEXTYPES = prsd_lextype);
CREATE TEXT SEARCH TEMPLATE outbound_dump.simple_copy (
  INIT = dsimple_init, LEXIZE = dsimple_lexize);
CREATE TEXT SEARCH DICTIONARY outbound_dump.search_words (
  TEMPLATE = outbound_dump.simple_copy, ACCEPT = true);
CREATE TEXT SEARCH CONFIGURATION outbound_dump.documents (
  PARSER = outbound_dump.default_copy);
ALTER TEXT SEARCH CONFIGURATION outbound_dump.documents ADD MAPPING
  FOR asciiword, word, numword, uint WITH outbound_dump.search_words;
COMMENT ON TEXT SEARCH CONFIGURATION outbound_dump.documents IS 'dumped search configuration';
CREATE TABLE outbound_dump.search_documents (
  id integer PRIMARY KEY,
  body text NOT NULL,
  terms tsvector GENERATED ALWAYS AS
    (to_tsvector('outbound_dump.documents', body)) STORED,
  query tsquery NOT NULL);
INSERT INTO outbound_dump.search_documents(id, body, query) VALUES
  (1, 'Cats 42', plainto_tsquery('outbound_dump.documents', 'cats 42')),
  (2, 'Dogs 7', plainto_tsquery('outbound_dump.documents', 'dogs'));
CREATE INDEX outbound_search_terms_idx ON outbound_dump.search_documents(terms);
CREATE INDEX outbound_search_query_idx ON outbound_dump.search_documents(query);
CREATE INDEX outbound_search_expression_idx ON outbound_dump.search_documents
  ((to_tsvector('outbound_dump.documents', body)));
CREATE DOMAIN outbound_dump.location_domain AS outbound_dump.location CHECK ((VALUE).x > 0);
CREATE TABLE outbound_dump.items (
  id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  mood outbound_dump.mood NOT NULL,
  location outbound_dump.location NOT NULL,
  moods outbound_dump.mood[] NOT NULL,
  locations outbound_dump.location[] NOT NULL,
  marked_location outbound_dump.location_domain NOT NULL,
  marked_locations outbound_dump.location_domain[] NOT NULL,
  note text COLLATE outbound_dump.byte_order DEFAULT 'hello',
  CONSTRAINT outbound_items_note_check CHECK (char_length(note) > 0)
);
INSERT INTO outbound_dump.items(mood,location,moods,locations,marked_location,marked_locations,note) VALUES
  ('ok', ROW(1,2)::outbound_dump.location, ARRAY['ok'::outbound_dump.mood],
   ARRAY[ROW(7,8)::outbound_dump.location], ROW(10,20)::outbound_dump.location_domain,
   ARRAY[ROW(100,200)::outbound_dump.location_domain], 'one'),
  ('great', ROW(3,4)::outbound_dump.location, ARRAY['great'::outbound_dump.mood],
   ARRAY[ROW(9,10)::outbound_dump.location], ROW(30,40)::outbound_dump.location_domain,
   ARRAY[ROW(300,400)::outbound_dump.location_domain], 'two');
CREATE TABLE outbound_dump.json_rows (
  id integer PRIMARY KEY,
  document jsonb NOT NULL,
  item_path jsonpath NOT NULL,
  fallback_paths jsonpath[] NOT NULL,
  CONSTRAINT outbound_json_path_matches CHECK (jsonb_path_exists(document, item_path))
);
INSERT INTO outbound_dump.json_rows VALUES
  (1,
   '{"items":[{"id":1,"price":12.50,"active":true},{"id":2,"price":7,"active":false}]}'::jsonb,
   '$.items[*] ? (@.active == true)'::jsonpath,
   ARRAY['$.items[*].price'::jsonpath, 'strict $.missing'::jsonpath]);
CREATE VIEW outbound_dump.json_projection AS
  SELECT source.id, item.ordinality, item.item_id, item.price
    FROM outbound_dump.json_rows AS source
    CROSS JOIN LATERAL JSON_TABLE(
      source.document,
      '$.items[*] ? (@.active == true)'
      COLUMNS (
        ordinality FOR ORDINALITY,
        item_id integer PATH '$.id',
        price numeric(10,2) PATH '$.price'
      )
    ) AS item;
ALTER TYPE outbound_dump.location ADD ATTRIBUTE z integer;
ALTER TYPE outbound_dump.location RENAME ATTRIBUTE x TO east;
CREATE TABLE outbound_dump.publication_rows (
  id integer PRIMARY KEY,
  visible text,
  hidden text
);
CREATE PUBLICATION outbound_dump_changes
  FOR TABLE outbound_dump.publication_rows (id, visible) WHERE (id > 0)
  WITH (publish = 'insert, update');
ALTER PUBLICATION outbound_dump_changes OWNER TO outbound_reader;
CREATE SCHEMA outbound_type_target;
ALTER TYPE outbound_dump.mood SET SCHEMA outbound_type_target;
ALTER TYPE outbound_dump.location SET SCHEMA outbound_type_target;
CREATE INDEX outbound_items_note_idx ON outbound_dump.items (note DESC)
  INCLUDE (mood) WHERE note IS NOT NULL;
CREATE FUNCTION outbound_dump.int_same(integer, integer)
RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT $1 = $2';
CREATE FUNCTION outbound_dump.int_compare(integer, integer)
RETURNS integer LANGUAGE sql IMMUTABLE
AS 'SELECT CASE WHEN $1 < $2 THEN -1 WHEN $1 > $2 THEN 1 ELSE 0 END';
CREATE OPERATOR outbound_dump.=== (
  FUNCTION = outbound_dump.int_same, LEFTARG = integer, RIGHTARG = integer
);
CREATE OPERATOR FAMILY outbound_dump.outbound_int_family USING btree;
CREATE OPERATOR CLASS outbound_dump.outbound_int_class FOR TYPE integer USING btree
  FAMILY outbound_dump.outbound_int_family AS
  OPERATOR 3 outbound_dump.===,
  FUNCTION 1 outbound_dump.int_compare(integer, integer);
CREATE TABLE outbound_dump."Odd Table" ("Key Value" integer PRIMARY KEY, "select" text);
CREATE INDEX "Odd Index" ON outbound_dump."Odd Table"
  ("Key Value" outbound_dump.outbound_int_class);
COMMENT ON TABLE outbound_dump.items IS 'dumped table comment';
COMMENT ON COLUMN outbound_dump.items.note IS 'dumped column comment';
CREATE VIEW outbound_dump.item_view AS
  SELECT id,mood,location,moods,locations,marked_location,marked_locations,note FROM outbound_dump.items;
CREATE VIEW outbound_dump.cte_view AS
  WITH selected AS MATERIALIZED (SELECT id,note FROM outbound_dump.items)
  SELECT left_value.id,left_value.note
    FROM selected AS left_value JOIN selected AS right_value USING (id);
CREATE MATERIALIZED VIEW outbound_dump.cte_matview AS
  WITH selected AS MATERIALIZED (SELECT id,note FROM outbound_dump.items)
  SELECT id,note FROM selected;
CREATE TABLE outbound_dump.view_base (id integer PRIMARY KEY, value integer NOT NULL);
INSERT INTO outbound_dump.view_base VALUES (1, 10), (2, 20);
CREATE VIEW outbound_dump.writable_view AS
  SELECT id,value FROM outbound_dump.view_base;
CREATE FUNCTION outbound_dump.write_writable_view() RETURNS trigger LANGUAGE plpgsql AS
  'BEGIN
     IF TG_OP = ''INSERT'' THEN
       INSERT INTO outbound_dump.view_base VALUES (NEW.id, NEW.value);
       RETURN NEW;
     ELSIF TG_OP = ''UPDATE'' THEN
       UPDATE outbound_dump.view_base SET value = NEW.value WHERE id = OLD.id;
       RETURN NEW;
     END IF;
     DELETE FROM outbound_dump.view_base WHERE id = OLD.id;
     RETURN OLD;
   END';
CREATE TRIGGER writable_view_write INSTEAD OF INSERT OR UPDATE OR DELETE
  ON outbound_dump.writable_view FOR EACH ROW
  EXECUTE FUNCTION outbound_dump.write_writable_view();
CREATE TABLE outbound_dump.rule_source (id integer, body text);
CREATE TABLE outbound_dump.rule_sink (id integer, body text);
CREATE RULE outbound_redirect AS ON INSERT TO outbound_dump.rule_source DO INSTEAD
  INSERT INTO outbound_dump.rule_sink VALUES (NEW.id, NEW.body) RETURNING id, body;
COMMENT ON RULE outbound_redirect ON outbound_dump.rule_source IS 'dumped rewrite rule';
CREATE TABLE outbound_dump.view_source (id integer PRIMARY KEY, value integer NOT NULL);
INSERT INTO outbound_dump.view_source VALUES (2, 200), (3, 300);
CREATE TABLE outbound_dump.tags (id integer PRIMARY KEY, label text UNIQUE NOT NULL);
INSERT INTO outbound_dump.tags VALUES (1, 'primary');
CREATE TABLE outbound_dump.item_tags (
  item_id integer NOT NULL REFERENCES outbound_dump.items(id) ON DELETE CASCADE,
  tag_id integer NOT NULL REFERENCES outbound_dump.tags(id),
  PRIMARY KEY (item_id, tag_id)
);
INSERT INTO outbound_dump.item_tags VALUES (1, 1);
CREATE TABLE outbound_dump.constraint_parent (id integer PRIMARY KEY);
INSERT INTO outbound_dump.constraint_parent VALUES (1);
CREATE TABLE outbound_dump.constraint_items (
  id integer,
  key_value integer,
  parent_id integer,
  slot int4range,
  active boolean,
  CONSTRAINT outbound_constraint_key UNIQUE (key_value)
    DEFERRABLE INITIALLY DEFERRED,
  CONSTRAINT outbound_constraint_exclusion EXCLUDE USING gist
    (slot WITH &&) WHERE (active)
    DEFERRABLE INITIALLY DEFERRED
);
INSERT INTO outbound_dump.constraint_items VALUES (-1, 1, 999, '[1,4)', false);
ALTER TABLE outbound_dump.constraint_items ADD CONSTRAINT outbound_constraint_check
  CHECK (id > 0) NOT VALID;
ALTER TABLE outbound_dump.constraint_items ADD CONSTRAINT outbound_constraint_fk
  FOREIGN KEY (parent_id) REFERENCES outbound_dump.constraint_parent(id)
  DEFERRABLE INITIALLY DEFERRED NOT VALID;
CREATE SEQUENCE outbound_dump.manual_sequence START WITH 41;
SELECT nextval('outbound_dump.manual_sequence');
CREATE UNLOGGED TABLE outbound_dump.transient_rows (
  id integer GENERATED ALWAYS AS IDENTITY,
  value text
);
INSERT INTO outbound_dump.transient_rows(value) VALUES ('dumped unlogged row');
CREATE UNLOGGED SEQUENCE outbound_dump.transient_sequence START WITH 71;
SELECT nextval('outbound_dump.transient_sequence');
CREATE MATERIALIZED VIEW outbound_dump.item_count AS SELECT count(*) AS count FROM outbound_dump.items;
CREATE FUNCTION outbound_dump.dump_answer() RETURNS integer LANGUAGE sql AS 'SELECT 42';
CREATE FUNCTION outbound_dump.dump_total_state(state bigint, value integer)
RETURNS bigint LANGUAGE sql IMMUTABLE AS 'SELECT coalesce(state, 0) + value';
CREATE AGGREGATE outbound_dump.dump_total(integer) (
  SFUNC = outbound_dump.dump_total_state, STYPE = bigint, INITCOND = '0', PARALLEL = SAFE
);
CREATE FUNCTION outbound_dump.dump_first_state(state anyelement, value anyelement)
RETURNS anyelement LANGUAGE sql IMMUTABLE AS 'SELECT coalesce(state, value)';
CREATE AGGREGATE outbound_dump.dump_first(anyelement) (
  SFUNC = outbound_dump.dump_first_state, STYPE = anyelement
);
CREATE FUNCTION outbound_dump.mood_text(value outbound_type_target.mood)
RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT CASE WHEN $1 = ''ok'' THEN ''ok'' ELSE ''great'' END';
CREATE CAST (outbound_type_target.mood AS text)
  WITH FUNCTION outbound_dump.mood_text(outbound_type_target.mood) AS ASSIGNMENT;
CREATE FUNCTION outbound_dump.echo_mood(value outbound_type_target.mood) RETURNS outbound_type_target.mood LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION outbound_dump.echo_location(value outbound_type_target.location) RETURNS outbound_type_target.location LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION outbound_dump.echo_marked_location(value outbound_dump.location_domain) RETURNS outbound_dump.location_domain LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION outbound_dump.echo_moods(value outbound_type_target.mood[]) RETURNS outbound_type_target.mood[] LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION outbound_dump.echo_locations(value outbound_type_target.location[]) RETURNS outbound_type_target.location[] LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION outbound_dump.echo_marked_locations(value outbound_dump.location_domain[]) RETURNS outbound_dump.location_domain[] LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION outbound_dump.dump_rows(start_value integer)
RETURNS TABLE(item integer, label text)
LANGUAGE sql AS 'SELECT start_value, ''one'' UNION ALL SELECT start_value + 1, ''two''';
CREATE VIEW outbound_dump.row_view AS
  SELECT item,label,generated,ordinality
    FROM ROWS FROM (
      outbound_dump.dump_rows(1),
      generate_series(10,30,10)
    ) WITH ORDINALITY AS rows(item,label,generated,ordinality);
CREATE TABLE outbound_dump.protected_rows (id integer PRIMARY KEY, owner_name text);
INSERT INTO outbound_dump.protected_rows VALUES (1, 'outbound_reader'), (2, 'other');
ALTER TABLE outbound_dump.protected_rows ENABLE ROW LEVEL SECURITY;
ALTER TABLE outbound_dump.protected_rows FORCE ROW LEVEL SECURITY;
CREATE POLICY outbound_reader_rows ON outbound_dump.protected_rows
  FOR ALL TO outbound_reader
  USING (owner_name = 'outbound_reader') WITH CHECK (owner_name = 'outbound_reader');
GRANT SELECT, INSERT ON outbound_dump.protected_rows TO outbound_reader;
CREATE VIEW outbound_dump.protected_view WITH (security_invoker=true) AS
  SELECT id,owner_name FROM outbound_dump.protected_rows;
GRANT SELECT ON outbound_dump.protected_view TO outbound_reader;
CREATE TABLE outbound_dump.partition_root (id integer, region integer, PRIMARY KEY (id, region))
  PARTITION BY RANGE (id, region);
CREATE TABLE outbound_dump.partition_mid PARTITION OF outbound_dump.partition_root
  FOR VALUES FROM (0, 0) TO (100, 100) PARTITION BY LIST (region);
CREATE TABLE outbound_dump.partition_leaf PARTITION OF outbound_dump.partition_mid
  FOR VALUES IN (1);
CREATE TABLE outbound_dump.partition_other PARTITION OF outbound_dump.partition_mid DEFAULT;
INSERT INTO outbound_dump.partition_root VALUES (10, 1), (20, 2);
CREATE TABLE outbound_dump.partition_trigger_audit (id integer);
CREATE FUNCTION outbound_dump.partition_trigger_write() RETURNS trigger LANGUAGE plpgsql AS
  'BEGIN INSERT INTO outbound_dump.partition_trigger_audit VALUES (NEW.id); RETURN NEW; END';
CREATE TRIGGER outbound_partition_after AFTER INSERT ON outbound_dump.partition_root
  FOR EACH ROW EXECUTE FUNCTION outbound_dump.partition_trigger_write();
COMMENT ON TRIGGER outbound_partition_after ON outbound_dump.partition_root
  IS 'dumped partition trigger';
CREATE TABLE outbound_dump.constraint_trigger_target (id integer PRIMARY KEY);
CREATE TABLE outbound_dump.constraint_trigger_audit (id integer);
CREATE FUNCTION outbound_dump.constraint_trigger_write() RETURNS trigger LANGUAGE plpgsql AS
  'BEGIN INSERT INTO outbound_dump.constraint_trigger_audit VALUES (NEW.id); RETURN NEW; END';
CREATE CONSTRAINT TRIGGER outbound_constraint_after AFTER INSERT
  ON outbound_dump.constraint_trigger_target DEFERRABLE INITIALLY DEFERRED
  FOR EACH ROW EXECUTE FUNCTION outbound_dump.constraint_trigger_write();
CREATE INDEX outbound_partition_region_idx ON outbound_dump.partition_root
  (id, region DESC) WITH (fillfactor=75);
CREATE STATISTICS outbound_dump.outbound_items_mood_note
  (ndistinct, dependencies, mcv) ON mood, note FROM outbound_dump.items;
ALTER STATISTICS outbound_dump.outbound_items_mood_note SET STATISTICS 25;
CREATE STATISTICS outbound_dump.outbound_items_note_lower
  ON (lower(note)) FROM outbound_dump.items;
ANALYZE outbound_dump.items;
GRANT USAGE ON SCHEMA outbound_dump TO outbound_reader;
GRANT SELECT ON TABLE outbound_dump.items TO outbound_reader;
GRANT UPDATE (note) ON TABLE outbound_dump.items TO outbound_reader;
GRANT USAGE, SELECT ON SEQUENCE outbound_dump.manual_sequence TO outbound_reader;
GRANT EXECUTE ON FUNCTION outbound_dump.dump_answer() TO outbound_reader;
SELECT lo_from_bytea(94001::oid, decode('6f7574626f756e642d6c617267652d6f626a656374', 'hex'));
GRANT SELECT ON LARGE OBJECT 94001 TO outbound_reader;
COMMENT ON LARGE OBJECT 94001 IS 'dumped large object';
SQL
outbound_setup_status=$?
pg_dump -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  -f "$WORK/outbound.sql" > "$WORK/outbound_dump.out" 2>&1
outbound_dump_status=$?
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 -c 'DROP PUBLICATION IF EXISTS outbound_dump_changes; DROP SCHEMA IF EXISTS outbound_dump CASCADE; DROP SCHEMA IF EXISTS outbound_type_target CASCADE; DROP ROLE IF EXISTS outbound_reader; CREATE ROLE outbound_reader' \
  > "$WORK/outbound_drop.out" 2>&1
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 -f "$WORK/outbound.sql" \
  > "$WORK/outbound_restore.out" 2>&1
outbound_restore_status=$?
if [[ $outbound_setup_status -ne 0 || $outbound_dump_status -ne 0 || $outbound_restore_status -ne 0 ]]; then
  bad "pos3ql pg_dump restores into PostgreSQL 18"
  tail -40 "$WORK/outbound_setup.out"
  tail -40 "$WORK/outbound_dump.out"
  tail -40 "$WORK/outbound_restore.out"
else
  outbound_observed=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
    -X -At -F '|' -v ON_ERROR_STOP=1 -c "
      SELECT id,mood,(location).east,(location).y,(location).z IS NULL,moods[1],
             (locations[1]).y,(marked_location).east,(marked_locations[1]).y,note
        FROM outbound_dump.item_view ORDER BY id;
      SELECT id,note FROM outbound_dump.cte_view ORDER BY id;
      SELECT id,note FROM outbound_dump.cte_matview ORDER BY id;
      SELECT id,item_path::text,fallback_paths::text,
             jsonb_path_exists(document,item_path)
        FROM outbound_dump.json_rows ORDER BY id;
      SELECT id,ordinality,item_id,price
        FROM outbound_dump.json_projection ORDER BY id,ordinality;
      INSERT INTO outbound_dump.items(mood,location,moods,locations,marked_location,marked_locations,note)
        VALUES ('ok', ROW(5,6,NULL)::outbound_type_target.location,
                ARRAY['ok'::outbound_type_target.mood],
                ARRAY[ROW(11,12,NULL)::outbound_type_target.location],
                ROW(50,60,NULL)::outbound_dump.location_domain,
                ARRAY[ROW(500,600,NULL)::outbound_dump.location_domain], 'three') RETURNING id;
      SELECT is_identity,identity_generation
        FROM information_schema.columns
       WHERE table_schema='outbound_dump'
         AND table_name='items'
         AND column_name='id';
      INSERT INTO outbound_dump.writable_view(value,id)
        SELECT value,id FROM (VALUES (30,3)) AS supplied(value,id)
        RETURNING id,value;
      UPDATE outbound_dump.writable_view SET value = 21 WHERE id = 2 RETURNING id,value;
      DELETE FROM outbound_dump.writable_view WHERE id = 1 RETURNING id,value;
      UPDATE outbound_dump.writable_view AS target SET value = source.value
        FROM outbound_dump.view_source AS source WHERE target.id = source.id;
      SELECT id,value FROM outbound_dump.view_base ORDER BY id;
      DELETE FROM outbound_dump.writable_view AS target USING outbound_dump.view_source AS source
        WHERE target.id = source.id AND source.id = 2 RETURNING target.id,target.value;
      SELECT id,value FROM outbound_dump.view_base ORDER BY id;
      INSERT INTO outbound_dump.rule_source VALUES (9, 'nine') RETURNING id,body;
      SELECT id,body FROM outbound_dump.rule_sink;
      SELECT rules.rulename,rules.definition IS NOT NULL,
             obj_description(rewrite.oid, 'pg_rewrite')
        FROM pg_rules AS rules
        JOIN pg_rewrite AS rewrite
          ON rewrite.rulename = rules.rulename
         AND rewrite.ev_class = 'outbound_dump.rule_source'::regclass
       WHERE rules.schemaname = 'outbound_dump'
         AND rules.tablename = 'rule_source';
      SELECT conname FROM pg_constraint
       WHERE conrelid = 'outbound_dump.items'::regclass AND contype = 'c';
      SELECT indexdef LIKE '%INCLUDE (mood)%' AND indexdef LIKE '%WHERE (note IS NOT NULL)%'
        FROM pg_indexes WHERE schemaname='outbound_dump' AND indexname='outbound_items_note_idx';
      SELECT indexdef = 'CREATE INDEX \"Odd Index\" ON outbound_dump.\"Odd Table\" USING btree (\"Key Value\" outbound_dump.outbound_int_class)'
        FROM pg_indexes WHERE schemaname='outbound_dump' AND indexname='Odd Index';
      SELECT obj_description('outbound_dump.items'::regclass),
             col_description('outbound_dump.items'::regclass, 8);
      SELECT count FROM outbound_dump.item_count;
      SELECT nextval('outbound_dump.manual_sequence');
      SELECT count(*) FROM outbound_dump.item_tags;
      SELECT conname,contype,condeferrable,condeferred,convalidated,conenforced
        FROM pg_constraint
       WHERE conrelid = 'outbound_dump.constraint_items'::regclass
       ORDER BY conname;
      SELECT has_table_privilege('outbound_reader', 'outbound_dump.items', 'SELECT'),
             has_column_privilege('outbound_reader', 'outbound_dump.items', 'note', 'UPDATE'),
             has_table_privilege('outbound_reader', 'outbound_dump.items', 'UPDATE'),
             has_sequence_privilege('outbound_reader', 'outbound_dump.manual_sequence', 'USAGE'),
             has_function_privilege('outbound_reader', 'outbound_dump.dump_answer()', 'EXECUTE');
      SELECT outbound_dump.echo_mood('ok'::outbound_type_target.mood),
             (outbound_dump.echo_location(ROW(9,10,NULL)::outbound_type_target.location)).east,
             (outbound_dump.echo_marked_location(ROW(11,12,NULL)::outbound_dump.location_domain)).y,
             outbound_dump.echo_moods(ARRAY['great'::outbound_type_target.mood])::text,
             ((outbound_dump.echo_locations(ARRAY[ROW(13,14,NULL)::outbound_type_target.location]))[1]).y,
             ((outbound_dump.echo_marked_locations(ARRAY[ROW(15,16,NULL)::outbound_dump.location_domain]))[1]).east;
      SELECT item,label,generated,ordinality FROM outbound_dump.row_view ORDER BY ordinality;
      SELECT relrowsecurity,relforcerowsecurity
        FROM pg_class WHERE oid='outbound_dump.protected_rows'::regclass;
      SELECT policyname,permissive,cmd,roles,qual IS NOT NULL,with_check IS NOT NULL
        FROM pg_policies WHERE schemaname='outbound_dump' AND tablename='protected_rows';
      SELECT reloptions FROM pg_class WHERE oid='outbound_dump.protected_view'::regclass;
      SET ROLE outbound_reader;
      SELECT id,owner_name FROM outbound_dump.protected_view ORDER BY id;
      RESET ROLE;
      SELECT id,region FROM outbound_dump.partition_root ORDER BY id;
      INSERT INTO outbound_dump.partition_root VALUES (30, 1);
      SELECT id FROM outbound_dump.partition_trigger_audit;
      BEGIN;
      INSERT INTO outbound_dump.constraint_trigger_target VALUES (7);
      SELECT count(*) FROM outbound_dump.constraint_trigger_audit;
      COMMIT;
      SELECT id FROM outbound_dump.constraint_trigger_audit;
      SELECT obj_description(root_trigger.oid, 'pg_trigger'),
             (SELECT count(*) FROM pg_trigger clone_trigger
               WHERE clone_trigger.tgname = root_trigger.tgname)
        FROM pg_trigger root_trigger
       WHERE root_trigger.tgname = 'outbound_partition_after'
         AND root_trigger.tgparentid = 0;
      SELECT relation.relkind, count(inheritance.inhrelid)
        FROM pg_class relation
        LEFT JOIN pg_inherits inheritance ON inheritance.inhparent = relation.oid
       WHERE relation.oid = 'outbound_dump.outbound_partition_region_idx'::regclass
       GROUP BY relation.relkind;
      SELECT a.atttypmod,c.collname
        FROM pg_attribute AS a
        JOIN pg_collation AS c ON c.oid = a.attcollation
       WHERE a.attrelid = (SELECT typrelid FROM pg_type
                            WHERE typnamespace = 'outbound_dump'::regnamespace
                              AND typname = 'metadata')
         AND a.attname = 'code';
      SELECT outbound_dump.dump_total(value) FROM (VALUES (2), (3), (5)) input(value);
      SELECT outbound_dump.dump_first(value), outbound_dump.dump_first(label)
        FROM (VALUES (2, 'x'::text), (3, 'y'::text)) input(value,label);
      SELECT 'ok'::outbound_type_target.mood::text,
             1 OPERATOR(outbound_dump.===) 1;
      SELECT castmethod,castcontext
        FROM pg_cast
       WHERE castsource='outbound_type_target.mood'::regtype
         AND casttarget='text'::regtype;
      SELECT operator_class.opcname,operator_family.opfname
        FROM pg_opclass AS operator_class
        JOIN pg_opfamily AS operator_family
          ON operator_family.oid=operator_class.opcfamily
       WHERE operator_class.opcname='outbound_int_class';
      SELECT
        (SELECT string_agg(amopstrategy::text, ',' ORDER BY amopstrategy)
           FROM pg_amop
          WHERE amopfamily=(SELECT oid FROM pg_opfamily
                             WHERE opfname='outbound_int_family')),
        (SELECT string_agg(amprocnum::text, ',' ORDER BY amprocnum)
           FROM pg_amproc
          WHERE amprocfamily=(SELECT oid FROM pg_opfamily
                               WHERE opfname='outbound_int_family'));
      SELECT c.collname,c.collprovider,c.collisdeterministic,
             conversion.conname,conversion.condefault
        FROM pg_collation AS c CROSS JOIN pg_conversion AS conversion
       WHERE c.collname='byte_order' AND conversion.conname='latin1_to_utf8';
      SELECT note FROM outbound_dump.items ORDER BY note;
      SELECT encode(convert(decode('e9','hex'),'LATIN1','UTF8'),'hex');
      SELECT obj_description(c.oid,'pg_collation'),
             obj_description(conversion.oid,'pg_conversion')
        FROM pg_collation AS c CROSS JOIN pg_conversion AS conversion
       WHERE c.collname='byte_order' AND conversion.conname='latin1_to_utf8';
      SELECT id,terms,query,terms @@ query
        FROM outbound_dump.search_documents ORDER BY id;
      SELECT to_tsvector('outbound_dump.documents', 'Birds 9'),
             ts_lexize('outbound_dump.search_words'::regdictionary, 'Birds');
      SELECT obj_description(oid, 'pg_ts_config')
        FROM pg_ts_config WHERE cfgname='documents';
      SELECT count(*) FROM pg_ts_config_map AS mapping
        JOIN pg_ts_config AS configuration ON configuration.oid=mapping.mapcfg
       WHERE configuration.cfgname='documents';
      SELECT indexname FROM pg_indexes
       WHERE schemaname='outbound_dump' AND tablename='search_documents'
       ORDER BY indexname;
      SELECT pubname,pubowner::regrole::text,puballtables,pubinsert,pubupdate,pubdelete,pubtruncate,
             pubviaroot,pubgencols
        FROM pg_publication
       WHERE pubname = 'outbound_dump_changes';
      SELECT schemaname,tablename,attnames::text,rowfilter
        FROM pg_publication_tables
       WHERE pubname = 'outbound_dump_changes';
      SELECT relname,relpersistence
        FROM pg_class
       WHERE relnamespace = 'outbound_dump'::regnamespace
         AND relname IN ('transient_rows', 'transient_rows_id_seq', 'transient_sequence')
       ORDER BY relname;
      SELECT id,value FROM outbound_dump.transient_rows;
      SELECT last_value,is_called FROM outbound_dump.transient_sequence;
    ")
  expected_outbound_observed=$'1|ok|1|2|t|ok|8|10|200|one\n2|great|3|4|t|great|10|30|400|two\n1|one\n2|two\n1|one\n2|two\n1|$."items"[*]?(@."active" == true)|{"$.\\"items\\"[*].\\"price\\"","strict $.\\"missing\\""}|t\n1|1|1|12.50\n3\nINSERT 0 1\nYES|ALWAYS\n3|30\nINSERT 0 1\n2|21\nUPDATE 1\n1|10\nDELETE 1\nUPDATE 2\n2|200\n3|300\n2|200\nDELETE 1\n3|300\n9|nine\nINSERT 0 1\n9|nine\noutbound_redirect|t|dumped rewrite rule\noutbound_items_note_check\nt\nt\ndumped table comment|dumped column comment\n2\n42\n1\noutbound_constraint_check|c|f|f|f|t\noutbound_constraint_exclusion|x|t|t|t|t\noutbound_constraint_fk|f|t|t|f|t\noutbound_constraint_key|u|t|t|t|t\nt|t|f|t|t\nok|9|12|{great}|14|15\n1|one|10|1\n2|two|20|2\n||30|3\nt|t\noutbound_reader_rows|PERMISSIVE|ALL|{outbound_reader}|t|t\n{security_invoker=true}\nSET\n1|outbound_reader\nRESET\n10|1\n20|2\nINSERT 0 1\n30\nBEGIN\nINSERT 0 1\n0\nCOMMIT\n7\ndumped partition trigger|4\nI|1\n7|C\n10\n2|x\nok|t\nf|a\noutbound_int_class|outbound_int_family\n3|1\nbyte_order|c|t|latin1_to_utf8|t\none\nthree\ntwo\nc3a9\ndumped collation|dumped conversion\n1|\'42\':2 \'cats\':1|\'cats\' & \'42\'|t\n2|\'7\':2 \'dogs\':1|\'dogs\'|t\n\'9\':2 \'birds\':1|{birds}\ndumped search configuration\n4\noutbound_search_expression_idx\noutbound_search_query_idx\noutbound_search_terms_idx\nsearch_documents_pkey'
  expected_outbound_observed+=$'\noutbound_dump_changes|outbound_reader|f|t|t|f|f|f|n\noutbound_dump|publication_rows|{id,visible}|(id > 0)'
  expected_outbound_observed+=$'\ntransient_rows|u\ntransient_rows_id_seq|u\ntransient_sequence|u\n1|dumped unlogged row\n71|t'
  if [[ "$outbound_observed" == "$expected_outbound_observed" ]]; then
    ok "pos3ql pg_dump restores into PostgreSQL 18 with data, identity, and writable views"
  else
    bad "pos3ql pg_dump round-trip result"
    printf 'expected:\n%s\nobserved:\n%s\n' \
      "$expected_outbound_observed" "$outbound_observed"
  fi
  outbound_statistics=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
    -X -At -F '|' -v ON_ERROR_STOP=1 -c "
      SELECT stxname,stxstattarget,pg_get_statisticsobjdef_columns(oid)
        FROM pg_statistic_ext
       WHERE stxnamespace='outbound_dump'::regnamespace
       ORDER BY stxname;
    ")
  expected_outbound_statistics=$'outbound_items_mood_note|25|mood, note\noutbound_items_note_lower||lower(note)'
  if [[ "$outbound_statistics" == "$expected_outbound_statistics" ]]; then
    ok "pos3ql statistics definitions survive pg_dump and PostgreSQL restore"
  else
    bad "pos3ql statistics pg_dump round-trip result"
    printf 'expected:\n%s\nobserved:\n%s\n' \
      "$expected_outbound_statistics" "$outbound_statistics"
  fi
  outbound_large_object=$(capture psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
    -X -At -F '|' -v ON_ERROR_STOP=1 -c "
      SELECT encode(lo_get(94001::oid), 'hex'),
             obj_description(94001, 'pg_largeobject'),
             has_largeobject_privilege('outbound_reader', 94001, 'SELECT');
    ")
  if [[ "$outbound_large_object" == "6f7574626f756e642d6c617267652d6f626a656374|dumped large object|t" ]]; then
    ok "pos3ql large objects survive pg_dump into PostgreSQL 18"
  else
    bad "pos3ql large-object pg_dump round-trip result"
    printf 'observed:\n%s\n' "$outbound_large_object"
  fi
fi
# The curated corpus later creates a public type with the same unqualified
# name. Keep the PostgreSQL oracle as clean as the fresh pos3ql restart below,
# so pg_type cardinality probes do not inherit this tooling fixture.
psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X \
  -v ON_ERROR_STOP=1 -c 'SELECT lo_unlink(94001) WHERE EXISTS (SELECT 1 FROM pg_largeobject_metadata WHERE oid = 94001); DROP PUBLICATION IF EXISTS outbound_dump_changes; DROP SCHEMA IF EXISTS outbound_dump CASCADE; DROP SCHEMA IF EXISTS outbound_type_target CASCADE; DROP ROLE IF EXISTS outbound_reader' \
  > "$WORK/outbound_cleanup.out" 2>&1 || {
    bad "clean outbound pg_dump fixture from PostgreSQL"
    tail -40 "$WORK/outbound_cleanup.out"
  }

# --- two-session historical MVCC and table locks ---------------------------
echo "=== historical MVCC and table-lock differential ==="
if P3_PORT="$P3_PORT" "$PY" "$EXT/mvcc_diff.py" > "$WORK/mvcc_diff.out" 2>&1; then
  ok "repeatable-read history, read-only enforcement and table locks"
else
  bad "historical MVCC and table locks"
  cat "$WORK/mvcc_diff.out"
fi

# --- PostgreSQL 15.18 custom archive through pg_restore --------------------
echo "=== PostgreSQL 15.18 custom archive restore ==="
# Version 15's archive format is readable by the PostgreSQL 18 CI client. The
# ownerful archive exercises ALTER ... OWNER, while
# parallel restore exercises independent pg_restore worker connections.
restart_p3_fresh || exit 1
pg_restore --exit-on-error --jobs=4 \
  -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
  tests/data/postgresql-15.18-pgrestore.dump \
  > "$WORK/pg_restore_custom.out" 2>&1
archive_restore_status=$?
if [[ $archive_restore_status -ne 0 ]]; then
  bad "PostgreSQL 15.18 custom archive restores in parallel"
  tail -40 "$WORK/pg_restore_custom.out"
else
  pg_restore --exit-on-error --clean --if-exists --jobs=4 \
    -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
    tests/data/postgresql-15.18-pgrestore.dump \
    > "$WORK/pg_restore_clean.out" 2>&1
  archive_clean_status=$?
  if [[ $archive_clean_status -ne 0 ]]; then
    bad "pg_restore --clean --if-exists replaces a populated database"
    tail -40 "$WORK/pg_restore_clean.out"
  else
    pg_restore --exit-on-error --clean --if-exists --single-transaction \
      -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
      tests/data/postgresql-15.18-pgrestore.dump \
      > "$WORK/pg_restore_single_transaction.out" 2>&1
    archive_single_status=$?
    if [[ $archive_single_status -ne 0 ]]; then
      bad "pg_restore --single-transaction replaces a populated database"
      tail -40 "$WORK/pg_restore_single_transaction.out"
    fi
    pg_restore --exit-on-error --clean --if-exists --transaction-size=10 \
      -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres \
      tests/data/postgresql-15.18-pgrestore.dump \
      > "$WORK/pg_restore_transaction_size.out" 2>&1
    archive_sized_status=$?
    if [[ $archive_sized_status -ne 0 ]]; then
      bad "pg_restore --transaction-size replaces a populated database"
      tail -40 "$WORK/pg_restore_transaction_size.out"
    fi
    restart_p3 || exit 1
    archive_observed=$(capture psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -At -F '|' \
      -v ON_ERROR_STOP=1 -c "
        SELECT count(*) FROM app.entry;
        SELECT state,n FROM app.entry_counts ORDER BY state;
        SELECT nextval('app.ticket_seq');
      ")
    expected_archive_observed=$'2\nsad|1\nhappy|1\n30'
    if [[ $archive_single_status -eq 0
          && $archive_sized_status -eq 0
          && "$archive_observed" == "$expected_archive_observed" ]]; then
      ok "ownerful parallel/single/sized pg_restore, clean replacement and restart"
    else
      bad "PostgreSQL 15.18 custom archive restore result"
      printf 'expected:\n%s\nobserved:\n%s\n' \
        "$expected_archive_observed" "$archive_observed"
    fi
  fi
fi
fi

# --- curated differential SQL corpus (rows + SQLSTATEs must match) ----------
# Data stays byte-exact; diagnostic records retain the failing SQL line.
run_corpus() { # host port outfile file diagnostics
  local diagnostics=$5 status=0
  case "$diagnostics" in
    sqlstate|verbose|full) ;;
    *) printf 'FAIL: unknown corpus diagnostics %s\n' "$diagnostics" >&2; return 1 ;;
  esac
  # Both servers run the script with each limited query's unlimited rows
  # added (`result_order.py`), from one path their diagnostics name.
  mkdir -p "$WORK/sources"
  local source=$WORK/sources/$(basename "$4")
  python3 "$EXT/result_order.py" "$4" "$source" || return 1
  set -- "$1" "$2" "$3" "$source" "$5"
  if [[ "$1" == "$PGHOST" && "$2" == "$PGPORT" ]]; then
    PGOPTIONS="$REFERENCE_PGOPTIONS" \
      psql -h "$1" -p "$2" -U "$PGUSER" -d postgres -X -e -P pager=off \
        -v VERBOSITY=verbose -f "$4" > "$3.stdout" 2> "$3.stderr" || status=$?
  else
    psql -h "$1" -p "$2" -U "$PGUSER" -d postgres -X -e -P pager=off \
      -v VERBOSITY=verbose -f "$4" > "$3.stdout" 2> "$3.stderr" || status=$?
  fi
  if [[ "$2" == "$P3_PORT" ]] && ! server_alive "$P3_PID"; then
    echo "pos3ql exited while running $(basename "$4")"
    tail -80 "$WORK/p3.log"
    exit 1
  fi
  if [[ "$status" != 0 ]]; then
    printf 'FAIL: corpus psql client exited with status %s\n' "$status" >&2
    cat "$3.stderr" >&2
    return 1
  fi
  python3 "$EXT/differential_diagnostics.py" --source "$4" --stdout "$3.stdout" \
    --stderr "$3.stderr" --input-diagnostics verbose --diagnostics "$diagnostics" \
    > "$3" || return 1
}
# One reset statement. Dropping what an earlier CASCADE already removed is
# not an error (every statement is IF EXISTS); any other failure aborts the
# run, naming the statement, so a server that cannot drop an object cannot
# leak it into later fixtures unnoticed.
reset_exec() { # host port statement
  local output
  if ! output=$(psql -h "$1" -p "$2" -U "$PGUSER" -d postgres -X -q \
    -v ON_ERROR_STOP=1 -c "$3" 2>&1 >/dev/null); then
    printf 'FAIL: reset statement failed on %s:%s\n  %s\n%s\n' "$1" "$2" "$3" "$output" >&2
    exit 1
  fi
}
# The rows of a reset query (one statement per line).
reset_rows() { # host port query [psql options...]
  local host=$1 port=$2 query=$3
  shift 3
  psql -h "$host" -p "$port" -U "$PGUSER" -d postgres -X -A -t -q \
    -v ON_ERROR_STOP=1 "$@" -c "$query" || {
    printf 'FAIL: reset query failed on %s:%s\n  %s\n' "$host" "$port" "$query" >&2
    exit 1
  }
}
reset_user_extensions() { # host port
  local extension rows
  rows=$(reset_rows "$1" "$2" "SELECT extname FROM pg_extension WHERE extname <> 'plpgsql' ORDER BY extname DESC") || exit 1
  while IFS= read -r extension; do
    [[ -z "$extension" ]] && continue
    extension=${extension//\"/\"\"}
    reset_exec "$1" "$2" "DROP EXTENSION IF EXISTS \"$extension\" CASCADE"
  done <<<"$rows"
}
reset_user_routines() { # host port
  local routine kind drop rows
  rows=$(reset_rows "$1" "$2" "SELECT CASE WHEN p.prokind = 'a' AND p.pronargs = 0 THEN left(p.oid::regprocedure::text, -2) || '(*)' ELSE p.oid::regprocedure::text END, p.prokind FROM pg_proc AS p JOIN pg_namespace AS n ON n.oid = p.pronamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')" -F $'\t') || exit 1
  while IFS=$'\t' read -r routine kind; do
    [[ -z "$routine" ]] && continue
    case "$kind" in
    a) drop='DROP AGGREGATE' ;;
    p) drop='DROP PROCEDURE' ;;
    *) drop='DROP FUNCTION' ;;
    esac
    reset_exec "$1" "$2" "$drop IF EXISTS $routine CASCADE"
  done <<<"$rows"
}
reset_user_relations() { # host port
  local schema relation relkind drop rows
  rows=$(reset_rows "$1" "$2" "SELECT n.nspname, c.relname, c.relkind FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND c.relkind IN ('r', 'p', 'm', 'v', 'S', 'f') AND NOT (c.relkind = 'S' AND EXISTS (SELECT 1 FROM pg_depend AS d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')))" -F $'\t') || exit 1
  while IFS=$'\t' read -r schema relation relkind; do
    [[ -z "$relation" ]] && continue
    schema=${schema//\"/\"\"}
    relation=${relation//\"/\"\"}
    case "$relkind" in
    m) drop='DROP MATERIALIZED VIEW' ;;
    r | p) drop='DROP TABLE' ;;
    v) drop='DROP VIEW' ;;
    S) drop='DROP SEQUENCE' ;;
    f) drop='DROP FOREIGN TABLE' ;;
    *)
      printf 'FAIL: unexpected reset relation kind %q\n' "$relkind" >&2
      exit 1
      ;;
    esac
    reset_exec "$1" "$2" "$drop IF EXISTS \"$schema\".\"$relation\" CASCADE"
  done <<<"$rows"
}
# Schemas, standalone types, public collations and operator families (which
# outlive a dropped operator class), foreign-data wrappers and roles a fixture
# leaves behind would otherwise collide with a later fixture's (or a later
# run's on a reused reference cluster) objects of the same name. The public
# schema gets back its shipped comment.
# Only roles created after the run's first reset (OIDs above its baseline) are
# dropped, so roles that predate the run on a shared reference server survive;
# pos3ql servers are disposable, so every role it did not bootstrap is dropped.
reset_user_objects() { # host port role-baseline
  local statement rows
  rows=$(reset_rows "$1" "$2" "SELECT 'DROP PUBLICATION IF EXISTS ' || quote_ident(pubname) FROM pg_publication UNION ALL SELECT 'DROP FOREIGN DATA WRAPPER IF EXISTS ' || quote_ident(fdwname) || ' CASCADE' FROM pg_foreign_data_wrapper UNION ALL SELECT 'DROP SCHEMA IF EXISTS ' || quote_ident(nspname) || ' CASCADE' FROM pg_namespace WHERE nspname NOT IN ('public', 'information_schema') AND nspname NOT LIKE 'pg\\_%' UNION ALL SELECT 'DROP TYPE IF EXISTS ' || quote_ident(n.nspname) || '.' || quote_ident(t.typname) || ' CASCADE' FROM pg_type AS t JOIN pg_namespace AS n ON n.oid = t.typnamespace WHERE n.nspname = 'public' AND t.typtype IN ('c', 'd', 'e', 'r') AND (t.typrelid = 0 OR (SELECT c.relkind FROM pg_class AS c WHERE c.oid = t.typrelid) = 'c') UNION ALL SELECT 'DROP COLLATION IF EXISTS ' || quote_ident(n.nspname) || '.' || quote_ident(c.collname) || ' CASCADE' FROM pg_collation AS c JOIN pg_namespace AS n ON n.oid = c.collnamespace WHERE n.nspname = 'public' UNION ALL SELECT 'DROP OPERATOR FAMILY IF EXISTS public.' || quote_ident(f.opfname) || ' USING ' || quote_ident(a.amname) || ' CASCADE' FROM pg_opfamily AS f JOIN pg_am AS a ON a.oid = f.opfmethod WHERE f.opfnamespace = 'public'::regnamespace UNION ALL SELECT 'COMMENT ON SCHEMA public IS ''standard public schema''' UNION ALL SELECT 'DROP OWNED BY ' || quote_ident(rolname) || ' CASCADE; DROP ROLE IF EXISTS ' || quote_ident(rolname) FROM pg_roles WHERE oid > $3 AND rolname <> current_user") || exit 1
  while IFS= read -r statement; do
    [[ -z "$statement" ]] && continue
    reset_exec "$1" "$2" "$statement"
  done <<<"$rows"
}
role_baseline() { # host port
  psql -h "$1" -p "$2" -U "$PGUSER" -d postgres -X -A -t -q -c "SELECT max(oid) FROM pg_roles"
}
reset_corpus_pair() {
  [[ -n "${PG_ROLE_BASELINE:-}" ]] || PG_ROLE_BASELINE=$(role_baseline "$PGHOST" "$PGPORT")
  reset_user_extensions "$PGHOST" "$PGPORT"
  reset_user_extensions 127.0.0.1 "$P3_PORT"
  reset_user_relations "$PGHOST" "$PGPORT"
  reset_user_relations 127.0.0.1 "$P3_PORT"
  reset_user_routines "$PGHOST" "$PGPORT"
  reset_user_routines 127.0.0.1 "$P3_PORT"
  reset_user_objects "$PGHOST" "$PGPORT" "$PG_ROLE_BASELINE"
  reset_user_objects 127.0.0.1 "$P3_PORT" 16383
}

if [[ "$RUN_CORPUS" == 1 ]]; then
# The differential corpora assume an empty pos3ql catalog.
restart_p3_fresh || exit 1
echo "=== differential SQL corpus (real PostgreSQL vs pos3ql) ==="
reset_corpus_pair
corpus_ordinal=0
for f in "$EXT"/differential/*.sql; do
  n=$(basename "$f" .sql)
  if [[ -n "$FAST_CORPUS_ONLY" && "$n" != "$FAST_CORPUS_ONLY" ]] \
      || [[ -n "$FAST_CORPUS_EXCLUDE" && "$n" == "$FAST_CORPUS_EXCLUDE" ]]; then
    corpus_ordinal=$((corpus_ordinal + 1))
    continue
  fi
  if (( corpus_ordinal % FAST_CORPUS_SHARDS != FAST_CORPUS_SHARD )); then
    corpus_ordinal=$((corpus_ordinal + 1))
    continue
  fi
  run_corpus "$PGHOST" "$PGPORT" "$WORK/$n.pg" "$f" sqlstate || exit 1
  run_corpus 127.0.0.1 "$P3_PORT" "$WORK/$n.p3" "$f" sqlstate || exit 1
  if diff -u "$WORK/$n.pg" "$WORK/$n.p3" > "$WORK/$n.diff"; then ok "corpus: $n"
  else
    bad "corpus: $n"
    head -40 "$WORK/$n.diff"
    printf '%s\n' 'PostgreSQL diagnostics:'
    cat "$WORK/$n.pg.stderr"
    printf '%s\n' 'pos3ql diagnostics:'
    cat "$WORK/$n.p3.stderr"
  fi
  reset_corpus_pair
  corpus_ordinal=$((corpus_ordinal + 1))
done
fi

if [[ "$RUN_AUX" == 1 ]]; then

# These are unmodified inputs from PostgreSQL's own regression suite. Run the
# selected dependency-closed schedule against both engines; PostgreSQL remains
# the output and SQLSTATE oracle.
if [[ "$AUXILIARY_PHASE" == all || "$AUXILIARY_PHASE" == pg_regress ]]; then
echo "=== vendored PostgreSQL regression inputs ==="
reset_corpus_pair
if (set -o pipefail; "$PY" -u "$EXT/postgres_regress_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" \
    --setup "$EXT/postgres_regress_setup.sql" \
    --manifest "$EXT/postgres_regress_schedule.tsv" \
    --shard-index "$POSTGRES_REGRESS_SHARD" \
    --shard-count "$POSTGRES_REGRESS_SHARDS" \
    --max-print "${POSTGRES_REGRESS_MAX_PRINT:-30}" --progress \
    2>&1 | tee "$WORK/postgres-regress.out"); then
  ok "vendored PostgreSQL regression inputs ($(tail -1 "$WORK/postgres-regress.out"))"
else
  bad "vendored PostgreSQL regression inputs"
  cat "$WORK/postgres-regress.out"
fi
reset_corpus_pair
fi

# --- exact-error corpora (diagnostics must match) ---------------------------
# Each phase owns its fixed 64-table test budget.  Reusing the curated corpus
# server made otherwise independent checks fail only after its catalog filled.
if [[ "$AUXILIARY_PHASE" == all || "$AUXILIARY_PHASE" == exact ]]; then
restart_p3_fresh || exit 1
echo "=== exact-error corpora (diagnostics must match) ==="
# initdb draws the OIDs of what it creates after importing the platform's
# collations from one counter, so those objects' absolute OIDs depend on the
# reference's locale and ICU set, and the fixtures compare offsets only.
# pos3ql numbers them as the pinned CI image does, whose last imported
# collation is OID 13231; rebasing the reference's numbers onto that
# collation makes this check exact on the CI image and portable elsewhere.
initdb_objects="'dsnowball_init'::regproc::oid::int8, 'information_schema'::regnamespace::oid::int8, (SELECT oid::int8 FROM pg_extension WHERE extname = 'plpgsql'), (SELECT oid::int8 FROM pg_language WHERE lanname = 'plpgsql')"
reference_numbering=$(psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres -X -A -t -c \
  "SELECT d - c + 13231, n - c + 13231, e - c + 13231, l - c + 13231 FROM (SELECT $initdb_objects, (SELECT max(oid)::int8 FROM pg_collation)) AS reference(d, n, e, l, c)" 2>&1)
p3_numbering=$(psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -X -A -t \
  -c "SELECT $initdb_objects" 2>&1)
if [[ "$reference_numbering" == "$p3_numbering" ]]; then ok "initdb numbering of the pinned reference image"
else
  bad "initdb numbering of the pinned reference image"
  printf 'PostgreSQL (rebased): %s\npos3ql:               %s\n' "$reference_numbering" "$p3_numbering"
fi
# Every DETAIL, HINT, QUERY and CONTEXT line is compared. Round-robin slices
# of the sorted fixture list run each fixture in exactly one shard.
exact_ordinal=0
for f in "$EXT"/differential_exact/*.sql; do
  exact_ordinal=$((exact_ordinal + 1))
  (( (exact_ordinal - 1) % EXACT_SHARDS == EXACT_SHARD )) || continue
  n=$(basename "$f" .sql)
  if [[ -n "$EXACT_ONLY" ]]; then
    selected=0
    for only in $EXACT_ONLY; do
      [[ "$n" == "$only" || "$n" == "${only}_"* ]] && selected=1
    done
    (( selected )) || continue
  fi
  # Each fixture starts from an empty catalog on both servers, so objects a
  # fixture leaves behind neither fill the fixed budgets nor show up in a
  # later fixture's catalog queries.
  reset_corpus_pair
  run_corpus "$PGHOST" "$PGPORT" "$WORK/$n.pg" "$f" full || exit 1
  run_corpus 127.0.0.1 "$P3_PORT" "$WORK/$n.p3" "$f" full || exit 1
  if diff -u "$WORK/$n.pg" "$WORK/$n.p3" > "$WORK/$n.diff"; then ok "exact errors: $n"
  else
    bad "exact errors: $n"
    head -40 "$WORK/$n.diff"
    printf '%s\n' 'PostgreSQL diagnostics:'
    cat "$WORK/$n.pg.stderr"
    printf '%s\n' 'pos3ql diagnostics:'
    cat "$WORK/$n.p3.stderr"
  fi
done
fi

# --- COPY binary round-trip (binary data cannot be fed through a psql corpus) -
if [[ "$AUXILIARY_PHASE" == all || "$AUXILIARY_PHASE" == copy ]]; then
restart_p3_fresh || exit 1
echo "=== COPY binary round-trip (real PostgreSQL vs pos3ql) ==="
if "$PY" "$EXT/copy_binary_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/copybin.out" 2>&1; then
  ok "COPY binary round-trip ($(tail -1 "$WORK/copybin.out"))"
else
  bad "COPY binary round-trip"; cat "$WORK/copybin.out"
fi
if (set -o pipefail
    "$PY" -u "$EXT/atomic_writes_diff.py" --pg "$PGPORT" --host "$PGHOST" --user "$PGUSER" \
      --binary "$P3_BIN" --work "$WORK/atomic-writes" \
      2>&1 | tee "$WORK/atomic-writes.out"); then
  ok "atomic writes during held object GETs ($(tail -1 "$WORK/atomic-writes.out"))"
else
  bad "atomic writes during held object GETs"
fi
fi

# --- generated type fidelity matrix ----------------------------------------
if [[ "$AUXILIARY_PHASE" == all || "$AUXILIARY_PHASE" == types ]]; then
restart_p3_fresh || exit 1
echo "=== accepted-type fidelity matrix (real PostgreSQL vs pos3ql) ==="
if "$PY" -u "$EXT/catalog_snapshot_diff.py" \
    --host "$PGHOST" --port "$PGPORT" --user "$PGUSER" --database postgres \
    --report-database catalog_reports_diff \
    --metadata-output "$EVIDENCE/catalog-metadata.json" \
    --output "$EVIDENCE/catalog-postgresql.json" > "$EVIDENCE/catalog-reference.log" 2>&1 \
  && "$PY" tools/generate-pg18-view-definitions.py \
    --metadata "$EVIDENCE/catalog-metadata.json" \
    --source "PostgreSQL 18.6 comparison service" \
    --mode check --output src/sql/catalog_view_definitions.rs \
    >> "$EVIDENCE/catalog-reference.log" 2>&1 \
  && "$PY" tools/generate-pg18-type-layouts.py \
    --metadata "$EVIDENCE/catalog-metadata.json" \
    --source "PostgreSQL 18.6 comparison service" \
    --mode check --output src/sql/type_layouts.rs \
    >> "$EVIDENCE/catalog-reference.log" 2>&1 \
  && "$PY" -u "$EXT/catalog_snapshot_diff.py" \
    --host 127.0.0.1 --port "$P3_PORT" --user "$PGUSER" --database postgres \
    --report-database catalog_reports_diff \
    --reference "$EVIDENCE/catalog-postgresql.json" \
    --output "$EVIDENCE/catalog-pos3ql.json" > "$EVIDENCE/catalog-comparison.log" 2>&1; then
  ok "catalog row visibility ($(tail -1 "$EVIDENCE/catalog-comparison.log"))"
else
  bad "catalog row visibility"
  cat "$EVIDENCE/catalog-reference.log" "$EVIDENCE/catalog-comparison.log" 2>/dev/null
fi
restart_p3_fresh || exit 1
if "$PY" "$EXT/result_column_capacity_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/result-column-capacity.out" 2>&1; then
  ok "result-column capacity differential ($(tail -1 "$WORK/result-column-capacity.out"))"
else
  bad "result-column capacity differential"; cat "$WORK/result-column-capacity.out"
fi
if "$PY" "$EXT/relation_column_capacity_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/relation-column-capacity.out" 2>&1; then
  ok "relation-column capacity differential ($(tail -1 "$WORK/relation-column-capacity.out"))"
else
  bad "relation-column capacity differential"; cat "$WORK/relation-column-capacity.out"
fi
if "$PY" "$EXT/join_capacity_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/join-capacity.out" 2>&1; then
  ok "join capacity differential ($(tail -1 "$WORK/join-capacity.out"))"
else
  bad "join capacity differential"; cat "$WORK/join-capacity.out"
fi
if "$PY" "$EXT/type_database_isolation_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" --user "$PGUSER" > "$WORK/type-database-isolation.out" 2>&1; then
  ok "database-local type moves ($(tail -1 "$WORK/type-database-isolation.out"))"
else
  bad "database-local type moves"; cat "$WORK/type-database-isolation.out"
fi
if "$PY" "$EXT/role_identity_diff.py" --host "$PGHOST" --pg "$PGPORT" --p3 "$P3_PORT" --user "$PGUSER" --output "$WORK/role-identities.json" > "$WORK/role-identities.out" 2>&1; then
  ok "connection role identity ($(tail -1 "$WORK/role-identities.out"))"
else
  bad "connection role identity"; cat "$WORK/role-identities.out"
fi
if "$PY" "$EXT/type_fidelity_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/type_fidelity.out" 2>&1; then
  ok "accepted-type fidelity matrix ($(tail -1 "$WORK/type_fidelity.out"))"
else
  bad "accepted-type fidelity matrix"; cat "$WORK/type_fidelity.out"
fi
fi

# --- LISTEN / NOTIFY (cross-connection; needs two live connections per engine) -
if [[ "$AUXILIARY_PHASE" == all || "$AUXILIARY_PHASE" == listen ]]; then
restart_p3_fresh || exit 1
echo "=== LISTEN / NOTIFY (real PostgreSQL vs pos3ql) ==="
if "$PY" "$EXT/listen_notify_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/listen.out" 2>&1; then
  ok "LISTEN / NOTIFY ($(grep '^ok:' "$WORK/listen.out" | tail -1))"
else
  bad "LISTEN / NOTIFY"; cat "$WORK/listen.out"
fi
fi

# --- extended-protocol binary composites (parameters and results) -------------
if [[ "$AUXILIARY_PHASE" == all || "$AUXILIARY_PHASE" == composites ]]; then
restart_p3_fresh || exit 1
echo "=== binary composites (real PostgreSQL vs pos3ql) ==="
if "$PY" "$EXT/binary_param_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" > "$WORK/binparam.out" 2>&1; then
  ok "binary composites ($(tail -1 "$WORK/binparam.out"))"
else
  bad "binary composites"; cat "$WORK/binparam.out"
fi
fi
fi

# --- vendored sqllogictest replay (real PostgreSQL is the oracle) ----------
# Query-block sharded: all files, all statements; this shard runs its slice of
# the read-only query blocks.
if [[ "$RUN_SLT" == 1 ]]; then
  # The curated corpora intentionally leave some objects alive. Give the
  # SQLLogicTest files the full bounded catalog: one file creates 64 primary-key
  # tables, exactly matching both configured pools.
  echo "=== restart pos3ql (fresh table space for sqllogictest) ==="
  restart_p3_fresh || exit 1
  echo "=== sqllogictest replay (query shard $SLT_QUERY_SHARD/$SLT_QUERY_SHARDS) ==="
  if "$PY" "$EXT/slt_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" --limit "$SLT_LIMIT" \
       --max-unsupported "$SLT_UNSUPPORTED_BUDGET" \
       --query-shards "$SLT_QUERY_SHARDS" --query-shard "$SLT_QUERY_SHARD" \
       vendor/test/sqllogictest/test/*.test vendor/test/sqllogictest/test/evidence/*.test \
       "$EXT"/sqllogictest/*.test \
       > "$WORK/slt.out" 2>&1; then
    ok "sqllogictest replay ($(grep '^TOTAL' "$WORK/slt.out"))"
  else bad "sqllogictest replay"; tail -40 "$WORK/slt.out"; fi
fi

if [[ "$RUN_FUZZ" == 1 ]]; then
  # The corpus replay fills pos3ql's bounded table catalog to its limit, so give
  # the generative fuzzer its own fresh instance (a clean table space) rather
  # than letting its schema setup fail against a full catalog.
  echo "=== restart pos3ql (fresh table space for the fuzzer) ==="
  restart_p3_fresh || exit 1

  # --- generative differential fuzzer (gated by a ratchet budget) ----------
  echo "=== generative fuzzer (start=$FUZZ_START count=$FUZZ_COUNT seed=$FUZZ_SEED, divergence budget=$FUZZ_BUDGET, unsupported budget=$FUZZ_UNSUPPORTED_BUDGET) ==="
  "$PY" "$EXT/fuzz_diff.py" --pg "$PGPORT" --p3 "$P3_PORT" \
    --start "$FUZZ_START" --count "$FUZZ_COUNT" --seed "$FUZZ_SEED" \
    --max-unsupported "$FUZZ_UNSUPPORTED_BUDGET" \
    > "$WORK/fuzz.out" 2>&1 || true
  DIV=$(grep -oE 'divergence=[0-9]+' "$WORK/fuzz.out" | tail -1 | cut -d= -f2)
  DIV=${DIV:-unknown}
  UNSUP=$(grep -oE 'unsupported=[0-9]+' "$WORK/fuzz.out" | tail -1 | cut -d= -f2)
  UNSUP=${UNSUP:-unknown}
  grep '^TOTAL' "$WORK/fuzz.out"
  if [[ ! "$DIV" =~ ^[0-9]+$ || ! "$UNSUP" =~ ^[0-9]+$ ]]; then
    # No complete summary means the fuzzer crashed before finishing.
    bad "fuzzer produced no complete result"; tail -40 "$WORK/fuzz.out"
  elif (( UNSUP > FUZZ_UNSUPPORTED_BUDGET )); then
    bad "fuzzer has unsupported statements ($UNSUP > $FUZZ_UNSUPPORTED_BUDGET)"
    grep -A3 '^unsupported breakdown:' "$WORK/fuzz.out" | head -60
  elif (( DIV <= FUZZ_BUDGET )); then
    ok "fuzzer within budgets (divergence $DIV <= $FUZZ_BUDGET, unsupported $UNSUP <= $FUZZ_UNSUPPORTED_BUDGET)"
  else
    bad "fuzzer over budget ($DIV > $FUZZ_BUDGET)"; grep -A3 DIVERGENCE "$WORK/fuzz.out" | head -60
  fi
fi

echo ""
echo "passed: $PASS  failed: $FAIL"
[[ $FAIL -eq 0 ]]
