# Finish pos3ql

[Overview](README.md) · [Architecture](docs/architecture.md) ·
[What works today](docs/implemented-baseline.md) ·
[Limits](docs/postgresql-18-compatibility.md) · [Contributing](CONTRIBUTING.md)

This plan tracks unfinished release work. The [guides](docs/README.md)
describe current behavior. Completed work is recorded in merged PRs and
the [history index](docs/history/README.md). Remove an item when its fix
and acceptance checks land.

## The finish line

pos3ql is finished when every condition below holds on the `main` branch and
is shown by a check anyone can rerun:

1. **Compatibility.** At the [public interface](#the-public-interface), every
   PostgreSQL 18 built-in function, operator, type and command is either
   verified against PostgreSQL 18.6 by an executed test or rejected with an
   explicit error (usually `0A000`). Every item in
   [Match PostgreSQL at the public interface](#match-postgresql-at-the-public-interface)
   and [Implement refused features](#implement-refused-features) is closed or
   turned into such an error. The client suites (psql, pg_dump/pg_restore,
   psycopg2, psycopg 3, SQLAlchemy, Alembic, pgJDBC, Npgsql, node-postgres,
   pgx), the differential corpora and the vendored regression schedule pass on
   every native target.
2. **Durability.** Object storage is the sole durable tier for deployments.
   RAM and local disk are replaceable caches. A confirmed commit survives loss
   of the server and its disk on a qualified object store, in both transaction
   modes (`mvcc` and `locking`). Each deployment states the additional
   failures its object store can withstand.
3. **No stalls.** No statement holds a SQL worker while it waits for object
   storage, except where durable commit order requires it. A test with a
   delayed object-store GET shows another client making progress.
4. **Several cores.** Read, write and mixed workloads scale with the number of
   SQL workers. The number is fixed at startup and changes by configuration
   reload without losing work. Every correctness gate passes with several
   workers and while the number changes.
5. **Predictable memory and latency.** Reserve memory and cache capacity at
   startup. Plan queries and schedule batches so large reads and writes
   reuse that space as they progress. A pool limits how much work can be
   resident at once. Report a named error when required state cannot be
   admitted after bounded reclamation or waiting.
6. **Failover.** A failed server is replaced from object storage by a tested,
   documented procedure that reroutes clients.
7. **Evidence.** Published, repeatable measurements against PostgreSQL 18
   support the stated sizes, transaction rates, bandwidth and failover times.

One active process publishes to each object-store prefix and keeps commits in
durable order. That order does not require running every read, upload or SQL
statement one at a time.

## The public interface

pos3ql matches PostgreSQL 18 where applications, drivers and tools can depend
on the behavior. It does not spend effort reproducing PostgreSQL's internal
choices: object storage has different latency, request costs and caching than
PostgreSQL's disk pages, so pos3ql plans and stores data its own way.

**Object-store durability and failover are a deliberate PostgreSQL exception.**
Pos3ql's transactional assurance is bounded by the underlying store. The
capability profile defines what a successful commit proves, how ambiguous
publication is resolved, and which failure domains recovery covers.
SQL isolation levels keep their PostgreSQL meaning. A weaker bulk mode
would require an explicit choice and its own failure contract. See
[storage assurance profiles](docs/object-storage.md#storage-assurance-profiles).

**Public: must match PostgreSQL 18.**

- SQL syntax and meaning: result rows, column names and types, ordered
  results under `ORDER BY`, row counts and command tags, and side effects
  (rows written, sequence values, trigger and routine calls, notices).
- Errors: SQLSTATE, message, detail, hint, context and position.
- The wire protocol, authentication, `COPY` formats and logical replication
  messages.
- Transactions, isolation and locking as applications observe them.
- Catalog and system view contents that clients and tools read, and
  settings: names, accepted values, validation and `SHOW` output.
- `EXPLAIN`'s syntax, option validation and output format: the text layout
  and the node and field names of `FORMAT JSON`, `XML` and `YAML`.

**pos3ql's own: documented, not matched.**

- Plan choice, join order, cost and row estimates, and every `EXPLAIN` figure
  (costs, rows, `BUFFERS`, memory, sort methods, page counts).
- Row order where SQL leaves it unspecified: without `ORDER BY`, among rows
  with equal sort keys, and the rows `LIMIT` keeps without `ORDER BY`.
- Physical sizes and positions: `pg_column_size` of stored values,
  `relpages` and `reltuples`, `ctid` values, TOAST compression and index page
  layout. Generated OID values and the physical order of catalog rows.

**Example:** `SELECT * FROM orders WHERE customer = 17` must return the same
rows as PostgreSQL. Whether `EXPLAIN` shows an index scan or a sequential
scan, and in which order the rows arrive, is pos3ql's choice.

No statement is refused because pos3ql cannot reproduce a figure from the
second list. `EXPLAIN` prints the plan pos3ql actually runs, with its own
figures. Planner settings (`enable_hashjoin`, `random_page_cost`, `work_mem`)
stay accepted and validated as in PostgreSQL; the
[query planning guide](docs/query-planning.md) says which ones steer pos3ql's
planner.

## Where we are

See [what works today](docs/implemented-baseline.md) for verified functionality,
the [execution model](docs/architecture.md#execution-model) for paths that
still hold a worker, and the [compatibility guide](docs/postgresql-18-compatibility.md)
for client-visible limits. Reader isolation and bounded cleanup are in place.
The remaining deployment claims require the separate-host qualification below.

## Release roadmap

Each row groups the work for one release requirement. Ship each behavior
change with its regression tests, documentation and removal of superseded
paths. A bundle closes when its acceptance checks pass on `main`.
The checklists track open work. Established behavior and coverage are in
the [implemented baseline](docs/implemented-baseline.md).

| Bundle | Acceptance check |
|---|---|
| 1. Executor and worker progress | All retained joins use the shared pull executor, including joins wider than eight inputs. Eligible reads and effectful paths yield on cold storage waits. Cursor positions and effects survive resume, cancellation, rollback and worker reload. [#821](https://github.com/e6qu/pos3ql/pull/821) landed wide retained joins and commit resume improvements. [#830](https://github.com/e6qu/pos3ql/pull/830) moved SQL dispatch off the socket reactor so it can keep serving other sessions. [#831](https://github.com/e6qu/pos3ql/pull/831) tied lock retries to the registered blocker. See the remaining [worker](#run-sql-on-a-reloadable-pool-of-cpu-workers) and [resume](#pause-and-resume-the-remaining-paths) checks. |
| 2. Capacity and overload | Reads and transactions process more rows than fit in their resident pools by planning and scheduling reusable batches. Concurrent workloads stay within the startup budget and keep progressing through checkpoints and object-store waits. Overload releases state and reports named errors. See [fixed capacity](#share-fixed-capacity-by-demand). |
| 3. PostgreSQL application compatibility | PostgreSQL results, errors and effects match on the audited surface. Unsupported features return documented errors. The client, migration, dump and restore, differential and regression suites pass on every native target. [#832](https://github.com/e6qu/pos3ql/pull/832) added Npgsql coverage and fixed binary COPY output. [#833](https://github.com/e6qu/pos3ql/pull/833) completed foreign-data catalog views and fixed scan counts on cold-read retries. [#834](https://github.com/e6qu/pos3ql/pull/834) added the type and character-set views. All 65 information schema views can now be read. See [public behavior](#match-postgresql-at-the-public-interface) and [feature gaps](#implement-refused-features). |
| 4. Durability, recovery and failover | After the active server and its disk are discarded, a replacement recovers acknowledged commits in both transaction modes. Real clients reconnect to the replacement, and an isolated former publisher cannot continue writing. See [production qualification](#qualify-production-deployment). |
| 5. Object-store performance and release qualification | Plan choice uses measured object-store costs. Repeated separate-host runs publish the tested data sizes, workloads, latency, throughput, memory, object request cost and recovery time against both PostgreSQL controls. See [object-store planning](#plan-queries-for-object-storage) and [production qualification](#qualify-production-deployment). |

Start the [separate-host baseline](#measure-a-first-deployment-baseline)
and recovery rehearsal while the executor bundle runs. Their results inform
capacity and plan choices, then the release is tested again at its final
revision.

## Milestones

### Measure a first deployment baseline

The [December 2026 runner rehearsal](https://github.com/e6qu/pos3ql/actions/runs/49031851791)
ran the fixture, MinIO and SeaweedFS with both PostgreSQL controls on one host.
The [December 31 rehearsal on main](https://github.com/e6qu/pos3ql/actions/runs/52994908536)
uses the same runner matrix. Use the [performance guide](docs/performance.md)
to collect the dedicated-host repeats and the separate-host baseline before
selecting storage costs or sizing deployment.

- [ ] Repeat the same-host matrix three times on the same dedicated host.
  Link the raw results and dated report from the [benchmark index](benchmarks/README.md).
- [ ] Record the two fixed hosts, their roles, network path and independent
  S3-compatible service without recording credentials.
- [ ] Run the `external` profile repeatedly against both PostgreSQL controls.
  Publish revisions, p50 and p99 latency, throughput, CPU, RSS, object
  requests, bytes and dated price inputs. Use the results for capacity and
  plan decisions.

### Run SQL on a reloadable pool of CPU workers

**Goal:** independent connections use several CPU cores. The number of SQL
workers is fixed at startup and can be changed by configuration reload
without losing work: connections, transactions, cursors, prepared statements
and running statements continue, and every confirmed transaction stays
recoverable.

See [worker configuration](docs/operations.md#sql-workers) and the
[execution model](docs/architecture.md#execution-model).

Configuration changes, role and session authorization changes, snapshot
imports and local savepoints can share a worker batch. Rollback to a
savepoint restores the transaction's settings, identity, rows, journal
records and locks. An importer pins the exported image while checking its
registration, so it can continue reading after the exporter expires it.
An import can also serve a batch sent as one query message when its
transaction defaults to repeatable read. Standalone local identity changes
warn and expire at statement end. A role reset inside a transaction restores
the session authorization in effect at each scope. Clients can inspect the
selected role and session authorization with `SHOW` or `current_setting`.
These settings preserve the names supplied when they were set.
Transaction options apply in written order, including options on a repeated
`BEGIN`, and a local change to session defaults expires at transaction end.

Plain local `COPY FROM STDIN` loads share workers through both query
protocols, including through nested partitions with a different physical
column order. A row can wait on a lock or a cold key lookup while the
connection keeps its input and prior rows. A partition that needs exclusive
execution switches before its first row changes the buffering window or
runs a callback. Buffer order reflects completed rows, so a retry preserves
which index error the next flush reports. Wire tests exercise fragmented
input, row and table lock waits in both transaction modes, rollback and
inherited triggers. Pending catalog changes require an
exclusive step through rollback.

Local COPY rows can evaluate defaults, identity and serial values, generated
columns, CHECK constraints and WHERE filters on shared workers. Retrying a
row reuses the sequence values it already took. Filtered rows still consume
defaults that ran before the filter. A routine that needs the statement
executor or a volatile function other than a sequence call moves the row
to an exclusive step before it runs.

Local COPY loads can share workers while checking foreign keys and exclusion
constraints, including foreign keys inherited by a partition. Immediate
foreign-key checks run at CopyDone and can wait for a parent row lock.
Deferred checks keep their transaction boundary, which takes an exclusive
step when events remain. Exclusion checks wait for overlapping keys in
concurrent inserts and deletes, then check again against the result.

Local COPY loads can also share workers when rows use named column types
or when their indexes have expression keys or predicates. A row that waits
reuses the sequence values consumed by its index expressions. COPY decodes
the declared type directly, and `ON_ERROR ignore` skips bad input values
while reporting exceptions raised by domain expressions.

Local BEFORE INSERT triggers can run on shared workers. COPY end uses the
ordinary write completion cursor for AFTER INSERT callbacks and immediate
checks, so a wait keeps completed events and their transition rows. Static
and dynamic `INSERT ... SELECT` in a callback read under their nested
command's snapshot. Extended Execute keeps the replay records of a BEFORE
statement trigger when it switches workers. Local temporary and unlogged
tables use the same path. COPY into a foreign target can decode and queue rows on
shared workers. It moves to an exclusive step before its
first remote INSERT or batch flush, preserving the rows already queued.
SQL INSERT takes the exclusive gate before it counts a row for a foreign
batch, so a flush cannot suspend after recording rows it has yet to send.

- [ ] Run remote commands and savepoint operations, catalog undo, serializable
  writing commits and two-phase commit beside other steps.
  A transaction block runs exclusively after its first exclusive step:
  - Remote exchanges use blocking socket I/O and require an exclusive step.
    Commits with deferred constraint events and trigger work that requires
    catalog changes take an exclusive step too.
  - A serializable writing commit validates against the conflicts other
    steps record while they run; validation and publication are not atomic
    against that recording.
  - `PREPARE TRANSACTION`, `COMMIT PREPARED` and `ROLLBACK PREPARED` stage
    lock images and resolve another transaction's state.
The reactor hands each dispatch its connection and a leased workspace.
Workers return completions through a fixed queue and wake the reactor.
While a step runs, the reactor serves other sockets, processes cancellation
and records notifications, settings reloads and termination in the
connection slot. Ordinary authentication can run beside shared SQL steps.
A login trigger waits for the exclusive gate before it starts and holds the
startup response until its transaction commits. Plain wire cancellation
reaches workers even while an exclusive step owns the execution gate.
Finishing a canceled lock retry clears its wait before returning the error.
The reactor retries parked work after it releases buffered responses, so
a lock released in the same turn can wake a newly parked step.
Final lock release uses the transaction's live backend identity to wake
waiters that registered during commit or rollback.
The reactor retries a lock wait when its dependency is removed or its
timeout expires. If the observed transaction retires or releases a resource
during observation, the waiter checks again. Other transactions finishing
leave that registration valid. Rewinding a tentative row wakes its waiters even
when the transaction keeps the row lock.
Partition detach and concurrent index build register blockers while
holding the snapshot or transaction guard that establishes the wait.
Foreign catalog changes register the transaction blocking a name, object,
or dependent definition. Rewinding pending catalog changes wakes the waiters
while the owning transaction stays open.
An ordinary SELECT that starts over after a cold read drops the discarded
attempt's sequential and index scan statistics. Shared index counters
receive the completed attempt's counts for the same index and reset generation.
The multi-worker writer fixture checks which backend blocks each statement
and starts checking for a response after the blocker resolves.
Queued notices and their context follow the connection across worker
handoffs, including when a commit holds the statement's response.
The reactor and workers prepare their thread-local diagnostic storage
before accepting connections.
A logical replication stream schedules another scan when it passes an
unpublished transaction. Buffered frames wait for socket write readiness.
A parked commit compares its journal position to the durable position
even when standby feedback published it outside the reactor.
An I/O event can retry a commit before publication. The commit still
keeps its response behind the durability barrier.
Recovery applies the records in a prepared transaction's resolution batch
as well as the resolved transaction. A concurrent sequence advance
journaled with the decision survives an empty-cache restart. A batch
captures dirty sequence values only from its own database.
Standalone SQL backend requests can run beside shared steps. A query
that combines one with other expressions keeps the exclusive gate
before issuing the request.
A retiring worker finishes its dispatch before parking. Exclusive
subscription work, catalog teardown and checkpoint work wait for the
execution gate. Journal publication captures the synced range and its
position under one lock before acknowledging responses. A two-millisecond
window groups concurrent object-store commits without holding the reactor.
The reactor uses its own reserved workspace for publication and teardown,
including row metadata, statistics receipts and spill reader scratch.
While a worker owns a connection, both socket interests are paused.
On Linux a paused socket leaves the readiness queue until ownership returns.
For an idle session, the server removes temporary relations before closing
its socket. The reactor drains a final Terminate frame before closing the
socket, and the disconnect test observes EOF before querying their removal.

- [ ] Shared rows, definitions, catalog images, locks, transactions,
  sequences, statistics and caches are protected without a global statement
  lock; the single publisher keeps durable commit order.
- [ ] Database and account identity, fair queues, cancellation, timeouts,
  storage waits and commit order are preserved across workers.
- [ ] Overload returns explicit errors.
- [ ] Run every correctness gate (differential corpora, drivers,
  regression schedule, MVCC comparison, empty-cache recovery) with
  several workers. `ci_diff.sh` runs the PostgreSQL regression schedule
  and MVCC comparison with three workers. `run.sh`, `differential.sh`
  and `ci_drivers.sh` also start multiple workers.

CI reloads `sql_workers` under mixed traffic in both transaction modes with a
5 ms object-store delay. It checks ordered cursor rows, sequence values and
exact trigger audit writes. It kills the server during the configuration read
and verifies acknowledged commits after recovery into an empty data directory.
ThreadSanitizer runs the server, carried state, storage, memory and runtime
shards.

**Done when:** read, write and mixed workloads scale with workers, every
correctness gate passes with several workers and while their number changes,
and no work is lost or repeated across reloads.

### Pause and resume the remaining paths

**Goal:** a statement waiting for object storage or another connection's lock
gives up the CPU worker and later resumes exactly where it stopped. The
[execution model](docs/architecture.md#execution-model) describes what pauses
today, and [query planning](docs/query-planning.md#pull-based-join-executor)
the pull executor. With several workers, a path that still blocks holds one
worker instead of the server.

**Retained execution**

- [ ] Use the shared pull nodes for all retained joins and retire the
  `JoinState` levels. Preserve wide joins and appends, spill, scroll seeking,
  outer join matching, parameter binding and column grants. #821 removed
  the fixed input count for wide joins and appends. Each reader
  keeps one inline leaf and an optional sort or grouping, leaving the query
  budget available for captured inputs. Retained literal inputs accept the
  typed NULLs that replace unused columns during planning. The predicate
  walk reuses catalog lookup scratch across nested conditions, including
  the 130-relation join. Saved-file scan reservations account for the
  configured join width within each query workspace. Verify cold paged
  joins, wide joins with forced spill, stalled append streams and small
  cursor budgets.
- [ ] Finish retained sorts and groups, including aggregate and ordering
  expressions requiring routine handoff, collecting aggregates and custom
  transitions, grouping sets, and remaining presorted sources. Consumers
  retain rows, transitions and checkpoints through cold reads.

**Other paths that still block or restart:**

- [ ] A wait inside a write in a function called from a query no longer
  restarts the statement.
- [ ] Pause PL/pgSQL cursor reads at blocking opens and locking cursor
  reads, including inside triggers. Keep recorded cursor movements and
  previous statement effects.
- [ ] A top-level `SELECT` the retained reader cannot hold no longer restarts
  once per first call of a SQL-language routine (work grows with the square of
  those calls): retain `DISTINCT` over routine output, grouping sets,
  groupings whose keys or inputs call routines, correlated subqueries,
  sorts over non-volatile routine output, and index-probed joins.
- [ ] A write whose scan runs a volatile built-in pauses instead of reading
  its rows synchronously.
- [ ] Reads after an `AFTER` event's first effect pause (a trigger body that
  writes, then reads cold data, blocks today).
- [ ] `AFTER` work (foreign key checks included) of a data-modifying `WITH`
  main statement, of rule steps inside a routine body, and of writes inside
  functions called from a restartable statement pauses: give them the step
  record of their enclosing write's attempt loop. A data-modifying `WITH`
  main statement's row selection pauses.
- [ ] Extend qualification of shared independent `WITH` producers in nested,
  sorted, grouped and joined `LATERAL` readers. #821 added producer state
  that survives cursor seeks, outer bindings and cold paged reads.
- [ ] Keep `LATERAL` bodies with windows, grouping sets, routine calls,
  binding-dependent `WITH` producers, or expression subqueries that need
  a statement-wide slot, the current child input row, or a shared producer.
- [ ] Pause `INSTEAD OF` view writes, DDL, exclusive `COPY FROM` and non-streaming
  `COPY TO`, replication initial copy and apply, large-object calls, login
  triggers, manual `CHECKPOINT` and deferred triggers on cold reads.
- [ ] `INSERT ... SELECT` from a source calling user routines streams with
  per-row result storage released once the row is written (today it
  materializes, and a source larger than the work arena fails with `54000`).
- [ ] Retained shapes beyond joins: correlated and grouped or bounded
  subqueries (rewinding a child tree per outer row instead of re-analysing);
  set operations other than `UNION ALL` (and `UNION ALL` under `ORDER BY`
  or with volatile or routine-calling expressions). Eligible `UNION ALL`
  cursors fetch through their branches and can rewind across them;
  set-returning functions with non-constant arguments, user-defined ones and
  column definition lists (`jsonb_to_recordset(...) AS t(a int)`).
- [ ] Drive materialized cursor producers that call routines or volatile
  built-ins on demand. Fetches run calls once and retain the opening
  snapshot, cursor position and prior effects.
- [ ] Extend pre-publication waits to cursor queries that materialize as a unit,
  SQL run inside cursor expressions and effects within a deferred event.
  Carry the progress through PL/pgSQL transaction control, prepared
  transactions and internal commit callers. #821 uses the resumable client
  commit for CopyDone and retains completed events in mixed deferred
  queues. Its tests cover cold foreign-key reads, event lock waits,
  cancellation and timeout before publication.

**Done when:**

- Statements past their first effect no longer block the worker on storage
  reads; the blocking list in the
  [execution model](docs/architecture.md#execution-model) is empty except
  where durable commit order requires it.
- Resumed work keeps its definitions, inputs, settings, effective user,
  command visibility, timestamps and deadline. Sequence calls, advisory locks,
  audit writes and delivered rows happen once, across repeated waits.
- A failed save leaves the live call usable; internal waits never trigger user
  error handlers; savepoint boundaries hold.
- Cancellation, timeout, rollback, disconnect and completion release saved
  state, inside startup pools (4,096-row results fit the 4 MiB statement
  arena).
- Tests with a delayed object-store GET show another client progressing, with
  empty caches, both transaction modes, both wire protocols, triggers and
  nested functions, and give PostgreSQL 18's rows, audit writes, sequence
  values, types, errors and rollback.

### Share fixed capacity by demand

**Goal:** startup-sized arenas and shared pools keep allocation predictable.
Batch size limits the work resident at each step. Plan shape and scheduling
keep queries moving while reads, writes, checkpoints and commits compete for
the same resources. Committed data and recoverable transaction state live in
object storage. Local memory and disk cache that data and buffer in-flight work.

A 10,000-row `INSERT` currently returns `54000` with the default 8,192
`row_overlay_slots` because its own uncommitted rows keep their slots.
Prepared index keys and other transaction state have similar lifetime limits.
The [pool inventory](docs/architecture.md#shared-memory-pools) lists the
current behavior.

The prepared-statement pool shares one startup byte budget across SQL and
protocol requests. Its boundary tests cover one statement filling the pool and
a named wire statement remaining live while SQL prepares a second one.

COPY input reuses a row buffer across wire frames, and COPY and retained
result streams return the worker between batches. Eligible `INSERT ... SELECT`
sources with `UNION ALL` pull their branches in order through a retained
reader. Commit still requires the transaction's pending WAL records, row
versions and index keys to stay resident.

- [ ] Execute `INSERT ... SELECT` and `COPY FROM` in reusable row batches.
  Encode rows and index changes into bounded object-store write batches.
  Uncommitted batches remain private until the transaction's single commit
  publication. Check constraints and indexes against earlier batches, preserve
  read-your-writes, and retain savepoint rollback and prepared transaction recovery.
  The current journal stages the whole transaction in `wal_buffer_bytes`.
  Publication still takes one transaction-wide record sequence, so the batch
  design needs a commit record that names and orders its private write batches.
  Reuse immutable batch identities when uploads retry. Publish one commit
  record through the qualified store's atomic compare-and-swap. A lost
  response is checked against that exact publication before reporting success.
- [ ] Measure any [bulk transfer optimization](docs/object-storage.md#bulk-uploads-and-append)
  against completed immutable batches at the same memory budget. The
  SeaweedFS 4.60 source-tree probe compares two batches and checks ranges,
  invalid and replaced parts, create-only completion, recovery after a
  discarded completion receipt, competing publication and bounded cleanup
  after lost initiation receipts. The two CI trials alternate the transfer
  order. Repeat on AWS S3 and measure bulk throughput,
  request count and small-transaction p99 under concurrent SQL load. Extend
  the recovery checks to the production commit path before publishing one
  head, with the same recovery guarantees as the baseline.
- [ ] Plan large reads as bounded operator stages. Stream rows and reuse
  batch buffers across scans, joins and aggregates where the plan permits.
  Choose plans with explicit working-set and object-request costs. Check row
  order, cursor position and cancellation across batch boundaries.
- [ ] Yield at a row batch or durable I/O boundary when a write needs
  checkpoint cleanup or object-store capacity. Resume at the saved position
  without repeating defaults, sequence calls or triggers. Keep work available
  to other sessions while maintenance and publication progress.
- [ ] Reserve forward progress for commit, rollback, required reads and
  maintenance; reclaim in bounded steps; report pinned capacity and named
  exhaustion; reserve replacements before effects (if analyzing `orders`
  cannot reserve statistics space, the old statistics stay usable).
- [ ] Reduce the remaining catalog reservations from measured component
  costs.
- [ ] Commit-time catalog history captures only the rows a change touches:
  `pg_type`, `pg_shdepend`, `pg_description`, `pg_publication_rel`,
  `pg_policy`, `pg_statistic_ext`, `pg_partitioned_table`, `pg_rewrite` and
  `pg_sequence` still materialize every table's rows, and changes to views,
  sequences, routines and types select every table. Also: a table's index
  lookup scans every index, and a foreign key finds its parent by name.
- [ ] Decide whether cache files need guaranteed disk reservation, then
  implement and verify it (file length is not reserved space).
- [ ] Measure 1, 8, 32 and 128 tables at equal explicit capacity in both
  modes, narrow and wide schemas, with retained readers and schema and index
  replacement; label every counter and unit; separate startup reservations,
  resident pages, stack and TLS. Compare with the
  [historical embedded measurements](https://github.com/e6qu/pos3ql/blob/4054a6d3c79e916728f8e84d84139eae6d86b501/benchmarks/baselines/2026-10-30-embedded-lazy-definitions/README.md)
  only at identical capacities.

**Done when:** with the same startup budget, read and write tests complete
workloads larger than the resident pools and return PostgreSQL's results and
effects. Failure, cancellation and rollback release capacity. Mixed-load
runs measure p50 and p99 for the large statements and concurrent short queries
alongside resident memory and object requests. Recovery after deleting both
local caches verifies acknowledged writes.

### Match PostgreSQL at the public interface

**Goal:** every statement pos3ql runs gives PostgreSQL 18's results, errors and
effects at the [public interface](#the-public-interface); nothing there
differs without an error; nothing is refused only because pos3ql cannot
reproduce an internal figure; and no effort goes into the internal figures.
Fixture numbers refer to `tests/external/differential_exact/`.

**Execution order and side effects**

- [ ] A non-recursive `WITH` query the producer cannot pull still runs again
  from its first row when read past a stop, and fails with
  `FEATURE_NOT_SUPPORTED` if it calls a volatile or user-defined function:
  remaining grouping shapes, including grouping sets, sorted grouping over
  joins or ordered inputs and grouped producer analysis, a `HashAggregate`
  whose `HAVING` or output list calls such a function once per group, a
  window function or set-returning output, a nested `WITH`,
  readers whose read positions do not fit the statement arena, a
  correlated query (`SELECT (WITH w AS
  MATERIALIZED (SELECT note(a * 10 + g) AS x FROM generate_series(1, 3) g)
  SELECT (SELECT x FROM w LIMIT 1) + (SELECT sum(x) FROM w)) FROM t`), and
  one inside a routine body, whose names include the routine's variables.
  Retain the producer's input and pass the enclosing row and routine
  variables as parameters. Match PostgreSQL's timing of calls and errors
  when the consumer stops before reading the whole producer.
- [ ] Other FROM shapes that need a retained reader, including joins that
  rescan a derived source, can still read the source whole before the
  consumer reaches its rows.
- [ ] A cursor sort key that calls both a routine handing off its call and a
  volatile builtin (`ORDER BY f(a) + random()`) raises `0A000` (`expression
  restart requires owned volatile values`): the key's evaluation must run
  under the input log so the restart after the hand-off reuses `random()`'s
  value.
- [ ] A cursor over a sorted set-returning select list expands every row at
  its first FETCH, where PostgreSQL's `ProjectSet` above the sort expands the
  rows each FETCH returns.
- [ ] A row-locking cursor over a join locks each row as FETCH returns it;
  today the first FETCH locks every joined row.
- [ ] A write's `WITH` query still runs whole, or runs again, before the
  first row is written in these shapes: a join that the retained reader
  cannot hold, such as a `LATERAL` body over a writing query; a call
  in an appended query's expressions (`SELECT n FROM
  c UNION ALL SELECT sum(n) + lcnt() FROM c`), which evaluates below the
  statement driver where no call can hand off, so the appended row's output
  must move up to the driver's call log; a routine body's statement, whose
  scoped arena does not keep runs paused between rows; `EXPLAIN ANALYZE`,
  as retained readers count no plan nodes; a main statement the engine does
  not drive (a `SELECT`, `UPDATE`, `DELETE` or `MERGE`, or an `INSERT`
  whose source the retained reader does not read), whose general executor
  expands the list into memory each attempt reclaims, so its stores cannot
  be the ones the data-modifying queries keep; and an ordinary query after
  the first data-modifying or recursive one.

**Messages, notices and positions:**

- [ ] Index and exclusion keys that call PL/pgSQL or data-modifying SQL
  functions, which PostgreSQL allows: the keys must be computed once, in the
  statement that stores the row, and kept with it (in the row's WAL record,
  memtable entry and checkpoint image) so that checkpoints, spilled-row
  reads, recovery and unique-violation checks read them rather than
  computing them again, as such a key's calls show each computation. The
  same holds for an `ALTER TABLE` PostgreSQL does not rewrite after the
  transaction wrote to the table: pos3ql writes every row again, so it
  computes again the keys of the rows the transaction inserted (`BEGIN;
  INSERT ...; ALTER TABLE t ADD COLUMN c int DEFAULT 5`), and, when the
  transaction's writes probed a unique expression or partial index or an
  exclusion constraint before any rewrite, that key for each row the
  transaction had not written; PostgreSQL computes none at the `ALTER`.
- [ ] A nested SQL function call inside an SQL function's statement is folded
  with the outer call's arguments as constants in PostgreSQL, so `1/$1` with
  `$1 = 0` fails in planning `during inlining` of the inner function under
  the outer `statement 1`; pos3ql evaluates it per row and reports only the
  outer context. Statements of SQL functions need the arguments installed as
  custom-plan parameters.
- [ ] A PL/pgSQL function's name in a context line is fixed when PostgreSQL
  compiles it (also at `CREATE FUNCTION`), under the search path then;
  pos3ql formats it when the error is raised, so under another search path
  it prints `public.plf(integer)` where PostgreSQL prints `plf(integer)`.
- [ ] After planning a PL/pgSQL expression fails, PostgreSQL runs it on the
  non-simple path, so a later runtime error carries its `PL/pgSQL
  assignment` or expression line; pos3ql omits that line.
- [ ] Parse converts the literals of `CREATE TABLE AS` and `DECLARE` (their
  queries are parsed from text when they run, so their notices and analysis
  errors arrive at Execute today). A utility statement's type modifier
  checks wait for Execute (`CREATE TABLE t (a numeric(1001))` fails at Parse
  today).
- [ ] Literal notices of routine calls: `PERFORM h('')` and `IF h('') = 1`
  raise an argument literal's notice unpositioned (twice for `PERFORM`)
  where PostgreSQL positions it once in the statement's query; a SQL function body's
  literals raise an extra unpositioned notice at `CREATE FUNCTION`, and
  their `during inlining` notices at a call are unpositioned; a PL/pgSQL
  function's literal notices repeat on its second call in a session, where
  PostgreSQL's cached plan raises none.

**Done when:** the checks compare only the public interface; no statement is
refused for an internal figure; the items above are closed; and the client
suites, differential corpora and regression schedule pass on every native
target.

### Implement refused features

**Goal:** applications that use supported PostgreSQL 18 features work
unchanged; anything else fails with an explicit error. These statements fail
with `0A000` (or the code shown) today. Fix a newly found defect in the PR that
finds it. Track open release work here or in the
[public-interface checklist](#match-postgresql-at-the-public-interface). The
[compatibility guide](docs/postgresql-18-compatibility.md) describes current
behavior.

**Built-in audit**

- [ ] Audit every PostgreSQL 18 built-in function by signature and executed
  behavior, in a checked-in list; a catalog entry is not support. A listed
  built-in that is neither implemented nor an operator, cast or input
  function fails with `0A000` today.
- [ ] Renaming or moving a built-in function changes its catalog entry: every
  built-in name lookup consults a renamed or moved row.
- [ ] `CREATE TRANSFORM` for language-specific type conversion hooks
  returns `0A000`. The catalog view is readable and returns no rows.
- [ ] `CREATE PUBLICATION ... FOR TABLES IN SCHEMA information_schema`
  (and `ALTER PUBLICATION ... ADD`) fails with `0A000`: publication schema
  membership is stored only for user schemas, so a built-in schema it may
  name needs a stored identity there.

**Joins and plans**

- [ ] Joins of many relations plan in the default statement arena: GEQO
  reclaims each tour's memory (a 150-relation `USING` chain exhausts 32 MiB
  today, `54000`), and equivalence classes past 64 (a chain of more than 64
  left joins) fit.
- [ ] A FROM subquery the planner keeps (a whole-row reference to a
  parenthesized join, `USING ... AS` inside an aliased one, `OFFSET 0`)
  joined to another relation by a cross-type equality runs a nested loop
  where equal types hash: `(pa JOIN pd USING (a)) j JOIN pc USING (a)` read
  as `count(j)`, with `int` and `numeric` keys, takes 0.4 s at 2,000 rows
  each, and `(SELECT a::numeric AS a FROM pa OFFSET 0) j JOIN pc USING (a)`
  1.6 s.
- [ ] Tables are counted only by `ANALYZE`, `VACUUM` and index builds:
  without autovacuum's analyze, `reltuples` stays `-1` and the join search
  plans no join over such a table, which the general executor runs.
  PostgreSQL's autovacuum analyzes a table once 50 rows plus 10% of it have
  changed.
- [ ] Reclaim a correlated recursive `WITH` query's arena rows after each
  outer row, as the non-recursive store does. The original reproducer was
  5,000 outer rows of 40-row recursions with `54000` (`query result exceeds
  the statement arena`). The December 31 bounded run timed out before it
  reached that error.

- The [implemented baseline](docs/implemented-baseline.md#schema-changes-and-catalogs)
  describes partial-index inference and how it retains bound routine identities
  under search path changes and routine renames.
- [x] Conflict targets can specify collations and operator classes on
  columns or expressions. A collation and class written together must match
  the same index key. Names are resolved in the current search path, and the
  match uses the operator family and input type. Fixture 1178 also covers
  named constraint SELECT grants, invalid target expressions, and inference
  of twelve parent indexes when a row conflicts only on the last leaf index.
  Stored rule output includes conflict expressions, non-default operator
  classes, collations, and the target predicate.
  Bare target column errors point at the list opening. Expression errors
  retain the written reference position.

**Rows, records and routines**

- [ ] Built-in relations' row types as named types (`pg_class`,
  `pg_tables` in a column, a cast, a routine signature or `%ROWTYPE`):
  refused with `0A000` today. `DROP TYPE pg_class` and routine lookups by
  such a signature already raise PostgreSQL's errors.
- [ ] A built-in scalar function as a `FROM` item. `FROM abs(-1)` and
  `FROM t, nextval('s') x` return `0A000`. A user-defined scalar routine
  already returns a one-row relation.
- [ ] PL/pgSQL `WITH ... INSERT/UPDATE/DELETE` statements, and PL/pgSQL
  writes with `WITH` queries whose nested `AFTER` trigger waits.
- [ ] Routine variables in a static write starting with `WITH`, a
  materialized `WITH` inside a derived table, and an ordinary `WITH` read by a
  data-modifying one (`42703` today): pass the routine's row as
  `expand_plpgsql_with` does.
- [ ] A trigger fired inside a write can `FETCH` from a session cursor that
  calls a user routine per row.
- [ ] A `READ COMMITTED` recheck of a row joined through a `LATERAL` subquery
  or a `UNION ALL` branch that reads tables.
- [ ] Rule actions reading other relations, and `INSERT`s whose query has
  volatile output, stream their derived relation.
- [ ] Joined `UPDATE ... FROM` and `DELETE ... USING` reaching foreign rows
  qualify them in the change loop.

**Schema objects**

- [ ] Bind statistics expressions, trigger `WHEN` conditions and domain
  constraint types and operators to the objects they name. Domain checks
  already retain routine identities and enum values through renames.
- [ ] Renaming a column a rule action names without `NEW.`/`OLD.`.
- [ ] Deparse subqueries, named-argument calls, `$n` and array constructors in
  stored expressions; non-`SELECT` statements of `BEGIN ATOMIC` bodies; policy
  expressions; rule actions with data-modifying `WITH`; `FROM` functions with
  column definition lists beyond `json[b]_to_record[set]`.
- [ ] `ALTER COLUMN ... TYPE` of columns that views, rules, trigger `WHEN`
  conditions, policies, SQL-standard bodies or stored writes read.
- [ ] `ALTER TYPE ... ALTER ATTRIBUTE ... TYPE` of a composite that views,
  rules or `BEGIN ATOMIC` bodies use, and attribute commands with `CASCADE`
  reaching typed tables (`CREATE TABLE t OF c`): refused with `0A000` today.
- [ ] Partition keys that are expressions or carry `COLLATE`; `HASH` keys of
  other types.
- [ ] Exclusion element operator class options.
- [ ] Built-in objects that PostgreSQL lets a superuser change: `ALTER
  CONVERSION` of a built-in conversion (rename, owner, schema), and `CREATE
  RULE`, `ALTER RULE ... RENAME` and `DROP RULE` (`pg_settings_u`,
  `pg_settings_n`) on system views; rows of system catalogs (`INSERT`,
  `UPDATE`, `DELETE`, `MERGE`, `COPY FROM`) and of the three automatically
  updatable system views; `DROP`, `ALTER ... RENAME|OWNER` and `LIKE` or
  `INHERITS` of a system view or other built-in relation; `CLUSTER ... USING`
  a built-in index; `ANALYZE` of a built-in relation (its statistics). These
  need a durable record of changed built-in rows; `0A000` today. `pg_class` and the other system catalogs
  refuse rules as PostgreSQL does (`42501`), and a view's `_RETURN` rule gives
  `2BP01`.
- [ ] `VERBOSE` reports of a built-in or TOAST relation and of a
  database-wide `VACUUM` or `ANALYZE` (`0A000` today: pos3ql derives the
  built-in catalogs when read and has no figures to report for them).

**Logical replication and postgres_fdw**

- [ ] Per-table initial copy with PostgreSQL's `d`, `f` and `s` states (one
  bootstrap under one synchronization slot today).
- [ ] `ALTER SUBSCRIPTION ... REFRESH PUBLICATION` rejects a table published
  with different column lists in the statement, not in its copy.
- [ ] Publisher connection strings take libpq's defaults for port, user,
  dbname and sslmode (`22023` today). Host names are blocked
  ([B-351](BUGS.md)).
- [ ] libpq options beyond host, hostaddr, port, dbname, user, password,
  connect_timeout, application_name and sslmode (`HV00D`).
- [ ] A SQL cursor or PL/pgSQL `FOR` loop over a foreign query fetches only
  the batches its reads need; a correlated subquery fetches only the columns
  it reads.

**Done when:** every item above is closed or fails with an explicit error
recorded in the compatibility guide, the built-in audit list covers every
PostgreSQL 18 built-in, and the client suites, differential corpora and
regression schedule pass on every native target.

### Qualify production deployment

**Goal:** a user can choose hardware and trust failover from published
evidence.

Release package tests rehearse promotion and fencing on one host. The
separate-host run needs two fixed hosts, an independent TLS object store
and a client routing endpoint that can direct connections to the promoted
server. Use new or disposable environments with a dedicated bucket or prefix.

- [ ] Record the [storage assurance profile](docs/object-storage.md#storage-assurance-profiles)
  of each deployment. Race writes from both hosts against the same key and
  verify the winner through each endpoint. Exercise recovery while object
  visibility or replica progress lags wherever the proposed profile permits it.
  Qualify self-hosted production topologies independently of their CI
  services. Native Google and Azure protocols and S3 directory buckets need
  separate transport qualification. The pinned Floci CI job exercises
  the v1 compatibility contract and recovery from a persistent emulator
  after a process restart. Production qualification requires testing the
  deployment's actual storage redundancy and failover routes.
- [ ] Recover acknowledged writes on a replacement after discarding the
  old server and disk in both transaction modes. Reroute real clients and
  test that the isolated former publisher cannot continue writing.
- [ ] Extend the baseline to useful data sizes, joins, large catalogs,
  maintenance, several workers and worker-count changes, logical replicas,
  delays, recovery and multi-host failover with real client routing.
- [ ] Run each scenario repeatedly on pinned hardware with independent object
  storage and both PostgreSQL controls.

**Done when:** published measurements support stated sizes, transaction rates,
bandwidth and failover times. Calculated estimates and theoretical address
limits do not count.

### Plan queries for object storage

**Goal:** the planner chooses plans by what reads cost on pos3ql's storage
tiers (resident rows, block cache, disk cache, object storage), not by
PostgreSQL's disk-page costs. It keeps PostgreSQL's join search and
statistics as machinery. Figures come from the
[deployment baseline](#measure-a-first-deployment-baseline).

- [ ] Cost model: object GET latency and request price, ranged and whole-object
  reads, column groups a query needs, Bloom filter and value-index pruning,
  cache residency, and read-ahead overlap, each from measured figures with
  explicit settings.
- [ ] Estimates the choice depends on: never-analyzed tables, stable
  expressions the model cannot evaluate, statistics objects in join and
  `GROUP BY` estimates, and hash table sizes by pos3ql's memory accounting.
- [ ] Plan shapes that cost too much today: parenthesized inner joins keep
  the written order, giving a cross product when an outer join is present or
  the first members share no condition (over 20 s for 400, 300 and 200 rows);
  merge joins over partly sorted input; hash join keys of every hashable type;
  `OR` join conditions under semi and anti joins and in parameterized scans.
- [ ] Generic versus custom plan choice compares costs instead of switching
  after five executions; grouped and set-operation cursor plans favour first
  rows by `cursor_tuple_fraction`.
- [ ] postgres_fdw join pushdown (`foreign_join_ok`), estimates for foreign
  join inputs (a foreign table joined with other relations is read whole
  today), remote grouping and ordering under `LIMIT`, and InitPlan values and
  correlated outer columns shipped as parameters.
- [ ] Planning work: `\dfS+` over 3,400 routines takes 0.5 s against
  PostgreSQL's 0.24 s (release builds, one host, 2026-11-13): resolve each
  call once while planning, and fold a routine's statement once per session.
- [ ] Exclusion constraints with no `=` element, such as
  `EXCLUDE USING gist (span WITH &&)`, still compare a written row with
  every committed row of the table, and a `DEFERRABLE` one does at commit;
  one with an `=` element compares every row sharing it. Narrowing them
  needs an index that answers overlap and containment, as GiST does in
  PostgreSQL; a hash names only rows with equal elements. The same holds for a unique
  index position compared by a user-defined operator class, whose equality
  is a SQL function with no hash.
- [ ] Benchmarks show the chosen plans beat the PostgreSQL-cost choices on
  cold and warm caches at equal resources.

**Done when:** the cost model's inputs are measured and documented, and the
baseline workloads show plans chosen for object storage at least as fast as
the PostgreSQL-cost choices.

## Upkeep

- [ ] The two macOS arm64 library test suites each peak within about 0.1 GB
  of the hosted runner's 7 GB; split them further (for example storage and
  checkpoint units apart from SQL units) before the next large addition. See
  [CONTRIBUTING](CONTRIBUTING.md#time-budget-and-sharding).

## After the finish line

The [adaptive resources design](docs/adaptive-resources.md) tracks feedback
control for batching, admission and layout. Its experiments use the release
baseline and fixed-capacity measurements.

## Working rules

[AGENTS.md](AGENTS.md) holds the engineering and change rules and
[CONTRIBUTING.md](CONTRIBUTING.md) the verification gates.
