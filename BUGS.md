# Blocked defects

The 2026-12-20 follow-up shares independent `WITH` stores across
sorted, grouped, joined and nested `LATERAL` readers. Cursor replays keep
the producer's previous rows and paged reads keep its position on cold
storage.

The 2026-12-20 follow-up retained nested `LATERAL` readers and eligible
expression subqueries under their saved outer binding. The binder preserves
names from closer query levels and keeps nested tables in the cursor's
read set before the first fetch.

The 2026-12-19 follow-up made single-table `LATERAL` index and bitmap scans
resume across cold reads and keep the candidates for each cursor position.
The join planner drops true `ON` conjuncts from inner and left or right
joins while keeping the nullable side of an outer join.
Scalar projections run on input rows discarded by `OFFSET`, including
projections that raise an error. Bounded scalar `LATERAL` readers also keep
their position over `VALUES` and queries without `FROM`.
The same reader keeps eligible independently sorted, grouped and joined
bodies and built-in function scans in progress across storage waits.
Cursor checkpoints restore their outer binding and child-row position.

The 2026-12-19 follow-up fixed cursor rereads through multi-batch hash joins
that rebuild with new outer bindings. The cursor saves the current probe,
match flags, and pending partitions. Restoring a position discards the
workspace from stale bindings, and the running join can keep reading while
the cursor recycles the saved slot.

The 2026-12-18 follow-up fixed cursor rereads through multi-batch hash joins
with fixed inputs and through stores rebuilt for new outer bindings. The
hash reader restores a batch from its saved input handles. A checkpoint of
a rebuilt store keeps the rows and order from its own binding.

The 2026-12-18 follow-up fixed cursor rereads through the cost planner's
nested loops, including parameterized scans and sequential `LATERAL`.
Single-batch hash joins and merge joins with reusable inputs can resume
probing or revisit an unmatched row from a saved position. `Memoize` saves
the unread rows of a cache hit and can continue a miss from its input.
Saved positions and restored bindings fit inside the cursor's existing reserve.
Nested `Materialize` inputs discard their saved rows when an ancestor
updates a binding they read.

The 2026-12-17 follow-up fixed cursor seeks inside retained nested-loop and
hash join levels. The saved position includes bound rows and outer join match
flags. Ordered index cursors reuse their candidate list on a seek and refill
one fetch window, so a long scan can move beyond the cursor's row buffer.
An unqualified scan using a chosen index now counts against that index.

The 2026-12-17 review fixed rereads from the start when a scrollable cursor
revisits rows in a retained scan. Saved positions cover filtered and bounded
reads, generated and shared query rows, and transitions between append
branches. A spilled scan keeps its merge position across later reads.

The 2026-12-16 review covered when a simple query opens a stream over a
cold join or a cold sort or grouping. Ordered table queries keep the chosen
index path in streams and cursors. The probe and the reader share the
folded join grouping checks. A path scan checks grants for referenced
columns even when its physical read decodes the whole row. Materializing a
`LATERAL` query keeps those grant checks with its full-row reads. FROM
subqueries are checked before the planner can remove their written references.
Joined readers use the same expression and key validation as other queries.
Remaining executor work is tracked in [PLAN.md](PLAN.md).
Host name resolution remains the only recorded blocked defect.

Fix reproducible defects, including incidental ones, in the PR that finds them.
Unfinished work belongs in [PLAN.md](PLAN.md). Add a row here only with a
reproducer, the observed behavior and the exact external blocker or reason it
cannot be repaired. [CONTRIBUTING.md](CONTRIBUTING.md) covers verification and
failure diagnosis.

| ID | Status | Found | Description | Reproducer | Blocker |
|----|--------|-------|-------------|------------|---------|
| B-351 | open | 2026-11-16 | A connection string naming its server by host name fails where libpq resolves the name: a subscription with `22023` (`subscription connection string requires a numeric host address`), a postgres_fdw server with `HV000` (`invalid foreign PostgreSQL endpoint: NonNumericHost`). | `CREATE SUBSCRIPTION s CONNECTION 'host=localhost port=5432 user=postgres dbname=postgres sslmode=disable' PUBLICATION p` | Intractable within the runtime rules (re-measured 2026-11-22). libpq resolves names with `getaddrinfo`, which allocates with libc `malloc`, outside the Rust allocator through which pos3ql budgets its one isolated component (rustls): no in-process thread can bound or account for it. Measured with `malloc_zone_statistics` on macOS 15.6.1 arm64, the first `getaddrinfo("localhost")` keeps 21,264 bytes of heap after `freeaddrinfo`, the first DNS lookup (`example.com`) 78,224 bytes, both caches whose size follows resolver state and responses. A resolver in a child process with a fixed address-space limit would isolate it on Linux (`RLIMIT_AS`), but macOS rejects lowering `RLIMIT_DATA` or `RLIMIT_AS` (`setrlimit` fails with `EINVAL`, and a 2 GiB allocation succeeds), so no fixed budget can be enforced on a supported native target. A fixed-memory resolver reading `/etc/hosts` and querying DNS itself would not resolve as libpq does (nsswitch modules and search domains on Linux, mDNSResponder on macOS). |
