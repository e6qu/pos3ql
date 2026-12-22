#!/usr/bin/env python3
"""Check reads, writes and cursor rows while SQL workers are reloaded.

A crash interrupts the next reload's configuration read under client load.
Recovery starts from object storage with an empty data directory. Every
acknowledged write keeps its sequence value and exactly one trigger audit row.
A write whose commit acknowledgement was lost may also survive.

Determinism: --seed fixes each client's statement mix and the reload
sequence; thread interleaving still varies, which is the point.

Env: P3_BIN, P3_CONF, P3_PORT, P3_OPERATIONS_PORT, P3_LOG, P3_INITIAL_PID.
The configuration must set max_sql_workers and data_dir. The script restores
the original configuration and stops its replacement server before it exits.
"""

import argparse
from collections import Counter
from dataclasses import dataclass
import errno
import math
import os
import random
import re
import signal
import socket
import subprocess
import tempfile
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
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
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
        if self.max_workers < 2:
            raise SystemExit("worker stress needs max_sql_workers of at least two")

    def write(self, text):
        temporary = self.path + ".reload"
        with open(temporary, "w") as file:
            file.write(text)
        os.replace(temporary, self.path)

    def set_workers(self, workers, *, data_directory=None):
        text = re.sub(
            r"^sql_workers\s*=.*$", f"sql_workers = {workers}", self.original, flags=re.M
        )
        if data_directory is not None:
            text, replaced = re.subn(
                r"^data_dir\s*=.*$", lambda _: f"data_dir = {data_directory}", text, flags=re.M
            )
            if replaced != 1:
                raise SystemExit("worker stress needs one explicit data_dir setting")
        self.write(text)

    def open_reload_pipe(self, pid):
        """Return the write end once the reactor opens the config for a reload."""
        pipe = self.path + ".reload-pipe"
        os.mkfifo(pipe, mode=0o600)
        os.replace(pipe, self.path)
        os.kill(pid, signal.SIGHUP)
        deadline = time.monotonic() + 30
        while True:
            try:
                return os.open(self.path, os.O_WRONLY | os.O_NONBLOCK)
            except OSError as error:
                if error.errno != errno.ENXIO:
                    raise
                if time.monotonic() >= deadline:
                    raise SystemExit(
                        "server did not open the configuration during reload"
                    ) from error
                time.sleep(0.01)

    def restore(self):
        self.write(self.original)


@dataclass(frozen=True)
class PendingWrite:
    row: int
    explicit: bool
    value: int | None = None


class Client(threading.Thread):
    """One connection's mixed load and its record of acknowledged work."""

    def __init__(self, port, index, seed, stop, first_row):
        super().__init__(daemon=True)
        self.port, self.index, self.stop = port, index, stop
        self.random = random.Random(seed * 1000 + index)
        # Rows from first_row on are this load's; earlier loads' rows of the
        # same client stay in the table.
        self.first_row = self.next_row = first_row
        self.acknowledged = {}  # row -> (sequence value, explicit transaction)
        self.in_flight = None  # a commit that could have reached the server
        self.completed_cursors = 0
        self.failure = None

    def run(self):
        try:
            with connect(self.port) as connection:
                while not self.stop.is_set():
                    self.step(connection.cursor())
        except Exception as error:  # noqa: BLE001 - reported by the main thread
            if not (
                self.stop.crashing
                and isinstance(error, psycopg.OperationalError)
                and error.sqlstate is None
            ):
                self.failure = f"client {self.index}: {error!r}"

    def insert(self, cursor, explicit, prepare):
        row = self.next_row
        self.next_row += 1
        if explicit:
            cursor.execute("BEGIN")
            cursor.execute(
                "UPDATE worker_counts SET transactions = transactions + 1 WHERE client = %s",
                (self.index,),
            )
        else:
            self.in_flight = PendingWrite(row, False)
        cursor.execute(
            "INSERT INTO worker_rows VALUES (%s, %s, nextval('worker_ids'), %s) RETURNING id",
            (self.index, row, explicit),
        )
        value = cursor.fetchone()[0]
        if explicit:
            if prepare:
                # The prepare can survive without publishing the insert.
                cursor.execute(f"PREPARE TRANSACTION 'worker_{self.index}_{row}'")
            self.in_flight = PendingWrite(row, True, value)
            if prepare:
                cursor.execute(f"COMMIT PREPARED 'worker_{self.index}_{row}'")
            else:
                cursor.execute("COMMIT")
        self.acknowledged[row] = (value, explicit)
        self.in_flight = None

    def step(self, cursor):
        choice = self.random.random()
        if choice < 0.65:
            self.insert(cursor, explicit=choice >= 0.4, prepare=0.4 <= choice < 0.5)
        elif choice < 0.85:
            cursor.execute(
                "SELECT count(*), coalesce(sum(id), 0) FROM worker_rows "
                "WHERE client = %s AND row >= %s",
                (self.index, self.first_row),
            )
            count, total = cursor.fetchone()
            expected = (
                len(self.acknowledged), sum(value for value, _ in self.acknowledged.values())
            )
            if (count, total) != expected:
                raise AssertionError(
                    f"client {self.index} read {(count, total)}, acknowledged {expected}"
                )
        else:
            # A cursor's rows come back over several steps.
            cursor.execute("BEGIN")
            cursor.execute(
                "DECLARE scan CURSOR FOR SELECT g, g * 3 FROM generate_series(1, 2000) g ORDER BY g"
            )
            for first in range(1, 2001, 400):
                cursor.execute("FETCH 400 FROM scan")
                rows = cursor.fetchall()
                if rows != [(value, value * 3) for value in range(first, first + 400)]:
                    raise AssertionError(
                        f"client {self.index}: cursor batch starting at {first} differs"
                    )
            cursor.execute("FETCH 1 FROM scan")
            if cursor.fetchone() is not None:
                raise AssertionError(f"client {self.index}: cursor returned more than 2000 rows")
            cursor.execute("COMMIT")
            self.completed_cursors += 1


class Stop(threading.Event):
    crashing = False


def run_load(port, clients, seed, seconds, during, first_row=0):
    stop = Stop()
    workers = [Client(port, index, seed, stop, first_row) for index in range(clients)]
    for worker in workers:
        worker.start()
    try:
        during(stop, seconds)
    finally:
        stop.set()
        deadline = time.monotonic() + 60
        for worker in workers:
            worker.join(max(0, deadline - time.monotonic()))
    for worker in workers:
        if worker.is_alive():
            raise SystemExit(f"client {worker.index} did not finish")
        if worker.failure:
            raise SystemExit(worker.failure)
    return workers


def verify(port, clients, context):
    """Compare data, audit rows and transaction counts with the client records."""
    with connect(port) as connection:
        cursor = connection.cursor()
        cursor.execute("SELECT client, row, id, explicit_transaction FROM worker_rows")
        rows = cursor.fetchall()
        stored = {}
        for client, row, value, explicit in rows:
            stored.setdefault(client, {})[row] = (value, explicit)
        cursor.execute("SELECT client, row, id, explicit_transaction FROM worker_audit")
        audit = Counter(cursor.fetchall())
        cursor.execute("SELECT client, transactions FROM worker_counts")
        counts = dict(cursor.fetchall())
        cursor.execute("SELECT last_value FROM worker_ids")
        last_value = cursor.fetchone()[0]
    keys = {(client, row) for client, row, _, _ in rows}
    values = {value for _, _, value, _ in rows}
    if len(keys) != len(rows) or len(values) != len(rows):
        raise SystemExit(f"{context}: duplicate row keys or sequence values")
    if any(value > last_value for value in values):
        raise SystemExit(f"{context}: stored a value above sequence last_value {last_value}")
    expected_audit = Counter(rows)
    if audit != expected_audit:
        missing = list((expected_audit - audit).items())[:5]
        extra = list((audit - expected_audit).items())[:5]
        raise SystemExit(f"{context}: audit mismatch, missing {missing}, extra {extra}")

    # Both phases use the same client numbers with disjoint row ranges.
    acknowledged, in_flight = {}, {}
    for client in clients:
        acknowledged.setdefault(client.index, {}).update(client.acknowledged)
        if client.in_flight is not None:
            in_flight[client.index] = client.in_flight
    if stored.keys() - acknowledged.keys() or counts.keys() != acknowledged.keys():
        raise SystemExit(f"{context}: stored an unexpected client number")
    for index, sent in acknowledged.items():
        mine = stored.get(index, {})
        for row, record in sent.items():
            if mine.get(row) != record:
                raise SystemExit(
                    f"{context}: client {index} row {row} acknowledged {record}, stored {mine.get(row)}"
                )
        extra = mine.keys() - sent.keys()
        if extra:
            pending = in_flight.get(index)
            if pending is None or extra != {pending.row}:
                raise SystemExit(f"{context}: client {index} stored unsent rows {sorted(extra)[:10]}")
            value, explicit = mine[pending.row]
            if explicit != pending.explicit or (pending.value is not None and value != pending.value):
                raise SystemExit(f"{context}: client {index} stored the wrong unacknowledged row")
        expected_count = sum(explicit for _, explicit in mine.values())
        if counts[index] != expected_count:
            raise SystemExit(
                f"{context}: client {index} stored {counts[index]} transaction effects for "
                f"{expected_count} committed transaction rows"
            )
    return len(rows)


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
            cursor.execute("DROP TABLE IF EXISTS worker_rows, worker_counts, worker_audit")
            cursor.execute("DROP SEQUENCE IF EXISTS worker_ids")
            cursor.execute("CREATE SEQUENCE worker_ids")
            cursor.execute(
                "CREATE TABLE worker_rows (client int, row int, id bigint NOT NULL, "
                "explicit_transaction boolean NOT NULL, PRIMARY KEY (client, row))"
            )
            cursor.execute(
                "CREATE TABLE worker_audit (client int, row int, id bigint, explicit_transaction boolean)"
            )
            cursor.execute(
                "CREATE OR REPLACE FUNCTION audit_worker_insert() RETURNS trigger LANGUAGE plpgsql "
                "AS $$ BEGIN INSERT INTO worker_audit VALUES "
                "(NEW.client, NEW.row, NEW.id, NEW.explicit_transaction); RETURN NEW; END $$"
            )
            cursor.execute(
                "CREATE TRIGGER worker_insert AFTER INSERT ON worker_rows FOR EACH ROW "
                "EXECUTE FUNCTION audit_worker_insert()"
            )
            cursor.execute("CREATE TABLE worker_counts (client int PRIMARY KEY, transactions int)")
            cursor.execute(
                "INSERT INTO worker_counts SELECT g, 0 FROM generate_series(0, %s) g",
                (args.clients - 1,),
            )
        before = metrics(operations)
        applied = {"successes": 0, "failures": 0, "counts": set()}

        def reload_repeatedly(stop, seconds):
            deadline = time.monotonic() + seconds
            plan = [1, config.max_workers, 1, 0, config.max_workers + 1]
            with connect(port) as control:
                cursor = control.cursor()
                while plan or time.monotonic() < deadline:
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
        used = [
            value - before.get(name, 0) for name, value in after.items()
            if name.startswith("pos3ql_sql_worker_steps_total") and value > before.get(name, 0)
        ]
        if len(used) < 2:
            raise SystemExit(f"only {len(used)} workers ran steps across {sorted(applied['counts'])}")
        completed_cursors = sum(client.completed_cursors for client in reloaded)
        if not rows or not completed_cursors:
            raise SystemExit("reload stress completed without both writes and full cursor reads")
        print(
            f"reloads: {applied['successes']} applied, {applied['failures']} refused; "
            f"{rows} rows; {completed_cursors} complete cursors; {int(sum(used))} steps "
            f"on {len(used)} workers"
        )

        next_workers = config.max_workers if after["pos3ql_sql_workers"] == 1 else 1

        def crash(stop, seconds):
            time.sleep(seconds)
            pipe = config.open_reload_pipe(pid)
            try:
                # The reader is inside the reload. Hold it before EOF, where
                # it would apply the new count.
                os.write(pipe, f"sql_workers = {next_workers}\n".encode())
                stop.crashing = True
                os.kill(pid, signal.SIGKILL)
            finally:
                os.close(pipe)

        crashed = run_load(
            port, args.clients, args.seed + 1, args.seconds / 4, crash, first_row=1_000_000
        )
        if not any(client.acknowledged or client.in_flight for client in crashed):
            raise SystemExit("no client attempted a commit during the crash phase")
        # The killed server is the caller's child, which reaps it only after
        # this script exits; its closed listener shows it is gone.
        wait_for_bindable_port(port)
        recovery_directory = tempfile.mkdtemp(
            prefix="worker-recovery-", dir=os.path.dirname(os.path.abspath(config.path))
        )
        config.set_workers(next_workers, data_directory=recovery_directory)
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
        if shown != str(next_workers):
            raise SystemExit(f"restart read sql_workers = {next_workers}, SHOW gives {shown}")
        lost = sum(client.in_flight is not None for client in crashed)
        print(f"kill -9 during reload: {rows} rows and their audit records recovered from object "
              f"storage, {lost} uncertain commits checked")
    finally:
        if process is not None:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        log.close()
        config.restore()


if __name__ == "__main__":
    main()
