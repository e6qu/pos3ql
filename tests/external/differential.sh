#!/usr/bin/env bash
# Run the same SQL corpus against PostgreSQL 18 and pos3ql.
# Compare sent commands, data, tags, and source-positioned SQLSTATEs;
# exact-error fixtures also compare primary messages.
#
# Usage: tests/external/differential.sh [--keep]
#
# POS3QL_DIFF_ONLY selects corpus and exact-diagnostics fixtures by name or
# number prefix, separated by spaces (default all).

set -u
cd "$(dirname "$0")/../.." || exit
EXT=tests/external
DIFFERENTIAL_TRANSACTION_CONFIG=$(< "$EXT/differential-capacities.conf") || exit 1
ROOT_VENV=${POS3QL_VENV:-target/external-venv}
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
KEEP=${1:-}

PGBIN=${POS3QL_PGBIN:-/opt/homebrew/opt/postgresql@18/bin}
REFERENCE_HOST=${POS3QL_REFERENCE_PG_HOST:-}
REFERENCE_PORT=${POS3QL_REFERENCE_PG_PORT:-}
REFERENCE_DATABASE=${POS3QL_REFERENCE_PG_DATABASE:-postgres}
if [[ -n "$REFERENCE_HOST" ]]; then
  # Auxiliary oracles address both servers by loopback port, not by host name.
  if [[ "$REFERENCE_HOST" != 127.0.0.1 ]]; then
    printf '%s\n' 'FAIL: this corpus harness requires POS3QL_REFERENCE_PG_HOST=127.0.0.1; forward a remote reference to a loopback port' >&2
    exit 1
  fi
  if [[ -z "$REFERENCE_PORT" || -z "${POS3QL_REFERENCE_PSQL:-}" ]]; then
    printf '%s\n' 'FAIL: an external PostgreSQL reference requires both POS3QL_REFERENCE_PG_PORT and POS3QL_REFERENCE_PSQL'
    exit 1
  fi
  PSQL=$POS3QL_REFERENCE_PSQL
  PG_PORT=$REFERENCE_PORT
  REFERENCE_MODE=external
else
  PSQL="$PGBIN/psql"
  REFERENCE_MODE=local
fi

# A developer machine can already have a PostgreSQL or pos3ql instance on the
# historical defaults. Pick an unused pair for the hermetic local run; an
# explicit port remains an explicit contract and fails before startup if busy.
. "$EXT/liveness.sh"
trap release_test_ports EXIT

choose_local_ports() {
  local requested_pg=${POS3QL_DIFF_PG_PORT:-}
  local requested_p3=${POS3QL_DIFF_P3_PORT:-}
  PG_PORT=$(claim_test_port "$requested_pg" 15498 15598) || exit 1
  P3_PORT=$(claim_test_port "$requested_p3" 15499 15599) || exit 1
}

if [[ "$REFERENCE_MODE" == local ]]; then
  choose_local_ports
else
  P3_PORT=$(claim_test_port "${POS3QL_DIFF_P3_PORT:-}" 15499 15599) || exit 1
fi
FUZZ_COUNT=${POS3QL_FUZZ_COUNT:-0}
FUZZ_SEED=${POS3QL_FUZZ_SEED:-1}
DIFF_OBJECT_PREFIX=${POS3QL_DIFF_OBJECT_STORE_PREFIX:-}
CORPUS_SHARD=${POS3QL_DIFF_CORPUS_SHARD:-}
CORPUS_SHARD_INDEX=0
CORPUS_SHARD_COUNT=1
CORPUS_SHARD_MODE=full

if [[ "$CORPUS_SHARD" == none ]]; then
  CORPUS_SHARD_MODE=none
elif [[ -n "$CORPUS_SHARD" ]]; then
  if [[ ! "$CORPUS_SHARD" =~ ^([0-9]+)-of-([1-9][0-9]*)$ ]]; then
    printf 'FAIL: POS3QL_DIFF_CORPUS_SHARD must be INDEX-of-COUNT or none\n'
    exit 1
  fi
  CORPUS_SHARD_MODE=split
  CORPUS_SHARD_INDEX=${BASH_REMATCH[1]}
  CORPUS_SHARD_COUNT=${BASH_REMATCH[2]}
  if (( CORPUS_SHARD_INDEX >= CORPUS_SHARD_COUNT )); then
    printf 'FAIL: POS3QL_DIFF_CORPUS_SHARD index must be smaller than count\n'
    exit 1
  fi
fi

# A sharded run has one explicitly assigned owner for the non-corpus probes.
# Repeating them in every shard needlessly consumes the fixed CI time budget.
if [[ "$CORPUS_SHARD_MODE" != full && -z "${POS3QL_DIFF_AUXILIARY+x}" ]]; then
  printf '%s\n' 'FAIL: sharded differential runs require POS3QL_DIFF_AUXILIARY'
  exit 1
fi
if [[ "$CORPUS_SHARD_MODE" != full ]]; then
  DIFF_AUXILIARY=$POS3QL_DIFF_AUXILIARY
else
  DIFF_AUXILIARY=all
fi
case "$DIFF_AUXILIARY" in
all | none | exact | copy | types | grouping | slt | pg_regress) ;;
*)
  printf 'FAIL: POS3QL_DIFF_AUXILIARY must be all, none, exact, copy, types, grouping, slt, or pg_regress (got %q)\n' "$DIFF_AUXILIARY"
  exit 1
  ;;
esac
SLT_QUERY_SHARD=${POS3QL_SLT_QUERY_SHARD:-0}
SLT_QUERY_SHARDS=${POS3QL_SLT_QUERY_SHARDS:-1}
POSTGRES_REGRESS_SHARD=${POS3QL_POSTGRES_REGRESS_SHARD:-0}
POSTGRES_REGRESS_SHARDS=${POS3QL_POSTGRES_REGRESS_SHARDS:-1}
if ! [[ "$SLT_QUERY_SHARD" =~ ^[0-9]+$ && "$SLT_QUERY_SHARDS" =~ ^[1-9][0-9]*$ ]] \
    || (( SLT_QUERY_SHARD >= SLT_QUERY_SHARDS )); then
  printf 'FAIL: POS3QL_SLT_QUERY_SHARD must be in [0, POS3QL_SLT_QUERY_SHARDS) (got %q/%q)\n' \
    "$SLT_QUERY_SHARD" "$SLT_QUERY_SHARDS"
  exit 1
fi
if ! [[ "$POSTGRES_REGRESS_SHARD" =~ ^[0-9]+$ \
    && "$POSTGRES_REGRESS_SHARDS" =~ ^[1-9][0-9]*$ ]] \
    || (( POSTGRES_REGRESS_SHARD >= POSTGRES_REGRESS_SHARDS )); then
  printf 'FAIL: POS3QL_POSTGRES_REGRESS_SHARD must be in [0, POS3QL_POSTGRES_REGRESS_SHARDS) (got %q/%q)\n' \
    "$POSTGRES_REGRESS_SHARD" "$POSTGRES_REGRESS_SHARDS"
  exit 1
fi
EXACT_SHARD=${POS3QL_EXACT_SHARD:-0}
EXACT_SHARDS=${POS3QL_EXACT_SHARDS:-1}
if ! [[ "$EXACT_SHARD" =~ ^[0-9]+$ && "$EXACT_SHARDS" =~ ^[1-9][0-9]*$ ]] \
    || (( EXACT_SHARD >= EXACT_SHARDS )); then
  printf 'FAIL: POS3QL_EXACT_SHARD must be in [0, POS3QL_EXACT_SHARDS) (got %q/%q)\n' \
    "$EXACT_SHARD" "$EXACT_SHARDS"
  exit 1
fi
want_auxiliary() { [[ "$DIFF_AUXILIARY" == all || "$DIFF_AUXILIARY" == "$1" ]]; }
DIFF_ONLY=${POS3QL_DIFF_ONLY:-}
if ! [[ "$DIFF_ONLY" =~ ^[A-Za-z0-9_\ ]*$ ]]; then
  printf '%s\n' 'FAIL: POS3QL_DIFF_ONLY must be fixture names or number prefixes separated by spaces'
  exit 1
fi
# Whether fixture $1 is one POS3QL_DIFF_ONLY selects.
fixture_selected() {
  [[ -z "$DIFF_ONLY" ]] && return 0
  local only
  for only in $DIFF_ONLY; do
    [[ "$1" == "$only" || "$1" == "${only}_"* ]] && return 0
  done
  return 1
}

corpus_file_count=0
for corpus_file in "$EXT"/differential/*.sql; do
  [[ -f "$corpus_file" ]] || continue
  corpus_file_count=$((corpus_file_count + 1))
done
if [[ "$CORPUS_SHARD_MODE" == split ]] && (( CORPUS_SHARD_COUNT > corpus_file_count )); then
  printf 'FAIL: POS3QL_DIFF_CORPUS_SHARD count exceeds the corpus count\n'
  exit 1
fi

if [[ "${POS3QL_DIFF_OBJECT_STORE:-off}" == "on" && -z "$DIFF_OBJECT_PREFIX" ]]; then
  printf '%s\n' 'FAIL: durable differential runs require POS3QL_DIFF_OBJECT_STORE_PREFIX'
  exit 1
fi

PASS=0
FAIL=0
ok()  { PASS=$((PASS+1)); printf 'PASS: %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf 'FAIL: %s\n' "$1"; }

WORK=$(mktemp -d /tmp/pos3ql-diff.XXXXXX)
cleanup() {
  local status=$?
  if (( status != 0 || FAIL != 0 )) && [[ -f "$WORK/p3.log" ]]; then
    printf '%s\n' 'pos3ql server log after differential failure:' >&2
    tail -100 "$WORK/p3.log" >&2
  fi
  [[ -n "${P3_PID:-}" ]] && kill "$P3_PID" 2>/dev/null
  if [[ "$REFERENCE_MODE" == local && -d "$WORK/pgdata" ]]; then
    "$PGBIN/pg_ctl" -D "$WORK/pgdata" stop -m immediate >/dev/null 2>&1
  fi
  release_test_ports
  [[ -n "${SOCKDIR:-}" ]] && rm -rf "$SOCKDIR"
  if [[ "$KEEP" == "--keep" ]]; then
    printf 'work dir kept: %s\n' "$WORK"
  else
    rm -rf "$WORK"
  fi
  trap - EXIT
  exit "$status"
}
trap cleanup EXIT

if [[ "$REFERENCE_MODE" == local ]]; then
  printf '=== reference: %s ===\n' "$("$PGBIN/postgres" --version)"
else
  if ! reference_version=$("$PSQL" -h "$REFERENCE_HOST" -p "$PG_PORT" -U postgres -d "$REFERENCE_DATABASE" -X -t -A -c 'SHOW server_version' 2>&1); then
    printf 'FAIL: external PostgreSQL reference is unavailable: %s\n' "$reference_version"
    exit 1
  fi
  printf '=== reference: PostgreSQL %s ===\n' "$reference_version"
fi

if python3 "$EXT/result_diff.py" >/dev/null; then
  ok "differential result comparator"
else
  bad "differential result comparator"
  exit 1
fi

# A local reference is hermetic. The explicitly configured external mode is
# used only by CI's disposable PostgreSQL 18 service, avoiding a second server
# installation in its five-minute coverage worker.
if [[ "$REFERENCE_MODE" == local ]]; then
  if ! "$PGBIN/initdb" -D "$WORK/pgdata" -U postgres -A trust --encoding=UTF8 --lc-collate=C --lc-ctype=C \
    > "$WORK/initdb.log" 2>&1; then
    bad initdb
    cat "$WORK/initdb.log"
    exit 1
  fi
  SOCKDIR=$(mktemp -d /tmp/pos3ql-pgsock.XXXX)
  "$PGBIN/pg_ctl" -D "$WORK/pgdata" -o "-p $PG_PORT -k $SOCKDIR -c listen_addresses=127.0.0.1 -c timezone=UTC -c max_prepared_transactions=8 -c wal_level=logical -c extension_control_path='$REFERENCE_EXTENSION_CONTROL_PATH'" \
    -l "$WORK/pg.log" start >/dev/null || { bad "pg start"; exit 1; }
fi

# pos3ql (object storage off by default: this suite is pure SQL semantics).
# POS3QL_EXTRA_CONF appends config lines — the forced-spill mode runs the
# same corpora with a deliberately tiny memtable over a real bucket, so
# every query also exercises the spill/checkpoint/read-back path.
# POS3QL_BIN names the server to test (coverage passes its instrumented
# build); without it the suite builds and tests the release binary.
if [[ -n ${POS3QL_BIN:-} ]]; then
  [[ -x $POS3QL_BIN ]] || { bad "POS3QL_BIN is not executable: $POS3QL_BIN"; exit 1; }
else
  cargo build --release -q || { bad build; exit 1; }
  POS3QL_BIN=./target/release/pos3ql
fi
cat > "$WORK/p3.conf" <<EOF
listen_addr = 127.0.0.1:${P3_PORT}
data_dir = ${WORK}/p3data
query_workspace_slots = 4
max_sql_workers = 4
sql_workers = 3
object_store = ${POS3QL_DIFF_OBJECT_STORE:-off}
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
memtable_bytes = ${POS3QL_DIFF_MEMTABLE:-256MiB}
extension_control_path = ${EXTENSION_CONTROL_PATH}
${POS3QL_EXTRA_CONF:-}
EOF
if [[ -n "$DIFF_OBJECT_PREFIX" ]]; then
  printf 'object_store_prefix = %scorpus/\n' "$DIFF_OBJECT_PREFIX" >> "$WORK/p3.conf"
fi
# A leftover server on our port would silently answer the readiness probe
# below and the whole run would test a stale binary. Refuse to start.
if nc -z 127.0.0.1 "$P3_PORT" 2>/dev/null; then
  bad "port $P3_PORT is already in use (stale pos3ql from an earlier run?) — kill it first"
  exit 1
fi

"$POS3QL_BIN" --config "$WORK/p3.conf" > "$WORK/p3.log" 2>&1 &
P3_PID=$!

for _ in {1..50}; do
  "$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -d "$REFERENCE_DATABASE" -X -q -c "SELECT 1" >/dev/null 2>&1 && break
  sleep 0.1
done
P3_READY=0
for _ in {1..50}; do
  if "$PSQL" -h 127.0.0.1 -p "$P3_PORT" -U postgres -X -q -c "SELECT 1" >/dev/null 2>&1; then
    P3_READY=1
    break
  fi
  sleep 0.1
done
# The probe succeeding proves *a* server answered — make sure it is ours.
if [[ $P3_READY -ne 1 ]] || ! server_alive "$P3_PID"; then
  bad "pos3ql did not accept connections at startup (see $WORK/p3.log)"
  tail -20 "$WORK/p3.log"
  exit 1
fi

# pos3ql publishes logical changes from every write. A reference below
# `wal_level = logical` warns on CREATE PUBLICATION, and the corpora compare
# warnings, so the oracle must run at pos3ql's level.
reference_wal_level=$("$PSQL" -h 127.0.0.1 -p "$PG_PORT" -U postgres -d "$REFERENCE_DATABASE" \
  -X -t -A -c 'SHOW wal_level' 2>&1)
if [[ "$reference_wal_level" != logical ]]; then
  bad "the PostgreSQL reference must run with wal_level = logical (found $reference_wal_level)"
  exit 1
fi

# Data stays byte-exact; diagnostic records retain the failing SQL line.
run_corpus() { # port name file diagnostics
  local diagnostics=$4 status=0
  case "$diagnostics" in
    sqlstate|verbose) ;;
    *) printf 'FAIL: unknown corpus diagnostics %s\n' "$diagnostics" >&2; return 1 ;;
  esac
  printf 'RUN: differential: %s\n' "$2"
  # Both servers run the script with each limited query's unlimited rows
  # added (`result_order.py`), from one path their diagnostics name.
  mkdir -p "$WORK/sources"
  local source=$WORK/sources/$(basename "$3")
  python3 "$EXT/result_order.py" "$3" "$source" || return 1
  set -- "$1" "$2" "$source" "$4"
  if [[ "$1" == "$PG_PORT" ]]; then
    PGOPTIONS="$REFERENCE_PGOPTIONS" \
      "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$REFERENCE_DATABASE" -X -e -P pager=off \
        -v VERBOSITY=verbose -f "$3" > "$WORK/$2.stdout" 2> "$WORK/$2.stderr" || status=$?
  else
    "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -X -e -P pager=off \
      -v VERBOSITY=verbose -f "$3" > "$WORK/$2.stdout" 2> "$WORK/$2.stderr" || status=$?
  fi
  if [[ "$1" == "$P3_PORT" ]] && ! server_alive "$P3_PID"; then
    bad "pos3ql exited during $(basename "$3")"
    printf '%s\n' 'Last client transcript:'
    tail -40 "$WORK/$2.stdout"
    cat "$WORK/$2.stderr"
    printf '%s\n' 'Server log:'
    tail -80 "$WORK/p3.log"
    wait "$P3_PID"
    printf 'pos3ql exit status: %s\n' "$?"
    exit 1
  fi
  if [[ "$status" != 0 ]]; then
    printf 'FAIL: corpus psql client exited with status %s\n' "$status" >&2
    cat "$WORK/$2.stderr" >&2
    return 1
  fi
  python3 "$EXT/differential_diagnostics.py" --source "$3" --stdout "$WORK/$2.stdout" \
    --stderr "$WORK/$2.stderr" --input-diagnostics verbose --diagnostics "$diagnostics" > "$WORK/$2" || return 1
}
reset_user_extensions() { # port
  local database=postgres
  [[ "$1" == "$PG_PORT" ]] && database=$REFERENCE_DATABASE
  "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -A -t -q \
    -c "SELECT extname FROM pg_extension WHERE extname LIKE 'pos3ql_%' ORDER BY extname DESC" |
  while IFS= read -r extension; do
    [[ -z "$extension" ]] && continue
    extension=${extension//\"/\"\"}
    "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -q \
      -c "DROP EXTENSION \"$extension\" CASCADE" >/dev/null 2>&1
  done
}

# Independent external suites share one bounded catalog. Drop their user
# relations between suites without replacing `public`, whose identity and ACLs
# are PostgreSQL-visible state.
reset_user_relations() { # port
  local database=postgres
  [[ "$1" == "$PG_PORT" ]] && database=$REFERENCE_DATABASE
  "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -A -t -q \
    -F $'\t' \
    -c "SELECT n.nspname, c.relname, c.relkind FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND c.relkind IN ('r', 'p', 'm', 'v', 'S', 'f')" |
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
      printf 'FAIL: unexpected reset relation kind %q\n' "$relkind"
      return 1
      ;;
    esac
    "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -q \
      -c "$drop \"$schema\".\"$relation\" CASCADE" >/dev/null 2>&1
  done
}

reset_user_routines() { # port
  local database=postgres
  [[ "$1" == "$PG_PORT" ]] && database=$REFERENCE_DATABASE
  "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -A -t -q \
    -F $'\t' \
    -c "SELECT p.oid::regprocedure, p.prokind FROM pg_proc AS p JOIN pg_namespace AS n ON n.oid = p.pronamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')" |
  while IFS=$'\t' read -r routine kind; do
    [[ -z "$routine" ]] && continue
    case "$kind" in
    a) drop='DROP AGGREGATE' ;;
    p) drop='DROP PROCEDURE' ;;
    *) drop='DROP FUNCTION' ;;
    esac
    "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -q \
      -c "$drop $routine CASCADE" >/dev/null 2>&1
  done
}

# Schemas, standalone types, public collations, foreign-data wrappers and
# roles a fixture leaves behind would otherwise collide with a later fixture's
# (or a later run's on a reused reference cluster) objects of the same name.
# Only roles created after the run's first reset (OIDs above its baseline) are
# dropped, so roles that predate the run on a shared reference server survive;
# pos3ql servers are disposable, so every role it did not bootstrap is dropped.
reset_user_objects() { # port role-baseline
  local database=postgres
  [[ "$1" == "$PG_PORT" ]] && database=$REFERENCE_DATABASE
  "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -A -t -q \
    -c "SELECT 'DROP FOREIGN DATA WRAPPER ' || quote_ident(fdwname) || ' CASCADE' FROM pg_foreign_data_wrapper UNION ALL SELECT 'DROP SCHEMA ' || quote_ident(nspname) || ' CASCADE' FROM pg_namespace WHERE nspname NOT IN ('public', 'information_schema') AND nspname NOT LIKE 'pg\\_%' UNION ALL SELECT 'DROP TYPE ' || quote_ident(n.nspname) || '.' || quote_ident(t.typname) || ' CASCADE' FROM pg_type AS t JOIN pg_namespace AS n ON n.oid = t.typnamespace WHERE n.nspname = 'public' AND t.typtype IN ('c', 'd', 'e', 'r') AND (t.typrelid = 0 OR (SELECT c.relkind FROM pg_class AS c WHERE c.oid = t.typrelid) = 'c') UNION ALL SELECT 'DROP COLLATION ' || quote_ident(n.nspname) || '.' || quote_ident(c.collname) || ' CASCADE' FROM pg_collation AS c JOIN pg_namespace AS n ON n.oid = c.collnamespace WHERE n.nspname = 'public' UNION ALL SELECT 'DROP OWNED BY ' || quote_ident(rolname) || ' CASCADE; DROP ROLE ' || quote_ident(rolname) FROM pg_roles WHERE oid > $2 AND rolname <> current_user" |
  while IFS= read -r statement; do
    [[ -z "$statement" ]] && continue
    "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -q -c "$statement" >/dev/null 2>&1
  done
}
role_baseline() { # port
  local database=postgres
  [[ "$1" == "$PG_PORT" ]] && database=$REFERENCE_DATABASE
  "$PSQL" -h 127.0.0.1 -p "$1" -U postgres -d "$database" -X -A -t -q -c "SELECT max(oid) FROM pg_roles"
}
reset_pair() {
  [[ -n "${PG_ROLE_BASELINE:-}" ]] || PG_ROLE_BASELINE=$(role_baseline "$PG_PORT")
  reset_user_extensions "$PG_PORT"
  reset_user_extensions "$P3_PORT"
  reset_user_relations "$PG_PORT"
  reset_user_relations "$P3_PORT"
  reset_user_routines "$PG_PORT"
  reset_user_routines "$P3_PORT"
  reset_user_objects "$PG_PORT" "$PG_ROLE_BASELINE"
  reset_user_objects "$P3_PORT" 16383
}

restart_pos3ql_clean() {
  kill "$P3_PID" 2>/dev/null
  wait "$P3_PID" 2>/dev/null
  rm -rf "$WORK/p3data"
  "$POS3QL_BIN" --config "$WORK/p3.conf" > "$WORK/p3.log" 2>&1 &
  P3_PID=$!
  for _ in {1..50}; do
    "$PSQL" -h 127.0.0.1 -p "$P3_PORT" -U postgres -X -q -c "SELECT 1" >/dev/null 2>&1 && return
    sleep 0.1
  done
  bad "pos3ql did not restart with clean differential state"
  tail -40 "$WORK/p3.log"
  exit 1
}

printf '%s\n' '=== corpus diffs (real PostgreSQL vs pos3ql) ==='
reset_pair
corpus_ordinal=0
if [[ "$CORPUS_SHARD_MODE" != none ]]; then
  for f in $EXT/differential/*.sql; do
    if (( corpus_ordinal % CORPUS_SHARD_COUNT != CORPUS_SHARD_INDEX )); then
      corpus_ordinal=$((corpus_ordinal + 1))
      continue
    fi
    name=$(basename "$f" .sql)
    if ! fixture_selected "$name"; then
      corpus_ordinal=$((corpus_ordinal + 1))
      continue
    fi
    run_corpus "$PG_PORT" "$name.pg" "$f" sqlstate || exit 1
    run_corpus "$P3_PORT" "$name.p3" "$f" sqlstate || exit 1
    if diff -u "$WORK/$name.pg" "$WORK/$name.p3" > "$WORK/$name.diff"; then
      ok "differential: $name"
    else
      bad "differential: $name"
      cat "$WORK/$name.diff"
      printf '%s\n' 'PostgreSQL diagnostics:'
      cat "$WORK/$name.pg.stderr"
      printf '%s\n' 'pos3ql diagnostics:'
      cat "$WORK/$name.p3.stderr"
    fi
    reset_pair
    corpus_ordinal=$((corpus_ordinal + 1))
  done
fi

if want_auxiliary pg_regress; then
printf '%s\n' '' '=== vendored PostgreSQL regression inputs ==='
reset_pair
if (set -o pipefail; "$ROOT_VENV/bin/python" -u "$EXT/postgres_regress_diff.py" \
    --pg "$PG_PORT" --p3 "$P3_PORT" \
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
reset_pair
fi

if want_auxiliary exact; then
# Exact-error corpora compare SQLSTATEs and primary messages at each SQL line.
# Secondary diagnostic fields are excluded; stdout remains byte-exact.


printf '%s\n' '' '=== exact-error corpora (message wording must match) ==='
restart_pos3ql_clean
exact_ordinal=0
for f in $EXT/differential_exact/*.sql; do
  exact_ordinal=$((exact_ordinal + 1))
  (( (exact_ordinal - 1) % EXACT_SHARDS == EXACT_SHARD )) || continue
  name=$(basename "$f" .sql)
  fixture_selected "$name" || continue
  run_corpus "$PG_PORT" "$name.pg" "$f" verbose || exit 1
  run_corpus "$P3_PORT" "$name.p3" "$f" verbose || exit 1
  if diff -u "$WORK/$name.pg" "$WORK/$name.p3" > "$WORK/$name.diff"; then
    ok "exact errors: $name"
  else
    bad "exact errors: $name"
    cat "$WORK/$name.diff"
    printf '%s\n' 'PostgreSQL diagnostics:'
    cat "$WORK/$name.pg.stderr"
    printf '%s\n' 'pos3ql diagnostics:'
    cat "$WORK/$name.p3.stderr"
  fi
  reset_pair
done
fi

if want_auxiliary copy; then
printf '%s\n' '' '=== binary COPY (wire bytes + cross-load) ==='
restart_pos3ql_clean
if [[ -x "$ROOT_VENV/bin/python" ]]; then
  if "$ROOT_VENV/bin/python" "$EXT/copy_binary_diff.py" \
       --pg "$PG_PORT" --p3 "$P3_PORT" > "$WORK/copy-binary.out" 2>&1; then
    ok "COPY BINARY differential"
  else
    bad "COPY BINARY differential"
    cat "$WORK/copy-binary.out"
  fi
else
  printf '%s\n' 'SKIP: COPY BINARY differential (need a psycopg venv at $POS3QL_VENV)'
fi
reset_pair
fi

if want_auxiliary types; then
printf '%s\n' '' '=== accepted-type fidelity matrix ==='
restart_pos3ql_clean
if python3 "$EXT/parameter_capacity_diff.py" --pg "$PG_PORT" --p3 "$P3_PORT" \
     > "$WORK/parameter-capacity.out" 2>&1; then
  ok "prepared-parameter capacity differential ($(tail -1 "$WORK/parameter-capacity.out"))"
else
  bad "prepared-parameter capacity differential"
  cat "$WORK/parameter-capacity.out"
fi
if python3 "$EXT/result_column_capacity_diff.py" --pg "$PG_PORT" --p3 "$P3_PORT" \
     > "$WORK/result-column-capacity.out" 2>&1; then
  ok "result-column capacity differential ($(tail -1 "$WORK/result-column-capacity.out"))"
else
  bad "result-column capacity differential"
  cat "$WORK/result-column-capacity.out"
fi
if python3 "$EXT/join_capacity_diff.py" --pg "$PG_PORT" --p3 "$P3_PORT" \
     > "$WORK/join-capacity.out" 2>&1; then
  ok "join capacity differential ($(tail -1 "$WORK/join-capacity.out"))"
else
  bad "join capacity differential"
  cat "$WORK/join-capacity.out"
fi
if [[ -x "$ROOT_VENV/bin/python" ]]; then
  if "$ROOT_VENV/bin/python" "$EXT/binary_param_diff.py" \
       --pg "$PG_PORT" --p3 "$P3_PORT" > "$WORK/binary-param.out" 2>&1; then
    ok "binary parameter/result differential"
  else
    bad "binary parameter/result differential"
    cat "$WORK/binary-param.out"
  fi
  if "$ROOT_VENV/bin/python" "$EXT/type_database_isolation_diff.py" \
       --pg "$PG_PORT" --p3 "$P3_PORT" 2>&1 | tee "$WORK/type-database-isolation.out"; then
    ok "database-local type references and enum catalog snapshots"
    cat "$WORK/type-database-isolation.out"
  else
    bad "database-local type references and enum catalog snapshots"
    cat "$WORK/type-database-isolation.out"
  fi
  if "$ROOT_VENV/bin/python" "$EXT/type_fidelity_diff.py" \
       --pg "$PG_PORT" --p3 "$P3_PORT" > "$WORK/type-fidelity.out" 2>&1; then
    ok "accepted-type fidelity matrix ($(tail -1 "$WORK/type-fidelity.out"))"
  else
    bad "accepted-type fidelity matrix"
    cat "$WORK/type-fidelity.out"
  fi
else
  printf '%s\n' 'SKIP: accepted-type fidelity matrix (need a psycopg venv at $POS3QL_VENV)'
fi
reset_pair
fi

if want_auxiliary grouping; then
printf '%s\n' '' '=== grouping capacity ==='
restart_pos3ql_clean
if python3 "$EXT/grouping_capacity_diff.py" --pg "$PG_PORT" --p3 "$P3_PORT" \
     --timeout-seconds "${POS3QL_GROUPING_QUERY_TIMEOUT_SECONDS:-120}" \
     > "$WORK/grouping-capacity.out" 2>&1; then
  ok "grouping capacity differential ($(tail -1 "$WORK/grouping-capacity.out"))"
else
  bad "grouping capacity differential"
  cat "$WORK/grouping-capacity.out"
fi
reset_pair
fi

if want_auxiliary slt; then
printf '%s\n' '' '=== vendored sqllogictest replay (real PostgreSQL is the oracle) ==='
SLT_VENV=${POS3QL_VENV:-$ROOT_VENV}
if [[ -x "$SLT_VENV/bin/python" ]] && [[ -d vendor/test/sqllogictest/test ]]; then
  # The curated corpus deliberately retains trigger targets and audit tables,
  # while SQLLogicTest owns a complete 64-table catalog. A durable run needs
  # a new object prefix as well as a new local cache for independent state.
  kill "$P3_PID" 2>/dev/null
  wait "$P3_PID" 2>/dev/null
  rm -rf "$WORK/p3data"
  SLT_CONF="$WORK/p3-slt.conf"
  if [[ -n "$DIFF_OBJECT_PREFIX" ]]; then
    sed '/^object_store_prefix = /d' "$WORK/p3.conf" > "$SLT_CONF"
    printf 'object_store_prefix = %sslt/\n' "$DIFF_OBJECT_PREFIX" >> "$SLT_CONF"
  else
    cp "$WORK/p3.conf" "$SLT_CONF"
  fi
  "$POS3QL_BIN" --config "$SLT_CONF" > "$WORK/p3.log" 2>&1 &
  P3_PID=$!
  P3_READY=0
  for _ in {1..50}; do
    if "$PSQL" -h 127.0.0.1 -p "$P3_PORT" -U postgres -X -q -c "SELECT 1" >/dev/null 2>&1; then
      P3_READY=1
      break
    fi
    sleep 0.1
  done
  if [[ $P3_READY -ne 1 ]] || ! server_alive "$P3_PID"; then
    bad "pos3ql did not restart for sqllogictest (see $WORK/p3.log)"
    tail -20 "$WORK/p3.log"
    exit 1
  fi
  SLT_LIMIT=${POS3QL_SLT_LIMIT:-600}
  if (set -o pipefail; "$SLT_VENV/bin/python" -u "$EXT/slt_diff.py" --pg "$PG_PORT" --p3 "$P3_PORT" \
       --limit "$SLT_LIMIT" \
       --query-shards "$SLT_QUERY_SHARDS" --query-shard "$SLT_QUERY_SHARD" \
       vendor/test/sqllogictest/test/*.test vendor/test/sqllogictest/test/evidence/*.test \
       "$EXT"/sqllogictest/*.test \
       2>&1 | tee "$WORK/slt.out"); then
    ok "sqllogictest differential ($(grep '^TOTAL' "$WORK/slt.out"))"
  else
    bad "sqllogictest differential"
    tail -30 "$WORK/slt.out"
  fi
else
  printf '%s\n' 'SKIP: sqllogictest replay (need a psycopg venv at $POS3QL_VENV and vendor/)'
fi

if (( FUZZ_COUNT > 0 )); then
  printf '%s\n' '' '=== generated SQL differential (PostgreSQL is the oracle) ==='
  if "$SLT_VENV/bin/python" "$EXT/fuzz_diff.py" --pg "$PG_PORT" --p3 "$P3_PORT" \
      --count "$FUZZ_COUNT" --seed "$FUZZ_SEED" --max-unsupported 0 > "$WORK/fuzz.out" 2>&1; then
    ok "generated SQL differential ($(grep '^TOTAL' "$WORK/fuzz.out"))"
  else
    bad "generated SQL differential"
    cat "$WORK/fuzz.out"
  fi
fi
fi

if [[ "$DIFF_AUXILIARY" == none ]]; then
  printf '%s\n' 'SKIP: shared exact-error, binary-COPY, type-fidelity, sqllogictest, and fuzz probes are assigned to another shard'
fi

printf '\npassed: %s  failed: %s\n' "$PASS" "$FAIL"
[[ $FAIL -eq 0 ]]
