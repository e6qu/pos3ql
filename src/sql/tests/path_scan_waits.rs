//! A join's scan node resumes after storage waits: while it finds an
//! execution's candidates and while it reads a row. Every row passing the
//! scan's condition is returned once, in the path's order, for each
//! execution, whether the table's rows are resident or saved in object
//! storage, and without a block cache.
//!
//! The test drives the node as a statement does: each call after a wait is
//! a restarted attempt of the statement's reads and each returned row is
//! progress, so an attempt that would download a block a third time reads
//! the rest synchronously and finishes. An object store answers every
//! GET on its own thread, as a real one does.

use super::object_reads::{replace_uncached_blocks, reply};
use super::*;
use crate::sql::query::index_paths::{IndexKeyOrder, ScanKind, ScanPath, SortKind};
use crate::sql::query::{PathReadColumns, PathScan};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Rows of about 3 KB, so the saved rows span multiple 256 KiB blocks and a
/// sequential scan waits again after its first rows.
const ROWS: i32 = 160;

/// A sequential, bitmap heap or backward index path.
fn path(kind: ScanKind) -> ScanPath<'static> {
    const KEYS: &[IndexKeyOrder] = &[IndexKeyOrder {
        column: 0,
        descending: false,
        nulls_first: false,
        expression: None,
    }];
    ScanPath {
        kind,
        index_oid: 0,
        index_name: crate::util::StackStr::new(),
        keys: if kind == ScanKind::Index { KEYS } else { &[] },
        conditions: &[],
        predicate: &[],
        bitmap: &[],
        recheck: &[],
        absorbed: &[],
        rows: 0.0,
        width: 0,
        startup_cost: 0.0,
        total_cost: 0.0,
        backward: kind == ScanKind::Index,
        sort: SortKind::None,
        deduplicated: false,
        stop_after: None,
        single_row: false,
        sort_cost: None,
        limit_cost: None,
        grouped: None,
    }
}

/// Moves the checkpointer's pending block reads on.
pub(super) fn advance_block_reads(checkpointer: &mut crate::checkpoint::Checkpointer) {
    checkpointer.advance_background_io(Instant::now());
    for slot in 0..checkpointer.block_read_slots() {
        if checkpointer.pending_block_read_fd(slot).is_some() {
            crate::mem::guard::forbid_alloc(|| checkpointer.advance_pending_block_read(slot))
                .unwrap();
        }
    }
}

/// Answers every object GET on `listener` from `namespace` until `stop`,
/// each connection on its own thread: a client may connect before it sends
/// its request.
pub(super) fn serve(
    listener: TcpListener,
    prefix: String,
    namespace: crate::object_store::sim::SimNamespaceHandle,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut connections = Vec::new();
        while !stop.load(Ordering::Acquire) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("object GET accept: {error}"),
            };
            let (prefix, namespace, stop) = (prefix.clone(), namespace.clone(), Arc::clone(&stop));
            connections.push(std::thread::spawn(move || {
                let mut head = [0; 8192];
                let Some((_, len)) =
                    crate::test_wait::read_request_head(&mut stream, &mut head, &stop)
                else {
                    return;
                };
                let request = core::str::from_utf8(&head[..len]).unwrap().to_owned();
                let key = request
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .strip_prefix(prefix.as_str())
                    .unwrap()
                    .to_owned();
                let body = namespace.borrow().object_bytes(&key).unwrap().to_vec();
                reply(&mut stream, &request, &body);
            }));
        }
        for connection in connections {
            connection.join().unwrap();
        }
    })
}

/// The ids every execution of the node returns, one execution per bound
/// in `bounds`, the waits after an execution's first row, and whether the
/// index's key build stayed leased across a wait.
fn run(engine: &mut Engine, kind: ScanKind, bounds: &[i32]) -> (Vec<Vec<i32>>, usize, bool) {
    let mut budget = Budget::new(4 << 20);
    let arena = Arena::new(&mut budget, "path scan rows", 4 << 20).unwrap();
    let select =
        crate::sql::parser::parse_query("SELECT * FROM candidates WHERE id <= $1", &arena).unwrap();
    let from = select.from.as_ref().unwrap();
    let owner = ExecutionIdentity::new(41, engine.execution_identity().database_oid).read_owner();
    let prior_owner = engine.read_owner;
    // The node borrows the storage for the statement while the checkpointer
    // serves its reads between calls, as a session's engine does.
    let storage = &engine.storage;
    let mut checkpointer_publisher = engine.test_publisher();
    let checkpointer = checkpointer_publisher.ckpt.as_mut().unwrap();
    let params = [Datum::Int4(bounds[0])];
    let mut node = {
        let _snapshot = storage.nested_statement_snapshot(storage.lsn());
        PathScan::new(
            storage,
            0,
            from,
            select.where_clause,
            path(kind),
            &arena,
            &params,
            &crate::sql::eval::NO_HOOKS,
            PathReadColumns::All,
        )
        .unwrap()
    };
    let mut executions = Vec::new();
    let mut waits = 0;
    let mut keys_waited = false;
    // Rows returned so far: the statement's progress across waits.
    let mut progress = 0;
    let mut restarted = false;
    checkpointer
        .block_reads()
        .begin_statement_reads(owner, false, progress)
        .unwrap();
    for &bound in bounds {
        let params = [Datum::Int4(bound)];
        node.rescan();
        if kind == ScanKind::Index {
            // Finish candidate discovery before enabling waits. Its
            // retries would otherwise reach the synchronous download
            // limit before the test exercised the separate key build.
            checkpointer.block_reads().set_read_owner(Some(owner));
            let opened = {
                let _atomic = checkpointer.block_reads().atomic_block_read_scope();
                let _snapshot = storage.nested_statement_snapshot(storage.lsn());
                crate::mem::guard::forbid_alloc(|| {
                    node.open(storage, &arena, &params, &crate::sql::eval::NO_HOOKS, None)
                })
            };
            checkpointer.block_reads().set_read_owner(prior_owner);
            opened.unwrap();
            checkpointer
                .block_reads()
                .begin_statement_reads(owner, false, progress)
                .unwrap();
            restarted = false;
        }
        let mut ids = Vec::new();
        let mut deadline = crate::test_wait::deadline();
        // The arena's use at the last wait since a row was returned, and
        // whether the execution's open has succeeded.
        let mut waited_at = None;
        let mut opened = false;
        loop {
            advance_block_reads(checkpointer);
            if restarted {
                checkpointer
                    .block_reads()
                    .begin_statement_reads(owner, true, progress)
                    .unwrap();
            }
            checkpointer.block_reads().set_read_owner(Some(owner));
            let result = {
                let _snapshot = storage.nested_statement_snapshot(storage.lsn());
                crate::mem::guard::forbid_alloc(|| {
                    node.next(
                        storage,
                        crate::storage::CursorScratch::Statement,
                        &arena,
                        &params,
                        &crate::sql::eval::NO_HOOKS,
                        None,
                    )
                })
            };
            checkpointer.block_reads().set_read_owner(prior_owner);
            restarted = result.is_err();
            match result {
                Ok(true) => {
                    waited_at = None;
                    opened = true;
                    progress += 1;
                    checkpointer.block_reads().statement_progressed(owner);
                    match node.values()[0] {
                        Datum::Int4(id) => ids.push(id),
                        other => panic!("id column: {other:?}"),
                    }
                    deadline = crate::test_wait::deadline();
                }
                Ok(false) => break,
                Err(error) => {
                    assert_eq!(error.sqlstate, sqlstate::INTERNAL_IO_WAIT, "{error:?}");
                    // A wait releases what the interrupted call allocated:
                    // retries hold no more than the first one did, except
                    // for the storage an open that succeeded keeps before
                    // its first read waits.
                    let used = arena.used();
                    if let Some(first) = waited_at
                        && first != used
                    {
                        assert!(
                            !opened,
                            "a {kind:?} wait after {} rows of bound {bound} grew the arena from {first} to {used}",
                            ids.len()
                        );
                        opened = true;
                    }
                    waited_at = Some(used);
                    waits += usize::from(!ids.is_empty());
                    if kind == ScanKind::Index && ids.is_empty() {
                        let pool = storage.plan_build();
                        keys_waited |= pool.lease::<u8>(pool.max_entries::<u8>()).is_err();
                    }
                    assert!(Instant::now() < deadline, "the scan did not advance");
                    std::thread::yield_now();
                }
            }
        }
        executions.push(ids);
    }
    drop(node);
    checkpointer.block_reads().forget_statement_reads(owner);
    checkpointer.block_reads().cancel_read_owner(owner);
    let pool = storage.plan_build();
    assert!(pool.lease::<u8>(pool.max_entries::<u8>()).is_ok());
    (executions, waits, keys_waited)
}

#[test]
fn path_scan_resumes_waits_across_rescans() {
    let label = "path-scan-waits";
    let mut config = test_config(label);
    config.object_store_on = true;
    config.object_store_sim = true;
    config.object_store_bucket = format!("{label}-{}", std::process::id());
    config.wal_upload = true;
    config.wal_upload_sync = true;
    config.object_store_get_slots = 4;
    config.object_store_hedge_after_ms = 0;
    config.block_cache_bytes = 0;
    config.disk_cache_bytes = 0;
    config.max_tables = 4;
    config.row_overlay_slots = 512;
    config.max_spill_generations_per_table = 2;
    config.memtable_bytes = 8 << 20;
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
    let namespace = crate::object_store::sim::open_namespace(&config.object_store_bucket, 229);
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success(
        &mut engine,
        &format!(
            "CREATE TABLE candidates(id integer, pad text); \
             CREATE INDEX candidates_id ON candidates(id); \
             INSERT INTO candidates SELECT g, \
             (SELECT string_agg(md5(g::text || i::text), '') FROM generate_series(1, 96) i) \
             FROM generate_series(1, {ROWS}) g; \
             DELETE FROM candidates WHERE id % 7 = 0"
        ),
        false,
    );
    // A smaller, then a larger rescan: the larger one outgrows the node's
    // candidate storage.
    let bounds = [70, ROWS, 30];
    let expected: Vec<Vec<i32>> = bounds
        .iter()
        .map(|&bound| (1..=bound).filter(|id| id % 7 != 0).collect())
        .collect();
    let expected_backward: Vec<Vec<i32>> = expected
        .iter()
        .map(|ids| ids.iter().rev().copied().collect())
        .collect();
    for kind in [ScanKind::Seq, ScanKind::Bitmap, ScanKind::Index] {
        let (resident, waits, keys_waited) = run(&mut engine, kind, &bounds);
        assert_eq!(waits, 0, "resident rows never wait");
        assert!(!keys_waited);
        assert_eq!(
            resident,
            *if kind == ScanKind::Index {
                &expected_backward
            } else {
                &expected
            }
        );
    }
    assert!(engine.checkpoint().unwrap());
    drop((session, engine));
    std::fs::remove_dir_all(&config.data_dir).unwrap();

    // Saved rows use object reads without a block cache.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut network = config.clone();
    network.object_store_sim = false;
    network.object_store_endpoint = listener.local_addr().unwrap().to_string();
    network.object_store_access_key = "test-access".to_owned();
    network.object_store_secret_key = "test-secret".to_owned();
    let stop = Arc::new(AtomicBool::new(false));
    let server = serve(
        listener,
        format!("/{}/", config.object_store_bucket),
        namespace.clone(),
        Arc::clone(&stop),
    );
    for kind in [ScanKind::Seq, ScanKind::Bitmap, ScanKind::Index] {
        let mut budget = test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        replace_uncached_blocks(&mut engine, &network);
        let (saved, waits, keys_waited) = run(&mut engine, kind, &bounds);
        assert_eq!(
            saved,
            *if kind == ScanKind::Index {
                &expected_backward
            } else {
                &expected
            }
        );
        if kind == ScanKind::Index {
            assert!(keys_waited, "the key build must survive a cold read");
        }
        // A sequential scan reads each block as it reaches it.
        assert!(
            kind != ScanKind::Seq || waits > 0,
            "the scan must wait after returning a prefix"
        );
        assert!(!engine.test_maintenance().block_reads_pending());
        replace_uncached_blocks(&mut engine, &config);
        drop(engine);
        std::fs::remove_dir_all(&config.data_dir).unwrap();
    }
    stop.store(true, Ordering::Release);
    server.join().unwrap();
    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
}
