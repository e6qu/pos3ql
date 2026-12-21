//! Result streams yield on cold object reads after delivering rows, while
//! other sessions keep running.

use super::object_reads::{HttpObjectServer, advance, replace_blocks, replace_uncached_blocks};
use super::*;
use crate::pg::conn::{After, AuthContext, Conn};
use crate::sql::query::index_paths::ScanKind;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

const KEY: &[u8; 16] = b"result-stream-ky";

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |state, byte| {
        (state ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

fn query(sql: &str) -> Vec<u8> {
    let mut message = vec![b'Q'];
    message.extend_from_slice(&((sql.len() + 5) as i32).to_be_bytes());
    message.extend_from_slice(sql.as_bytes());
    message.push(0);
    message
}

/// Complete backend messages as (kind, payload).
fn messages(mut bytes: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while bytes.len() >= 5 {
        let total = 1 + u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
        if total > bytes.len() {
            break;
        }
        out.push((bytes[0], &bytes[5..total]));
        bytes = &bytes[total..];
    }
    out
}

fn fields(payload: &[u8]) -> Vec<&[u8]> {
    let count = u16::from_be_bytes(payload[..2].try_into().unwrap()) as usize;
    let mut at = 2;
    let mut values = Vec::new();
    for _ in 0..count {
        let length = i32::from_be_bytes(payload[at..at + 4].try_into().unwrap()) as usize;
        values.push(&payload[at + 4..at + 4 + length]);
        at += 4 + length;
    }
    values
}

fn socket_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    server.set_nonblocking(true).unwrap();
    client.set_nonblocking(true).unwrap();
    (client, server)
}

fn read_available(client: &mut TcpStream, into: &mut Vec<u8>) {
    let mut chunk = [0u8; 16384];
    loop {
        match client.read(&mut chunk) {
            Ok(0) => panic!("server closed the connection"),
            Ok(n) => into.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(error) => panic!("client read: {error}"),
        }
    }
}

fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut message = vec![kind];
    message.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
    message.extend_from_slice(payload);
    message
}

fn parse_and_bind(sql: &str) -> Vec<u8> {
    let mut parse = b"\0".to_vec();
    parse.extend_from_slice(sql.as_bytes());
    parse.extend_from_slice(b"\0\0\0");
    let mut request = message(b'P', &parse);
    request.extend_from_slice(&message(b'B', b"\0\0\0\0\0\0\0\0"));
    request
}

/// Parse, Bind, three Executes of `page` rows, an unlimited Execute and Sync.
fn paged_request(sql: &str, page: i32) -> Vec<u8> {
    let mut request = parse_and_bind(sql);
    let mut execute = b"\0".to_vec();
    execute.extend_from_slice(&page.to_be_bytes());
    for _ in 0..3 {
        request.extend_from_slice(&message(b'E', &execute));
    }
    request.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
    request.extend_from_slice(&message(b'S', b""));
    request
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColdRequest {
    Select,
    Paged,
    Copy,
    /// A paged portal of a grouping, which reads its whole input first.
    Grouped,
    /// A paged portal of a plain DISTINCT, grouped by its output list.
    Distinct,
    /// A paged portal of a UNION ALL whose second query reads the table
    /// again from cold storage after the first query's rows were delivered.
    Union,
    /// The same UNION ALL as a simple Query: its stream opens before the
    /// statement runs, so no attempt reads the table first.
    UnionQuery,
    /// A simple Query over a derived table, which is merged into its query
    /// and streams as the table scan it became.
    Derived,
    /// A CTE read once, inlined into its query, then merged the same way.
    Cte,
    /// A view, expanded under its owner's privileges and merged.
    View,
    /// A paged portal of a hash join of the cold table with itself.
    Join,
    /// A simple Query of the same join.
    JoinQuery,
    /// A paged portal of a RIGHT join of the cold table with itself.
    RightJoin,
    /// A simple Query of the same RIGHT join: a hash join probing its
    /// preserved side.
    RightJoinQuery,
    /// A simple Query of a FULL hash join of the cold table with itself,
    /// whose hashed rows carry match flags.
    FullJoinQuery,
    /// A simple Query of a grouping, which reads its whole input first.
    GroupedQuery,
    /// A simple Query of an `EXISTS` subquery pulled up into a hash semi
    /// join of the cold table with itself.
    SemiJoinQuery,
    PagedSemiJoin,
    /// A simple Query of a `NOT EXISTS` subquery pulled up into a hash anti
    /// join whose condition no hashed row meets.
    AntiJoinQuery,
    PagedAntiJoin,
    OrderedIndexQuery,
    OrderedIndexPortal,
    OrderedIndexOnlyPortal,
    OrderedJoinQuery,
    OrderedSemiJoin,
    PagedTopN,
    LateralQuery,
    PagedLateral(bool),
    PagedSortedLateral,
    PagedNestedLateral,
    PagedLateralWith,
    PagedWideLateral,
    GroupedJoinQuery,
    GroupedJoin,
    HashedJoin,
    HashedJoinQuery,
    /// A sequential hash grouping as a simple Query, or a paged portal
    /// over a chosen index path.
    HashedTable(ScanKind),
    /// A join with a bounded derived table, which the general executor
    /// materializes in an external run written to object storage. With no
    /// block cache, each restart after a cold read loses the blocks the last
    /// attempt read: past the restart bound the attempt reads synchronously
    /// and finishes.
    SpooledJoin,
    /// A `NOT MATERIALIZED` CTE read twice: both reads merge into one join
    /// of the table with itself, the second under a fresh name.
    CteTwice,
    /// The same self-join through two derived tables.
    DerivedSelfJoin,
    /// A paged portal filtered by an uncorrelated subquery of the same cold
    /// table: the stream runs it once, before its first row, waiting on its
    /// reads like any build.
    Subquery,
    /// A simple Query of an analyzed table joined with itself by a
    /// condition no hash or merge join applies: PostgreSQL's nested loop
    /// over a `Materialize` of the inner scan, run by its pull nodes, whose
    /// scans resume each wait where it stopped.
    NestLoopQuery,
    /// A paged portal filtered by `<> ALL` over a list subquery, which keeps
    /// its list as an external run in object storage. File cleanup runs to
    /// completion between client reads. With no block cache a probe yields
    /// on each download until the restart bound reads the rest of its row
    /// synchronously.
    PagedListCleanup,
    /// A simple Query sorting the cold table by its key, descending, with
    /// object storage on and `work_mem` at 64 kB: the retained sort writes
    /// its rows as external runs and merges them once its input ends, one
    /// row per call, yielding on each uncached block.
    SpilledSortQuery,
    /// The same sort read by a paged portal.
    PagedSpilledSort,
    /// A paged portal of `DISTINCT ON` over the same spilled sort.
    PagedSpilledDistinctOn,
    /// A paged portal of the same sort whose rows also carry their code
    /// three times: over eight runs, so earlier merges write their output as
    /// runs, pausing on cold blocks and continuing where they stopped.
    PagedSpilledMerges,
}

/// The `plan_build_bytes` the spilled sorts run with: eight merge inputs of
/// 512 KiB each, the run handles and the rows below `work_mem`.
const SPILLED_SORT_PLAN_BUILD: usize = 5 << 20;

/// Sets `work_mem` for the spilled sorts, ahead of their request.
fn spilled_sort_work_mem() -> Vec<u8> {
    let mut wire = parse_and_bind("SET work_mem = '64kB'");
    wire.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
    wire
}

#[test]
fn result_streams_yield_on_cold_reads_after_delivered_rows() {
    cold_result_stream("result-stream-cold", ColdRequest::Select);
}

#[test]
fn paged_portals_yield_on_cold_reads_between_and_within_pages() {
    cold_result_stream("result-stream-cold-paged", ColdRequest::Paged);
}

#[test]
fn paged_semi_and_anti_joins_stream_cold_tables() {
    cold_result_stream("result-stream-cold-paged-semi", ColdRequest::PagedSemiJoin);
    cold_result_stream("result-stream-cold-paged-anti", ColdRequest::PagedAntiJoin);
}

#[test]
fn paged_orders_and_groups_resume_a_modeled_join_on_cold_reads() {
    cold_result_stream(
        "result-stream-cold-ordered-semi",
        ColdRequest::OrderedSemiJoin,
    );
    cold_result_stream("result-stream-cold-grouped-join", ColdRequest::GroupedJoin);
}

#[test]
fn paged_lateral_resumes_on_cold_reads() {
    for (name, indexed) in [
        ("result-stream-cold-lateral", false),
        ("result-stream-cold-indexed-lateral", true),
    ] {
        cold_result_stream(name, ColdRequest::PagedLateral(indexed));
    }
    cold_result_stream(
        "result-stream-cold-sorted-lateral",
        ColdRequest::PagedSortedLateral,
    );
    cold_result_stream(
        "result-stream-cold-nested-lateral",
        ColdRequest::PagedNestedLateral,
    );
    cold_result_stream(
        "result-stream-cold-lateral-with",
        ColdRequest::PagedLateralWith,
    );
    cold_result_stream(
        "result-stream-cold-wide-lateral",
        ColdRequest::PagedWideLateral,
    );
}

#[test]
fn spilled_sorts_stream_their_runs_and_yield_on_cold_blocks() {
    cold_result_stream(
        "result-stream-cold-spilled-sort",
        ColdRequest::SpilledSortQuery,
    );
    cold_result_stream(
        "result-stream-cold-paged-spilled-sort",
        ColdRequest::PagedSpilledSort,
    );
    cold_result_stream(
        "result-stream-cold-paged-spilled-distinct-on",
        ColdRequest::PagedSpilledDistinctOn,
    );
}

#[test]
fn spilled_sorts_resume_merges_that_write_runs_on_cold_blocks() {
    cold_result_stream(
        "result-stream-cold-paged-spilled-merges",
        ColdRequest::PagedSpilledMerges,
    );
}

#[test]
fn paged_bounded_sort_resumes_on_cold_reads() {
    cold_result_stream("result-stream-cold-top-n", ColdRequest::PagedTopN);
}

#[test]
fn paged_hash_grouping_over_a_join_keeps_the_planned_group_order() {
    cold_result_stream("result-stream-cold-hash-group", ColdRequest::HashedJoin);
}

#[test]
fn cold_hash_grouped_table_queries_open_before_scanning() {
    cold_result_stream(
        "result-stream-cold-hash-sequential",
        ColdRequest::HashedTable(ScanKind::Seq),
    );
}

#[test]
fn cold_hash_grouped_join_queries_open_before_scanning() {
    cold_result_stream("result-stream-cold-hash-join", ColdRequest::HashedJoinQuery);
}

#[test]
fn cold_queries_open_ordered_grouped_and_lateral_joins_before_scanning() {
    for (name, request) in [
        (
            "result-stream-cold-ordered-query",
            ColdRequest::OrderedJoinQuery,
        ),
        (
            "result-stream-cold-grouped-query-join",
            ColdRequest::GroupedJoinQuery,
        ),
        (
            "result-stream-cold-lateral-query",
            ColdRequest::LateralQuery,
        ),
    ] {
        cold_result_stream(name, request);
    }
}

#[test]
fn cold_ordered_reads_keep_their_chosen_index_scans() {
    for (name, request) in [
        (
            "result-stream-ordered-index-query",
            ColdRequest::OrderedIndexQuery,
        ),
        (
            "result-stream-ordered-index-portal",
            ColdRequest::OrderedIndexPortal,
        ),
        (
            "result-stream-ordered-index-only-portal",
            ColdRequest::OrderedIndexOnlyPortal,
        ),
    ] {
        cold_result_stream(name, request);
    }
}

#[test]
fn cold_hash_grouped_portals_stream_their_index_paths() {
    for (name, scan) in [
        ("result-stream-cold-hash-index", ScanKind::Index),
        ("result-stream-cold-hash-index-only", ScanKind::IndexOnly),
        ("result-stream-cold-hash-bitmap", ScanKind::Bitmap),
    ] {
        cold_result_stream(name, ColdRequest::HashedTable(scan));
    }
}

#[test]
fn copy_to_stdout_yields_on_cold_reads_after_delivered_rows() {
    cold_result_stream("result-stream-cold-copy", ColdRequest::Copy);
}

#[test]
fn grouped_paged_portals_yield_on_cold_reads_and_read_each_object_once() {
    cold_result_stream("result-stream-cold-grouped", ColdRequest::Grouped);
}

#[test]
fn union_all_streams_yield_on_cold_reads_in_each_query() {
    cold_result_stream("result-stream-cold-union", ColdRequest::Union);
}

#[test]
fn union_all_queries_open_their_stream_before_running() {
    cold_result_stream("result-stream-cold-union-query", ColdRequest::UnionQuery);
}

#[test]
fn merged_derived_tables_stream_like_their_table() {
    cold_result_stream("result-stream-cold-derived", ColdRequest::Derived);
}

#[test]
fn inlined_ctes_stream_like_their_table() {
    cold_result_stream("result-stream-cold-cte", ColdRequest::Cte);
}

#[test]
fn views_stream_like_their_table() {
    cold_result_stream("result-stream-cold-view", ColdRequest::View);
}

#[test]
fn distinct_paged_portals_yield_on_cold_reads_and_read_each_object_once() {
    cold_result_stream("result-stream-cold-distinct", ColdRequest::Distinct);
}

#[test]
fn paged_joins_stream_cold_tables() {
    cold_result_stream("result-stream-cold-join", ColdRequest::Join);
}

#[test]
fn joins_stream_cold_tables() {
    cold_result_stream("result-stream-cold-join-query", ColdRequest::JoinQuery);
}

#[test]
fn paged_right_joins_stream_cold_tables() {
    cold_result_stream("result-stream-cold-right-join", ColdRequest::RightJoin);
}

#[test]
fn right_joins_stream_cold_tables() {
    cold_result_stream(
        "result-stream-cold-right-join-query",
        ColdRequest::RightJoinQuery,
    );
}

#[test]
fn semi_joins_stream_cold_tables() {
    cold_result_stream(
        "result-stream-cold-semi-join-query",
        ColdRequest::SemiJoinQuery,
    );
}

#[test]
fn anti_joins_stream_cold_tables() {
    cold_result_stream(
        "result-stream-cold-anti-join-query",
        ColdRequest::AntiJoinQuery,
    );
}

#[test]
fn full_joins_stream_cold_tables() {
    cold_result_stream(
        "result-stream-cold-full-join-query",
        ColdRequest::FullJoinQuery,
    );
}

#[test]
fn groupings_open_their_stream_before_running() {
    cold_result_stream(
        "result-stream-cold-grouped-query",
        ColdRequest::GroupedQuery,
    );
}

#[test]
fn spooled_joins_write_external_runs_to_object_storage() {
    cold_result_stream("result-stream-cold-spooled-join", ColdRequest::SpooledJoin);
}

#[test]
fn ctes_read_twice_merge_and_stream() {
    cold_result_stream("result-stream-cold-cte-twice", ColdRequest::CteTwice);
}

#[test]
fn derived_self_joins_merge_and_stream() {
    cold_result_stream(
        "result-stream-cold-derived-self",
        ColdRequest::DerivedSelfJoin,
    );
}

#[test]
fn modeled_nested_loops_stream_cold_tables() {
    cold_result_stream(
        "result-stream-cold-nest-loop-query",
        ColdRequest::NestLoopQuery,
    );
}

#[test]
fn uncorrelated_subqueries_run_once_before_the_stream() {
    cold_result_stream("result-stream-cold-subquery", ColdRequest::Subquery);
}

#[test]
fn file_cleanup_between_pages_keeps_a_portal_list_run() {
    cold_result_stream(
        "result-stream-cold-list-cleanup",
        ColdRequest::PagedListCleanup,
    );
}

/// Sends `request` on `client` and drives `conn` until the client has
/// received a message of `kind`; returns what it received and whether a
/// result stream yielded on an object read meanwhile.
fn drive_until(
    engine: &mut Engine,
    conn: &mut Conn,
    client: &mut TcpStream,
    request: &[u8],
    kind: u8,
    objects: &HttpObjectServer,
) -> (Vec<u8>, bool) {
    let auth = AuthContext {
        mode: crate::pg::auth::AuthMode::Trust,
        password: String::new(),
        scram: None,
    };
    client.write_all(request).unwrap();
    let mut poll = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(conn.stream()),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
    engine.bind_query_connection(conn.id());
    let pending = crate::mem::guard::forbid_alloc(|| conn.on_readable(engine, KEY, &auth, None));
    assert_eq!(conn.finish_response(pending, None), After::Continue);
    let mut received = Vec::new();
    let mut yielded = false;
    let mut gets = 0;
    let mut deadline = crate::test_wait::deadline();
    loop {
        read_available(client, &mut received);
        if messages(&received).iter().any(|message| message.0 == kind) {
            return (received, yielded);
        }
        assert!(
            Instant::now() < deadline,
            "the request did not finish: parked {:?}, received {:?}",
            conn.parked_wait(),
            messages(&received)
                .iter()
                .map(|message| (
                    message.0 as char,
                    String::from_utf8_lossy(message.1).into_owned()
                ))
                .collect::<Vec<_>>()
        );
        yielded |=
            conn.parked_wait() == Some(StatementWait::ObjectIo) && conn.result_stream_active();
        let served = objects.requests.load(std::sync::atomic::Ordering::Relaxed);
        if served != gets {
            gets = served;
            deadline = crate::test_wait::deadline();
        }
        advance(engine);
        assert_eq!(
            crate::mem::guard::forbid_alloc(|| conn.on_writable()),
            After::Continue
        );
        engine.bind_query_connection(conn.id());
        let generation = engine.lock_generation();
        if let Some(pending) =
            crate::mem::guard::forbid_alloc(|| conn.retry_parked(engine, KEY, generation, true))
        {
            assert_eq!(conn.finish_response(pending, None), After::Continue);
        }
        std::thread::yield_now();
    }
}

#[test]
fn scroll_cursor_restores_a_cold_spill_position() {
    let name = "cursor-scroll-cold-checkpoint";
    let mut config = test_config(name);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.max_spill_generations_per_table = 3;
    config.memtable_bytes = 8 << 20;
    config.cursor_bytes = 256;
    config.cursor_query_bytes = 512 << 10;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let _namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 238);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE cold_cursor(id integer, code text); \
         CREATE TABLE cold_cursor_inner(g integer); INSERT INTO cold_cursor_inner VALUES (1), (2)",
        false,
    );
    for (first, last) in [(1, 384), (385, 768)] {
        session.success(&mut engine, &format!(
            "INSERT INTO cold_cursor SELECT g, repeat(md5(g::text), 64) FROM generate_series({first}, {last}) g"
        ), false);
        assert!(engine.checkpoint().unwrap());
    }
    session.success(&mut engine, "ANALYZE cold_cursor, cold_cursor_inner", false);
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();

    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut network = config.clone();
    let objects = HttpObjectServer::start(&mut network);
    replace_uncached_blocks(&mut engine, &network);
    let mut conn = Conn::new(&config, &mut budget).unwrap();
    let (mut client, server) = socket_pair();
    conn.open(server, 1).unwrap();
    conn.enter_ready_for_tests(&engine);
    let mut execute = |sql| {
        let (response, _) = drive_until(
            &mut engine,
            &mut conn,
            &mut client,
            &query(sql),
            b'Z',
            &objects,
        );
        assert!(
            messages(&response).iter().all(|message| message.0 != b'E'),
            "{sql}: {response:?}"
        );
        response
    };
    execute(
        "BEGIN; DECLARE c SCROLL CURSOR FOR SELECT id, length(code) FROM cold_cursor; MOVE 680 FROM c",
    );
    let gets = objects.requests.load(std::sync::atomic::Ordering::Relaxed);
    for (sql, expected) in [
        ("FETCH ABSOLUTE 137 FROM c", "137|2048"),
        ("FETCH ABSOLUTE 601 FROM c", "601|2048"),
        ("FETCH ABSOLUTE 389 FROM c", "389|2048"),
    ] {
        assert_eq!(data_rows(&execute(sql)), [expected]);
    }
    assert!(objects.requests.load(std::sync::atomic::Ordering::Relaxed) > gets);
    assert_eq!(
        data_rows(&execute(
            "SELECT seq_tup_read FROM pg_stat_xact_user_tables WHERE relname='cold_cursor'"
        )),
        ["719"]
    );
    execute("CLOSE c; COMMIT");
    execute(
        "BEGIN; DECLARE c SCROLL CURSOR FOR SELECT a.id, b.g \
             FROM cold_cursor a LEFT JOIN generate_series(1,2) b(g) ON a.id + b.g > 0; \
             MOVE 1216 FROM c",
    );
    let gets = objects.requests.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        data_rows(&execute(
            "FETCH ABSOLUTE 277 FROM c; FETCH ABSOLUTE 1165 FROM c"
        )),
        ["139|1", "583|1"]
    );
    assert!(objects.requests.load(std::sync::atomic::Ordering::Relaxed) > gets);
    assert_eq!(
        data_rows(&execute(
            "SELECT seq_tup_read FROM pg_stat_xact_user_tables WHERE relname='cold_cursor'"
        )),
        ["626"]
    );
    execute("CLOSE c; COMMIT");
    let plan = data_rows(&execute(
        "EXPLAIN (COSTS OFF) DECLARE c SCROLL CURSOR FOR SELECT a.id, b.g \
         FROM cold_cursor a LEFT JOIN cold_cursor_inner b ON a.id + b.g > 0",
    ));
    assert!(plan.iter().any(|line| line.contains("Nested Loop")));
    execute(
        "BEGIN; DECLARE c SCROLL CURSOR FOR SELECT a.id, b.g \
         FROM cold_cursor a LEFT JOIN cold_cursor_inner b ON a.id + b.g > 0; \
         MOVE 1216 FROM c",
    );
    let gets = objects.requests.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        data_rows(&execute(
            "FETCH ABSOLUTE 277 FROM c; FETCH ABSOLUTE 1165 FROM c"
        )),
        ["139|1", "583|1"]
    );
    assert!(objects.requests.load(std::sync::atomic::Ordering::Relaxed) > gets);
    assert_eq!(
        data_rows(&execute(
            "SELECT seq_tup_read FROM pg_stat_xact_user_tables WHERE relname='cold_cursor'"
        )),
        ["626"]
    );
    execute("CLOSE c; COMMIT");
    drop(conn.close());
    drop((engine, objects));
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}

/// With the block cache on, a list probe that finds its run's blocks
/// evicted yields on their download like any other read, and the row's next
/// attempt finds them in the cache: later rows probe the run without
/// downloading it again.
#[test]
fn list_probes_yield_on_uncached_run_blocks_and_reuse_the_cache() {
    let name = "result-stream-cached-list";
    let mut config = test_config(name);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.memtable_bytes = 8 << 20;
    config.result_stream_bytes = 256 << 10;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 229);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE cold_orders(id integer, code text); \
         INSERT INTO cold_orders SELECT g, repeat(md5(g::text), 32) \
         FROM generate_series(1, 320) g; \
         CREATE TABLE cold_wide(code bytea); \
         INSERT INTO cold_wide VALUES (decode(repeat('11', 300000), 'hex')), \
         (decode(repeat('22', 300000), 'hex'))",
        false,
    );
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut network = config.clone();
    let objects = HttpObjectServer::start(&mut network);
    replace_blocks(&mut engine, &network, 16 << 20);
    let mut conn = Conn::new(&config, &mut budget).unwrap();
    let (mut client, server) = socket_pair();
    conn.open(server, 1).unwrap();
    conn.enter_ready_for_tests(&engine);

    // A stream of the whole table puts every block its scan reads in the
    // cache.
    let mut warm = parse_and_bind("SELECT id, code FROM cold_orders");
    warm.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
    warm.extend_from_slice(&message(b'S', b""));
    let (warm, _) = drive_until(&mut engine, &mut conn, &mut client, &warm, b'Z', &objects);
    assert_eq!(
        messages(&warm)
            .iter()
            .filter(|message| message.0 == b'D')
            .count(),
        320
    );
    let blocks = format!("{}blocks/", config.object_store_prefix);
    let saved = namespace.borrow().object_keys(&blocks);
    let opened = engine.result_stream_metrics().opened;

    // The first page writes the list's run, which the cache keeps.
    let mut first = parse_and_bind(
        "SELECT id, code FROM cold_orders \
         WHERE id <> ALL (SELECT id + 1000 FROM cold_orders WHERE id <= 4)",
    );
    first.extend_from_slice(&message(b'E', b"\0\0\0\0\x32"));
    first.extend_from_slice(&message(b'H', b""));
    let (page, _) = drive_until(&mut engine, &mut conn, &mut client, &first, b's', &objects);
    assert_eq!(
        messages(&page)
            .iter()
            .filter(|message| message.0 == b'D')
            .count(),
        50
    );
    let run: Vec<String> = namespace
        .borrow()
        .object_keys(&blocks)
        .into_iter()
        .filter(|key| !saved.contains(key))
        .collect();
    assert!(!run.is_empty(), "the list is an external run");
    {
        let publisher = engine.test_publisher();
        let stack = publisher.ckpt.as_ref().unwrap().block_stack();
        let mut stack = stack.lock().unwrap();
        for key in &run {
            let hex = key.rsplit('/').next().unwrap();
            let mut id = [0u8; 32];
            for (index, byte) in id.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).unwrap();
            }
            assert!(stack.evict_from_ram(&crate::store::BlockId(id)));
        }
    }
    let before = objects.requests.load(std::sync::atomic::Ordering::Relaxed);
    let fetched_before = objects.fetched.lock().unwrap().clone();

    // The next row's probe misses and yields; its retry, and every later
    // probe, reads the downloaded blocks from the cache.
    let mut rest = message(b'E', b"\0\0\0\0\0");
    rest.extend_from_slice(&message(b'S', b""));
    let (rest, yielded) = drive_until(&mut engine, &mut conn, &mut client, &rest, b'Z', &objects);
    assert!(yielded, "an uncached run block yields instead of blocking");
    // Only the probe's run blocks were downloaded, each once.
    let downloaded: Vec<String> = objects
        .fetched
        .lock()
        .unwrap()
        .difference(&fetched_before)
        .cloned()
        .collect();
    assert!(!downloaded.is_empty());
    assert!(
        downloaded.iter().all(|key| run.contains(key)),
        "{downloaded:?} of {run:?}"
    );
    assert_eq!(
        objects.requests.load(std::sync::atomic::Ordering::Relaxed) - before,
        downloaded.len(),
        "each run block is downloaded once"
    );
    let response = messages(&rest);
    let ids: Vec<i32> = response
        .iter()
        .filter(|message| message.0 == b'D')
        .map(|message| {
            core::str::from_utf8(fields(message.1)[0])
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(ids, (51..=320).collect::<Vec<_>>());
    assert!(
        response
            .iter()
            .any(|message| message.0 == b'C' && message.1 == b"SELECT 270\0")
    );
    assert_eq!(engine.result_stream_metrics().opened, opened + 1);

    let owners = engine.storage.test_run_owners();
    let leases_free = |engine: &Engine| {
        engine
            .storage
            .plan_build()
            .lease::<u8>(config.plan_build_bytes)
            .is_ok()
    };
    assert!(leases_free(&engine));

    // Each suspended page needs just one more right-hand row. Reading the
    // whole subquery in advance would fail before producing either page.
    let mut request = parse_and_bind(
        "SELECT id, id <= ANY (SELECT CASE WHEN id = 3 THEN 10 / (id - 3) ELSE id END \
         FROM cold_orders) FROM cold_orders",
    );
    let one = message(b'E', b"\0\0\0\0\x01");
    for wanted in [b"1", b"2"] {
        request.extend_from_slice(&one);
        request.extend_from_slice(&message(b'H', b""));
        let (page, _) = drive_until(
            &mut engine,
            &mut conn,
            &mut client,
            &request,
            b's',
            &objects,
        );
        let rows: Vec<_> = messages(&page)
            .into_iter()
            .filter(|message| message.0 == b'D')
            .map(|message| fields(message.1))
            .collect();
        assert_eq!(rows, [vec![wanted.as_slice(), b"t".as_slice()]]);
        assert!(!leases_free(&engine));
        assert_eq!(engine.storage.test_run_owners(), owners + 1);
        request.clear();
    }
    request.extend_from_slice(&one);
    request.extend_from_slice(&message(b'S', b""));
    let (page, _) = drive_until(
        &mut engine,
        &mut conn,
        &mut client,
        &request,
        b'Z',
        &objects,
    );
    let response = messages(&page);
    assert!(response.iter().all(|message| message.0 != b'D'));
    let error = response.iter().find(|message| message.0 == b'E').unwrap();
    assert!(
        error
            .1
            .split(|byte| *byte == 0)
            .any(|field| field == b"C22012")
    );
    assert_eq!(engine.result_stream_metrics().opened, opened + 2);
    assert!(leases_free(&engine));
    assert_eq!(engine.storage.test_run_owners(), owners);

    let (wide, _) = drive_until(
        &mut engine,
        &mut conn,
        &mut client,
        &query(
            "SELECT encode(a, 'hex'), a < ANY (SELECT code FROM cold_wide) \
             FROM (VALUES (decode('00', 'hex')), (decode('11', 'hex')), \
             (decode('33', 'hex'))) v(a)",
        ),
        b'Z',
        &objects,
    );
    let response = messages(&wide);
    assert!(
        response.iter().all(|message| message.0 != b'E'),
        "{response:?}"
    );
    let rows: Vec<_> = response
        .into_iter()
        .filter(|message| message.0 == b'D')
        .map(|message| fields(message.1))
        .collect();
    let expected = [
        vec![b"00".as_slice(), b"t".as_slice()],
        vec![b"11".as_slice(), b"t".as_slice()],
        vec![b"33".as_slice(), b"f".as_slice()],
    ];
    assert_eq!(rows, expected);
    assert!(leases_free(&engine));
    assert_eq!(engine.storage.test_run_owners(), owners);
    drop(conn.close());
    drop((engine, objects));
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}

/// A paged portal over a sort spilled to external runs, closed after its
/// first page, and a portal whose sort key fails after rows were spilled:
/// either way the sort returns every `plan_build_bytes` lease and its runs
/// lose their owner with the statement, so cleanup may delete them.
#[test]
fn spilled_sorts_release_their_runs_and_leases_when_abandoned() {
    let name = "result-stream-spilled-sort-release";
    let mut config = test_config(name);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.memtable_bytes = 8 << 20;
    config.result_stream_bytes = 256 << 10;
    config.plan_build_bytes = SPILLED_SORT_PLAN_BUILD;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let _namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 229);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE cold_orders(id integer, code text); \
         INSERT INTO cold_orders SELECT g, repeat(md5(g::text), 32) \
         FROM generate_series(1, 320) g",
        false,
    );
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut network = config.clone();
    let objects = HttpObjectServer::start(&mut network);
    replace_uncached_blocks(&mut engine, &network);
    let mut conn = Conn::new(&config, &mut budget).unwrap();
    let (mut client, server) = socket_pair();
    conn.open(server, 1).unwrap();
    conn.enter_ready_for_tests(&engine);
    let owners = engine.storage.test_run_owners();
    let leases_free = |engine: &Engine| {
        engine
            .storage
            .plan_build()
            .lease::<u8>(SPILLED_SORT_PLAN_BUILD)
            .is_ok()
    };
    assert!(leases_free(&engine));

    let mut first = spilled_sort_work_mem();
    first.extend(parse_and_bind(
        "SELECT id, code FROM cold_orders ORDER BY id DESC",
    ));
    first.extend_from_slice(&message(b'E', b"\0\0\0\0\x32"));
    first.extend_from_slice(&message(b'H', b""));
    let (page, _) = drive_until(&mut engine, &mut conn, &mut client, &first, b's', &objects);
    let ids: Vec<i32> = messages(&page)
        .iter()
        .filter(|message| message.0 == b'D')
        .map(|message| {
            core::str::from_utf8(fields(message.1)[0])
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(ids, (271..=320).rev().collect::<Vec<_>>());
    assert!(objects.uploads.load(std::sync::atomic::Ordering::Relaxed) > 0);
    // The suspended portal keeps its sort's merge inputs and its runs.
    assert!(!leases_free(&engine));
    assert_eq!(engine.storage.test_run_owners(), owners + 1);

    // Sync ends the implicit transaction, which closes the portal.
    let (closed, _) = drive_until(
        &mut engine,
        &mut conn,
        &mut client,
        &message(b'S', b""),
        b'Z',
        &objects,
    );
    assert!(messages(&closed).iter().all(|message| message.0 != b'E'));
    assert!(leases_free(&engine));
    assert_eq!(engine.storage.test_run_owners(), owners);

    // The key fails at the 300th input row, after earlier rows were spilled.
    let mut failing =
        parse_and_bind("SELECT id, code FROM cold_orders ORDER BY 1 / (id - 300), id");
    failing.extend_from_slice(&message(b'E', b"\0\0\0\0\x32"));
    failing.extend_from_slice(&message(b'S', b""));
    let (failed, _) = drive_until(
        &mut engine,
        &mut conn,
        &mut client,
        &failing,
        b'Z',
        &objects,
    );
    let failed = messages(&failed);
    let error = failed
        .iter()
        .find(|message| message.0 == b'E')
        .expect("the sort key fails");
    assert!(
        error
            .1
            .split(|byte| *byte == 0)
            .any(|field| field == b"C22012"),
        "{:?}",
        String::from_utf8_lossy(error.1)
    );
    assert!(failed.iter().all(|message| message.0 != b'D'));
    assert!(leases_free(&engine));
    assert_eq!(engine.storage.test_run_owners(), owners);
    drop(conn.close());
    drop((engine, objects));
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}

/// A write driven by a sorted `WITH` reader whose sort spills past
/// `work_mem`, with less `plan_build_bytes` than the merge inputs that read
/// its runs back: the statement fails with `54000` naming the pool, writes
/// nothing, and returns the sort's leases and runs.
#[test]
fn spilled_sorts_name_plan_build_bytes_when_their_merge_inputs_do_not_fit() {
    const PLAN_BUILD: usize = 128 << 10;
    let name = "result-stream-spilled-sort-exhausted";
    let mut config = test_config(name);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.plan_build_bytes = PLAN_BUILD;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE sorted_rows(id integer, h text); \
         INSERT INTO sorted_rows SELECT g, md5(g::text) FROM generate_series(1, 2000) g; \
         CREATE TABLE sorted_sink(pos bigint, id integer, h text); \
         CREATE SEQUENCE sorted_pos; \
         CREATE FUNCTION sorted_next() RETURNS bigint LANGUAGE sql VOLATILE \
         AS $$SELECT nextval('sorted_pos')$$",
        false,
    );
    let owners = engine.storage.test_run_owners();
    session.success(&mut engine, "SET work_mem = '64kB'", false);
    let failed = session.execute(
        &mut engine,
        "WITH c AS (SELECT id, h, sorted_next() AS p FROM sorted_rows) \
         INSERT INTO sorted_sink (SELECT p, id, h FROM c LIMIT 3) \
         UNION ALL (SELECT p, id, h FROM c ORDER BY h DESC)",
        false,
    );
    let error = super::aggregate_levels::error_message(&failed).expect("the sort fails");
    assert!(
        error.starts_with("54000: retained sort exceeds plan_build_bytes"),
        "{error}"
    );
    // The sort read all of `c`, whose calls ran once per row.
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT count(*) FROM sorted_sink; SELECT nextval('sorted_pos')",
            false,
        )),
        ["0", "2001"]
    );
    assert!(engine.storage.plan_build().lease::<u8>(PLAN_BUILD).is_ok());
    assert_eq!(engine.storage.test_run_owners(), owners);
    drop((session, engine));
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}

fn cold_result_stream(name: &str, request: ColdRequest) {
    const HASHED_JOIN: &str = "SELECT a.id, count(*), sum(a.id::numeric), min(b.code) FROM cold_orders a \
                               JOIN cold_orders b ON a.id = b.id GROUP BY a.id";
    const COLLECTED_JOIN: &str = "SELECT a.id, array_agg(b.id), length(string_agg(b.code, '')) \
                                  FROM cold_orders a JOIN cold_orders b ON a.id = b.id GROUP BY a.id";
    const HASHED_TABLE: &str =
        "SELECT id, count(*), sum(id::numeric), min(code) FROM cold_orders GROUP BY id";
    const HASHED_INDEX: &str = "SELECT id, sum(id::numeric), min(code), array_agg(id), \
                                      length(string_agg(code, '')) \
                               FROM cold_orders WHERE code >= 'a' GROUP BY id";
    const ORDERED_INDEX: &str = "SELECT id, code FROM cold_orders WHERE id >= 1 ORDER BY id DESC";
    let ordered_index = matches!(
        request,
        ColdRequest::OrderedIndexQuery
            | ColdRequest::OrderedIndexPortal
            | ColdRequest::OrderedIndexOnlyPortal
    );
    let ordered_index_only = request == ColdRequest::OrderedIndexOnlyPortal;
    let indexed_lateral = request == ColdRequest::PagedLateral(true);
    const INDEXED_LATERAL: &str = "SELECT s.id, s.code FROM cold_orders a CROSS JOIN LATERAL \
         (SELECT b.id, b.code FROM cold_orders b WHERE b.id >= a.id ORDER BY b.id LIMIT 320) s \
         WHERE a.id = 1";
    let index_settings = ["SET enable_seqscan = off", "SET enable_bitmapscan = off"];
    let hash_query = match request {
        ColdRequest::HashedJoin => Some((HASHED_JOIN, None, &[][..])),
        ColdRequest::HashedJoinQuery => Some((COLLECTED_JOIN, None, &[][..])),
        ColdRequest::HashedTable(ScanKind::Seq) => Some((HASHED_TABLE, Some("Seq Scan"), &[][..])),
        ColdRequest::HashedTable(ScanKind::Index) => Some((
            HASHED_INDEX,
            Some("Index Scan"),
            &["SET enable_seqscan = off", "SET enable_bitmapscan = off"][..],
        )),
        ColdRequest::HashedTable(ScanKind::IndexOnly) => Some((
            HASHED_INDEX,
            Some("Index Only Scan"),
            &["SET enable_seqscan = off", "SET enable_bitmapscan = off"][..],
        )),
        ColdRequest::HashedTable(ScanKind::Bitmap) => Some((
            HASHED_INDEX,
            Some("Bitmap Heap Scan"),
            &["SET enable_seqscan = off", "SET enable_indexscan = off"][..],
        )),
        _ => None,
    };
    let opens_before_read = ordered_index
        || indexed_lateral
        || matches!(
            request,
            ColdRequest::HashedJoinQuery
                | ColdRequest::HashedTable(ScanKind::Seq)
                | ColdRequest::GroupedJoinQuery
                | ColdRequest::GroupedQuery
                | ColdRequest::OrderedJoinQuery
                | ColdRequest::LateralQuery
                | ColdRequest::NestLoopQuery
                | ColdRequest::JoinQuery
                | ColdRequest::RightJoinQuery
                | ColdRequest::FullJoinQuery
                | ColdRequest::SpilledSortQuery
                | ColdRequest::UnionQuery
        );
    let paged = matches!(
        request,
        ColdRequest::Paged
            | ColdRequest::Grouped
            | ColdRequest::Distinct
            | ColdRequest::Union
            | ColdRequest::Join
            | ColdRequest::RightJoin
            | ColdRequest::PagedSemiJoin
            | ColdRequest::PagedAntiJoin
            | ColdRequest::OrderedIndexPortal
            | ColdRequest::OrderedIndexOnlyPortal
            | ColdRequest::OrderedSemiJoin
            | ColdRequest::PagedTopN
            | ColdRequest::PagedLateral(_)
            | ColdRequest::PagedSortedLateral
            | ColdRequest::PagedNestedLateral
            | ColdRequest::PagedLateralWith
            | ColdRequest::PagedWideLateral
            | ColdRequest::GroupedJoin
            | ColdRequest::HashedJoin
            | ColdRequest::HashedTable(ScanKind::Index | ScanKind::IndexOnly | ScanKind::Bitmap)
            | ColdRequest::Subquery
            | ColdRequest::PagedListCleanup
            | ColdRequest::PagedSpilledSort
            | ColdRequest::PagedSpilledDistinctOn
            | ColdRequest::PagedSpilledMerges
    );
    let spilled_sort = matches!(
        request,
        ColdRequest::SpilledSortQuery
            | ColdRequest::PagedSpilledSort
            | ColdRequest::PagedSpilledDistinctOn
            | ColdRequest::PagedSpilledMerges
    );
    let mut config = test_config(name);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.max_spill_generations_per_table = 2;
    config.memtable_bytes = 8 << 20;
    config.result_stream_bytes = if request == ColdRequest::PagedLateralWith {
        // The producer keeps 320 encoded rows with 1024-byte payloads.
        1 << 20
    } else {
        256 << 10
    };
    if spilled_sort {
        config.plan_build_bytes = SPILLED_SORT_PLAN_BUILD;
    }
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 229);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE cold_orders(id integer, code text)",
        false,
    );
    session.success(
        &mut engine,
        "CREATE VIEW cold_view AS SELECT id AS ident, code FROM cold_orders WHERE id > 0",
        false,
    );
    let mut insert = String::from("INSERT INTO cold_orders VALUES ");
    let mut expected = Vec::new();
    for id in 1..=320 {
        if id != 1 {
            insert.push(',');
        }
        insert.push_str(&format!("({id},'"));
        let start = insert.len();
        let mut random = id as u64;
        for _ in 0..1024 {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            insert.push(char::from(b'a' + ((random >> 32) % 26) as u8));
        }
        expected.push(checksum(&insert.as_bytes()[start..]));
        insert.push_str("')");
    }
    session.success(&mut engine, &insert, false);
    if ordered_index || indexed_lateral {
        let index = if ordered_index_only {
            "CREATE INDEX cold_orders_id ON cold_orders(id) INCLUDE (code)"
        } else {
            "CREATE INDEX cold_orders_id ON cold_orders(id)"
        };
        session.success(&mut engine, index, false);
        if ordered_index_only {
            session.success(&mut engine, "VACUUM cold_orders", false);
        }
        for setting in index_settings {
            session.success(&mut engine, setting, false);
        }
        let select = if indexed_lateral {
            INDEXED_LATERAL
        } else {
            ORDERED_INDEX
        };
        let sql = format!("EXPLAIN {select}");
        let explanation = session.success(&mut engine, &sql, true);
        let expected = if indexed_lateral {
            "Index Scan using cold_orders_id on cold_orders b"
        } else if ordered_index_only {
            "Index Only Scan Backward"
        } else {
            "Index Scan Backward"
        };
        assert!(
            data_rows(&explanation)
                .iter()
                .any(|row| row.contains(expected)),
            "{name}: {expected}"
        );
    }
    match request {
        ColdRequest::HashedTable(ScanKind::Index | ScanKind::Bitmap) => {
            session.success(
                &mut engine,
                "CREATE INDEX cold_orders_code ON cold_orders(code)",
                false,
            );
        }
        ColdRequest::HashedTable(ScanKind::IndexOnly) => {
            session.success(
                &mut engine,
                "CREATE INDEX cold_orders_code ON cold_orders(code) INCLUDE (id)",
                false,
            );
            session.success(&mut engine, "VACUUM cold_orders", false);
        }
        _ => {}
    }
    if matches!(
        request,
        ColdRequest::NestLoopQuery
            | ColdRequest::OrderedJoinQuery
            | ColdRequest::OrderedSemiJoin
            | ColdRequest::GroupedJoinQuery
            | ColdRequest::GroupedJoin
            | ColdRequest::HashedJoin
            | ColdRequest::HashedJoinQuery
            | ColdRequest::HashedTable(_)
            | ColdRequest::LateralQuery
            | ColdRequest::PagedLateral(_)
            | ColdRequest::PagedSortedLateral
            | ColdRequest::PagedNestedLateral
            | ColdRequest::PagedLateralWith
            | ColdRequest::PagedWideLateral
            | ColdRequest::PagedTopN
    ) {
        session.success(&mut engine, "ANALYZE cold_orders", false);
    }
    let group_order = if let Some((sql, scan, settings)) = hash_query {
        for &setting in settings {
            session.success(&mut engine, setting, false);
        }
        let plan = data_rows(&session.success(&mut engine, &format!("EXPLAIN {sql}"), false));
        assert!(
            plan.iter().any(|line| line.starts_with("HashAggregate")),
            "{name}: {plan:?}"
        );
        if let Some(scan) = scan {
            assert!(
                plan.iter().any(|line| line.contains(scan)),
                "{name}: {plan:?}"
            );
        }
        data_rows(&session.success(&mut engine, sql, false))
    } else {
        Vec::new()
    };
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut other = ConfiguredTransactionSession::new(&config, &mut budget).with_connection_id(2);
    // The object service runs on its own thread, as a real one would: a
    // spooled result's external runs write synchronously.
    let mut network = config.clone();
    let objects = HttpObjectServer::start(&mut network);
    replace_uncached_blocks(&mut engine, &network);

    let mut conn = Conn::new(&config, &mut budget).unwrap();
    let (mut client, server) = socket_pair();
    conn.open(server, 1).unwrap();
    conn.enter_ready_for_tests(&engine);
    let auth = AuthContext {
        mode: crate::pg::auth::AuthMode::Trust,
        password: String::new(),
        scram: None,
    };
    let sql = "SELECT id, code FROM cold_orders";
    client
        .write_all(&match request {
            ColdRequest::Select => query(sql),
            ColdRequest::UnionQuery => query(
                "SELECT id, code FROM cold_orders WHERE id <= 160 UNION ALL \
                 SELECT id, code FROM cold_orders WHERE id > 160",
            ),
            ColdRequest::Derived => {
                query("SELECT id, code FROM (SELECT id, code FROM cold_orders) s")
            }
            ColdRequest::Cte => query(
                "WITH c AS NOT MATERIALIZED (SELECT id, code FROM cold_orders) \
                 SELECT id, code FROM c",
            ),
            ColdRequest::View => query("SELECT ident, code FROM cold_view"),
            ColdRequest::Union => paged_request(
                "SELECT id, code FROM cold_orders WHERE id <= 160 UNION ALL \
                 SELECT id, code FROM cold_orders WHERE id > 160",
                50,
            ),
            ColdRequest::Paged => paged_request(sql, 50),
            ColdRequest::RightJoinQuery => query(
                "SELECT b.id, b.code FROM cold_orders a RIGHT JOIN cold_orders b ON a.id = b.id",
            ),
            ColdRequest::FullJoinQuery => query(
                "SELECT a.id, a.code FROM cold_orders a FULL JOIN cold_orders b ON a.id = b.id",
            ),
            ColdRequest::SemiJoinQuery | ColdRequest::PagedSemiJoin => {
                let sql = "SELECT a.id, a.code FROM cold_orders a \
                           WHERE EXISTS (SELECT 1 FROM cold_orders b WHERE b.id = a.id)";
                if paged {
                    paged_request(sql, 50)
                } else {
                    query(sql)
                }
            }
            ColdRequest::AntiJoinQuery | ColdRequest::PagedAntiJoin => {
                let sql = "SELECT a.id, a.code FROM cold_orders a WHERE NOT EXISTS \
                           (SELECT 1 FROM cold_orders b WHERE b.id = a.id AND b.code <> a.code)";
                if paged {
                    paged_request(sql, 50)
                } else {
                    query(sql)
                }
            }
            ColdRequest::OrderedSemiJoin | ColdRequest::PagedTopN => {
                let mut wire = Vec::new();
                let work_mem = if request == ColdRequest::PagedTopN {
                    "SET work_mem = '256kB'"
                } else {
                    "SET work_mem = '64kB'"
                };
                for setting in [work_mem, "SET enable_mergejoin = off"] {
                    wire.extend(parse_and_bind(setting));
                    wire.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
                }
                let mut sql = String::from("SELECT a.id, a.code FROM cold_orders a \
                    WHERE EXISTS (SELECT 1 FROM cold_orders b WHERE b.id = a.id) ORDER BY a.id DESC");
                if request == ColdRequest::PagedTopN {
                    sql.push_str(" LIMIT 180 OFFSET 4");
                }
                wire.extend(paged_request(&sql, 50));
                wire
            }
            ColdRequest::OrderedJoinQuery => query(
                "SET enable_hashjoin = off; SET enable_nestloop = off; \
                 SELECT a.id, a.code FROM cold_orders a JOIN cold_orders b ON a.id = b.id ORDER BY a.id DESC",
            ),
            ColdRequest::OrderedIndexQuery => query(&format!(
                "{}; {}; {ORDERED_INDEX}", index_settings[0], index_settings[1],
            )),
            ColdRequest::OrderedIndexPortal | ColdRequest::OrderedIndexOnlyPortal => {
                let mut wire = Vec::new();
                for setting in index_settings {
                    wire.extend(parse_and_bind(setting));
                    wire.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
                }
                wire.extend(paged_request(ORDERED_INDEX, 50));
                wire
            }
            ColdRequest::PagedLateral(true) => {
                let mut wire = Vec::new();
                for setting in index_settings {
                    wire.extend(parse_and_bind(setting));
                    wire.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
                }
                wire.extend(paged_request(INDEXED_LATERAL, 50));
                wire
            }
            ColdRequest::LateralQuery | ColdRequest::PagedLateral(false) => {
                let sql = "SELECT s.id, s.code FROM cold_orders a CROSS JOIN LATERAL \
                 (SELECT b.id, b.code FROM cold_orders b WHERE b.id >= a.id LIMIT 320) s \
                 WHERE a.id = 1";
                if paged { paged_request(sql, 50) } else { query(sql) }
            }
            ColdRequest::PagedSortedLateral => paged_request(
                "SELECT s.id, s.code FROM cold_orders a CROSS JOIN LATERAL \
                 (SELECT b.id, b.code FROM cold_orders b WHERE b.id >= a.id \
                  ORDER BY b.id + 0 LIMIT 320) s WHERE a.id = 1",
                50,
            ),
            ColdRequest::PagedNestedLateral => paged_request(
                "SELECT s.id, s.code FROM cold_orders a CROSS JOIN LATERAL \
                 (SELECT t.id, t.code FROM cold_orders b CROSS JOIN LATERAL \
                  (SELECT b.id, b.code OFFSET 0) t WHERE b.id >= (SELECT a.id) \
                  ORDER BY b.id + 0 LIMIT 320) s WHERE a.id = 1",
                50,
            ),
            ColdRequest::PagedLateralWith => paged_request(
                "WITH src AS MATERIALIZED (SELECT id, code FROM cold_orders) \
                 SELECT s.id, s.code FROM generate_series(1,1) a(id) CROSS JOIN LATERAL \
                 (SELECT b.id, b.code FROM src b WHERE b.id >= a.id \
                  ORDER BY b.id + 0 LIMIT 320) s",
                50,
            ),
            ColdRequest::PagedWideLateral => paged_request(
                "SELECT s.id, s.code FROM cold_orders a \
                 CROSS JOIN (VALUES (1)) b(n) CROSS JOIN (VALUES (1)) c(n) \
                 CROSS JOIN (VALUES (1)) d(n) CROSS JOIN (VALUES (1)) e(n) \
                 CROSS JOIN (VALUES (1)) f(n) CROSS JOIN (VALUES (1)) g(n) \
                 CROSS JOIN (VALUES (1)) h(n) CROSS JOIN (VALUES (1)) i(n) \
                 CROSS JOIN LATERAL \
                 (SELECT b.id, b.code FROM cold_orders b WHERE b.id >= a.id + i.n - 1 \
                  ORDER BY b.id + 0 LIMIT 320) s WHERE a.id = 1",
                50,
            ),
            ColdRequest::GroupedJoinQuery | ColdRequest::GroupedJoin => {
                let sql = "SELECT a.id, a.code, count(*), sum(length(b.code)) \
                           FROM cold_orders a JOIN cold_orders b ON a.id = b.id \
                           GROUP BY a.id, a.code ORDER BY a.id, a.code";
                if paged { paged_request(sql, 50) } else { query(sql) }
            }
            ColdRequest::HashedJoin => paged_request(HASHED_JOIN, 50),
            ColdRequest::HashedJoinQuery => query(COLLECTED_JOIN),
            ColdRequest::HashedTable(_) => {
                let (sql, _, settings) = hash_query.expect("hash grouping request");
                if paged {
                    let mut wire = Vec::new();
                    for &setting in settings {
                        wire.extend(parse_and_bind(setting));
                        wire.extend_from_slice(&message(b'E', b"\0\0\0\0\0"));
                    }
                    wire.extend(paged_request(sql, 50));
                    wire
                } else {
                    query(sql)
                }
            }
            ColdRequest::SpooledJoin => query(
                "SELECT a.id, a.code FROM cold_orders a \
                 JOIN (SELECT id FROM cold_orders OFFSET 0) b ON a.id = b.id",
            ),
            ColdRequest::CteTwice => query(
                "WITH c AS NOT MATERIALIZED (SELECT id, code FROM cold_orders) \
                 SELECT a.id, a.code FROM c a JOIN c b ON a.id = b.id",
            ),
            ColdRequest::DerivedSelfJoin => query(
                "SELECT a.id, a.code FROM (SELECT id, code FROM cold_orders) a \
                 JOIN (SELECT id FROM cold_orders) b ON a.id = b.id",
            ),
            ColdRequest::Subquery => paged_request(
                "SELECT id, code FROM cold_orders \
                 WHERE id >= (SELECT min(id) FROM cold_orders) AND EXISTS (SELECT 1)",
                50,
            ),
            ColdRequest::SpilledSortQuery => query(
                "SET work_mem = '64kB'; SELECT id, code FROM cold_orders ORDER BY id DESC",
            ),
            ColdRequest::PagedSpilledSort => {
                let mut wire = spilled_sort_work_mem();
                wire.extend(paged_request(
                    "SELECT id, code FROM cold_orders ORDER BY id DESC",
                    50,
                ));
                wire
            }
            ColdRequest::PagedSpilledDistinctOn => {
                let mut wire = spilled_sort_work_mem();
                wire.extend(paged_request(
                    "SELECT DISTINCT ON (id) id, code FROM cold_orders ORDER BY id DESC, code",
                    50,
                ));
                wire
            }
            ColdRequest::PagedSpilledMerges => {
                let mut wire = spilled_sort_work_mem();
                wire.extend(paged_request(
                    "SELECT id, code, repeat(code, 3) FROM cold_orders ORDER BY id DESC",
                    50,
                ));
                wire
            }
            ColdRequest::PagedListCleanup => paged_request(
                "SELECT id, code FROM cold_orders \
                 WHERE id <> ALL (SELECT id + 1000 FROM cold_orders WHERE id <= 4)",
                50,
            ),
            ColdRequest::GroupedQuery => {
                query("SELECT id, max(code), count(*) FROM cold_orders GROUP BY id ORDER BY id")
            }
            ColdRequest::Join => paged_request(
                "SELECT a.id, a.code FROM cold_orders a JOIN cold_orders b ON a.id = b.id",
                50,
            ),
            ColdRequest::JoinQuery => {
                query("SELECT a.id, a.code FROM cold_orders a JOIN cold_orders b ON a.id = b.id")
            }
            ColdRequest::RightJoin => paged_request(
                "SELECT b.id, b.code FROM cold_orders a RIGHT JOIN cold_orders b ON a.id = b.id",
                50,
            ),
            ColdRequest::NestLoopQuery => query(
                "SELECT a.id, a.code FROM cold_orders a \
                 JOIN cold_orders b ON a.id <= b.id AND a.id >= b.id",
            ),
            ColdRequest::Copy => query("COPY cold_orders TO STDOUT"),
            ColdRequest::Distinct => paged_request(
                "SELECT DISTINCT id, code FROM cold_orders ORDER BY id, code",
                50,
            ),
            ColdRequest::Grouped => paged_request(
                "SELECT id, max(code), count(*) FROM cold_orders GROUP BY id ORDER BY id",
                50,
            ),
        })
        .unwrap();
    let mut poll = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(conn.stream()),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
    engine.bind_query_connection(conn.id());
    let pending =
        crate::mem::guard::forbid_alloc(|| conn.on_readable(&mut engine, KEY, &auth, None));
    assert_eq!(conn.finish_response(pending, None), After::Continue);

    let mut received = Vec::new();
    let mut yielded_after_rows = false;
    // The second query of a UNION ALL starts its own cold scan.
    let mut second_query_yielded = false;
    // Garbage blocks cleanup must delete between pages, and what it left.
    let mut cleanup: Option<(Vec<String>, usize, usize)> = None;
    let mut gets = 0usize;
    let mut fetched = 0usize;
    let mut delivered_before = 0usize;
    let mut deadline = crate::test_wait::deadline();
    loop {
        read_available(&mut client, &mut received);
        let delivered = messages(&received)
            .iter()
            .filter(|message| matches!(message.0, b'D' | b'd'))
            .count();
        if messages(&received).iter().any(|message| message.0 == b'Z') {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{name}: cold result stream stopped progressing after {gets} GETs: parked {:?}, received {:?}",
            conn.parked_wait(),
            messages(&received)
                .iter()
                .filter(|message| !matches!(message.0, b'D' | b'd'))
                .map(|message| (
                    message.0 as char,
                    String::from_utf8_lossy(message.1).into_owned()
                ))
                .collect::<Vec<_>>()
        );
        // The sort or grouping can wait while building its first output.
        let building_output = opens_before_read
            || matches!(
                request,
                ColdRequest::Grouped
                    | ColdRequest::Distinct
                    | ColdRequest::GroupedQuery
                    | ColdRequest::OrderedSemiJoin
                    | ColdRequest::PagedTopN
                    | ColdRequest::PagedSortedLateral
                    | ColdRequest::PagedNestedLateral
                    | ColdRequest::PagedLateralWith
                    | ColdRequest::PagedWideLateral
                    | ColdRequest::GroupedJoin
                    | ColdRequest::HashedJoin
                    | ColdRequest::HashedJoinQuery
                    | ColdRequest::HashedTable(_)
                    | ColdRequest::SpilledSortQuery
                    | ColdRequest::PagedSpilledSort
                    | ColdRequest::PagedSpilledDistinctOn
                    | ColdRequest::PagedSpilledMerges
            );
        if opens_before_read && conn.parked_wait() == Some(StatementWait::ObjectIo) {
            assert!(
                conn.result_stream_active(),
                "{name}: read before its stream opened"
            );
        }
        if conn.parked_wait() == Some(StatementWait::ObjectIo)
            && conn.result_stream_active()
            && (building_output || !paged || delivered > 50)
            && (building_output || delivered > 0)
            && !yielded_after_rows
        {
            yielded_after_rows = true;
            // The stream owns a pending GET, yet the worker serves another
            // session's cached query in the meantime.
            assert!(engine.test_maintenance().block_reads_pending());
            assert_eq!(
                data_rows(&other.success(&mut engine, "SELECT 42", true)),
                ["42"]
            );
            engine.bind_query_connection(conn.id());
        }
        if conn.parked_wait() == Some(StatementWait::ObjectIo)
            && conn.result_stream_active()
            && delivered >= 160
        {
            second_query_yielded = true;
        }
        if request == ColdRequest::PagedListCleanup && cleanup.is_none() && delivered >= 50 {
            // The portal holds its list run between client reads, where
            // cleanup runs: the run's files must survive it.
            let blocks = format!("{}blocks/", config.object_store_prefix);
            let lsn = engine.storage.lsn();
            let mut publisher = engine.test_publisher();
            let checkpointer = publisher.ckpt.as_mut().unwrap();
            let orphans = checkpointer.put_orphan_blocks_for_test(8);
            let before = namespace.borrow().object_keys(&blocks).len();
            checkpointer.schedule_file_cleanup(lsn);
            checkpointer.finish_maintenance(&engine.storage).unwrap();
            drop(publisher);
            cleanup = Some((
                orphans,
                before,
                namespace.borrow().object_keys(&blocks).len(),
            ));
        }
        let served = objects.requests.load(std::sync::atomic::Ordering::Relaxed);
        let fetched_now = if served != gets {
            objects.fetched.lock().unwrap().len()
        } else {
            fetched
        };
        if fetched_now > fetched || delivered > delivered_before {
            deadline = crate::test_wait::deadline();
        }
        fetched = fetched_now;
        gets = served;
        delivered_before = delivered;
        advance(&mut engine);
        assert_eq!(
            crate::mem::guard::forbid_alloc(|| conn.on_writable()),
            After::Continue
        );
        engine.bind_query_connection(conn.id());
        let generation = engine.lock_generation();
        if let Some(pending) = crate::mem::guard::forbid_alloc(|| {
            conn.retry_parked(&mut engine, KEY, generation, true)
        }) {
            assert_eq!(conn.finish_response(pending, None), After::Continue);
        }
        std::thread::yield_now();
    }
    let fetched = objects.fetched.lock().unwrap().len();
    let response = messages(&received);
    let kinds: Vec<u8> = response.iter().map(|message| message.0).collect();
    assert_eq!(
        &kinds[kinds.len() - 2..],
        b"CZ",
        "{name}: {:?}; {:?}; last allocation failure: {:?}",
        String::from_utf8_lossy(response[kinds.len() - 2].1),
        engine.result_stream_metrics(),
        crate::mem::arena::take_last_allocation_failure(),
    );
    match request {
        ColdRequest::Grouped | ColdRequest::Distinct => {
            assert_eq!(kinds.iter().filter(|kind| **kind == b's').count(), 3);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 170\0");
            // The portal opens its stream before running, and the input read
            // position survives each wait. Its one repeated GET matches an
            // ungrouped paged stream of the same table; a restarted
            // statement would read every object again.
            assert!(gets <= fetched + 1, "{gets} GETs of {}", fetched);
        }
        ColdRequest::Paged
        | ColdRequest::Union
        | ColdRequest::Join
        | ColdRequest::RightJoin
        | ColdRequest::PagedSemiJoin
        | ColdRequest::PagedAntiJoin
        | ColdRequest::OrderedIndexPortal
        | ColdRequest::OrderedIndexOnlyPortal
        | ColdRequest::OrderedSemiJoin
        | ColdRequest::PagedLateral(_)
        | ColdRequest::PagedSortedLateral
        | ColdRequest::PagedNestedLateral
        | ColdRequest::PagedLateralWith
        | ColdRequest::PagedWideLateral
        | ColdRequest::GroupedJoin
        | ColdRequest::HashedJoin
        | ColdRequest::HashedTable(ScanKind::Index | ScanKind::IndexOnly | ScanKind::Bitmap)
        | ColdRequest::Subquery
        | ColdRequest::PagedListCleanup
        | ColdRequest::PagedSpilledSort
        | ColdRequest::PagedSpilledDistinctOn
        | ColdRequest::PagedSpilledMerges => {
            // Each full page suspends; the unlimited Execute returns the rest.
            assert_eq!(kinds.iter().filter(|kind| **kind == b's').count(), 3);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 170\0");
        }
        ColdRequest::PagedTopN => {
            assert_eq!(kinds.iter().filter(|kind| **kind == b's').count(), 3);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 30\0");
        }
        ColdRequest::HashedTable(ScanKind::Seq) => {
            assert_eq!(kinds.iter().filter(|kind| **kind == b'T').count(), 1);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 320\0");
            // An attempt before opening would read the hash table's input
            // twice. A table scan can repeat just its last GET.
            assert!(gets <= fetched + 1, "{gets} GETs of {}", fetched);
        }
        ColdRequest::HashedJoinQuery => {
            assert_eq!(kinds.iter().filter(|kind| **kind == b'T').count(), 1);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 320\0");
        }
        ColdRequest::Select
        | ColdRequest::Derived
        | ColdRequest::Cte
        | ColdRequest::View
        | ColdRequest::JoinQuery
        | ColdRequest::RightJoinQuery
        | ColdRequest::FullJoinQuery
        | ColdRequest::SemiJoinQuery
        | ColdRequest::AntiJoinQuery
        | ColdRequest::GroupedQuery
        | ColdRequest::GroupedJoinQuery
        | ColdRequest::OrderedIndexQuery
        | ColdRequest::OrderedJoinQuery
        | ColdRequest::LateralQuery
        | ColdRequest::SpooledJoin
        | ColdRequest::CteTwice
        | ColdRequest::DerivedSelfJoin
        | ColdRequest::NestLoopQuery
        | ColdRequest::SpilledSortQuery => {
            assert_eq!(kinds.iter().filter(|kind| **kind == b'T').count(), 1);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 320\0");
        }
        ColdRequest::UnionQuery => {
            assert_eq!(kinds.iter().filter(|kind| **kind == b'T').count(), 1);
            assert_eq!(response[kinds.len() - 2].1, b"SELECT 320\0");
            // Each query reads the table once, in the stream; an attempt
            // run before it would have read every object a second time.
            assert!(gets <= 2 * fetched + 2, "{gets} GETs of {}", fetched);
        }
        ColdRequest::Copy => {
            assert_eq!(kinds[0], b'H');
            assert_eq!(response[kinds.len() - 2].1, b"COPY 320\0");
            let lines: Vec<_> = response
                .iter()
                .filter(|message| message.0 == b'd')
                .collect();
            assert_eq!(lines.len(), 320);
            for (index, line) in lines.iter().enumerate() {
                let text = core::str::from_utf8(line.1).unwrap().trim_end_matches('\n');
                let (id, code) = text.split_once('\t').unwrap();
                assert_eq!(id, (index + 1).to_string());
                assert_eq!(checksum(code.as_bytes()), expected[index]);
            }
        }
    }
    let rows: Vec<_> = response
        .iter()
        .filter(|message| message.0 == b'D')
        .collect();
    assert_eq!(
        rows.len(),
        match request {
            ColdRequest::Copy => 0,
            ColdRequest::PagedTopN => 180,
            _ => 320,
        }
    );
    for (index, row) in rows.iter().enumerate() {
        let values = fields(row.1);
        if hash_query.is_some() {
            let reference: Vec<_> = group_order[index].split('|').map(str::as_bytes).collect();
            assert_eq!(values, reference);
            continue;
        }
        let index = match request {
            ColdRequest::OrderedIndexQuery
            | ColdRequest::OrderedIndexPortal
            | ColdRequest::OrderedIndexOnlyPortal
            | ColdRequest::OrderedJoinQuery
            | ColdRequest::OrderedSemiJoin
            | ColdRequest::SpilledSortQuery
            | ColdRequest::PagedSpilledSort
            | ColdRequest::PagedSpilledDistinctOn
            | ColdRequest::PagedSpilledMerges => expected.len() - 1 - index,
            ColdRequest::PagedTopN => expected.len() - 5 - index,
            _ => index,
        };
        assert_eq!(values[0], (index + 1).to_string().as_bytes());
        assert_eq!(checksum(values[1]), expected[index]);
        if request == ColdRequest::PagedSpilledMerges {
            assert_eq!(values[2], values[1].repeat(3));
        }
        if matches!(
            request,
            ColdRequest::Grouped
                | ColdRequest::GroupedQuery
                | ColdRequest::GroupedJoin
                | ColdRequest::GroupedJoinQuery
        ) {
            assert_eq!(values[2], b"1");
        }
        if matches!(
            request,
            ColdRequest::GroupedJoin | ColdRequest::GroupedJoinQuery
        ) {
            assert_eq!(values[3], b"1024");
        }
    }
    let metrics = engine.result_stream_metrics();
    if request == ColdRequest::SpooledJoin {
        // It ran in the general executor, which wrote its derived table's run.
        assert_eq!(metrics.opened, 0);
        assert!(objects.uploads.load(std::sync::atomic::Ordering::Relaxed) > 0);
    } else {
        // Every shape here streams; one that silently spooled would read
        // and hold its whole result first.
        assert_eq!(metrics.opened, 1, "{name}: {metrics:?}");
        assert_eq!(
            metrics.spooled_shape + metrics.spooled_capacity + metrics.spooled_effects,
            0,
            "{name}: {metrics:?}"
        );
        assert!(
            yielded_after_rows,
            "{name}: a cold read must yield while streaming ({gets} GETs, {fetched} fetched)"
        );
    }
    if spilled_sort {
        // The sort wrote its rows to object storage rather than holding
        // them, and returned every lease once the statement ended.
        assert!(objects.uploads.load(std::sync::atomic::Ordering::Relaxed) > 0);
        drop(
            engine
                .storage
                .plan_build()
                .lease::<u8>(SPILLED_SORT_PLAN_BUILD)
                .expect("the spilled sort returned its leases"),
        );
    }
    if request == ColdRequest::PagedListCleanup {
        let (orphans, before, after) = cleanup.expect("cleanup ran between pages");
        // The pass deleted garbage, yet the portal's run stayed readable.
        assert!(
            orphans
                .iter()
                .all(|key| namespace.borrow().object_bytes(key).is_none())
        );
        assert!(
            after <= before - orphans.len(),
            "{after} blocks after {before}"
        );
    }
    if ordered_index || indexed_lateral {
        let usage = other.success(
            &mut engine,
            "SELECT idx_scan > 0 FROM pg_stat_user_indexes WHERE indexrelname = 'cold_orders_id'",
            true,
        );
        assert_eq!(
            data_rows(&usage),
            ["t"],
            "{name}: retained index scan was counted"
        );
    }
    if matches!(request, ColdRequest::Union | ColdRequest::UnionQuery) {
        assert!(second_query_yielded, "the second query's cold scan yields");
    }
    drop(conn.close());
    drop((other, engine, objects));
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}

/// A PL/pgSQL function whose `FOR ... IN EXECUTE` loop runs `EXPLAIN
/// ANALYZE` of writes to cold tables: the body waits on each uncached block
/// its writes read and resumes where it stopped.
#[test]
fn explain_analyze_writes_in_a_function_loop_resume_on_cold_reads() {
    let name = "result-stream-function-writes";
    let mut config = test_config(name);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.memtable_bytes = 256 << 10;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let _namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 229);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    for setup in [
        "CREATE TABLE wh(id int, v text)",
        "INSERT INTO wh SELECT g, 'x' || g FROM generate_series(1, 1000) g",
        "CREATE TABLE wk(id int PRIMARY KEY, v text, w int)",
        "CREATE INDEX wk_w ON wk(w)",
        "INSERT INTO wk SELECT g, 'y', g FROM generate_series(1, 2000) g",
    ] {
        session.success(&mut engine, setup, false);
    }
    session.success(
        &mut engine,
        "CREATE FUNCTION buffers(query text) RETURNS SETOF text LANGUAGE plpgsql AS $$ \
         DECLARE line text; \
         BEGIN \
           FOR line IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) ' \
             || query LOOP \
           END LOOP; \
           FOR line IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) ' \
             || query LOOP \
             RETURN NEXT line; \
           END LOOP; \
         END $$",
        false,
    );
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    // The writes commit to the local WAL: the simulated store's uploads
    // allocate.
    config.wal_upload = false;
    config.wal_upload_sync = false;
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut network = config.clone();
    let objects = HttpObjectServer::start(&mut network);
    replace_uncached_blocks(&mut engine, &network);
    let mut conn = Conn::new(&config, &mut budget).unwrap();
    let (mut client, server) = socket_pair();
    conn.open(server, 1).unwrap();
    conn.enter_ready_for_tests(&engine);

    for (write, target) in [
        ("INSERT INTO wh VALUES (5000, ''a'')", "Insert on wh"),
        (
            "INSERT INTO wh SELECT g, ''z'' FROM generate_series(1, 1000) g",
            "Insert on wh",
        ),
        (
            "INSERT INTO wk SELECT g + 3000, ''y'', g FROM generate_series(1, 2) g \
             ON CONFLICT DO NOTHING",
            "Insert on wk",
        ),
    ] {
        let request = query(&format!("SELECT buffers('{write}')"));
        let (response, _) = drive_until(
            &mut engine,
            &mut conn,
            &mut client,
            &request,
            b'Z',
            &objects,
        );
        let response = messages(&response);
        let error = response.iter().find(|message| message.0 == b'E');
        assert!(
            error.is_none(),
            "{write}: {}",
            String::from_utf8_lossy(error.map_or(&[][..], |message| message.1))
        );
        let first = response.iter().find(|message| message.0 == b'D').unwrap();
        assert!(
            fields(first.1)[0].starts_with(target.as_bytes()),
            "{write}: {}",
            String::from_utf8_lossy(fields(first.1)[0])
        );
    }
    drop(conn.close());
    drop((engine, objects));
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}
