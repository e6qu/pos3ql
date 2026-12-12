#!/usr/bin/env python3
"""SQL worker reload stress: mixed client load while sql_workers moves
between 1 and max_sql_workers through configuration reloads, then kill -9
under load and recovery.

Each client owns its rows, so the checks need no reference database:
- every acknowledged autocommit insert and transaction is stored exactly
  once, and each statement's sequence value is used by one row only;
- every read sees exactly its own acknowledged writes;
- each reload either applies (SHOW sql_workers follows the file) or, for an
  out-of-range value, keeps the count and increases the failure counter;
- after kill -9 during load, every acknowledged write survives once, and a
  write whose acknowledgement was lost is stored at most once.

Determinism: --seed fixes each client's statement mix and the reload
sequence; thread interleaving still varies, which is the point.

Env: P3_BIN, P3_CONF, P3_PORT, P3_OPERATIONS_PORT, P3_LOG, P3_INITIAL_PID.
The configuration must set max_sql_workers; the script restores its
sql_workers line before it exits and leaves no server running.
"""

import argparse
import math
import os
import random
import re
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.request

import psycopg


def connect(port, *, timeout=30):
    deadline = time.monotonic() + timeout
    while True:
        try:
            return psycopg.connect(
                host="127.0.0.1",
                port=port,
                user="postgres",
                dbname="postgres",
                autocommit=True,
                connect_timeout=max(2, math.ceil(deadline - time.monotonic())),
            )
        except psycopg.OperationalError:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise
            time.sleep(min(remaining, 0.1))


def wait_for_bindable_port(port):
    deadline = time.time() + 30
    while time.time() < deadline:
        probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            probe.bind(("127.0.0.1", port))
            return
        except OSError:
            time.sleep(0.1)
        finally:
            probe.close()
    raise SystemExit(f"port {port} did not become bindable after kill -9")


def metrics(port):
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/metrics", timeout=30) as reply:
        text = reply.read().decode()
    values = {}
    for line in text.splitlines():
        if line and not line.startswith("#"):
            name, value = line.rsplit(" ", 1)
            values[name] = float(value)
    return values


class ConfigFile:
    """Rewrites the sql_workers line; rename keeps every reload's read whole."""

    def __init__(self, path):
        self.path = path
        with open(path) as file:
            self.original = file.read()
        match = re.search(r"^max_sql_workers\s*=\s*(\d+)", self.original, re.M)
        if not match or not re.search(r"^sql_workers\s*=", self.original, re.M):
            raise SystemExit("configuration must set max_sql_workers and sql_workers")
        self.max_workers = int(match.group(1))

    def write(self, text):
        temporary = self.path + ".reload"
        with open(temporary, "w") as file:
            file.write(text)
        os.replace(temporary, self.path)

    def set_workers(self, workers):
        self.write(
            re.sub(r"^sql_workers\s*=.*$", f"sql_workers = {workers}", self.original, flags=re.M)
        )

    def restore(self):
        self.write(self.original)


class Client(threading.Thread):
    """One connection's mixed load and its record of acknowledged work."""

    def __init__(self, port, index, seed, stop, first_row):
        super().__init__(daemon=True)
        self.port, self.index, self.stop = port, index, stop
        self.random = random.Random(seed * 1000 + index)
        # Rows from first_row on are this load's; earlier loads' rows of the
        # same client stay in the table.
        self.first_row = self.next_row = first_row
        self.acknowledged = {}  # row -> sequence value
        self.transactions = 0
        self.in_flight = set()  # rows whose acknowledgement may be lost
        self.transaction_in_flight = False
        self.failure = None

    def run(self):
        try:
            with connect(self.port) as connection:
                while not self.stop.is_set():
                    self.step(connection.cursor())
        except Exception as error:  # noqa: BLE001 - reported by the main thread
            if not (self.stop.crashing and isinstance(error, psycopg.Error)):
                self.failure = f"client {self.index}: {error!r}"

    def insert(self, cursor):
        row = self.next_row
        self.next_row += 1
        self.in_flight.add(row)
        cursor.execute(
            "INSERT INTO worker_rows VALUES (%s, %s, nextval('worker_ids')) RETURNING id",
            (self.index, row),
        )
        self.acknowledged[row] = cursor.fetchone()[0]
        self.in_flight.discard(row)

    def step(self, cursor):
        choice = self.random.random()
        if choice < 0.4:
            self.insert(cursor)
        elif choice < 0.65:
            row = self.next_row
            self.next_row += 1
            self.in_flight.add(row)
            self.transaction_in_flight = True
            cursor.execute("BEGIN")
            cursor.execute(
                "UPDATE worker_counts SET transactions = transactions + 1 WHERE client = %s",
                (self.index,),
            )
            cursor.execute(
                "INSERT INTO worker_rows VALUES (%s, %s, nextval('worker_ids')) RETURNING id",
                (self.index, row),
            )
            value = cursor.fetchone()[0]
            if choice < 0.5:
                # Two-phase commit: the second phase usually runs on another
                # worker than the first.
                cursor.execute(f"PREPARE TRANSACTION 'worker_{self.index}_{row}'")
                cursor.execute(f"COMMIT PREPARED 'worker_{self.index}_{row}'")
            else:
                cursor.execute("COMMIT")
            self.acknowledged[row] = value
            self.transactions += 1
            self.in_flight.discard(row)
            self.transaction_in_flight = False
        elif choice < 0.85:
            cursor.execute(
                "SELECT count(*), coalesce(sum(id), 0) FROM worker_rows "
                "WHERE client = %s AND row >= %s",
                (self.index, self.first_row),
            )
            count, total = cursor.fetchone()
            expected = (len(self.acknowledged), sum(self.acknowledged.values()))
            if (count, total) != expected:
                raise AssertionError(
                    f"client {self.index} read {(count, total)}, acknowledged {expected}"
                )
        else:
            # A cursor's rows come back over several steps.
            cursor.execute("BEGIN")
            cursor.execute(
                "DECLARE scan CURSOR FOR SELECT g, md5(g::text) FROM generate_series(1, 2000) g"
            )
            fetched = 0
            while True:
                cursor.execute("FETCH 400 FROM scan")
                rows = cursor.fetchall()
                if not rows:
                    break
                fetched += len(rows)
            cursor.execute("COMMIT")
            if fetched != 2000:
                raise AssertionError(f"client {self.index} fetched {fetched} cursor rows")


class Stop(threading.Event):
    crashing = False


def run_load(port, clients, seed, seconds, during, first_row=0):
    stop = Stop()
    workers = [Client(port, index, seed, stop, first_row) for index in range(clients)]
    for worker in workers:
        worker.start()
    during(stop, seconds)
    stop.set()
    for worker in workers:
        worker.join(60)
        if worker.is_alive():
            raise SystemExit(f"client {worker.index} did not finish")
        if worker.failure:
            raise SystemExit(worker.failure)
    return workers


def verify(port, clients, context):
    """Every acknowledged write is stored once; lost acknowledgements at most once."""
    with connect(port) as connection:
        cursor = connection.cursor()
        cursor.execute("SELECT client, row, id FROM worker_rows")
        stored = {}
        for client, row, value in cursor.fetchall():
            stored.setdefault(client, {})[row] = value
        cursor.execute("SELECT client, transactions FROM worker_counts")
        counts = dict(cursor.fetchall())
        cursor.execute("SELECT count(*), count(DISTINCT id) FROM worker_rows")
        rows, distinct = cursor.fetchone()
        cursor.execute("SELECT last_value FROM worker_ids")
        last_value = cursor.fetchone()[0]
    if rows != distinct:
        raise SystemExit(f"{context}: {rows - distinct} sequence values used twice")
    # Phases reuse client numbers with disjoint row ranges; judge per number.
    acknowledged, in_flight, committed, uncertain = {}, {}, {}, {}
    for client in clients:
        acknowledged.setdefault(client.index, {}).update(client.acknowledged)
        in_flight.setdefault(client.index, set()).update(client.in_flight)
        committed[client.index] = committed.get(client.index, 0) + client.transactions
        uncertain[client.index] = uncertain.get(client.index, 0) + int(
            client.transaction_in_flight
        )
    for index, sent in acknowledged.items():
        mine = stored.get(index, {})
        for row, value in sent.items():
            if mine.get(row) != value:
                raise SystemExit(
                    f"{context}: client {index} row {row} acknowledged with id "
                    f"{value}, stored {mine.get(row)}"
                )
        extra = set(mine) - set(sent) - in_flight[index]
        if extra:
            raise SystemExit(f"{context}: client {index} stored unsent rows {sorted(extra)[:10]}")
        if not committed[index] <= counts[index] <= committed[index] + uncertain[index]:
            raise SystemExit(
                f"{context}: client {index} committed {committed[index]} "
                f"transactions, stored {counts[index]}"
            )
        beyond = sorted(value for value in mine.values() if value > last_value)
        if beyond:
            raise SystemExit(
                f"{context}: client {index} stored ids {beyond[:10]} above the "
                f"sequence's last value {last_value}"
            )
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seed", type=int, default=20261202)
    parser.add_argument("--clients", type=int, default=6)
    parser.add_argument("--seconds", type=float, default=20)
    parser.add_argument("--reload-interval", type=float, default=0.25)
    args = parser.parse_args()

    binary, port = os.environ["P3_BIN"], int(os.environ["P3_PORT"])
    operations = int(os.environ["P3_OPERATIONS_PORT"])
    config = ConfigFile(os.environ["P3_CONF"])
    log = open(os.environ["P3_LOG"], "ab")
    pid = int(os.environ["P3_INITIAL_PID"])
    process = None
    reloads = random.Random(args.seed)

    try:
        with connect(port) as connection:
            cursor = connection.cursor()
            cursor.execute("DROP TABLE IF EXISTS worker_rows, worker_counts")
            cursor.execute("DROP SEQUENCE IF EXISTS worker_ids")
            cursor.execute("CREATE SEQUENCE worker_ids")
            cursor.execute(
                "CREATE TABLE worker_rows (client int, row int, id bigint NOT NULL, "
                "PRIMARY KEY (client, row))"
            )
            cursor.execute("CREATE TABLE worker_counts (client int PRIMARY KEY, transactions int)")
            cursor.execute(
                "INSERT INTO worker_counts SELECT g, 0 FROM generate_series(0, %s) g",
                (args.clients - 1,),
            )
        before = metrics(operations)
        applied = {"successes": 0, "failures": 0, "counts": set()}

        def reload_repeatedly(stop, seconds):
            deadline = time.time() + seconds
            # Walk 1 -> max -> 1 first, then random values and invalid ones.
            plan = [1, config.max_workers, 1]
            with connect(port) as control:
                cursor = control.cursor()
                while time.time() < deadline:
                    workers = plan.pop(0) if plan else reloads.choice(
                        [1, config.max_workers, reloads.randint(1, config.max_workers), 0,
                         config.max_workers + 1]
                    )
                    cursor.execute("SHOW sql_workers")
                    current = cursor.fetchone()[0]
                    config.set_workers(workers)
                    cursor.execute("SELECT pg_reload_conf()")
                    valid = 1 <= workers <= config.max_workers
                    expected = str(workers) if valid else current
                    cursor.execute("SHOW sql_workers")
                    shown = cursor.fetchone()[0]
                    if shown != expected:
                        raise SystemExit(f"sql_workers = {workers} reloaded, SHOW gives {shown}")
                    applied["successes" if valid else "failures"] += 1
                    if valid:
                        applied["counts"].add(workers)
                    time.sleep(reloads.uniform(0, args.reload_interval))

        reloaded = run_load(port, args.clients, args.seed, args.seconds, reload_repeatedly)
        rows = verify(port, reloaded, "after reloads")
        after = metrics(operations)
        for kind in ("successes", "failures"):
            name = f"pos3ql_sql_workers_reload_{kind}_total"
            if after[name] - before[name] != applied[kind]:
                raise SystemExit(f"{name} grew by {after[name] - before[name]}, expected {applied[kind]}")
        steps = sum(value for name, value in after.items() if name.startswith("pos3ql_sql_worker_steps_total"))
        used = [
            name for name, value in after.items()
            if name.startswith("pos3ql_sql_worker_steps_total") and value > before.get(name, 0)
        ]
        if len(used) < 2:
            raise SystemExit(f"only {used} ran steps across {sorted(applied['counts'])} workers")
        print(
            f"reloads: {applied['successes']} applied, {applied['failures']} refused; "
            f"{rows} rows; {int(steps)} steps on {len(used)} workers"
        )

        # kill -9 while clients write, then recover from the bucket.
        config.set_workers(config.max_workers)
        with connect(port) as control:
            control.execute("SELECT pg_reload_conf()")

        def crash(stop, seconds):
            time.sleep(seconds)
            stop.crashing = True
            os.kill(pid, signal.SIGKILL)

        crashed = run_load(
            port, args.clients, args.seed + 1, args.seconds / 4, crash, first_row=1_000_000
        )
        # The killed server is the caller's child, which reaps it only after
        # this script exits; its closed listener shows it is gone.
        wait_for_bindable_port(port)
        process = subprocess.Popen([binary, "--config", config.path], stdout=log, stderr=log)
        # With the injected object-store delay, recovering the writes can
        # outlast the driver's default connection timeout.
        with connect(port, timeout=180) as connection:
            # A transaction prepared before the crash but never committed is
            # unacknowledged; roll it back so it holds no locks or slots.
            for (gid,) in connection.execute(
                "SELECT gid FROM pg_prepared_xacts WHERE gid LIKE 'worker\\_%'"
            ).fetchall():
                connection.execute(f"ROLLBACK PREPARED '{gid}'")
        rows = verify(port, reloaded + crashed, "after kill -9")
        with connect(port) as connection:
            shown = connection.execute("SHOW sql_workers").fetchone()[0]
        if shown != str(config.max_workers):
            raise SystemExit(f"restart read sql_workers = {config.max_workers}, SHOW gives {shown}")
        lost = sum(len(client.in_flight) for client in crashed)
        print(f"kill -9 under load: {rows} rows recovered, {lost} unacknowledged writes at most once")
    finally:
        config.restore()
        if process is not None:
            process.send_signal(signal.SIGKILL)
            process.wait()


if __name__ == "__main__":
    main()
