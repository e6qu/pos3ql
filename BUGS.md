# Blocked defects

Fix reproducible defects, including incidental ones, in the PR that finds them.
Track unfinished release work in [PLAN.md](PLAN.md). The
[verification guide](CONTRIBUTING.md#verification) lists the worker and
recovery checks. Add a row here only with a reproducer, the observed behavior
and the exact external blocker or reason the defect cannot be repaired.
Prepared-statement tests cover the exact session byte limit, a retained
portal surviving compaction after Close or DEALLOCATE, reuse after its
last reference goes, and an active input image surviving a failed
replacement. The wire probes run under the allocation guard, including the
65,535-parameter SQL and protocol cases. The combined wire and SQL fixture
budgets for both live statements and checks that SQL PREPARE preserves the
named wire statement. The separate SQL test checks admission at its own pool
boundary.

COPY input tests use CSV with embedded newlines and binary rows split across
wire frames. A single frame can exceed the row buffer and span worker turns.
The tests check the accepted row count and one completion at CopyDone.
The retained result regression checks the rows and completion after a
worker turn without new client input.

The journal rejects an undersized prepared-transaction capture before
changing the journal or the prior capture. A test retries the same staged
transaction after this capacity error.

Object-store qualification races two independent clients on the same
create-only write and on two replacements from the same ETag. Each race
must admit one writer, and both clients must immediately read the winning
bytes and see the key in LIST. The other client checks visibility after
DELETE. The qualification covers the profile-v1 conditional writes and
completed objects. The [endpoint comparison](docs/object-storage.md#consistency-by-endpoint)
records which configurations still need qualification, including
distributed filer routing and read-before-completion APIs.
The restart probe writes a checkpoint and later commits, ends the writer,
restarts the persistent Floci service, and verifies recovery with an empty
pos3ql data directory.
The multipart probe checks ranges before completion, verifies that completion
with an unknown ETag fails, checks which bytes a previously uploaded ETag
selects, and verifies that abort leaves no readable data.
It checks that an open upload has no completed object, recovers the exact
bytes after discarding a completion receipt, and asserts that both object and
in-progress upload listings are empty after cleanup.
It verifies that a create-only multipart completion keeps the existing
object and that bounded cleanup finds two unacknowledged uploads for the
same key across listing pages.
Two completed candidates compete for one head generation. The probe
verifies that one wins, the stale retry fails, and removing the losing
candidate leaves the winning record and its data visible.
It uses curl's normal path handling with SigV4. The release archive checks
documentation links against its packaged files.

The dependency information schema fixture checks routine, view, constraint
and generated-column references. It checks that a domain condition can call
two overloads after a change to the search path and a routine rename and move.
`DROP FUNCTION` and `DROP OWNED` with `CASCADE` remove the check until rollback.
Each domain check has one ownership edge and one edge per referenced routine.
The recovery suite checks domain routine and enum bindings after schema and
routine renames in journal replay and checkpoint recovery.
The trigger information schema fixture checks trigger order, transition
tables, column grants, inherited roles, masked conditions and rollback of a
trigger drop. The catalog regression reads each of the 65 listed information
schema views.
The type information schema fixture checks composite attributes and their
original positions after a drop, array elements across tables, domains and
routine signatures, column-only grants, inherited type access and rollback.
The domains view applies type usage grants and reports the declared base type.
The domain usage view checks ownership of the base type.
The type privilege check finds built-in types in the type catalog, including
information schema domains that do not appear in routine signatures.
The foreign-data catalog fixture checks private helper access, column-level
option visibility, `PUBLIC` mapping options for server owners and their
members, and the catalog state before and after a rollback. The forced-spill
role fixture checks that a non-superuser with wrapper `USAGE` can create a
foreign server while catalog history captures its changes. The core smoke
test checks masking in `pg_user_mappings` and access denial to `pg_user_mapping`.
The forced-spill partition fixture checks that a cold read counts one
index scan per leaf even when the SELECT restarts. The storage regression
checks that restarting preserves earlier scans, other transactions' counts
and index statistics resets.
The driver harness reports a server startup or reference connection failure
before running the client suites. The Npgsql fixture checks connector reuse
and session reset, including reuse after prepared commands, binary COPY and
recovery from a statement error inside a transaction. Binary COPY framing
tests check that streams and spooled results put the file header in the same
message as the first row or, for an empty export, the trailer. Streaming
validates binary output types even when the query returns no rows.
Worker coverage includes identity resets at commit, role renames across
connections, and snapshot imports in implicit transaction blocks. The SQL
fixtures check diagnostics against behavior verified on PostgreSQL 18.7.
The conflict inference fixture checks that a stored expression key and
predicate still match after their routines are renamed. A same-named
routine selected on the search path must fail inference. The binding probe
also checks the number of routine calls during DO NOTHING and DO UPDATE.
The conflict target modifier fixture checks each index position separately
when a key repeats with different collations or comparison methods. It
also checks that naming a constraint requires SELECT on its key columns.
The same fixture checks that a statement can infer twelve indexes and report
every name in text and JSON. Rows routed to two leaves conflict only on the
last index of each leaf.
The rule catalog fixture checks how stored conflict targets print their
expressions, modifiers and predicates.
The conflict inference fixture checks diagnostic positions for missing
columns written as bare keys, parenthesized keys and function arguments.
Transaction fixtures also cover ordered options, local defaults, and the
restrictions on changing transaction options after a query or inside a
savepoint. Worker fixtures also cover resuming a blocked `COPY FROM STDIN`
row from the same input without loading earlier rows again.
The COPY definition-change fixture verifies that pending catalog changes
route rollback through an exclusive step. Partitioned COPY fixtures cover
lock waits on the routed leaf, inherited trigger execution once per row
and buffered index errors surfacing before the next unbuffered row.
COPY expression fixtures cover sequence replay across a row wait, defaults
consumed by a filtered row, CHECK failure with `ON_ERROR ignore`, and moving
to an exclusive step before stored, native and volatile calls.
COPY constraint fixtures cover waits at CopyDone, failures that roll back
the load, deferred checks across successive loads, and rechecking exclusion
and unique keys after a concurrent insert or delete finishes. A queued
check keeps its own read snapshot across a lock wait, even when earlier
checks of the same constraint run again.
COPY index fixtures cover expression and partial indexes on a routed leaf,
sequence replay while an index key waits, and the order of index and input
errors. Named-type fixtures cover input decoding in the presence of a
SQL assignment cast, skipped invalid domain values and rollback on a hard
exception from a domain CHECK.
COPY trigger fixtures cover inherited and statement callbacks, transition
rows, and retaining a finished callback while a later callback waits.
Static and dynamic INSERT sources in the later callback see a concurrent
commit made during the wait at read committed isolation and keep the
transaction's snapshot at repeatable read isolation.
The extended Execute fixture also verifies that a BEFORE statement trigger
that waits for an exclusive worker reuses sequence values already taken.
Foreign COPY fixtures check the local-to-remote worker handoff at a
partition change, a full window and CopyDone. A remote INSERT that already
ran cannot be reissued by a row retry. Temporary COPY fixtures cover
`ON COMMIT DELETE ROWS`. View COPY fixtures check statement and row trigger
order, defaults, filtering, trigger return values, column grants, rollback
and validation before copy-in. The binary differential sends the same data
to a view on both servers and checks the stored rows and command count.
It checks that creating, renaming or dropping a trigger, including through a
routine drop, waits for the COPY transaction's relation lock. The worker
test checks that COPY into a view resumes a blocked AFTER statement trigger
and preserves the rows and sequence calls already completed.

The conflict inference fixture checks that the target condition selects the
same partial indexes in EXPLAIN and in execution. A row outside those
indexes still inserts. The fixture checks numeric, date and text bounds,
constant lists, cross-type bounds, rejected predicates and errors before the
first row. EXPLAIN lists deferrable indexes in selection order, and a write
stops when it reaches the first deferrable index. Execution and EXPLAIN
both require SELECT on the columns the inference predicate reads. Finite
dates beyond the timestamp range compare in order.
Conversions and arithmetic that require an out-of-range timestamp give
`22008` before multiplying or adding microseconds.

Reactor fixtures cover an owned worker dispatch alongside new PostgreSQL
and HTTP connections, a concurrent commit, database-local notifications,
wire cancellation of shared and exclusive steps, termination and shutdown.
The login trigger fixture parks during shared startup and checks that
exclusive execution runs the trigger once before authentication succeeds.
Backend request admission covers literal and parameter arguments. A compound
query takes the exclusive gate before it can issue a request and then
encounter an expression that would make it run again.
Embedded execution stays within the client workspace range. Statistics
receipts and row metadata reserve entries for the reactor's workspace too.
The readiness queue fixture checks that a paused socket stays quiet when
its peer closes and reports the close when reading resumes.
Checkpoint maintenance fixtures budget spill reader scratch with the same
slot count their setup allocates.
An object-store journal batch keeps the first commit's collection deadline
when another worker appends to it. The performance smoke test checks PUT
amplification under synchronized commits.
A canceled retry removes its advisory and row wait records even when it
ends before attempting to take the lock again. Session locks and retained
advisory results keep their own lifetimes.
A lock release can arrive while a parked worker completion still holds
its response. The reactor checks the waiter again after that response
barrier, before waiting for another socket event.
Transaction cleanup releases locks before removing their backend identity.
The rollback fixture registers a second waiter after snapshot cleanup and
verifies that the final lock release removes its wait edge.
Lock retries follow the wait edge recorded for each backend. A regression
keeps a lock waiter parked across an unrelated commit. The registration
fixture covers a release before wait registration, and the row rewind
fixture covers a pending image removed while its writer keeps the row lock.
The COPY index fixture observes the lock wait while the observer commits
its reads, then verifies that COPY stays on shared workers. A retired
blocker and a change to the observed writer's pending image invalidate
registration. Releases by unrelated transactions leave it valid.
Concurrent index and partition detach waits register before snapshot or
transaction cleanup can retire their blocker.
Foreign catalog fixtures verify the blocker for conflicting creates,
renames and drops, including a drop with a pending dependent server.
Rewinding a savepoint wakes those waiters while the outer transaction continues.
The forced-spill partition fixture checks sequential scan and tuple counts
across cold-read retries. The attempted counts are restored before a
read-only SELECT starts the scan again.
The writer fixture checks the wait edge with `pg_blocking_pids` inside one
read committed observer transaction, avoiding a publication wakeup on
each sample. The socket read's hang detector covers progress after the
blocker resolves.
The forced-spill corpus checks the index rename notice from
`ALTER TABLE ADD CONSTRAINT USING INDEX`. Pending notices and their context
follow the connection that raised them even if a different worker sends the
commit response. Reusing the slot clears the old session's notices.
Startup registers the thread-local diagnostic destructors before the first
dispatch can trigger allocation by the Rust runtime.
The foreign connection cache fixture checks that a batched INSERT reaches
the remote server with every queued row and counts the rows it skips.
Replication keeps scanning after filtered transactions and does not wait
for an idle keepalive to reach the next committed change. The subscription
comparison records the first failure if cleanup stalls.
A parked commit can finish after another worker publishes its journal
range. The retry checks the durable position even without a new I/O event.
Login and prepared-transaction tests also exercise an I/O retry before
publication and verify that it cannot acknowledge the commit early.
The hosted subscription comparison captures both servers' stacks on failure.
Crash recovery applies sequence advances carried by COMMIT PREPARED and
ROLLBACK PREPARED. The worker reload shard found a durable row whose sequence
value was greater than the recovered counter. The recovery regression advances
the counter in another transaction and checks the next value after restart.
The same test advances a counter in another database during resolution. An
empty-cache startup used to fail if the resolver journaled that advance
under its own database.
The driver fixture waits for the server to remove a disconnected client's
temporary tables. The server fixture waits for the server's socket close
before querying another session, and covers both Terminate and bare EOF.
The Terminate path consumes the frame before closing. A loopback probe
observed a TCP reset when the reactor closed with that frame unread.
The hosted differential fixture uses three workers for the regression
schedule and the two-session MVCC comparison. Journal publication takes its
range and durable position together, so a concurrent append cannot be
acknowledged by an earlier sync.

| ID | Status | Found | Description | Reproducer | Blocker |
|----|--------|-------|-------------|------------|---------|
| B-351 | open | 2026-11-16 | A connection string naming its server by host name fails where libpq resolves the name: a subscription with `22023` (`subscription connection string requires a numeric host address`), a postgres_fdw server with `HV000` (`invalid foreign PostgreSQL endpoint: NonNumericHost`). | `CREATE SUBSCRIPTION s CONNECTION 'host=localhost port=5432 user=postgres dbname=postgres sslmode=disable' PUBLICATION p` | Intractable within the runtime rules (re-measured 2026-11-22). libpq resolves names with `getaddrinfo`, which allocates with libc `malloc`, outside the Rust allocator through which pos3ql budgets its one isolated component (rustls): no in-process thread can bound or account for it. Measured with `malloc_zone_statistics` on macOS 15.6.1 arm64, the first `getaddrinfo("localhost")` keeps 21,264 bytes of heap after `freeaddrinfo`, the first DNS lookup (`example.com`) 78,224 bytes, both caches whose size follows resolver state and responses. A resolver in a child process with a fixed address-space limit would isolate it on Linux (`RLIMIT_AS`), but macOS rejects lowering `RLIMIT_DATA` or `RLIMIT_AS` (`setrlimit` fails with `EINVAL`, and a 2 GiB allocation succeeds), so no fixed budget can be enforced on a supported native target. A fixed-memory resolver reading `/etc/hosts` and querying DNS itself would not resolve as libpq does (nsswitch modules and search domains on Linux, mDNSResponder on macOS). |
