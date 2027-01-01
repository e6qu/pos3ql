//! Black-box qualification against an S3-compatible object store.
//!
//! Skipped unless `POS3QL_OBJECT_STORE_ENDPOINT` is set. Once enabled, the
//! endpoint, bucket, signing scope, and credentials are all explicit so the
//! suite never qualifies development defaults.

use pos3ql::config::{Config, ObjectStoreAddressing};
use pos3ql::mem::{Arena, Budget, FixedBuf};
use pos3ql::object_store::http::S3Client;
use pos3ql::object_store::{ByteRange, Precondition};
use pos3ql::pg::respond::Responder;
use pos3ql::sql::Engine;

struct TestDirectory(std::path::PathBuf);

impl TestDirectory {
    fn new(run: &str) -> Self {
        let identity = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pos3ql-object-it-{}-{run}-{identity}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create owned integration directory");
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if std::thread::panicking() {
                eprintln!("owned integration directory cleanup failed: {error}");
            } else {
                panic!("owned integration directory cleanup failed: {error}");
            }
        }
    }
}

#[test]
fn owned_integration_directory_is_removed_after_scope() {
    let path = {
        let directory = TestDirectory::new("cleanup");
        std::fs::create_dir(directory.0.join("cache")).unwrap();
        directory.0.clone()
    };
    assert!(!path.exists());
}

fn configured() -> Option<Config> {
    let endpoint = std::env::var("POS3QL_OBJECT_STORE_ENDPOINT").ok()?;
    let mut config = Config::default_dev();
    config.object_store_endpoint = endpoint;
    config.object_store_bucket = std::env::var("POS3QL_OBJECT_STORE_BUCKET")
        .expect("POS3QL_OBJECT_STORE_BUCKET is required with an endpoint");
    config.object_store_region = std::env::var("POS3QL_OBJECT_STORE_REGION")
        .expect("POS3QL_OBJECT_STORE_REGION is required with an endpoint");
    config.object_store_access_key = std::env::var("POS3QL_OBJECT_STORE_ACCESS_KEY")
        .expect("POS3QL_OBJECT_STORE_ACCESS_KEY is required with an endpoint");
    config.object_store_secret_key = std::env::var("POS3QL_OBJECT_STORE_SECRET_KEY")
        .expect("POS3QL_OBJECT_STORE_SECRET_KEY is required with an endpoint");
    config.object_store_session_token =
        std::env::var("POS3QL_OBJECT_STORE_SESSION_TOKEN").unwrap_or_default();
    config.object_store_addressing = match std::env::var("POS3QL_OBJECT_STORE_ADDRESSING") {
        Ok(value) if value == "path" => ObjectStoreAddressing::Path,
        Ok(value) if value == "virtual_hosted" => ObjectStoreAddressing::VirtualHosted,
        Ok(value) => {
            panic!("POS3QL_OBJECT_STORE_ADDRESSING must be path or virtual_hosted, got {value}")
        }
        Err(_) => ObjectStoreAddressing::Path,
    };
    config.object_store_tls = match std::env::var("POS3QL_OBJECT_STORE_TLS") {
        Ok(value) if matches!(value.as_str(), "on" | "true") => true,
        Ok(value) if matches!(value.as_str(), "off" | "false") => false,
        Ok(_) => panic!("POS3QL_OBJECT_STORE_TLS must be on or off"),
        Err(_) => false,
    };
    config.object_store_tls_ca_file =
        std::env::var("POS3QL_OBJECT_STORE_TLS_CA_FILE").unwrap_or_default();
    Some(config)
}

fn client() -> Option<S3Client> {
    let config = configured()?;
    let mut budget = Budget::new(16 << 20);
    Some(S3Client::new(&config, &mut budget).unwrap())
}

fn engine_config(run: &str, data_dir: &str) -> Option<(Config, TestDirectory)> {
    let mut config = configured()?;
    let directory = TestDirectory::new(run);
    let dir = directory.0.join(data_dir);
    config.data_dir = dir.to_str().unwrap().to_string();
    config.max_connections = 1;
    config.memtable_bytes = 1 << 20;
    config.max_tables = 8;
    config.max_extended_statistics = 64;
    config.max_views = 8;
    config.max_materialized_views = 8;
    config.max_routines = 8;
    config.max_rules = 8;
    config.max_policies = 8;
    config.max_casts = 8;
    config.max_operators = 8;
    config.max_operator_families = 8;
    config.max_operator_classes = 8;
    config.max_triggers = 8;
    config.max_publications = 8;
    config.row_overlay_slots = 4096;
    config.wal_bytes = 1 << 20;
    config.wal_buffer_bytes = 1 << 14;
    config.object_store_on = true;
    config.object_store_prefix = format!("ckpt-it/{}-{run}/", std::process::id());
    Some((config, directory))
}

fn engine_budget_bytes(config: &Config) -> usize {
    config
        .memory_plan(0, Engine::extra_budget_bytes(config))
        .total()
}

#[test]
fn bucket_exists_and_is_listable() {
    let Some(mut client) = client() else {
        eprintln!("POS3QL_OBJECT_STORE_ENDPOINT not set; skipping object-store integration test");
        return;
    };
    client.list("", |_| {}).unwrap();
}

fn run_sql(engine: &mut Engine, budget: &mut Budget, sql_text: &str) -> String {
    // Request allocations are released together; charge their peak against
    // the engine's remaining startup budget, not each successive request.
    let mut request_budget = Budget::new(budget.remaining());
    let budget = &mut request_budget;
    let mut buf = FixedBuf::new(budget, "send", 1 << 18).unwrap();
    let arena = Arena::new(budget, "sql", 1 << 18).unwrap();
    let mut txn = pos3ql::sql::txn::TxnState::new(budget, 1024).unwrap();
    let mut pool = {
        let mut c = Config::default_dev();
        c.max_prepared = 2;
        c.prepared_bytes = 512;
        pos3ql::sql::prep::SqlPreparedPool::new(&c, budget).unwrap()
    };
    let mut cursors = {
        let mut c = Config::default_dev();
        c.max_cursors = 1;
        c.cursor_bytes = 4096;
        pos3ql::sql::cursor::CursorPool::new(&c, budget).unwrap()
    };
    let guc = pos3ql::sql::guc::GucState::new();
    let mut resp = Responder::new(&mut buf);
    pos3ql::mem::guard::forbid_alloc(|| {
        engine.execute_simple(
            sql_text,
            &arena,
            &mut txn,
            &mut pool,
            &mut cursors,
            &guc,
            &mut resp,
            1,
        )
    })
    .unwrap();
    let mut frames = buf.readable();
    while !frames.is_empty() {
        assert!(frames.len() >= 5, "truncated response for {sql_text}");
        let length = u32::from_be_bytes(frames[1..5].try_into().unwrap()) as usize;
        assert!(
            length >= 4 && length < frames.len(),
            "invalid response for {sql_text}"
        );
        assert_ne!(
            frames[0],
            b'E',
            "{sql_text}: {}",
            String::from_utf8_lossy(&frames[5..length + 1])
        );
        frames = &frames[length + 1..];
    }
    String::from_utf8_lossy(buf.readable()).to_string()
}

fn write_recovery_fixture(cfg: &Config) {
    let mut budget = Budget::new(engine_budget_bytes(cfg));
    let mut engine = Engine::new(cfg, &mut budget).unwrap();
    run_sql(
        &mut engine,
        &mut budget,
        "CREATE TABLE ledger (id int, amount int)",
    );
    run_sql(
        &mut engine,
        &mut budget,
        "INSERT INTO ledger VALUES (1, 100)",
    );
    run_sql(&mut engine, &mut budget, "CHECKPOINT");
    // These commits land only in uploaded WAL segments, not any SST.
    run_sql(
        &mut engine,
        &mut budget,
        "INSERT INTO ledger VALUES (2, 200)",
    );
    run_sql(
        &mut engine,
        &mut budget,
        "UPDATE ledger SET amount = 150 WHERE id = 1",
    );
    run_sql(
        &mut engine,
        &mut budget,
        "INSERT INTO ledger VALUES (3, 300)",
    );
}

fn check_recovery_fixture(cfg: &Config) {
    let mut budget = Budget::new(engine_budget_bytes(cfg));
    let mut engine = Engine::new(cfg, &mut budget).unwrap();
    let out = run_sql(
        &mut engine,
        &mut budget,
        "SELECT id, amount FROM ledger ORDER BY id",
    );
    assert!(out.contains("150"), "updated row lost: {out}");
    assert!(
        out.contains("200") && out.contains("300"),
        "inserts lost: {out}"
    );
}

#[test]
fn rpo_zero_disk_loss_recovery() {
    let Some((mut cfg, directory)) = engine_config("rpo", "a") else {
        eprintln!("POS3QL_OBJECT_STORE_ENDPOINT not set; skipping");
        return;
    };
    cfg.wal_upload = true;
    write_recovery_fixture(&cfg);

    // Start with an empty data directory and recover the same namespace.
    cfg.data_dir = directory.0.join("wiped").to_str().unwrap().to_string();
    check_recovery_fixture(&cfg);
}

fn restart_probe_config() -> (Config, TestDirectory) {
    let id = std::env::var("POS3QL_OBJECT_STORE_RESTART_ID")
        .expect("restart probes require a shared POS3QL_OBJECT_STORE_RESTART_ID");
    assert!(
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "restart probe ID must contain only ASCII letters, numbers and hyphens"
    );
    let (mut cfg, directory) = engine_config("restart-probe", "empty")
        .expect("restart probes require POS3QL_OBJECT_STORE_ENDPOINT");
    cfg.object_store_prefix = format!("it/restart-{id}/");
    cfg.wal_upload = true;
    (cfg, directory)
}

#[test]
#[ignore = "run before externally restarting the object store"]
fn restart_probe_write() {
    let (cfg, _directory) = restart_probe_config();
    write_recovery_fixture(&cfg);
}

#[test]
#[ignore = "run after restarting the same object store with its persisted data"]
fn restart_probe_recover() {
    let (cfg, _directory) = restart_probe_config();
    check_recovery_fixture(&cfg);
}

#[test]
fn delta_checkpoint_carries_clean_tables() {
    let Some((cfg, directory)) = engine_config("delta", "a") else {
        eprintln!("POS3QL_OBJECT_STORE_ENDPOINT not set; skipping");
        return;
    };
    let mut budget = Budget::new(engine_budget_bytes(&cfg));
    let mut e = Engine::new(&cfg, &mut budget).unwrap();
    run_sql(&mut e, &mut budget, "CREATE TABLE stable (id int, v text)");
    run_sql(&mut e, &mut budget, "CREATE TABLE churn (id int, v text)");
    run_sql(
        &mut e,
        &mut budget,
        "INSERT INTO stable VALUES (1, 'permanent')",
    );
    run_sql(&mut e, &mut budget, "INSERT INTO churn VALUES (1, 'a')");
    run_sql(&mut e, &mut budget, "CHECKPOINT");
    // Only `churn` changes; the next checkpoint must carry `stable`'s SST
    // forward and still cold-start correctly.
    for i in 2..10 {
        run_sql(
            &mut e,
            &mut budget,
            &format!("INSERT INTO churn VALUES ({i}, 'x')"),
        );
    }
    run_sql(&mut e, &mut budget, "CHECKPOINT");

    // Cold start from the bucket: both tables intact.
    let mut cfg2 = cfg.clone();
    let dir = directory.0.join("b");
    cfg2.data_dir = dir.to_str().unwrap().to_string();
    let mut budget2 = Budget::new(engine_budget_bytes(&cfg2));
    let mut e2 = Engine::new(&cfg2, &mut budget2).unwrap();
    let out = run_sql(&mut e2, &mut budget2, "SELECT v FROM stable");
    assert!(
        out.contains("permanent"),
        "carried-forward table lost: {out}"
    );
    let out = run_sql(&mut e2, &mut budget2, "SELECT count(*) FROM churn");
    assert!(out.contains('9'), "churned table wrong: {out}");
}

#[test]
fn checkpoint_and_cold_start_from_bucket() {
    let Some((config_a, directory)) = engine_config("cold", "a") else {
        eprintln!("POS3QL_OBJECT_STORE_ENDPOINT not set; skipping");
        return;
    };

    // Node A: write data, checkpoint, write a WAL tail after the checkpoint.
    {
        let mut budget = Budget::new(engine_budget_bytes(&config_a));
        let mut e = Engine::new(&config_a, &mut budget).unwrap();
        run_sql(
            &mut e,
            &mut budget,
            "CREATE TABLE inventory (id int NOT NULL, name text, qty int)",
        );
        run_sql(
            &mut e,
            &mut budget,
            "INSERT INTO inventory VALUES (1,'bolt',100),(2,'nut',200),(3,'washer',300)",
        );
        run_sql(
            &mut e,
            &mut budget,
            "UPDATE inventory SET qty = 150 WHERE id = 1",
        );
        // A view created before the checkpoint must persist via the manifest.
        run_sql(
            &mut e,
            &mut budget,
            "CREATE VIEW cheap AS SELECT name FROM inventory WHERE qty < 250",
        );
        run_sql(
            &mut e,
            &mut budget,
            "CREATE TYPE saved_state AS ENUM ('old', 'ready', 'high');
             CREATE TYPE saved_detail AS (state saved_state, note text);
             CREATE TABLE saved_enum_rows(id integer PRIMARY KEY, state saved_state UNIQUE,
                 detail saved_detail, states saved_state[]);
             INSERT INTO saved_enum_rows VALUES
                 (1, 'old', ROW('old', 'old')::saved_detail, '{old}'),
                 (2, 'high', ROW('high', 'high')::saved_detail, '{high}');
             CREATE VIEW saved_enum_view AS SELECT 'old'::saved_state AS pinned
                 FROM saved_enum_rows WHERE state = 'old'",
        );
        let out = run_sql(&mut e, &mut budget, "CHECKPOINT");
        assert!(out.contains("CHECKPOINT"), "{out}");
        run_sql(
            &mut e,
            &mut budget,
            "ALTER TYPE saved_state RENAME VALUE 'old' TO 'new'",
        );
        for member in 0..30 {
            run_sql(
                &mut e,
                &mut budget,
                &format!("ALTER TYPE saved_state ADD VALUE 'middle_{member}' BEFORE 'high'"),
            );
        }
        run_sql(
            &mut e,
            &mut budget,
            "ALTER TYPE saved_state ADD VALUE 'old'",
        );
        run_sql(
            &mut e,
            &mut budget,
            "INSERT INTO saved_enum_rows VALUES
                 (3, 'old', ROW('old', 'old')::saved_detail, '{old}')",
        );
        let view = run_sql(
            &mut e,
            &mut budget,
            "SELECT pinned::text FROM saved_enum_view",
        );
        assert!(view.contains("new") && !view.contains("old"), "{view}");
        // Tail after the checkpoint, covered only by the local WAL.
        run_sql(
            &mut e,
            &mut budget,
            "INSERT INTO inventory VALUES (4,'screw',400)",
        );
        run_sql(&mut e, &mut budget, "DELETE FROM inventory WHERE id = 2");
    }

    // Node A restarts with its disk intact: manifest + WAL tail replay.
    {
        let mut budget = Budget::new(engine_budget_bytes(&config_a));
        let mut e = Engine::new(&config_a, &mut budget).unwrap();
        let out = run_sql(
            &mut e,
            &mut budget,
            "SELECT id, name, qty FROM inventory ORDER BY id",
        );
        assert!(out.contains("bolt") && out.contains("150"), "{out}");
        assert!(out.contains("screw"), "tail insert lost: {out}");
        assert!(!out.contains("nut"), "tail delete lost: {out}");
        let view = run_sql(
            &mut e,
            &mut budget,
            "SELECT pinned::text FROM saved_enum_view",
        );
        assert!(view.contains("new") && !view.contains("old"), "{view}");
        // Checkpoint everything so the bucket alone carries full state.
        run_sql(&mut e, &mut budget, "CHECKPOINT");
    }

    // Node B: same bucket and prefix, EMPTY data dir — cold start.
    let mut config_b = config_a.clone();
    let dir_b = directory.0.join("b");
    config_b.data_dir = dir_b.to_str().unwrap().to_string();
    {
        let mut budget = Budget::new(engine_budget_bytes(&config_b));
        let mut e = Engine::new(&config_b, &mut budget).unwrap();
        let out = run_sql(
            &mut e,
            &mut budget,
            "SELECT id, name, qty FROM inventory ORDER BY id",
        );
        assert!(out.contains("bolt") && out.contains("150"), "{out}");
        assert!(out.contains("washer") && out.contains("screw"), "{out}");
        assert!(!out.contains("nut"), "{out}");
        // The view cold-started from the manifest and still expands (evaluated
        // over the current rows: only bolt has qty < 250).
        let vout = run_sql(&mut e, &mut budget, "SELECT name FROM cheap ORDER BY name");
        assert!(vout.contains("bolt"), "view lost on cold start: {vout}");
        assert!(
            !vout.contains("washer") && !vout.contains("screw"),
            "view filter wrong: {vout}"
        );
        let view = run_sql(
            &mut e,
            &mut budget,
            "SELECT pinned::text FROM saved_enum_view",
        );
        assert!(view.contains("new") && !view.contains("old"), "{view}");
        let nested = run_sql(
            &mut e,
            &mut budget,
            "SELECT state::text || ':' || (detail).state::text || ':' ||
                 (detail).note || ':' || states[1]::text FROM saved_enum_rows WHERE id = 1",
        );
        assert!(nested.contains("new:new:old:new"), "{nested}");
        let ordered = run_sql(
            &mut e,
            &mut budget,
            "SELECT 'enum_high_retained' FROM saved_enum_rows WHERE state = 'high'::saved_state
                 AND state > 'middle_29'::saved_state",
        );
        assert!(ordered.contains("enum_high_retained"), "{ordered}");
        // New writes on the cold-started node keep working, and rowids
        // continue past the replayed ones.
        run_sql(
            &mut e,
            &mut budget,
            "INSERT INTO inventory VALUES (5,'rivet',500)",
        );
        let out = run_sql(
            &mut e,
            &mut budget,
            "SELECT name FROM inventory ORDER BY id",
        );
        assert!(out.contains("rivet"), "{out}");
    }
}

#[test]
fn put_get_range_list_cas_delete() {
    let Some(mut c) = client() else {
        eprintln!("POS3QL_OBJECT_STORE_ENDPOINT not set; skipping object-store integration test");
        return;
    };
    let run = std::process::id();

    // PUT + GET roundtrip.
    let key = format!("it/{run}/hello.txt");
    let etag = c
        .put(&key, b"hello object storage", Precondition::None)
        .unwrap();
    assert!(!etag.as_str().is_empty());
    let got = c.get(&key, None).unwrap();
    assert_eq!(got.len, 20);
    assert_eq!(c.body_bytes(), b"hello object storage");

    // Ranged GET (inclusive).
    let got = c.get(&key, Some(ByteRange::new(6, 11).unwrap())).unwrap();
    assert_eq!(c.body_bytes(), b"object");
    assert_eq!(got.len, 6);

    // Create-only precondition: second PUT must fail.
    let cas_key = format!("it/{run}/create-once");
    c.put(&cas_key, b"first", Precondition::IfNoneMatchAny)
        .unwrap();
    let err = c
        .put(&cas_key, b"second", Precondition::IfNoneMatchAny)
        .unwrap_err();
    assert!(err.is_precondition_failed(), "{err}");

    // If-Match CAS: succeeds with the right etag, fails with a stale one.
    let etag1 = c.put(&cas_key, b"v1", Precondition::None).unwrap();
    let etag2 = c
        .put(&cas_key, b"v2", Precondition::IfMatch(&etag1))
        .unwrap();
    let err = c
        .put(&cas_key, b"v3", Precondition::IfMatch(&etag1))
        .unwrap_err();
    assert!(err.is_precondition_failed(), "{err}");
    assert_ne!(etag1.as_str(), etag2.as_str());

    // Enough additional keys force multiple pages in the deterministic
    // profile fixture (and remain the same test against every real endpoint).
    let page_keys: Vec<_> = (0..10)
        .map(|index| format!("it/{run}/page-{index:02}"))
        .collect();
    for page_key in &page_keys {
        c.put(page_key, b"page", Precondition::IfNoneMatchAny)
            .unwrap();
    }

    // LIST sees every key under the run prefix in strict lexical order.
    let mut keys = Vec::new();
    let prefix = format!("it/{run}/");
    c.list(&prefix, |k| keys.push(k.to_string())).unwrap();
    assert!(keys.contains(&key), "{keys:?}");
    assert!(keys.contains(&cas_key), "{keys:?}");
    assert!(page_keys.iter().all(|page_key| keys.contains(page_key)));
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]), "{keys:?}");
    let mut batch = Vec::new();
    assert_eq!(
        c.list_batch(&prefix, &page_keys[3], 3, |listed| {
            batch.push(listed.to_string())
        })
        .unwrap(),
        3
    );
    assert_eq!(batch, page_keys[4..7]);

    // DELETE; a second delete is idempotent; GET now 404s.
    c.delete(&key).unwrap();
    c.delete(&key).unwrap();
    let err = c.get(&key, None).unwrap_err();
    assert!(err.is_not_found(), "{err}");
    c.delete(&cas_key).unwrap();
    for page_key in &page_keys {
        c.delete(page_key).unwrap();
    }
}

#[test]
fn conditional_writes_have_one_winner_visible_to_both_clients() {
    let Some(mut first) = client() else {
        eprintln!("POS3QL_OBJECT_STORE_ENDPOINT not set; skipping object-store integration test");
        return;
    };
    let mut second = client().expect("the same configured endpoint");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let prefix = format!("it/{}/cas-race-{nonce}/", std::process::id());
    let key = format!("{prefix}head");

    let compete = |first: &mut S3Client,
                   second: &mut S3Client,
                   condition: Precondition<'_>,
                   payloads: [&[u8]; 2]| {
        let start = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(|| {
                start.wait();
                first.put(&key, payloads[0], condition).map_err(Box::new)
            });
            let right = scope.spawn(|| {
                start.wait();
                second.put(&key, payloads[1], condition).map_err(Box::new)
            });
            (left.join().unwrap(), right.join().unwrap())
        });
        let (winner, etag) = match (left, right) {
            (Ok(etag), Err(error)) if error.is_precondition_failed() => (0, etag),
            (Err(error), Ok(etag)) if error.is_precondition_failed() => (1, etag),
            other => panic!("expected exactly one conditional write to succeed, got {other:?}"),
        };
        for reader in [first, second] {
            let read = reader.get(&key, None).unwrap();
            assert_eq!(read.etag, etag);
            assert_eq!(reader.body_bytes(), payloads[winner]);
            let mut keys = Vec::new();
            reader
                .list(&prefix, |key| keys.push(key.to_owned()))
                .unwrap();
            assert_eq!(keys, std::slice::from_ref(&key));
        }
        etag
    };

    let created = compete(
        &mut first,
        &mut second,
        Precondition::IfNoneMatchAny,
        [b"create-left", b"create-right"],
    );
    let replaced = compete(
        &mut first,
        &mut second,
        Precondition::IfMatch(&created),
        [b"replace-left", b"replace-right"],
    );
    assert_ne!(created, replaced);
    first.delete(&key).unwrap();
    assert!(second.get(&key, None).unwrap_err().is_not_found());
    second
        .list(&prefix, |key| {
            panic!("independent LIST still returned {key} after DELETE")
        })
        .unwrap();
}
