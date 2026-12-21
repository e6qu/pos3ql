# Query planning and EXPLAIN

Use this guide to see which plan pos3ql runs for a query and what its
`EXPLAIN` output means. A *plan* is the tree of steps (scans, joins, sorts,
aggregates) the planner chooses from its cost estimates.

Plans are pos3ql's own. Its planner ports much of PostgreSQL 18's (the
functions named below), from the statistics `ANALYZE` gathers, so it often
chooses the plan PostgreSQL would; where it does not, it plans for object
storage. `EXPLAIN` prints the plan pos3ql runs in PostgreSQL's format: the
same node and field names, text layout and `JSON`, `XML` and `YAML`
structure, with pos3ql's own costs, row estimates, timings, buffer counts,
memory and sort figures. For example, with `SET min_parallel_table_scan_size
= 0` PostgreSQL may plan a `Gather` for `SELECT * FROM t`; pos3ql prints the
`Seq Scan on t` it runs.

What pos3ql matches is the [public interface](../PLAN.md#the-public-interface):
a query returns the rows PostgreSQL's would, and `EXPLAIN` accepts the same
options and reports the same errors. Row order where SQL leaves it unspecified
(without `ORDER BY`, among rows with equal sort keys, or the rows a `LIMIT`
without `ORDER BY` keeps), plan shape and every `EXPLAIN` figure are not part
of it. Do not depend on a query returning rows in a particular order unless
its `ORDER BY` decides it.

**User example:** after `ANALYZE orders`, `SELECT * FROM orders WHERE
customer = 17 OR id = 5` can read a bitmap heap scan over a `BitmapOr` of two
bitmap index scans, as PostgreSQL's would, and returns the same rows in an
order of pos3ql's choosing.

Fixture numbers below refer to `tests/external/differential_exact/`, which
compares results, errors and `EXPLAIN`'s format with PostgreSQL 18.6; pos3ql's
plans and figures are covered by its planner tests. PostgreSQL function names
identify the ported code.

## Scans of one table

A query reading one table, and the scan of an `UPDATE`'s or `DELETE`'s target,
choose a sequential, index, index-only or bitmap heap scan by PostgreSQL's
costs (`cost_index` with `btcostestimate`, `cost_bitmap_heap_scan` over
`choose_bitmap_and` and `generate_bitmap_or_paths`, `cost_seqscan`, `add_path`
with pathkeys, `cost_sort` and `cost_incremental_sort` under `ORDER BY`,
`create_limit_path` under `LIMIT`) and return rows in that scan's order: an
index scan by key (backward for a reverse order), a bitmap heap or sequential
scan in pos3ql's storage order (`691`, `692`, `720`-`723`). Constraint
validation, index builds, `VACUUM` and `ANALYZE` read rows in a sequential
scan's order, and an error naming a row position counts in that order.

The model covers:

- B-tree indexes of one or several columns, descending keys, `NULLS FIRST`,
  `INCLUDE` columns, boundary conditions and skip arrays.
- Expression indexes: `ANALYZE` gathers each index expression's statistics
  (`compute_index_stats`), `pg_stats` shows them under the index's name, and a
  condition or `ORDER BY` on the expression uses the index (`730`).
- Partial indexes whose predicate the conditions imply (`predicate_implied_by`
  for comparisons with constants, NULL tests, `IN` lists and their `AND` and
  `OR`).
- Comparisons with constants, `IN`/`NOT IN` lists, `op ANY (array)`, NULL
  tests, boolean columns tested alone, and `OR`s of these; `BitmapAnd` and
  `BitmapOr`.
- Pattern conditions under `C` (`752`): `LIKE` (its `ESCAPE` folded through
  `like_escape`), `ILIKE` (prefix up to a letter), regular expressions (`~`,
  `~*`, prefix from `pg_regprefix`) and `starts_with` bound an index by their
  prefix, non-ASCII too (`make_greater_string`), with `patternsel`'s
  selectivity. A `varchar` column cast to `text` is the column (`731`).
  Pattern classes (`text_pattern_ops`, `varchar_pattern_ops`,
  `bpchar_pattern_ops`) serve `=` and the `~<~` family only.
- Conditions on an expression no index holds take PostgreSQL's defaults
  (`753`): equality `1/DEFAULT_NUM_DISTINCT` (a boolean's 1/2), inequality
  `DEFAULT_INEQ_SEL`, two bounds `DEFAULT_RANGE_INEQ_SEL`, a NULL test
  `DEFAULT_UNK_SEL`, a boolean function a third. `X = X` becomes `X IS NOT
  NULL`, and `NOT` of a comparison, pattern, `IN` list, null test, `AND` or
  `OR` folds to its negation (`negate_clause`, `834`).
- Comparisons with an InitPlan's output (`var_eq_non_const`) or a stable
  expression estimated from its planning-time value
  (`estimate_expression_value`, charged once by `index_other_operands_eval_cost`,
  `783`).
- Cast costs: a built-in's argument of another type is charged its cast
  function unless binary coercible; integer cross-type and `real`/`double
  precision` operators cast nothing; `real` against an integer or `numeric`
  takes the `real`-`double precision` operator (`796`).
- The target list's width and evaluation cost
  (`apply_scanjoin_target_to_paths`).
- `min` and `max` of a column as `preprocess_minmax_aggregates` InitPlans over
  an ordered index scan (`791`, `795`, also in subqueries, `942`).
- Aggregation costed as `cost_agg` (`790`): transition and final functions from
  PostgreSQL 18.6's `pg_aggregate`, shared states (`find_compatible_trans`), a
  `GroupAggregate` over a sort weighed against a `HashAggregate` with its spill
  model (`hash_agg_entry_size`, `hash_agg_set_limits`, `Planned Partitions`),
  index-ordered groupings with keys reordered to the index
  (`get_useful_group_keys_orderings`, `905`), `HAVING` costs and default
  selectivities, and `LIMIT`/`OFFSET` via `adjust_limit_rows_costs` (`821`).
  A `GroupAggregate`'s input sort holds the keys and the columns its
  aggregates read (`make_group_input_target`) and spills under `work_mem`
  as `tuplesort` does; a limit over an `ORDER BY` of its keys stops it early,
  and `Rows Removed by Filter` counts only the groups `HAVING` removed before
  it stopped (`965`). A grouping whose keys all conditions fix is refused.
- Grouping sets arranged as PostgreSQL does (`extract_rollup_sets`,
  `reorder_grouping_sets`, `DiscreteKnapsack`, `MixedAggregate`), with
  PostgreSQL's costs over one table (`802`).
- A `LIMIT` over a sorted grouping stops at the first row of the group after
  the last one taken (`941`).

Statistics objects (`CREATE STATISTICS`) are built over a sample as
`statext_ndistinct_build`, `statext_dependencies_build` and
`statext_mcv_build` do (`801`): every row of a table up to `300 *` the
statistics target, else a reservoir sample; values wider than 1,024 bytes are
left out of MCV lists and dependencies. An MCV list holds at most 100 items,
each item's values at most 128 bytes of text (`54000` beyond); an expression's
distribution at most 16 KiB per statistic (a named error beyond). The
single-table planner applies them as `statext_clauselist_selectivity` does
(`896`, `897`, `899`-`901`). Join estimates do not use them yet.

SQL functions whose body is one expression are inlined before planning
(`inline_function`), under PostgreSQL's conditions, with errors reported
`during inlining`; variadic, polymorphic and subquery cases follow (`890`,
`892`-`894`). Set-returning SQL functions in `FROM` that are neither strict
nor volatile become subqueries (`inline_set_returning_function`). A `Function
Scan` costs as `cost_functionscan`, with `generate_series` and `unnest` rows
from their support functions.

Partitioned tables and inheritance trees read alone, or written by an
`UPDATE` or `DELETE` that joins nothing, are planned member by member
(`set_append_rel_pathlist`, `750`, `751`): an `Append`, an ordered `Append`
(`partitions_are_ordered`) or a `Merge Append`. A member whose path reads an
index seeks it with the query's conditions and counts an index scan in its
statistics (`964`). Pruning follows `partprune.c`
and constraint exclusion; constants and custom plan arguments prune at
planning, generic plan arguments and stable functions at executor startup
(`Subplans Removed`), and execution prunes with every value it knows
(`600`-`604`, `610`-`614`). `ANALYZE` of a parent records inherited statistics
from a sample of the tree; a partitioned table's `reltuples` counts its
partitions and its `relpages` is -1. Foreign members are not sampled.

Maintenance operations (`CREATE INDEX`, index builds of `ALTER TABLE`,
`REINDEX`, `ANALYZE`, materialized view population) evaluate under the search
path `pg_catalog, pg_temp`, as PostgreSQL's `RestrictSearchPath` does (`754`).

### Page counts the costs read

PostgreSQL's cost formulas read page counts. pos3ql stores no 8 kB pages, so
it estimates them, and `pg_class.relpages` reports the same estimates:

- A table's pages: its rows as heap tuples (a 23-byte header, a null bitmap,
  aligned values) packed into 8 kB pages, at most 291 to a page. `VACUUM`
  and `ANALYZE` count them; pages stay all-visible after `VACUUM` until an
  update, delete or insert.
- A btree's pages: its entries, each at the size `index_form_tuple` gives
  it, packed into leaves filled to the index's `fillfactor` (90 by default),
  one level above per page of pivots of average entry size until a single
  root, and a metapage. `CREATE INDEX`, `REINDEX`, `VACUUM` and `ANALYZE`
  estimate it; its `reltuples` is the entries they count. An index of
  another access method has pages only while its table is empty.

For example, an `int4` btree of 6,000 rows estimates 17 leaves, a root and a
metapage: 19 pages. These figures are pos3ql's own: PostgreSQL's page splits,
posting lists and free space make its real files differ.

## Joins

A `SELECT` of plain columns from analyzed local tables without row security
is prepared and planned as PostgreSQL 18 does: `reduce_outer_joins` (a left
join whose `WHERE` tests a compared column `IS NULL` becomes an anti join),
`deconstruct_jointree`, equivalence classes, `standard_join_search` with
`add_paths_to_joinrel`'s merge, nested-loop and hash paths, `costsize.c`'s
join costs and `eqjoinsel` over most common values. Execution runs the chosen
plan. Covered:

- Inner, cross, left, right, full, semi and anti joins; outer join order
  limits (`join_is_legal`); `eqjoinsel_semi`; join filters cheapest first;
  unmatched rows as `ExecNestLoop`, `ExecHashJoin` and `ExecMergeJoin` return
  them (`844`-`847`).
- Index and bitmap paths per relation, parameterized scans of join clauses
  (`consider_index_join_clauses`, `get_loop_count`), unique inner relations
  (`innerrel_is_unique`), `Memoize` (`cost_memoize_rescan`, hits, misses and
  memory as `ExecMemoize` counts them), star-schema parameterization, foreign
  key join selectivity (`844`, `849`, `850`).
- Constants propagated through classes (`845`, `853`, `872`, `876`, `877`);
  an equality of two columns of one relation joins their classes, as
  `process_equivalence` does, so the join clause a class derives names the
  members PostgreSQL's does, and a column compared with an expression of its
  own relation's columns (`b = a - 1`) takes the operator's default
  selectivity, as no side is a pseudoconstant (`976`);
  `remove_useless_joins` (`851`); `remove_useless_self_joins`, which merges
  two scans of one table joined on a unique key into one scan whose filter
  holds both scans' conditions and `IS NOT NULL` of each joined column not
  declared `NOT NULL` (`976`); such a join whose scans an expression class
  member or a subquery reads keeps both scans, as pos3ql runs it;
  inequality and `OR` join conditions
  (`neqjoinsel`, `clauselist_selectivity_or`, `852`), also comparing one
  relation's column or expression with another's (`a.v <> b.id % 7`,
  `a.v < b.id * 2`: `neqjoinsel` over the expression's default distinct
  count, `scalarltjoinsel`), whose outer side keys a `Memoize` (`1001`);
  `extract_restriction_or_clauses` (`883`); cross-type integer and float keys
  (`882`), and other cross-type equalities hashed by their operands cast to
  the type they compare as (`int` with `numeric`, `date` with `timestamp`,
  `1127`).
- `EXISTS`, `NOT EXISTS`, `IN` and `ANY` subqueries pulled up as semi and anti
  joins, unique-ified (`create_unique_path`) or made inner joins
  (`reduce_unique_semijoins`, `847`, `873`).
- `USING` and `NATURAL` joins (`848`), whose merged column is PostgreSQL's join
  alias variable (`buildMergedJoinVar`: an inner join's side that needs no
  coercion, a left or right join's preserved side, a full join's `COALESCE`,
  each converted to the merged type, `972`, `1127`); parenthesized and
  aliased joins, nested at any depth, read into one search (`884`, `934`,
  `937`, `946`, `947`, `951`, `975`, `1127`).
- A full join's merged column (or a two-argument `COALESCE` of its compared
  columns in written order) equated with a constant equates each side instead
  (`reconsider_full_join_clause`, `888`, `975`); any other `COALESCE` stays a
  join filter.
- Expressions of one or several relations as class members: hashed, merged,
  `Memoize` keys, parameterized index scans, sort keys (`932`, `933`).
- `ORDER BY` and constant `LIMIT`/`OFFSET` brought into the search
  (`grouping_planner` pathkeys, `create_ordered_paths`, `870`); merge joins
  descending or with NULLs first (`874`); `Incremental Sort` batches and
  counters (`875`).
- Grouping, `DISTINCT` and aggregates over joins (`add_paths_to_grouping_rel`,
  `878`-`881`, `887`, `946`) and windows (`create_window_paths`, `886`,
  `935`).
- `EXPLAIN VERBOSE` target lists as `createplan.c` builds them (`930`).
- Row estimates as doubles clamped at `MAXIMUM_ROWCOUNT` (1e100), so GEQO
  plans huge cross products.
- A parameterized scan's filter testing a subplan costs `cost_subplan` (`950`),
  and a correlated scalar subquery in a select list costs its subplan per row,
  its outer columns parameters of unknown value (`PARAM_EXEC`, `977`).
- A `LATERAL` subquery of one table that PostgreSQL keeps as a subquery
  (aggregates without `GROUP BY`, `ORDER BY`, `LIMIT`), reading earlier tables'
  columns in its `WHERE` or projection, can run on the right of an inner or
  left join. When the enclosing select list reads all its columns in order,
  the planner sizes the subquery from its own plan (`set_subquery_pathlist`).
  Its one path takes values from the tables it reads and runs inside nested loops
  (`join_is_legal`'s lateral rules), under a `Memoize` keyed by those columns
  in binary mode when the cache pays (`paraminfo_get_equal_hashops`), with
  `Hits`, `Misses`, `Evictions`, `Overflows` and `Memory Usage` as
  `ExecMemoize` counts them (`977`). Other `LATERAL` subqueries run pos3ql's
  own join order, which `EXPLAIN` prints with pos3ql's own costs.

Hash joins build on the first outer row, return matches in bucket-chain order
(re-chained as `ExecHashIncreaseNumBuckets` does), keep a one-batch table
across rescans, and split a build larger than `work_mem` times
`hash_mem_multiplier` into batches with skew buckets as PostgreSQL does
(`842`, `843`, `854`). Batched keys hash with `hashint2`, `hashint4`,
`hashint8`, `hashtext` and `hashchar`; other key types (`numeric`) keep the
search out of such joins. Merge joins sort with PostgreSQL's quicksort and
mark and restore a `Materialize`'s position; a merge join reads an index scan
in order as far as it fetches (`945`).

**Capacities.** The startup setting `max_join_relations` (2 to 255, default
128) sets how many relations one query's search plans; a query of more fails
with `54000` naming the setting, where PostgreSQL would plan it. Each
relation of the setting adds two conditions to the query's capacity (256 at
the default). The search also holds 64 equivalence classes of up to 255
members, 32 clauses of one join and 65,535 clauses; past any of them a query
fails with `54000` naming the capacity. Everything else it holds per
relation, join tree node, condition or join parameter (an indexed
relation's columns equated with other relations') is sized by the query and
taken from the statement arena (`sql_arena_bytes`), which a query too large
for it exhausts with `54000`. `EXPLAIN` of a 64-relation `USING` chain takes
about 4 MB of the arena and a 128-relation chain's GEQO search about 8 MB;
the GEQO search keeps memory per tour it evaluates, so at the default 32 MiB
arena a 140-relation chain plans (`978`) and a 150-relation one fails with
`54000`. A chain of left joins holds one equivalence class per join clause,
so more than 64 of them fail with `54000`. The genetic search's pool,
`(500 + 2) * (max_join_relations + 1)` four-byte genes plus an edge table
(about 260 KB at the default, 520 KB at 255), is reserved at startup and
shared by the server's connections one search at a time.

**Outside the search** (never-analyzed tables, row locks, and the shapes
listed in [PLAN.md](../PLAN.md#plan-queries-for-object-storage)), pos3ql
runs its own join order: FROM order, or selectivity order for comma lists; two
items joined by equalities hash the second (`811`); later items join in
nested loops. `EXPLAIN` prints the tree pos3ql runs, with pos3ql's own costs
(`810`). A query of analyzed tables reading a shape the search cannot plan (a
full join's merged column, a `USING` join beside a parenthesized one, or a
shape the search explicitly rejects) fails with `0A000`. The existing
`EXPLAIN` paths still
handle joins with features such as row locking, grouping sets, and
subplans (`475`, `802`, `474`).

An `UPDATE ... FROM` or `DELETE ... USING` of one plain analyzed FROM table
without an index on the columns its conditions read runs the hash join or
nested loop the costs pick, changing rows in the join's order, which
triggers and `RETURNING` see (`670`-`672`, `740`, `798`). PostgreSQL
estimates a table from its current size on disk, so its choice can differ
from pos3ql's after rolled-back or deleted rows. Into a partitioned table it joins over the pruned `Append`
(`630`, `671`).

A `MERGE` joins its target and source as PostgreSQL plans relations with
statistics (`631`, `651`-`653`): a hash join building on the smaller relation,
or a nested loop over a `Materialize` without an equality; a join keeping both
sides without an equality fails as PostgreSQL's full join does (`0A000`).

`EXPLAIN` of any other `MERGE` prints the join pos3ql's executor runs, as
`Merge on` the relation written:

- Without statistics for both relations, a nested loop over the source's rows
  rescans a `Materialize` copy of the target's, or over the target's rows when
  only `WHEN NOT MATCHED BY SOURCE` keeps unmatched rows.
- A source other than a stored table or `VALUES` list (a subquery, function,
  `WITH` query, join, view, or a table with row security or inheritance
  children) prints the plan of the query that reads its rows.
- A view's base table prints under its own name, filtered by the views'
  conditions; a view written by `INSTEAD OF` triggers prints the view's query
  as the inner relation of a nested loop over the source. When that loop
  keeps the view's unmatched rows it prints as `Nested Loop Right Join` or
  `Nested Loop Full Join`, names PostgreSQL's planner never chooses.
- `ONLY` a partitioned table, or a pruning that keeps no member, reads a
  `Result` with `One-Time Filter: false` as the target.
- A target with a foreign member fails as PostgreSQL does: `cannot execute
  MERGE on relation "..."` (`0A000`).

For example, `EXPLAIN (COSTS OFF) MERGE INTO t USING generate_series(1, 3)
s(a) ON t.a = s.a WHEN MATCHED THEN DELETE` prints a `Nested Loop` with
`Join Filter: (t.a = s.a)` over `Function Scan on generate_series s` and a
`Materialize` of `Seq Scan on t`.

### Pull-based join executor

The [executor and worker bundle](../PLAN.md#release-roadmap) tracks the
remaining join paths and the checks for retiring the separate retained join
reader.

A plan the search chooses runs as **pull nodes**: scans, nested loops
(inner, left, semi and anti), hash joins and merge joins (every join type),
`Materialize`, `Memoize`, `Unique` and the scan of a `LATERAL` item
(`src/sql/query/join_exec/pull.rs`). A result stream or cursor reads the
plan a row at a time, including sequential, index, index-only and single-index
bitmap `LATERAL` scans with scalar projections and constant `LIMIT` or
`OFFSET`. Prefix and range probes of a B-tree use its published index
generation when the reader's snapshot can see it. After a storage wait the
reader continues at the node and row that waited. Retained sorts store input in
`plan_build_bytes` leases and use the tuplesort routines for in-memory sorts,
run merges, top-N selection and incremental batches. Joined `count` groups
with integer or Boolean keys can use the planned `HashAggregate` output
order. The join's node records and saved input draw from the same pool.
Exhaustion raises `54000` when no other execution path can serve the query.

Wide predicates are walked before classifying each expression's operator,
cast or routine. The catalog lookup scratch is used only after the child
walk returns. Previously each recursive level reserved that scratch, so
the 129 `WHERE` conditions in fixture `978_joins_past_128_relations.sql`
overflowed the worker stack during `SELECT` even though `EXPLAIN` completed.
The saved-file scan slots also stopped at 64 with one query workspace.
Startup now reserves scan slots per workspace from `max_join_relations`,
with a floor of 64 for other scans. Point reads reserve their own slots.
The differential and forced-spill runs compare the fixture's rows with
PostgreSQL.

A retained nested loop can give a `LATERAL` body its own reader when the
body sorts, groups or joins eligible inputs. It also retains built-in function
scans with arguments from the outer row, such as
`CROSS JOIN LATERAL generate_series(1, orders.quantity)`. Each binding
keeps its reader through storage waits and releases its working memory when
the loop advances to the next binding.
Nested `LATERAL` readers preserve references to closer query levels and
copy the values of outer columns when their binding becomes available.
An eligible expression subquery whose inputs are fixed by that binding
runs when its result is first needed and keeps that result for the binding.
Eligible read-only `WITH` producers independent of the outer row have one
store for the statement. A sorted or grouped `LATERAL` child can read it
with its own position, including when a second child reads the same store.

The general executor (any other statement, `EXPLAIN ANALYZE` among them)
reads the same nodes. Its consumers keep the rows they are passed, so no
row is released there: stored rows stay bound as they were read rather
than encoded, nodes keep their stores and hash tables in the statement's
memory instead of `plan_build_bytes` leases (so a plan of 130 joined
relations needs no lease per node), only the paths the plan runs get a
record, a `Materialize` reads its input only as far as a loop
fetches (`ExecMaterial`), and a `LATERAL` item runs its subquery whole for
each outer row. Under `EXPLAIN ANALYZE` each node counts its loops, rows
and the rows its join conditions remove; a loop opens at a node's first
read and closes when it ends, is rescanned or the statement stops reading.
A `Hash` counts its builds and tables, a merge join's sorts and its
`Materialize` count what each execution fetched, and a `Memoize` reports
its hits, misses, evictions and memory (`1000`). A storage wait in the
general executor restarts the statement.

- A scan node holds its sequential cursor or its index path's candidates,
  its filter, the chosen path's counts and its `LIMIT` stop, and reads each
  row under the snapshot captured when it opened. A rescan finds the
  candidates for the new outer row in the node's own storage, which grows to
  at most twice the most candidates one execution found.
- A `Materialize` keeps its input's rows encoded in
  `plan_build_bytes` leases and reads them again at each rescan.
- A hash join keeps its table there too: inner rows and the outer rows it
  saves to later batches are encoded in its store, and its skew buckets,
  chunks, batch files and match flags are leased lists, so its buckets and
  batches grow as `ExecHashJoin`'s do. A batch's saved outer rows hold only
  the query's relations and are read in place (`979`); a one-batch table is
  probed again at a rescan.
- A merge join runs `ExecMergeJoin`'s states one row per call. An outer
  input already in merge order (an index scan) is read as the join advances;
  a sorted input is read whole at its first fetch and ordered by
  PostgreSQL's tuplesort comparison. The inner input is always kept in the
  node's store, sorted or in its own order, so marking and restoring a
  position is an index into it.
- A `Memoize` keeps each entry's key and rows encoded in leases, finds
  entries through its own hash table and evicts the least recently used ones
  when the entries and rows PostgreSQL would count exceed `hash_mem`
  (`work_mem` times `hash_mem_multiplier`), as `cache_reduce_memory` does; an
  entry a semi join left unfinished is read again at its next lookup. Dead
  bytes are reclaimed by copying the live entries once they outweigh them.
- A sorted or hashed `Unique` reads its input into the node's store and
  returns the first row of each run or group in its sort's or hash table's
  order.
- Ordering a store decodes one row at a time to extract the sort keys.
  It orders those keys together in the statement workspace. A retained reader
  keeps the resulting order in a lease and releases the scratch before it
  returns a row. Keys that exceed the statement workspace fail with `54000`.
- No node keeps a `Storage` or `Arena` reference between calls: each call
  passes them, and a reader's type does not carry the storage borrow, so the
  compiler rejects a node that would keep one.

Every join the model plans has keys whose type `datum_hash` hashes: a join
clause over any other type is outside the model. Under `EXPLAIN ANALYZE`
a semi join's unique-ified relation reports its `HashAggregate`'s batches
and memory or its `Sort`'s method and memory, and a merge join's inner
index scan read in part counts the rows its filter removed before each row
the join fetched (`1002`). A `LATERAL` subquery the join stops reading early
counts every row pos3ql read from it. Joins outside the search run in the
retained reader's own
nested-loop and hash levels, in FROM order, up to eight items. A shape the
search does not model (a scan it cannot plan, an outer join order, a
self-join removal it cannot apply, a parenthesized or full `USING` join it
does not read) never fails the query: it runs there, and `EXPLAIN` prints
that join.
[PLAN.md](../PLAN.md#pause-and-resume-the-remaining-paths) lists the work
that moves every plan onto pull nodes.

## Sorting, hashing and memory figures

The memory and disk figures `EXPLAIN ANALYZE` prints for sorts, hash tables,
stores and windows are pos3ql's own. pos3ql computes them with a model of
PostgreSQL's allocations, so they are often close to PostgreSQL's, and the
same model decides when a sort or hash aggregate is charged past `work_mem`.

Every sort that orders rows the client sees charges tuples at PostgreSQL's
size as they arrive (`915`-`921`), and a limit directly above bounds a heap.
`EXPLAIN ANALYZE` prints a `Sort Method` (`quicksort`, `top-N heapsort`,
`external merge`) with its `Memory` or `Disk`. Rows with equal sort keys come
out in an order of pos3ql's choosing.
A sort under a limit takes its rows as they arrive (`980`): once it forms
its bounded heap it keeps only the rows the limit returns, in two
`plan_build_bytes` leases (`54000` naming the setting when they fill), so
`ORDER BY ... LIMIT n` over a join of any size holds `n` rows; a row whose
sort keys are not less than the heap's greatest row's is dropped before it
is encoded, as PostgreSQL frees it. A sort without a limit holds every row
in the statement arena.
Values are charged at PostgreSQL's sizes, including `jsonb`
(`convertToJsonb`), arrays, records, ranges, multiranges, `tsquery` and
`jsonpath`; `pg_column_size` reports the same (`919`). A value with no size
here fails with `0A000`. `jsonb` orders as `compareJsonbContainers` does.
With an object store attached, a sort past its memory runs in the external
sorter. A retained reader's sort (a result stream, paged portal or driven
write) keeps its rows in leases up to `work_mem`, then writes them as
external runs and merges them back one row per call, pausing on uncached
blocks and continuing each merge where it stopped ([architecture](architecture.md#retained-plan-tree)).

A `HashAggregate` runs as `nodeAgg.c` does (`926`): past the memory or group
limit it spills new groups to a power of two of partitions, estimated by a
5-bit hyperloglog, read back last first. Partitions are a port of
`logtape.c`'s block allocation, run over PostgreSQL's tuple lengths (for
`Disk Usage`) and over pos3ql's rows in 8 kB blocks leased from
`plan_build_bytes` (`54000` when the pool is full). Groups come back in the
order `ExecAgg` walks its `simplehash` table, each key hashed by its type's
default hash function (`881`, `922`, `924`); an enum key hashes its `pg_enum`
OID as `hashenum` does, but those OIDs come from pos3ql's own identity band
(`925` sorts its groups). `Batches`, `Memory Usage` and `Disk Usage` follow
`hash_agg_update_metrics` for one to seven grouping columns.

The transition values count as PostgreSQL's transition functions allocate
them in `aset.c`'s chunks and freelists (`963`): `min` and `max` of `text`,
`character`, `bytea`, `inet`, `numeric`, `interval`, `time with time zone`
and `tid` keep a copy of the value they return; `sum`, `avg` and the
variances of `numeric` and `bigint` keep a 144-byte `NumericAggState` whose
digit buffers grow with the inputs' weights and scales; `string_agg` keeps
a 1kB buffer it doubles, `array_agg` an array of eight elements it doubles
and a copy of each element passed by reference; the integer and interval
sums allocate their state on their first call, so a group whose `FILTER`
rejects every row takes none. Other aggregates that allocate per group
(`json_agg`, `range_agg`, `array_agg` of arrays, `min` and `max` of arrays,
records and bit strings, ordered-set aggregates) count no state memory in
pos3ql's figures.

A one-table `GROUP BY` or `DISTINCT` of expressions plans as PostgreSQL's
does (`929`); a `DISTINCT` takes its `ORDER BY` items first
(`transformDistinctClause`) and `EXPLAIN` shows the `HashAggregate` over the
computed keys under the `Sort` (`961`). The select list is read after
`ExpandRowReference` and `eval_const_expressions`: `(t).*` of a whole-row
reference is the table's columns, and a field of a row constructor is its
argument, so ordinals count expanded columns (`960`). Arrays, records,
ranges, multiranges and `jsonb` hash as `hash_array`, `hash_record`,
`hash_range`, `hash_multirange` and `jsonb_hash`; a named composite key, or
an array of one, hashes when every field type hashes (`962`); `money`, bit
strings and anonymous records have no hash operator class and sort. A
`Sort` over a hashed grouping whose `ORDER BY` names only some keys runs
the `tuplesort` model over the groups in hash table order, so tied groups
keep PostgreSQL's quicksort order. A grouping or `DISTINCT` whose hash order
pos3ql does not replay (outside the planner model, or a key type without a
ported hash function) returns its rows in key order; without `ORDER BY` that
order is unspecified, as in PostgreSQL.

A hash aggregate's table is sized for any number of grouping columns: past
the seven pos3ql measured on PostgreSQL 18.6, each further column adds 216
bytes to the meta context, pos3ql's own figure. `aset.c` may hand a later
aggregate the context of an earlier one built under `work_mem` below 1MB,
with that context's lower chunk limit (`CreateWorkExprContext`: 1,024 bytes
at `64kB`); pos3ql sizes every context as a fresh one, so its memory figures
after such an aggregate are its own (`926`, `928`).

A hash join's `Hash` node reports the table PostgreSQL builds: at least 1,024
buckets, doubled while rows outnumber them, and `Memory Usage` from each row's
minimal tuple plus 8 bytes per bucket (a 1,500-row build reports `Buckets:
2048  Batches: 1`). A `Materialize` reports its tuplestore (`Storage: Memory
Maximum Storage: 18kB` for 40 small rows, mostly its initial array of 2,048
row pointers). A `CTE Scan`, `Recursive Union` and nested loop `Materialize`
report `tuplestore_get_stats` figures (`534`, `536`, `537`).

Windows: each clause plans its own `WindowAgg` in PostgreSQL's evaluation
order (`w1`, `w2`, ...) over a `Sort` or `Incremental Sort`; `EXPLAIN ANALYZE`
replays PostgreSQL's partition tuplestore for the default and `ROWS UNBOUNDED
PRECEDING` frames and for `row_number`, `rank`, `dense_rank` and plain
aggregates (`472`, `909`); other frames and
functions are replayed as an aggregate over a `RANGE` frame, pos3ql's own
figure. An integer in a window's `PARTITION BY` or
`ORDER BY` is a constant, never an output position (`914`).

## Subplans, InitPlans and `WITH` queries

An uncorrelated scalar, `EXISTS` or `ARRAY` subquery is an `InitPlan` under
the query's top node, charged as `SS_charge_for_initplans` charges it (`741`);
a correlated one is a `SubPlan` numbered as PostgreSQL numbers it, with its
relations renamed (`u_1`). A `WITH` query PostgreSQL does not inline
(`SS_process_ctes`: `MATERIALIZED`, read twice, volatile, recursive or
data-modifying) is a `CTE` InitPlan read by `CTE Scan` nodes; a recursive one
is a `Recursive Union` over a `WorkTable Scan` that runs an iteration at a time
as readers pull rows. A `WITH` query run once is read lazily when its reader
is the query's only `FROM` item (`840`). Its readers share one run that
pauses between rows: each `UNION ALL` query is a retained reader kept in the
statement arena, so a reader that stops (a `LIMIT`) leaves the run where it
is and a later reader continues it, each row's calls running once (`1144`).
A data-modifying `WITH` query of a top-level `INSERT` whose main query the
engine reads row by row shares that run with the main query: the queries it
reads are materialized once in the statement arena for every attempt of the
statement, so a row computed for one reader is the row the other reads, and
a `FROM` subquery with a `LIMIT` is read in place (`1151`).
A sort reads its whole input at the first read and runs the output it
postpones past it as each row is first read (`1149`). An aggregate without
`GROUP BY`, a query without `FROM`, and a set operation other than `UNION
ALL` run whole at the first read, as PostgreSQL's plan computes them. So does
a `GROUP BY` or plain `DISTINCT` of one table that PostgreSQL hashes when
nothing it runs per group calls a volatile function or user routine, and a
plain `DISTINCT` whose keys call a volatile function: a `HashAggregate`
evaluates its filter, keys and aggregate arguments for every row before its
first group (`1150`). Other groupings of a `WITH` query whose calls would run
again past a stop fail with `0A000`. An `INSERT`
whose source PostgreSQL pulls up runs the source's InitPlans in its `Insert`
node (`943`).

A correlated `EXISTS` subplan whose condition compares the enclosing row's
values for equality with its own (`EXISTS (SELECT 1 FROM w WHERE x = a +
1)`) is planned twice, as `convert_EXISTS_to_ANY` does: per row, stopping at
the first match, and as a hashed `ANY` subplan (`a + 1 = ANY (SELECT x FROM
w)`) that reads its whole input at its first evaluation. The equalities must
hash and their enclosing side read nothing of the subquery; the rest of the
condition must read nothing around the subquery and call nothing volatile;
`OFFSET`, aggregates, set operations and a `LIMIT` other than a positive
constant keep the per-row plan, and a top-level `EXISTS` or `NOT EXISTS`
condition over plain tables is a semi or anti join instead. The hashed plan runs when its startup cost
plus its per-call cost times the evaluations expected (the host node's rows,
twice them for a condition) is no greater than the per-row plan's, and its
rows fit in `hash_mem`. Execution and `EXPLAIN` share the choice, so a
volatile `WITH` query behind a hashed subplan computes every row
(`1147`).

A query level reading one `FROM` item (a stored table, a `WITH` query, a
function or a subquery) checks the conjuncts of its `WHERE` condition that
read none of the item's columns and call nothing volatile once, before the
item runs, as PostgreSQL's gating `Result` with a `One-Time Filter` does:
in `EXISTS (SELECT 1 FROM w WHERE x = a AND b = 10)` a row whose `b` is not
10 neither reads nor computes `w`. `EXPLAIN` shows the `Result`, and the
scan is costed and estimated without those conjuncts. Execution checks only
conjuncts without subqueries; `EXPLAIN` also moves ones whose subqueries
run once.

A subquery over a `UNION ALL` or `VALUES` list without `ORDER BY` reads its
branches in turn, as PostgreSQL's `Append` and `Values Scan` do, and stops
where its reader stops: `EXISTS` at the first row, a scalar subquery at its
second (an error), `LIMIT` and `OFFSET` once their rows came out. A
correlated `IN`, `ANY` or `ALL` subquery compares each row before it reads
the next, as PostgreSQL's per-row subplan does, so it stops at the first
row that decides the result; an uncorrelated one is hashed or run once and
reads all its rows first (`1147`).

Conditions run in `order_qual_clauses` order: by per-row cost, stably, a
routine or user operator costing its declared `COST` times an operator, so
`f(id) AND id < 4` runs `id < 4` first. Under row security each policy
condition runs first, except leakproof conjuncts cheaper than ten operators.
`UPDATE` and `DELETE` whose conditions call a user routine or volatile
built-in qualify each candidate row in the change loop, as PostgreSQL's
executor does, so the condition's notices interleave with `SET` expressions,
triggers and `RETURNING`.

The planner folds constants as `eval_const_expressions` does before a
`SELECT`, `INSERT ... VALUES`, `UPDATE` or `DELETE` reads a row, so
`''::tsquery` in a three-row query sends its notice once, and a constant in an
arm no row reaches still folds and reports its error. `EXPLAIN` prints folded
conditions (`Filter: (a > 2)`), a `Result` with a false `One-Time Filter` for
a condition folded to false, and an `IN` list of constants as one array.

## `EXPLAIN` output

- `ANALYZE` counts loops, rows, rows removed by `Filter` and `Join Filter`,
  `(never executed)` nodes and `Index Searches`, in all four formats. Times
  are measured per loop; in pos3ql's push-based executor a node's time
  includes the nodes reading its rows. A rewritten statement runs once, each
  query in its own plan, its time and I/O on the last query.
- `Heap Fetches` of an index-only scan counts every row its index search
  found: pos3ql has no visibility map and checks each row in the table, so
  `VACUUM` does not bring it to 0. `Heap Blocks: exact=N` of a bitmap heap
  scan counts, per loop, the rows it fetched, at most the table's estimated
  pages (see [Page counts the costs read](#page-counts-the-costs-read)).
- `BUFFERS` is on by default under `ANALYZE`, as in PostgreSQL 18. pos3ql has
  no 8 kB buffer pool, so it counts its own block reads (blocks of up to 256
  KiB): `shared hit` for a block its RAM cache served, `shared read` for one
  read from the local disk cache or object storage, each counted in the node
  whose loop was running (reads while no node runs count in a write's
  `ModifyTable`). `dirtied`, `written` and `local` stay 0; `temp` counts the
  8 kB blocks of spilled sorts and stores. A table whose rows are resident in
  memory often reads no block, so its scan prints no `Buffers:` line; after a
  restart without a RAM cache, the same scan prints `Buffers: shared read=1`.
- `INSERT ... ON CONFLICT` prints its resolution, arbiter indexes (every
  unique index `infer_arbiter_indexes` picks) and, analyzed, its inserted and
  conflicting tuples (`940`, `948`).
- `VERBOSE` prints target lists as `show_plan_tlist` does; a node whose list
  the deparser does not cover prints no `Output:` line. A constant `OFFSET 0` or `LIMIT NULL` adds no `Limit`, and a
  trivial `Subquery Scan` is removed.
- A set operation keeps a `Subquery Scan on "*SELECT* n"` only above an
  input whose columns it converts to its own types: `SELECT k FROM s UNION
  ALL SELECT b FROM s` with `k` an `integer` and `b` a `bigint` scans
  `"*SELECT* 1"` and reads `(("*SELECT* 1".k)::bigint)` above it. An
  `INSERT ... SELECT` over a set operation shows `Subquery Scan on
  "*SELECT*"`, or a `Result` above a `UNION ALL` of matching types, where
  its target list converts, reorders or adds default columns (`1152`).
- Error and notice positions follow PostgreSQL's parser for syntax errors,
  unknown names, failed constant input and the cases in `812`, `814`,
  `830`-`832`, `860`, `861`.

## Planner settings

PostgreSQL's planner settings (every `pg_settings` row in a "Query Tuning"
category) steer how a query is planned; they never change its result. pos3ql
accepts all 52 with PostgreSQL 18's values, units, ranges, errors, `SHOW`
text, `pg_settings` row, `SET LOCAL`, routine `SET` clause and `EXPLAIN
(SETTINGS)` line. Where pos3ql's planner has the same choice, the setting
decides it:

- `enable_seqscan`, `enable_indexscan`, `enable_indexonlyscan`,
  `enable_bitmapscan` and the page and tuple cost settings act on the scans
  above: `SET enable_indexscan = off` makes `SELECT * FROM t WHERE id = 5` use
  a bitmap heap scan, as PostgreSQL does.
- `enable_hashjoin`, `enable_mergejoin`, `enable_nestloop`, `enable_material`
  and `enable_memoize` act on joins the search plans.
- `geqo` and its parameters steer the genetic query optimizer (GEQO), which
  PostgreSQL uses instead of trying every join order once a join problem has
  `geqo_threshold` (12) relations or more. pos3ql runs the same algorithm with
  the same random numbers, so at a given `geqo_seed` a query gets PostgreSQL's
  plan (`952`-`956`, `958`, `959`). Its pool holds at most 500 join orders (`50 *
  geqo_effort` at most); a larger `geqo_pool_size` fails with `54000` when a
  join is planned.
- `join_collapse_limit` and `from_collapse_limit` split join problems as
  PostgreSQL does (`955`, `956`).
- `hash_mem_multiplier` sizes hash joins and hash aggregates.
- When every way to run a step is disabled, the step still runs and `EXPLAIN`
  marks it `Disabled: true`, as PostgreSQL 18 does.

pos3ql plans no parallel query, TID scan or partitionwise join.
`max_parallel_workers_per_gather` keeps PostgreSQL's range and default (2):
PostgreSQL gives a relation smaller than `min_parallel_table_scan_size` no
workers, so those plans match; above it PostgreSQL may choose a `Gather`, and
`EXPLAIN` prints the serial plan pos3ql runs (`931`). pos3ql behaves as a PostgreSQL built without LLVM: `jit`
is on and `jit_provider` (a server-start setting, so `SET jit_provider` fails
with `55P02`) names `llvmjit`, `pg_jit_available()` is false and no `EXPLAIN`
prints a `JIT` section; `jit_debugging_support` and `jit_profiling_support`
are set only at connection start and `jit_dump_bitcode` only by a superuser;
`pg_settings_get_flags` reports `guc_tables.c`'s flags (`973`).

A prepared statement takes custom plans for its first five executions and its
generic plan after them, as `choose_custom_plan` does under `plan_cache_mode =
auto`, without PostgreSQL's cost comparison. A generic plan chooses paths
without its arguments' values.

## Statistics

`ANALYZE` gathers PostgreSQL's column statistics (`compute_scalar_stats`: most
common values, histogram bounds, correlation and `n_distinct`) from the sample
PostgreSQL reads (`690`); a table larger than 300 rows per unit of the
statistics target is sampled at random, so its figures vary between runs, as
in PostgreSQL. `pg_stats` shows them as an `anyarray` of the column's type.
Range and multirange columns count every value distinct and keep the bounds
and length histograms and the empty fraction (`compute_range_stats`; a
multirange counts as the range that covers it); a type with equality but no
ordering (`cid`) keeps most common values and the Haas–Stokes `n_distinct`
(`compute_distinct_stats`); `tsvector` columns count every value distinct,
and a type without equality leaves `n_distinct` unknown. Array columns keep most
common elements and the distinct-element histogram (`compute_array_stats`,
`903`); `tsvector` columns keep most common lexemes (`904`). When more elements
pass the cutoff than the target allows, PostgreSQL keeps them in its
`dynahash` iteration order, which cannot be reproduced without porting
`dynahash`; pos3ql keeps ties in first-seen order.

## postgres_fdw plans

The [compatibility guide](postgresql-18-compatibility.md#extensions)
describes what a query of one foreign table sends to the server. Its plans
also follow postgres_fdw: grouped queries whose keys and `WHERE` ship become
one `Foreign Scan` of the grouped relation with `count`, `sum`, `avg`, `min`,
`max`, `bool_and`, `bool_or`, `every` and `string_agg` shipped (`507`, `509`,
`580`, `582`, `583`); windows and local aggregates over a foreign scan
(`581`); `RETURNING` reading the remote `ctid` (`584`); direct `UPDATE` and
`DELETE` (`504`, `506`); InitPlan values and prepared parameters shipped as
`$n::type` (`621`, `622`); `COLLATE` printing (`623`); `ORDER BY` keys fixed by
a `WHERE` equality (`624`); and the remote order shipped only when
postgres_fdw's sorted path costs no more than a local sort (`625`). Values
sent to the server use postgres_fdw's transmission modes (ISO dates,
`extra_float_digits = 3`).
