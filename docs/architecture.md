# How pos3ql works

pos3ql serves PostgreSQL SQL and protocol clients. An S3-compatible object store
is the sole durable tier for deployment. RAM and local disk are replaceable
caches and working buffers. A configured object prefix contains one pos3ql
instance's durable state, including its SQL databases. One active process owns
the right to publish changes to that prefix. This is a single active writer
process, not a rule that every storage request must run in sequence. Ownership
is a conditional writer-fence object, not a time-based lease: a replacement
process fences the old one, whose next publication fails. There is no read-only
shared-snapshot protocol for other processes reading the same prefix.

**Example:** the same instance can contain `orders` and `billing` databases.
Their tables use the same startup memory budget and object-store namespace.
A backup or writer replacement concerns that namespace; creating a SQL database
does not create an independently operated storage service.

Startup may take exclusive recovery ownership before validating the remaining
journal. This prevents the previous writer from publishing while recovery runs;
a failed recovery can therefore leave that writer fenced out. The new process
accepts SQL writes only after journal replay and restored definitions validate.

## The request path

```mermaid
flowchart LR
    Client[PostgreSQL client] --> Server[Connection buffers and SQL CPU workers]
    Server --> Rows[Transaction state and cached rows]
    Server --> Reads[Reserved object read slots]
    Reads --> Objects[Immutable data and index objects]
    Rows --> Log[Private journal records]
    Log --> Upload[Batch bytes and descriptor uploads]
    Upload --> Head[Conditional commit-head update]
    Head --> Commit[Install complete transaction and return success]
    Rows --> Save[Checkpoint and merge work]
    Save --> Objects
    Save --> Manifest[Conditional checkpoint-manifest update]
```

Connection input, parsed SQL, statement workspaces, transaction undo, locks,
object requests and output each have a fixed reservation made at startup. After
startup, ordinary runtime work cannot grow a heap, pool or sort allocation; the
isolated TLS transport uses its own separately budgeted pool. The memory plan
covers these reservations only, not total operating-system RSS, kernel socket
memory or the object-storage service. See
[memory and physical size](#memory-and-physical-size).

### Execution model

A **reactor** is the event loop that waits for socket readiness and deadlines.
Each turn it advances ready connections and a bounded amount of maintenance,
then registers newly opened storage sockets before sleeping, so cleanup keeps
moving on an idle server. A registration is always removed while its socket
is still open: once a socket closes, its descriptor number can name a file
another thread opened. The reactor deregisters its own sockets before closing
them, and each storage request's socket carries its registration
(`src/io/reactor.rs`, `Watched`), which is removed first whenever the request
closes the socket, on any thread.

SQL CPU work runs on **SQL workers**: `max_sql_workers` threads started at
startup, of which `sql_workers` take work (a reload changes that count; see
[operations](operations.md#sql-workers)). A ready protocol message or
parked statement that can resume enters a fixed dispatch queue with its
connection and workspace. One worker owns the connection until it posts
a completion and wakes the reactor. The reactor can accept connections and
serve other sockets while a step runs. A connection's successive steps can
run on different workers. A startup can authenticate beside other shared
steps. A login trigger takes an exclusive step before it starts. The
connection becomes ready after the trigger transaction commits.

For object-store durability, the reactor collects committed journal records
for two milliseconds before starting an upload. Further appends keep the
first deadline. The reactor continues serving sockets during the window,
and commit responses wait for durable publication.

**Shared and exclusive steps.** An execution gate decides which steps run
side by side. A **shared** step runs beside other shared steps; an
**exclusive** step runs alone. Shared steps run reads (`SELECT`, `VALUES`,
set operations, `SHOW`, `EXPLAIN` of a read), writes
(`INSERT`, `UPDATE`, `DELETE`, `MERGE`, a data-modifying `WITH`, `SELECT
... FOR UPDATE`/`FOR SHARE`), `BEGIN`, `COMMIT` and `ROLLBACK`, configuration
and role changes, snapshot imports, and local savepoints through both query
protocols. `SET ROLE` and `SET SESSION AUTHORIZATION` change the connection's
identity. A role selection is stored separately from session authorization
and from the temporary identity used to run a utility as its owner.
The snapshot registry checks the export and pins its history under
one lock. Rollback to a local savepoint restores settings, identity, pending
rows, journal records and locks. Savepoint operations that run a remote
command or undo catalog changes need an exclusive step.

Plain local `COPY FROM STDIN` writes share workers, including writes routed
through nested partitions. Each input message keeps its bytes until the last
complete row succeeds. A row can park on a lock or cold read and resume from
its own input. Earlier rows, the line number and the buffered index diagnostics
stay with the connection. The order of completed rows determines when
partition buffers first enter the flush order. A leaf that needs an exclusive
step switches before its row changes that order or runs a callback.
The row can evaluate defaults, generated columns, CHECK constraints and
WHERE filters. A retry reuses sequence values already taken by that row.
The evaluator switches to an exclusive step before a routine handoff,
a native routine call or a volatile built-in other than a sequence call.
At CopyDone, the write completion cursor retains earlier AFTER INSERT
events and transition rows if a callback waits. Each nested `INSERT ...
SELECT` reads under its own command's snapshot. Foreign rows can be staged
on shared workers, with the switch to an exclusive step immediately before
the first blocking remote send.

DDL, remaining `COPY` paths, `CALL`, `DO`, `LOCK TABLE`, two-phase commit, cursors and
replication commands run exclusively. So do serializable commits that
changed rows and the rest of a block after its first exclusive step. With one
active worker every step is exclusive.

**Example:** with `sql_workers = 4`, four clients each running `INSERT INTO
orders ...` write their rows, check their foreign keys, fire their triggers
and commit at the same time; only the commits themselves take turns, under
a short commit lock. A client running `ALTER TABLE` waits until the running
steps finish and then runs alone.

A shared step that reaches something only an exclusive step may do (a
volatile function other than a sequence function, a routine the statement
calls, an exclusive utility command in a trigger body, a foreign table's
first remote command, or a large-object fast-path call) stops before the
action. A read reruns exclusively with its output still buffered. A writing
statement instead parks where it stopped, as after a row-lock wait, and
resumes exclusively: its rows, row locks and sequence values belong to its
own uncommitted transaction. A step takes the gate before it starts and
keeps it to its end, and a parked step gives it up, so the gate cannot
deadlock. The stop sits where each such action starts, not in the protocol
handler: every journaled statement effect (preparing routine inputs, a
function call, a cursor, a dynamic plan) and PL/pgSQL's first load in a
session stop a shared read there, whether a simple query, a Bind or an
Execute reached them; a writing statement owns them. The library's SQL
fixtures run their requests in such steps too, so a missed stop fails a
unit test.

Each worker runs a step on its own engine handle. What a step's statements
leave on the handle for their connection (a parked statement's protocol
reset, a pending `COPY` or result stream) moves out with the connection when
the step ends and back into whichever handle runs its next step. The
reactor keeps a bounded mailbox for each occupied connection slot. It can
signal a running step at interrupt checks and deliver its pending settings,
termination or notifications once ownership returns. The reactor has its
own startup-reserved query workspace. Subscription apply and session cleanup
that may undo catalog changes use the exclusive execution gate. When there
is work waiting for that gate, the reactor can let claimed steps finish
before the workers take more. Plain wire cancellation requests need neither
a worker nor a query workspace. A `SELECT` that only calls a backend control
function with literal or parameter arguments can submit the request in a
shared step. A query combining it with other work takes an exclusive step
before sending the request. An engine wait never reaches a client as an
error: it parks the statement, and a wait reaching the wire's error writer ends the
process. The extended protocol's messages report an engine error through one
connection method that parks a wait instead (a Parse whose command snapshot
meets a commit another worker is installing parks until it is installed);
the plain protocol-error writer takes only error codes the handler spells. A panic on any server thread aborts the process.

Writers beside each other stay correct at their own choke points:

- **Unique and exclusion keys.** A writing statement claims its table's keys
  before it checks other transactions' pending rows and committed keys, and
  keeps the claim until its own row is published (`src/storage/key_claims.rs`),
  as PostgreSQL inserts and checks a btree entry under one page lock. The
  second inserter of a key sees the first's pending row and waits for its
  transaction, then fails with `23505` or proceeds. A claim lasts one row, a
  thread blocks for one only while it holds none, and no claim outlives its
  step.
- **Row locks** come from the startup-sized lock table with its wait-for
  graph, so `FOR UPDATE`, `UPDATE` and `DELETE` of one row wait for the
  holder's transaction and crossed waits end in `40P01`.
- **Sequences** reserve or set values in one hold of the sequence
  catalog's lock.
- **Foreign keys** fire in the writing statement's own step and lock the
  parent row `FOR KEY SHARE` in the lock table, as PostgreSQL's check query
  does: a parent's delete waits for an uncommitted child insert, and a
  child insert waits for an uncommitted parent delete, then fails with
  `23503` or proceeds.
- **Triggers** fire in the same step; a body's or referential action's
  `INSERT`, `UPDATE` and `DELETE` are the statement's own writes. A body
  that reaches anything else only an exclusive step may do parks at that
  statement and resumes there exclusively; its earlier statements do not
  run again. A domain literal whose check calls a volatile function (`PERFORM
  '{1}'::positive_ids[]`) waits while its statement binds its checked
  inputs, before the call runs, so the binding runs again from its start
  on resume and reuses the sequence values it took.
- **Lock waits** register the backend and its blocker in the fixed wait
  graph. A release removes the affected edges, so unrelated transactions
  can finish while the statement stays parked. A step that observed a
  pending change under a separate guard checks whether that transaction
  is still active and whether it released that change during the step.
  Removing a pending row image can wake a waiter even while the writer
  keeps the row lock.

A transaction whose every step was shared changed only rows it owns. It
commits or rolls back in its shared step under the engine's **commit
lock**, which serializes commits and rollbacks among themselves but not
with other steps. Other writers cannot touch its rows, which are pending
and row-locked; its key and generation preparations are its own; its commit
sweep (sequence advances, statistics, index counts) stages revisions, so
counters other steps move meanwhile stay dirty for the next commit; and new
statements wait at the admission fence while it installs. It publishes each
row under its table's key claim, so a concurrent unique check sees the row
either pending or committed. A queued commit that must install alone stops
a shared step that reaches it, which resumes exclusively. The journal accepts records only from an exclusive
step, the commit lock's holder, or a writing statement staging its own
transaction's records.

Storage and the journal take shared references: their catalogs, table
definitions and counters have their own locks and atomics, the durable
journal buffer has one lock that keeps commit order, and each transaction's
journal stage has its own. Only recovery replay and heap compaction need
exclusive access.

The engine is one shared part and one handle per SQL worker, plus the
reactor's. The shared part holds storage, the journal and the query
workspace pool; the publisher's state (commit queue, publication, the
checkpointer and maintenance scratch) is behind one lock that only an
exclusive borrow of a handle can take, so no engine call takes a lock its
caller already holds. A handle holds what one step produces for its
connection (a pending `COPY`, a result stream hand-off) and the query
workspace the step selected, which returns to the pool when the step ends.
Each thread's block reads carry that thread's read owner and atomic read
scopes, so steps on different workers keep their own.

The pinned time zone table is one read-only process table, and each SQL
worker installs the engine's error text pool when it starts. Per-connection
engine state lives in thread-locals: the published execution identity,
search path, clocks and diagnostics, and counters and memos that a later step
compares against (statement effect epochs, remembered write scan orders,
UUIDv7 time). Each connection owns these values between its steps: the
thread that works for the connection, a worker or the reactor, moves them in
first and back out afterwards (`src/sql/thread_carry.rs`), so a connection
sees only its own values on any thread. The record shape registry belongs to
the query workspace a step holds. Scratch that serves one step at a time
(Storage's spill readers, scan and cursor contexts, value scratch, external
sort readers, index and comparison arenas, and the genetic join search pool)
is reserved once per SQL worker and once for the reactor at startup
(`src/mem/per_worker.rs`).

When a command needs an object that is not cached, it can **yield**: it keeps
its read requests, data owners and original command deadline, and the worker
runs another connection's cached work until the download arrives. A path that
cannot yield **blocks**: the read completes synchronously and occupies the
worker. Completion or failure releases unused read-ahead requests; commit does
so as soon as its row images are in the journal, so an abandoned speculative
download cannot hold up the next checkpoint. Lock waits are separate: a
command waiting for a row, table or advisory lock parks with its saved state,
including inside procedural code, and the worker runs other connections.

**Effects.** A statement can restart freely until its first **effect**,
something a restart could not undo or repeat: calling a volatile function or a
user routine body, `nextval`/`setval`, or output reaching the client. The
sections below say how each path keeps its progress past that point; the
[table](#what-pauses-today) summarizes them.

**Restarts always finish.** A restarted statement reads its blocks again and
finds earlier downloads only in the block or disk cache. It reruns only once
one of its own reads has completed (another session's read does not wake it).
Per statement, the read path counts how often it downloaded each block since
the statement last kept progress (rows a resumed write kept, a delivered
result row). An attempt that would download a block a third time, or one more
distinct block than `statement_restart_waits` (default 64), reads the rest of
the statement synchronously. So with `block_cache_bytes = 0` and
`disk_cache_bytes = 0`, `SELECT ... UNION ALL ...` over three cold tables waits
a few times and then finishes.

#### Writes

**Row selection restarts.** `INSERT ... SELECT`, `UPDATE`, `DELETE` and
`MERGE`, at top level or in a `CALL` or `DO` body, first select (and for
`UPDATE` and `DELETE`, lock) their rows. Nothing has changed yet, so a cold
read or row lock wait in this phase rolls the statement back to its start and
yields; on resume it sees the rows as of its new start, as PostgreSQL would
had it started then. A sequence or routine call in the scan is an effect as
usual, so a `BEFORE STATEMENT` trigger makes the whole scan synchronous.

**Row changes resume at their row.** Once a write changes rows, a storage or
lock wait rolls back only the unfinished row (with its trigger writes and
output). The write keeps its progress (the unfinished row, finished steps, the
routine-call log and sequence replay) on the transaction, or for a write in a
`CALL` or `DO` body on the procedure frame. The next attempt selects its rows
again under the same command and snapshot, skips the changed ones and
continues at that row; sequence values and routine results replay from the
statement's log, so each happens once. An effect a rerun would not repeat
identically (a volatile built-in such as `random()`, an advisory lock, output
that reached the client) makes the rest of its row read synchronously; one in
the scan makes the write read all its rows synchronously, and a lock wait then
runs it again from its first start. A wait inside a routine body run for a row
continues that body.

**Example:** `UPDATE orders SET status = 'late' WHERE due < now()` over cold
`orders` yields while it downloads the blocks it scans, and the rows change
once. `INSERT INTO order_lines SELECT ... FROM staging`, where each line's
foreign key check reads a cold `products` block, yields at each such row; the
rows before it stay inserted, and their serial defaults and trigger audit rows
happen once.

**Routine calls run between attempts.** A row expression, row trigger or
`RETURNING` item (including `MERGE`'s join condition) that calls a PL/pgSQL or
data-modifying function ends the write attempt, because the call runs on the
engine. Before the first row change the attempt rolls back and runs again,
replaying the call's saved result; after it, the write keeps its changed rows,
the call runs and sees them, and the next attempt continues at the unfinished
row or its `RETURNING` values. So `UPDATE items SET total = running_total()`,
where `running_total()` sums `items`, gives each row the sum including the
rows updated before it, as in PostgreSQL. Queued `AFTER` row events belong to
the statement that queued them (its nesting depth and command), so they fire
when the write ends. `BEFORE` and `INSTEAD OF` trigger bodies that reach work
only the engine runs (DDL, a write to a view or a table with rules, a routine
call) become the pending call the same way: the engine runs the whole body
once and the invocation log keeps whether the row is kept and the `NEW` row it
returned. Writes in a body run on the engine, and writes of a PL/pgSQL or
SQL-language function called from a query (`SELECT f()`), hand their `AFTER`
triggers to the engine too. A wait inside such a call restarts the whole
statement; an error inside it rolls the statement back.

**Multi-step writes keep finished steps.** A data-modifying `WITH` and its
main statement, or a rule's original statement and actions, save each
finished step's output rows and row counts; the next attempt skips them and
the unfinished step continues at its row or from its own start. A multi-step
statement inside another's step keeps its steps one level deeper, up to
`write_step_levels` levels (default 4); deeper fails with `54000` naming the
setting. A step that changed rows without row progress fails a later call
with `0A000` rather than hide those changes behind a rollback. A write to a
foreign table, or to a partitioned or inherited table with foreign children,
keeps its selected rows instead of selecting them again, since the remote
session keeps the earlier changes.

**`INSERT ... SELECT` streams a repeatable source.** A source that calls no
volatile built-in and no user routine, and that a retained reader runs (see
[retained plan tree](#retained-plan-tree)), reads as of the statement's
start and holds one source row at a time in a fixed 512 KiB block of the
arena (with less than 1 MiB free, the source materializes instead). Each row
is written before the next is read, so `INSERT INTO archive SELECT * FROM
orders` copies any number of rows in fixed memory, and a source reading its
own target sees none of the new rows. A restart skips, by count, the rows
earlier attempts wrote. A source whose volatile built-ins are all in its
output list (without ordering, grouping, `DISTINCT`, windows, set operations
or row locking), or that reads a data-modifying `WITH` query, is read by the
engine one row at a time as PostgreSQL's ModifyTable pulls it
(`src/sql/driven_insert.rs`); a call waiting inside its body keeps the shared
invocation log in the write's progress (leased from `execution_control_bytes`
while it waits). A source calling a user routine otherwise materializes in the
work arena (`54000` when larger), with its volatile user routine calls split
out (`src/sql/exec/deferred_source.rs`): as each row is inserted, the row's
`WHERE` and inner join condition calls run, then its output calls, then the
`WHERE` and output list of each query reading it through a derived table, a
`VALUES` list, a view or a `WITH` query read once, so every call sees the rows
inserted before it, as when PostgreSQL pulls the source. A row a condition
rejects is not written. The parts without such calls stay in the materialized
rows, and only column values are read ahead for a row whose condition runs
later. A correlated subquery holding such a call stays whole in the row's
call skeleton, and the outer columns it reads are materialized as hidden
columns; an uncorrelated one runs once as the source materializes, as
PostgreSQL's InitPlan does. A source's own `LIMIT` and `OFFSET` (without a
sort, window or row lock) are evaluated before the first row and applied as
rows are written: an `OFFSET` row runs its calls unwritten, the source stops
reading once it has its rows, and the count of rows taken so far survives a
resumed attempt in the write's row progress. The materialized query then
stops at the window's last row when no per-row condition can reject a row. A
condition stays in the materialized source where a sort, window or row lock
needs the filtered rows first; aggregates, grouping and `DISTINCT` compute
their input first, as in PostgreSQL, and a grouped query's output calls
outside aggregates run as each group is inserted. A `WITH` query the source
reads more than once, through readers that all read it row by row, is split
for each reader: the first reader to reach one of its rows runs the row's
calls and keeps the row as its later readers read it (or that its conditions
rejected it) in the arena's persistent tail, saved with the write's row
progress when an attempt stops, and the later readers read the kept row, as
PostgreSQL's CTE scan shares the rows its first reader computed. A query
some reader reads whole (an aggregate, a sort or a join over it) runs as the
source materializes. A correlated `IN` or `= ANY` subquery that PostgreSQL's
planner flattens into a semi-join (no grouping, ordering, limit or volatile
output) stays in the materialized source, as the join reads the subquery's
rows before returning one. A data-modifying `WITH` query run whole in a
routine body keeps its own invocation log the same way. A routine body's
`INSERT ... SELECT` that reads a data-modifying `WITH` query directly runs
on the engine's driven write, as a top-level one does, under the routine
write's invocation log and row progress: the PL/pgSQL variables are bound as
parameters (the statement is parsed again, as for a write through rules), and
a `RETURNING` capture keeps each returned row in the persistent tail until
the drive has reclaimed the row's scratch.

#### AFTER events

Every queued `AFTER ROW` and `AFTER STATEMENT` trigger, constraint trigger,
foreign key check and referential action is a record in the transaction's
event log, fired at its statement's end (or at `SET CONSTRAINTS` and commit
when deferred), as PostgreSQL's after-trigger queue does. A row's foreign key
events take their places among its `AFTER` triggers by the names of
PostgreSQL's `RI_ConstraintTrigger_c_<oid>`/`_a_<oid>` triggers, and a
possible conflict of a deferrable unique or exclusion key queues its recheck
as `PK_ConstraintTrigger_<oid>` or `Unique_ConstraintTrigger_<oid>`, the
key's internal `pg_trigger` row. A referencing check reads the row's current version; a
referenced check carries the old key, and `NO ACTION` passes when another row
provides that key again.

A `CASCADE`, `SET NULL` or `SET DEFAULT` action runs PostgreSQL's
`ri_triggers.c` query through the nested write path as the child's owner, so
rules rewrite it and the child's `BEFORE` triggers fire. The query has its own
invocation log, as a routine's write does: a routine call in it or in a
trigger it fires (a `BEFORE` trigger calling a PL/pgSQL function) moves to the
engine, and the query continues with the call's result. When the action
waits, the statement's unfinished `AFTER` work keeps its finished calls and
rows and resumes it at its unfinished row; when it cannot resume, the action
rolls back to its start and runs again. A trigger body's write that runs
without the engine runs its actions inside the body's firing instead: a
routine call there moves the whole body to the engine. Its events, like a
data-modifying `WITH` sub-statement's, join the end of the statement's queue
(`AfterEventOwner`), and per statement, table and operation each `AFTER
STATEMENT` trigger fires once after the last change with all transition rows
(PostgreSQL's `AfterTriggersTableData`). So `WITH d AS (DELETE FROM p ...)
INSERT INTO p SELECT ...` passes as in PostgreSQL.

A client session fires deferred events at `SET CONSTRAINTS ... IMMEDIATE`,
`PREPARE TRANSACTION` and `COMMIT` on the statement executor, so their bodies
call PL/pgSQL functions. When one waits, the boundary rolls back to its start:
its events are re-armed, its notices withdrawn and its sequence values kept
for replay, so the statement that runs again fires each event once, from the
first. The commit that ends a request or an extended-protocol batch keeps its
preparation across such a wait and runs the boundary again from its start,
replaying its sequence values and advisory locks.

`COPY FROM` stores each data row as its own streamed part: the row's `BEFORE`
triggers and expressions run with the row's invocation log, so a routine call
moves to the engine as an `INSERT`'s does, and its AFTER, constraint and, with
autocommit, deferred triggers fire on the engine at the end of the data. A
wait rolls the row (or the end) back to its start, captured transition rows
included, and parks the connection with the CopyData or CopyDone message
unconsumed; the row's input stays staged, so the message runs it again without
reading the client twice, and earlier rows of the message stay stored once. A
row that waits past `lock_timeout` runs once more, and its second wait cancels
the COPY with `55P03` after the notices it sent before waiting. A
subscription's apply worker runs each replicated change the same way with its
own prepared-statement pool, reserved at startup, and fires deferred triggers
at the applied transaction's commit on the engine.

The log is cut into 64 KiB pages: `deferred_trigger_bytes` of them stay in
memory per connection and older pages move to the `trigger_event_spill_bytes`
file shared by all connections, recreated empty at startup. Only when both are
full does queuing fail with `54000`. A fired event records the number of its
firing, so a rollback to a statement or savepoint re-arms exactly the events
fired after it.

**AFTER work resumes.** A top-level write, and a write in a `CALL` or `DO`
body, keeps its finished `AFTER` work across a wait: queued events in order,
with immediate constraint checks (deferrable unique and exclusion constraints
in `IMMEDIATE` mode) before its first `AFTER STATEMENT` trigger and again after
any events queued later. A wait inside a PL/pgSQL trigger body continues at
its waiting statement; one before the body starts runs the same event again,
replaying its sequence values. Each event's reads yield until its own first
effect, after which the rest of that event reads synchronously. A top-level
rule-rewritten write runs each step under its own completion boundary, so its
steps' `AFTER` work yields too and the next attempt skips finished steps,
replaying both invocation logs and the sequence replay from the last finished
step. Rule steps inside a routine body run their `AFTER` work inline and
synchronously. Cancellation, a timeout, an error and the end of the
transaction release kept progress.

Write completion follows PostgreSQL's
[write executor](https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/executor/nodeModifyTable.c):
`AFTER STATEMENT` triggers queue after the row events (`MERGE` queues them in
`DELETE`, `UPDATE`, `INSERT` order; `INSERT ... ON CONFLICT DO UPDATE` queues
`UPDATE` before `INSERT`), the queue drains, then one completion returns.
Nested writes inside a trigger hand their `AFTER` work to the calling trigger.

#### Results

**The worker never waits for a client.** A result larger than the
connection's send buffer (`conn_send_buffer_bytes`) queues in the shared
result spool (`result_spool_bytes` / `result_spool_leases`); a private reserve
the size of the send buffer always holds the closing `CommandComplete`,
`ErrorResponse` and `ReadyForQuery`. Socket writes are non-blocking for
plaintext and TLS. A slow client's statement still finishes, and the
connection then waits for the client before processing its next message
(pipelined messages wait in order). A client further behind than the spool
receives the rows already queued, then `54000` naming `result_spool_bytes`; its
session stays usable (an implicit transaction rolls back, an explicit one
becomes failed). Notifications are held while a result is in progress.

Bytes leave during a statement only where no object-store publication can
follow: in local mode, and for a lone `SELECT`, `SHOW`, `VALUES` or `TABLE` in
object-store mode until it starts an effect. Other output waits for durable
publication. An attempt that called a SQL-language routine may still replay,
so its rows stay queued until it finishes; if such a routine is first called
after rows reached the client, the statement fails with `0A000` instead of
repeating them.

**Result streams resume row by row.** Before a top-level `SELECT` or `COPY ...
TO STDOUT` runs, the engine decides whether it can become a **result
stream**: a query a [retained plan tree](#retained-plan-tree) can read whose
read position (one record per resident row of each table plus the query text)
fits `result_stream_bytes`. If its output first outgrows the send buffer
before any byte left and before any effect, that attempt is discarded and the
statement reopens from a retained read position. It then delivers rows as the
client reads them and yields when the client is behind (`Client`/`ClientWrite`
in `pg_stat_activity`), when a row waits for an object download, and when a row
waits for a lock. Delivered rows are final: a wait inside a row re-evaluates
only that row, and an effect makes only the rest of that row read
synchronously. The stream's scans and builds resume at their read
positions, so their downloads never count toward the restart bound. A
stream also returns its worker after 1,024 completed row steps when it can
keep sending. A list
probe's run reads, which start over with the row, count across the row's
attempts until it is delivered. A delivered row's receipts are released before the next row,
so memory holds one row's receipts however long the stream runs.

`COPY FROM STDIN` reads each wire frame in windows of its startup-sized
row buffer (`copy_line_bytes`). A complete row must fit in the buffer. A wire
frame can supply several windows, or a row can span several frames. After
1,024 row steps the worker returns the connection with its frame position
and COPY transaction intact. It can resume without new input or repeating
rows already accepted.

Every other large result spools, decided before any of its rows reach the
client; `pos3ql_result_stream_spooled_total` counts those by reason (`shape`,
`capacity`, `effects`). A spooled result yields on cold storage only until its
first byte reaches the client, then reads synchronously. That covers shapes
no retained tree reads yet, row locking, row security, a result that started an effect before it overflowed, and a
`FETCH` from a scrollable cursor that saves its history. A statement that does
not stream restarts from its start after each cold read.

**Paged portals.** An `Execute` with a row limit opens a streamable
statement's stream before running it, so a sort, grouping or hash table is
built once and its input reads resume instead of restarting. Each `Execute`
evaluates only the rows it returns, then the portal suspends with
`PortalSuspended`, keeping its read position and snapshot while other
statements of the transaction run. A connection has `result_stream_slots`
stream allocations: a running stream uses one and each suspended portal keeps
one. When all are held, other large results spool for `capacity`, and another
paged portal buffers its whole result in `portal_result_bytes` (`54000` naming
that setting when full), as do paged portals of other shapes; a buffered portal sends nothing before
its first page, so its reads yield throughout. DDL on a table a
suspended portal reads fails with `55006`, as in PostgreSQL. Under the other
protocols a join or grouping runs in the general executor first and streams
only once its output overflows.

**Cursors.** A forward `FETCH n` or `FETCH ALL` (simple Query or unpaged
`Execute`) from a cursor that reads as it fetches and saves no history streams
over the cursor's own retained query: no row is saved in `cursor_bytes`, and
a failure after delivered rows marks the cursor failed, as PostgreSQL does. A
cursor saves no history when it is `NO SCROLL` or forward-only, or scrollable
but unordered, not locking and free of volatile functions: backward motion
then rewinds its retained input to the first row under the same snapshot and
reads forward, so memory stays fixed. Scrollable cursors that evaluate
revisited rows again, or that sort or lock, save every visited row in
`cursor_bytes`. A cursor over a retained join is `NO SCROLL` unless declared
`SCROLL`, as PostgreSQL's join plans cannot scan backward; a `SCROLL` join
cursor with a volatile output list or filter saves its output rows, as
PostgreSQL's Material node does.

**Example:** `SELECT id, payload FROM orders` sent by a client on a slow link
delivers rows as the client reads them; while it waits for the client or a
cold block of `orders`, other connections run. `SELECT ... FROM orders ORDER
BY id` reads and sorts all of `orders` before its first row, then delivers
the sorted rows the same way.

#### What pauses today

| Path | Cold storage read |
|---|---|
| Queries before their first effect, including reads inside explicit transactions | Yields |
| Journal uploads and the commit's wait for its durable receipt | Yields |
| Maintenance: checkpoint capture, merges, index builds, journal and saved-file cleanup | Yields, using a separate maintenance read owner and fixed clients |
| A statement after its first effect (volatile function, routine body, sequence change, first output byte reaching the client) | Blocks until the statement ends |
| Output queued for a slow client | Never blocks; the connection waits for the client between messages |
| Result streams, including `COPY ... TO STDOUT` and a streamed `FETCH`: each row before its first effect | Yields; delivered rows are kept |
| Writes (`INSERT ... SELECT`, `UPDATE`, `DELETE`, `MERGE`, data-modifying `WITH`), also in a `CALL` or `DO` body: selecting and locking rows before the first row change, `VALUES` row or trigger body | Yields; the statement restarts from its start |
| Writes after their first row change, also in a `CALL` or `DO` body: each row's index maintenance, constraint checks, trigger bodies and `RETURNING`, until an effect a rerun would not repeat identically | Yields; only the unfinished row rolls back |
| A write's row after an effect a rerun would not repeat, or every row when such an effect ran in its scan | Blocks until the next step's rows or the statement's end |
| A top-level write's `AFTER ROW` events, immediate constraint checks and `AFTER STATEMENT` triggers | Yields; finished events are kept. An event's reads after its first effect block until that event ends |
| A rule action's row selection after the rule's earlier steps, when their rows could resume | Yields; the step rolls back to its start and the finished steps are kept |
| `AFTER` work of a top-level rule-rewritten write's steps | Yields; finished steps and events are kept |
| A data-modifying `WITH` main statement's row selection; `AFTER` work of writes inside routine bodies | Blocks until the next step's rows or that work ends |
| Routine calls inside a write's rows (`INSERT`, `UPDATE`, `DELETE`, `MERGE`, data-modifying `WITH`, rule actions, `INSTEAD OF` view triggers): row expressions, row triggers, `RETURNING`; `BEFORE` and `INSTEAD OF` trigger bodies that need the engine; the `AFTER` work of writes through views | Run on the engine between attempts; the write keeps its changed rows and finished steps. When an earlier trigger body in the row already changed data, that firing also reruns on the engine, so the call sees its changes. A storage or lock wait inside the call restarts the whole statement |
| Shared `COPY FROM STDIN` row writes, partition routing, named type input, index expressions and local BEFORE INSERT triggers | Yields on lock waits and cold key reads. The unfinished row resumes from its own input and reuses sequence values it already took |
| Immediate foreign-key checks and AFTER INSERT callbacks at `CopyDone` | Yield through the write completion cursor. Finished events and captured transition rows are kept |
| Foreign COPY's remote INSERTs and flushes | Block once they start. Rows and buffers can be formed before switching to an exclusive step |
| DDL and exclusive `COPY FROM` row writes | Blocks |
| Top-level `CALL` and `DO` bodies: queries and write scans before the statement's first effect | Yields; the body resumes at its waiting statement |
| Statements after the first effect inside a `CALL` or `DO` body | Blocks |
| PL/pgSQL retained cursor reads, including grouped `FETCH` and cursor `FOR` loops in procedures | Yields with cursor positions and previous effects kept |
| PL/pgSQL cursor opens that require materialization, locking cursor reads, and cursor reads inside triggers | Blocks |
| Client `COMMIT` and implicit Query, Sync and CopyDone commits: reads while saving retained holdable cursor inputs and checking deferred foreign keys | Yields before journal staging, including when the same queue includes trigger bodies. Completed cursor rows and events are kept |
| Held cursor queries that materialize as a unit, SQL in their row expressions, reads within deferred trigger bodies or constraint actions, `SET CONSTRAINTS`, `PREPARE TRANSACTION`, `COMMIT PREPARED` and `ROLLBACK PREPARED` | Blocks on storage reads |
| A `COPY TO` that cannot stream once its first byte reaches the client; logical-replication apply and initial copy | Blocks |
| Large-object fast-path calls, login event triggers, manual `CHECKPOINT` | Blocks |

The [executor and worker bundle](../PLAN.md#release-roadmap) includes the
remaining blocking paths and their resume and worker-progress checks.

**Example:** while one connection waits for a cold `orders` column, another
connection's cached lookup and a third connection's commit can finish. Had
the first statement already called `nextval('order_ids')`, its remaining
reads would instead block the worker.

### Retained plan tree

A result stream, a retained cursor and a top-level `SELECT` run in place read
their rows through a **plan tree** of nodes that each produce one row at a
time and keep their position between rows: a leaf (a table scan, literal
list, generator calls, a FROM-less row, or a join), an optional filter, sort or
grouping, the projection and the limit. The reader holds the leaf and the
optional sort or grouping in fixed records. The query arena stores the bound
query and variable-size state, such as captured row positions. Sorts,
groupings and hash joins keep their rows in `plan_build_bytes` leases.
Every node can advance, expose its current row,
release it, and rewind for a scrollable cursor. A wait inside any node returns
to the driver with every node's state kept, and the same step resumes. The top
filter, projection and limit run in the statement driver, so a routine call
there hands off on its row (`src/sql/query/retained/tree.rs`). A node never
repeats an effect: row receipts stay with the row being built and are released
when it is delivered.

No reader keeps a `Storage` borrow between calls: each call passes the
storage, and a reader's type does not carry its lifetime, so the compiler
rejects a node or scope that would keep one. A reader keeps only its
subqueries' cached values, and a data change's subqueries run through the
storage of the catalog evaluating them.

**Joins.** A plan PostgreSQL's join search chose runs as pull nodes, which the
general executor reads too. Retained readers use those nodes for eligible
modeled joins, including supported `LATERAL` scans.
[Query planning](query-planning.md#pull-based-join-executor) describes them.
Other eligible joins read through the retained reader's own levels, in
FROM order or cost order for a cross join. Their per-source state and append
branches draw from the reader's arena. A suspended stream keeps its table
dependencies in a startup-reserved bitmap sized by `max_tables`.

- A **nested loop** keeps per level its source position, its current row
  (nested in the allocation like a stack, so finishing a row releases exactly
  its bytes) and, for a `LEFT JOIN`, whether the row above found a partner;
  an inner level rewinds for each row above. `ON` and error-safe `WHERE`
  conjuncts run at the first level where their tables are bound. A `RIGHT`
  or `FULL` join of two items keeps one flag per right row in a
  `plan_build_bytes` lease and returns the unmatched right rows after the last
  left row. A `FULL JOIN` without an equality between the two sides fails with
  `0A000`, as PostgreSQL plans it only as a merge or hash join.
- A **hash join** is used where the general executor would hash, building the
  same side at the join's first row (a declared cursor's at `DECLARE`) into
  three `plan_build_bytes` leases: bucket heads sized from the planner's
  estimate, entries, and the rows in projected encoding. A wait during the
  build keeps the rows read so far. A preserved build side keeps its NULL-key
  rows and a match flag per entry, and returns its unmatched rows after the
  last outer row. A cursor moving back rereads only its outer table.

Admission reuses the general planner's choice, so streaming never turns a
hashed or indexed join into a full nested loop; a join the general executor
would probe through an index per outer row spools for `shape`.

**Grouping.** A stream or top-level `SELECT` run in place (not a declared
cursor) groups a single source or retained join when its keys, `WHERE` and
aggregate inputs are non-volatile and call no SQL-language routine, custom
aggregates' support functions are built-in (in object-store mode, also not
combined in parts), and any `ORDER BY` is an ascending, NULLs-last prefix of
its keys; without grouping sets or `DISTINCT ON`. A plain `SELECT DISTINCT`
groups by its output list the same way, each value keeping its first row's
spelling (`1` before `1.00`) as PostgreSQL's hashed `DISTINCT` does. At its
first row it reads its whole input. The input is saved:

- **per group** when every transition state has a fixed size or holds one
  value (`count`, `sum`/`avg` over integers, `money`, floats and `interval`,
  `min`/`max`, `bool_and`/`bool_or`/`every`, bitwise aggregates over integers,
  variance and standard deviation over floats, the two-argument statistical
  aggregates; no `DISTINCT` or aggregate `ORDER BY`): each group keeps its key
  and states in `plan_build_bytes`, found through a balanced tree, so `SELECT
  k, count(*) FROM t GROUP BY k` holds one record per distinct `k`;
- **per input row** otherwise: each row's keys and aggregated columns, ordered
  by key (stable), then each group's keys and results.

Groups come out in the general executor's order (keys ascending, NULLs last).
`HAVING` and the output list run per group as its row is returned. An error in
an aggregate's input is reported before the first row; one in a result,
`HAVING` or the output list follows the groups already returned, as
PostgreSQL's executor returns them. A top-level `SELECT` runs in place only
when its output list, `WHERE` or `HAVING` may hand a call off to a routine;
`SELECT count(*) FROM t` stays in the general executor. The general executor
groups, and computes windows, in several scans of the same input
(`src/sql/query/group.rs`): the `WHERE` conditions that call a volatile
function or a user routine, or read a correlated subquery, run once per input
row in its first scan, which keeps each row's verdict in a bit of the
statement arena's persistent tail for the later scans, so `SELECT max(h) FROM
s WHERE f() GROUP BY g` calls `f` once per row of `s`, as PostgreSQL does.

**Sorts.** At its first row a sort reads and filters its whole input and
saves each row's sort keys, the output items that run before the sort and,
when a volatile item runs after it, the row's input columns, in two
`plan_build_bytes` leases, ordered as PostgreSQL's in-memory tuplesort
orders them; a volatile item runs as its row is returned, so `nextval`
numbers rows in output order. Sort keys, the filter and items run before the
sort must be non-volatile and call no SQL-language routine; with `LIMIT` or
`OFFSET` those items must be columns or constants. `DISTINCT ON` sorts by
`ORDER BY`, then its remaining expressions ascending, and returns the first
row of each run.

In object-store mode, when the saved rows would pass `work_mem` or the leases
cannot hold the next one, the sort writes them as an external run on the
block grid, as the general executor's sorts do, and empties its leases. Its
runs' handles (about 14 KiB, in one lease) are all it keeps between rows of
its input, so a cold read or lock wait during the fill resumes with them;
writing a run reads no block. When the input ends it merges the runs eight
at a time until at most eight sorted sequences remain, then returns the merge
of those one row per call. Each merge input leases 512 KiB: the decoded block
it reads and its current row. A block that is not cached pauses the reader
like any other read, and every merge keeps its position: each input's run
cursor, block and row stay in the leases, and an intermediate merge ends the
output run it was writing at the pause, continuing into a new run of the
same sequence on the next call. So no run is written twice and no read
starts over. The runs' files belong to the statement, result stream or
cursor that owns the reader and are released when it ends; the sort's
leases are released when the reader is dropped, after its last row, an
error, a cancel or a closed portal. A sort whose single row, or whose merge
inputs, do not fit `plan_build_bytes` fails with `54000` naming it. So
`SET work_mem = '64kB'` and `SELECT ... FROM orders ORDER BY payload` over
1 GiB of rows streams the sorted rows to a slow client with about 64 KiB of
rows plus at most eight 512 KiB merge inputs resident, where the general
executor would spool the whole result. The general executor's sorts write
and merge their runs inside an attempt that a cold block restarts, with the
statement's repeated downloads read synchronously.

**`UNION ALL`.** Eligible streams and declared cursors read up to eight
branches in order, as PostgreSQL's Append node does. Each branch runs its
own plan and coerces its rows to the combined column types. Its expressions
must be non-volatile and call no routine body. Streams allow up to eight
physical tables across the branches and open before executing the first one.
A scrollable cursor can refill a fetch window under its opening snapshot.
For eligible scans and append branches it keeps up to 16 input positions,
starting at intervals of 64 output rows. When the positions fill it doubles
the interval. A refill uses the nearest position before its first requested
row, including the branch, remaining `LIMIT` and the spill merge position
where applicable. Retained join levels also save their bound outer rows,
hash probe position, `LATERAL` bounds and outer join match flags. An ordered
index cursor keeps its candidate list and seeks within that same order.
An independent `LATERAL` child saves the number of rows it emitted. A seek
restores the outer binding and advances the child under the cursor snapshot
to that position.
Nested children use the same snapshot. The reader keeps their physical
tables and the tables read by its bound expression subqueries in its read
set even before those inputs open.
An independent `WITH` producer belongs to the enclosing statement. Nested
`LATERAL` readers carry that owner through their plans so a rescan can
release the child's memory and leave the producer's stored rows in place.
The cost planner's pull nodes also save positions in nested loops and
parameterized scans, including index and bitmap scans inside scalar `LATERAL`
bodies. They keep each saved candidate list with its outer binding.
Completed `Materialize` and `Unique` stores keep their rows. A single-batch
hash join saves probe and match state, and a merge join with reusable stores
saves the active and marked positions. A separate restore block holds the
live bindings, so recycling a checkpoint slot leaves the running join intact.
A `Memoize` hit saves its unread rows independently of the cache. A miss
resumes the input for the saved binding.
A store that rebuilds for a different outer binding keeps its contents in
the saved position. This covers `Materialize`, `Unique`, merge inputs, and
hash tables. A rebuilt multi-batch hash table keeps its pending partitions
and the active batch's probe and unmatched rows. On a seek the join copies
them into its own workspace so the cursor can recycle the position while
the join continues. A multi-batch hash join with fixed inputs uses up to a
third of the scan position reserve for a shared journal of build rows and
deferred outer rows. When the journal fills, earlier positions remain usable.
The scan position reserve is one eighth of `cursor_query_bytes`, capped at
64 KiB. When `cursor_query_bytes` is at least 64 KiB, each cursor also reserves
twice that setting, capped at 1 MiB, for plans with rebuilt stores. These
plans keep up to four larger positions. A branch whose positions exceed
the available space refills from an earlier position or the start.

**Opening and capacity.** Eligibility and the reader share one admission
function, decided from the query's shape before it runs, and promotion never
makes a result fail that would have spooled. A stream holds its opening
messages (RowDescription, or CopyOutResponse and a COPY header) in a 16 KiB
part of `result_stream_bytes` until its first row is prepared. If opening or a
build fails for capacity (`54000`: `result_stream_bytes`, the opening messages
or `plan_build_bytes`), nothing has been queued, so the statement runs again
with its output spooled, counted under `reason="capacity"`; a rerun that waits
for storage spools again rather than promoting. Any other build error follows
the opening messages, as PostgreSQL sends them first. A declared cursor whose
build does not fit at `DECLARE` saves its rows in `cursor_bytes` instead.

**Query rewriting before planning** (shared by streams and the general
executor):

- *Aggregate levels:* each aggregate call belongs to the innermost query whose
  columns its arguments read, so `SELECT (SELECT max(t.id) FROM u) FROM t`
  aggregates `t` and returns one row; placement errors (an aggregate in
  `WHERE`, `JOIN ... ON`, `GROUP BY`, ...) are reported before any row is read
  (`src/sql/query/aggregate_levels.rs`).
- *Subqueries in FROM* are merged into their query when exact, as
  `pull_up_subqueries` does, so `SELECT * FROM (SELECT 10/x AS q, x FROM t) s
  WHERE x <> 0` filters before it divides and an unread output is never
  computed. Not merged: grouping, aggregates, windows, `DISTINCT`, `ORDER BY`,
  `LIMIT`, locking, set-returning or volatile output, security-barrier views,
  names the merge could rebind, and under a nullable outer join, a `WHERE` or
  outputs that are not null whenever their columns are. A view merges when the
  caller holds `SELECT` on all of it. Outer `WHERE` conjuncts reading only a
  kept subquery's columns are pushed into it under the view-filter safety
  rules, and `HAVING` conjuncts without aggregates, volatile calls or
  subqueries move into `WHERE` (`src/sql/query/pullup.rs`). A plain scan can
  read a single kept subquery with routine calls as it produces rows. For
  example, `SELECT * FROM (SELECT f(1) UNION ALL SELECT f(2)) s LIMIT 1`
  never calls `f(2)`.
- *CTEs and views* expand as in the general executor. A CTE is inlined when it
  is not recursive, data-modifying, `MATERIALIZED` or volatile and is read
  once (or is `NOT MATERIALIZED`); one nothing reads never runs. A query with
  a CTE that must run once, or a view the caller may read only in part,
  spools for `shape` (`src/sql/query/cte.rs`). A materialized CTE that
  its readers pull on demand keeps one run in the statement arena. Each
  reader has its own position in the stored rows. A cold table scan can
  assemble a row across object blocks in the producer's statement arena.
  `EXPLAIN ANALYZE` keeps the producer's counters across routine calls.
  A retained nested loop can rescan a shared store on either input. In a
  driven insert it can also pull `RETURNING` rows from a data-modifying
  CTE, running each write step when its next row is needed. A retained hash
  join can read shared CTEs on both sides. A full hash join fills its build
  before probing, and the build keeps its position across waits. The row's
  scalar expressions read writing CTEs from the same statement stores as
  the join.
  Analyzed CTE stores count each saved row once, including rows reached by
  a retained reader. Driven inserts can append as many branches as the
  statement arena holds. A branch starts its function scan at its first
  read after its bounds. A retained
  sorted grouping over one unordered input holds the ordered input in
  plan-build leases and folds one group as the CTE's readers reach it.

**Subqueries.** An uncorrelated scalar, `EXISTS`, `ARRAY`, row or
`IN`/`ANY`/`ALL` subquery that calls no volatile or user-defined function runs
when an expression first reads it, as PostgreSQL's initPlans and hashed
subplans do, and keeps its value for the statement (in `result_stream_bytes`
or the statement arena's persistent tail); a list keeps its members as encoded
rows or, in object-store mode, an external run. A probe reads that run from
its first block for every row and yields on an uncached block like any other
read; the row's next attempt finds it in the block cache. Without a cache each
attempt can download the run's blocks again; those downloads count toward the
restart bound (**Restarts always finish** under
[Execution model](#execution-model)), also across a result stream row's
attempts, so one that repeats them without progress reads the rest of the statement
(in a stream, the row) synchronously. So `SELECT (SELECT 1/x FROM
z) FROM empty_table` returns no rows (`DeferredSubquery` in
`src/sql/eval/mod.rs`). A `WHERE` conjunct reading no column of its query runs
once before the scan, as PostgreSQL's one-time filter. A data change's
subqueries read as of its command (`DmlSubqueries`). A subquery nested in a
query that runs per row (a correlated or `LATERAL` subquery, a set-operation
branch, a function in `FROM`) has a slot in the persistent tail, so `SELECT
(SELECT x + (SELECT nextval('s')) FROM z WHERE x <= t.id) FROM t` calls
`nextval` once.

A non-hashed `ANY` or `ALL` can stop as soon as one row decides its result.
For `VALUES`, eligible local scans and joins, and unordered `UNION ALL`
queries of eligible `SELECT` branches, the next comparison
reuses the projected rows already read and resumes at the next row. A join
keeps each active input's position and row. With saved table generations,
the producer keeps its input workspace and a 64 KiB output buffer in
`plan_build_bytes`.
Projected rows too large for a run's object block use separate leases from
that pool. Completed runs belong to the statement or portal and survive
later comparisons and page fetches. A branch evaluates its `LIMIT` and
`OFFSET` the first time a comparison reaches it, including branches that sort.
With `enable_material` off, an unordered comparison rescans its input. A
direct function scan reruns its projection for each comparison. An empty scan
returns `FALSE` for `ANY` and `TRUE` for `ALL` without evaluating the operand.
An eligible ordered scan or join sorts its input once and pulls the output that
PostgreSQL places above the sort as each comparison reads it. This includes
`DISTINCT ON` with its distinct keys read from storage. A projected sort key
uses the value already computed for its output column. An output that
repeats a sort key can reuse its value, and output slots named separately
as keys keep their own values. With
`enable_material` off, each comparison rewinds the sort and reruns the
projection above it, including when the sort uses external runs.
`EXPLAIN ANALYZE` uses these same readers. A `Materialize` node counts the
rows each comparison reads. Its child plan advances when the comparison
reaches the end of the saved prefix. A projection below `Limit` counts work
done for `OFFSET` rows, and a sort reports its method and space even when
its final projection runs above it. An unused branch is marked
`never executed`.

A correlated subquery is bound once per statement against its outer rows'
types (`SubqueryBinding`); one nested in a per-row query is bound at its first
run in a fixed 64 KiB workspace of the persistent tail (`NestedBindings`),
whose exhaustion fails with `54000`. It runs only when evaluation reaches it
(`CorrelatedSubqueries` in `src/sql/query/subquery.rs`), so a `CASE` branch or
`COALESCE` argument not taken never runs its subquery. Correlated subqueries,
and subqueries in a `UNION ALL` or a declared cursor, still spool or save
their rows.

Every other shape runs in the general executor, which materializes in the
statement arena and cannot pause after its first byte.

**Node summary**

| Node | State it retains | Memory owner |
|---|---|---|
| Scan (table, literal list, generator calls, FROM-less row) | Read position and current row | Stream or cursor allocation |
| Filter, projection, `LIMIT`/`OFFSET` | Condition, items, remaining counts | Node record |
| Join-search pull nodes | See [query planning](query-planning.md#pull-based-join-executor) | `plan_build_bytes` for a stream or cursor; the statement's memory in the general executor |
| Retained nested-loop join (inner, cross, `LEFT`; `RIGHT` and `FULL` of two items) | Each level's row bytes, position and matched flag; a flag per right row for `RIGHT`/`FULL` | Stream or cursor allocation; right-row flags in `plan_build_bytes` |
| Retained hash join (two tables, every join type) | Build rows, entries and bucket heads; a match flag per entry when the build side is preserved | `plan_build_bytes` / `plan_build_leases`; exhaustion is `54000` naming them |
| Grouping and plain `DISTINCT` | Each group's key, states and held values; or every input row's keys and columns, then each group's results | `plan_build_bytes` |
| Hash aggregate (general executor: a one-table hashed `DISTINCT`, and the order of hashed groupings) | PostgreSQL's `simplehash` buckets, each group's row of the current batch, spilled rows in 8 kB tape blocks a read batch frees for reuse | `plan_build_bytes`; exhaustion is `54000` naming it |
| Sort (also `DISTINCT ON`) | Sort keys, saved output and input columns of every row; in object-store mode past `work_mem`, external run handles, then per merge input a block, its run cursor and current row, and the last row returned | `plan_build_bytes`; runs in object storage, owned by the statement, stream or cursor |
| `UNION ALL` | Each query's plan and the current query | Stream allocation |
| Uncorrelated subqueries | Each value, or a list's encoded rows or external run | Stream allocation or persistent tail |

### Write sub-statements that run as their rows are read

PostgreSQL runs a data-modifying `WITH` query, a rule's action and an
`INSERT ... SELECT` source as plan nodes the consuming statement pulls rows
from, so their row triggers, calls and sequence values interleave with the
consumer's. `WITH w AS (INSERT INTO a ... RETURNING x) INSERT INTO b SELECT x
FROM w` queues `a`'s row 1, `b`'s row 1, `a`'s row 2 and so on, and `a`'s
statement event once `b` reads past `w`'s last row.

A data-modifying `WITH` query is bound as a relation whose rows live with the
statement's invocation log (`WriteProducer` in `src/sql/query/mod.rs`). A
reader pulling rows one at a time reads it through a retained scan node
(`RetainedSource::Produced`): a row past those the query returned makes its
next step the attempt's pending call, which the engine runs between the
reader's rows. An `INSERT ... SELECT` step reads its source through an
engine-driven retained reader (`src/sql/driven_insert.rs`) and writes each row
by its own call of the insert (`InsertSource::Produced`); an `UPDATE`,
`DELETE`, `MERGE` or `INSERT ... VALUES` step ends at the start of the row
after one that returned a row, as ModifyTable returns each row first. The
reader and analysed statement live in a 512 KiB block of the statement arena's
persistent tail; each attempt's work is reclaimed, so memory does not grow
with the rows.

Readers that pull row by row: a `SELECT` whose single `FROM` item is such a
query (or a `UNION ALL` of such `SELECT`s) when it calls routines or when
partial reading is visible (`LIMIT`, `OFFSET`, several readers); an `INSERT
... SELECT` step reading another; and a top-level `INSERT ... SELECT` reading
one. After the main query every data-modifying query runs to its end, last
first, as `ExecPostprocessPlan` does. Sort, aggregate and window readers read
their whole input first, as PostgreSQL's do; a join reader reads the query
whole at its first read, which matches PostgreSQL only when its plan hashes
the query. A wait inside a step runs the statement again from its first start.

### How saved state is owned

A paused command must resume exactly where it stopped, without repeating
effects. The general rule: **everything needed to resume moves out of
temporary statement memory into a startup-reserved owner before the command
pauses**, and every completed effect leaves a **receipt** that resumption
replays instead of running the effect again.

| Saved state | Owner |
|---|---|
| Procedural positions, lexical frames, source images, resolved local declarations, loop scopes, named-output bindings, caught error text | `execution_control_bytes` / `execution_control_leases` |
| Saved local values, trigger `OLD`/`NEW` rows and arguments, transition tables, loop inputs, set-returning results, `EXECUTE ... INTO` results, finished expression values of a waiting statement | `row_work_bytes` / `row_work_leases` |
| Completed function results, argument values, selected functions and casts, sequence and advisory-lock receipts | The statement arena's retained region (the invocation log), within existing statement capacity |
| Checked literal inputs saved with routines and stored definitions | `table_metadata_bytes` / `table_metadata_leases`, with `routine_input_slots` control records |
| Execution schemas | `definition_image_slots` |
| Result output queued for a slow client | Rows: `result_spool_bytes` / `result_spool_leases`, released as soon as the client drains them. Closing messages: a private reserve of `conn_send_buffer_bytes` per connection |
| A result stream's query text, parameters, row positions and saved-file readers | `result_stream_bytes` per stream, `result_stream_slots` streams per connection; released at completion, error, cancel, timeout or disconnect, and for a paged portal when the portal is closed or rebound or its transaction ends. Not visible in `pg_cursors` and not counted in `max_cursors`. A streamed `FETCH` keeps its rows' state in its cursor's own allocations |

Further rules that apply to every saved owner:

- **Environment.** A paused call saves its search path, settings, effective
  user, statement and transaction timestamps and original deadline, and
  reinstalls them on resume. Another connection cannot lend it settings or
  renew its timer. A failed reattachment restores the caller's environment.
- **Identity checks.** Saved state records its connection, database,
  transaction, command and arena. Resuming under a different owner fails with
  `40001` or an internal error before changing any state, and leaves the saved
  state intact.
- **Receipts.** For example, a function that writes an audit row, issues an
  order number, then waits for an advisory lock resumes with the same local
  values and writes that audit row once. `PERFORM write_audit('one'),
  wait_for_lock(), write_audit('two')` inserts each row once even if the lock
  waits repeatedly; a second lock call in the same statement reuses the first
  call's receipt instead of taking another hold.
- **Unsupported restarts fail loudly.** A path that cannot save its progress
  returns `0A000` and rolls back rather than repeat a write — for example
  `routine call cannot resume a write that changed foreign rows` after a
  write changed a foreign table's remote rows; or an unsaved volatile
  value such as `random()`. Contexts with no resumable executor reject advisory
  unlocks with `0A000`.
- **Typed wait markers.** Internal waits use a typed marker, not a SQLSTATE.
  An application raising `PZ001` returns or catches it normally; it cannot park
  a connection.
- **Exhaustion.** A full pool returns `54000` naming its settings. Growing a
  saved buffer reserves its replacement first, so failure keeps the previous
  value readable.

A top-level `CALL` or `DO` keeps its waiting PL/pgSQL body on the
transaction: lexical position, local values, settings, timer and journal
position, in the same pools as a saved function. A nested `CALL` keeps the
callee's body in its caller's saved frame. Each body statement is its own
rollback boundary: a write that waits for a row lock rolls back only itself
and runs again on resume, so the body can wait after its own `COMMIT` or
`ROLLBACK`, which start new transactions without ending the statement or its
effect journal. Ending the statement by error, timeout, cancel or disconnect
releases the saved body.

With `track_functions = 'all'`, an active function timer owns one of 1,024
entries on the SQL execution thread. A paused call releases its entry and
re-admits it on resume, so another client's calls are not counted as its
children. Exhaustion returns `54000` naming the function timing stack.

### Stored expressions

PostgreSQL stores a CHECK constraint, an exclusion constraint's elements and
predicate, a column default or generation expression, and an index key
expression or predicate as an analyzed tree that
names functions, operators, types and collations by OID. pos3ql stores the
SQL text and, beside it, the dependency list captured when the expression was
written: each entry pairs the spelling used with the object it resolved to
under the creator's `search_path`. Before an expression runs, is printed
(`pg_get_constraintdef`, `pg_get_expr`, `pg_get_indexdef`, `\d`) or describes
a key, its text is bound to those objects under their current names. So with
`search_path = app` at creation, `CHECK (score(a) > 0)` keeps calling
`app.score` after the path changes, after `ALTER FUNCTION app.score RENAME TO
rank` (printed as `app.rank(a)`), and after `ALTER SCHEMA app RENAME TO core`.

| Owner | Where the list lives | Limit |
|---|---|---|
| CHECK and exclusion constraints, defaults, generated columns | The table definition, frozen into `table_metadata_bytes` | 64 entries per table |
| Index keys and predicate | The index definition | 16 entries per index |

Each single expression also respects `max_stored_query_dependencies_per_object`.
Exceeding a limit returns `54000`. Sequence references are not in the list:
`nextval('s')` keeps its regclass literal, which sequence renames already
maintain.

The lists produce `pg_depend` rows as PostgreSQL's do: a constraint, default
or index depends normally on what it names, and a generation expression
internally on its column. `DROP ... RESTRICT` of a named object therefore
fails listing them, and `CASCADE` drops the CHECK and exclusion constraints,
clears the defaults, drops the generated columns and drops the indexes (after
the drop that removed the object, in one statement). An exclusion
constraint's index likewise depends on a user-defined operator class it uses
and the constraint on a user-defined operator it compares with. A partition's
or `LIKE` copy's constraint keeps its source's list. Statistics expressions,
trigger conditions and domain constraints still store plain text; renaming
or moving a routine or type one of them names is refused with `0A000`, and so
is renaming an enum label any stored expression spells.

### Catalog reads within a statement

PostgreSQL reads every catalog relation a statement scans under the
statement's snapshot, so `SELECT mk(g), (SELECT count(*) FROM pg_class) FROM
generate_series(1, 3) g`, where `mk` creates a table, counts the tables that
existed when the statement began. Before a query that calls a user routine
runs, and before any data change, compound query or `WITH` statement runs
(a trigger may change the catalog), pos3ql builds an image of every
`pg_catalog` relation the statement names, directly or through views, in the query workspace's `catalog_image_bytes`
arena, and the query's scans read those images until it ends. A query that
calls no user routine cannot change the catalog while it runs, and builds its
images as it first reads each relation. A volatile routine's statements read
the catalog as it is when they run. A statement pins at most 256 images,
nested routine statements included; that limit or a full arena returns
`54000`.

### Statement preparation

Function calls bind their selected function, argument mapping and declared
types before running arguments, using PostgreSQL 18.6 declarations through
static indexes rather than a growing candidate list. Defaults keep the object
identities captured at creation, so a renamed sequence cannot be replaced by
another sequence with its old name. Planner safety facts cover all 3,397
procedures in the pinned PostgreSQL catalog, including internal ones that are
not callable from SQL;
[source hashes](https://github.com/e6qu/pos3ql/blob/d79ba0232874d6dfbd7a9f7a744af9a9a12f3318/tests/external/reference/2026-11-03-input-plans/planner-procedure-properties.json)
record their origin.

Some literals are checked when SQL is prepared, such as
`'{approved}'::checked_status[]`, where `checked_status` is a domain (a type
with extra constraints). The checked value belongs to the SQL source that
analyzed it:

| Source | When inputs are checked and how long they are kept |
|---|---|
| Simple command | At admission; a new command checks again |
| SQL `PREPARE` or protocol Parse | Once; kept with the statement and its portals |
| SQL function or procedure body | `CREATE` validates; the first runtime call in a backend checks again and the backend keeps the result |
| SQL function considered for inlining | By the caller's planner; kept with the caller's plan if inlined |
| Static PL/pgSQL statement | When first reached; kept by the backend for that definition, input types and collation |
| Dynamic `EXECUTE` | Every execution |
| View, rule, default or `BEGIN ATOMIC` body | With the definition; kept in its immutable metadata image and restored at recovery without re-checking |

`DISCARD PLANS` makes later admissions prepare again; running calls, portals
and cursors keep their checked images. `DISCARD ALL` also releases cached
routine-input plans. Neither re-evaluates inputs saved in schema definitions.
Native regressions in `src/sql/tests/type_input_binding.rs` and
`src/sql/tests/type_input_positions.rs` retain the PostgreSQL 18.6 reference
SQL digests for these distinctions.

Parse, Bind, Describe and `COPY` each restore their own connection's user,
search path, timezone and command timestamps. The original command deadline is
not renewed between protocol messages; an expired Sync still completes error
recovery with ReadyForQuery. Once durable publication starts, a timeout cannot
cancel the required commit receipt.

Leaving a routine configured with `SET` restores only the settings named in that
clause; an explicit session-wide `SET` inside it survives. A connection-wide
64-bit setting counter never wraps; exhausting it returns `54000` with
`session setting assignment counter exhausted`. These rules follow PostgreSQL's
[SET contract](https://www.postgresql.org/docs/18/sql-set.html).

PostgreSQL reference captures for procedural execution:
[nested results](https://github.com/e6qu/pos3ql/blob/main/tests/external/reference/2026-11-06-nested-callback-results/README.md),
[saved output scopes](https://github.com/e6qu/pos3ql/blob/main/tests/external/reference/2026-11-06-saved-output-scopes/README.md),
[name bindings](https://github.com/e6qu/pos3ql/blob/main/tests/external/reference/2026-11-06-procedural-name-bindings/README.md),
[lexical scopes](https://github.com/e6qu/pos3ql/blob/main/tests/external/reference/2026-11-06-procedural-lexical-scopes/README.md),
[parameter scopes](https://github.com/e6qu/pos3ql/blob/main/tests/external/reference/2026-11-06-procedural-parameter-scopes/README.md)
and [caught diagnostics](https://github.com/e6qu/pos3ql/blob/main/tests/external/reference/2026-11-06-caught-diagnostics/README.md).
The [compatibility guide](postgresql-18-compatibility.md) owns the supported
SQL and procedural surface.

### Commit publication

A commit stages private journal records, uploads them, then conditionally
advances the commit head before the transaction becomes visible and the client
sees success; [writes and the success response](#writes-and-the-success-response)
gives the steps. A storage wait during publication resumes that publication; it
never executes the command again. Standalone utilities with an immediate commit
boundary, such as `CREATE DATABASE`, finish durable publication before their
Execute response.

### Catalog history at commit

At commit, `catalog_snapshot::capture_transaction` synthesizes each catalog
relation the transaction's changes can affect twice, as committed and as the
transaction sees it, and records the rows that differ. When every change edits
one table, `reached_tables` limits the per-table catalogs (`pg_class`,
`pg_attribute`, `pg_attrdef`, `pg_constraint`, `pg_depend`, `pg_index`,
`pg_inherits`, `pg_trigger`) to that table's partition or inheritance family
and the tables one foreign key away; other changes compare every table.
`pg_proc` history includes only built-in routines with a per-database entry.
Test builds repeat every selected capture over all tables and fail on any
difference. Committing 300 foreign-key-chained tables' DDL
(`configured_transaction_capacity_covers_truncate_fanout_and_prepared_cold_recovery`,
`native-ci` build) takes 32 s, down from 94.5 s before the selection.

## Reads and storage layout

The durable layout is log structured: new transactions and saved generations
append immutable objects. Small mutable roots identify the committed log and
checkpoint inventory. An object with a content-derived name is never edited in
place. Local RAM and disk accelerate access and can be rebuilt from durable
state in object-store mode.

| Mechanism | What it saves | Example and limit |
|---|---|---|
| Full-slice column groups, called PAX | Downloads for columns that are not needed | Reading `id, status` can skip a large description column; predicates, reconstruction and exact checks can still require more columns |
| Packed, compressed row deltas | Descriptor and column-object overhead for small changes | Updating a few orders writes small row groups rather than a full wide-table slice |
| Eight-byte column extent alignment | Gives encoded column values aligned offsets within packed objects | This is a layout guarantee, not a CPU throughput or sector-size claim |
| Packed objects and verified byte ranges | Request overhead and unnecessary transferred bytes | Several independently verifiable extents can share an object; a ranged GET fetches the selected extent |
| Sparse row indexes and Bloom filters | Reading generations or groups that cannot contain a row | An absent order number can avoid a data read; several generations can still need checking |
| Durable value indexes | Searching unrelated rows or regions | Btree/hash, geometric bounds, interval bounds and GIN postings narrow candidates; exact SQL and visibility checks still determine results |
| Reuse of unchanged immutable groups | Rewriting already saved data | Checkpoint/merge work can reference unchanged PAX groups; changed groups still need output |
| Memory/disk caches and retained reader buffers | Repeated downloads and repeated decoding after a wait | A resumed query retains completed columns and navigation even if the shared cache evicted them |
| Bounded batches of object requests | Serial network round trips | Missing selected columns and independent physical writes can overlap within configured request slots |

These mechanisms are implemented; their production benefit has not been
quantified. PAX is a column-group layout within saved row generations. It does
not imply a separate user-selectable columnar table access method, vectorized
SQL execution, multi-core queries or Parquet compatibility.

An immutable sorted row file, or SST, orders versions by row identity and
commit position. Newer versions are considered before older versions for the
same row. A reader combines applicable saved generations with its resident
changes and deletion markers. Large rows can require an overflow chain;
reading one row is therefore not a fixed number of GET requests.

Joins the [join search](query-planning.md#joins) does not plan run pos3ql's
own order. Two sources joined by up to eight equality keys use a bounded hash
build (fixed 32,768-entry ceiling) over tables, catalogs, derived results and
external sort runs, hashing an outer join's nullable side when it fits, else
its preserved side; other joins, and builds that would not fit, run as nested
loops. A `WHERE` condition is checked at the first level where all its sources
are bound. A materialized source (a catalog relation, CTE or subquery result)
has no index, so a level comparing one of its columns with an earlier source
hashes that column once. Within one statement, a `pg_catalog` base relation is
built once and reused by every scan until the statement writes or changes the
catalog, so psql's `\d`, `\dT` and `\dC` queries do work proportional to their
results rather than to the product of the catalog sizes.

See [index navigation](index-navigation.md) for searchable summaries and exact
checks, and [durable formats](durable-format.md) for encodings and accepted
readers. PostgreSQL's catalog alignment and heap properties describe the SQL
interface; they do not prescribe pos3ql's object layout.

## Writes and the success response

1. SQL checks permissions, constraints and locks and prepares private row and
   catalog changes. Rollback records and journal staging must fit their pools.
2. Before durability, admission reserves replacement table/type definitions,
   index-binding roots and row keys. It retains the completed command while
   required locks or storage are unavailable.
3. A commit captures immutable journal bytes and a descriptor. Independent
   uploads can overlap, and several transactions can share the publication.
4. A conditional update advances the commit head only after the required
   uploads succeed. It preserves the committed predecessor and writer identity.
5. The complete transaction installs in memory, its visible position advances,
   locks release, and the server can send success.

**Example:** updating an order and its invoice in one transaction cannot expose
one changed value and one unchanged value during installation. An older report
can retain its earlier values. A new command waits through the installation
boundary rather than observing half a transaction.

Admission is cancellable before durable publication. A wait preserves
completed defaults, triggers and buffered results; resuming continues the
commit instead of executing the command again. Share relation locks protect
affected tables: ordinary SELECTs and unrelated work can proceed, while
conflicting writes wait. Publication consumes reserved owners rather than
allocating or rebuilding metadata after durability.

After a restart, saved prepared transactions reconstruct their private row and
catalog changes from the journal, including types, indexes and stored queries,
bound in their own database against their own private definitions. Other
transactions still see the committed definitions. `COMMIT PREPARED` completes
admission before making its decision durable, then installs the reserved
changes through normal publication; `ROLLBACK PREPARED` releases them with the
same captured identities and ordinary undo records.

The commit head is ordered because confirmed transactions need one recoverable
history. This does not require serial uploads. More upload slots do not remove
root-update latency or conflicts between transactions updating the same row.

The development and test setting `object_store = off` syncs a local recovery
journal before acknowledging success. Loss of that journal loses the database.

No success response crosses the durability boundary. If durable publication
fails, buffered success responses waiting on it are replaced by that error; a
client whose commit was staged instead receives fatal `08007` `commit outcome is unknown;
reconnect before checking it` and its connection closes. With object storage
on, a lost success reply is an uncertain client outcome, not
permission to repeat an external payment blindly.

## Maintenance and scheduling

The server advances checkpointing, file merges, history cleanup, heap relocation
and eligible deletion in bounded turns, between client messages and while idle.
No operating-system cron entry is needed for this internal work. Socket
readiness resumes waiting network requests; owner contention and failed
maintenance retry every second. A quota of 64 visited row slots per turn is a
work bound, not a latency guarantee.

- **Checkpoint:** writes captured committed versions and publishes a complete
  manifest, the inventory of saved objects and definitions. Later commits stay
  in the journal. Finishing an older checkpoint cannot clear newer writes or
  ANALYZE results. Index output is saved only when both its catalog identity
  and its row-decoding context are committed.
- **Merge:** combines saved generations, keeping versions needed by readers.
- **Deletion:** respects current roots, retained readers and backups. Releasing
  the final reader schedules eligible file cleanup. Deleting a backup also
  schedules pruning of the journal covered by the published checkpoint.
  A retained sequential scan charges reads to its selected relation identity
  through transaction and savepoint completion.
- **History cleanup and relocation:** visit the ordinary shared row pool once
  per pass and the large-object pool separately; a typed cursor reports current,
  skipped-stale or complete positions, and generation checks prevent a reused
  cell from being treated as the earlier row.

Maintenance waits do not block foreground work. Checkpoint row capture, row
output, index input scans, sort-run merges and index output share one
maintenance read owner, reserved in the fixed read pool alongside connections
and subscription workers, with private startup-reserved row and scan buffers.
Journal cleanup and saved-file cleanup each use their own fixed metadata
client, backup list and deletion queue, and keep their listing positions across
waits. Saved-file cleanup visits published inventories and installed row
generations over multiple turns. It rechecks readers that acquired a file
during discovery and validates the complete keep-set before deleting;
durable file writers pause while that decision drains, while foreground RAM
edits continue. A database clone that shares saved files restarts the table
inventory of a pass in progress. A cleanup pass has a fixed cutoff; newer
checkpoints queue the next cutoff instead of restarting it.

Cleanup and checkpoint output admit each other at one boundary on each side
(`src/checkpoint/garbage.rs`). Files a checkpoint writes stay owned until its
manifest publication resolves; a publication that is retrying, or whose writer
was fenced, keeps them. While a checkpoint or an upload owns files no saved
root names, cleanup neither captures a keep-set nor deletes. While cleanup
holds a keep-set, no producer writes, including the first write of a new
checkpoint. An upload is cancelled only by the job that wrote it.

External query runs (the sorted rows of a sort, grouping or `IN` list in
object-store mode) have no saved root, so cleanup protects them differently
(`src/storage/run_files.rs`). Every block a run writes is recorded in a fixed
1 MiB startup log of eight generations, and a sorter is leased only while a file
owner is selected: the running statement, or the result stream, paged portal
or cursor whose query is reading. A `COPY FROM` row or end, routine calls
included, keeps its runs with the `COPY`. Other SQL that runs outside a
statement gets an owner for that work: a replicated change, a commit's
deferred triggers, login event triggers. Each cleanup pass opens a new generation and
forgets those no live owner started in; just before deleting a block, cleanup
skips it if any kept generation may hold it. So a paged portal that keeps its
`IN` list's run between client reads keeps those blocks until it closes. A
false positive only keeps a garbage block until a later pass. While a deletion
is in flight its block is fenced: a run writing that same content-addressed
block waits (`ObjectIo`) and writes it again after the deletion completes.

**Example:** while an index on saved `orders(customer_id)` waits for storage, a
cached order lookup and another connection's commit can finish. The index
becomes a saved root only after its complete output uploads and the matching
manifest publishes. Replacing its table or changing its inputs abandons the old
job and releases its read request.

`REINDEX` rebuilds from rows, not from the possibly damaged saved index.
`REINDEX TABLE CONCURRENTLY` follows PostgreSQL's phases (commit replacement
entries, wait for earlier writers, build, validate against later writes, wait
for earlier readers, swap, retire and drop); cancellation can leave a
committed invalid replacement or retired index, as in PostgreSQL. A
primary-key constraint keeps its identifier and comment; its backing index
gets a new one. Concurrent rebuilding of an exclusion index is rejected; a
table rebuild warns and skips exclusion indexes and live invalid indexes.
Schema and database rebuilds finish one table at a time. Keys keep the name
chosen at creation (renaming `orders` to `archived_orders` preserves
`orders_pkey`), and changing a table's owner changes its live indexes' owners
in the same transaction. The
[compatibility guide](postgresql-18-compatibility.md) owns the supported
boundaries.

Application jobs, migration scheduling and backup schedules are operator work.
There is no built-in SQL job scheduler or PostgreSQL background-worker ABI.
See [operations](operations.md#scheduled-work-and-schema-migrations) for examples
and [backup rules](backup-restore.md) before scheduling an offline backup command.

## Memory and physical size

Every pool below is reserved at startup and never grows. Exhaustion returns
`54000` naming the pool or its settings, with requested bytes, free bytes, the
largest free extent and remaining lease descriptors where applicable. Byte
pools must be positive multiples of 64; each range rounds up to 64 bytes, and
fragmentation or old/new overlap during a replacement can exhaust bytes or
descriptors independently. File configurations must name each byte/lease pair
explicitly.

Pools bound the amount of work resident at each step. A scan can read a saved
table larger than its working buffer by processing and releasing batches.
Some current write paths retain per-row state until commit and can hit a
row-count ceiling. The [capacity roadmap](../PLAN.md#share-fixed-capacity-by-demand)
tracks planning and scheduling work to reuse those buffers across write batches.

### Shared memory pools

| Setting | What it holds | Notes |
|---|---|---|
| `row_overlay_slots` | Resident row metadata for ordinary tables in all databases | Saved rows stream from immutable object-store generations. Resident changes, uncheckpointed replay and needed history occupy the shared slots. A write can await checkpoint cleanup and resume at its row, subject to cancellation and `statement_timeout`. A path without resumable admission, such as COPY, still fails when it runs out. Uncommitted rows currently hold slots until the transaction ends. For example, a 10,000-row `INSERT` under 8,192 slots fails with `54000`. Development mode (`object_store = off`) retains all table rows in this pool |
| `txn_rows`, `max_value_indexes` (derived) | The pending key index: for each unique key, referenced key, unique index key (expressions evaluated; rows outside a partial index's predicate hold none) or exclusion constraint's `=` elements a check probes, the key hashes of every row's newest uncommitted image, so a check reads only the uncommitted rows that may hold its key | Holds (`max_connections` + `max_prepared_transactions` + `max_subscriptions`) × `txn_rows` entries (one per uncommitted row version per probed key; 655,360 at the defaults, 32 bytes each) and 2 × `max_value_indexes` keys. A key is indexed from the first check that probes it; its slot is reused for another key once no uncommitted row holds an entry for it. Exhaustion fails the write with `54000` (`pending key index is full` or `has no free key registration`) |
| `large_object_pages` | The internal large-object table | Separate from `row_overlay_slots` |
| `row_history_slots` | MVCC row history across all tables and large objects | `max_row_versions_per_row` is a separate per-row bound. An update owns its history slot before durability; on pressure, admission examines at most 64 row metadata positions, then waits for a checkpoint as `row_overlay_slots` does, or returns the named error. Locking mode reserves none |
| `row_work_bytes` / `row_work_leases` | Retained row-ID lists, DML buffers and saved procedural row state | Read captures reserve their known row count; write buffers grow geometrically within the pool, and a moving buffer keeps both ranges charged until copied. An update and a long report compete for the same budget |
| `execution_control_bytes` / `execution_control_leases` | Procedural positions, frames, source images, local declarations and value slots, named-output bindings, saved outputs, caught error directories and text | Ranges are sized to actual source text and maximum lexical, loop and handler nesting, and admitted before local initializers. Each PL/pgSQL variable takes a 32-byte value slot. Startup accounting includes lease and free-range records |
| `table_metadata_bytes` / `table_metadata_leases` | Actual-length columns, physical column numbers, constraints, pending edit mappings, index bindings, saved checked SQL inputs, TRUNCATE identities, prepared value-index keys | Starter: 64 MiB and 8,192 leases. Prepared index keys currently hold one range per indexed row until commit publishes them. A 10,000-row indexed transaction can exhaust these leases and receive `54000` at `COMMIT`, before durable publication |
| `statistics_bytes` / `statistics_leases` | Analyzed-column statistics images: each table's column records and the bytes of their most common values and histogram bounds (up to the statistics target each, values over 1,024 bytes excluded) | Starter: 1 MiB and 1,024 ranges. `ANALYZE orders(total)` merges that column with existing records and reserves the replacement before publishing |
| `index_statistics_slots` | Index activity counters | Starter: 4,096. Reserved at index creation; a table without indexes owns none |
| `definition_image_slots` | Retained execution-schema identities | A paused trigger pins its completion's existing image rather than reserving another |
| `result_spool_bytes` / `result_spool_leases` | Result rows queued behind clients that read slower than statements produce them | A connection holds at most one lease, growing geometrically and returned once its queue drains. Exhaustion fails only the lagging statement with `54000` after the rows already queued |
| `plan_build_bytes` / `plan_build_leases` | Build sides of retained plan nodes (hash join tables and batches, `Materialize` rows, sorts, groupings, hash aggregates) and the join-search pull nodes' records | Starter: 16 MiB and 64 leases; a hash join holds three leases and a sort two, from opening (a cursor's from `DECLARE`) until the stream or cursor ends. A build that does not fit runs its statement as it ran without streaming: the result spools, a cursor saves its rows |
| `memtable_bytes` | Resident row heap | At most 4,294,967,295 bytes per buffer, two buffers reserved; a cache limit, not total table size. Uncommitted rows are pinned resident until their transaction ends, so one transaction's own uncommitted rows must fit it: a statement that outgrows it fails with `54000` (committed rows spill to object storage) |

**Example:** a function with 128 declared locals and one named input stages
that one parameter, then releases the staging range. It does not reserve a
second 129-value array; larger text or record payloads live in statement or
row-work memory.

### Per-connection and per-transaction reservations

| Setting | Reservation |
|---|---|
| `prepared_bytes`, `max_prepared` | SQL `PREPARE` and protocol Parse use one namespace and one byte pool per session. The pool reserves `(max_prepared + max_portals + 2) * prepared_bytes` at startup, or 560 KiB at the defaults. Text, type OIDs, checked literals and in-progress input preparation draw on this space. Slot metadata is budgeted separately. Closing a name releases its bytes when its last portal closes. The pool compacts free gaps when needed and reports `54000` when live records and a new record exceed its capacity |
| `routine_input_slots` | Plan-control records per backend (starter: 128), also bounding watched plans. Values lease actual bytes from `table_metadata_bytes` |
| `max_ddl_per_transaction` | DDL event controls per transaction; actual-length records use `table_metadata_bytes` |
| `cursor_query_bytes` | Per-cursor query state, including the declared type IDs a `WITH HOLD` cursor keeps after commit |
| `cursor_bytes` | Per-cursor typed output rows, sharing their bytes and `floor(cursor_bytes / 6)` row positions with the saved input rows (with their `ORDER BY` values) a scrollable cursor evaluates again or an ordered cursor sorts |
| `conn_send_buffer_bytes` | Reserved twice per connection: the send buffer and the private output reserve that holds a result's closing messages. The largest single backend message must fit it |
| `result_stream_bytes`, `result_stream_slots` | `result_stream_slots` result streams per connection of `result_stream_bytes` each; both required (starter: 256 KiB, minimum 64 KiB, and 2 slots, at least 1); zero bytes disables streams. Admission estimates the resident rows and saved generations each reader currently needs. The opened reader checks its captured snapshot against the actual byte budget |
| Held notifications | 64 KiB per connection for notifications that arrive while a result is in progress; a listener further behind is closed rather than sent a truncated stream |

Tables store their actual columns, not a maximum-width array; dropped columns
keep their PostgreSQL column numbers. Committed schemas, pending edits and
retained readers share immutable images, and old and new metadata stay charged
until their last owner releases them. Catalog capacities are independent:
changing `max_tables` does not resize indexes, routines, views or extended
statistics. SERIAL and identity columns use the shared sequence catalog. No
controller resizes startup backing according to load; the
[adaptive resource design](adaptive-resources.md) describes future policies.

### Physical bounds

Capacity is the smallest applicable bound, not the size of the bucket:

| Boundary | Current bound and practical meaning |
|---|---|
| Encoded immutable block | At most 262,144 bytes including its 52-byte header; payload at most 262,092 bytes |
| Saved row overflow | An inline head plus at most 16 overflow blocks; assembled encoded row at most 4,455,030 bytes. Input, statement and result buffers can impose smaller bounds |
| External execution-run row | At most 262,072 encoded bytes without overflow chaining, before other statement-memory limits |
| One row-generation roster | At most 8,190 referenced physical blocks, excluding the roster itself; indexes, filters, descriptors and overflow consume entries too |
| Index navigation within a generation | At most 4,096 index leaves; leaf and root addressability do not override the smaller physical-block roster |
| Resident row heap | `memtable_bytes`, above |
| Table catalogs | `max_tables` at most 10,000 user table slots across the instance, plus the internal large-object relation; materialized-view backing tables consume slots |
| Global saved-block inventory | `checkpoint_live_blocks` must cover the distinct reachable block identities, including retained readers and backup data |
| Additional startup bounds | Manifest bytes, replayed commit batches, generations per table, merge/write entries, locks, transaction changes, connections and statement memory can fill first |

The 8,190-block roster gives a gross upper bound of about 2 GiB of framed
referenced block bytes for one generation if all blocks are full. It does not
promise a 2 GiB user table: metadata consumes entries, blocks can be short,
compression changes logical size, and a table can use several generations.

**Sizing example:** `checkpoint_live_blocks = 65536`, as in the development
configuration, corresponds to at most 16 GiB of full 256 KiB referenced block
bytes in that inventory. Small packed objects, metadata, indexes, historical
versions and backups reduce the useful row-data share. It is not a demonstrated
16 GiB database capacity or a provider limit, and a larger bucket alone does
not fix an exhausted inventory.

A single large transaction, or a large uncheckpointed journal tail replayed at
startup, can exhaust resident memory while the durable table is small.
PostgreSQL-specific width errors keep their own codes; the
[capacity inventory](postgresql-18-compatibility.md#capacity-boundaries) owns
exact SQL widths and per-workspace reservations. There is no qualified maximum
database size, bandwidth or transaction rate; the
[performance guide](performance.md#estimating-bandwidth-and-throughput) gives
explicit calculations and dated measurements.

### Measuring startup memory

[Performance](performance.md#measuring-shared-startup-capacity) describes the
64-sample matrix (1, 8, 32 and 128 tables at equal explicit capacities in both
transaction modes) and its resident-memory sources. Results count only when
collected on CI. The [benchmark index](../benchmarks/README.md) keeps the
historical debug-build baselines (empty-engine peak fell from about 735 MiB to
431 MiB with 32 table slots); they do not measure the current implementation
or a production minimum.

## Schema migrations and binary changes

Application schema migrations use supported SQL through a normal client.
Changes such as ADD COLUMN, CREATE INDEX and type rewrites have their ordinary
locks, memory requirements and validation costs. Transactional DDL and savepoints
do not make a migration nonblocking or make an arbitrarily large rewrite fit.
A migration tool must coordinate which client applies each version; pos3ql does
not supply a migration runner or migration-history table.

Changing the pos3ql binary is separate. Earlier pos3ql format compatibility is
not required and there is no automatic format migration. Read the
[format matrix](durable-format.md), retain a recoverable source and verify a
logical export/restore when formats differ. A same-prefix backup does not
convert its bytes to a new format. PostgreSQL physical backup/WAL tools cannot
read pos3ql objects.

## Source map

| Source | Responsibility |
|---|---|
| `src/server.rs`, `src/server/workers.rs`, `src/pg/` | Connections, wire protocol, readiness events, SQL workers, retained waits and response order |
| `src/sql/` | Parsing, type checks, execution, transaction coordination and PostgreSQL catalogs |
| `src/storage/` | Resident versions, locks, retained definitions, object lifetimes and fixed metadata pools |
| `src/wal/` | Journal record framing, checksums, staging and recovery codec |
| `src/checkpoint.rs` | Saved generations, merges, manifest publication, retention and cold recovery |
| `src/store/` | Block formats, compression, immutable indexes, ranged access and cache tiers |
| `src/object_store.rs`, `src/object_store/` | Provider-neutral outcomes, S3 HTTP/TLS, signing and conditional operations |
| `src/mem/`, `src/config.rs` | Startup sizing, fixed buffers/pools and allocation enforcement |

Unfinished work is tracked in [PLAN.md](../PLAN.md#milestones).
