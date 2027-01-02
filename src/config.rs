//! Configuration: every runtime limit in one place.
//!
//! The config is the single source of truth for sizing — the memory plan
//! (and therefore the startup budget) is a pure function of it. Parsing is
//! strict: unknown keys, duplicate keys, and malformed values are errors
//! that name the offending line, never quietly ignored or defaulted.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectStoreAddressing {
    Path,
    VirtualHosted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionMode {
    Mvcc,
    Locking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Required file setting: retain committed versions or wait on relation locks.
    pub transaction_mode: TransactionMode,
    /// Transactions whose object-store commit owns detached execution state.
    pub commit_queue_slots: usize,
    /// Address the PostgreSQL wire listener binds to.
    pub listen_addr: String,
    /// Address for the optional unauthenticated operational HTTP listener.
    /// Empty disables it; operators should keep it on a private interface.
    pub operations_listen_addr: String,
    /// Fixed number of operational HTTP connection slots.
    pub operations_max_connections: usize,
    /// Runtime log encoding.
    pub log_format: LogFormat,
    /// Directory for the journal and the local object cache.
    pub data_dir: String,
    /// Fixed number of client connection slots.
    pub max_connections: u32,
    /// Startup-reserved query arenas and DML scratch buffers. The dispatcher
    /// leases these slots exclusively with bounded FIFO backpressure; one is
    /// the current serialized execution topology, while larger values reserve
    /// private state for the configured worker range.
    pub query_workspace_slots: usize,
    /// SQL CPU worker threads started at startup, each with its own query
    /// stack. Startup only; at most `query_workspace_slots`, because every
    /// running step holds a workspace.
    pub max_sql_workers: usize,
    /// Workers that take steps, 1 to `max_sql_workers`. A configuration
    /// reload rereads it.
    pub sql_workers: usize,
    /// The file this configuration was read from, which a reload rereads
    /// for `sql_workers`. Empty when it came from no file.
    pub config_file: String,
    /// Authentication: trust | password | md5 | scram-sha-256.
    pub auth: String,
    /// Initial `postgres` role credential for password, MD5, or SCRAM authentication.
    /// Other LOGIN roles authenticate only with their stored role credential.
    pub password: String,
    /// Per-connection receive buffer (wire protocol messages are bounded
    /// by this).
    pub conn_recv_buffer_bytes: usize,
    /// Per-connection send buffer.
    pub conn_send_buffer_bytes: usize,
    /// Per-connection arena for parsing/planning one statement; reset after
    /// every statement. Sized to hold the working set of real driver
    /// introspection queries: pgJDBC/ORM `DatabaseMetaData` calls join eight
    /// or more complete PostgreSQL 18 `pg_catalog` relations at once. Catalog
    /// rows and their fixed-width `TableDef` values are statement-owned, so a
    /// single such query legitimately draws several MiB.
    pub sql_arena_bytes: usize,
    /// Bytes in each query workspace for materializing one query's rows
    /// (ORDER BY / DISTINCT / GROUP BY buffers). This is pos3ql's analogue of
    /// PostgreSQL's `work_mem`: a sort or hash aggregate that exceeds its
    /// selected workspace errors (54000) rather than growing at runtime.
    pub work_arena_bytes: usize,
    /// Per query workspace: images of the catalog relations a statement
    /// reads under its catalog snapshot.
    pub catalog_image_bytes: usize,
    /// Base relations one query's join search plans (2 to 255). Sizes the
    /// genetic join search's pool and saved-file scan capacity, reserved at
    /// startup. A query of more relations fails with 54000.
    pub max_join_relations: usize,
    /// Named prepared statements in each connection's SQL and wire namespace.
    pub max_prepared: usize,
    /// Byte budget contributed by each named, unnamed, portal and active
    /// request slot to the connection's shared prepared-statement pool.
    pub prepared_bytes: usize,
    /// Per-backend controls for caller-owned and static routine-input plans.
    /// Encoded values lease actual bytes from shared table_metadata_bytes.
    pub routine_input_slots: usize,
    /// Portal slots per connection.
    pub max_portals: usize,
    /// Rows one transaction may touch. Each connection also reserves this
    /// many streamed COPY transition rows.
    pub txn_rows: usize,
    /// Catalog mutations one transaction may stage for commit or rollback.
    pub max_ddl_per_transaction: usize,
    /// Successive transaction-private images retained for one catalog object.
    pub max_catalog_versions_per_object: usize,
    /// Required file setting: total encoded catalog history, including row
    /// keys and version headers. Locking mode requires zero.
    pub catalog_history_bytes: usize,
    /// Required file setting: shared committed row-history slots across all
    /// tables and large objects. Locking mode requires zero.
    pub row_history_slots: usize,
    /// Pending command images and committed snapshot images retained for one
    /// row. The backing pools are reserved globally at startup.
    pub max_row_versions_per_row: usize,
    /// Immutable row generations retained per table before merge pressure
    /// must free a slot for the next delta checkpoint.
    pub max_spill_generations_per_table: usize,
    pub max_savepoints_per_transaction: usize,
    /// `SET CONSTRAINTS` mode changes and constraint renames or drops a
    /// transaction retains. Deferred key checks are queued trigger events,
    /// bounded by `deferred_trigger_bytes`.
    pub max_deferred_constraints_per_transaction: usize,
    pub deferred_trigger_bytes: usize,
    pub max_analyze_per_transaction: usize,
    /// Cluster-wide PostgreSQL two-phase transaction slots. Zero disables
    /// PREPARE TRANSACTION, matching PostgreSQL's startup-only setting.
    pub max_prepared_transactions: usize,
    /// Advisory-lock entries available to each live or prepared transaction.
    /// The shared registry is reserved at startup from this PostgreSQL-shaped
    /// limit; exhaustion is reported instead of allocating while serving.
    pub max_locks_per_transaction: usize,
    /// Levels of multi-step statements nested in one another's steps (a rule
    /// action on a table with rules) whose progress a write keeps; a running
    /// multi-step write leases one step record per level from
    /// `execution_control_bytes`.
    pub write_step_levels: usize,
    /// Bound-parameter format, length, and value bytes per portal.
    pub portal_bytes: usize,
    /// Buffered result bytes per portal (Execute max_rows paging).
    pub portal_result_bytes: usize,
    /// In-memory write buffer of the LSM before flush to object storage.
    pub memtable_bytes: usize,
    /// Preallocated size of the WAL journal file (disk).
    pub wal_bytes: usize,
    /// Bytes available to each transaction's private WAL stage. One stage is
    /// reserved per maximum connection, plus the durable commit buffer.
    pub wal_buffer_bytes: usize,
    /// Fixed number of table slots.
    pub max_tables: usize,
    /// Fixed number of databases, including template1, template0, and postgres.
    pub max_databases: usize,
    /// Fixed number of database-local schemas, including one public schema for
    /// each built-in database.
    pub max_schemas: usize,
    /// Fixed number of sequence catalog slots across all databases.
    pub max_sequences: usize,
    /// Fixed number of domain type catalog slots across all databases.
    pub max_domains: usize,
    /// Fixed number of enum type catalog slots across all databases.
    pub max_enums: usize,
    /// Labels retained for each enum type. Committed, transaction-private,
    /// and recovery images are all reserved at startup.
    pub max_enum_labels_per_type: usize,
    /// Fixed number of named composite type catalog slots across all databases.
    pub max_composites: usize,
    /// Fixed number of cluster-wide role catalog slots, including `postgres`
    /// but not PostgreSQL's 16 predefined roles, which are always present.
    pub max_roles: usize,
    /// Fixed number of cluster-wide role-membership catalog slots, not
    /// counting the three memberships initdb grants to `pg_monitor`.
    pub max_role_memberships: usize,
    /// Fixed number of per-role and per-database setting catalog slots.
    pub max_role_settings: usize,
    /// Fixed number of object-level privilege rows.
    pub max_acl_entries: usize,
    /// Fixed number of column-level privilege rows.
    pub max_column_acl_entries: usize,
    /// Fixed number of altered-default-privilege rows.
    pub max_default_acl_entries: usize,
    /// Fixed number of server-parameter privilege rows.
    pub max_parameter_acl_entries: usize,
    /// Fixed number of per-database built-in routine rows changed by
    /// `ALTER FUNCTION`, `GRANT` or `REVOKE` on a PostgreSQL built-in.
    pub max_builtin_routine_entries: usize,
    /// Fixed number of named index catalog slots. Physical acceleration
    /// bindings draw separately from `max_value_indexes`.
    pub max_indexes: usize,
    /// Cluster-wide extended-statistics catalog slots. A relation can consume
    /// any available slots; there is no separate per-relation ceiling.
    pub max_extended_statistics: usize,
    /// Unsummarized logical ranges retained for each BRIN index. The backing
    /// storage is reserved for every index at startup.
    pub max_brin_unsummarized_ranges_per_index: usize,
    /// Catalog objects referenced by one stored query. Entry storage for
    /// every committed and transaction-private image is reserved at startup.
    pub max_stored_query_dependencies_per_object: usize,
    /// Fixed number of ordinary view catalog slots.
    pub max_views: usize,
    /// Fixed number of materialized-view catalog slots. Their backing tables
    /// continue to draw from `max_tables`.
    pub max_materialized_views: usize,
    /// Fixed number of stored routine catalog slots.
    pub max_routines: usize,
    /// Fixed number of user-defined cast catalog slots.
    pub max_casts: usize,
    /// Fixed number of user-defined operator catalog slots.
    pub max_operators: usize,
    /// Fixed number of user-defined operator-family catalog slots.
    pub max_operator_families: usize,
    /// Fixed number of user-defined operator-class catalog slots.
    pub max_operator_classes: usize,
    /// Fixed number of trigger catalog slots.
    pub max_triggers: usize,
    /// Fixed number of row-level security policy catalog slots, shared by tables.
    pub max_policies: usize,
    /// Fixed number of publication catalog slots.
    pub max_publications: usize,
    /// Fixed number of user-defined collation catalog slots.
    pub max_collations: usize,
    /// Fixed number of user-defined conversion catalog slots.
    pub max_conversions: usize,
    /// Fixed number of text-search parser, template, dictionary, and
    /// configuration catalog slots. Every database holds its own copy of the
    /// 66 built-in objects; `postgres`, `template1` and `template0` take 198.
    pub max_text_search_objects: usize,
    /// Fixed number of event-trigger catalog slots.
    pub max_event_triggers: usize,
    /// Fixed number of cluster-wide tablespace catalog slots, including the
    /// two built-in tablespaces.
    pub max_tablespaces: usize,
    /// Fixed number of object-comment catalog slots.
    pub max_comments: usize,
    /// Fixed number of large-object identities in the cluster catalog.
    pub max_large_objects: usize,
    /// Sparse 2 KiB large-object pages that may be resident in the page map.
    pub large_object_pages: usize,
    /// Transaction-scoped large-object descriptors per connection.
    pub max_large_object_descriptors: usize,
    /// Fixed number of rewrite-rule slots, including one `_RETURN` rule per
    /// ordinary view.
    pub max_rules: usize,
    /// Colon-separated PostgreSQL extension roots; controls live below each
    /// root's `extension` directory. `$system` names the built-in packages
    /// (`plpgsql`), as PostgreSQL's does. Empty selects the durable packages
    /// and `$system`, PostgreSQL's default.
    pub extension_control_path: String,
    /// Number of installation and update scripts retained at startup.
    pub max_extension_scripts: usize,
    /// Aggregate bytes retained for SQL extension scripts.
    pub extension_script_bytes: usize,
    /// Fixed number of durable logical replication slots.
    pub max_replication_slots: usize,
    /// Fixed number of durable logical replication subscriptions.
    pub max_subscriptions: usize,
    /// Database-local foreign-data wrapper catalog slots.
    pub max_foreign_data_wrappers: usize,
    /// Database-local foreign-server catalog slots.
    pub max_foreign_servers: usize,
    /// Database-local foreign user-mapping catalog slots.
    pub max_user_mappings: usize,
    /// postgres_fdw connections open at once across all clients, cached
    /// past their transactions as PostgreSQL's connection cache keeps them.
    pub max_foreign_sessions: usize,
    /// Fixed receive buffer for postgres_fdw queries.
    pub foreign_receive_bytes: usize,
    /// Fixed send buffer for postgres_fdw queries; it also bounds the values
    /// one `batch_size` INSERT batch queues, and sizes each connection's COPY
    /// FROM queue for foreign tables.
    pub foreign_send_bytes: usize,
    /// Additional roots for postgres_fdw TLS.
    pub foreign_tls_ca_file: String,
    /// Fixed receive buffer for each outbound pgoutput subscription worker.
    pub subscription_receive_bytes: usize,
    /// Fixed send buffer for each outbound pgoutput subscription worker.
    pub subscription_send_bytes: usize,
    /// Fixed per-worker tuple/conversion arena, reclaimed only at a remote
    /// transaction boundary.
    pub subscription_arena_bytes: usize,
    /// Relation descriptors retained per outbound pgoutput worker.
    pub subscription_relation_capacity: usize,
    /// Additional roots for outbound PostgreSQL publisher TLS; the common
    /// rustls trust set is always present.
    pub subscription_tls_ca_file: String,
    /// Open SQL cursors per connection (DECLARE ... CURSOR).
    pub max_cursors: usize,
    /// Typed row bytes per SQL cursor, including each row's six-byte header.
    pub cursor_bytes: usize,
    /// Query, captured parameters and execution positions per SQL cursor.
    pub cursor_query_bytes: usize,
    /// Per-connection query, parameters and read positions of a large result
    /// that resumes row by row as its client reads; zero disables resuming
    /// and such results queue in the result spool instead. Required.
    pub result_stream_bytes: usize,
    /// Result streams per connection, each `result_stream_bytes`: a running
    /// statement uses one and each suspended paged portal keeps one. When all
    /// are held, another large result queues in the result spool and another
    /// paged portal buffers in `portal_result_bytes`. At least 1. Required.
    pub result_stream_slots: usize,
    /// Row metadata slots shared by ordinary tables across all databases.
    pub row_overlay_slots: usize,
    /// Shared foreground bytes for retained row identities and DML buffers;
    /// a multiple of 64 bytes, with each active extent rounded to that alignment.
    pub row_work_bytes: usize,
    /// Concurrent leases on the shared foreground row workspace.
    pub row_work_leases: usize,
    /// Shared startup bytes for live procedural control records.
    pub execution_control_bytes: usize,
    /// Concurrent owned ranges in the execution control pool.
    pub execution_control_leases: usize,
    /// Shared startup bytes for actual table definitions and index bindings.
    pub table_metadata_bytes: usize,
    /// Concurrent owned ranges in the table metadata pool.
    pub table_metadata_leases: usize,
    /// Shared startup bytes for analyzed-column statistics images.
    pub statistics_bytes: usize,
    /// Concurrent owned ranges in the statistics pool, including retained images.
    pub statistics_leases: usize,
    /// Index lifetimes sharing activity counters, including retained readers.
    pub index_statistics_slots: usize,
    /// Shared bytes queuing result output for clients that read slower than
    /// statements produce it; a multiple of 64 bytes.
    pub result_spool_bytes: usize,
    /// Connections that can hold result spool output at once.
    pub result_spool_leases: usize,
    /// Shared bytes for the build sides of retained plan nodes, such as a
    /// result stream's hash join table; a multiple of 64 bytes. A build that
    /// does not fit fails with `54000` naming this setting. Required.
    pub plan_build_bytes: usize,
    /// Retained plan nodes that can hold a build side at once. Required.
    pub plan_build_leases: usize,
    /// Shared bytes holding error messages, DETAIL and HINT text longer than
    /// 192 bytes, such as an invalid input value quoted whole; a multiple of
    /// 64 bytes. Text that does not fit fails with `54000` naming this
    /// setting instead of being cut. Required.
    pub error_text_bytes: usize,
    /// Long error texts that can be held at once. Required.
    pub error_text_leases: usize,
    /// Shared identities for retained table schemas and synthetic query columns.
    pub definition_image_slots: usize,
    /// Entries retained by each in-RAM value-index acceleration cache before it
    /// becomes incomplete and probes fall through to authoritative row SSTs.
    /// This controls performance coverage, never table size or correctness.
    pub value_index_rows: usize,
    /// Total value-index buffers shared across all tables (one per distinct
    /// constrained or named-index column tuple). Full rebuilds reserve their
    /// new set while readers keep the old set. Index changes share unchanged bindings.
    /// Exhausting the pool at DDL is a loud static-capacity error.
    pub max_value_indexes: usize,
    /// RAM cache of object-storage blocks.
    pub block_cache_bytes: usize,
    /// Disk budget for locally cached objects (not RAM).
    pub disk_cache_bytes: usize,
    /// Fixed local-disk budget for session-temporary table SSTs. Unlike the
    /// object cache, this store is authoritative only for the running process:
    /// it is recreated empty at startup and never published to object storage.
    pub temporary_spill_bytes: usize,
    /// Local-disk file shared by all connections for queued AFTER trigger
    /// and foreign key events past each connection's `deferred_trigger_bytes`.
    /// Required: recreated empty at startup; 0 keeps every queue in memory.
    pub trigger_event_spill_bytes: usize,
    /// Durable object storage on/off. When on, checkpoints snapshot to the
    /// configured bucket and prefix and a wiped node cold-starts from them.
    pub object_store_on: bool,
    /// `object_store = sim`: storage backed by the in-process deterministic
    /// virtual namespace instead of a network endpoint — the storage VOPR's
    /// seam. Implies `object_store_on`; refused by the real server binary (the
    /// virtual namespace allocates freely and exists for simulation tests).
    pub object_store_sim: bool,
    /// Publish committed journal batches to durable object storage. Required
    /// with `object_store = on`: local disk is a cache.
    pub wal_upload: bool,
    /// Success waits for commit-batch publication (RPO=0 against cache loss).
    /// Required with object storage.
    pub wal_upload_sync: bool,
    /// Scratch for a published commit batch. Must hold one journal batch.
    pub wal_upload_buffer_bytes: usize,
    /// Startup-fixed buffer for one complete checkpoint manifest. Catalog
    /// growth beyond it fails loudly before publication.
    pub checkpoint_manifest_bytes: usize,
    /// Commit-batch identities retained while cold recovery walks the durable
    /// head chain into ascending replay order.
    pub checkpoint_commit_batches: usize,
    /// Named checkpoint-consistent backups retained in object storage.
    pub max_backups: usize,
    /// Content-addressed block identities retained by one checkpoint garbage
    /// collection keep-set.
    pub checkpoint_live_blocks: usize,
    /// Object identities staged by one garbage collection or backup-export scan.
    pub checkpoint_garbage_batch_objects: usize,
    /// DELETE requests issued by one paced maintenance beat.
    pub checkpoint_delete_objects_per_beat: usize,
    /// Physical row-version entries retained while one SST pair is merged.
    pub checkpoint_merge_entries: usize,
    /// Committed versions scheduled by one retained table checkpoint writer.
    pub checkpoint_write_entries: usize,
    /// S3-compatible data-plane authority (`host:port`).
    pub object_store_endpoint: String,
    /// Bucket containing this database's durable objects.
    pub object_store_bucket: String,
    /// Prepended to every object key within the bucket.
    pub object_store_prefix: String,
    /// Signature Version 4 region/signing scope.
    pub object_store_region: String,
    /// Explicit Signature Version 4 credentials. Credential discovery through
    /// vendor SDKs or instance metadata is outside the engine.
    pub object_store_access_key: String,
    pub object_store_secret_key: String,
    /// Optional temporary-credential session token.
    pub object_store_session_token: String,
    /// Owner-only file reloaded for allocation-free credential rotation.
    pub object_store_credentials_file: String,
    /// Standard S3 bucket addressing used for every request.
    pub object_store_addressing: ObjectStoreAddressing,
    /// Request/response head assembly buffer.
    pub object_store_head_bytes: usize,
    /// Largest response body (bounds ranged GETs and LIST pages).
    pub object_store_response_bytes: usize,
    /// Independently connected durable-block GET slots. Each reserves its
    /// request and response buffers at startup; exhaustion parks the caller.
    pub object_store_get_slots: usize,
    /// Independently connected upload slots. Each owns up to
    /// wal_upload_buffer_bytes of immutable request data until completion.
    pub object_store_put_slots: usize,
    /// Physical-block upload clients, independent of journal publication.
    pub object_store_block_put_slots: usize,
    /// Distinct durable blocks one statement may download while it restarts
    /// after waits. A restarted attempt that downloads a block again or one
    /// more block reads the rest of its statement synchronously.
    pub statement_restart_waits: usize,
    /// Deadline after which a pending durable-block GET may use one spare
    /// fixed slot for a duplicate request. Zero disables hedging.
    pub object_store_hedge_after_ms: u64,
    /// TLS to the object store (rustls, the single whitelisted dependency
    /// exception, isolated behind mem::guard::tls_scope).
    pub object_store_tls: bool,
    /// Extra PEM root certificates for object-store TLS (self-signed test
    /// endpoints); empty = the compiled-in Mozilla roots alone.
    pub object_store_tls_ca_file: String,
    /// Base byte ceiling for object-store TLS. Startup adds headroom for
    /// every subscription transport and, when enabled, server-side session.
    pub tls_pool_bytes: usize,
    /// Server-side TLS: answer the SSLRequest probe with `S` and negotiate TLS
    /// for the client connection. Requires `tls_cert_file` and `tls_key_file`.
    pub tls_on: bool,
    /// PEM certificate chain presented to clients when `tls_on`.
    pub tls_cert_file: String,
    /// PEM private key for `tls_cert_file`.
    pub tls_key_file: String,
    /// Per-connection staging for one COPY FROM data row (rows may split
    /// across CopyData messages). A row larger than this fails loudly.
    pub copy_line_bytes: usize,
    /// Encoded COPY rows retained for statement triggers, per connection and
    /// subscription worker. Reserved at startup; exhaustion aborts the COPY.
    pub copy_transition_bytes: usize,
    /// Locale resolved once for PostgreSQL's `default` collation. It is never
    /// taken from the process environment during query execution.
    pub database_collation_locale: String,
    /// Startup-reserved bytes for each side of one locale comparison.
    pub collation_scratch_bytes: usize,
    #[cfg(test)]
    pub(crate) test_data_dir_cleanup: Option<std::sync::Arc<TestDataDirCleanup>>,
    /// Test builds repeat each commit's reached-table catalog capture over
    /// every table and fail on any difference.
    #[cfg(test)]
    pub(crate) catalog_capture_cross_check: bool,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TestDataDirCleanup(std::path::PathBuf);

#[cfg(test)]
impl Drop for TestDataDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An empty directory that no other test in this process shares. Tests run on
/// parallel threads; a shared directory lets one test remove files another is
/// opening, and macOS then fails the open with EINVAL rather than ENOENT.
#[cfg(test)]
pub(crate) fn unique_test_dir(label: &str) -> std::path::PathBuf {
    static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pos3ql-{label}-{}-{sequence}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

impl Config {
    pub(crate) const fn execution_scratch_slots(&self) -> usize {
        self.max_sql_workers.saturating_add(1)
    }

    pub(crate) const fn execution_workspace_slots(&self) -> usize {
        self.query_workspace_slots.saturating_add(1)
    }

    /// Role catalog slots: `max_roles` (including `postgres`) plus
    /// PostgreSQL's predefined roles, which are always present.
    pub fn role_catalog_slots(&self) -> usize {
        self.max_roles + crate::storage::PREDEFINED_ROLE_COUNT
    }

    /// Role membership slots: `max_role_memberships` plus the memberships
    /// initdb grants among predefined roles.
    pub fn role_membership_catalog_slots(&self) -> usize {
        self.max_role_memberships + crate::storage::INITDB_MEMBERSHIPS.len()
    }

    /// Explicit development fixture; the server requires a configuration file.
    pub fn default_dev() -> Self {
        Self {
            transaction_mode: TransactionMode::Mvcc,
            commit_queue_slots: 4,
            listen_addr: "127.0.0.1:5433".to_string(),
            operations_listen_addr: String::new(),
            operations_max_connections: 4,
            log_format: LogFormat::Text,
            data_dir: "./data".to_string(),
            max_connections: 64,
            query_workspace_slots: 1,
            max_sql_workers: 1,
            sql_workers: 1,
            config_file: String::new(),
            auth: "trust".to_string(),
            password: String::new(),
            conn_recv_buffer_bytes: 64 * KIB,
            conn_send_buffer_bytes: 64 * KIB,
            sql_arena_bytes: 32 * MIB,
            work_arena_bytes: 64 * MIB,
            catalog_image_bytes: 8 * MIB,
            max_join_relations: 128,
            max_prepared: 64,
            prepared_bytes: 8 * KIB,
            routine_input_slots: 128,
            max_portals: 4,
            portal_bytes: 4 * KIB,
            portal_result_bytes: 64 * KIB,
            txn_rows: 8192,
            max_ddl_per_transaction: 256,
            max_catalog_versions_per_object: 8,
            catalog_history_bytes: 16 * MIB,
            row_history_slots: 65_536,
            max_row_versions_per_row: 8,
            max_spill_generations_per_table: 8,
            max_savepoints_per_transaction: 16,
            max_deferred_constraints_per_transaction: 128,
            deferred_trigger_bytes: 256 * KIB,
            max_analyze_per_transaction: 64,
            max_prepared_transactions: 0,
            max_locks_per_transaction: 64,
            write_step_levels: 4,
            memtable_bytes: 64 * MIB,
            wal_bytes: 256 * MIB,
            wal_buffer_bytes: MIB,
            max_tables: 32,
            max_databases: 32,
            max_schemas: 32,
            max_sequences: 64,
            max_domains: 32,
            max_enums: 32,
            max_enum_labels_per_type: 256,
            max_composites: 32,
            max_roles: 64,
            max_role_memberships: 256,
            max_role_settings: 128,
            max_acl_entries: 512,
            max_column_acl_entries: 1024,
            max_default_acl_entries: 256,
            max_parameter_acl_entries: 128,
            max_builtin_routine_entries: 64,
            max_indexes: 32,
            max_extended_statistics: 256,
            max_brin_unsummarized_ranges_per_index: 64,
            max_stored_query_dependencies_per_object: 64,
            max_views: 32,
            max_materialized_views: 32,
            max_routines: 32,
            max_casts: 32,
            max_operators: 32,
            max_operator_families: 32,
            max_operator_classes: 32,
            max_triggers: 32,
            max_policies: 256,
            max_publications: 32,
            max_collations: 128,
            max_conversions: 128,
            max_text_search_objects: 2_560,
            max_event_triggers: 64,
            max_tablespaces: 64,
            max_comments: 64,
            max_large_objects: 1024,
            large_object_pages: 8192,
            max_large_object_descriptors: 64,
            max_rules: 128,
            extension_control_path: String::new(),
            max_extension_scripts: 128,
            extension_script_bytes: 4 * MIB,
            max_replication_slots: 16,
            max_subscriptions: 16,
            max_foreign_data_wrappers: 16,
            max_foreign_servers: 32,
            max_user_mappings: 64,
            max_foreign_sessions: 16,
            foreign_receive_bytes: 256 * KIB,
            foreign_send_bytes: 64 * KIB,
            foreign_tls_ca_file: String::new(),
            subscription_receive_bytes: 64 * KIB,
            subscription_send_bytes: 16 * KIB,
            subscription_arena_bytes: MIB,
            subscription_relation_capacity: 64,
            subscription_tls_ca_file: String::new(),
            max_cursors: 4,
            cursor_bytes: 256 * 1024,
            cursor_query_bytes: 256 * KIB,
            result_stream_bytes: 256 * KIB,
            result_stream_slots: 2,
            row_overlay_slots: 8192,
            row_work_bytes: 8 * MIB,
            row_work_leases: 128,
            execution_control_bytes: 256 * 1024,
            execution_control_leases: 256,
            table_metadata_bytes: 64 * MIB,
            table_metadata_leases: 8192,
            statistics_bytes: MIB,
            statistics_leases: 1024,
            index_statistics_slots: 4096,
            result_spool_bytes: 16 * MIB,
            result_spool_leases: 64,
            plan_build_bytes: 16 * MIB,
            plan_build_leases: 64,
            error_text_bytes: MIB,
            error_text_leases: 64,
            definition_image_slots: 256,
            value_index_rows: 8192,
            max_value_indexes: 16,
            block_cache_bytes: 128 * MIB,
            disk_cache_bytes: GIB,
            temporary_spill_bytes: GIB,
            trigger_event_spill_bytes: GIB,
            object_store_on: false,
            object_store_sim: false,
            wal_upload: false,
            wal_upload_sync: false,
            wal_upload_buffer_bytes: 8 * MIB,
            checkpoint_manifest_bytes: 256 * KIB,
            checkpoint_commit_batches: 4096,
            max_backups: 16,
            checkpoint_live_blocks: 64 * 1024,
            checkpoint_garbage_batch_objects: 4096,
            checkpoint_delete_objects_per_beat: 16,
            checkpoint_merge_entries: 512 * 1024,
            checkpoint_write_entries: 64 * 1024,
            object_store_endpoint: "127.0.0.1:9000".to_string(),
            object_store_bucket: "pos3ql".to_string(),
            object_store_prefix: String::new(),
            object_store_region: "us-east-1".to_string(),
            object_store_access_key: String::new(),
            object_store_secret_key: String::new(),
            object_store_session_token: String::new(),
            object_store_credentials_file: String::new(),
            object_store_addressing: ObjectStoreAddressing::Path,
            object_store_head_bytes: 16 * KIB,
            object_store_response_bytes: 4 * MIB,
            object_store_get_slots: 4,
            object_store_put_slots: 4,
            object_store_block_put_slots: 4,
            object_store_hedge_after_ms: 0,
            statement_restart_waits: 64,
            object_store_tls: false,
            object_store_tls_ca_file: String::new(),
            tls_pool_bytes: 4 * MIB,
            tls_on: false,
            tls_cert_file: String::new(),
            tls_key_file: String::new(),
            copy_line_bytes: 256 * KIB,
            copy_transition_bytes: 256 * KIB,
            database_collation_locale: "C".to_string(),
            collation_scratch_bytes: 256 * KIB,
            #[cfg(test)]
            test_data_dir_cleanup: None,
            #[cfg(test)]
            catalog_capture_cross_check: true,
        }
    }

    /// Loads an owner-only credential file before runtime allocation freezes.
    /// The path remains configured so the server can atomically reload it.
    pub fn resolve_object_store_credentials(&mut self) -> Result<(), String> {
        if !self.object_store_on
            || self.object_store_sim
            || self.object_store_credentials_file.is_empty()
        {
            return Ok(());
        }
        let credentials =
            crate::object_store::load_credentials_file(&self.object_store_credentials_file)
                .map_err(|error| error.to_string())?;
        self.object_store_access_key = credentials.access_key().to_string();
        self.object_store_secret_key = credentials.secret_key().to_string();
        self.object_store_session_token = credentials.session_token().to_string();
        Ok(())
    }

    pub fn clear_object_store_credentials(&mut self) {
        for value in [
            &mut self.object_store_access_key,
            &mut self.object_store_secret_key,
            &mut self.object_store_session_token,
        ] {
            // Zero is valid UTF-8. Volatile writes keep the scrub observable
            // even though the String is released immediately afterwards.
            for byte in unsafe { value.as_mut_vec() } {
                unsafe { core::ptr::write_volatile(byte, 0) };
            }
            value.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn remove_test_data_dir_on_drop(&mut self) {
        self.test_data_dir_cleanup = Some(std::sync::Arc::new(TestDataDirCleanup(
            self.data_dir.clone().into(),
        )));
    }

    /// Parses `key = value` lines over the development defaults.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config = Self::default_dev();
        let mut seen: Vec<String> = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let line_no = index + 1;
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(ConfigError::at(
                    line_no,
                    format!("expected key = value, got '{line}'"),
                ));
            };
            let key = key.trim();
            let value = value.trim();
            let canonical_key = key;
            if seen.iter().any(|seen_key| seen_key == canonical_key) {
                return Err(ConfigError::at(
                    line_no,
                    format!("duplicate setting '{canonical_key}'"),
                ));
            }
            seen.push(canonical_key.to_string());
            match canonical_key {
                "commit_queue_slots" => {
                    config.commit_queue_slots = parse_count(value)
                        .map_err(|message| ConfigError::at(line_no, message))?
                        as usize;
                }
                "transaction_mode" => {
                    config.transaction_mode = match value {
                        "mvcc" => TransactionMode::Mvcc,
                        "locking" => TransactionMode::Locking,
                        _ => {
                            return Err(ConfigError::at(
                                line_no,
                                "transaction_mode must be mvcc or locking".to_string(),
                            ));
                        }
                    };
                }
                "listen_addr" => config.listen_addr = value.to_string(),
                "operations_listen_addr" => config.operations_listen_addr = value.to_string(),
                "operations_max_connections" => {
                    config.operations_max_connections =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "log_format" => {
                    config.log_format = match value {
                        "text" => LogFormat::Text,
                        "json" => LogFormat::Json,
                        other => {
                            return Err(ConfigError::at(
                                line_no,
                                format!("log_format must be text or json, got '{other}'"),
                            ));
                        }
                    }
                }
                "data_dir" => config.data_dir = value.to_string(),
                "max_connections" => {
                    config.max_connections =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "query_workspace_slots" => {
                    config.query_workspace_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_sql_workers" => {
                    config.max_sql_workers =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "sql_workers" => {
                    config.sql_workers =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_replication_slots" => {
                    config.max_replication_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_subscriptions" => {
                    config.max_subscriptions =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_foreign_data_wrappers" => {
                    config.max_foreign_data_wrappers =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_foreign_servers" => {
                    config.max_foreign_servers =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_user_mappings" => {
                    config.max_user_mappings =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_foreign_sessions" => {
                    config.max_foreign_sessions =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "foreign_receive_bytes" => {
                    config.foreign_receive_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "foreign_send_bytes" => {
                    config.foreign_send_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "foreign_tls_ca_file" => config.foreign_tls_ca_file = value.to_string(),
                "subscription_receive_bytes" => {
                    config.subscription_receive_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "subscription_send_bytes" => {
                    config.subscription_send_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "subscription_arena_bytes" => {
                    config.subscription_arena_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "subscription_relation_capacity" => {
                    config.subscription_relation_capacity =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "subscription_tls_ca_file" => config.subscription_tls_ca_file = value.to_string(),
                "auth" => {
                    if !matches!(value, "trust" | "password" | "md5" | "scram-sha-256") {
                        return Err(ConfigError::at(
                            line_no,
                            format!(
                                "auth must be trust, password, md5 or scram-sha-256, got '{value}'"
                            ),
                        ));
                    }
                    config.auth = value.to_string();
                }
                "password" => {
                    if value.len() > crate::storage::ROLE_PASSWORD_MAX {
                        return Err(ConfigError::at(
                            line_no,
                            format!(
                                "password exceeds {} bytes",
                                crate::storage::ROLE_PASSWORD_MAX
                            ),
                        ));
                    }
                    config.password = value.to_string();
                }
                "conn_recv_buffer_bytes" => {
                    config.conn_recv_buffer_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "conn_send_buffer_bytes" => {
                    config.conn_send_buffer_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "sql_arena_bytes" => {
                    config.sql_arena_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "catalog_history_bytes" => {
                    config.catalog_history_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "row_history_slots" => {
                    config.row_history_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "work_arena_bytes" => {
                    config.work_arena_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "catalog_image_bytes" => {
                    config.catalog_image_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "max_join_relations" => {
                    config.max_join_relations =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_prepared" => {
                    config.max_prepared =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "prepared_bytes" => {
                    config.prepared_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "routine_input_slots" => {
                    config.routine_input_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_portals" => {
                    config.max_portals =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "portal_bytes" => {
                    config.portal_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "portal_result_bytes" => {
                    config.portal_result_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "txn_rows" => {
                    config.txn_rows =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_ddl_per_transaction" => {
                    config.max_ddl_per_transaction =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_catalog_versions_per_object" => {
                    config.max_catalog_versions_per_object =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_row_versions_per_row" => {
                    config.max_row_versions_per_row =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_spill_generations_per_table" => {
                    config.max_spill_generations_per_table =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_savepoints_per_transaction" => {
                    config.max_savepoints_per_transaction =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "max_deferred_constraints_per_transaction" => {
                    config.max_deferred_constraints_per_transaction =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "deferred_trigger_bytes" => {
                    config.deferred_trigger_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?;
                }
                "max_analyze_per_transaction" => {
                    config.max_analyze_per_transaction =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "max_prepared_transactions" => {
                    config.max_prepared_transactions =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_locks_per_transaction" => {
                    config.max_locks_per_transaction =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "write_step_levels" => {
                    config.write_step_levels =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "memtable_bytes" => {
                    config.memtable_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "wal_bytes" => {
                    config.wal_bytes = parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "wal_buffer_bytes" => {
                    config.wal_buffer_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "max_tables" => {
                    config.max_tables =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_databases" => {
                    config.max_databases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_schemas" => {
                    config.max_schemas =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_sequences" => {
                    config.max_sequences =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_domains" => {
                    config.max_domains =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_enums" => {
                    config.max_enums =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_enum_labels_per_type" => {
                    config.max_enum_labels_per_type =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_composites" => {
                    config.max_composites =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_roles" => {
                    config.max_roles =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_role_memberships" => {
                    config.max_role_memberships =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_role_settings" => {
                    config.max_role_settings =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_acl_entries" => {
                    config.max_acl_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_column_acl_entries" => {
                    config.max_column_acl_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_default_acl_entries" => {
                    config.max_default_acl_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_parameter_acl_entries" => {
                    config.max_parameter_acl_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_builtin_routine_entries" => {
                    config.max_builtin_routine_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_indexes" => {
                    config.max_indexes =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_extended_statistics" => {
                    config.max_extended_statistics =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "max_brin_unsummarized_ranges_per_index" => {
                    config.max_brin_unsummarized_ranges_per_index =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_stored_query_dependencies_per_object" => {
                    config.max_stored_query_dependencies_per_object =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_views" => {
                    config.max_views =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_materialized_views" => {
                    config.max_materialized_views =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_routines" => {
                    config.max_routines =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_casts" => {
                    config.max_casts =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_operators" => {
                    config.max_operators =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_operator_families" => {
                    config.max_operator_families =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_operator_classes" => {
                    config.max_operator_classes =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_triggers" => {
                    config.max_triggers =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_policies" => {
                    config.max_policies =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_publications" => {
                    config.max_publications =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_collations" => {
                    config.max_collations =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_conversions" => {
                    config.max_conversions =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_text_search_objects" => {
                    config.max_text_search_objects =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_event_triggers" => {
                    config.max_event_triggers =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_tablespaces" => {
                    config.max_tablespaces =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_comments" => {
                    config.max_comments =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_large_objects" => {
                    config.max_large_objects =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "large_object_pages" => {
                    config.large_object_pages =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_large_object_descriptors" => {
                    config.max_large_object_descriptors =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_rules" => {
                    config.max_rules =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "extension_control_path" => config.extension_control_path = value.to_string(),
                "max_extension_scripts" => {
                    config.max_extension_scripts =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "extension_script_bytes" => {
                    config.extension_script_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "max_cursors" => {
                    config.max_cursors =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "cursor_bytes" => {
                    config.cursor_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "cursor_query_bytes" => {
                    config.cursor_query_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "result_stream_bytes" => {
                    config.result_stream_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "result_stream_slots" => {
                    config.result_stream_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "row_overlay_slots" => {
                    config.row_overlay_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "row_work_bytes" => {
                    config.row_work_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "row_work_leases" => {
                    config.row_work_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "execution_control_bytes" => {
                    config.execution_control_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "execution_control_leases" => {
                    config.execution_control_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "definition_image_slots" => {
                    config.definition_image_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "table_metadata_bytes" => {
                    config.table_metadata_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "table_metadata_leases" => {
                    config.table_metadata_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "statistics_bytes" => {
                    config.statistics_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "statistics_leases" => {
                    config.statistics_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "index_statistics_slots" => {
                    config.index_statistics_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "result_spool_bytes" => {
                    config.result_spool_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "result_spool_leases" => {
                    config.result_spool_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "plan_build_bytes" => {
                    config.plan_build_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "plan_build_leases" => {
                    config.plan_build_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "error_text_bytes" => {
                    config.error_text_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "error_text_leases" => {
                    config.error_text_leases =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "value_index_rows" => {
                    config.value_index_rows =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_value_indexes" => {
                    config.max_value_indexes =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "block_cache_bytes" => {
                    config.block_cache_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "disk_cache_bytes" => {
                    config.disk_cache_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "trigger_event_spill_bytes" => {
                    config.trigger_event_spill_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?;
                }
                "temporary_spill_bytes" => {
                    config.temporary_spill_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "wal_upload" => {
                    config.wal_upload = match value {
                        "on" | "true" => true,
                        "off" | "false" => false,
                        other => {
                            return Err(ConfigError::at(
                                line_no,
                                format!("wal_upload must be on or off, got '{other}'"),
                            ));
                        }
                    }
                }
                "wal_upload_sync" => {
                    config.wal_upload_sync = match value {
                        "on" | "true" => true,
                        "off" | "false" => false,
                        other => {
                            return Err(ConfigError::at(
                                line_no,
                                format!("wal_upload_sync must be on or off, got '{other}'"),
                            ));
                        }
                    }
                }
                "wal_upload_buffer_bytes" => {
                    config.wal_upload_buffer_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "checkpoint_manifest_bytes" => {
                    config.checkpoint_manifest_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "checkpoint_commit_batches" => {
                    config.checkpoint_commit_batches =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "max_backups" => {
                    config.max_backups =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "checkpoint_live_blocks" => {
                    config.checkpoint_live_blocks =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "checkpoint_garbage_batch_objects" => {
                    config.checkpoint_garbage_batch_objects =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "checkpoint_delete_objects_per_beat" => {
                    config.checkpoint_delete_objects_per_beat =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "checkpoint_write_entries" => {
                    config.checkpoint_write_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "checkpoint_merge_entries" => {
                    config.checkpoint_merge_entries =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "object_store" => match value {
                    "on" | "true" => config.object_store_on = true,
                    "off" | "false" => config.object_store_on = false,
                    "sim" => {
                        config.object_store_on = true;
                        config.object_store_sim = true;
                    }
                    other => {
                        return Err(ConfigError::at(
                            line_no,
                            format!("object_store must be on, off or sim, got '{other}'"),
                        ));
                    }
                },
                "object_store_endpoint" => config.object_store_endpoint = value.to_string(),
                "object_store_bucket" => config.object_store_bucket = value.to_string(),
                "object_store_prefix" => config.object_store_prefix = value.to_string(),
                "object_store_region" => config.object_store_region = value.to_string(),
                "object_store_access_key" => config.object_store_access_key = value.to_string(),
                "object_store_secret_key" => config.object_store_secret_key = value.to_string(),
                "object_store_session_token" => {
                    config.object_store_session_token = value.to_string()
                }
                "object_store_credentials_file" => {
                    config.object_store_credentials_file = value.to_string()
                }
                "object_store_addressing" => {
                    config.object_store_addressing = match value {
                        "path" => ObjectStoreAddressing::Path,
                        "virtual_hosted" => ObjectStoreAddressing::VirtualHosted,
                        other => {
                            return Err(ConfigError::at(
                                line_no,
                                format!(
                                    "object_store_addressing must be path or virtual_hosted, got '{other}'"
                                ),
                            ));
                        }
                    }
                }
                "object_store_head_bytes" => {
                    config.object_store_head_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "object_store_response_bytes" => {
                    config.object_store_response_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "object_store_put_slots" => {
                    config.object_store_put_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "object_store_block_put_slots" => {
                    config.object_store_block_put_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize;
                }
                "object_store_get_slots" => {
                    config.object_store_get_slots =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "statement_restart_waits" => {
                    config.statement_restart_waits =
                        parse_count(value).map_err(|m| ConfigError::at(line_no, m))? as usize
                }
                "object_store_hedge_after_ms" => {
                    config.object_store_hedge_after_ms =
                        u64::from(parse_count(value).map_err(|m| ConfigError::at(line_no, m))?)
                }
                "object_store_tls" => {
                    config.object_store_tls = match value {
                        "on" | "true" => true,
                        "off" | "false" => false,
                        other => {
                            return Err(ConfigError::at(
                                line_no,
                                format!("object_store_tls must be on or off, got '{other}'"),
                            ));
                        }
                    }
                }
                "object_store_tls_ca_file" => config.object_store_tls_ca_file = value.to_string(),
                "tls_pool_bytes" => {
                    config.tls_pool_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "tls_on" => {
                    config.tls_on = match value {
                        "on" | "true" => true,
                        "off" | "false" => false,
                        other => {
                            return Err(ConfigError::at(
                                line_no,
                                format!("tls_on must be on or off, got '{other}'"),
                            ));
                        }
                    }
                }
                "tls_cert_file" => config.tls_cert_file = value.to_string(),
                "tls_key_file" => config.tls_key_file = value.to_string(),
                "copy_line_bytes" => {
                    config.copy_line_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "copy_transition_bytes" => {
                    config.copy_transition_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                "database_collation_locale" => {
                    if value.is_empty() || value.as_bytes().contains(&0) {
                        return Err(ConfigError::at(
                            line_no,
                            "database_collation_locale must be a non-empty locale name".to_string(),
                        ));
                    }
                    config.database_collation_locale = value.to_string();
                }
                "collation_scratch_bytes" => {
                    config.collation_scratch_bytes =
                        parse_size(value).map_err(|m| ConfigError::at(line_no, m))?
                }
                _ => return Err(ConfigError::at(line_no, format!("unknown key '{key}'"))),
            }
        }
        if !seen.iter().any(|name| name == "transaction_mode") {
            return Err(ConfigError::at(
                0,
                "transaction_mode must be set explicitly to mvcc or locking".to_string(),
            ));
        }
        if !seen.iter().any(|name| name == "catalog_history_bytes") {
            return Err(ConfigError::at(
                0,
                "catalog_history_bytes must be set explicitly; use zero for locking mode"
                    .to_string(),
            ));
        }
        match config.transaction_mode {
            TransactionMode::Mvcc if config.catalog_history_bytes == 0 => {
                return Err(ConfigError::at(
                    0,
                    "catalog_history_bytes must be greater than zero in mvcc mode".to_string(),
                ));
            }
            TransactionMode::Locking if config.catalog_history_bytes != 0 => {
                return Err(ConfigError::at(
                    0,
                    "catalog_history_bytes must be zero in locking mode".to_string(),
                ));
            }
            _ => {}
        }

        if !seen.iter().any(|name| name == "row_history_slots") {
            return Err(ConfigError::at(
                0,
                "row_history_slots must be set explicitly; use zero for locking mode".to_string(),
            ));
        }
        match config.transaction_mode {
            TransactionMode::Mvcc if config.row_history_slots == 0 => {
                return Err(ConfigError::at(
                    0,
                    "row_history_slots must be greater than zero in mvcc mode".to_string(),
                ));
            }
            TransactionMode::Locking if config.row_history_slots != 0 => {
                return Err(ConfigError::at(
                    0,
                    "row_history_slots must be zero in locking mode".to_string(),
                ));
            }
            _ => {}
        }

        for name in [
            "row_overlay_slots",
            "row_work_bytes",
            "row_work_leases",
            "execution_control_bytes",
            "execution_control_leases",
            "definition_image_slots",
            "table_metadata_bytes",
            "table_metadata_leases",
            "statistics_bytes",
            "statistics_leases",
            "index_statistics_slots",
            "result_spool_bytes",
            "result_spool_leases",
            "result_stream_bytes",
            "result_stream_slots",
            "plan_build_bytes",
            "plan_build_leases",
            "trigger_event_spill_bytes",
            "error_text_bytes",
            "error_text_leases",
        ] {
            if !seen.iter().any(|setting| setting == name) {
                return Err(ConfigError::at(0, format!("{name} must be set explicitly")));
            }
        }
        config.validate_runtime_resources()?;
        // With object storage enabled it is the durable authority, not an
        // asynchronous backup of local disk. Every acknowledged WAL batch
        // must therefore be present there; RAM and disk remain caches.
        if config.object_store_on {
            for (name, size) in [
                ("object_store_head_bytes", config.object_store_head_bytes),
                (
                    "object_store_response_bytes",
                    config.object_store_response_bytes,
                ),
                ("wal_upload_buffer_bytes", config.wal_upload_buffer_bytes),
            ] {
                if size == 0 {
                    return Err(ConfigError::at(
                        0,
                        format!("{name} must be greater than zero"),
                    ));
                }
            }

            if config.commit_queue_slots == 0 {
                return Err(ConfigError::at(
                    0,
                    "commit_queue_slots must be greater than zero".to_string(),
                ));
            }
            if config.object_store_put_slots < 2 {
                return Err(ConfigError::at(
                    0,
                    "object_store_put_slots must be at least 2".to_string(),
                ));
            }
            if config.object_store_block_put_slots == 0 {
                return Err(ConfigError::at(
                    0,
                    "object_store_block_put_slots must be at least 1".to_string(),
                ));
            }
            if config.object_store_get_slots == 0 {
                return Err(ConfigError::at(
                    0,
                    "object_store_get_slots must be at least 1".to_string(),
                ));
            }
            if !seen.iter().any(|s| s == "wal_upload") {
                config.wal_upload = true;
            }
            if config.wal_upload && !seen.iter().any(|s| s == "wal_upload_sync") {
                config.wal_upload_sync = true;
            }
            if !config.wal_upload || !config.wal_upload_sync {
                return Err(ConfigError::at(
                    0,
                    "object_store requires wal_upload = on and wal_upload_sync = on; local disk is a cache, not a durable fallback"
                        .to_string(),
                ));
            }
            if config.wal_upload_buffer_bytes < config.wal_buffer_bytes {
                return Err(ConfigError::at(
                    0,
                    "wal_upload_buffer_bytes must be at least wal_buffer_bytes".to_string(),
                ));
            }
            if !config.object_store_sim {
                for (name, value) in [
                    ("object_store_bucket", config.object_store_bucket.as_str()),
                    ("object_store_region", config.object_store_region.as_str()),
                ] {
                    if value.is_empty() {
                        return Err(ConfigError::at(
                            0,
                            format!("object_store = on requires {name}"),
                        ));
                    }
                }
                if config.object_store_credentials_file.is_empty() {
                    for (name, value) in [
                        (
                            "object_store_access_key",
                            config.object_store_access_key.as_str(),
                        ),
                        (
                            "object_store_secret_key",
                            config.object_store_secret_key.as_str(),
                        ),
                    ] {
                        if value.is_empty() {
                            return Err(ConfigError::at(
                                0,
                                format!(
                                    "object_store = on requires {name} or object_store_credentials_file"
                                ),
                            ));
                        }
                    }
                } else {
                    if config.object_store_credentials_file.len()
                        > crate::object_store::CREDENTIAL_FILE_BYTES
                    {
                        return Err(ConfigError::at(
                            0,
                            "object_store_credentials_file exceeds 4096 bytes".to_string(),
                        ));
                    }
                    if !config.object_store_access_key.is_empty()
                        || !config.object_store_secret_key.is_empty()
                        || !config.object_store_session_token.is_empty()
                    {
                        return Err(ConfigError::at(
                            0,
                            "object_store_credentials_file cannot be combined with inline object-store credentials"
                                .to_string(),
                        ));
                    }
                }
            }
        }
        if !config.operations_listen_addr.is_empty() && config.operations_max_connections == 0 {
            return Err(ConfigError::at(
                0,
                "operations_max_connections must be at least 1 when the operational listener is enabled"
                    .to_string(),
            ));
        }
        if config.query_workspace_slots == 0
            || config.query_workspace_slots > config.max_connections as usize
        {
            return Err(ConfigError::at(
                0,
                "query_workspace_slots must be between 1 and max_connections".to_string(),
            ));
        }
        if seen.iter().any(|name| name == "max_sql_workers")
            && !seen.iter().any(|name| name == "sql_workers")
        {
            return Err(ConfigError::at(
                0,
                "sql_workers must be set explicitly when max_sql_workers is set".to_string(),
            ));
        }
        if config.max_sql_workers == 0
            || config.max_sql_workers > config.query_workspace_slots
            || config.max_sql_workers > MAX_SQL_WORKERS
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_sql_workers must be between 1 and query_workspace_slots, at most {MAX_SQL_WORKERS}"
                ),
            ));
        }
        if config.sql_workers == 0 || config.sql_workers > config.max_sql_workers {
            return Err(ConfigError::at(
                0,
                "sql_workers must be between 1 and max_sql_workers".to_string(),
            ));
        }
        // Server TLS needs a certificate and a key: refuse a half-configured
        // toggle rather than silently accept plaintext.
        if config.tls_on {
            if config.tls_cert_file.is_empty() {
                return Err(ConfigError::at(
                    0,
                    "tls_on requires tls_cert_file".to_string(),
                ));
            }
            if config.tls_key_file.is_empty() {
                return Err(ConfigError::at(
                    0,
                    "tls_on requires tls_key_file".to_string(),
                ));
            }
        }
        if config.collation_scratch_bytes == 0 {
            return Err(ConfigError::at(
                0,
                "collation_scratch_bytes must be greater than zero".to_string(),
            ));
        }
        if config.memtable_bytes > u32::MAX as usize {
            return Err(ConfigError::at(
                0,
                "memtable_bytes must fit the row-location address representation".to_string(),
            ));
        }
        if config.cursor_bytes > u32::MAX as usize {
            return Err(ConfigError::at(
                0,
                "cursor_bytes must fit the cursor wire-offset representation".to_string(),
            ));
        }
        if config.max_cursors != 0 && config.cursor_query_bytes == 0 {
            return Err(ConfigError::at(
                0,
                "cursor_query_bytes must be greater than zero when cursors are enabled".to_string(),
            ));
        }
        if config.checkpoint_manifest_bytes == 0 {
            return Err(ConfigError::at(
                0,
                "checkpoint_manifest_bytes must be greater than zero".to_string(),
            ));
        }
        for (name, value) in [
            (
                "checkpoint_commit_batches",
                config.checkpoint_commit_batches,
            ),
            ("max_backups", config.max_backups),
            ("checkpoint_live_blocks", config.checkpoint_live_blocks),
            (
                "checkpoint_garbage_batch_objects",
                config.checkpoint_garbage_batch_objects,
            ),
            (
                "checkpoint_delete_objects_per_beat",
                config.checkpoint_delete_objects_per_beat,
            ),
            ("checkpoint_merge_entries", config.checkpoint_merge_entries),
            ("checkpoint_write_entries", config.checkpoint_write_entries),
        ] {
            if value == 0 {
                return Err(ConfigError::at(
                    0,
                    format!("{name} must be greater than zero"),
                ));
            }
        }
        if config.checkpoint_delete_objects_per_beat > config.checkpoint_garbage_batch_objects {
            return Err(ConfigError::at(
                0,
                "checkpoint_delete_objects_per_beat must not exceed checkpoint_garbage_batch_objects"
                    .to_string(),
            ));
        }
        if config.trigger_event_spill_bytes != 0
            && config.trigger_event_spill_bytes
                < crate::sql::trigger_events::TRIGGER_EVENT_PAGE_BYTES
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "trigger_event_spill_bytes must be 0 or at least {} bytes",
                    crate::sql::trigger_events::TRIGGER_EVENT_PAGE_BYTES
                ),
            ));
        }
        if config.deferred_trigger_bytes < crate::sql::trigger_events::TRIGGER_EVENT_PAGE_BYTES {
            return Err(ConfigError::at(
                0,
                format!(
                    "deferred_trigger_bytes must be at least {} bytes",
                    crate::sql::trigger_events::TRIGGER_EVENT_PAGE_BYTES
                ),
            ));
        }
        if config.temporary_spill_bytes != 0
            && config.temporary_spill_bytes < crate::store::BLOCK_SIZE
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "temporary_spill_bytes must be at least {} bytes",
                    crate::store::BLOCK_SIZE
                ),
            ));
        }
        if config.max_rules == 0 {
            return Err(ConfigError::at(
                0,
                "max_rules must be greater than zero".to_string(),
            ));
        }
        if [
            config.max_tables,
            config.max_schemas,
            config.max_sequences,
            config.max_domains,
            config.max_enums,
            config.max_enum_labels_per_type,
            config.max_composites,
            config.max_roles,
            config.max_role_memberships,
            config.max_role_settings,
            config.max_acl_entries,
            config.max_column_acl_entries,
            config.max_default_acl_entries,
            config.max_parameter_acl_entries,
            config.max_builtin_routine_entries,
            config.max_indexes,
            config.max_extended_statistics,
            config.max_views,
            config.max_materialized_views,
            config.max_routines,
            config.max_casts,
            config.max_operators,
            config.max_operator_families,
            config.max_operator_classes,
            config.max_triggers,
            config.max_policies,
            config.max_publications,
            config.max_collations,
            config.max_conversions,
            config.max_text_search_objects,
            config.max_event_triggers,
            config.max_comments,
        ]
        .contains(&0)
        {
            return Err(ConfigError::at(
                0,
                "catalog capacities must be greater than zero".to_string(),
            ));
        }
        if config.max_databases < 3 {
            return Err(ConfigError::at(
                0,
                "max_databases must reserve template1, template0, and postgres".to_string(),
            ));
        }
        if config.max_schemas < 3 {
            return Err(ConfigError::at(
                0,
                "max_schemas must reserve the three built-in public schemas".to_string(),
            ));
        }
        if config.max_acl_entries < 3 {
            return Err(ConfigError::at(
                0,
                "max_acl_entries must reserve the three built-in public-schema grants".to_string(),
            ));
        }
        if config.max_tablespaces < 2 {
            return Err(ConfigError::at(
                0,
                "max_tablespaces must reserve the two built-in tablespaces".to_string(),
            ));
        }
        if config.max_text_search_objects < crate::storage::BUILTIN_TEXT_SEARCH_SLOTS {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_text_search_objects must reserve the {} built-in objects",
                    crate::storage::BUILTIN_TEXT_SEARCH_SLOTS
                ),
            ));
        }
        if config.max_locks_per_transaction == 0 {
            return Err(ConfigError::at(
                0,
                "max_locks_per_transaction must be greater than zero".to_string(),
            ));
        }
        if !(1..=Self::MAX_WRITE_STEP_LEVELS).contains(&config.write_step_levels) {
            return Err(ConfigError::at(
                0,
                format!(
                    "write_step_levels must be 1..{}",
                    Self::MAX_WRITE_STEP_LEVELS
                ),
            ));
        }
        if config.max_ddl_per_transaction == 0 {
            return Err(ConfigError::at(
                0,
                "max_ddl_per_transaction must be greater than zero".to_string(),
            ));
        }
        for (name, capacity) in [
            (
                "max_savepoints_per_transaction",
                config.max_savepoints_per_transaction,
            ),
            (
                "max_catalog_versions_per_object",
                config.max_catalog_versions_per_object,
            ),
            ("max_row_versions_per_row", config.max_row_versions_per_row),
            (
                "max_deferred_constraints_per_transaction",
                config.max_deferred_constraints_per_transaction,
            ),
            (
                "max_analyze_per_transaction",
                config.max_analyze_per_transaction,
            ),
            ("max_enum_labels_per_type", config.max_enum_labels_per_type),
            ("deferred_trigger_bytes", config.deferred_trigger_bytes),
        ] {
            if capacity == 0 || capacity > u32::MAX as usize {
                return Err(ConfigError::at(
                    0,
                    format!("{name} must be between 1 and {}", u32::MAX),
                ));
            }
        }
        if config.max_spill_generations_per_table < 2
            || config.max_spill_generations_per_table > u32::MAX as usize
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_spill_generations_per_table must be between 2 and {}",
                    u32::MAX
                ),
            ));
        }
        if config.max_large_objects == 0
            || config.large_object_pages == 0
            || config.max_large_object_descriptors == 0
        {
            return Err(ConfigError::at(
                0,
                "large-object capacities must be greater than zero".to_string(),
            ));
        }
        if config.max_extension_scripts == 0
            || config.max_extension_scripts > 256
            || config.extension_script_bytes == 0
        {
            return Err(ConfigError::at(
                0,
                "max_extension_scripts must be between 1 and 256 and extension_script_bytes must be greater than zero"
                    .to_string(),
            ));
        }
        for (name, capacity) in [
            ("max_tables", config.max_tables),
            ("max_databases", config.max_databases),
            ("max_sequences", config.max_sequences),
            ("max_domains", config.max_domains),
            ("max_enums", config.max_enums),
            ("max_enum_labels_per_type", config.max_enum_labels_per_type),
            ("max_composites", config.max_composites),
            ("max_indexes", config.max_indexes),
            ("max_extended_statistics", config.max_extended_statistics),
            ("max_views", config.max_views),
            ("max_rules", config.max_rules),
            ("max_materialized_views", config.max_materialized_views),
            ("max_routines", config.max_routines),
            ("max_casts", config.max_casts),
            ("max_operators", config.max_operators),
            ("max_operator_families", config.max_operator_families),
            ("max_operator_classes", config.max_operator_classes),
            ("max_triggers", config.max_triggers),
            ("max_policies", config.max_policies),
            ("max_publications", config.max_publications),
            ("max_text_search_objects", config.max_text_search_objects),
            (
                "max_foreign_data_wrappers",
                config.max_foreign_data_wrappers,
            ),
            ("max_foreign_servers", config.max_foreign_servers),
            ("max_user_mappings", config.max_user_mappings),
        ] {
            if capacity > usize::from(u16::MAX) {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the 65535-slot catalog representation"),
                ));
            }
        }
        if config.max_brin_unsummarized_ranges_per_index == 0
            || config.max_brin_unsummarized_ranges_per_index > usize::from(u8::MAX)
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_brin_unsummarized_ranges_per_index must be between 1 and {}",
                    u8::MAX
                ),
            ));
        }
        if config.max_stored_query_dependencies_per_object == 0
            || config.max_stored_query_dependencies_per_object > usize::from(u8::MAX)
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_stored_query_dependencies_per_object must be between 1 and {}",
                    u8::MAX
                ),
            ));
        }
        for (name, capacity) in [
            ("max_schemas", config.max_schemas),
            ("max_collations", config.max_collations),
            ("max_conversions", config.max_conversions),
            ("max_event_triggers", config.max_event_triggers),
        ] {
            if capacity > usize::from(u8::MAX) {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the 255-slot catalog representation"),
                ));
            }
        }
        if config.max_tablespaces > usize::from(u16::MAX) - 1 {
            return Err(ConfigError::at(
                0,
                "max_tablespaces exceeds the 65534-slot tablespace representation".to_string(),
            ));
        }
        if config.max_sequences > crate::storage::MAX_SEQUENCE_CATALOG_SLOTS {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_sequences exceeds the {}-slot sequence OID range",
                    crate::storage::MAX_SEQUENCE_CATALOG_SLOTS
                ),
            ));
        }
        for (name, capacity, maximum) in [
            (
                "max_tables",
                config.max_tables,
                crate::storage::MAX_TABLE_CATALOG_SLOTS,
            ),
            (
                "max_views",
                config.max_views,
                crate::storage::MAX_VIEW_CATALOG_SLOTS,
            ),
        ] {
            if capacity > maximum {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the {maximum}-slot catalog limit"),
                ));
            }
        }
        for (name, capacity, maximum) in [
            (
                "max_domains",
                config.max_domains,
                crate::storage::MAX_DOMAIN_CATALOG_SLOTS,
            ),
            (
                "max_enums",
                config.max_enums,
                crate::storage::MAX_ENUM_CATALOG_SLOTS,
            ),
            (
                "max_composites",
                config.max_composites,
                crate::storage::MAX_COMPOSITE_CATALOG_SLOTS,
            ),
        ] {
            if capacity > maximum {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the {maximum}-slot type OID range"),
                ));
            }
        }
        for (name, capacity, maximum) in [
            (
                "max_roles",
                config.max_roles,
                crate::storage::MAX_ROLE_CATALOG_SLOTS,
            ),
            (
                "max_role_memberships",
                config.max_role_memberships,
                crate::storage::MAX_ROLE_MEMBERSHIP_CATALOG_SLOTS,
            ),
            (
                "max_role_settings",
                config.max_role_settings,
                crate::storage::MAX_ROLE_SETTING_CATALOG_SLOTS,
            ),
            (
                "max_acl_entries",
                config.max_acl_entries,
                crate::storage::MAX_ACL_CATALOG_SLOTS,
            ),
            (
                "max_column_acl_entries",
                config.max_column_acl_entries,
                crate::storage::MAX_COLUMN_ACL_CATALOG_SLOTS,
            ),
            (
                "max_default_acl_entries",
                config.max_default_acl_entries,
                crate::storage::MAX_DEFAULT_ACL_CATALOG_SLOTS,
            ),
            (
                "max_parameter_acl_entries",
                config.max_parameter_acl_entries,
                crate::storage::MAX_PARAMETER_ACL_CATALOG_SLOTS,
            ),
            (
                "max_builtin_routine_entries",
                config.max_builtin_routine_entries,
                crate::storage::MAX_BUILTIN_ROUTINE_CATALOG_SLOTS,
            ),
        ] {
            if capacity > maximum {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the {maximum}-slot catalog representation"),
                ));
            }
        }
        if config.max_foreign_sessions == 0
            || config.foreign_receive_bytes == 0
            || config.foreign_send_bytes == 0
        {
            return Err(ConfigError::at(
                0,
                "foreign PostgreSQL session capacities must be greater than zero".to_string(),
            ));
        }
        if config.subscription_receive_bytes == 0
            || config.subscription_send_bytes == 0
            || config.subscription_arena_bytes == 0
            || config.subscription_relation_capacity == 0
        {
            return Err(ConfigError::at(
                0,
                "subscription worker capacities must be greater than zero".to_string(),
            ));
        }
        Ok(config)
    }

    /// Smallest nonzero `result_stream_bytes`: a stream's bound query, scope
    /// and description need this much before any row position.
    pub const MIN_RESULT_STREAM_BYTES: usize = 64 * KIB;
    /// Upper bound of `write_step_levels`; rules nest no deeper in practice.
    pub const MAX_WRITE_STEP_LEVELS: usize = 64;

    /// Shared resource validation for file and direct embedded startup.
    pub fn validate_runtime_resources(&self) -> Result<(), ConfigError> {
        if !(2..=crate::sql::query::index_paths::joins::RELATION_NUMBERS)
            .contains(&self.max_join_relations)
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "max_join_relations must be between 2 and {}",
                    crate::sql::query::index_paths::joins::RELATION_NUMBERS
                ),
            ));
        }
        if self.result_stream_bytes != 0 && self.result_stream_bytes < Self::MIN_RESULT_STREAM_BYTES
        {
            return Err(ConfigError::at(
                0,
                format!(
                    "result_stream_bytes must be 0 (no result streams) or at least {} bytes",
                    Self::MIN_RESULT_STREAM_BYTES
                ),
            ));
        }
        if self.result_stream_slots == 0 {
            return Err(ConfigError::at(
                0,
                "result_stream_slots must be at least 1".to_string(),
            ));
        }
        for (name, count) in [
            ("row_overlay_slots", self.row_overlay_slots),
            ("row_work_leases", self.row_work_leases),
            ("execution_control_leases", self.execution_control_leases),
            ("definition_image_slots", self.definition_image_slots),
            ("table_metadata_leases", self.table_metadata_leases),
            ("statistics_leases", self.statistics_leases),
            ("index_statistics_slots", self.index_statistics_slots),
            ("result_spool_leases", self.result_spool_leases),
            ("plan_build_leases", self.plan_build_leases),
            ("error_text_leases", self.error_text_leases),
        ] {
            if count == 0 || count > u32::MAX as usize {
                return Err(ConfigError::at(
                    0,
                    format!("{name} must be between 1 and {}", u32::MAX),
                ));
            }
        }
        let address_limit = (isize::MAX as usize) & !63;
        for (name, bytes) in [
            ("row_work_bytes", self.row_work_bytes),
            ("execution_control_bytes", self.execution_control_bytes),
            ("table_metadata_bytes", self.table_metadata_bytes),
            ("statistics_bytes", self.statistics_bytes),
            ("result_spool_bytes", self.result_spool_bytes),
            ("plan_build_bytes", self.plan_build_bytes),
            ("error_text_bytes", self.error_text_bytes),
        ] {
            if bytes == 0 || !bytes.is_multiple_of(64) {
                return Err(ConfigError::at(
                    0,
                    format!("{name} must be a positive multiple of 64 bytes"),
                ));
            }
            if bytes > address_limit {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the {address_limit}-byte aligned address limit"),
                ));
            }
        }
        crate::mem::value_index::ValueIndexPool::checked_budget_bytes(
            self.max_value_indexes,
            self.value_index_rows,
        )
        .map_err(|error| ConfigError::at(0, error.to_string()))?;
        if crate::storage::Storage::index_statistics_bytes(self.index_statistics_slots)
            .is_none_or(|bytes| bytes > isize::MAX as usize)
        {
            return Err(ConfigError::at(
                0,
                "index_statistics_slots exceeds the addressable startup layout".to_string(),
            ));
        }
        for (name, bytes) in [
            (
                "row_overlay_slots",
                crate::storage::RowOverlayPool::budget_bytes(self.row_overlay_slots),
            ),
            (
                "row_work_bytes/row_work_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.row_work_bytes,
                    self.row_work_leases,
                ),
            ),
            (
                "execution_control_bytes/execution_control_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.execution_control_bytes,
                    self.execution_control_leases,
                ),
            ),
            (
                "table_metadata_bytes/table_metadata_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.table_metadata_bytes,
                    self.table_metadata_leases,
                ),
            ),
            (
                "statistics_bytes/statistics_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.statistics_bytes,
                    self.statistics_leases,
                ),
            ),
            (
                "result_spool_bytes/result_spool_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.result_spool_bytes,
                    self.result_spool_leases,
                ),
            ),
            (
                "plan_build_bytes/plan_build_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.plan_build_bytes,
                    self.plan_build_leases,
                ),
            ),
            (
                "error_text_bytes/error_text_leases",
                crate::mem::lease_pool::LeasePool::budget_bytes(
                    self.error_text_bytes,
                    self.error_text_leases,
                ),
            ),
            (
                "definition_image_slots",
                crate::storage::Storage::table_definition_image_budget_bytes(self),
            ),
        ] {
            if bytes > isize::MAX as usize {
                return Err(ConfigError::at(
                    0,
                    format!("{name} exceeds the addressable startup layout"),
                ));
            }
        }
        Ok(())
    }

    /// RAM the server will reserve at startup, itemized. Disk budgets are
    /// reported separately by the caller. `server_bytes` and `tables_bytes`
    /// cover machinery sized by the caller (reactor buffers, table maps).
    pub fn memory_plan(&self, server_bytes: usize, tables_bytes: usize) -> MemoryPlan {
        let per_connection = [
            self.copy_line_bytes,
            self.conn_recv_buffer_bytes,
            // Send buffer plus the equally sized private output reserve.
            self.conn_send_buffer_bytes.saturating_mul(2),
            crate::pg::conn::HELD_NOTIFICATION_BYTES,
            crate::pg::conn::COPY_ERROR_CONTEXT_BYTES,
            crate::sql::eval::message_budget_bytes(),
            crate::sql::cursor::ResultStreams::budget_bytes(self),
            self.sql_arena_bytes,
            crate::sql::exec::CopyTransitionRows::budget_bytes(self),
            // One prepared-statement pool serves SQL and the protocol, and
            // owns the active request's type-input record.
            crate::sql::prep::SqlPreparedPool::budget_bytes(self),
            self.max_portals
                .saturating_mul(self.portal_bytes.saturating_add(self.portal_result_bytes)),
            self.max_tables
                .saturating_mul(core::mem::size_of::<crate::storage::SqlName>()),
            crate::sql::guc::SeqSession::extra_budget_bytes(self.max_sequences),
            crate::sql::cursor::CursorPool::budget_bytes(self),
            crate::sql::guc::GucState::extra_savepoint_budget_bytes(
                self.max_savepoints_per_transaction,
            ),
            crate::sql::txn::TxnState::budget_bytes_with_config(self),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add);
        MemoryPlan {
            memtable: self.memtable_bytes,
            tables: tables_bytes,
            block_cache: if self.object_store_on {
                crate::store::StackPlan::resolve(self.block_cache_bytes, self.disk_cache_bytes)
                    .ram_budget_bytes()
            } else {
                0
            },
            connections: per_connection.saturating_mul(self.max_connections as usize),
            server: server_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPlan {
    pub memtable: usize,
    pub tables: usize,
    pub block_cache: usize,
    pub connections: usize,
    pub server: usize,
}

impl MemoryPlan {
    pub fn total(&self) -> usize {
        [
            self.memtable,
            self.tables,
            self.block_cache,
            self.connections,
            self.server,
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl fmt::Display for MemoryPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "memory plan:")?;
        writeln!(f, "  memtable     {:>12}", FmtBytes(self.memtable))?;
        writeln!(f, "  tables       {:>12}", FmtBytes(self.tables))?;
        writeln!(f, "  block cache  {:>12}", FmtBytes(self.block_cache))?;
        writeln!(f, "  connections  {:>12}", FmtBytes(self.connections))?;
        writeln!(f, "  server       {:>12}", FmtBytes(self.server))?;
        write!(f, "  total        {:>12}", FmtBytes(self.total()))
    }
}

/// Renders byte counts with binary suffixes for the plan printout.
pub struct FmtBytes(pub usize);

impl fmt::Display for FmtBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.0;
        if value >= GIB && value.is_multiple_of(GIB) {
            write!(f, "{} GiB", value / GIB)
        } else if value >= MIB && value.is_multiple_of(MIB) {
            write!(f, "{} MiB", value / MIB)
        } else if value >= KIB && value.is_multiple_of(KIB) {
            write!(f, "{} KiB", value / KIB)
        } else {
            write!(f, "{value} B")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub line: usize,
    pub message: String,
}

impl ConfigError {
    fn at(line: usize, message: String) -> Self {
        Self { line, message }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "config line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ConfigError {}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const GIB: usize = 1024 * MIB;

/// Parses `4096`, `64KiB`, `16 MiB`, `2GiB`.
fn parse_size(value: &str) -> Result<usize, String> {
    let value = value.trim();
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, suffix) = value.split_at(split);
    let number: usize = digits
        .parse()
        .map_err(|_| format!("invalid size '{value}'"))?;
    let unit = match suffix.trim() {
        "" => 1,
        "KiB" => KIB,
        "MiB" => MIB,
        "GiB" => GIB,
        other => return Err(format!("unknown size suffix '{other}' (use KiB, MiB, GiB)")),
    };
    number
        .checked_mul(unit)
        .ok_or_else(|| format!("size '{value}' overflows"))
}

/// Most SQL CPU workers a server starts: `/metrics` reports each one.
pub const MAX_SQL_WORKERS: usize = 64;
/// Longest configuration file path a reload reopens.
pub(crate) const CONFIG_PATH_BYTES: usize = 1024;
/// Longest configuration line a reload inspects for the worker settings.
const RELOAD_LINE_BYTES: usize = 4096;

/// What a configuration reload found for the SQL worker settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerReload {
    pub(crate) sql_workers: usize,
    /// The file names a `max_sql_workers` other than the running one, which
    /// only a restart applies.
    pub(crate) max_sql_workers_changed: bool,
}

/// Why a reload left `sql_workers` unchanged.
#[derive(Debug)]
pub(crate) struct ReloadError(pub(crate) crate::util::StackStr<256>);

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_str())
    }
}

macro_rules! reload_error {
    ($($arg:tt)*) => {{
        let mut message = crate::util::StackStr::<256>::new();
        let _ = fmt::Write::write_fmt(&mut message, format_args!($($arg)*));
        ReloadError(message)
    }};
}

/// Rereads `sql_workers` (and checks `max_sql_workers`) from the
/// configuration file at `path` with fixed buffers, for a reload after
/// startup. Lines follow [`Config::parse`]: `key = value`, `#` comments.
/// Other settings are not reread; they apply at the next start.
pub(crate) fn reread_worker_settings(
    path: &str,
    running_max_sql_workers: usize,
) -> Result<WorkerReload, ReloadError> {
    let mut c_path = [0u8; CONFIG_PATH_BYTES + 1];
    if path.len() > CONFIG_PATH_BYTES || path.bytes().any(|byte| byte == 0) {
        return Err(reload_error!(
            "configuration path is not a path of at most {CONFIG_PATH_BYTES} bytes"
        ));
    }
    c_path[..path.len()].copy_from_slice(path.as_bytes());
    // libc directly: the standard library copies a long path to the heap.
    let fd = unsafe { libc::open(c_path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(reload_error!(
            "cannot open configuration file: {}",
            crate::util::IoErrorText(&std::io::Error::last_os_error())
        ));
    }
    struct Close(i32);
    impl Drop for Close {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _close = Close(fd);
    let mut scan = WorkerSettingScan::default();
    let mut chunk = [0u8; 4096];
    loop {
        let read = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if read < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(reload_error!(
                "cannot read configuration file: {}",
                crate::util::IoErrorText(&error)
            ));
        }
        if read == 0 {
            break;
        }
        for &byte in &chunk[..read as usize] {
            scan.byte(byte)?;
        }
    }
    scan.finish(running_max_sql_workers)
}

struct WorkerSettingScan {
    line: [u8; RELOAD_LINE_BYTES],
    len: usize,
    overflow: bool,
    line_no: usize,
    sql_workers: Option<u32>,
    max_sql_workers: Option<u32>,
}

impl Default for WorkerSettingScan {
    fn default() -> Self {
        Self {
            line: [0; RELOAD_LINE_BYTES],
            len: 0,
            overflow: false,
            line_no: 1,
            sql_workers: None,
            max_sql_workers: None,
        }
    }
}

impl WorkerSettingScan {
    fn byte(&mut self, byte: u8) -> Result<(), ReloadError> {
        if byte != b'\n' {
            if self.len == self.line.len() {
                self.overflow = true;
            } else {
                self.line[self.len] = byte;
                self.len += 1;
            }
            return Ok(());
        }
        self.end_line()?;
        self.line_no += 1;
        Ok(())
    }

    fn end_line(&mut self) -> Result<(), ReloadError> {
        let line_no = self.line_no;
        let len = core::mem::take(&mut self.len);
        let overflow = core::mem::take(&mut self.overflow);
        let bytes = &self.line[..len];
        let text = match core::str::from_utf8(bytes) {
            Ok(text) => text,
            // A cut long line may end inside a character; its key is whole.
            Err(error) if overflow => {
                core::str::from_utf8(&bytes[..error.valid_up_to()]).expect("valid prefix")
            }
            Err(_) => return Err(reload_error!("config line {line_no}: not UTF-8")),
        };
        if overflow {
            // A line longer than the buffer may only set another setting.
            let prefix = text.split('#').next().unwrap_or("");
            return match prefix.split_once('=') {
                Some((key, _)) if !matches!(key.trim(), "sql_workers" | "max_sql_workers") => {
                    Ok(())
                }
                _ if prefix.len() < text.len() && prefix.trim().is_empty() => Ok(()),
                _ => Err(reload_error!(
                    "config line {line_no}: longer than {RELOAD_LINE_BYTES} bytes"
                )),
            };
        }
        let line = text.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            return Ok(());
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(reload_error!("config line {line_no}: expected key = value"));
        };
        let key = key.trim();
        let target = match key {
            "sql_workers" => &mut self.sql_workers,
            "max_sql_workers" => &mut self.max_sql_workers,
            _ => return Ok(()),
        };
        if target.is_some() {
            return Err(reload_error!(
                "config line {line_no}: duplicate setting '{key}'"
            ));
        }
        let value = value.trim();
        *target = Some(
            value
                .parse()
                .map_err(|_| reload_error!("config line {line_no}: invalid count '{value}'"))?,
        );
        Ok(())
    }

    fn finish(mut self, running_max_sql_workers: usize) -> Result<WorkerReload, ReloadError> {
        if self.len != 0 || self.overflow {
            self.end_line()?;
        }
        let max_sql_workers_changed =
            self.max_sql_workers.map_or(1, |max| max as usize) != running_max_sql_workers;
        let sql_workers = match (self.sql_workers, self.max_sql_workers) {
            (Some(value), _) => value as usize,
            (None, Some(_)) => {
                return Err(reload_error!(
                    "sql_workers must be set explicitly when max_sql_workers is set"
                ));
            }
            (None, None) => 1,
        };
        if sql_workers == 0 || sql_workers > running_max_sql_workers {
            return Err(reload_error!(
                "sql_workers = {sql_workers} is outside 1 to max_sql_workers ({running_max_sql_workers})"
            ));
        }
        Ok(WorkerReload {
            sql_workers,
            max_sql_workers_changed,
        })
    }
}

fn parse_count(value: &str) -> Result<u32, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("invalid count '{value}'"))
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    #[test]
    fn shared_runtime_validation_rejects_unaddressable_direct_settings() {
        let base = Config::default_dev();
        for name in [
            "row_overlay_slots",
            "row_work_leases",
            "execution_control_leases",
            "definition_image_slots",
            "table_metadata_leases",
            "statistics_leases",
            "index_statistics_slots",
            "result_spool_leases",
            "plan_build_leases",
            "error_text_leases",
        ] {
            for value in [0, usize::MAX] {
                let mut config = base.clone();
                match name {
                    "row_overlay_slots" => config.row_overlay_slots = value,
                    "row_work_leases" => config.row_work_leases = value,
                    "execution_control_leases" => config.execution_control_leases = value,
                    "definition_image_slots" => config.definition_image_slots = value,
                    "table_metadata_leases" => config.table_metadata_leases = value,
                    "statistics_leases" => config.statistics_leases = value,
                    "index_statistics_slots" => config.index_statistics_slots = value,
                    "result_spool_leases" => config.result_spool_leases = value,
                    "plan_build_leases" => config.plan_build_leases = value,
                    "error_text_leases" => config.error_text_leases = value,
                    _ => unreachable!(),
                }
                assert!(
                    config
                        .validate_runtime_resources()
                        .unwrap_err()
                        .message
                        .contains(name)
                );
            }
        }
        for name in [
            "row_work_bytes",
            "execution_control_bytes",
            "table_metadata_bytes",
            "statistics_bytes",
        ] {
            for bytes in [0, 65, usize::MAX & !63] {
                let mut config = base.clone();
                match name {
                    "row_work_bytes" => config.row_work_bytes = bytes,
                    "execution_control_bytes" => config.execution_control_bytes = bytes,
                    "table_metadata_bytes" => config.table_metadata_bytes = bytes,
                    "statistics_bytes" => config.statistics_bytes = bytes,
                    _ => unreachable!(),
                }
                assert!(
                    config
                        .validate_runtime_resources()
                        .unwrap_err()
                        .message
                        .contains(name)
                );
            }
        }
        let text = format!(
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 1\nrow_work_bytes = {}\nrow_work_leases = 1\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 1\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
            usize::MAX & !63
        );
        assert!(
            Config::parse(&text)
                .unwrap_err()
                .message
                .contains("aligned address limit")
        );
        let mut config = base;
        config.conn_recv_buffer_bytes = usize::MAX;
        config.prepared_bytes = usize::MAX;
        config.max_prepared = usize::MAX;
        config.portal_bytes = usize::MAX;
        config.portal_result_bytes = usize::MAX;
        assert_eq!(
            config.memory_plan(usize::MAX, usize::MAX).total(),
            usize::MAX
        );
    }

    #[test]
    fn shared_runtime_capacities_are_explicit_and_independent_of_table_count() {
        let mode =
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\n";
        let capacities = "row_overlay_slots = 73\nrow_work_bytes = 3MiB\nrow_work_leases = 19\nexecution_control_bytes = 3KiB\nexecution_control_leases = 17\ndefinition_image_slots = 23\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 3MiB\nstatistics_leases = 29\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 97\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n";
        for tables in [1, 8, 32, 128] {
            let config =
                Config::parse(&format!("{mode}{capacities}max_tables = {tables}\n")).unwrap();
            assert_eq!(config.max_tables, tables);
            assert_eq!(config.row_overlay_slots, 73);
            assert_eq!(config.row_work_bytes, 3 * MIB);
            assert_eq!(config.row_work_leases, 19);
            assert_eq!(config.execution_control_bytes, 3 * KIB);
            assert_eq!(config.execution_control_leases, 17);
            assert_eq!(config.definition_image_slots, 23);
            assert_eq!(config.table_metadata_bytes, 64 * MIB);
            assert_eq!(config.table_metadata_leases, 8192);
            assert_eq!(config.statistics_bytes, 3 * MIB);
            assert_eq!(config.statistics_leases, 29);
            assert_eq!(config.index_statistics_slots, 97);
            assert_eq!(config.result_spool_bytes, 16 * MIB);
            assert_eq!(config.result_spool_leases, 64);
        }
        assert!(
            Config::parse(&format!(
                "{mode}{}",
                capacities.replace("row_work_bytes = 3MiB", "row_work_bytes = 65")
            ))
            .unwrap_err()
            .message
            .contains("multiple of 64")
        );
        assert!(
            Config::parse(&format!("{mode}{capacities}table_rows = 8\n"))
                .unwrap_err()
                .message
                .contains("unknown key 'table_rows'")
        );
        for (name, value) in [
            ("row_overlay_slots", "73"),
            ("row_work_bytes", "3MiB"),
            ("row_work_leases", "19"),
            ("execution_control_bytes", "3KiB"),
            ("execution_control_leases", "17"),
            ("definition_image_slots", "23"),
            ("table_metadata_bytes", "64MiB"),
            ("table_metadata_leases", "8192"),
            ("statistics_bytes", "3MiB"),
            ("statistics_leases", "29"),
            ("index_statistics_slots", "97"),
            ("result_spool_bytes", "16MiB"),
            ("result_spool_leases", "64"),
        ] {
            let missing = capacities.replace(&format!("{name} = {value}\n"), "");
            assert!(
                Config::parse(&format!("{mode}{missing}"))
                    .unwrap_err()
                    .message
                    .contains(name)
            );
            let zero = capacities.replace(&format!("{name} = {value}\n"), &format!("{name} = 0\n"));
            assert!(
                Config::parse(&format!("{mode}{zero}"))
                    .unwrap_err()
                    .message
                    .contains(name)
            );
            assert!(
                Config::parse(&format!("{mode}{capacities}{name} = 2\n"))
                    .unwrap_err()
                    .message
                    .contains("duplicate setting")
            );
        }
        let without_spill = capacities.replace(
            "trigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
            "",
        );
        assert!(
            Config::parse(&format!("{mode}{without_spill}"))
                .unwrap_err()
                .message
                .contains("trigger_event_spill_bytes must be set explicitly")
        );
        let spill = Config::parse(&format!(
            "{mode}{without_spill}trigger_event_spill_bytes = 64KiB\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
        ))
        .unwrap();
        assert_eq!(spill.trigger_event_spill_bytes, 64 * KIB);
        assert!(
            Config::parse(&format!(
                "{mode}{without_spill}trigger_event_spill_bytes = 1KiB\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap_err()
            .message
            .contains("trigger_event_spill_bytes must be 0 or at least")
        );
    }

    #[test]
    fn transaction_mode_requires_an_explicit_supported_selection() {
        for text in [
            "",
            "# comment\n",
            "transaction_mode = automatic\n",
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\ntransaction_mode = locking\ncatalog_history_bytes = 0\nrow_history_slots = 0\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        ] {
            assert!(Config::parse(text).is_err());
        }
        assert_eq!(
            Config::parse("transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .transaction_mode,
            TransactionMode::Mvcc
        );
        assert_eq!(
            Config::parse(
                "transaction_mode = locking\ncatalog_history_bytes = 0\nrow_history_slots = 0\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .unwrap()
            .transaction_mode,
            TransactionMode::Locking
        );
    }

    #[test]
    fn catalog_history_capacity_requires_an_explicit_mode_consistent_setting() {
        for text in [
            "transaction_mode = mvcc\n",
            "transaction_mode = locking\n",
            "transaction_mode = mvcc\ncatalog_history_bytes = 0\nrow_history_slots = 0\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
            "transaction_mode = locking\ncatalog_history_bytes = 1KiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
            "transaction_mode = mvcc\ncatalog_history_bytes = 1KiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\ncatalog_history_bytes = 2KiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        ] {
            let error = Config::parse(text).unwrap_err();
            assert!(error.message.contains("catalog_history_bytes"));
        }
        assert_eq!(
            Config::parse(
                "transaction_mode = mvcc\ncatalog_history_bytes = 4KiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .unwrap()
            .catalog_history_bytes,
            4096
        );
        assert_eq!(
            Config::parse(
                "transaction_mode = locking\ncatalog_history_bytes = 0\nrow_history_slots = 0\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .unwrap()
            .catalog_history_bytes,
            0
        );
    }

    #[test]
    fn row_history_capacity_requires_an_explicit_mode_consistent_setting() {
        for text in [
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\n",
            "transaction_mode = locking\ncatalog_history_bytes = 0\n",
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 0\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
            "transaction_mode = locking\ncatalog_history_bytes = 0\nrow_history_slots = 1\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 1\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\nrow_history_slots = 2\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        ] {
            assert!(
                Config::parse(text)
                    .unwrap_err()
                    .message
                    .contains("row_history_slots")
            );
        }
        let config = Config::parse(
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 7\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(config.row_history_slots, 7);
        let mut larger = config.clone();
        larger.max_tables += 1;
        assert_eq!(crate::storage::committed_row_version_capacity(&larger), 7);
    }

    #[test]
    fn explicit_mode_keeps_other_development_settings() {
        assert_eq!(
            Config::parse("\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 1GiB\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").unwrap(),
            Config::default_dev()
        );
        assert_eq!(
            Config::parse(
                "# just a comment\n\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 1GiB\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .unwrap(),
            Config::default_dev()
        );
    }

    #[test]
    fn transaction_capacities_are_validated_and_exactly_budgeted() {
        let config = Config::parse(concat!(
            "max_catalog_versions_per_object = 33\n\
             max_row_versions_per_row = 34\n\
             max_spill_generations_per_table = 35\n\
             max_savepoints_per_transaction = 257\n\
             max_deferred_constraints_per_transaction = 1024\n\
             deferred_trigger_bytes = 1MiB\n\
             max_analyze_per_transaction = 260\n",
            "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
        ))
        .unwrap();
        assert_eq!(config.max_catalog_versions_per_object, 33);
        assert_eq!(config.max_row_versions_per_row, 34);
        assert_eq!(config.max_spill_generations_per_table, 35);
        assert_eq!(config.max_savepoints_per_transaction, 257);
        assert_eq!(config.max_deferred_constraints_per_transaction, 1024);
        assert_eq!(config.deferred_trigger_bytes, MIB);
        assert_eq!(config.max_analyze_per_transaction, 260);
        let bytes = crate::sql::txn::TxnState::budget_bytes_with_config(&config);
        let mut budget = crate::mem::budget::Budget::new(bytes);
        let transaction = crate::sql::txn::TxnState::new_with_config(&mut budget, &config).unwrap();
        assert_eq!(budget.remaining(), 0);
        assert_eq!(transaction.constraint_capacity(), 1024);
        assert_eq!(transaction.truncate_table_capacity(), config.max_tables + 1);
        for key in [
            "max_catalog_versions_per_object",
            "max_row_versions_per_row",
            "max_savepoints_per_transaction",
            "max_deferred_constraints_per_transaction",
            "deferred_trigger_bytes",
            "max_analyze_per_transaction",
        ] {
            assert!(
                Config::parse(&format!(
                    "{key} = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
                ))
                .is_err()
            );
            assert!(
                Config::parse(&format!(
                    "{key} = 4294967296\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
                ))
                .is_err()
            );
            assert!(
                Config::parse(&format!(
                    "{key} = 1\n{key} = 2\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
                ))
                .is_err()
            );
        }
        for value in ["0", "1", "4294967296"] {
            assert!(
                Config::parse(&format!(
                    "max_spill_generations_per_table = {value}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
                ))
                .is_err()
            );
        }
        assert!(
            Config::parse("max_spill_generations_per_table = 2\nmax_spill_generations_per_table = 3\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
            .is_err()
        );
        let guc_bytes = crate::sql::guc::GucState::extra_savepoint_budget_bytes(257)
            + crate::sql::guc::SeqSession::extra_budget_bytes(config.max_sequences);
        let mut budget = crate::mem::budget::Budget::new(guc_bytes);
        crate::sql::guc::GucState::new_with_capacities(
            &mut budget,
            config.max_sequences,
            257,
            config.transaction_mode,
        )
        .unwrap();
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn differential_harnesses_share_transaction_capacities() {
        let config = Config::parse(include_str!(
            "../tests/external/differential-capacities.conf"
        ))
        .unwrap();
        assert!(config.max_savepoints_per_transaction >= 20);
        assert!(config.max_deferred_constraints_per_transaction >= 600);
        assert!(config.deferred_trigger_bytes >= 300 * 2048);
        for harness in [
            include_str!("../tests/external/differential.sh"),
            include_str!("../tests/external/ci_diff.sh"),
        ] {
            assert!(harness.contains("DIFFERENTIAL_TRANSACTION_CONFIG=$(< \"$EXT/differential-capacities.conf\") || exit 1"));
            assert!(harness.contains("\n${DIFFERENTIAL_TRANSACTION_CONFIG}\n"));
            for key in [
                "max_savepoints_per_transaction",
                "max_deferred_constraints_per_transaction",
                "deferred_trigger_bytes",
            ] {
                assert!(
                    !harness.contains(&format!("\n{key} = ")),
                    "the shared corpus must have one capacity definition"
                );
            }
        }
    }

    #[test]
    fn parses_keys_sizes_and_comments() {
        let text = "\
# development overrides
listen_addr = 0.0.0.0:5432
max_connections = 128
query_workspace_slots = 7
max_ddl_per_transaction = 192
max_catalog_versions_per_object = 24
max_row_versions_per_row = 25
max_spill_generations_per_table = 26
max_prepared_transactions = 11
max_locks_per_transaction = 96
max_replication_slots = 12
max_subscriptions = 7
max_rules = 19
max_stored_query_dependencies_per_object = 73
max_databases = 48
max_schemas = 200
max_sequences = 300
max_domains = 301
max_enums = 302
max_enum_labels_per_type = 640
max_composites = 303
max_roles = 400
max_role_memberships = 900
max_role_settings = 700
max_acl_entries = 800
max_column_acl_entries = 1200
max_default_acl_entries = 500
max_parameter_acl_entries = 300
max_builtin_routine_entries = 301
max_extended_statistics = 333
max_brin_unsummarized_ranges_per_index = 200
memtable_bytes = 16MiB   # small for tests
temporary_spill_bytes = 32MiB
checkpoint_manifest_bytes = 2MiB
checkpoint_commit_batches = 7000
max_backups = 23
checkpoint_live_blocks = 8000
checkpoint_garbage_batch_objects = 3
checkpoint_delete_objects_per_beat = 2
checkpoint_merge_entries = 9000
checkpoint_write_entries = 9001
sql_arena_bytes = 4096
";
        let c = Config::parse(&format!(
            "{text}\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
        ))
        .unwrap();
        assert_eq!(c.listen_addr, "0.0.0.0:5432");
        assert_eq!(c.max_connections, 128);
        assert_eq!(c.query_workspace_slots, 7);
        assert_eq!(c.max_ddl_per_transaction, 192);
        assert_eq!(c.max_catalog_versions_per_object, 24);
        assert_eq!(c.max_row_versions_per_row, 25);
        assert_eq!(c.max_spill_generations_per_table, 26);
        assert_eq!(c.max_prepared_transactions, 11);
        assert_eq!(c.max_locks_per_transaction, 96);
        assert_eq!(c.max_replication_slots, 12);
        assert_eq!(c.max_subscriptions, 7);
        assert_eq!(c.max_rules, 19);
        assert_eq!(c.max_stored_query_dependencies_per_object, 73);
        assert_eq!(c.max_databases, 48);
        assert_eq!(c.max_schemas, 200);
        assert_eq!(c.max_sequences, 300);
        assert_eq!(c.max_domains, 301);
        assert_eq!(c.max_enums, 302);
        assert_eq!(c.max_enum_labels_per_type, 640);
        assert_eq!(c.max_composites, 303);
        assert_eq!(c.max_roles, 400);
        assert_eq!(c.max_role_memberships, 900);
        assert_eq!(c.max_role_settings, 700);
        assert_eq!(c.max_acl_entries, 800);
        assert_eq!(c.max_column_acl_entries, 1200);
        assert_eq!(c.max_default_acl_entries, 500);
        assert_eq!(c.max_parameter_acl_entries, 300);
        assert_eq!(c.max_builtin_routine_entries, 301);
        assert_eq!(c.max_extended_statistics, 333);
        assert_eq!(c.max_brin_unsummarized_ranges_per_index, 200);
        assert_eq!(c.memtable_bytes, 16 * MIB);
        assert_eq!(c.temporary_spill_bytes, 32 * MIB);
        assert_eq!(c.checkpoint_manifest_bytes, 2 * MIB);
        assert_eq!(c.checkpoint_commit_batches, 7000);
        assert_eq!(c.max_backups, 23);
        assert_eq!(c.checkpoint_live_blocks, 8000);
        assert_eq!(c.checkpoint_garbage_batch_objects, 3);
        assert_eq!(c.checkpoint_delete_objects_per_beat, 2);
        assert_eq!(c.checkpoint_merge_entries, 9000);
        assert_eq!(c.checkpoint_write_entries, 9001);
        assert_eq!(c.sql_arena_bytes, 4096);
        // Untouched keys keep defaults.
        assert_eq!(c.block_cache_bytes, Config::default_dev().block_cache_bytes);
    }

    #[test]
    fn temporary_spill_must_hold_at_least_one_block() {
        let error =
            Config::parse("temporary_spill_bytes = 1KiB\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").unwrap_err();
        assert!(error.to_string().contains("must be at least 262144 bytes"));
        assert_eq!(
            Config::parse("temporary_spill_bytes = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .temporary_spill_bytes,
            0
        );
    }

    #[test]
    fn checkpoint_manifest_capacity_must_be_nonzero() {
        let error = Config::parse("checkpoint_manifest_bytes = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
            .unwrap_err();
        assert_eq!(error.line, 0);
        assert_eq!(
            error.message,
            "checkpoint_manifest_bytes must be greater than zero"
        );
    }

    #[test]
    fn operational_listener_and_log_format_are_strict() {
        let config = Config::parse(concat!("operations_listen_addr = 127.0.0.1:9187\noperations_max_connections = 7\nlog_format = json\n", "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"))
        .unwrap();
        assert_eq!(config.operations_listen_addr, "127.0.0.1:9187");
        assert_eq!(config.operations_max_connections, 7);
        assert_eq!(config.log_format, LogFormat::Json);

        assert!(
            Config::parse(
                "log_format = yaml\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse("operations_listen_addr = 127.0.0.1:9187\noperations_max_connections = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
            .is_err()
        );
    }

    #[test]
    fn query_workspace_slots_are_bounded_by_connection_capacity() {
        assert_eq!(
            Config::parse("query_workspace_slots = 4\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .query_workspace_slots,
            4
        );
        for text in [
            "query_workspace_slots = 0\n",
            "max_connections = 2\nquery_workspace_slots = 3\n",
        ] {
            let error = Config::parse(&format!(
                "{text}\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap_err();
            assert_eq!(
                error.message,
                "query_workspace_slots must be between 1 and max_connections"
            );
        }
    }

    const REQUIRED_CAPACITIES: &str = "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n";

    #[test]
    fn sql_workers_are_explicit_and_bounded_by_workspaces() {
        let defaults = Config::parse(REQUIRED_CAPACITIES).unwrap();
        assert_eq!((defaults.max_sql_workers, defaults.sql_workers), (1, 1));
        let config = Config::parse(&format!(
            "query_workspace_slots = 8\nmax_sql_workers = 8\nsql_workers = 3\n{REQUIRED_CAPACITIES}"
        ))
        .unwrap();
        assert_eq!((config.max_sql_workers, config.sql_workers), (8, 3));
        for (text, message) in [
            (
                "query_workspace_slots = 8\nmax_sql_workers = 8\n",
                "sql_workers must be set explicitly when max_sql_workers is set",
            ),
            (
                "query_workspace_slots = 2\nmax_sql_workers = 3\nsql_workers = 1\n",
                "max_sql_workers must be between 1 and query_workspace_slots, at most 64",
            ),
            (
                "max_connections = 128\nquery_workspace_slots = 65\nmax_sql_workers = 65\nsql_workers = 1\n",
                "max_sql_workers must be between 1 and query_workspace_slots, at most 64",
            ),
            (
                "query_workspace_slots = 4\nmax_sql_workers = 0\nsql_workers = 1\n",
                "max_sql_workers must be between 1 and query_workspace_slots, at most 64",
            ),
            (
                "query_workspace_slots = 4\nmax_sql_workers = 4\nsql_workers = 5\n",
                "sql_workers must be between 1 and max_sql_workers",
            ),
            (
                "query_workspace_slots = 4\nmax_sql_workers = 4\nsql_workers = 0\n",
                "sql_workers must be between 1 and max_sql_workers",
            ),
            (
                "sql_workers = 2\n",
                "sql_workers must be between 1 and max_sql_workers",
            ),
        ] {
            let error = Config::parse(&format!("{text}{REQUIRED_CAPACITIES}")).unwrap_err();
            assert_eq!(error.message, message, "{text}");
        }
    }

    #[test]
    fn reload_rereads_sql_workers_with_fixed_buffers() {
        let path = std::env::temp_dir().join(format!(
            "pos3ql-reload-sql-workers-{}.conf",
            std::process::id()
        ));
        let path_text = path.to_str().unwrap().to_owned();
        let reread = |text: &str, max: usize| {
            std::fs::write(&path, text).unwrap();
            crate::mem::guard::forbid_alloc(|| reread_worker_settings(&path_text, max))
        };
        let long_value = "x".repeat(RELOAD_LINE_BYTES + 10);
        assert_eq!(
            reread(
                &format!(
                    "# comment\nmax_sql_workers = 8 # started\npassword = {long_value}\nsql_workers=5"
                ),
                8
            )
            .unwrap(),
            WorkerReload {
                sql_workers: 5,
                max_sql_workers_changed: false,
            }
        );
        assert_eq!(
            reread("max_sql_workers = 16\nsql_workers = 2\n", 8).unwrap(),
            WorkerReload {
                sql_workers: 2,
                max_sql_workers_changed: true,
            }
        );
        assert_eq!(
            reread("listen_addr = 127.0.0.1:5433\n", 1).unwrap(),
            WorkerReload {
                sql_workers: 1,
                max_sql_workers_changed: false,
            }
        );
        for (text, message) in [
            (
                "max_sql_workers = 8\nsql_workers = 9\n",
                "sql_workers = 9 is outside 1 to max_sql_workers (8)",
            ),
            (
                "max_sql_workers = 8\nsql_workers = 0\n",
                "sql_workers = 0 is outside 1 to max_sql_workers (8)",
            ),
            (
                "max_sql_workers = 8\n",
                "sql_workers must be set explicitly when max_sql_workers is set",
            ),
            (
                "sql_workers = 2\nsql_workers = 3\n",
                "config line 2: duplicate setting 'sql_workers'",
            ),
            (
                "sql_workers = many\n",
                "config line 1: invalid count 'many'",
            ),
            ("max_sql_workers 8\n", "config line 1: expected key = value"),
        ] {
            let error = reread(text, 8).unwrap_err();
            assert_eq!(error.0.as_str(), message, "{text}");
        }
        let long_key = format!("sql_workers = {}\n", "1".repeat(RELOAD_LINE_BYTES));
        assert_eq!(
            reread(&long_key, 8).unwrap_err().0.as_str(),
            "config line 1: longer than 4096 bytes"
        );
        std::fs::remove_file(&path).unwrap();
        assert!(
            reread_worker_settings(&path_text, 8)
                .unwrap_err()
                .0
                .as_str()
                .starts_with("cannot open configuration file")
        );
    }

    #[test]
    fn credential_file_excludes_inline_object_store_secrets() {
        let file = Config::parse(concat!("object_store = on\nobject_store_bucket = bucket\nobject_store_region = region\nobject_store_credentials_file = /run/credentials/pos3ql\n", "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"))
        .unwrap();
        assert_eq!(
            file.object_store_credentials_file,
            "/run/credentials/pos3ql"
        );
        let mixed = Config::parse(concat!("object_store = on\nobject_store_bucket = bucket\nobject_store_region = region\nobject_store_credentials_file = /run/credentials/pos3ql\nobject_store_access_key = access\n", "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"))
        .unwrap_err();
        assert!(mixed.message.contains("cannot be combined"));
    }

    #[test]
    fn checkpoint_maintenance_capacities_must_be_nonzero() {
        for name in [
            "checkpoint_commit_batches",
            "max_backups",
            "checkpoint_live_blocks",
            "checkpoint_garbage_batch_objects",
            "checkpoint_delete_objects_per_beat",
            "checkpoint_merge_entries",
            "checkpoint_write_entries",
        ] {
            let error = Config::parse(&format!(
                "{name} = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap_err();
            assert_eq!(error.line, 0);
            assert_eq!(error.message, format!("{name} must be greater than zero"));
        }
        let error = Config::parse(concat!(
            "checkpoint_garbage_batch_objects = 2\ncheckpoint_delete_objects_per_beat = 3\n",
            "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
        ))
        .unwrap_err();
        assert_eq!(
            error.message,
            "checkpoint_delete_objects_per_beat must not exceed checkpoint_garbage_batch_objects"
        );
    }

    #[test]
    fn write_step_levels_are_bounded() {
        const REQUIRED: &str = "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n";
        assert_eq!(Config::parse(REQUIRED).unwrap().write_step_levels, 4);
        assert_eq!(
            Config::parse(&format!("write_step_levels = 8\n{REQUIRED}"))
                .unwrap()
                .write_step_levels,
            8
        );
        for levels in [0, Config::MAX_WRITE_STEP_LEVELS + 1] {
            let error =
                Config::parse(&format!("write_step_levels = {levels}\n{REQUIRED}")).unwrap_err();
            assert_eq!(error.message, "write_step_levels must be 1..64");
        }
    }

    #[test]
    fn advisory_lock_capacity_must_be_nonzero() {
        let error = Config::parse("max_locks_per_transaction = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
            .unwrap_err();
        assert_eq!(error.line, 0);
        assert_eq!(
            error.message,
            "max_locks_per_transaction must be greater than zero"
        );
    }

    #[test]
    fn unknown_key_is_an_error_with_line_number() {
        let err = Config::parse("listen_addr = x\nmax_conections = 4\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
            .unwrap_err();
        assert_eq!(err.line, 2);
        assert!(
            err.message.contains("unknown key 'max_conections'"),
            "{err}"
        );
    }

    #[test]
    fn inactive_cluster_settings_are_rejected_instead_of_ignored() {
        for setting in ["replica_id = 1", "cluster = one:7000,two:7000"] {
            let error = Config::parse(&format!(
                "{setting}\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap_err();
            assert!(error.message.contains("unknown key"), "{error}");
        }
    }

    #[test]
    fn duplicate_key_is_an_error() {
        let err = Config::parse(
            "memtable_bytes = 1MiB\nmemtable_bytes = 2MiB\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap_err();
        assert_eq!(err.line, 2);
        assert!(err.message.contains("duplicate"), "{err}");
    }

    #[test]
    fn object_store_requires_direct_s3_profile_and_commit_durability() {
        let direct = "object_store = on\n\
                      object_store_bucket = durable-data\n\
                      object_store_region = local\n\
                      object_store_access_key = access\n\
                      object_store_secret_key = secret\n";
        let c = Config::parse(&format!(
            "{direct}\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
        ))
        .unwrap();
        assert!(
            c.wal_upload && c.wal_upload_sync,
            "the plan-of-record default"
        );
        assert!(
            Config::parse(
                "object_store = on\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(&format!(
                "{direct}wal_upload = off\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .is_err()
        );
        assert!(
            Config::parse(&format!(
                "{direct}wal_upload_sync = off\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .is_err()
        );
        // Without object storage nothing is implied.
        let c = Config::parse(
            "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert!(!c.object_store_on && !c.wal_upload && !c.wal_upload_sync);
        // The simulator mode is object storage too.
        let c = Config::parse(
            "object_store = sim\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert!(c.object_store_sim && c.wal_upload && c.wal_upload_sync);
    }

    #[test]
    fn parallel_physical_upload_slots_are_explicit_and_nonzero() {
        let config = Config::parse(
            "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\nobject_store = sim\nobject_store_block_put_slots = 3\n",
        )
        .unwrap();
        assert_eq!(config.object_store_block_put_slots, 3);
        let error = Config::parse(
            "transaction_mode = locking\ncatalog_history_bytes = 0\nrow_history_slots = 0\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\nobject_store = sim\nobject_store_block_put_slots = 0\n",
        )
        .unwrap_err();
        assert!(
            error
                .message
                .contains("object_store_block_put_slots must be at least 1")
        );
    }

    #[test]
    fn statement_restart_waits_default_and_parse() {
        let c = Config::parse(
            "object_store = sim\nstatement_restart_waits = 3\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(c.statement_restart_waits, 3);
        let c = Config::parse(
            "object_store = sim\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(c.statement_restart_waits, 64);
    }

    #[test]
    fn object_store_get_slots_are_fixed_and_nonzero() {
        let c = Config::parse(
            "object_store = sim\nobject_store_get_slots = 7\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(c.object_store_get_slots, 7);
        let err = Config::parse(
            "object_store = sim\nobject_store_get_slots = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap_err();
        assert!(err.message.contains("at least 1"), "{err}");
    }

    #[test]
    fn object_store_hedge_deadline_is_configured() {
        let c = Config::parse(
            "object_store = sim\nobject_store_hedge_after_ms = 175\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(c.object_store_hedge_after_ms, 175);
        assert_eq!(
            Config::parse("\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .object_store_hedge_after_ms,
            0
        );
    }

    #[test]
    fn s3_addressing_is_a_closed_protocol_state() {
        assert_eq!(
            Config::parse("object_store_addressing = virtual_hosted\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .object_store_addressing,
            ObjectStoreAddressing::VirtualHosted
        );
        let error =
            Config::parse("object_store_addressing = automatic\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap_err();
        assert!(error.message.contains("path or virtual_hosted"), "{error}");
    }

    #[test]
    fn malformed_values_are_errors() {
        assert!(
            Config::parse(
                "memtable_bytes = 16MB\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err(),
            "MB is not MiB"
        );
        assert!(
            Config::parse(
                "memtable_bytes = lots\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_connections = -1\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(Config::parse("max_ddl_per_transaction = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert_eq!(
            Config::parse("max_ddl_per_transaction = 257\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .max_ddl_per_transaction,
            257
        );
        assert!(
            Config::parse(
                "max_rules = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_stored_query_dependencies_per_object = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_stored_query_dependencies_per_object = 256\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_tables = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_databases = 2\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_schemas = 2\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_sequences = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_domains = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_enums = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse("max_enum_labels_per_type = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err()
        );
        assert!(
            Config::parse(
                "max_composites = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_roles = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(Config::parse("max_role_memberships = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert!(
            Config::parse(
                "max_role_settings = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_acl_entries = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_acl_entries = 2\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(Config::parse("max_column_acl_entries = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert!(Config::parse("max_default_acl_entries = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert!(
            Config::parse("max_parameter_acl_entries = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err()
        );
        assert!(
            Config::parse("max_builtin_routine_entries = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err()
        );
        assert!(
            Config::parse(
                "max_indexes = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(Config::parse("max_extended_statistics = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert!(
            Config::parse(
                "max_brin_unsummarized_ranges_per_index = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(Config::parse("max_foreign_sessions = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert!(
            Config::parse(
                "max_brin_unsummarized_ranges_per_index = 256\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        for name in [
            "max_views",
            "max_materialized_views",
            "max_routines",
            "max_casts",
            "max_operators",
            "max_operator_families",
            "max_operator_classes",
            "max_triggers",
            "max_policies",
            "max_publications",
            "max_collations",
            "max_conversions",
            "max_text_search_objects",
            "max_event_triggers",
            "max_comments",
        ] {
            assert!(
                Config::parse(&format!(
                    "{name} = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
                ))
                .is_err(),
                "{name}"
            );
        }
        assert!(
            Config::parse(
                "just some words\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(
                "max_tablespaces = 1\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert!(
            Config::parse("max_text_search_objects = 197\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err()
        );
        assert!(
            Config::parse("database_collation_locale = \n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err()
        );
        assert!(Config::parse("collation_scratch_bytes = 0\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").is_err());
        assert!(
            Config::parse(
                "auth = unknown\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .is_err()
        );
        assert_eq!(
            Config::parse("auth = md5\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .unwrap()
                .auth,
            "md5"
        );
        assert!(
            Config::parse(&format!(
                "password = {}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
                "x".repeat(crate::storage::ROLE_PASSWORD_MAX + 1)
            ))
            .is_err()
        );
    }

    #[test]
    fn typed_catalog_capacities_reject_unrepresentable_slots() {
        for name in [
            "max_databases",
            "max_indexes",
            "max_extended_statistics",
            "max_materialized_views",
            "max_routines",
            "max_rules",
            "max_casts",
            "max_operators",
            "max_operator_families",
            "max_operator_classes",
            "max_triggers",
            "max_policies",
            "max_publications",
            "max_text_search_objects",
            "max_foreign_data_wrappers",
            "max_foreign_servers",
            "max_user_mappings",
        ] {
            let error = Config::parse(&format!(
                "{name} = 65536\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap_err();
            assert!(error.message.contains("65535-slot"), "{name}: {error}");
            Config::parse(&format!(
                "{name} = 65535\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap();
        }
        for (name, maximum) in [
            ("max_tables", crate::storage::MAX_TABLE_CATALOG_SLOTS),
            ("max_views", crate::storage::MAX_VIEW_CATALOG_SLOTS),
        ] {
            let error = Config::parse(&format!(
                "{name} = {}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
                maximum + 1
            ))
            .unwrap_err();
            assert!(
                error
                    .message
                    .contains(&format!("{maximum}-slot catalog limit")),
                "{name}: {error}"
            );
            Config::parse(&format!(
                "{name} = {maximum}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap();
        }
        for name in [
            "max_schemas",
            "max_collations",
            "max_conversions",
            "max_event_triggers",
        ] {
            let error = Config::parse(&format!(
                "{name} = 256\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap_err();
            assert!(error.message.contains("255-slot"), "{name}: {error}");
            Config::parse(&format!(
                "{name} = 255\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap();
        }
        let error = Config::parse(
            "max_tablespaces = 65535\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap_err();
        assert!(error.message.contains("65534-slot"), "{error}");
        Config::parse(
            "max_tablespaces = 65534\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        let error = Config::parse(
            "max_sequences = 5001\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap_err();
        assert!(error.message.contains("5000-slot sequence OID range"));
        Config::parse(
            "max_sequences = 5000\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        for (name, maximum) in [
            ("max_domains", crate::storage::MAX_DOMAIN_CATALOG_SLOTS),
            ("max_enums", crate::storage::MAX_ENUM_CATALOG_SLOTS),
            (
                "max_composites",
                crate::storage::MAX_COMPOSITE_CATALOG_SLOTS,
            ),
        ] {
            let error = Config::parse(&format!(
                "{name} = {}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
                maximum + 1
            ))
            .unwrap_err();
            assert!(
                error
                    .message
                    .contains(&format!("{maximum}-slot type OID range")),
                "{name}: {error}"
            );
            Config::parse(&format!(
                "{name} = {maximum}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap();
        }
        for (name, maximum) in [
            ("max_roles", crate::storage::MAX_ROLE_CATALOG_SLOTS),
            (
                "max_role_memberships",
                crate::storage::MAX_ROLE_MEMBERSHIP_CATALOG_SLOTS,
            ),
            ("max_role_settings", 65535),
            ("max_acl_entries", 65535),
            ("max_column_acl_entries", 65535),
            ("max_default_acl_entries", 65535),
            ("max_parameter_acl_entries", 65535),
            ("max_builtin_routine_entries", 65535),
        ] {
            let error = Config::parse(&format!(
                "{name} = {}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
                maximum + 1
            ))
            .unwrap_err();
            assert!(
                error.message.contains(&format!("{maximum}-slot")),
                "{name}: {error}"
            );
            Config::parse(&format!(
                "{name} = {maximum}\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            ))
            .unwrap();
        }
    }

    #[test]
    fn catalog_capacities_are_independent_of_table_capacity() {
        let defaults = Config::default_dev();
        let parsed = Config::parse(
            "max_tables = 7\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(parsed.max_tables, 7);
        assert_eq!(
            parsed.max_extended_statistics,
            defaults.max_extended_statistics
        );
        assert_eq!(
            [
                parsed.max_indexes,
                parsed.max_views,
                parsed.max_materialized_views,
                parsed.max_routines,
                parsed.max_casts,
                parsed.max_operators,
                parsed.max_operator_families,
                parsed.max_operator_classes,
                parsed.max_triggers,
                parsed.max_publications,
            ],
            [
                defaults.max_indexes,
                defaults.max_views,
                defaults.max_materialized_views,
                defaults.max_routines,
                defaults.max_casts,
                defaults.max_operators,
                defaults.max_operator_families,
                defaults.max_operator_classes,
                defaults.max_triggers,
                defaults.max_publications,
            ]
        );

        let independent = Config::parse(concat!(
            "max_tables = 7\n\
             max_indexes = 11\n\
             max_extended_statistics = 21\n\
             max_views = 12\n\
             max_materialized_views = 13\n\
             max_routines = 14\n\
             max_casts = 15\n\
             max_operators = 16\n\
             max_operator_families = 17\n\
             max_operator_classes = 18\n\
             max_triggers = 19\n\
             max_publications = 20\n",
            "\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
        ))
        .unwrap();
        assert_eq!(independent.max_tables, 7);
        assert_eq!(independent.max_extended_statistics, 21);
        assert_eq!(
            [
                independent.max_indexes,
                independent.max_views,
                independent.max_materialized_views,
                independent.max_routines,
                independent.max_casts,
                independent.max_operators,
                independent.max_operator_families,
                independent.max_operator_classes,
                independent.max_triggers,
                independent.max_publications,
            ],
            [11, 12, 13, 14, 15, 16, 17, 18, 19, 20]
        );
    }

    #[test]
    fn collation_runtime_configuration_is_explicit() {
        let config = Config::parse("database_collation_locale = C.UTF-8\ncollation_scratch_bytes = 8KiB\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
        .unwrap();
        assert_eq!(config.database_collation_locale, "C.UTF-8");
        assert_eq!(config.collation_scratch_bytes, 8 * KIB);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn cursor_bytes_fit_wire_offsets() {
        let error = Config::parse(
            "cursor_bytes = 4GiB\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cursor_bytes must fit the cursor wire-offset representation")
        );
    }

    #[test]
    fn cursor_query_memory_is_explicitly_sized_and_zero_requires_disabled_cursors() {
        let config = Config::parse(
            "cursor_query_bytes = 32KiB\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(config.cursor_query_bytes, 32 * KIB);
        let error = Config::parse(
            "cursor_query_bytes = 0\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cursor_query_bytes must be greater than zero")
        );
        Config::parse("max_cursors = 0\ncursor_query_bytes = 0\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n").unwrap();
    }

    #[test]
    fn policy_catalog_capacity_budgets_policy_and_dependency_pools() {
        let defaults = Config::parse(
            "max_tables = 7\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n",
        )
        .unwrap();
        assert_eq!(defaults.max_policies, 256);
        let mut larger = defaults.clone();
        larger.max_policies += 41;
        assert_eq!(
            crate::storage::Storage::extra_budget_bytes(&larger)
                - crate::storage::Storage::extra_budget_bytes(&defaults),
            41 * core::mem::size_of::<crate::storage::PolicyDef>()
                + crate::storage::stored_query_dependency_budget_bytes(&larger)
                - crate::storage::stored_query_dependency_budget_bytes(&defaults)
                + crate::storage::policy_role_budget_bytes(&larger)
                - crate::storage::policy_role_budget_bytes(&defaults)
        );
        assert_eq!(
            Config::parse(
                "max_policies = 1025\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n"
            )
            .unwrap()
            .max_policies,
            1025
        );
        assert!(
            Config::parse("max_policies = 256\nmax_policies = 257\n\ntransaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nresult_stream_bytes = 256KiB\nresult_stream_slots = 2\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n")
                .is_err()
        );
    }

    #[test]
    fn result_stream_capacity_is_per_connection_and_may_be_disabled() {
        let base = "transaction_mode = mvcc\ncatalog_history_bytes = 16MiB\nrow_history_slots = 65536\nrow_overlay_slots = 8192\nrow_work_bytes = 8MiB\nrow_work_leases = 128\nexecution_control_bytes = 256KiB\nexecution_control_leases = 256\ndefinition_image_slots = 256\ntable_metadata_bytes = 64MiB\ntable_metadata_leases = 8192\nstatistics_bytes = 1MiB\nstatistics_leases = 1024\nresult_spool_bytes = 16MiB\nresult_spool_leases = 64\nplan_build_bytes = 16MiB\nplan_build_leases = 64\nindex_statistics_slots = 4096\ntrigger_event_spill_bytes = 0\nerror_text_bytes = 1MiB\nerror_text_leases = 64\n";
        assert!(
            Config::parse(&format!("{base}result_stream_slots = 2\n"))
                .unwrap_err()
                .message
                .contains("result_stream_bytes must be set explicitly")
        );
        assert!(
            Config::parse(&format!("{base}result_stream_bytes = 64KiB\n"))
                .unwrap_err()
                .message
                .contains("result_stream_slots must be set explicitly")
        );
        for (value, bytes) in [("64KiB", 64 * KIB), ("0", 0)] {
            let config = Config::parse(&format!(
                "{base}result_stream_bytes = {value}\nresult_stream_slots = 3\n"
            ))
            .unwrap();
            assert_eq!(config.result_stream_bytes, bytes);
            assert_eq!(config.result_stream_slots, 3);
        }
        assert!(
            Config::parse(&format!(
                "{base}result_stream_bytes = 32KiB\nresult_stream_slots = 1\n"
            ))
            .unwrap_err()
            .message
            .contains("result_stream_bytes must be 0")
        );
        assert!(
            Config::parse(&format!(
                "{base}result_stream_bytes = 64KiB\nresult_stream_slots = 0\n"
            ))
            .unwrap_err()
            .message
            .contains("result_stream_slots must be at least 1")
        );
        let mut small = Config::default_dev();
        small.result_stream_bytes = 0;
        let mut large = small.clone();
        large.result_stream_bytes = 1 << 20;
        assert_eq!(
            large.memory_plan(0, 0).connections - small.memory_plan(0, 0).connections,
            (1 << 20) * large.result_stream_slots * large.max_connections as usize
        );
    }

    #[test]
    fn memory_plan_math() {
        let mut c = Config::default_dev();
        c.max_connections = 10;
        c.conn_recv_buffer_bytes = 100;
        c.conn_send_buffer_bytes = 200;
        c.sql_arena_bytes = 300;
        c.max_prepared = 2;
        c.prepared_bytes = 30;
        c.max_portals = 2;
        c.portal_bytes = 20;
        c.portal_result_bytes = 40;
        c.txn_rows = 10;
        c.memtable_bytes = 1000;
        c.block_cache_bytes = 2000;
        c.max_cursors = 1;
        c.cursor_bytes = 64;
        c.copy_line_bytes = 50;
        c.max_sequences = 80;
        let plan = c.memory_plan(500, 250);
        // Fixed protocol buffers plus every startup-sized connection pool.
        let cursor_pool = crate::sql::cursor::CursorPool::budget_bytes(&c);
        let publication_selection = c.max_tables * core::mem::size_of::<crate::storage::SqlName>();
        let transaction = crate::sql::txn::TxnState::budget_bytes_with_config(&c)
            + crate::sql::guc::GucState::extra_savepoint_budget_bytes(
                c.max_savepoints_per_transaction,
            );
        let sequence_session = crate::sql::guc::SeqSession::extra_budget_bytes(c.max_sequences);
        let copy_transition = crate::sql::exec::CopyTransitionRows::budget_bytes(&c);
        // Includes the private output reserve sized like the send buffer.
        let per_connection = 970
            + crate::pg::conn::HELD_NOTIFICATION_BYTES
            + crate::pg::conn::COPY_ERROR_CONTEXT_BYTES
            + crate::sql::eval::message_budget_bytes()
            + crate::sql::cursor::ResultStreams::budget_bytes(&c)
            + crate::sql::prep::SqlPreparedPool::budget_bytes(&c)
            + copy_transition
            + publication_selection
            + cursor_pool
            + transaction
            + sequence_session;
        assert_eq!(plan.connections, per_connection * 10);
        assert_eq!(plan.block_cache, 0);
        assert_eq!(plan.total(), per_connection * 10 + 1000 + 500 + 250);
        c.object_store_on = true;
        c.block_cache_bytes = 2 * crate::store::MAX_PAYLOAD;
        c.disk_cache_bytes = 3 * crate::store::BLOCK_SIZE;
        let cache_bytes = crate::store::StackPlan::resolve(c.block_cache_bytes, c.disk_cache_bytes)
            .ram_budget_bytes();
        assert!(cache_bytes > c.block_cache_bytes);
        let plan = c.memory_plan(500, 250);
        assert_eq!(plan.block_cache, cache_bytes);
        assert_eq!(
            plan.total(),
            per_connection * 10 + 1000 + cache_bytes + 500 + 250
        );
    }

    #[test]
    fn size_formatting_roundtrips() {
        assert_eq!(FmtBytes(3 * GIB).to_string(), "3 GiB");
        assert_eq!(FmtBytes(64 * MIB).to_string(), "64 MiB");
        assert_eq!(FmtBytes(4 * KIB).to_string(), "4 KiB");
        assert_eq!(FmtBytes(999).to_string(), "999 B");
    }
}
