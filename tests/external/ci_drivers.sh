#!/usr/bin/env bash
# Differential driver conformance: run real PostgreSQL client drivers (pgJDBC,
# jackc/pgx, node-postgres, Npgsql) against a real PostgreSQL AND against pos3ql, and
# diff each driver's transcript. Every driver exercises the wire protocol its
# own way — extended-protocol binds, binary parameter/result formats, and the
# DatabaseMetaData / catalog introspection ORMs and tools issue — so a mismatch
# in any of those shows up as a diff.
#
# Drivers are fetched at CI time (never committed), matching the psycopg
# differential job; only the small test programs in drivers/ are in-tree.
#
# Env: PGHOST/PGPORT/PGUSER (reference PostgreSQL), P3_PORT (pos3ql listen port).

set -u
cd "$(dirname "$0")/../.." || exit
DRV=tests/external/drivers

PGHOST=${PGHOST:-127.0.0.1}
PGPORT=${PGPORT:-5432}
PGUSER=${PGUSER:-postgres}
export PGHOST PGPORT PGUSER
P3_PORT=${P3_PORT:-15599}
: "${POS3QL_VENV:?set the pinned Python test environment}"
: "${POS3QL_DRIVER_EVIDENCE:?set the client evidence directory}"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/pos3ql-drivers.XXXXXX") || exit 1

PASS=0 FAIL=0
ok()  { PASS=$((PASS+1)); echo "PASS: $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL: $1"; }
cleanup() {
  if [[ -n "${P3_PID:-}" ]]; then
    kill "$P3_PID" 2>/dev/null || true
    wait "$P3_PID" 2>/dev/null || true
  fi
  mkdir -p "$POS3QL_DRIVER_EVIDENCE"
  find "$WORK" -maxdepth 1 -type f -exec cp {} "$POS3QL_DRIVER_EVIDENCE/" \;
  rm -rf "$WORK"
}
trap cleanup EXIT

# --- start pos3ql (pure SQL/protocol; object storage off) ------------------
git rev-parse HEAD > "$WORK/revision.txt" || exit 1
# POS3QL_BIN names the server to test; without it the suite builds and tests
# the release binary.
if [[ -n ${POS3QL_BIN:-} ]]; then
  [[ -x $POS3QL_BIN ]] || { echo "POS3QL_BIN is not executable: $POS3QL_BIN"; exit 1; }
else
  if ! (
    set -o pipefail
    cargo build --release --locked 2>&1 | tee "$WORK/build.log"
  ); then
    echo "build failed"
    exit 1
  fi
  POS3QL_BIN=./target/release/pos3ql
fi
cat > "$WORK/p3.conf" <<EOF
transaction_mode = mvcc
catalog_history_bytes = 16MiB
row_history_slots = 65536
listen_addr = 127.0.0.1:${P3_PORT}
data_dir = ${WORK}/p3data
query_workspace_slots = 2
max_sql_workers = 2
sql_workers = 2
object_store = off
max_tables = 64
max_indexes = 64
max_extended_statistics = 512
max_views = 64
max_materialized_views = 64
max_routines = 64
max_casts = 64
max_operators = 64
max_operator_families = 64
max_operator_classes = 64
max_triggers = 64
max_publications = 64
row_overlay_slots = 65536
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
memtable_bytes = 256MiB
max_prepared = 64
max_prepared_transactions = 8
EOF
"$POS3QL_BIN" --config "$WORK/p3.conf" > "$WORK/p3.log" 2>&1 &
P3_PID=$!
server_ready=false
for _ in $(seq 1 100); do
  if PGCONNECT_TIMEOUT=2 psql -h 127.0.0.1 -p "$P3_PORT" -U "$PGUSER" -d postgres -tAc "SELECT 1" >/dev/null 2>&1; then
    server_ready=true
    break
  fi
  kill -0 "$P3_PID" 2>/dev/null || break
  sleep 0.1
done
if [[ $server_ready != true ]]; then
  echo "FAIL: pos3ql did not accept driver connections"
  tail -80 "$WORK/p3.log"
  exit 1
fi
if ! PGCONNECT_TIMEOUT=2 psql -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" -d postgres \
    -tAc 'SHOW server_version' > "$WORK/reference-version.txt" 2>&1; then
  echo "FAIL: the PostgreSQL reference did not accept driver connections"
  cat "$WORK/reference-version.txt"
  exit 1
fi
echo "reference: $(cat "$WORK/reference-version.txt")"
"$POS3QL_VENV/bin/python" -m pip freeze > "$WORK/python-packages.txt" || exit 1

# Run a driver transcript against a host:port, writing to $1.
# $2… is the command to run (it receives host port appended).
run() { local outfile=$1; shift; local host=$1 port=$2; shift 2; "$@" "$host" "$port" > "$outfile" 2>&1; }

diff_driver() { # name  build-and-run-fn
  local name=$1 fn=$2
  if ! $fn "$WORK/$name.pg" "$PGHOST" "$PGPORT"; then
    bad "$name (PostgreSQL driver execution failed)"
    cat "$WORK/$name.pg"
    return
  fi
  if ! $fn "$WORK/$name.p3" 127.0.0.1 "$P3_PORT"; then
    bad "$name (pos3ql driver execution failed)"
    cat "$WORK/$name.p3"
    return
  fi
  if diff -u "$WORK/$name.pg" "$WORK/$name.p3" > "$WORK/$name.diff"; then
    ok "$name ($(wc -l < "$WORK/$name.pg" | tr -d ' ') lines match)"
  else
    bad "$name"; cat "$WORK/$name.diff"
  fi
}

# The same raw protocol assertions run against both servers. Snapshot names
# and positions differ; visible rows and SQLSTATEs must agree.
replication_snapshot_probe() {
  POS3QL_HOST=$2 POS3QL_PORT=$3 \
    POS3QL_WIRE_PROBE=test_replication_snapshot_lifetime \
    python3 tests/external/wire_probe.py > "$1" 2>&1
}
diff_driver replication-snapshot replication_snapshot_probe

partition_move_probe() {
  POS3QL_HOST=$2 POS3QL_PORT=$3 \
    POS3QL_WIRE_PROBE=test_partition_move_deferred_constraints \
    python3 tests/external/wire_probe.py > "$1" 2>&1
}
diff_driver partition-move partition_move_probe

# Exercise real Python clients and migration tools; do not substitute raw SQL
# for their generated queries or normalize failed application operations.
for suite in psycopg2 sqlalchemy alembic; do
  python_client() {
    "$POS3QL_VENV/bin/python" "$DRV/python_clients.py" --suite "$suite" \
      --host "$2" --port "$3" --user "$PGUSER" --database postgres > "$1" 2>&1
  }
  diff_driver "$suite" python_client
done

# Retain the complete live catalog comparison separately from executable
# client tests. Missing entries remain visible; this is not a support claim.
if ! "$POS3QL_VENV/bin/python" tests/external/builtin_inventory.py \
    --reference-host "$PGHOST" --reference-port "$PGPORT" \
    --candidate-host 127.0.0.1 --candidate-port "$P3_PORT" \
    --user "$PGUSER" --database postgres --revision "$(git rev-parse HEAD)" \
    --output "$WORK/builtin-inventory.json"; then
  bad "built-in catalog inventory capture"
fi

# Functions retain arguments, local values and completed writes across a real
# client wait. Compare both protocols and cancellation cleanup with PostgreSQL.
function_progress() {
  "$POS3QL_VENV/bin/python" "$DRV/function_progress.py" --user "$PGUSER" "$2" "$3" > "$1" 2>&1
}
diff_driver function-progress function_progress

# --- pgJDBC (Java) ---------------------------------------------------------
JDBC_VER=42.7.4
JDBC_SHA256=188976721ead8e8627eb6d8389d500dccc0c9bebd885268a3047180274a6031e
JDBC_URL="https://repo.maven.apache.org/maven2/org/postgresql/postgresql/$JDBC_VER/postgresql-$JDBC_VER.jar"
JAR="$DRV/.artifacts/postgresql-$JDBC_VER.jar"
verify_jdbc() {
  printf '%s  %s\n' "$JDBC_SHA256" "$1" | shasum -a 256 --check --status \
    && jar tf "$1" >/dev/null
}
if command -v javac >/dev/null; then
  # Publish only verified bytes to the CI cache; every restored artifact is
  # checked again. Failed responses never become Java classpath entries.
  if [[ ! -e "$JAR" ]]; then
    if curl --fail --silent --show-error --location --retry 2 --retry-all-errors \
        --connect-timeout 10 --max-time 30 -o "$WORK/jdbc.jar" "$JDBC_URL" \
        && verify_jdbc "$WORK/jdbc.jar"; then
      mkdir -p "$DRV/.artifacts" && mv "$WORK/jdbc.jar" "$JAR"
    fi
  fi
  if [[ -f "$JAR" ]] && verify_jdbc "$JAR"; then
    if javac -cp "$JAR" -d "$WORK" "$DRV/JdbcTest.java"; then
      jdbc() { java -cp "$WORK:$JAR" JdbcTest "$2" "$3" > "$1" 2>&1; }
      diff_driver jdbc jdbc
    else
      bad "jdbc (fixture compilation failed)"
    fi
  else
    bad "jdbc (driver artifact unavailable or invalid)"
  fi
else
  echo "SKIP: jdbc (no javac)"
fi

# --- jackc/pgx (Go) --------------------------------------------------------
if command -v go >/dev/null; then
  GD="$WORK/gopgx"; mkdir -p "$GD"; cp "$DRV/pgx_driver.go" "$GD/main.go"
  # Build once so Go's fetch/toolchain-download noise stays out of the runtime
  # transcript (`go run`'s first invocation would print `go: downloading …`).
  ( cd "$GD" && go mod init pgxdrv >/dev/null 2>&1 \
      && go get github.com/jackc/pgx/v5@latest >/dev/null 2>&1 \
      && go build -o pgxbin main.go >/dev/null 2>&1 )
  if [[ -x "$GD/pgxbin" ]]; then
    pgx() { "$GD/pgxbin" "$2" "$3" > "$1" 2>&1; }
    diff_driver pgx pgx
  else
    bad "pgx (build failed)"; ( cd "$GD" && go build -o pgxbin main.go ) 2>&1 | head -20
  fi
else
  echo "SKIP: pgx (no go)"
fi

# --- node-postgres (Node) --------------------------------------------------
if command -v node >/dev/null; then
  ND="$WORK/node"; mkdir -p "$ND"; cp "$DRV/node_test.js" "$ND/"
  ( cd "$ND" && npm init -y >/dev/null 2>&1 && npm install pg@8 >/dev/null 2>&1 )
  nodedrv() { ( cd "$ND" && node node_test.js "$2" "$3" ) > "$1" 2>&1; }
  diff_driver node nodedrv
else
  echo "SKIP: node (no node)"
fi

# --- Npgsql (.NET) --------------------------------------------------------
# Build once from the locked packages and keep restore/build logs apart
# from the transcript produced by both runs of the same assembly.
NPGSQL_DIR="$WORK/npgsql"
if cp -R "$DRV/npgsql" "$NPGSQL_DIR" && (
  cd "$NPGSQL_DIR" || exit 1
  export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1
  dotnet --version > "$WORK/dotnet-version.txt" &&
    dotnet restore --locked-mode --source https://api.nuget.org/v3/index.json &&
    dotnet build --no-restore --configuration Release --output "$NPGSQL_DIR/out"
) > "$WORK/npgsql-build.log" 2>&1; then
  npgsql() { run "$1" "$2" "$3" dotnet "$NPGSQL_DIR/out/NpgsqlDriver.dll"; }
  diff_driver npgsql npgsql
else
  bad "npgsql (locked restore or build failed)"
  cat "$WORK/npgsql-build.log"
fi

echo ""
echo "passed: $PASS  failed: $FAIL"
[[ $FAIL -eq 0 ]]
