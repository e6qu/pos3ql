# Finish pos3ql

[Overview](README.md) · [Architecture](docs/architecture.md) ·
[What works today](docs/implemented-baseline.md) ·
[Limits](docs/postgresql-18-compatibility.md) · [Contributing](CONTRIBUTING.md)

This plan lists only unfinished work. Current behavior belongs in the
[guides](docs/README.md); finished plans are in the
[history index](docs/history/README.md). An item is deleted when its PR
merges, and a milestone when its "done when" is demonstrated.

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
2. **Durability.** A confirmed commit survives loss of the server's disk:
   the empty-cache recovery tests pass in both transaction modes (`mvcc` and
   `locking`).
3. **No stalls.** No statement holds a SQL worker while it waits for object
   storage, except where durable commit order requires it. A test with a
   delayed object-store GET shows another client making progress.
4. **Several cores.** Read, write and mixed workloads scale with the number of
   SQL workers. The number is fixed at startup and changes by configuration
   reload without losing work. Every correctness gate passes with several
   workers and while the number changes.
5. **Fixed memory.** All memory, disk and concurrency limits are set before
   startup; no runtime heap growth occurs; running out gives a named error;
   shared pools follow demand.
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

SQL, transactions in `mvcc` and `locking` modes, PostgreSQL clients, indexes,
logical replication, backup and recovery from object storage work today and
are compared with PostgreSQL 18 in CI. Object-store requests overlap and
commits share uploads. SQL runs on a reloadable pool of CPU worker threads;
reads and DML writes, with their foreign-key checks and triggers, run side
by side, and their transactions commit under a short commit lock; DDL,
`COPY`, `SET`, savepoints and serializable writing commits run alone. Queries, cursors, routines,
triggers and writes pause during a storage wait and resume where they stopped;
joins planned as nested loops, hash joins and `Materialize` run as pull nodes
that do the same. Client commits pause while saving retained cursor inputs
and checking eligible deferred foreign keys. DDL, `COPY`, PL/pgSQL cursor reads,
other commit work, replication apply and a few write steps still block the worker
([execution model](docs/architecture.md#execution-model)).

The planner is a port of PostgreSQL 18's, and many tests compare its plans,
costs and `EXPLAIN` figures exactly. `EXPLAIN` now prints the plan pos3ql
runs, with its own figures, where it used to refuse a shape or figure it could
not reproduce; hash aggregates are sized by pos3ql's own accounting, and a
grouping whose hash order pos3ql does not replay returns its rows in key
order. Values without a PostgreSQL size are sized as pos3ql forms them, and
the differential harness compares results without an outer `ORDER BY` as
sets. `EXPLAIN` of every `MERGE` prints the join its executor runs, and
`EXPLAIN` accepts exactly the statements PostgreSQL's grammar explains. The
[public interface](#the-public-interface) above retires the rest of that
goal.

The December 2026 rehearsal compared the fixture, MinIO and SeaweedFS with
PostgreSQL on one GitHub runner. The project's core bet, that commits through
object storage give useful latency and cost in a deployment, still needs the
[separate-host baseline](#measure-a-first-deployment-baseline).

## Milestones

Each PR completes a related set of behavior and its tests.

| Order | Milestone | Status | Depends on |
|---|---|---|---|
| 1 | [Isolate readers and bound cleanup](#isolate-readers-and-bound-cleanup) | Done | — |
| 2 | [Match PostgreSQL at the public interface](#match-postgresql-at-the-public-interface) | In progress (the checklist tracks the remaining executor, message and catalog gaps) | — |
| 3 | [Run SQL on a reloadable pool of CPU workers](#run-sql-on-a-reloadable-pool-of-cpu-workers) | In progress (reads, DML, their foreign-key checks, triggers and commits run side by side; DDL, `COPY`, `SET` and savepoints one at a time) | 1, 2 |
| 4 | [Pause and resume the remaining paths](#pause-and-resume-the-remaining-paths) | In progress (pull executor) | — |
| 5 | [Implement refused features](#implement-refused-features) | In progress | 2 |
| 6 | [Share fixed capacity by demand](#share-fixed-capacity-by-demand) | Partly done | — |
| 7 | [Plan queries for object storage](#plan-queries-for-object-storage) | Not started | 2, deployment baseline |
| — | [Measure a first deployment baseline](#measure-a-first-deployment-baseline) | Deferred | — |
| — | [Qualify production deployment](#qualify-production-deployment) | Deferred | 1–7, deployment baseline |
| — | [Adapt batching and layout with feedback control](#adapt-batching-and-layout-with-feedback-control) | Designed; non-blocking | 6, deployment baseline |

Milestone 2 comes before the workers because it corrects the gates the
workers must pass and removes work that no longer counts. The workers no
longer wait for every path to pause: a statement that blocks holds only its
own worker, and shrinking the pool waits for it (see milestone 3). Pausing
still matters for the [no-stalls condition](#the-finish-line).

### Measure a first deployment baseline

**Goal:** a dated, reproducible measurement of commit latency, read latency
and object-storage cost per transaction against PostgreSQL 18, taken in
practice on separate machines. It tests the project's core bet and supplies
the figures [object-storage planning](#plan-queries-for-object-storage)
needs.

**Step 1, on one machine.** Everything here runs on a developer host or
runner with Docker; it readies the harness so step 2 is a rerun, not a
debugging session.

1. [x] `tools/run-performance.sh full` and
   `tools/run-performance-matrix.sh full` complete on the current revision
   with the fixture, MinIO and SeaweedFS. The [2026-12-12 runner rehearsal](https://github.com/e6qu/pos3ql/actions/runs/49031851791)
   completed the 1,000-row matrix at `78c8968f`, using both PostgreSQL
   controls. The rehearsal reserves 4 MiB for the manifest and matching
   object response so checkpoint setup can retain statistics. Replica setup
   installs the benchmark schema before creating its replication slot in a
   standalone statement, with fixed row and journal buffers sized for the
   initial copy transaction. Subscription apply reuses its statement arena
   for each COPY row and each replication message, releasing the previous
   row's routine replay records. Its transaction uses the worker's plan
   invalidation state when a local default or a trigger prepares a routine
   plan. A cast that exhausts the arena reports `54000`. The harness creates
   and checks the test bucket using signed S3 requests on MinIO and SeaweedFS.
2. [x] Count submitted object-store HTTP requests and body bytes by operation
   in `/metrics`. Report the workload interval per completed autocommit
   transaction on every backend. Compare fixture startup with independent
   fixture counters.
3. [x] Report typical (p50) and slow (p99) update-and-commit latency,
   warm and cold-start point-read and scan latency, and object requests
   and bytes per transaction. The two PostgreSQL 18 controls provide
   update-and-commit and warm read figures. See [performance](docs/performance.md).
4. [ ] Run the matrix three times on one host and retain the raw results and
   a dated report in [benchmarks](benchmarks/README.md). This is a same-host
   rehearsal: it checks repeatability, not deployment speed.

**Step 2, on two fixed hosts with separate object storage.** The only
external dependency is an independently operated S3-compatible service.

5. [ ] Record the two fixed hosts and their roles, the network path and the
   object storage service, without credentials.
6. [ ] Run the suite's `external` profile repeatedly against both controls.
7. [ ] Retain revisions, raw results, latency distributions, CPU and RSS,
   request counts, bytes and cost inputs (request and storage prices with
   their source and date) in [benchmarks](benchmarks/README.md).
8. [ ] Review the milestone order against the results.

**Done when:** the step 2 baseline is published and the milestone order has
been reviewed against it.

### Isolate readers and bound cleanup

**Goal:** a reader finishes with the rows and definitions it selected while
schema changes, commits and maintenance continue; cleanup never removes
anything a reader or backup still needs. This is a prerequisite for several
CPU workers.

**Done.** Catalog listings, statistics views and read counters follow the
selected object and snapshot; file cleanup and checkpoint output admit each
other at one typed boundary, an unfinished checkpoint owns its files until
publication resolves, and query external runs stay out of cleanup while
their statement, stream, portal or cursor lives; cold recovery refuses
damaged commit batches and a stale local journal before accepting writes,
and a lost commit reply resolves to all changes or none.

**Done when:** overlapping reads, schema edits, publication and maintenance
keep readers on their selected objects and values, new reads see whole
commits, and the rollback, savepoint, prepared-transaction, capacity and
empty-cache recovery tests pass.

### Match PostgreSQL at the public interface

**Goal:** every statement pos3ql runs gives PostgreSQL 18's results, errors and
effects at the [public interface](#the-public-interface); nothing there
differs without an error; nothing is refused only because pos3ql cannot
reproduce an internal figure; and no effort goes into the internal figures.
Fixture numbers refer to `tests/external/differential_exact/`.

**Narrow the checks to the public interface:**

- [x] Equal-key rows under `ORDER BY` compare as groups in every harness
  (`result_diff`, `result_order`): a key is an output position, a heading, or
  an expression written as a select-list item; other keys compare exactly.
  A `LIMIT`, `FETCH FIRST` or `OFFSET` without `ORDER BY` compares its row
  count and that each row is one the query returns without it; under
  `ORDER BY` the tie group it cuts compares by its keys and count.
  Order-dependent aggregates in fixtures carry their own `ORDER BY`.
- [x] `EXPLAIN` results compare only their format (`explain_format`):
  PostgreSQL 18's node names, field labels and indentation in text, and its
  node and field names in `JSON`, `XML` and `YAML`; option validation and
  errors compare as before. 23 fixtures that compared only figures through
  wrapper routines were deleted, and wrapper calls were removed from 12
  others.
- [x] `relpages` and `relallvisible` compare only as present or not
  (`relpages > 0`); `reltuples` compares the rows or entries counted. Catalog
  rows read without `ORDER BY` compare as sets; the OIDs fixtures compare are
  initdb's fixed ones or offsets within one server. (Done earlier: fixtures no
  longer compare `pg_column_size` of stored values.)

**Remove refusals that guard only an internal figure:**

- [x] `EXPLAIN`, `EXPLAIN ANALYZE`, `BUFFERS` and `VERBOSE` describe the plan
  pos3ql runs, with its own figures: windows, subplans, partition and
  inheritance members, foreign members and joins over foreign scans,
  `ON CONFLICT`, `LATERAL` while `enable_memoize` is on, self-joins and joins
  outside the join search, writes with subqueries or joined through an index,
  uninlined SQL functions, parallel-scan candidates, rule actions inserting
  several rows, hash aggregates and sorts without a PostgreSQL memory figure,
  bounded sorts, merge joins that spill, and pruning by a subquery value.
  `VERBOSE` omits an `Output:` line the deparser cannot print. The second `EXPLAIN` path
  describes the executor's own plan where the ported planner reports a shape
  outside its model (`Planned::Outside`: index paths it does not cost, more
  than 32 indexes or conditions, join clauses other than comparisons, trees of
  more than 256 members) and for joins and writes the join search does not
  plan; both paths print the plan that runs.
- [x] `EXPLAIN` of every `MERGE` prints the join its general executor runs:
  into a view (its base table, filtered by the views) or through `INSTEAD OF`
  triggers, `ONLY` a partitioned table or a pruning that keeps no member, a
  target with row security, a source read by its own query (subquery,
  function, `WITH` query, join, view, row security, inheritance), `ON`
  conditions with subqueries, a filtered `VALUES` source, and nested loops
  without statistics. A foreign member raises PostgreSQL's `cannot execute
  MERGE on relation` error. `MERGE`'s subplans are numbered and attached as
  PostgreSQL's (`RETURNING`, `ON`, then each action's values and condition,
  `ON` again for `WHEN NOT MATCHED BY SOURCE`).
- [x] Join keys and conditions print through the deparser; one it has no text
  for is an internal error. The join search does not hash a key type the
  executor cannot hash, so hash joins, `Memoize` and hashed unique-ification
  never meet one.
- [x] `EXPLAIN` accepts PostgreSQL 18's `ExplainableStmt` set (`SELECT`,
  `VALUES`, `TABLE`, `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `DECLARE`,
  `EXECUTE`, `CREATE TABLE AS`, `SELECT INTO`, `CREATE MATERIALIZED VIEW`,
  `REFRESH MATERIALIZED VIEW`) and raises PostgreSQL's syntax error at the
  token where any other statement leaves the grammar.
- [x] A semi or anti join whose condition is an `OR` runs with pos3ql's own
  estimate instead of failing the query (`join search: ... is not
  supported`).
- [x] `CREATE TABLE ... AS EXECUTE name [(arguments)]` runs a prepared
  `SELECT`, `VALUES` or set query into a new table, with PostgreSQL's order
  of checks (relation, then statement, arguments, then "prepared statement is
  not a SELECT"), `IF NOT EXISTS`, column name lists, `WITH NO DATA`
  (`SELECT 0`) and plan-cache counts; `EXPLAIN [ANALYZE]` prints the prepared
  statement's plan. `EXPLAIN ANALYZE` of one whose prepared statement is an
  `INSERT`, `UPDATE`, `DELETE` or `MERGE` runs the write (and the queries its
  rules add) and fills the table from its `RETURNING` rows; without
  `RETURNING` the write runs and no table is created, and `WITH NO DATA` runs
  nothing. PL/pgSQL dynamic `EXECUTE` runs the form; its `USING` values are
  not the parameters of the prepared statement's arguments.
- [x] `CREATE TABLE AS` and `CREATE TABLE ... AS EXECUTE` of a query with
  data-modifying `WITH` queries run them, read or not; a materialized view
  with one fails with PostgreSQL's `0A000`.
- [x] A `$n` in a query analysed without parameters raises PostgreSQL's
  `42P02` "there is no parameter $n" at the `$`: `CREATE VIEW`, and `CREATE
  TABLE AS` or `CREATE MATERIALIZED VIEW` given no values. A materialized view
  given `USING` values fails with "materialized views may not be defined
  using bound parameters"; any other PL/pgSQL dynamic utility command takes
  `USING` values (`CREATE TABLE AS` reads them).
- [x] PL/pgSQL `ROW_COUNT` after `CREATE TABLE AS` or `CREATE MATERIALIZED
  VIEW`, static or dynamic, is the rows it stored (0 for `WITH NO DATA` and
  `REFRESH MATERIALIZED VIEW`).
- [x] A static `CREATE TABLE AS` in a PL/pgSQL or SQL routine reads the
  routine's parameters (`$1` included) and variables, as PostgreSQL binds them
  as parameters; a materialized view reading one fails with "materialized
  views may not be defined using bound parameters".
- [x] `CREATE TABLE AS` with fewer column names than the query renames the
  first columns; too many raise PostgreSQL's "too many column names were
  specified".
- [x] A target-list column takes a keyword as its label without `AS`
  exactly when PostgreSQL's `BareColLabel` does: `SELECT 1 asc` labels the
  column `asc`, while `SELECT 1 day` is a syntax error and `CREATE TABLE t AS
  SELECT 1 WITH NO DATA` reads `WITH NO DATA` instead of a column `with`.
- [x] An error about a scalar subquery (`UPDATE t SET a = (SELECT '1')`,
  `INSERT ... VALUES ((SELECT '1'))`) reports PostgreSQL's position, its
  opening parenthesis, also when a rewrite copied the subquery's query.
- [x] No query fails because the join search's model lacks a shape (an
  outside scan, an outer join order, a self-join removal it cannot apply, a
  parenthesized or full `USING` join it does not read): the executor runs
  its own join, which `EXPLAIN` prints. An analyzed join of columns with more
  than 10000 most common values cannot occur (the statistics target's
  limit) and is an internal error.
- [x] An uncorrelated subquery in a write's join runs once: `MERGE`'s `ON`,
  conditions and action values, and `UPDATE`/`DELETE ... FROM` conditions
  keep one result per statement, and `EXPLAIN ANALYZE` counts it in the
  subplan `EXPLAIN` prints (a rebound copy of a subquery counts as the
  original). Subqueries in a `SELECT`'s join conditions are numbered before
  its `WHERE`'s, as `preprocess_qual_conditions` numbers them.
- [x] An `UPDATE ... FROM` or `DELETE ... USING` whose condition reads one
  relation and uncorrelated subqueries runs the planned join `EXPLAIN`
  prints, its scan filtered by that condition, and `EXPLAIN ANALYZE` counts
  every node; a correlated subquery still runs the per-target-row scan, whose
  join `EXPLAIN ANALYZE` prints without counts.
- [x] `EXPLAIN ANALYZE` of a write rules rewrite into several queries counts
  its `RETURNING` rows at the query returning them (the original for a `DO
  ALSO` rule, the rule's action for `DO INSTEAD`), not as zero.
- [x] `EXPLAIN ANALYZE` of a write inside a routine body (for example a
  PL/pgSQL `FOR line IN EXECUTE 'EXPLAIN (ANALYZE) INSERT ...'` loop), and a
  SQL function's data-modifying `WITH`, run as nested statements: their
  reads never wait on object storage, and a lock wait undoes the write for
  the enclosing statement or body to run again. They no longer keep their
  progress in the transaction as a top-level write does, which made the
  next call fail with `pending routine call storage is inactive` once a
  read missed the cache (fixture 939 in the forced-spill differential).
- [x] A join's scan tests the error-safe conjuncts of its relation that read
  InitPlans or hashed SubPlans, from `WHERE` and from an inner join's `ON`,
  where `EXPLAIN` prints them, so `EXPLAIN ANALYZE` counts the rows they
  remove at that scan as PostgreSQL does.
- [x] Hash aggregates over more than seven grouping columns, with transition
  states outside the memory model (`json_agg`, `range_agg`, ordered-set,
  `array_agg` of arrays, `min`/`max` of arrays, records and bit strings), or
  after a session ran one under `work_mem` below 1MB, are sized by pos3ql's
  own accounting against `work_mem`. A grouping or `DISTINCT` whose hash order
  pos3ql does not replay returns its rows in key order. Hash joins, `Memoize`
  and hashed unique-ification hash enum, array, range, record and `jsonb`
  keys with their types' hash functions.
- [x] `EXPLAIN (ANALYZE, BUFFERS)` of a write that compresses a value works,
  counting the row as pos3ql forms it.
- [x] A subquery in `RETURNING` reads the old and new row images, through a
  rule-rewritten view write too (fixture 1036). A subquery's `t.*` naming an
  enclosing query's FROM item expands to that item's columns as outer
  references, in every statement that holds a query, so
  `SELECT (SELECT t.*) FROM t` over a two-column `t` gives `42601` (1044).
  An enum label in a SQL-standard routine body or a parameter default is
  stored bound to its member, so renaming the value, the type or its schema
  keeps calls working and `pg_get_functiondef` shows the new label;
  `pg_depend` lists a routine's default and body dependencies apart (1037).
  Every heap storage parameter, `toast.` ones included, is checked as
  PostgreSQL 18 checks it and listed in `reloptions` as written and in the
  order written (`fillfactor='070'`), surviving journal replay and
  checkpoints; view options keep their order (1038, 1039).
- [x] The btree entry size limit (2,704 bytes, `54000`) is pos3ql's own: a
  value of a type whose stored bytes pos3ql does not form as PostgreSQL does
  (a long array or `jsonb`) counts at full size instead of failing with
  `0A000`.
- [x] Unique index builds of any size or `maintenance_work_mem` report the
  first duplicate pos3ql's sort compares (`0A000` before).
- [x] Error details that name a row always appear: `Index row references
  tuple (b,o)` counts rows in a sequential scan's order from `(0,1)`, 65,535
  to a block; exclusion builds name the first conflicting pair in that
  order.
- [x] The code that existed only to reproduce internal figures is gone: the
  `nbtsort` btree build model (a btree's pages are now pos3ql's estimate
  from its entries' sizes and fillfactor), heap placement of new rows and
  free-space-map order, the `BUFFERS` page models of scans and writes
  (`Buffers:` counts pos3ql's block cache hits and reads; `Heap Blocks` and
  `Heap Fetches` count rows pos3ql fetched), the index page counts that
  `VACUUM` kept, and PostgreSQL's run and tape merge order for ties in
  sorts past `work_mem` (the three fixtures that compared only that order are
  deleted). Statistics, the join search and the planner's
  estimates stay.
- [x] The [query planning guide](docs/query-planning.md) describes pos3ql's
  own plans, figures and sizes: page estimates, block counts and which
  figures follow a model of PostgreSQL's allocations.

**Fix results that differ without an error:**

- [x] Postponed select lists (`make_sort_input_target`): volatile output, and
  under a `LIMIT` output costing more than 10 operators, runs after the sort,
  `DISTINCT ON` and the limit, in memory and over external runs; a
  correlated subquery that scans a table counts as costly, one with no `FROM`
  costs its expression. An output item that is a sort key keeps its sorted
  value (1074).
- [x] The rest of `make_sort_input_target`: a set-returning select list
  expands in a `ProjectSet` above the sort and `DISTINCT ON` unless a sort
  key returns a set, so `LIMIT` (and `WITH TIES`) stops the expansion, in
  memory and over external runs; each row's last call, which finds every set
  done, still evaluates the other outputs, as `ExecProjectSRF` does, also
  without a sort. A window query forms each output row as it is read, and a
  sort above the windows postpones volatile and costly output past it.
  `EXPLAIN` places the `ProjectSet` or `Result` above the sort and
  `DISTINCT ON`, `ProjectSet` counts only the rows it returns, and `VERBOSE`
  prints which node computes each output (1075).
- [x] `WITH` queries: a query PostgreSQL runs once computes only the rows its
  readers read, as a `CTE Scan` pulls rows into the shared tuplestore: a
  `LIMIT`, `EXISTS` or scalar reader stops it, so later rows call no
  function, take no sequence value and raise no error, and readers of one
  run share its rows. A recursive query runs an iteration at a time, only as
  far as a `LIMIT`, join, `IN` or scalar reader reads it (1143). A reader
  past an earlier stop is the next item.
- [x] A `WITH` query that reads an enclosing level reads the level
  PostgreSQL's analysis bound each name to, even from a reader nested below
  query levels with a column of the same name: `SELECT a, (WITH w AS (SELECT
  a AS x) SELECT (SELECT x FROM w) FROM u2) FROM t` returns `t.a`, not
  `u2.a`, materialized, inlined or recursive, qualified or as a whole row,
  in a select list, `WHERE`, `HAVING`, `ORDER BY`, `ON`, `LATERAL`, a
  function argument, `UPDATE` or `DELETE`, with the type of the column it
  reads, and alongside a PL/pgSQL routine's variables (a query with a
  column list, `WITH w(z) AS (SELECT t.a + k)`, no longer fails with
  `column "k" does not exist`). Each reader resolves those names past the levels in between, and
  a subquery reading such a query, or a derived table reading a name its
  siblings also have, counts as correlated; the query's names never make
  an aggregate around a nested reader belong to the level they read
  (`sum((SELECT x FROM w))` stays the subquery's). A materialized or
  recursive `WITH` query's scalar subquery output keeps the subquery's type
  (`(SELECT 1)` is an integer, not text), and an ambiguous `ORDER BY` or
  `GROUP BY` name reports its position (1129).
- [x] A correlated `WITH` query PostgreSQL does not inline (`MATERIALIZED`,
  volatile, or recursive) runs once per run of the subquery holding it,
  shared by all its readers there, and again for the next run: `SELECT
  (WITH w AS MATERIALIZED (SELECT a + random() AS x) SELECT (SELECT x FROM
  w) = (SELECT x FROM w)) FROM t` returns true, and `nextval` calls and
  notices count once per outer row, for readers in the select list,
  `WHERE`, joins, `LATERAL` items, set operations and nested subqueries, in
  scalar, `EXISTS`, `IN`, `ARRAY` and `LATERAL` holders, and in routine
  bodies. A reader finds the run by the holding query level's identity in
  a fixed per-thread stack of subquery runs. A routine called in a nested
  subquery of a view, SQL function or PL/pgSQL statement now resolves its
  argument types against the levels around the subquery (`SELECT (SELECT
  note(a)) FROM t` failed with `column "a" does not exist`) (1134).
- [x] A non-recursive `WITH` query PostgreSQL runs once, read past the rows
  an earlier read of it stopped at (`WITH w AS MATERIALIZED (SELECT note(g)
  AS x FROM generate_series(1, 3) g) SELECT (SELECT x FROM w LIMIT 1) +
  (SELECT sum(x) FROM w)`), continues its one run: each row's calls,
  notices, `nextval` values and errors happen once, when the first reader
  reaches it. The query's shared store holds a producer that pauses between
  rows: a retained reader in statement mode per `UNION ALL` query, each in a
  block of the statement arena's persistent tail, read in
  turn as an `Append` reads them. The producer holds leases and read
  positions, so the arena drops it as a finalizer when it resets, and the
  run closes it at its end or error. A top-level set operation other than
  `UNION ALL`, an aggregate without `GROUP BY`, and a query without `FROM`
  run whole at the first read, as PostgreSQL's plan computes them; a sort
  reads its input whole at the first read and runs its postponed output as
  each row is first read (1149). A producer whose readers' read positions
  do not fit the arena is not opened (1144). A query reading another
  `WITH` query (`v AS (SELECT x * 10 AS y FROM w)`) pulls that query's rows
  through its store as a retained source, so both run once and their calls
  interleave as PostgreSQL's CTE scans interleave them (1146). Everything
  the producer keeps, its column types included, is in the persistent tail,
  so a correlated reader whose outer scan waits on storage continues it
  (forced-spill 1144 failed with `cannot cast type integer to boolean[]`).
  The statement arena limits the number of readers. A branch starts its
  function scan after evaluating its bounds and reaching its first input.
  Readers of saved single-table rows share a workspace for assembling
  rows split across object blocks. An ordinary producer keeps that workspace
  in the statement arena so its readers can still lease sort memory (1149).
  Under `EXPLAIN ANALYZE`, the shared
  producer counts its work across the consumer's routine calls, including a
  `VALUES` producer with a calling bound (1159). A materialized `WITH`
  query can join another shared query through a retained nested loop or
  hash join. The hash join can pause on either input and builds before
  probing when it preserves unmatched build rows. An empty build leaves
  unread probe rows unstarted when the join needs no unmatched probe rows
  (1162). Analysis measures stored rows even when only retained readers
  reach them (1161). Plain `EXPLAIN` on a simple function scan or query
  without `FROM` plans wide values and long names without formatting its
  `VERBOSE` output list and still prints expressions used as sort keys.
  Grouping during normal execution estimates row width for long projection
  names without formatting a plan output list (1161). A sorted `GroupAggregate`
  over one unordered input sorts its input at the first read and computes
  each group's transitions and `HAVING` as readers request it. An error in
  a later group's aggregate argument stays unrun if all readers stop first
  (1160). A hash aggregate followed by a final sort can still run whole
  before its first row (1144).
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
  Each needs a retained reader of that shape: a deferred store as a retained
  source, groupings that hold their input across pauses (step 3 of "Pause
  and resume the remaining paths"), and the enclosing row and routine
  variables as reader parameters. A sorted query is pulled: its sort reads
  the whole input at the first read and its output after the sort runs as
  each row is first read, with or without object storage (1149). A `GROUP
  BY` or plain `DISTINCT` over one table that PostgreSQL hashes runs whole
  at the first read, as `HashAggregate` reads its whole input, filter and
  aggregate arguments included, before its first group; so does a plain
  `DISTINCT` whose keys call a volatile function, which PostgreSQL hashes
  or sorts (1150).
- [x] A correlated `EXISTS` subplan comparing the enclosing row's values for
  equality (`SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1) FROM t`)
  runs as PostgreSQL's hashed `ANY` subplan (`convert_EXISTS_to_ANY`) when
  that costs less, reading its whole input at its first evaluation, in
  execution and `EXPLAIN` (`1147`). `EXISTS` subqueries also honour a
  constant `OFFSET`, stop at `LIMIT 0`, and run aggregates whole; a stored
  table's scan in a correlated subplan is gated by a `One-Time Filter` of
  the conjuncts that read only the enclosing row; and `1 IN (SELECT
  1::numeric)` no longer fails with `operator does not exist: integer =
  text`.
- [x] A conjunct of a query level over one `FROM` item that reads only the
  enclosing query's values (`EXISTS (SELECT 1 FROM w WHERE x = a AND b =
  10)`) gates the scan of a `WITH` query, function or subquery as it gated
  a stored table's, with a `Result` and `One-Time Filter` that `EXPLAIN`
  shows and the scan's cost and estimate leave out, so the per-row and
  hashed `EXISTS` plans are chosen as PostgreSQL chooses them. Execution
  checks the gate once before the item runs, so a failing gate neither
  reads a table nor computes a `WITH` query, function or subquery (also at
  the top level: `SELECT count(*) FROM f() WHERE false` does not call `f`)
  (`1147`).
- [x] A subquery over a `UNION ALL` or `VALUES` list without `ORDER BY`
  reads its branches in turn and stops where PostgreSQL's `Append` or
  `Values Scan` stops: `EXISTS` at the first row, a scalar subquery at its
  second, `LIMIT` once its rows came out, so a later branch's notices,
  sequence values and errors do not happen. A correlated `IN`, `ANY` or
  `ALL` subquery compares each row before reading the next and stops at
  the first deciding row, as the per-row subplan does, and a scalar
  subquery over a scan or grouping stops at its second row. `EXISTS` over a
  multi-column set operation no longer fails, and `(VALUES ...)` and
  `(TABLE t)` parse as subqueries in expressions (`1147`).
- [x] A non-hashed `ANY` or `ALL` comparison over a `VALUES` list or
  an eligible scan of a resident table reads only as far as each comparison
  needs, resuming after the stored prefix. With `enable_material` off it
  rescans the input. A direct function scan reruns its projection per
  comparison and stops when the result is known. An empty scan returns
  the quantifier's result without evaluating the operand (`1155`).
- [x] Scanned comparisons over local tables, including tables backed by
  object storage, and unordered `UNION ALL` queries of eligible `SELECT`
  branches share the rows already read. They resume the reader only
  when a comparison needs another row. An input backed by object storage
  keeps a bounded buffer of projected rows and stores completed runs with the
  statement, so a suspended portal can reuse them. Rows spanning several
  object blocks can still be read and compared. A branch's `OFFSET` still
  runs the projection of each skipped row, and its bounds are evaluated
  when the comparison reaches the branch. With `enable_material` off,
  each comparison rescans and stops once it has an answer (`1156`).
- [x] Ordered comparisons over an eligible local table sort the input
  before the first comparison. Output that PostgreSQL places above the
  sort runs on demand, and a projected sort key is evaluated once per
  input row. This applies to `DISTINCT ON`, `LIMIT` and `OFFSET`, including
  when the sort spills to object storage. With `enable_material` off, the
  comparison rewinds the sort and runs its postponed output again. Ordering
  resolves output aliases locally, and a bound that reads an outer column
  keeps the comparison correlated (`1157`).
- [x] Joined `ANY` and `ALL` subplans that the retained join planner can
  read share a prefix across comparisons, including joins with saved table
  generations, ordered joins, and branches of `UNION ALL`. Their bounds
  start when a comparison reaches the branch, including an ordered branch's
  `OFFSET`. `EXPLAIN ANALYZE` uses the same readers for these subplans and for
  single-table and append inputs. It reports the rows requested from each
  input, the rows a projection computed before `OFFSET`, and the method and
  space of a sort, including when its projection runs after it (`1158`).
- [x] An unordered `VALUES` list in a materialized `WITH` query runs
  only as far as its readers ask. A later reader shares the rows already
  read and continues the list, so its remaining calls and errors occur
  when it reaches them. The list's own `LIMIT` and `OFFSET` are evaluated
  once per run, and `EXPLAIN ANALYZE` reports the scan that ran (`1154`).
- [x] A plain scan over a sole FROM subquery that calls routines reads it
  on demand. A scalar subquery and a top-level SELECT both stop at their
  `LIMIT`, including a derived `UNION ALL` or `VALUES` list. Skipped
  rows and predicates still run before the first returned row (`1155`).
  A source with a row-locking pass completes it before emitting results.
- [ ] Other FROM shapes that need a retained reader, including joins that
  rescan a derived source, can still read the source whole before the
  consumer reaches its rows.
- [x] A one-time filter uses the volatility of the selected function and
  its omitted arguments, including defaults that call other functions with
  defaults. A stable filter runs once before the scan, including in a
  correlated subquery and with named arguments. A volatile omitted default
  runs per row. `EXPLAIN` prints the planned arguments in the one-time or
  per-row filter, including named and defaulted inputs. `LIMIT 0` starts
  neither the one-time filter nor its scan. `DROP SEQUENCE` reports
  dependencies from routine defaults, and `CASCADE` drops the routines that
  depend on the sequence directly or through another default (1153).
- [x] A recursive `WITH` query, or one with a column list, inside a
  subquery is described with the columns of the query levels around it,
  at any depth, in `LATERAL` items, `EXISTS`, `IN` and `ARRAY` holders, and
  in `EXPLAIN` run directly, through PL/pgSQL's `EXECUTE` or for a prepared
  statement. `EXPLAIN SELECT a, (WITH RECURSIVE w(x) AS (SELECT a UNION ALL
  SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w) FROM t` failed with
  `column "a" does not exist`, and so did running `SELECT a, (SELECT (WITH
  RECURSIVE w(x) AS (SELECT a + b UNION ALL ...) SELECT count(*) FROM w)
  FROM u2 LIMIT 1) FROM t`, whose middle subquery was taken for
  uncorrelated because the correlation check skipped nested `WITH` queries.
  The check now reads each nested `WITH` query, and a FROM item that reads
  the levels around it, with those levels' columns, so a subquery reading
  only its own levels stays an InitPlan (1135).
- [x] `EXPLAIN` names repeated relations once over the statement's range
  table, as `set_rtable_names` does: the statement's own first, then each
  subplan's by number, so a recursive `WITH` query in a subquery prints
  `WorkTable Scan on w` and `CTE Scan on w w_1`. `VERBOSE` prints a `WITH`
  query's outputs in a subquery as expressions (`Output: (t.a + 1)`, a
  constant folded to `2`), a removed subquery's outputs in parentheses
  (`(count(*))`, `(5)`), the enclosing query's columns qualified, and
  `sum(x)` over a subquery or `WITH` query. A `LATERAL` item's conditions
  now print, on its scan when they read only it and the relations it reads,
  pushed into it, or on its join, with `Inner Unique` over a one-row
  aggregate; before, `EXPLAIN` dropped them. A correlated subquery over a
  join, subquery, function or `WITH` query prints its subplan and filter
  instead of being left out, and `EXPLAIN SELECT (WITH w ... SELECT sum(x)
  FROM w)` no longer fails with `relation "w" does not exist` (1136).
- [x] `EXPLAIN` of a subquery's own `WITH` list: a view is read through its
  query as PostgreSQL's rewriter replaces it, and every `WITH` list stays
  where it was written, in the statement, its subqueries, set operation
  branches and writes, and the views' own queries. Before, once any view
  existed, `EXPLAIN` inlined a nested `MATERIALIZED` query (`Subquery Scan`
  instead of `CTE Scan` and its `CTE` InitPlan) and planned a nested
  recursive query as its non-recursive term alone; a statement with its own
  `WITH` list, or a set operation, did so even without a view. A `WITH`
  query sees only the queries of its list written before it, so
  `WITH x AS (SELECT * FROM w), w AS (...)` reads the enclosing query's `w`
  instead of failing with `relation "w" does not exist`. `EXPLAIN INSERT ...
  SELECT` over a query with its own `WITH` list no longer fails that way. A
  `Subquery Scan` whose select list names its columns in order is removed
  (`trivial_subqueryscan`), a removed scan keeps the `Materialize` above it,
  a subquery reading no enclosing name no longer keeps a `WITH` subquery from
  being merged, and a set operation names its branches' relations before
  their subplans' (1140).
- [x] Derived tables drop unread outputs (`remove_unused_subquery_outputs`),
  so `SELECT * FROM t WHERE EXISTS (SELECT 1 FROM (SELECT 10 / t.x) s)` no
  longer fails on a zero `x`. A routine body's column names stay read, and
  `GROUP BY ()` and empty grouping sets group a derived table's rows as
  PostgreSQL does (1071).
- [x] A cursor ordered by an expression saves each row's sort key with the
  row, so a scrollable cursor runs its volatile output again whenever FETCH
  revisits a row and only for the rows it returns, as PostgreSQL's plan above
  the sort does (1074).
- [x] A cursor ordered by a volatile expression (`ORDER BY random()`) sorts
  its rows at the first FETCH, evaluating the key once per input row, and
  runs volatile output only for the rows FETCH returns, again on revisit
  (1076).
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
- [x] A `WITH` query a write reads more than once and that calls a user
  routine, itself or through a `WITH` query it reads, runs once, each row
  computed when a reader first pulls it: `WITH c AS (SELECT f() AS n FROM
  s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c`, with
  `f` counting `t`'s rows, inserts 0, 1, 2 and 3 (pos3ql inserted 0, 0, 0
  and 3). The driven insert (`driven_insert.rs`) reads such a query from
  the statement arena's store as a retained source, so its first reader
  writes each row before pulling the next and a later reader (an
  aggregate, a filter, a grouping, a sort) reads the rows already computed;
  a data-modifying `WITH` query's `INSERT` reads the queries before it the
  same way. `UPDATE ... FROM` and `DELETE ... USING` run a `WITH` query
  they join whole before changing a row, as PostgreSQL's hash or merge join
  does (each call ran once per changed row, seeing the sums already
  changed). Row triggers, `RETURNING`, `ON CONFLICT`, parameters,
  `nextval`, errors and savepoints match (1145). Along the way: a
  non-volatile SQL function's statements read under the calling
  statement's snapshot, as PostgreSQL runs a read-only function under its
  caller's active snapshot (each read the latest rows, so a `STABLE`
  function saw rows its calling statement had just written); a statement
  with a `WITH` list that rules rewrite into more than one query fails with
  PostgreSQL's `WITH cannot be used in a query that is rewritten by rules
  into multiple queries` (pos3ql ran the `WITH` queries for each); and a
  routine is named by PostgreSQL's `func_name`, so `CREATE FUNCTION
  out(int)` and `DROP FUNCTION out(int)` are syntax errors while `CALL
  left()`, `CREATE FUNCTION public.select(int)` and `DROP FUNCTION out` are
  not (1148).
- [x] A data-modifying `WITH` query and the main statement of a driven
  `INSERT` that both read `c` share one run of it, as PostgreSQL's CTE
  Scans share one tuplestore (`WITH c AS (SELECT k, cnt() AS n FROM s), w
  AS (INSERT INTO t SELECT k, n FROM c RETURNING n) INSERT INTO log SELECT
  n FROM w UNION ALL SELECT sum(n) FROM c` summed 9 where PostgreSQL sums
  3, as each expansion of the `WITH` list built its own store; a `nextval`
  query numbered its rows twice). The ordinary queries before the first
  data-modifying one that a data-modifying query reads, directly or through
  another query, are materialized once in the statement arena's persistent
  tail and kept with the statement's invocation log, so every attempt and
  every step of the data-modifying queries reads the same store; the store
  is created there first, so a read through any other memory fails instead
  of keeping a second one. A query appended to a driven write reads a
  data-modifying query row by row, so the main statement that reads `c`
  first computes its rows before the write's (pos3ql ran the write whole
  first), and a `FROM` subquery that is not pulled up (`SELECT n FROM
  (SELECT n FROM c LIMIT 2) x`) is read in place, so the rows after its
  `LIMIT` stay unrun (1151).
- [x] A driven `INSERT` can pull a shared `WITH` query on either side of a
  retained nested loop. The first read evaluates each row's calls after
  earlier inserts, and a rescan reads the same row from the shared store.
  A data-modifying query's `RETURNING` rows likewise advance as the joined
  write requests them (1160).
- [x] A retained hash join can read ordinary or data-modifying `WITH`
  queries on both sides. Each source can advance across `RETURNING` rows,
  including while the other one is paused. A scalar subquery in the write's
  output reads the same `RETURNING` store as the join and can finish an
  unfinished producer. A right outer nested loop can revisit a shared store
  and return its unmatched rows (1161, 1162).
  The statement arena limits the branches of a driven `UNION ALL`.
  Unreached branches and branches with a zero limit leave their function
  scans unstarted (1161).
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
  the first data-modifying or recursive one. A sorted reader runs on the
  retained sort with object storage on too (1149).
- [x] `EXPLAIN` shows a set operation's subquery scans where PostgreSQL's
  planner keeps them, in every form (`VERBOSE` output lists, `COSTS OFF`,
  `ANALYZE`, `JSON`): an input whose output the operation coerces to its
  column types keeps its `Subquery Scan on "*SELECT* n"`, numbered after a
  rule action's `OLD` and `NEW` and across a recursive union's terms; a
  `UNION ALL` input of other column types sits under a `Result`; nodes
  above read the coerced columns (`(("*SELECT* 1".k)::bigint)`); an untyped
  literal input takes the column's type. An `INSERT ... SELECT` reads a
  simple `UNION ALL` (every input of the result's types, no `ORDER BY` or
  `LIMIT`) as an `Append` under a `Result` computing the target list, and
  any other set operation, or a derived table whose top node cannot
  project, through `Subquery Scan on "*SELECT*"` (or the table's alias),
  removed where the target list is that output as is. `CREATE TABLE AS`,
  views, updatable views and rule actions follow the same rules. A
  flattened `UNION ALL`'s inputs that stay subqueries name their relations
  after the others'. Each input's and recursive term's constants are folded,
  and a folded constant keeps its type modifier (`1.50::numeric(4,2)`)
  (1152).
- [x] Constant folding of aggregate arguments, filters and orderings, window
  specifications, `FROM` subqueries, `MERGE` into a view, join conditions
  inside a parenthesized join and custom plan parameters: folding raises an
  error or sends a notice before any row is read, as PostgreSQL does. A
  custom plan's values bind only the statement they were given for, not a
  routine or trigger body it runs (1072). A top-level one-time filter runs
  after analysis and folding, so a select-list folding error takes precedence
  over a filter error (1147).
- [x] Parameter inference follows PostgreSQL's analysis order: join
  conditions, output list, `WHERE`, `HAVING`, `ORDER BY`, `GROUP BY`,
  `DISTINCT ON`, `OFFSET`, `LIMIT`; `UPDATE` reads `SET` last and `INSERT`
  coerces each `VALUES` row. Common types for set operations, `VALUES`,
  `CASE`, `COALESCE`, `ARRAY` and `IN` take the first use's type, and a
  later use of another type raises `42P08` with PostgreSQL's detail (1073).
- [x] A `PREPARE` or Parse whose parameter is typed inside a subquery that an
  earlier use contradicts (`SELECT $1 = 'x', EXISTS (... a = $1)`) raises
  `42P08` as PostgreSQL does, also in a query without `FROM`; Parse positions
  the conflict.
- [x] `ON CONFLICT DO NOTHING` without a target checks its arbiters in index
  order, so a deferrable constraint no longer raises `55000` for a row an
  earlier arbiter skips; `ALTER CONSTRAINT` reads its attribute lists (1070).
- [x] `ON CONFLICT` probes its arbiters as PostgreSQL's
  `ExecCheckIndexConstraints` does: in index OID order, testing a partial
  index's predicate and computing the proposed row's key once, then
  computing an existing row's key only for rows the key's value binding or
  the pending key index names, and stopping at the first conflict. Other
  indexes are not consulted, and a partition arbitrates on its own clones of
  the inferred keys even when its columns match the parent's.
- [x] Exclusion constraints over expressions or with a predicate, and NULL
  keys of `NULLS NOT DISTINCT` unique constraints and indexes, are probed
  through a value binding, as PostgreSQL probes the constraint's index.
  A table whose only key was an exclusion constraint had no binding at all,
  so every exclusion check, even on plain columns, read the whole table; and
  the resident binding of a `NULLS NOT DISTINCT` key dropped committed NULL
  keys, so a duplicate `(1, NULL)` was accepted. An exclusion binding holds
  the equality elements of rows its predicate admits; ranges now hash by
  their bounds (a value index written before is rejected as an unsupported
  format). A deferred unique or exclusion recheck skips a row version a later
  command of the transaction replaced, as `unique_key_recheck` does, so the
  key functions run as often as in PostgreSQL. Inserting 2,000 rows (ms,
  before → after, PostgreSQL): plain exclusion 918 → 52 (59), expression
  exclusion 1,017 → 254 (38), partial exclusion 913 → 61 (38), gist
  `int4range =` with `&&` 31,705 → 148 (234), `UNIQUE NULLS NOT DISTINCT`
  with NULL keys 831 → 50 (25), partial expression `NULLS NOT DISTINCT`
  index 1,236 → 413 (24); 4,000 rows with the expression exclusion 3,616 →
  531 (76). Fixture `1139_binding_probes` compares conflicts and key and
  predicate call counts with PostgreSQL, for btree and gist exclusions,
  single and multi-column `NULLS NOT DISTINCT` keys, `ON CONFLICT` arbiters
  and deferred constraints.
- [x] An `ALTER TABLE` rewrite computes each row's volatile value once
  (`random()`, `clock_timestamp()`, `gen_random_uuid()` in a default or
  `USING`), also when a PL/pgSQL default or `USING` expression makes the
  statement run again, which failed with `0A000` (`expression restart requires owned
  volatile values`); `random()` after `setseed` gives PostgreSQL's values.
  The writes of PL/pgSQL calls a utility statement made before it ran again
  are kept (they were rolled back). `table_rewrite` fires where and why
  PostgreSQL rewrites: a new column with a volatile default, a stored
  generated, identity or `serial` column or a domain with constraints (2),
  a retype changing stored values (4), a persistence change (1), another
  access method (8), ORed, for each partition and inheritance child, after
  the subcommands are checked; `ddl_command_start` fires once per
  statement, before the calls its attempts make. A `USING` naming a missing
  column fails before the rewrite, at the column. Adding or renaming to an
  existing column names its relation (1122).
- [x] A statement that runs again for a PL/pgSQL call (a `CHECK`
  constraint, a default, a select list) after computing volatile values (`random()`,
  `clock_timestamp()`) no longer raises `0A000` (`expression restart requires
  owned volatile values`) when no routine that ran could have read them: it
  runs again from the session's generator state before the first of them,
  keeping each value from then on, so every value is computed once and
  `setseed` gives PostgreSQL's values (`INSERT INTO t (a) VALUES (1), (2)`
  with a `random()` default and a PL/pgSQL `CHECK`, `CREATE TABLE AS SELECT
  random(), f(a)`). A value computed while a call's inputs are prepared
  (`round(random()::numeric, 6), f(a)`, `f(a + (random() * 0)::int)`) is
  computed once too: a replayed input restores the generator state its
  evaluation left. Fixture 1121.
- [x] A utility statement a routine body runs (a `DO` block, a PL/pgSQL or
  SQL function, procedure or trigger, `EXECUTE`) calls PL/pgSQL functions in
  its defaults, `USING` clauses, `CHECK` constraints, generated columns and
  `CREATE TABLE AS` or materialized view queries as a top-level one does;
  it raised `0A000` (`PL/pgSQL functions require a resumable query
  executor`). Its `table_rewrite` triggers fire where PostgreSQL fires them,
  after the subcommands are checked and once per rewritten table, not all
  before it runs (`ALTER COLUMN missing TYPE bigint` fires none). An `ALTER
  TABLE` evaluates only the `CHECK` constraints it adds or rebuilds against
  the stored rows, not every one; a rebuilt one resolves its functions again
  for the new column type before the rewrite (`function positive(bigint)
  does not exist`, without a position). A written row's checks run in name
  order, and an SQL function's utility statements keep their notices.
  The utility runs as a nested command like the body's other statements, so
  an `AFTER` trigger that runs one and then waits (a cold read, a full
  memtable) resumes instead of raising `40001` (`saved trigger firing
  belongs to another execution`). Fixture 1141.
- [x] `EXECUTE` of a prepared statement that waits on a cold read (a
  forced-spill run of fixture 592's `EXECUTE a592(1)`) resumes it with the
  command and snapshot it started with; the server panicked (`one retained
  statement snapshot`), because the wrapper and the prepared statement each
  kept a snapshot for the wait. The prepared statement alone keeps them.
  Each such execution, `EXPLAIN EXECUTE` and `CREATE TABLE AS EXECUTE`
  counts its plan in `pg_prepared_statements` once: an attempt a wait ends
  takes its count back when the statement runs again, so `generic_plans`
  no longer grows per attempt (fixture 592's `a592` showed 5 for
  PostgreSQL's 2) and the switch to the generic plan after five custom
  plans is not reached early. A Bind already counted once.
- [x] A row that breaks several constraints reports the one PostgreSQL
  reports. `INSERT`, `UPDATE`, `COPY`, `ON CONFLICT DO UPDATE`, `MERGE` and
  replication apply check the domains of the values the statement forms
  first (every column on insert, an omitted one as NULL; the assigned
  columns on update; each `COPY` field as it is read, with its `column c:
  "-2"` context, then the defaults it fills), before `BEFORE` triggers,
  whose `NEW.b := -7` checks its domain at the assignment (a PL/pgSQL
  variable's domain whose `CHECK` calls a PL/pgSQL function no longer
  raises `0A000`, and its failure has no `PL/pgSQL assignment` context
  line). Then come
  generated columns with their domains, NOT NULL, `CHECK` constraints, the
  partition constraint of a partition written directly (with its failing
  row and table), keys, and a view's `CHECK OPTION` last. `ALTER TABLE`
  computes each row's new values (retyped columns in subcommand order, then
  added ones, a domain column's default or NULL checking its domain), then
  checks NOT NULL and its rebuilt, added and `VALIDATE`d `CHECK`
  constraints in PostgreSQL's queue order, row by row; a whole-row check is
  not rebuilt. New keys are built before that scan when the table is not
  rewritten and after it when it is; foreign keys follow, one at a time
  over every row. An added `NOT NULL` column without a default fails in
  that scan with its schema, table and column, and an added column's
  generation expression is analysed before the next subcommand. Fixture
  1142.

**Messages, notices and positions:**

- [x] Notice and error positions: an `INSERT ... SELECT` output literal, a
  column default's literal, the internal query (`QUERY:` and its caret) of a
  notice a PL/pgSQL statement's literal raises (`PERFORM ''::tsquery`, `v :=
  ''`, `v[1] := ''`, dynamic SQL), the `PL/pgSQL assignment` line of a
  query's value converted for its variable (`v := (SELECT '')`), a `RETURN`
  value's conversion context,
  `regclass` literal arguments (`nextval('nope')`), `CONSTANT` assignments,
  lexer-folded names, `PREPARE p(t1) AS UPDATE t SET c = $1` assignment
  errors, and an unknown table in a select list over a derived table whose
  `EXISTS` reads the same name. A notice keeps the context and internal query
  live when it was raised. Fixtures 1108, 1109 and 1112.
- [x] An untyped literal converts once, at analysis, and evaluation uses that
  conversion: its notice is raised once however many rows read it (`WHERE q =
  ''`, `IN ('', 'x')`, `INSERT ... SELECT ''`), precedes folding errors
  (`UPDATE t SET a = 1/0 WHERE ''::tsquery IS NOT NULL`), and reading a
  stored view, default, rule or policy raises none, as PostgreSQL stores the
  converted constant. Fixture 1108.
- [x] `INSERT`, `COPY` and `UPDATE` compute a row's index keys as it is
  stored, each index in OID order (a reused catalog slot no longer changes
  it), each key checked before the next index's is computed; `CREATE INDEX`,
  `REINDEX`, `VACUUM FULL`, `CLUSTER` and `ALTER TABLE` rewrites build index
  by index, a partial index's predicate before its key for each row. `ALTER
  COLUMN TYPE` parses each affected index's definition again before the
  rewrite, so `function k4(bigint) does not exist` is positioned in that
  definition as PostgreSQL positions it, and names its argument types, not
  `does not exist for these argument types`.
- [x] An index or exclusion constraint whose key or predicate reaches a
  PL/pgSQL function or a data-modifying SQL function, through calls,
  operators, casts and the bodies of the SQL functions it calls, is refused
  with `0A000` (`index expressions cannot call function k(integer)`), as is a
  `CREATE OR REPLACE FUNCTION` after which an existing one would (`index "i"
  would call function k(integer)`). pos3ql computes keys outside statements
  too (checkpoints, reads of spilled rows, recovery), where the routine
  engine does not run; such keys gave wrong results or failed there
  (`VACUUM FULL` after a spill raised `argument of WHERE must be type
  boolean, not type unknown`). A key evaluates its SQL functions directly in
  statements as it does outside them, so it is the same wherever computed.
- [x] A key that calls `nextval()` through an SQL function advances its
  sequence as PostgreSQL's does: PostgreSQL forms each index's key once per
  row it stores or builds (`FormIndexDatum`), and tests a partial index's
  predicate once per row it reads. pos3ql computes keys again (a unique
  build's sort, a whole-table pass, uniqueness probes of other rows, value
  bindings, commits, recovery); there the key's sequence functions read
  their sequence and change nothing (`nextval` and `currval` return its
  value, `setval` its argument). Counts match for `CREATE INDEX`,
  `REINDEX INDEX`, `REINDEX TABLE`, `CONCURRENTLY` builds (whose validation
  tests again the predicate of each row the build left out and forms no
  key), `VACUUM FULL`, `CLUSTER`, `SET LOGGED` and `SET UNLOGGED`, `ALTER
  TABLE` rewrites and the `ALTER`s PostgreSQL does not rewrite (none, also
  for the rows the transaction inserted before), an exclusion constraint's
  build and its second check (which `VACUUM FULL` and `CLUSTER` skip),
  `INSERT`, `UPDATE` and `DELETE`, and `ON CONFLICT` (the arbiter's key,
  then the key of the row it finds). Restarting a server with such an index
  no longer fails with `SQL sequence functions require an active statement
  session`. An SQL function that calls `lastval()` is refused in a key or
  predicate with `0A000`, as recomputed keys have no session. An `UPDATE`
  PostgreSQL makes HOT (no indexed column changed, room on the page) forms
  the row's keys in pos3ql: HOT depends on page placement. Fixture 1138.
- [x] A prepared transaction's table rewrite records the columns whose
  values every row kept (WAL record version 39; older records are refused),
  so `COMMIT PREPARED` after a restart keeps those columns' index keys and
  computes none, as before the restart.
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
  Keys over SQL functions show none of these computations (see above).
- [x] An index key in `CREATE INDEX` is a column, a function call or a
  parenthesized expression, as PostgreSQL's `index_elem` reads it: `(a +
  0)` and `(abs(a)::text)` are syntax errors there (they were accepted).
  Fixture 1137.
- [x] An error in an SQL function's body carries PostgreSQL's context: the
  body is the internal query with a `LINE n:` caret (folded and quoted names
  too), and the context line is `during startup`, `statement N` or `during
  inlining`, chosen as `evaluate_function`, `inline_function` and
  `inline_set_returning_function` choose. A later statement is analysed only
  after the earlier ones ran. A set-returning function in `FROM` reports
  `during inlining`, or no context once inlined, unless it is strict,
  volatile or `WITH ORDINALITY`; index builds, defaults, `CHECK` constraints
  and triggers report the planner's context. `OPERATOR(schema.op)` looks only
  in its schema: `3F000` for an unknown one, and `42883` names the qualified
  operator (it failed with `42P13`). Fixtures 755 and 1126.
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
- [x] Publications check the replica identity as a statement runs, as
  PostgreSQL's `CheckCmdReplicaIdentity` does: `UPDATE` or `DELETE` of a
  published table without one fails with `55000` (`cannot update table "t"
  because it does not have a replica identity and publishes updates`), and a
  row filter, column list or stored generated column the identity does not
  cover with `42P10` and PostgreSQL's detail; `MERGE` checks each kind of
  change its actions make, `ON CONFLICT DO UPDATE` each partition a row is
  routed to, and replication apply its target. `CREATE` and `ALTER
  PUBLICATION` accept such definitions, as PostgreSQL does, in its order of
  checks and messages; a row filter is coerced to boolean, then refused for
  user-defined types, mutable or user-defined functions and other nodes
  PostgreSQL refuses, positioned at the node. Dropping a replica identity
  index is allowed. Dropping a table removes it from its publications; a
  table created later in its catalog slot was a member. `information_schema` in `FOR TABLES IN SCHEMA` is
  refused with `0A000`, as pos3ql cannot store built-in schema membership.
  Fixture 1125.
- [x] Index, exclusion constraint, `CHECK`, policy, rule and trigger `WHEN`
  conditions are coerced to boolean as PostgreSQL's `coerce_to_boolean`
  does: another type fails with `argument of WHERE must be type boolean, not
  type integer` (`CHECK`, `WHEN`, `POLICY` alike) positioned at the
  expression (a policy's unpositioned), `NULL` and a domain over boolean
  stand, an untyped literal is read as a boolean (`'x'` fails as boolean
  input) and kept as that constant (`true`, `NULL::boolean`), and a true
  index predicate leaves the index whole. An exclusion constraint's
  predicate must call only immutable functions, as an index predicate's
  must (`random()` was accepted). A domain over boolean prints without a
  coercion. Fixtures 1123 and 1124.
- [x] An expression of a relation an outer join null-extends reads that
  relation's columns as NULL above the join, as PostgreSQL evaluates it
  there: `mj1 FULL JOIN mj2 ON a = b JOIN mj3 ON c = coalesce(b, 3)` keeps
  the row `(1, NULL, 3)` the join search's executor dropped, analyzed
  tables or not. One that fails over the NULLs (`coalesce(b, 0) /
  coalesce(b, 0)`) fails once a row is null-extended, and only then.
  Fixture 1130.
- [x] An `ALTER TABLE` PostgreSQL does not rewrite (`ADD COLUMN c int DEFAULT
  5`, `DROP COLUMN`, a binary-coercible retype, `SET NOT NULL`, a `CHECK`)
  computes no index key: the pending table definition records which columns
  pos3ql's own row rewrite kept, and binding preparation and row
  publication keep each binding over them. Validating stored rows computes
  no key. A rewrite builds each index once, in OID order; a persistence or
  access method change computes every key as PostgreSQL's rewrite does; a
  binary-coercible retype builds again only the expression and partial
  indexes over the retyped column. Fixture 1133.
- [ ] Parse converts the literals of `CREATE TABLE AS` and `DECLARE` (their
  queries are parsed from text when they run, so their notices and analysis
  errors arrive at Execute today). A utility statement's type modifier
  checks wait for Execute (`CREATE TABLE t (a numeric(1001))` fails at Parse
  today). `EXPLAIN`'s statement, `CALL`'s arguments and `LIMIT`/`OFFSET`
  literals are analysed at Parse; fixture 1111.
- [x] `pg_get_viewdef` and `pg_get_ruledef` name columns as ruleutils'
  `set_using_names`, `set_relation_column_names` and
  `set_join_column_names` do, in one pass per query level: a `USING`
  column's name is pushed down to the columns it merges; when an unaliased
  join merges a column into a new value (`FULL`, or a coerced input), every
  other column named as any `USING` column of the level, a rule's `OLD`,
  `NEW` and target included, gets the first free `_N` suffix (`t3 t3(a_1,
  d)`, `t3.a_1`); an aliased join numbers repeated names (`j(a, d, d_1)`)
  and pushes a merged column's alias down (`t1 t1(x, d)`); a relation's
  alias list prints only when it changes a name, a subquery's repeated
  names are numbered, and a written `WITH` query or target alias prints. A
  sort key that would read back as another output column is qualified, and
  a row passed as `record` prints without a cast. An aliased join's own
  conditions name its hidden members (`(t1 JOIN t3 ON ((t1.a = t3.a)))
  j(p, q, a, d)`), and `CREATE VIEW`, `CREATE TABLE AS` and `PREPARE`
  analyse join conditions before the output list, reporting the same
  error position as running the query. Fixture 1132.
- [ ] Literal notices of routine calls: `PERFORM h('')` and `IF h('') = 1`
  raise an argument literal's notice unpositioned (twice for `PERFORM`)
  where PostgreSQL positions it once in the statement's query; a SQL function body's
  literals raise an extra unpositioned notice at `CREATE FUNCTION`, and
  their `during inlining` notices at a call are unpositioned; a PL/pgSQL
  function's literal notices repeat on its second call in a session, where
  PostgreSQL's cached plan raises none.
- [x] A `$n` above a routine's parameters fails parse analysis at its `$`:
  a SQL function's (`42P02`, not `42P13`) at `CREATE` or, for polymorphic
  arguments, its first call, without the `SQL function` context line once
  positioned in the statement; a PL/pgSQL statement's before it reads a row,
  with `QUERY:` and its caret. Each literal of a cast `ARRAY[...]` converts
  where it is written, so its notices point at it. A PL/pgSQL `CALL` whose
  argument holds a subquery fails with `0A000` positioned in the statement,
  under the `at CALL` context, before the subquery reads a name or a row.
  Several `$n` above the parameters report the one PostgreSQL's analysis
  reaches first (FROM before the select list, ORDER BY before GROUP BY, WHERE
  and RETURNING before an `UPDATE`'s SET, window definitions last); fixture
  1110.
- [x] Column-not-found errors carry PostgreSQL's `Perhaps you meant` hint,
  or its out-of-reach DETAIL, searching set-operation branches (correlated
  ones described with their enclosing query), enclosing queries, `excluded`
  and an `INSERT` source's table or view target as PostgreSQL's range tables
  do, in dynamic SQL too; PL/pgSQL handlers read them through
  `GET STACKED DIAGNOSTICS`. A set operation's `ORDER BY` is checked before
  any branch runs, so its errors match over empty tables, in subqueries and
  with external sorts over object storage.
- [x] PL/pgSQL: block label versus row variable resolution
  compares block by block; a rule created inside a routine words a missing
  `OLD.` column as PostgreSQL does; a SQL function whose earlier statements
  are not queries or data changes type-checks its final statement as
  PostgreSQL does. Fixture 1112.
- [x] `REINDEX INDEX` looks its name up as any relation: a missing one is
  `42P01`, a missing schema `3F000`, a table or view `42809`. `DROP
  RULE|TRIGGER|POLICY` look up their owning relation as PostgreSQL's
  `get_object_address` does: a missing schema is `3F000` and a missing
  relation `42P01`, both spelled as written; `IF EXISTS` skips with
  PostgreSQL's notices naming the relation as written; a missing policy or
  trigger on a view or system relation gives the skip notice or `42704`.
  `CREATE POLICY` on a view is `42809` and on a catalog `42501`; `CREATE
  TRIGGER` on a catalog is `42501`. `ALTER RULE ... RENAME` on a system view
  checks missing (`42704`), taken (`42710`) and ON SELECT (`42P17`) before
  refusing (`0A000`). Fixtures 1104, 1106 and 1112.
- [x] A call PostgreSQL's planner may inline analyses a one-statement quoted
  body with the call's arguments first, as `inline_function` does: a `$n`
  no argument answers fails positioned in the body with `SQL function "f"
  during inlining`, for a polymorphic function and one created with
  `check_function_bodies = off`; a strict call with a NULL constant folds
  first, and a `SECURITY DEFINER` one fails at `statement 1`. Fixture 1120.
- [x] Typed `||` resolves through PostgreSQL's operator candidate selection
  before any row runs: `text || "char"`, `"char" || text`, `varchar ||
  "char"`, `"char" || name` and `"char" || "char"` are ambiguous (`42725`),
  `integer || integer` is missing (`42883`) over an empty table too, and
  `"char" || 1` concatenates through `textanycat`. Fixture 1113.
- [x] A utility statement's relation lookup follows `RangeVarGetRelid`: a
  qualifier naming no schema is `3F000` for `CREATE INDEX`, `COMMENT`,
  `ALTER TABLE|INDEX|SEQUENCE|VIEW|MATERIALIZED VIEW|FOREIGN TABLE`,
  `TRUNCATE`, `VACUUM`, `ANALYZE`, `LOCK`, `GRANT`, `REFRESH`, `COPY`,
  `CREATE STATISTICS`, `LIKE`, `INHERITS` and `PARTITION OF` (a query or
  data change keeps `42P01`); `DROP ... IF EXISTS` skips with the schema's
  notice; `pg_temp` names the session's temporary schema only once it has
  one, for routines and types too; `ALTER INDEX` reports a missing index as a
  relation; `CREATE TABLE` and `LIKE` position their errors. A plain
  `CREATE TRIGGER` with `FROM` or a deferrability clause is a syntax error.
  Fixture 1113.
- [x] `ALTER POLICY ... RENAME TO`: the name is part of the policy's
  versioned definition, so a rename commits, rolls back, prepares and
  recovers with the transaction; a taken name is checked before a missing
  policy. Fixture 1113.
- [x] `pg_toast` relations: the built-in catalogs' 39 TOAST tables and 163
  built-in indexes are `pg_class`, `pg_attribute`, `pg_index` and
  `pg_constraint` rows with initdb's `pg_depend` rows, `pg_get_indexdef`,
  `relisshared`, `reltablespace` and `reltoastrelid`, all generated from the
  pinned image by `generate-pg18-builtin-relations.py`. A `pg_toast` name
  resolves, a table's own TOAST table included; a TOAST table reads as empty,
  since pos3ql keeps long values its own way. Fixture 1114.
- [x] Statements name the kind of relation they meet, as PostgreSQL does:
  `cannot open relation` for an index or composite type read as a table;
  `CheckValidResultRel` for writes (`cannot change sequence`, `TOAST
  relation`, `materialized view`, `cannot execute MERGE on relation`); a
  system view's write refusal from `view_query_is_auto_updatable`
  (generated per view); `42501` for system catalogs, their indexes and every
  TOAST relation in `DROP`, `ALTER TABLE|INDEX|SEQUENCE`, `TRUNCATE`,
  `CREATE INDEX|STATISTICS|POLICY|RULE|TRIGGER` and `ALTER ... INHERIT`; each
  statement's wrong-kind error (`DROP` with its hint, `ALTER action ...
  cannot be performed`, `is a composite type`, `cannot create index on`,
  `cannot define statistics for`, `cannot have triggers|rules`, `invalid in
  LIKE clause`, `inherited relation ... is not a table`, `is not a table or
  materialized view`, `cannot copy from view|non-table relation`); `ALTER
  TABLE` and `ALTER INDEX ... RENAME` rename an index, sequence, view or
  materialized view, `ALTER TABLE ... OWNER` on an index warns; `REINDEX`
  of a built-in catalog or TOAST table succeeds and notes a table with no
  index; `VACUUM` and `ANALYZE` skip non-tables with PostgreSQL's warning;
  comments on built-in relations are kept. Trigger type checks follow the
  relation's (`0A000`). Fixture 1114.
- [x] `LIKE` of a view or composite type copies their columns' names,
  types, typmods and collations; `INCLUDING DEFAULTS` copies a view column's
  default and `INCLUDING COMMENTS` both kinds' column comments. `COMMENT ON
  COLUMN` names a composite type's attribute, whose comment is listed against
  the type's relation and goes with the attribute and the type. `ALTER
  TYPE`'s attribute actions name a relation as PostgreSQL's do (`relation "t"
  does not exist`, `"t" is not a composite type`), and `RENAME ATTRIBUTE`
  also renames a table's or view's column. Fixture 1116.
- [x] An index names its columns once, from its keys or from the index it
  copies, and keeps them when its table's columns are renamed. `ALTER TABLE`,
  `TYPE ... RENAME ATTRIBUTE`, `VIEW`, `MATERIALIZED VIEW` and `FOREIGN
  TABLE ... RENAME COLUMN` rename them, a partitioned index's attached
  indexes' too (`ONLY` refuses as PostgreSQL does). Indexes and keys cloned
  for partitions or copied by `LIKE INCLUDING INDEXES` take the source
  index's names, and generated index and constraint names follow them;
  `ALTER COLUMN TYPE` rebuilds an index with fresh names, while `REINDEX`,
  `CLUSTER` and `VACUUM FULL` keep them. A table keeps at most 256 renamed
  index column names. Fixture 1119.
- [x] `ALTER INDEX` takes `ALTER TABLE`'s subcommand list (`ALTER [COLUMN]
  n SET STATISTICS`, `SET|RESET (...)`, `SET TABLESPACE`, `OWNER TO`) with
  PostgreSQL's errors for the rest; a statistics target names an index
  column or its number, and is checked, warned about and lowered as
  PostgreSQL does. Index storage parameters are checked per access method in
  written order and kept as written (`{deduplicate_items=of,"fillfactor=  50
  "}`), `CREATE INDEX ... WITH (deduplicate_items)` meaning true;
  `pg_get_indexdef` quotes them as `flatten_reloptions` does, and keeps
  only the named index's copy, so `pg_indexes` needs statement memory in
  proportion to its rows, not their square. `OWNER TO`
  joins any `ALTER TABLE|VIEW|MATERIALIZED VIEW|FOREIGN TABLE|INDEX`
  subcommand list and runs last; `RENAME` and `SET SCHEMA` stay standalone.
  A missing relation under `OWNER TO` is a relation, whatever the
  statement's kind. Fixture 1119.
- [x] `CLUSTER` reads PostgreSQL's option list (`CLUSTER (VERBOSE) t`) and
  `CLUSTER index ON table`; `USING` takes an unqualified index name and a
  missing one is `index "i" for table "t" does not exist`. A partitioned table
  clusters each leaf partition, warning about a leaf the user cannot
  maintain; `ALTER TABLE ... CLUSTER ON` a partitioned index and an invalid
  index give PostgreSQL's errors. `CLUSTER VERBOSE` and `REINDEX (VERBOSE)`
  report each table and index in PostgreSQL's layout with pos3ql's own usage
  figures. `REINDEX TABLE` of a user table's TOAST table rebuilds its index;
  of a built-in relation with `TABLESPACE` it is `cannot move system
  relation`. `REINDEX SCHEMA CONCURRENTLY` reports no table without indexes.
  Fixture 1115.
- [x] `DROP` messages: casts, operator classes and families, extensions,
  policies, triggers, rules, indexes and `DROP OWNED` describe dependents
  through the `pg_depend` walk, and `pg_event_trigger_dropped_objects` lists
  every statement's objects; `DROP COLUMN` with inheritance children reports
  `cannot drop desired object(s)` after checking every descendant's partition
  key; exclusion constraints join the shared `2BP01` report.

**Catalog contents:**

- [x] `pg_prepared_statements` lists protocol statements: SQL `PREPARE` and
  protocol Parse share one namespace, as in PostgreSQL.
- [x] `information_schema`'s 65 views and 4 tables are `pg_class` relations
  with PostgreSQL's OIDs and ACLs, their columns (system columns included, as
  for `pg_catalog`'s tables) in `pg_attribute`, their row and array types in
  `pg_type` and their 65 `_RETURN` rules in `pg_rewrite`, all generated from
  the pinned image by `generate-pg18-information-schema-relations.py`;
  `pg_views`, `pg_get_viewdef`, `regclass`, `regtype` and descriptions cover
  them. `information_schema_catalog_name` and the four `sql_*` tables read
  PostgreSQL's rows (`COLLATING SEQUENCE` names the database-default
  collation); the 22 views pos3ql does not read are refused (listed under
  [Implement refused features](#implement-refused-features)).
- [x] Built-in `pg_conversion` rows (128, from `generate-pg18-conversions.py`)
  with their shipped `pg_description` text, as are the built-in collations';
  `DROP CONVERSION` of one fails with PostgreSQL's `2BP01` and `ALTER
  CONVERSION` is refused (`0A000`). pos3ql has no `pg_c_utf8` or `unicode`
  collation, so their descriptions are not listed.
- [x] `pg_rewrite` lists `pg_catalog`'s 82 rules (80 `_RETURN` rules,
  `pg_settings_u`, `pg_settings_n`, from `generate-pg18-rewrite-rules.py`) and
  has `ev_qual` and `ev_action` in pos3ql's catalog node form (`<>` for no
  condition, comparable as text like every `pg_node_tree`); `pg_get_ruledef`,
  object descriptions, identities and addresses cover them, and
  `pg_get_viewdef(view, true)` prints a system view's pretty text. A wrap
  column other than 0 or 1 is refused for system views. `DROP RULE "_RETURN"`
  gives PostgreSQL's `2BP01`, rules on system catalogs its `42501`; other rule
  changes on system views are refused (`0A000`).
- [x] `information_schema` row types are read by name (`regtype` input and
  `to_regtype`, qualified, as `name[]` or `_name`, or unqualified on the
  search path), and `pg_identify_object`/`pg_describe_object` cover them.
  Fixture 1100.
- [x] `range_length_histogram` and `range_bounds_histogram` are NULL with
  fewer than two non-empty ranges, as PostgreSQL stores no values in the
  slot. Fixture 1102. Partition index clones and separate equivalent keys
  (fixture 1101) and recheck trigger switches (fixture 1103) are covered.
- [x] `pg_trigger` lists the internal `PK_ConstraintTrigger_*` and
  `Unique_ConstraintTrigger_*` rows of deferrable key and exclusion
  constraints, with `pg_get_triggerdef`, descriptions and identities.
  `ALTER TABLE ... ENABLE|DISABLE [REPLICA|ALWAYS] TRIGGER` sets their
  `tgenabled`, and a recheck trigger that does not fire under
  `session_replication_role` keeps a conflicting row as PostgreSQL does.
  `pg_constraint` lists the system catalogs' 82 not-null
  constraints (from `generate-pg18-catalog-constraints.py`).
- [x] Partition key indexes: `CREATE TABLE ... PARTITION OF` copies the
  parent's plain unique index beside the partition's own equivalent key and,
  as PostgreSQL's `DefineRelation` does, builds every index it takes from the
  parent (key clones and copies, in the parent's index order) before its own
  keys, so a duplicate names the copy. A partition's own key equivalent to an
  inherited one stays a second constraint (`p1_a_key1`), and only the oldest
  of equivalent keys has the parent's key as `conparentid`.
- [x] `pg_stats` holds `compute_range_stats`' bounds and length histograms
  and empty fraction for range and multirange columns, and
  `compute_distinct_stats`' most common values and Haas–Stokes estimate for
  types with equality but no ordering (`cid`); composite values inside
  statistics arrays are sent in binary. Sampling ANALYZE takes a random
  sample, so with more rows than the sample its figures are pos3ql's own.

**Done when:** the checks compare only the public interface; no statement is
refused for an internal figure; the items above are closed; and the client
suites, differential corpora and regression schedule pass on every native
target.

### Run SQL on a reloadable pool of CPU workers

**Goal:** independent connections use several CPU cores. The number of SQL
workers is fixed at startup and can be changed by configuration reload
without losing work: connections, transactions, cursors, prepared statements
and running statements continue, and every confirmed transaction stays
recoverable.

**Settings:**

- `max_sql_workers` (startup only): the threads, stacks and per-worker
  execution memory reserved at startup. It never grows, so the fixed-memory
  rule holds.
- `sql_workers` (reloadable, 1 to `max_sql_workers`): how many workers take
  work. `SIGHUP` or `SELECT pg_reload_conf()` applies it, as credential reload
  does today. A value out of range leaves the current count, logs the error
  and increments a failure counter.

**Example:** a server started with `max_sql_workers = 16` and
`sql_workers = 4` can move to 12 workers under load and back to 4 at night,
without dropping a connection. Moving past 16 needs a restart or a
[controlled replacement](docs/operations.md#controlled-replacement).

**Done:** `max_sql_workers` threads start before the allocator freezes,
each with the 128 MiB query stack; workers beyond `sql_workers` park and own
no work. Each reactor turn hands its queued connection steps to the active
workers as one batch and waits for it, so a connection's next step, or a
paused statement's resumption, runs on any active worker. An execution
gate runs reads, DML writers with their foreign-key checks and triggers,
and the commits of transactions whose steps were all shared as shared steps
side by side, and every other step exclusively
([shared and exclusive steps](docs/architecture.md#execution-model)); a
shared read that reaches an effect reruns exclusively before it, and a
writer parks there and resumes exclusively. Each connection owns its thread-local engine state
(published identity, search path, clocks, effect epochs, write-order memos,
UUIDv7 time; `src/sql/thread_carry.rs`) between steps, each query workspace
owns its record shapes, and per-step scratch is reserved once per worker.
`SIGHUP` and `pg_reload_conf()` reread `sql_workers`; `SHOW`, `pg_settings`
(`sighup` and `postmaster` contexts) and `/metrics` report the workers. A
server test changes `sql_workers` 1 to 4 under concurrent writes, sequences
and transactions and checks each happens once. The external suite's server
runs 4 workers (2 active) and the differential server 4 (3 active);
`tests/external/sql_workers_stress.py` (CI: torture shard a, 5 ms object
store) reloads `sql_workers` 1 to 4 to 1 and to invalid values under
autocommit, transactional, two-phase and cursor load, checks every
acknowledged write and sequence value once and every read, then kills the
server under load and checks recovery with a 180-second connection deadline.

**Remaining:**

- [x] Shared storage and journal: statements, including DDL and its
  rollback, use `&Storage`; its catalogs, table definitions, ownership and
  counters are behind their own locks and atomics. Only recovery replay and
  heap compaction take `&mut Storage`. The journal (`Wal`) has one lock for
  the durable buffer, which keeps the single commit order, and a lock per
  transaction stage, claimed by compare-and-swap on its transaction id (lock
  order: stage, then journal).
- [x] Split the engine into a shared part and one handle per worker.
  `EngineShared` (storage, journal, configuration, workspace pool, block
  reads) is `Send + Sync`, checked at compile time; its counters and
  generations are atomics, the prepared transactions, notifications and
  connection counts have their own locks, and the publisher state (commit
  queue, publication state, in-flight publication, checkpointer, local
  cleanup, temporary spills, failures, maintenance scratch) is one
  `Mutex<Publisher>`. Only `&mut Engine` accessors (`publisher`,
  `maintenance`, `prepared_transactions`, `notify`) lock them, and the guard
  keeps the handle borrowed, so no engine call can take a lock its caller
  holds (lock order: publisher, then prepared transactions). Each SQL
  worker runs its steps on its own `Engine` handle, which holds the step's
  outputs (pending `COPY`, result stream hand-off, protocol reset) and the
  query workspace it selected; a workspace moves from the shared pool into
  the handle and back at the end of the step, so it has one owner at a
  time. Outputs a step leaves behind (a parked statement's protocol reset)
  move out with its connection (`HandleCarry`) and back into whichever
  handle runs the connection's next step. The reactor's handle holds no
  workspace: its own engine work (subscription apply, logical replication
  output, detached commits, session teardown) borrows one from the pool
  between batches, when no step runs, and returns it cleared before the next
  batch; waiters that work wakes run in a batch after it returns the
  workspace. A client that sent Terminate and closed its socket is torn down
  (rollback, temporary relations, locks) before the other events of the
  reactor turn that saw the close, and Terminate needs no exclusive step,
  so a query another session sends after a driver's close never sees the
  closed session's temporary objects. An engine wait (lock, I/O, routine
  handoff) never becomes an ErrorResponse: the wire's error writers take
  only a client SQLSTATE, and an engine wait reaching one ends the process.
  Bind parks on every engine wait, including a snapshot that waits for an
  installing commit. A reactor I/O failure names its operation
  (`RunError`). Every reactor registration is removed while its descriptor
  is still open, since a closed number can name a file another thread opened
  at once: the server deregisters its own sockets before closing them, and an
  object request's socket carries its registration (`io::Watched`), which
  drops first when any thread closes the socket. Queue operations take a
  borrowed descriptor, nothing deregisters by number, and removing a
  registration the caller does not hold is an error. A panic on any server thread aborts the process after printing its
  report, whatever the build's panic strategy, so a dead worker cannot
  leave the server hung. A parked statement may resume in another workspace,
  where it is analysed again at other addresses, so the routine invocation
  log knows each kept uncorrelated subquery (initPlan) by its offset in the
  workspace's arenas (`NodeIdentity`) and replays it where it first ran.
- [x] Run reads side by side. A step picks its gate mode before it starts:
  shared for a read (`SELECT`, set operation, `SHOW`, `EXPLAIN` without
  row locks or a data-modifying `WITH`) of a connection between messages
  whose transaction changed nothing, exclusive otherwise and whenever one
  worker is active. A shared step never upgrades in place (an upgrader
  holding read guards could deadlock an exclusive waiter); at a volatile or
  user routine call, `nextval`, a row lock, nested data modification, any
  other statement or a non-query message it stops, parks
  (`Extension`/`ExclusiveStep`) and reruns exclusively. That restart is free
  because a shared step writes no client output before it ends, and every
  statement effect, journal record and atomic block-read scope asserts it
  runs exclusively. Every journaled statement effect (routine input
  preparation, function calls, cursors, dynamic plans, statistics
  functions) stops a shared read at its one entry, on the simple and
  extended protocol paths alike, and so does PL/pgSQL's first load in a
  session, whose placeholder warning a rerun would otherwise drop. A rerun
  of a request's first statement keeps the parse-time notices the stopped
  attempt reported and does not report them again. Read-path shared state is lock- or atomic-protected
  (backend activity, transaction start, snapshot leases, catalog image
  caches, statistics); per-connection state is keyed by connection. A
  server test runs four readers beside a writer and checks every result,
  each committed write's visibility and the shared step count.
- [x] Give the carried thread-local state owners. The zone table is one
  read-only process table, each worker installs the engine's error text pool
  at startup, routine-log numbers come from one process counter, and
  effect-epoch bumps take process-unique values. Each connection owns its
  per-session and per-statement values (published identity, search path and
  visibility, clocks, diagnostics, effect epochs, write-order memos,
  `EXPLAIN (BUFFERS)` block counts, UUIDv7 time) between steps, and the reactor
  enters them before any engine call it makes for the connection. Each query
  workspace owns its record shape registry. Storage's spill readers, scan
  and cursor contexts, value scratch, external sort readers, index and
  comparison arenas, and the join search pool are reserved once per worker.
  The block store's read owner and atomic read scopes belong to the calling
  thread. Collation and domain-graph scratch stay single shared locks (leaf
  locks, held only within one call).
- [x] Commit read-only transactions beside reads. `BEGIN`, `COMMIT` and
  `ROLLBACK` are shared statements; a transaction whose every step was
  shared commits or rolls back in its shared step under the engine's commit
  lock, which serializes commits and rollbacks with each other only. Its
  commit sweep (sequence advances, statistics, index counts) stages
  revisions, so reads that move those counts meanwhile stay dirty for the
  next commit. Journal records, journal commits and atomic read scopes
  assert an exclusive step or the commit lock. A response's durable
  position comes from the step's own commit (the journal records each
  thread's last commit position), not the journal position before and after
  the step. A server test runs four readers' repeatable-read blocks beside a
  writer; another checks unique-key waits (23505 after the holder commits,
  success after it rolls back), an update behind `FOR UPDATE` re-checking
  the committed row in READ COMMITTED, 40001 in REPEATABLE READ, 40P01 for
  exactly one of two crossed lockers, and concurrent increments kept, all
  with four workers.
- [x] A sequence value's generation rises with every change and is
  journaled and checkpointed with it, so recovery keeps the newest value a
  commit journaled: a transaction that read an older image and commits
  after one that journaled a newer one no longer moves `last_value` below
  an id a committed row holds after `kill -9`, as the SQL worker stress
  found under parallel commits.
- [x] Run DML writers side by side. `INSERT`, `UPDATE`, `DELETE`, `MERGE`,
  data-modifying `WITH` and locking queries run as writing statements in
  shared steps. What only an exclusive step may do (a volatile call other
  than a sequence function, a routine called by the statement, DDL)
  parks a writing statement as a lock wait (`ExclusiveStepLockWait`), and it
  resumes there exclusively; its rows, row locks and sequence values belong
  to its own transaction, so nothing reruns. A unique or exclusion check
  claims its table's keys (`src/storage/key_claims.rs`) until the checked
  row is published, as PostgreSQL's btree checks under the page lock, so a
  second inserter waits for the first's transaction and then gets `23505`
  or proceeds. Row locks use the startup-sized lock table with its
  wait-for graph (`40P01`). `nextval`/`setval` reserve in one hold of the
  sequence catalog's lock. `create_large_object` now checks the identifier
  and claims its slot under one lock hold. Statement effects assert an
  exclusive step or a writing statement; journal records also accept the
  commit lock. The server test runs four writers on one row, separate rows,
  a serial key and a foreign key in autocommit and transaction blocks,
  asserts they ran in shared steps, and checks unique waits, `FOR UPDATE`
  re-checks, `40001`, `40P01` and `23503`; the same scenarios give the same
  results on PostgreSQL 18.7.
- [x] Commit writing transactions, and run foreign-key checks and
  triggers, beside other steps. A transaction whose every step was shared
  changed only rows it owns; it commits in a shared step under the commit
  lock (`TxnState::commits_shared`). Between admission, validation and
  installation, another writer cannot touch its rows (they are pending and
  row-locked), its key and generation preparations are per-row and its own,
  sequence, index-count and statistics sweeps stage revisions, and readers
  wait on the admission fence while it installs. The one cross-writer gap,
  a unique check's committed pass and pending pass straddling the row's
  publication, is closed by publishing each row under its table's key
  claim; the commit lock releases the thread's own claims first, so no
  claim holder waits for it. A shared step that would install a queued
  commit that must run alone resumes exclusively. Foreign-key checks fire
  in the writing statement's step and take `FOR KEY SHARE` on the parent
  row in the lock table, so a parent's delete and a child's insert wait for
  each other as in PostgreSQL 18; trigger bodies and referential actions
  write in the same step, and a body reaching anything else (a volatile
  call, a utility command) parks and resumes exclusively. That includes a
  domain literal's check calling a volatile function while a body
  statement or expression binds its checked inputs: in a shared step that
  call waits before it runs, so the binding runs again from its start on
  resume, its sequence values replayed. In an exclusive step, a row-lock
  or object-read wait after one of the binding's check calls completed
  still fails with `0A000`: the binding keeps no log to resume the calls
  it finished. A BEFORE STATEMENT trigger, a referential action's
  included, counts as fired once per table and operation only after its
  body ran: a firing that waits releases that claim, and the attempt that
  runs again fires it from the start. A referential action's query has its
  own invocation log, so a trigger it fires can call PL/pgSQL functions:
  the call runs on the engine and a wait resumes the action with its
  finished calls and rows (it failed with `0A000`, `PL/pgSQL functions
  require a resumable query executor`, before). Server tests run
  `274_referential_action_queries.sql`'s cascades, in memory and with a
  forced spill, and cascades whose
  statement and row trigger bodies wait, on both protocols and four
  workers, matching PostgreSQL 18.7's notices. Another runs the child's
  BEFORE and AFTER, statement and row triggers of ON DELETE and ON UPDATE
  CASCADE, SET NULL and SET DEFAULT, each calling a volatile PL/pgSQL
  function that raises a notice and inserts a row, for parent changes from
  plain statements, PL/pgSQL and SQL functions, a data-modifying `WITH`
  query, `MERGE` and an explicit transaction, matching PostgreSQL 18.7's
  notices, logged rows and child rows. A trigger body's write running
  without the engine runs its actions inside the body's firing, which moves
  to the engine at a routine call; a server test deletes parents from BEFORE
  and AFTER row trigger bodies whose cascades fire such triggers. A session's
  deferred constraint triggers fire on the engine at `SET CONSTRAINTS ...
  IMMEDIATE`, `PREPARE TRANSACTION` and `COMMIT`, so their bodies call
  PL/pgSQL functions (they failed with `0A000` before); a wait rolls the
  boundary back to its start with its events re-armed, notices withdrawn and
  sequence values replayed, and the statement fires them again. A server
  test runs `INITIALLY DEFERRED` and `DEFERRABLE` triggers through `SET
  CONSTRAINTS` by name and `ALL`, `COMMIT`, `PREPARE TRANSACTION` with
  `COMMIT PREPARED` and a failing check's `23514` at `COMMIT`, with bodies
  that write, raise notices, call a volatile PL/pgSQL function and wait for
  a row lock, on four workers, in memory and with a forced spill, on both
  protocols, matching PostgreSQL 18.7. Server tests also run
  `265_trigger_input_visibility.sql`'s trigger on four workers, in memory
  and with a forced spill, and a check taking a sequence value before its
  call waits, matching PostgreSQL 18.7. An `INSERT ... SELECT` source that
  calls volatile user routines runs its `WHERE`, inner join conditions,
  derived tables, `WITH` queries read once, `VALUES` lists, views and rule
  actions row by row with the insert, as PostgreSQL pulls it, so each call
  sees the rows inserted before it (a rule action's source evaluated every
  call first before). A
  data-modifying `WITH` query run whole (in a routine body, a `DO` block, a
  trigger, a cursor or `CREATE TABLE AS`) keeps its own invocation log and
  row progress, so its PL/pgSQL calls run on the engine (they failed with
  `0A000`, `PL/pgSQL functions require a resumable query executor`,
  before). In a PL/pgSQL body (static or `EXECUTE`), a SQL function, a
  procedure, a trigger or a `DO` block, an `INSERT ... SELECT` reading a
  data-modifying `WITH` query directly runs on the engine's driven write as
  at top level, each row written after the query's step that returned it,
  `RETURNING ... INTO` stopping after its second row (fixture 1017; such a
  write no longer fails with `54000`, `query result exceeds the statement
  arena`, when its `WITH` query's step opens while the body's row holds
  the statement arena). A
  SQL function whose final statement is `WITH ... INSERT ... RETURNING` is
  accepted (`CREATE FUNCTION` failed with `42P13`), and the statement's row
  count is its main statement's after the queries that run after it; an
  attempt that kept the main statement passes its kept `RETURNING` rows to
  the capture again. A server test runs both, with aggregates, sorts and
  outer joins computing their input first, on four workers, in memory and
  with a forced
  spill, on both protocols, matching PostgreSQL 18.7. A lock waiter
  whose blocker released between the waiter's check and its wait
  registration is retried: it reports the lock generation its step began
  with. The server test runs four writers' autocommit and block commits,
  serial keys, foreign-key checks and a trigger's insert and asserts no
  exclusive step ran; parent-delete and child-insert waits give `23503` or
  succeed exactly as PostgreSQL 18.7 does.
  A commit that finds every `commit_queue_slots` slot taken (commits
  awaiting publication or their owners' receipts) waits
  (`Extension`/`CommitQueueSlot`) for a receipt to return one and then
  resumes from its staged journal, as one that finds the WAL upload buffer
  full waits for the pending publication; neither is an error, as in
  PostgreSQL. A server test commits six sessions through one slot.
- [x] Unique and foreign-key checks read only the uncommitted rows that may
  hold their key. Each checked row used to read every uncommitted row of its
  table, so a bulk insert into a keyed table took quadratic time. A pending
  key index reserved at startup (`src/storage/pending_keys.rs`) now holds,
  for each key a check probes, the key hash of every uncommitted row
  version. The entries are owned by their versions and released with them
  at commit, rollback and savepoint rollback. A rollback that exposes an
  image older than the key's first probe rebuilds the key, and every
  candidate row is compared by its bytes. Unit tests count the rows a
  check reads: inserting 800 rows after 400 reads at most twice as many,
  in both transaction modes. The insert of 400 keyed rows used to read
  79,800 rows.
- [x] Per-row catalog reads no longer copy whole definitions. Domain,
  routine, trigger and other catalog lookups read the matching entry in
  place under one lock hold instead of copying each definition (a domain
  holds 40 checks, a routine 100 parameters) once per candidate. A scan's
  index probe finds its statistics among its own table's indexes, not the
  whole catalog's, and a scanned row decodes against its definition's
  column types without first filling a 1,664-entry type array. Server tests
  that waited a fixed 300 ms for a writer to block now wait until
  `pg_stat_activity` shows the lock wait. Debug-build times on one host
  (2026-12-03), before and after: `shared_steps_read_beside_each_other_and_writers_stay_exact`
  29.8 s and 11.5 s, `referential_action_triggers_call_routines` 22.4 s and
  8.0 s, `writes_keep_progress_across_routine_calls_and_waits` 19.3 s and
  7.7 s, `copy_from_triggers_call_routines` 16.6 s and 7.3 s,
  `insert_source_subqueries_and_limits_call_row_by_row` 11.3 s and 6.2 s.
- [x] Expression and partial unique indexes and exclusion constraints read
  only the rows that may share a written row's key. The pending key index
  keys a unique index by its evaluated key, absent for rows outside its
  predicate, and an exclusion constraint by its `=` elements; committed rows
  come from the index's value binding, and an exclusion constraint whose `=`
  elements are plain columns gets one on those columns. Each candidate's
  predicate and key are evaluated again and compared under the index's
  equality. A unit test counts the rows compared: 400 rows into a table
  with all three used to compare 159,600 pairs and now compare at most 1,200,
  and 800 more after commit at most twice that. Expression and partial
  unique checks now hold the table's key claim, as plain unique checks do,
  so two writers cannot both pass the check before either publishes.
- [x] Text keys hash by their bytes under every collation. A text key under
  the database collation used to share one hash with every other text key,
  so a unique probe on a text column read every row. The database
  collation now breaks the locale's ties bytewise, as PostgreSQL's
  `varstr_cmp` does for deterministic collations, so equal text is equal
  bytes; `CREATE COLLATION ... (deterministic = false)` is rejected as
  PostgreSQL rejects it for providers other than ICU. Value-index
  generations carry a format flag for the new hash, and older generations
  are rejected rather than probed.
- [x] Comparison collations are bound once per query scope. A comparison
  resolved its operands' collation for every row by looking their columns
  up by name; each scope now keeps the resolved collation of each
  comparison it evaluates, keyed by the comparison and the scope's shape.
- [x] Readers of one table share its publication lock. The lock was an
  exclusive mutex taken once per row by every walk, so concurrent readers
  of one table queued on it; it is now a reader-writer lock that only
  publication changes hold exclusively. Catalog iterators skip entries their
  caller does not want under one lock hold instead of copying each entry
  out, and a parameterized nested-loop probe keeps its first probe's index
  choice and statistics instead of capturing both for every outer row.
  Debug-build times on one host (2026-12-03) for the five server tests
  above, in the same order: 6.8 s, 7.2 s, 6.7 s, 6.6 s and 6.1 s.
- [x] A grouped or windowed query runs its `WHERE` calls once per input row.
  Grouping and windows scan their input several times, and each scan used to
  evaluate the conditions again, so `SELECT max(g) FROM s WHERE f() GROUP BY
  g` called `f` three times per row. Conditions that call a volatile function
  or a user routine, or read a correlated subquery, now run in the first scan
  to reach each row, which keeps the verdict in one bit of the statement
  arena for the later scans (fixture 1016).
- [x] A `WHERE` evaluates its cheap conditions before its routine calls, as
  PostgreSQL orders conditions by cost. A user routine called with constant
  arguments used to cost nothing, so in `x IN (SELECT t.g FROM t WHERE t.g =
  s.g AND f())` it ran once per row of `t`; it now costs as any routine call
  and runs once per outer row (fixture 1016).
- [ ] Run `COPY FROM`, `SET`, savepoints, serializable writing commits and
  two-phase commit beside other steps. They run exclusively today (and a
  transaction block runs exclusively after its first such statement):
  - `COPY FROM STDIN` rows park on a lock wait and run again from the same
    CopyData message, but each row reads inside an atomic read scope that
    never yields, so a row cannot park on an object read and resume on
    another worker; a writing step that reached an exclusive-only action
    would have nowhere to resume.
  - `SET` and savepoints change session and transaction state that their
    rollback and the commit path read; they taint the rest of the block.
  - A serializable writing commit validates against the conflicts other
    steps record while they run; validation and publication are not atomic
    against that recording.
  - `PREPARE TRANSACTION`, `COMMIT PREPARED` and `ROLLBACK PREPARED` stage
    lock images and resolve another transaction's state.
- [ ] Let the reactor serve sockets while steps run, instead of waiting for
  each batch; cancellation, settings changes, termination and notifications
  for a running connection then wait in a per-connection mailbox.
- [ ] Shared rows, definitions, catalog images, locks, transactions,
  sequences, statistics and caches are protected without a global statement
  lock; the single publisher keeps durable commit order.
- [ ] Database and account identity, fair queues, cancellation, timeouts,
  storage waits and commit order are preserved across workers.
- [x] Changing `sql_workers`: a retiring worker takes no new step, finishes
  the step it is running and then parks; added workers unpark and take steps.
  A reload never cancels, restarts or repeats a statement. Today a change
  applies between batches, when no step runs; once steps run while the
  reactor serves sockets, a reload during a change must apply the newest
  value once the change settles.
- [ ] Overload returns explicit errors.
- [x] Report configured and parked workers, per-worker busy time and steps,
  and reload successes and failures in `/metrics`; `SHOW sql_workers` and
  `SHOW max_sql_workers` return the values in effect.
- [x] Run the `sql::` statement corpus through shared steps in the unit
  suite, so a statement that reaches an exclusive-only action from a shared
  step fails locally, not first in the multi-worker differential runs. The
  fixture helpers run each simple-query and Bind/Execute request as workers
  run a connection's steps (`src/sql/tests/worker_steps.rs`): the gate mode
  comes from the connection's own rule (`TxnState::next_step_needs_exclusive`),
  the step runs through the workers' `step_gate::run_step`, and a stop for an
  exclusive step drops the attempt's output and reruns, or resumes, the
  statement exclusively with the arena a connection keeps. The run found two
  bugs, now fixed: a foreign-table scan or write sent its remote commands
  from a shared step and sent them again when the statement reran (remote
  sessions now stop a shared step first, and remote commands assert an
  exclusive step or the commit lock), and a batched foreign `INSERT` that
  waited before sending a full batch dropped the queued rows.
- [ ] Tests: every correctness gate (differential corpora, drivers,
  regression schedule, MVCC comparison, empty-cache recovery) runs with
  several workers (done for `run.sh` and `differential.sh` servers; the
  stand-alone harnesses that write their own configurations still start
  one). A stress test changes `sql_workers` repeatedly (1 to N to
  1) under mixed reads, writes, cursors, prepared transactions and delayed
  object-store GETs. It checks that sequence values, audit writes and
  delivered rows happen exactly once, and that a crash during a change
  recovers every confirmed commit. Done: ThreadSanitizer runs the library
  tests (server, carried state, storage, memory and runtime shards) in CI.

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

**Finish the pull executor (in progress), in this order:**

1. [x] The general executor uses the same pull nodes as retained readers for
   modeled joins. Merge join, `Memoize` and `Unique` pull rows (`997`), and
   `EXPLAIN ANALYZE` counts their work, including semi-joins that make an
   input unique (`1000`, `1002`). The push-based runner is gone. The general
   executor keeps node stores in statement memory so joins of 33 and 130
   relations fit (`972`, `978`).
2. [x] Run supported pulled-up subqueries on retained join nodes. `DECLARE`
   keeps the join's input snapshots and produces rows on `FETCH`. Simple
   queries and paged portals resume semi and anti joins on cold reads.
   Merge sorts and semi-join duplicate elimination use statement scratch
   for their ordering keys (`994` covers the first fetch with a small cursor
   arena). A `WITH` query PostgreSQL runs once pauses between rows on
   retained readers, so a later reader continues it (`1144`). The next step
   covers remaining sort, group and `LATERAL` shapes.
3. [ ] Keep sorts, `HashAggregate` and `LATERAL` bodies as subtrees a
   retained reader can resume. Retained ordered joins keep their input across
   cold waits and use leased sort runs, bounded heaps and incremental batches.
   Modeled `LATERAL` input scans retain their scalar projection, qualification
   and constant bounds for each outer row. This covers sequential scans,
   forward and backward index and index-only scans, and a bitmap of one index.
   Cursor seeks restore each index candidate list with the binding that chose
   it. A bounded scalar `LATERAL` body over `VALUES`, a single row without
   `FROM`, or a materialized `WITH` query keeps its position for the current
   outer row. `WITH` readers share the producer's saved rows, including
   `RETURNING` rows (1163).
   Eligible `LATERAL` bodies keep their own sort, grouping, and join
   readers. A built-in function scan starts once for each outer binding.
   Cold reads preserve the active child's progress. Cursor seeks reopen the
   saved binding and advance to its saved child-row position.
   Grouped joins with a defined output order retain count, integer and
   Boolean transition states. Sorted grouping over a single unordered input
   keeps the sorted rows and folds as requested (1160). Sequential, index,
   index-only and bitmap heap scans, and modeled joins, can feed retained
   hash grouping in PostgreSQL's input order. Eligible aggregates keep one
   set of running values per group, including exact numeric sums and
   squares and copied minima and maxima. Grouping binds checked builtin
   casts in its keys and aggregate inputs before reading rows.
   The reader records numeric inputs and copy sizes where PostgreSQL's
   transition allocations affect bucket and spill order. A simple Query,
   paged portal or declared cursor can open the reader before the scan
   runs and resume after cold input waits. An output sort on the group
   keys preserves the scan's order within each group's transitions
   (1163, 1166, 1167). Hash grouping with scalar `array_agg` or text or
   bytea `string_agg` saves the input rows and folds each group in scan
   order. It feeds the hash memory model the resulting allocations in
   original scan order, including filtered inputs, delimiters and copied
   values. Cursors and materialized `WITH` readers use the resulting hash
   batch order. The spill fixture checks later batches from a table scan and
   rewinds a joined cursor across batches to revisit its first page (1168).
   Stream admission uses the session's settings and shares the folded
   grouping checks with the reader (878, 941, 1168). A join keeps each
   source's presence through its stores and grouping, so a null-extended
   side has neither a whole-row value nor a `tableoid` (1168).
   Group planning tracks those projected inputs and the columns a `HAVING`
   expression reads. Scalar comparisons of aggregate results use
   PostgreSQL's selectivity defaults for expressions without statistics.
   A bounded sort with a known tuple layout
   reclaims the rows its heap discards as it reads them. If the heap outgrows
   its leases, object storage merges its winners with the remaining input.
   An incremental sort
   releases each completed batch before filling the next, with one row of
   lookahead, when no consumer needs to rewind the sort or measure it.
   Sorted grouping returns completed input storage to the plan pool as it
   folds groups. Cursors can scroll over the saved results (1164). When the
   chosen index scan or modeled join already orders the groups, the
   grouping keeps one group's fixed transitions or variable aggregate
   inputs and leaves the next group's first row with the scan. A cursor
   or materialized `WITH` reader can stop before later transitions run
   (1165). A retained candidate lookup that waits counts its repeated
   downloads against the statement's restart bound. Saving the identities
   resets the download history for that scan. General execution keeps its
   history across statement attempts. The retained index scan keeps its read
   position and compares keys in their leases. Long keys need no second copy
   in the reader's arena.
   Other collecting aggregates, custom transitions, other presorted
   sources and other `LATERAL` plans remain open.
   In object-store mode a retained sort past
   `work_mem` or its leases writes external runs, keeps only their handles
   across pauses, and merges them eight at a time, returning the last merge
   one row per call. Each merge keeps its run cursors, blocks, current rows
   and the output it wrote in the sort's leases, so a cold block pauses the
   reader and the next call continues without writing a run twice or
   starting a read over (1149); writing a run reads no block. The check
   for routine handoff skips precomputed group keys and aggregates. When a
   statement neither opens a retained stream nor needs handoff, it keeps
   the general executor's access path, including a covering index that
   supplies its rows in order alongside a read-only scalar subquery.
4. [x] `DECLARE` and PL/pgSQL `OPEN` plan for `cursor_tuple_fraction`;
   `EXPLAIN DECLARE` shows that plan, adding `Materialize` for a scrollable
   cursor when its nodes cannot run backward (`995`). The fixture loads the
   same seed rows in bounded transactions for the 256 KiB forced-spill run.
5. [ ] Run every join on pull nodes and retire the retained reader's
   `JoinState` levels and `MAX_RETAINED_SOURCES` eight-item limit. Depends on
   step 3 so streams and cursors keep pulling rows.

**Other paths that still block or restart:**

- [ ] A wait inside a write in a function called from a query no longer
  restarts the statement.
- [ ] PL/pgSQL cursor reads pause on storage reads throughout routine and
  trigger execution. A grouped `FETCH` and a cursor `FOR` loop in a procedure
  can resume the retained input after a cold read. Their recorded cursor
  movements and earlier statement effects are kept. Blocking opens, locking
  cursors and trigger execution still need a read boundary.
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
- [x] Keep eligible independently sorted, grouped, joined and built-in
  function `LATERAL` inputs in the reader per outer binding. Shared `WITH`
  stores support `RETURNING` rows in scalar `LATERAL` reads (1163) and on
  either side of a retained hash join (1162).
- [x] Keep nested `LATERAL` readers that read both their local input and
  earlier query levels. Resolve closer names before copying outer values.
  Keep eligible expression subqueries that depend on the bound outer row
  and can run once within that binding. Cursor replays read both under the
  opening snapshot.
- [x] Share eligible independent `WITH` producers across nested, sorted,
  grouped and joined `LATERAL` readers. Cursor seeks reopen each reader
  under its saved binding and keep the producer's store and read position.
  Paged readers retain cold producers through storage waits.
- [ ] Keep `LATERAL` bodies with windows, grouping sets, routine calls,
  binding-dependent `WITH` producers, or expression subqueries that need
  a statement-wide slot, the current child input row, or a shared producer.
- [ ] `INSTEAD OF` view rows, DDL, `COPY`, replication apply and deferred
  triggers pause on storage reads.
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
- [ ] Declared cursors read all retained shapes as they fetch. Simple
  read-only materialized `WITH` queries keep the opening snapshot and
  produce rows on demand, including across cold storage waits. Eligible
  ordered `WITH` queries and joins keep a retained sort. Grouped cursors
  keep their transitions and save returned rows for backward fetches
  (1163, 1165–1168). An ordered DISTINCT cursor reads the deduplicated
  output in key order and keeps it for backward fetches (142).
  Materialized producers that call routines or volatile built-ins still
  need a cursor input driver that can hand off their effects.
- [x] Refill a scrollable cursor from saved positions in a retained table,
  literal list, built-in generator or shared `WITH` scan, including eligible
  `UNION ALL` branches. The cursor saves up to 16 positions under its opening
  snapshot and widens their spacing as it advances. Tests count revisited
  rows and reload earlier spill blocks after a cold read (1171).
- [x] Refill windows from checkpoints in retained nested-loop and hash join
  levels. Each checkpoint keeps the bound rows, shared `LATERAL` inputs,
  hash probe and outer join match flags. Cold tests verify that seeking can
  resume inside the join without rereading the outer table from the start.
- [x] Refill cursor windows inside the cost planner's nested loops, including
  parameterized index scans, reusable `Materialize` and `Unique` inputs, and
  sequential `LATERAL` scans. The cursor saves candidates for the current
  outer binding and can reopen a spilled scan at its saved position.
- [x] Save the current probe and match flags of a single-batch hash join,
  and the current and marked rows of a merge join with reusable input
  stores. Tests revisit duplicates, unmatched rows and cold input windows
  after later reads have advanced the join.
- [x] Refill after a `Memoize` hit or miss. A saved hit keeps the unread
  rows even if its cache entry is later evicted. A saved miss continues
  its input for that outer binding.
- [x] Resume a multi-batch hash join with parameter-independent inputs.
  Its cursor saves build order and deferred outer rows once. On a seek it
  restores the saved batch and its match flags without rescanning the inputs
  for earlier batches. Tests use a 64 KiB hash limit and check read counts.
- [x] Keep the contents and next positions of `Materialize`, sorted or
  hashed `Unique`, merge input stores, and hash joins that rebuild for a
  new outer binding. A multi-batch hash position keeps the active table,
  unmatched rows, and pending partitions for its own binding. A bounded
  reserve for larger positions keeps up to four of them per cursor. Tests
  restore earlier batches after later bindings and reuse a live slot.
- [x] Open a simple Query over a cold retained join before its first read.
  This includes the modeled hash, merge and nested-loop plans, sequential
  `LATERAL` inputs and retained join levels over physical, literal and
  builtin generator inputs. Retained sorts and groups over cold unindexed
  tables also open before scanning. Cold-read tests check the first wait,
  another reader's progress and the complete result.
- [x] Keep a chosen Index Scan or Index Only Scan that supplies a simple
  table query's full `ORDER BY`. Simple queries and paged portals keep the
  scan across waits. Scrollable cursors keep the original candidate order
  and apply the written bounds, refilling a window even when the complete
  result exceeds the cursor's fetch buffer (1170, 1172).
- [x] Check written column grants for retained join and indexed scan paths.
  Query analysis checks references before constant folding, subquery pull-up
  and removal of unused subquery output. Scans may decode complete rows when
  the role has grants on the referenced columns, including when a `LATERAL`
  cursor saves its rows (1169).
- [x] Client `COMMIT` and implicit Query and Sync commits retain held cursor
  input and deferred foreign-key checks across pre-publication waits. Finished
  cursors and events are kept, and a canceled or expired commit rolls back
  before staging. Tests hold a real HTTP object read, run a second client,
  check effects and cursor positions, and recover the commit from object storage
  after dropping its reply and local data.
- [ ] Extend pre-publication waits to cursor queries that materialize as a unit,
  SQL run inside cursor expressions, mixed deferred queues and other deferred
  constraint work. Carry the progress through PL/pgSQL transaction control,
  prepared transactions and internal commit callers, including COPY completion.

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

### Implement refused features

**Goal:** applications that use supported PostgreSQL 18 features work
unchanged; anything else fails with an explicit error. These statements fail
with `0A000` (or the code shown) today. A newly found gap goes here or into
[milestone 2](#match-postgresql-at-the-public-interface), or is fixed in the
PR that finds it. The [compatibility guide](docs/postgresql-18-compatibility.md)
describes current behavior.

**Built-in audit**

- [ ] Audit every PostgreSQL 18 built-in function by signature and executed
  behavior, in a checked-in list; a catalog entry is not support. A listed
  built-in that is neither implemented nor an operator, cast or input
  function fails with `0A000` today.
- [ ] Renaming or moving a built-in function changes its catalog entry: every
  built-in name lookup consults a renamed or moved row.
- [ ] `CREATE PUBLICATION ... FOR TABLES IN SCHEMA information_schema`
  (and `ALTER PUBLICATION ... ADD`) fails with `0A000`: publication schema
  membership is stored only for user schemas, so a built-in schema it may
  name needs a stored identity there.

**Joins and plans**

- [ ] Joins of many relations plan in the default statement arena: GEQO
  reclaims each tour's memory (a 150-relation `USING` chain exhausts 32 MiB
  today, `54000`), and equivalence classes past 64 (a chain of more than 64
  left joins) fit.
- [x] Parenthesized and `USING` joins (fixture 1127). A merged column reads
  `buildMergedJoinVar`'s choice, converted to the merged type when the
  query runs (`date` with `timestamp`, `char` with `text`): an inner join's
  side that needs no coercion, a `LEFT` or `RIGHT` join's preserved side, or
  a `FULL` join's `COALESCE`. Its type is `select_common_type`'s (`varchar`
  `FULL JOIN` `text` is `varchar`), its type modifier the sides' shared one,
  and a missing `=` (`json`, `point`, `int` with `text`) fails at parse time
  with its hint. A parenthesized join holding coerced, three-way or nested
  `USING` joins at any depth is spelled out into the join search, and a
  cross-type equality (`int` with `numeric`) hashes its operands cast to
  the type it compares them as: a four-way `FULL` `USING` chain of
  2,000-row tables runs in 0.14 s (over 60 s before), and a nested coerced
  join no longer exhausts the statement arena. `pg_get_viewdef` prints a
  merged column as the column it reads or by its name; a hidden
  `USING ... AS` alias and a hidden nested member report PostgreSQL's
  errors. A member named as a later FROM item, a whole-row reference and
  `USING ... AS` keep the join as a FROM subquery, with the same results.
- [ ] A FROM subquery the planner keeps (a whole-row reference to a
  parenthesized join, `USING ... AS` inside an aliased one, `OFFSET 0`)
  joined to another relation by a cross-type equality runs a nested loop
  where equal types hash: `(pa JOIN pd USING (a)) j JOIN pc USING (a)` read
  as `count(j)`, with `int` and `numeric` keys, takes 0.4 s at 2,000 rows
  each, and `(SELECT a::numeric AS a FROM pa OFFSET 0) j JOIN pc USING (a)`
  1.6 s.
- [x] Numeric, interval and `timetz` keys hash by value (scale-free
  digits, the 30-day-month span, time and zone) where each hashed to one
  constant: a join by `a::numeric` keys of 2,000-row tables takes 28 ms
  (8 s before), and 2,000 inserts checked against a unique numeric index
  0.12 s (1.5 s). Value-index generations written with the old hashes are
  refused as an unsupported format. A join or joined write by text
  expression keys (`a::text = b::text`) hashes them under the collation
  the equality compares by (16 s to 27 ms at 2,000 rows); every collation
  is deterministic, so equal strings hash alike (fixture 1130).
- [x] An `UPDATE ... FROM` or `DELETE ... USING` over tables never analyzed
  hashes its FROM item on expression keys too (`ta.a::text = tb.a::text`,
  `ta.a + 1 = tb.a`, `lower(ta.s) = lower(tb.s)`), as the SELECT hash plan
  does: the FROM side is evaluated once per FROM row and the target side
  once per target row, and the condition still decides each candidate. A
  key that fails to evaluate leaves its row to the condition, which raises
  the error only where the join without a hash would. At 2,000 rows each,
  the text-key `UPDATE` takes 0.18 s (22 s before) and the numeric-key
  `DELETE` 0.13 s (5.9 s) (fixture 1131).
- [ ] Tables are counted only by `ANALYZE`, `VACUUM` and index builds:
  without autovacuum's analyze, `reltuples` stays `-1` and the join search
  plans no join over such a table, which the general executor runs.
  PostgreSQL's autovacuum analyzes a table once 50 rows plus 10% of it have
  changed.
- [x] A `WITH` query inside a subquery reads the columns of the query levels
  around it, materialized, inlined or recursive, in a select list, `WHERE`,
  `EXISTS`, `IN`, `LATERAL`, a nested subquery, `UPDATE` or `DELETE`: it
  runs again for each outer row, as PostgreSQL's CTE plan takes their values
  as parameters. A data-modifying `WITH` query below the top level fails with
  `0A000` at its name after its statement is analysed, and a repeated name is
  reported at the later one (1128).
- [ ] A correlated recursive `WITH` query keeps every outer row's run in the
  statement arena's persistent tail until the statement ends: 5000 outer
  rows of 40-row recursions fail with `54000` (`query result exceeds the
  statement arena`). Each restart must reclaim the previous run's rows, as
  the non-recursive store reuses its own.
- [ ] `ON CONFLICT` inference proves `OR`, `IN` and non-integer ranges in its
  `WHERE` against a partial unique index's predicate, as
  `predicate_implied_by` does.

**Rows, records and routines**

- [x] Row constructors cast to a view's row type; arrays of a table's or
  view's row type (`ARRAY[ROW(1, 'a')::t]`, `'{"(1,a)"}'::v[]`).
- [x] Table and view row types in routine signatures (`CREATE FUNCTION
  f(orders)`), results and `SETOF`; PL/pgSQL variables of a view's row type,
  `%ROWTYPE` and `%TYPE` of a view column.
- [x] PL/pgSQL expressions written with query clauses (`n := count(*) FROM
  t`, `IF x FROM t WHERE ...`) yield their one row's value or NULL, and raise
  PostgreSQL's errors for a second row (`21000`) or another number of
  columns. Assignments, `IF` subqueries, dynamic `EXECUTE`, `EXECUTE ...
  INTO` and `FOR ... IN EXECUTE` read views and `WITH` queries. `r.*` of a
  record variable expands it as `(r).*` does, a star in a query form counts
  the record's or FROM item's columns, and an assignment's analysis errors
  are positioned in the whole assignment.
- [x] Text input of the anonymous `record` type fails with PostgreSQL's
  `0A000` (`input of anonymous composite types is not implemented`),
  positioned at the literal.
- [ ] Built-in relations' row types as named types (`pg_class`,
  `pg_tables` in a column, a cast, a routine signature or `%ROWTYPE`):
  refused with `0A000` today. `DROP TYPE pg_class` and routine lookups by
  such a signature already raise PostgreSQL's errors.
- [ ] A scalar function as a `FROM` item (`FROM t, nextval('s') x`).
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
  constraints to the objects they name, so renaming or moving a named routine
  or type, or renaming an enum value they cast to, works.
- [ ] Renaming a column a rule action names without `NEW.`/`OLD.`.
- [ ] Deparse subqueries, named-argument calls, `$n` and array constructors in
  stored expressions; non-`SELECT` statements of `BEGIN ATOMIC` bodies; policy
  expressions; rule actions with data-modifying `WITH`; `FROM` functions with
  column definition lists beyond `json[b]_to_record[set]`.
- [ ] `ALTER COLUMN ... TYPE` of columns that views, rules, trigger `WHEN`
  conditions, policies, SQL-standard bodies or stored writes read.
- [x] Cascading drops of a table, view or composite type whose row type
  another column, attribute or domain uses, naming each dependent as
  PostgreSQL does (with its schema when the search path does not find it);
  `DROP SCHEMA ... CASCADE` drops nested composites whole. `DROP TYPE` and
  `DROP DOMAIN` take any type name (`int[]`, `pg_class`) and raise
  PostgreSQL's errors for built-in, array and row types.
- [x] `ALTER TYPE` attribute commands take `CASCADE` or `RESTRICT` and form
  comma-separated lists, run as PostgreSQL runs them (drops, then type
  changes, then additions); their errors match PostgreSQL's.
- [x] Relations named in `pg_catalog` must exist there (`pg_catalog.nope` is
  missing, not a built-in relation), and a three-part `FROM` name reports the
  cross-database reference before a later missing relation.
- [ ] `ALTER TYPE ... ALTER ATTRIBUTE ... TYPE` of a composite that views,
  rules or `BEGIN ATOMIC` bodies use, and attribute commands with `CASCADE`
  reaching typed tables (`CREATE TABLE t OF c`): refused with `0A000` today.
- [ ] Partition keys that are expressions or carry `COLLATE`; `HASH` keys of
  other types.
- [ ] `CHECK ... NO INHERIT`; exclusion element operator class options.
- [ ] `COPY FROM` into a view with an `INSTEAD OF INSERT` trigger; a refused
  `COPY FROM` into a view or sequence validates its options first.
- [ ] `COPY` to or from a server file or program, `COPY ... FREEZE`, and
  `ENCODING` other than UTF8: implement, or record each as an architecture
  boundary in the compatibility guide.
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
- [ ] information_schema views pos3ql lists in the catalogs but does not read
  (`0A000`): `attributes`, `character_sets`,
  `check_constraint_routine_usage`, `column_column_usage`,
  `data_type_privileges`, `element_types`, `role_udt_grants`,
  `routine_column_usage`, `routine_routine_usage`, `routine_sequence_usage`,
  `routine_table_usage`, `transforms`, `triggered_update_columns`, `triggers`,
  `udt_privileges`, `user_defined_types`, `view_routine_usage` and the five
  `_pg_foreign_*`/`_pg_user_mappings` views.
- [x] `ANALYZE VERBOSE` and `VACUUM VERBOSE` report each table, its TOAST
  table and its inheritance tree in PostgreSQL's order and layout with
  pos3ql's own figures; `VACUUM` vacuums and then analyzes one table at a
  time, as PostgreSQL does, and warns that `VACUUM ONLY` of a partitioned
  table has no effect. Fixture 1116; option validation and table selection
  are covered by `1013` and `1015`.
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

### Share fixed capacity by demand

**Goal:** fixed startup pools of memory and disk follow current demand instead
of private per-table reservations. [Architecture](docs/architecture.md#shared-memory-pools)
lists the shared pools today.

- [x] A write that exhausts `memtable_bytes` waits for the checkpoint to
  publish and release saved row bytes before retrying. The cleanup can evict
  saved rows even when the heap was less than half full before a wide write.
  Inserts, COPY, partition moves, large-object writes and logical replication
  apply preserve newly reserved row identities through storage, so they skip
  object reads for those identities.

**Remaining:**

- [ ] A transaction writes more rows than `row_overlay_slots`, `txn_rows` or
  `table_metadata_leases` hold: its uncommitted rows and prepared index keys
  move out of memory (a 10,000-row `INSERT` fails with `54000` under the
  8,192 defaults today, as no checkpoint can free its own rows).
- [ ] Local mode (`object_store = off`) saves checkpointed rows outside
  memory, so its tables together can hold more rows than
  `row_overlay_slots`.
- [ ] A write that cannot pause (`COPY FROM`, a statement after its first
  unreplayable effect) waits for a checkpoint when `row_overlay_slots` or
  `row_history_slots` are exhausted, without a restart (`54000` today).
- [ ] Reserve forward progress for commit, rollback, required reads and
  maintenance; reclaim in bounded steps; report pinned capacity and named
  exhaustion; reserve replacements before effects (if analyzing `orders`
  cannot reserve statistics space, the old statistics stay usable).
- [ ] Reduce the remaining catalog reservations from measured component
  costs.
- [ ] Prepared statement text draws on a shared pool instead of a fixed
  `prepared_bytes` slot each: a SQL `PREPARE` keeps its whole query string,
  as `pg_prepared_statements.statement` shows it, so one simple-query string
  over the slot (8 KiB by default) that contains a `PREPARE` fails with
  `54000` today. Until then the differential capacity config sizes every
  slot for the 65,535-parameter `PREPARE` query string (1,114,262 bytes).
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

**Done when:** total reserved memory is unchanged, capacity is conserved, no
runtime heap growth occurs, release after errors is safe, and the
measurement matrix supports any claimed embedded minimum.

### Plan queries for object storage

**Goal:** the planner chooses plans by what reads cost on pos3ql's storage
tiers (resident rows, block cache, disk cache, object storage), not by
PostgreSQL's disk-page costs. It keeps PostgreSQL's join search and
statistics as machinery. Figures come from the
[deployment baseline](#measure-a-first-deployment-baseline).

**Remaining:**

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

### Qualify production deployment

**Goal:** a user can choose hardware and trust failover from published
evidence.

**Remaining:**

- [ ] A documented, tested replacement procedure from object storage that
  reroutes clients.
- [ ] Extend the baseline to useful data sizes, joins, large catalogs,
  maintenance, several workers and worker-count changes, logical replicas,
  delays, recovery and multi-host failover with real client routing.
- [ ] Run each scenario repeatedly on pinned hardware with independent object
  storage and both PostgreSQL controls.

**Done when:** published measurements support stated sizes, transaction rates,
bandwidth and failover times. Calculated estimates and theoretical address
limits do not count.

## Upkeep

- [ ] The two macOS arm64 library test suites each peak within about 0.1 GB
  of the hosted runner's 7 GB; split them further (for example storage and
  checkpoint units apart from SQL units) before the next large addition. See
  [CONTRIBUTING](CONTRIBUTING.md#time-budget-and-sharding).

## After the finish line

This milestone is non-blocking: it is not part of the finish-line conditions
and nothing else depends on it. It needs measurements that do not exist yet,
so it starts after the baseline and capacity sharing.

### Adapt batching and layout with feedback control

**Goal:** inside fixed limits, pos3ql adjusts batch sizes, admission and future
data layout to the observed workload with measured feedback control. The
[resource design](docs/adaptive-resources.md) holds the proposal.

**Remaining:**

- [ ] Adjust active windows, lease ownership and batch sizes inside the fixed
  request slots, arenas and disk limits; bound queue delay and bytes; protect
  demand reads, commit publication and required maintenance before read-ahead
  or duplicate requests.
- [ ] Compare simple feedback, proportional-integral (PI) and
  proportional-integral-derivative (PID) controllers, each with an explicit
  policy, ceilings, minimum progress, sample interval and count, and maximum
  batch delay and bytes; clamp changes, filter noisy samples, avoid repeated
  reversals and stop integral error from accumulating when owned capacity
  cannot be reclaimed (anti-windup). Choose from measurements.
- [ ] Choose row or column output, and ranged or whole-object reads, from
  measured column demand, reuse, update rate and rewrite cost, without
  rewriting layout after short bursts.

**Done when:** fixed and adaptive policies are compared at equal resources on
MinIO and SeaweedFS against both PostgreSQL controls, across idle, burst,
sustained and cooling traffic, point and scan mixes, bulk writes, delays,
failures, cancellation, long readers and maintenance pressure, reporting
latency distributions, throughput, requests and bytes, useful prefetch, cache
and pinned usage, fairness and controller settling time; correctness, durable
order and startup limits hold throughout.

## Working rules

[AGENTS.md](AGENTS.md) holds the engineering and change rules and
[CONTRIBUTING.md](CONTRIBUTING.md) the verification gates.
