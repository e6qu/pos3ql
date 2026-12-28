use super::object_reads::{
    accept, advance, read_request, replace_blocks, replace_uncached_blocks, reply,
};
use super::*;
use crate::sql::cursor::CursorScroll;
use crate::storage::{RowCursor, RowCursorBuffers, SpilledRowRepresentation};
use crate::store::{BlockStore, StoreError};
use std::net::TcpListener;
use std::time::Instant;

#[derive(Clone, Copy)]
enum SavedRows {
    Columns,
    Overflow,
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |state, byte| {
        (state ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

fn object_key<'a>(request: &'a str, prefix: &str) -> &'a str {
    request
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .strip_prefix(prefix)
        .unwrap()
}

#[test]
fn cold_partition_select_does_not_count_discarded_scan_attempts() {
    let mut config = test_config("cold-partition-scan-counters");
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("partition-scan-counters-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 1 << 20;
    config.disk_cache_bytes = 0;
    config.memtable_bytes = 8 << 20;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 227);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    // The test store allocates its journal writes during fixture setup.
    session.success(
        &mut engine,
        "CREATE TABLE cold_partition(id int, payload text) PARTITION BY RANGE (id);
         CREATE TABLE cold_partition_low PARTITION OF cold_partition FOR VALUES FROM (0) TO (10);
         CREATE TABLE cold_partition_high PARTITION OF cold_partition FOR VALUES FROM (10) TO (20);
         INSERT INTO cold_partition VALUES (1,'a'), (2,'b'), (11,'c'), (12,'d')",
        false,
    );
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();

    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut network = config.clone();
    network.object_store_sim = false;
    network.object_store_endpoint = listener.local_addr().unwrap().to_string();
    network.object_store_access_key = "test-access".to_owned();
    network.object_store_secret_key = "test-secret".to_owned();
    replace_blocks(&mut engine, &network, config.block_cache_bytes);
    session.success(&mut engine, "BEGIN", true);
    session.send.clear();
    session.arena.reset();

    let prefix = format!("/{}/", config.object_store_bucket);
    let owner = ExecutionIdentity::new(1, engine.execution_identity().database_oid).read_owner();
    let mut waited = false;
    let mut deadline = crate::test_wait::deadline();
    loop {
        advance(&mut engine);
        let previous = engine.replace_read_owner(Some(owner));
        let outcome = crate::mem::guard::forbid_alloc(|| {
            engine.execute_simple_from_steps(
                "SELECT id, payload FROM cold_partition ORDER BY id",
                0,
                &mut session.arena,
                &mut session.transaction,
                &mut session.pool,
                &mut session.cursors,
                &session.guc,
                &mut Responder::new(&mut session.send),
                session.connection_id,
                false,
            )
        })
        .unwrap();
        let _ = engine.replace_read_owner(previous);
        match outcome {
            ExecutionStatus::Complete => break,
            ExecutionStatus::Blocked {
                wait, output_mark, ..
            } => {
                assert_eq!(wait, StatementWait::ObjectIo);
                output_mark.truncate_unsent(&mut session.send);
                session.arena.recycle_front();
                waited = true;
            }
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let request = read_request(&mut engine, &mut stream);
                let body = namespace
                    .borrow()
                    .object_bytes(object_key(&request, &prefix))
                    .unwrap()
                    .to_vec();
                reply(&mut stream, &request, &body);
                deadline = crate::test_wait::deadline();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "cold partition scan did not advance"
                );
                std::thread::yield_now();
            }
            Err(error) => panic!("cold partition accept: {error}"),
        }
    }
    assert!(waited, "the query must restart across a cold read");
    assert!(error_sqlstates(session.send.readable()).is_empty());
    assert_eq!(
        data_rows(session.send.readable()),
        ["1|a", "2|b", "11|c", "12|d"]
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT seq_scan, seq_tup_read FROM pg_stat_xact_user_tables
             WHERE relname IN ('cold_partition_low', 'cold_partition_high') ORDER BY relname",
            true,
        )),
        ["1|2", "1|2"],
    );
    session.success(&mut engine, "ROLLBACK", true);
}

#[test]
fn cursor_retained_cold_fetch_resumes_after_delivered_rows() {
    cold_cursor_fetch(
        "SELECT id,code FROM cold_orders",
        1,
        0,
        320,
        CursorScroll::NoScroll,
        17,
    );
}

#[test]
fn cursor_retained_cold_filter_resumes_after_rejected_and_delivered_rows() {
    cold_cursor_fetch(
        "SELECT id*2/2,code FROM cold_orders WHERE id%2=0 AND code<>''",
        2,
        0,
        160,
        CursorScroll::NoScroll,
        17,
    );
}

#[test]
fn cursor_retained_cold_row_bounds_resume_skips_and_stop_early() {
    cold_cursor_fetch(
        "SELECT id,code FROM cold_orders WHERE id%2=0 LIMIT 71 OFFSET 9",
        2,
        9,
        71,
        CursorScroll::NoScroll,
        17,
    );
}

#[test]
fn cursor_retained_cold_scroll_reuses_history_after_storage_waits() {
    cold_cursor_fetch(
        "SELECT id,code FROM cold_orders WHERE id%2=0 LIMIT 71 OFFSET 9",
        2,
        9,
        71,
        CursorScroll::Scroll,
        17,
    );
}

#[test]
fn cursor_retained_cold_default_mode_resumes_and_scrolls() {
    cold_cursor_fetch(
        "SELECT id,code FROM cold_orders WHERE id%2=0 LIMIT 71 OFFSET 9",
        2,
        9,
        71,
        CursorScroll::Default,
        17,
    );
}

#[test]
fn cursor_retained_cold_case_resumes_conditions_and_selected_values() {
    cold_cursor_fetch(
        "SELECT CASE WHEN id>0 THEN id ELSE 0 END, \
         CASE WHEN id%2=0 THEN code ELSE 'unused' END FROM cold_orders \
         WHERE CASE WHEN id%2=0 THEN id>0 ELSE FALSE END LIMIT 70 OFFSET 10",
        2,
        10,
        70,
        CursorScroll::NoScroll,
        17,
    );
}

#[test]
fn cursor_retained_cold_arrays_resume_values_and_filters() {
    cold_cursor_fetch(
        "SELECT (ARRAY[id,0])[1],code FROM cold_orders \
         WHERE (ARRAY[id%2,1])[1]=0 LIMIT 69 OFFSET 11",
        2,
        11,
        69,
        CursorScroll::NoScroll,
        23,
    );
}

#[test]
fn materialized_with_cursor_resumes_between_cold_blocks() {
    cold_cursor_fetch(
        "WITH input AS MATERIALIZED (SELECT id,code FROM cold_orders WHERE id%2=0) \
         SELECT id,code FROM input LIMIT 151 OFFSET 2",
        2,
        2,
        151,
        CursorScroll::NoScroll,
        19,
    );
}

fn cold_cursor_fetch(
    select: &str,
    stride: i32,
    skip: i32,
    take: i32,
    mode: CursorScroll,
    batch: i32,
) {
    use crate::sql::cursor::FetchMotion;

    let (scroll, scrollable, mode_name) = match mode {
        CursorScroll::NoScroll => ("NO SCROLL", false, "no-scroll"),
        CursorScroll::Scroll => ("SCROLL", true, "scroll"),
        CursorScroll::Default => ("", true, "default"),
    };
    let mut config = test_config(&format!(
        "cursor-retained-cold-fetch-{stride}-{skip}-{take}-{mode_name}"
    ));
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!(
        "retained-cursor-{stride}-{skip}-{take}-{mode_name}-{}",
        std::process::id()
    );
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.max_spill_generations_per_table = 2;
    config.memtable_bytes = 8 << 20;
    config.cursor_bytes = if scrollable { 512 << 10 } else { 32 << 10 };
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 227);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE cold_orders(id integer, code text)",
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
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut other = ConfiguredTransactionSession::new(&config, &mut budget).with_connection_id(2);
    listener.set_nonblocking(true).unwrap();
    let mut network = config.clone();
    network.object_store_sim = false;
    network.object_store_endpoint = listener.local_addr().unwrap().to_string();
    network.object_store_access_key = "test-access".to_owned();
    network.object_store_secret_key = "test-secret".to_owned();
    replace_uncached_blocks(&mut engine, &network);
    session.success(
        &mut engine,
        &format!(
            "BEGIN; \
            DECLARE empty_cold NO SCROLL CURSOR FOR SELECT id FROM cold_orders WHERE FALSE; \
            FETCH ALL FROM empty_cold; CLOSE empty_cold; \
            DECLARE cold {scroll} CURSOR FOR {select}"
        ),
        true,
    );
    assert!(
        !engine.test_maintenance().block_reads_pending(),
        "DECLARE must not read saved row contents"
    );
    let (slot, _) = session
        .cursors
        .read_request("cold", FetchMotion::Count(1), false)
        .unwrap()
        .expect("retained physical plan");
    assert_eq!(session.cursors.produced_rows(slot), 0);
    let prefix = format!("/{}/", config.object_store_bucket);
    let owner = ExecutionIdentity::new(1, engine.execution_identity().database_oid).read_owner();
    let mut count = 0;
    let mut waited_after_prefix = false;
    let mut waited_inside_fetch = false;
    let mut wait_positions = Vec::new();
    let fetch = format!("FETCH FORWARD {batch} FROM cold");
    let mut deadline = crate::test_wait::deadline();
    session.send.clear();
    session.arena.reset();
    loop {
        advance(&mut engine);
        let previous = engine.replace_read_owner(Some(owner));
        let result = crate::mem::guard::forbid_alloc(|| {
            engine.execute_simple_from_steps(
                &fetch,
                0,
                &mut session.arena,
                &mut session.transaction,
                &mut session.pool,
                &mut session.cursors,
                &session.guc,
                &mut Responder::new(&mut session.send),
                session.connection_id,
                false,
            )
        })
        .unwrap();
        let _ = engine.replace_read_owner(previous);
        match result {
            ExecutionStatus::Complete => {
                assert!(
                    error_sqlstates(session.send.readable()).is_empty(),
                    "{}",
                    String::from_utf8_lossy(session.send.readable())
                );
                let fetched = data_rows(session.send.readable());
                if fetched.is_empty() {
                    assert_eq!(command_tags(session.send.readable()), ["FETCH 0"]);
                    break;
                }
                let rows = (take - count).min(batch);
                assert_eq!(fetched.len(), rows as usize);
                assert_eq!(
                    command_tags(session.send.readable()),
                    [format!("FETCH {rows}")]
                );
                for fetched in &fetched {
                    let (id, code) = fetched.split_once('|').unwrap();
                    let id = id.parse::<i32>().unwrap();
                    assert_eq!(id, (skip + count + 1) * stride);
                    assert_eq!(checksum(code.as_bytes()), expected[(id - 1) as usize]);
                    count += 1;
                }
                assert_eq!(session.cursors.produced_rows(slot), count as usize);
                assert_eq!(session.cursors.buffered_rows(slot), rows as usize);
                session.send.clear();
                session.arena.reset();
                deadline = crate::test_wait::deadline();
            }
            ExecutionStatus::Blocked {
                output_mark, wait, ..
            } => {
                assert_eq!(wait, StatementWait::ObjectIo);
                output_mark.truncate_unsent(&mut session.send);
                assert!(
                    session.send.readable().is_empty(),
                    "a suspended FETCH must not emit a partial response"
                );
                waited_after_prefix |= count != 0;
                let position = (count, session.cursors.produced_rows(slot));
                if wait_positions.last() != Some(&position) {
                    wait_positions.push(position);
                }
                if session.cursors.produced_rows(slot) > count as usize && !waited_inside_fetch {
                    waited_inside_fetch = true;
                    assert_eq!(
                        data_rows(&other.success(&mut engine, "SELECT 42", true)),
                        ["42"]
                    );
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut engine, &mut stream);
                        let body = namespace
                            .borrow()
                            .object_bytes(object_key(&request, &prefix))
                            .unwrap()
                            .to_vec();
                        reply(&mut stream, &request, &body);
                        deadline = crate::test_wait::deadline();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "retained FETCH did not advance");
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("retained FETCH accept: {error}"),
                }
            }
        }
    }
    assert_eq!(count, take);
    assert!(
        waited_inside_fetch,
        "a fetch must retain buffered rows while another connection runs: {wait_positions:?}"
    );
    assert!(
        waited_after_prefix,
        "saved rows must wait after delivering a prefix"
    );
    if scrollable {
        for (motion, id) in [
            ("LAST", (skip + take) * stride),
            ("PRIOR", (skip + take - 1) * stride),
        ] {
            let fetched = session.success(&mut engine, &format!("FETCH {motion} FROM cold"), true);
            let rows = data_rows(&fetched);
            assert_eq!(rows.len(), 1);
            let (number, code) = rows[0].split_once('|').unwrap();
            assert_eq!(number, id.to_string());
            assert_eq!(checksum(code.as_bytes()), expected[(id - 1) as usize]);
        }
    }
    let statistics = session.success(
        &mut engine,
        "SELECT seq_scan,seq_tup_read FROM pg_stat_xact_user_tables WHERE relname='cold_orders'",
        true,
    );
    // One scan; a scrollable cursor moving back reads rows again from the
    // first row, and those reads count too.
    let statistics = data_rows(&statistics);
    let (scans, read) = statistics[0].split_once('|').unwrap();
    assert_eq!(scans, "1");
    let read: i32 = read.parse().unwrap();
    if scrollable {
        assert!(read > (skip + take) * stride, "{read}");
    } else {
        assert_eq!(read, (skip + take) * stride);
    }
    session.success(&mut engine, "CLOSE cold; ROLLBACK", true);
}

fn held_query_read(mode: crate::config::TransactionMode, saved: SavedRows, cancel: bool) {
    let kind = match saved {
        SavedRows::Columns => "columns",
        SavedRows::Overflow => "overflow",
    };
    let label = format!("query-held-{mode:?}-{kind}-{cancel}").to_lowercase();
    let mut config = test_config(&label);
    config.transaction_mode = mode;
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{label}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    // Two demanded columns, one lookahead and an independent client's read.
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.max_tables = 4;
    config.row_overlay_slots = 512;
    config.max_spill_generations_per_table = 2;
    config.memtable_bytes = 8 << 20;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 227);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE saved_input(id integer, code text)",
        false,
    );
    let (rows, width) = match saved {
        SavedRows::Columns => (320, 1024),
        SavedRows::Overflow => (3, 320_000),
    };
    let mut insert = String::from("INSERT INTO saved_input VALUES ");
    let mut expected = Vec::with_capacity(rows);
    for id in 1..=rows {
        if id != 1 {
            insert.push(',');
        }
        insert.push_str(&format!("({id},'"));
        let start = insert.len();
        let mut random = id as u64;
        for _ in 0..width {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            insert.push(char::from(b'a' + ((random >> 32) % 26) as u8));
        }
        expected.push(checksum(&insert.as_bytes()[start..]));
        insert.push_str("')");
    }
    session.success(&mut engine, &insert, false);
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE cached_input(id integer); INSERT INTO cached_input VALUES(42)",
        false,
    );
    let table = engine.storage.find_table("public", "saved_input").unwrap();
    let foreground = engine
        .storage
        .table(table)
        .spill_generations()
        .handle(0)
        .unwrap()
        .filter;
    let mut foreground_hash = [0; 64];
    foreground.write_key(&mut foreground_hash);
    let foreground_key = format!(
        "{}blocks/{}",
        config.object_store_prefix,
        core::str::from_utf8(&foreground_hash).unwrap()
    );
    let state_bytes = RowCursor::position_bytes(
        config.row_overlay_slots,
        config.max_spill_generations_per_table,
    )
    .unwrap();
    let mut reader_budget =
        Budget::new(RowCursorBuffers::allocation_bytes(&config) + state_bytes + (1 << 20));
    let mut cursor = RowCursor::closed();
    let mut buffers = RowCursorBuffers::new(&config, &mut reader_budget).unwrap();
    let state = Arena::new(&mut reader_budget, "held query positions", state_bytes).unwrap();
    let mut output = Arena::new(&mut reader_budget, "held query row", 1 << 20).unwrap();
    assert_eq!(reader_budget.remaining(), 0);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut network = config.clone();
    network.object_store_sim = false;
    network.object_store_endpoint = listener.local_addr().unwrap().to_string();
    network.object_store_access_key = "test-access".to_owned();
    network.object_store_secret_key = "test-secret".to_owned();
    replace_uncached_blocks(&mut engine, &network);
    {
        let _snapshot = engine
            .storage
            .nested_statement_snapshot(engine.storage.lsn());
        crate::mem::guard::forbid_alloc(|| cursor.open(&engine.storage, table, 0, &state)).unwrap();
    }
    assert!(
        !engine.test_maintenance().block_reads_pending(),
        "capturing a query source must not fetch its rows"
    );
    let blocks = engine.test_publisher().ckpt.as_ref().unwrap().block_stack();
    let prefix = format!("/{}/", config.object_store_bucket);
    let query_owner =
        ExecutionIdentity::new(31, engine.execution_identity().database_oid).read_owner();
    let other_owner =
        ExecutionIdentity::new(32, engine.execution_identity().database_oid).read_owner();
    let mut count = 0;
    let mut tested_wait = false;
    let mut cold_read_before_first_row = false;
    let mut deadline = crate::test_wait::deadline();
    loop {
        advance(&mut engine);
        let prior = engine.replace_read_owner(Some(query_owner));
        let result = crate::mem::guard::forbid_alloc(|| {
            cursor.next(
                crate::storage::CursorScratch::Reader(&mut buffers),
                &state,
                &output,
                None,
            )
        });
        let _ = engine.replace_read_owner(prior);
        match result {
            Ok(Some(row)) => {
                let mut decoded = [Datum::Null; 2];
                let values = match row.representation() {
                    SpilledRowRepresentation::Encoded(bytes) => {
                        crate::mem::guard::forbid_alloc(|| {
                            crate::storage::rowenc::decode(
                                bytes,
                                &[ColType::Int4, ColType::Text],
                                &mut decoded,
                            )
                        })
                        .unwrap();
                        &decoded[..]
                    }
                    SpilledRowRepresentation::Values(&crate::storage::SpilledValues {
                        values,
                        ..
                    }) => values,
                };
                assert_eq!(values[0], Datum::Int4((count + 1) as i32));
                let Datum::Text(code) = values[1] else {
                    panic!("text source column")
                };
                assert_eq!(code.len(), width);
                assert_eq!(checksum(code.as_bytes()), expected[count]);
                count += 1;
                output.reset();
                deadline = crate::test_wait::deadline();
            }
            Ok(None) => break,
            Err(error) => {
                assert_eq!(error.sqlstate, sqlstate::INTERNAL_IO_WAIT);
                cold_read_before_first_row |= count == 0;
                let (mut stream, request) = match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut engine, &mut stream);
                        (stream, request)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "query input did not advance");
                        std::thread::yield_now();
                        continue;
                    }
                    Err(error) => panic!("query read accept: {error}"),
                };
                let body = namespace
                    .borrow()
                    .object_bytes(object_key(&request, &prefix))
                    .unwrap()
                    .to_vec();
                if count != 0 && count < rows && !tested_wait {
                    tested_wait = true;
                    let mut held = vec![(stream, request, body)];
                    let mut foreground_bytes = [0; crate::store::MAX_PAYLOAD];
                    let prior = engine.replace_read_owner(Some(other_owner));
                    let started = crate::mem::guard::forbid_alloc(|| {
                        blocks
                            .lock()
                            .unwrap()
                            .get(&foreground, &mut foreground_bytes)
                    });
                    let _ = engine.replace_read_owner(prior);
                    assert_eq!(started, Err(StoreError::NotReady));
                    let (mut foreground_stream, foreground_request) = loop {
                        let (stream, request) = accept(&mut engine, &listener);
                        if object_key(&request, &prefix) == foreground_key {
                            break (stream, request);
                        }
                        let body = namespace
                            .borrow()
                            .object_bytes(object_key(&request, &prefix))
                            .unwrap()
                            .to_vec();
                        held.push((stream, request, body));
                    };
                    let fds: Vec<_> = (0..config.object_store_get_slots)
                        .map(|slot| engine.test_maintenance().pending_block_read_fd(slot))
                        .collect();
                    let state_used = state.used();
                    let output_used = output.used();
                    for _ in 0..3 {
                        let prior = engine.replace_read_owner(Some(query_owner));
                        let waiting = crate::mem::guard::forbid_alloc(|| {
                            cursor.next(
                                crate::storage::CursorScratch::Reader(&mut buffers),
                                &state,
                                &output,
                                None,
                            )
                        });
                        let _ = engine.replace_read_owner(prior);
                        assert_eq!(waiting.err().unwrap().sqlstate, sqlstate::INTERNAL_IO_WAIT);
                        assert_eq!(state.used(), state_used);
                        assert_eq!(output.used(), output_used);
                        assert!(
                            (0..config.object_store_get_slots)
                                .all(|slot| engine.test_maintenance().pending_block_read_fd(slot)
                                    == fds[slot])
                        );
                    }
                    assert_eq!(
                        data_rows(&session.success(
                            &mut engine,
                            "SELECT id FROM cached_input",
                            true
                        )),
                        ["42"]
                    );
                    session.success(
                        &mut engine,
                        "BEGIN; INSERT INTO cached_input VALUES(43)",
                        true,
                    );
                    session.success(&mut engine, "COMMIT", false);
                    assert_eq!(
                        data_rows(&session.success(
                            &mut engine,
                            "SELECT count(*),sum(id) FROM cached_input",
                            true
                        )),
                        ["2|85"]
                    );
                    if cancel {
                        cursor.close();
                        engine
                            .test_publisher()
                            .ckpt
                            .as_mut()
                            .unwrap()
                            .block_reads()
                            .cancel_read_owner(query_owner);
                        assert_eq!(
                            (0..config.object_store_get_slots)
                                .filter(|slot| engine
                                    .test_maintenance()
                                    .pending_block_read_fd(*slot)
                                    .is_some())
                                .count(),
                            1
                        );
                        held.clear();
                    }
                    reply(
                        &mut foreground_stream,
                        &foreground_request,
                        namespace.borrow().object_bytes(&foreground_key).unwrap(),
                    );
                    let foreground_deadline = crate::test_wait::deadline();
                    loop {
                        advance(&mut engine);
                        let prior = engine.replace_read_owner(Some(other_owner));
                        let result = crate::mem::guard::forbid_alloc(|| {
                            blocks
                                .lock()
                                .unwrap()
                                .get(&foreground, &mut foreground_bytes)
                        });
                        let _ = engine.replace_read_owner(prior);
                        match result {
                            Ok(_) => break,
                            Err(StoreError::NotReady) => {}
                            Err(error) => panic!("independent read failed: {error:?}"),
                        }
                        assert!(
                            Instant::now() < foreground_deadline,
                            "independent read did not complete"
                        );
                        std::thread::yield_now();
                    }
                    if cancel {
                        break;
                    }
                    for (stream, request, body) in &mut held {
                        reply(stream, request, body);
                    }
                } else {
                    reply(&mut stream, &request, &body);
                }
                deadline = crate::test_wait::deadline();
            }
        }
    }
    assert!(
        cold_read_before_first_row,
        "saved input must be fetched from object storage"
    );
    assert!(
        tested_wait,
        "fixture must wait after returning a result prefix"
    );
    if cancel {
        assert!(count > 0 && count < rows);
    } else {
        assert_eq!(count, rows);
    }
    cursor.close();
    engine
        .test_publisher()
        .ckpt
        .as_mut()
        .unwrap()
        .block_reads()
        .cancel_read_owner(query_owner);
    engine
        .test_publisher()
        .ckpt
        .as_mut()
        .unwrap()
        .block_reads()
        .cancel_read_owner(other_owner);
    assert!(!engine.test_maintenance().block_reads_pending());
    replace_uncached_blocks(&mut engine, &config);
    assert!(engine.checkpoint().unwrap());
    drop((session, engine, blocks));
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    let mut cold_budget = test_engine_budget(&config, 1 << 29);
    let mut cold = Engine::new(&config, &mut cold_budget).unwrap();
    assert_eq!(
        data_rows(&run_with(
            &mut cold,
            &mut cold_budget,
            "SELECT count(*),sum(id) FROM saved_input; SELECT count(*),sum(id) FROM cached_input"
        )),
        [
            format!("{rows}|{}", rows * (rows + 1) / 2),
            "2|85".to_owned()
        ]
    );
    drop(cold);
    std::fs::remove_dir_all(&config.data_dir).unwrap();
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}

#[test]
fn query_reads_held_mvcc_columns() {
    held_query_read(
        crate::config::TransactionMode::Mvcc,
        SavedRows::Columns,
        false,
    );
}
#[test]
fn query_reads_held_locking_columns() {
    held_query_read(
        crate::config::TransactionMode::Locking,
        SavedRows::Columns,
        false,
    );
}
#[test]
fn query_reads_held_mvcc_overflow() {
    held_query_read(
        crate::config::TransactionMode::Mvcc,
        SavedRows::Overflow,
        false,
    );
}
#[test]
fn query_reads_held_locking_overflow() {
    held_query_read(
        crate::config::TransactionMode::Locking,
        SavedRows::Overflow,
        false,
    );
}
#[test]
fn query_reads_held_mvcc_cancel() {
    held_query_read(
        crate::config::TransactionMode::Mvcc,
        SavedRows::Overflow,
        true,
    );
}
#[test]
fn query_reads_held_locking_cancel() {
    held_query_read(
        crate::config::TransactionMode::Locking,
        SavedRows::Overflow,
        true,
    );
}

#[test]
fn sorted_statements_postpone_volatile_output_and_hand_off_routines_per_row() {
    let config = test_config("sorted-statement-handoff");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    // PostgreSQL 18.6 returns these rows: volatile output runs after the
    // sort, in output order.
    session.success(
        &mut engine,
        "CREATE TABLE ja(id int, v text); INSERT INTO ja VALUES (1,'a'),(2,'b'),(3,'c'); \
         CREATE TABLE jb(k int, w text); INSERT INTO jb VALUES (1,'x'),(3,'y'); \
         CREATE SEQUENCE s2; \
         CREATE FUNCTION tagf(i int) RETURNS text LANGUAGE sql AS $$ SELECT 'r' || i $$",
        true,
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT id, nextval('s2') FROM ja ORDER BY id DESC; \
             SELECT ja.id, tagf(ja.id), jb.w FROM ja LEFT JOIN jb ON jb.k = ja.id \
             ORDER BY ja.id DESC; \
             SELECT id FROM ja ORDER BY id DESC LIMIT 2 OFFSET 1; \
             SELECT tagf(id) FROM ja ORDER BY v DESC",
            true
        )),
        [
            "3|1",
            "2|2",
            "1|3",
            "3|r3|y",
            "2|r2|NULL",
            "1|r1|x",
            "2",
            "1",
            "r3",
            "r2",
            "r1"
        ]
    );
}

#[test]
fn grouped_statements_hand_off_routines_per_group_after_one_scan() {
    let config = test_config("grouped-statement-handoff");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE grouped_source(customer int, amount int); \
         INSERT INTO grouped_source VALUES (1, 10), (2, 5), (1, 7), (NULL, 1), (2, 2); \
         CREATE TABLE grouped_audit(value bigint); \
         CREATE FUNCTION grouped_write(value bigint) RETURNS bigint \
         LANGUAGE sql VOLATILE AS \
         $$INSERT INTO grouped_audit VALUES ($1); SELECT $1$$",
        true,
    );
    session.success(&mut engine, "BEGIN", true);
    // PostgreSQL 18.6 returns these rows and counts one scan of the source:
    // the routine runs once per group, after the input is read.
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT customer, grouped_write(sum(amount)) FROM grouped_source \
             GROUP BY customer HAVING grouped_write(count(*)) > 0 ORDER BY customer; \
             SELECT seq_scan, seq_tup_read FROM pg_stat_xact_user_tables \
             WHERE relid = 'grouped_source'::regclass; \
             SELECT grouped_write(max(amount)) FROM grouped_source WHERE amount < 0; \
             SELECT count(*), sum(value) FROM grouped_audit",
            true,
        )),
        ["1|17", "2|7", "NULL|1", "1|5", "NULL", "7|30"]
    );
    session.success(&mut engine, "ROLLBACK", true);
}

#[test]
fn retained_joins_apply_using_and_natural_conditions() {
    let config = test_config("retained-using-joins");
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE ju_a (id int, x text, k int); CREATE TABLE ju_b (id int, y text, k int); \
         INSERT INTO ju_a VALUES (1,'a1',10),(2,'a2',20); \
         INSERT INTO ju_b VALUES (1,'b1',10),(2,'b2',99),(3,'b3',30); \
         CREATE FUNCTION ju_tag(i int) RETURNS text LANGUAGE sql AS $$ SELECT 't' || i $$",
        true,
    );
    // A retained reader evaluates the synthesized USING and NATURAL
    // conditions, as PostgreSQL 18.6 and the general executor do.
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT count(*) FROM ju_a JOIN ju_b USING (id, k); \
             SELECT count(*) FROM ju_a JOIN ju_b USING (id); \
             SELECT count(*) FROM ju_a NATURAL JOIN ju_b; \
             SELECT ju_tag(id), k FROM ju_a NATURAL JOIN ju_b; \
             SELECT ju_tag(ju_a.id), ju_b.y FROM ju_a JOIN ju_b USING (id) ORDER BY 1",
            true,
        )),
        ["1", "2", "1", "t1|10", "t1|b1", "t2|b2"]
    );
}

#[test]
fn grouped_readers_keep_fixed_aggregate_states_per_group() {
    // 32 KiB of plan_build_bytes holds three groups' states, but not 6000
    // saved input rows: only the per-group method completes in one scan.
    let mut config = test_config("grouped-statement-fixed-states");
    config.plan_build_bytes = 32 * 1024;
    config.txn_rows = 8 * 1024;
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE fixed_source(k int, v int); \
         INSERT INTO fixed_source SELECT g % 3, g FROM generate_series(1, 6000) g; \
         CREATE FUNCTION fixed_tag(value bigint) RETURNS text \
         LANGUAGE sql AS $$SELECT 'n' || $1$$",
        true,
    );
    session.success(&mut engine, "BEGIN", true);
    // PostgreSQL 18.6 returns these rows. The grouping folds each row into
    // its group's states, so its input is read once.
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT k, fixed_tag(count(*)), sum(v), avg(v)::int, max(v) FROM fixed_source \
             GROUP BY k ORDER BY k; \
             SELECT seq_scan FROM pg_stat_xact_user_tables \
             WHERE relid = 'fixed_source'::regclass",
            true,
        )),
        [
            "0|n2000|6003000|3002|6000",
            "1|n2000|5999000|3000|5998",
            "2|n2000|6001000|3001|5999",
            "1"
        ]
    );
    // The cursor opens without scanning. Its checked casts feed numeric
    // totals and copied maxima, and backward fetches reuse saved results.
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "DECLARE fixed_groups SCROLL CURSOR FOR \
             SELECT k, count(*), max(v::text), sum(v::numeric) FROM fixed_source \
             GROUP BY k ORDER BY k; \
             SELECT seq_scan FROM pg_stat_xact_user_tables \
             WHERE relid = 'fixed_source'::regclass; \
             FETCH FORWARD 2 FROM fixed_groups; \
             FETCH PRIOR FROM fixed_groups; \
             FETCH ALL FROM fixed_groups; \
             CLOSE fixed_groups; \
             SELECT seq_scan FROM pg_stat_xact_user_tables \
             WHERE relid = 'fixed_source'::regclass",
            true,
        )),
        [
            "1",
            "0|2000|999|6003000",
            "1|2000|997|5999000",
            "0|2000|999|6003000",
            "1|2000|997|5999000",
            "2|2000|998|6001000",
            "2"
        ]
    );
    session.success(&mut engine, "ROLLBACK", true);
}

#[test]
fn hash_joins_grow_past_estimates_of_spilled_tables() {
    // Rows spilled to object storage are estimated, not counted: a build
    // side larger than the estimate grows its table, and rows still in
    // memory join with column-block rows, as in PostgreSQL 18.6.
    let name = "hash-join-spilled-estimate";
    let mut config = test_config(name);
    config.row_overlay_slots = 512;
    config.txn_rows = 512;
    config.object_store_on = true;
    config.object_store_sim = true;
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_bucket = format!("{name}-{}", std::process::id());
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        "CREATE TABLE spilled_rows(id int, payload text)",
        false,
    );
    for first in (1..=3000).step_by(500) {
        session.success(
            &mut engine,
            &format!(
                "INSERT INTO spilled_rows SELECT g, repeat('x', 100) \
                 FROM generate_series({first}, {}) g",
                first + 499
            ),
            false,
        );
        assert!(engine.checkpoint().unwrap());
    }
    session.success(
        &mut engine,
        "CREATE TABLE fresh_rows(id int, tag text); \
         INSERT INTO fresh_rows SELECT g, 't' FROM generate_series(1, 100) g",
        false,
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT count(*), sum(length(r.payload)) FROM spilled_rows r \
             JOIN spilled_rows s ON s.id = r.id; \
             SELECT count(*) FROM spilled_rows r JOIN fresh_rows f ON f.id = r.id; \
             SELECT count(*) FROM fresh_rows f JOIN spilled_rows r ON r.id = f.id",
            false,
        )),
        ["3000|300000", "100", "100"]
    );
    drop(session);
    drop(engine);
    std::fs::remove_dir_all(&config.data_dir).unwrap();
}
