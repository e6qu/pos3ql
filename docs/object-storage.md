# S3-compatible object storage

Deploy with `object_store = on`. The object store is the sole durable tier.
RAM and local disk cache data and buffer in-flight requests. A replacement
server can recover from the configured bucket and prefix with empty caches.
`object_store = off` is a development and test setting with a local recovery
journal. Losing that disk loses the local database.

pos3ql talks directly to the S3 HTTP API with one built-in client: no vendor
SDK, translation proxy, or behavior chosen by the provider's brand. Bucket
creation, accounts and credential issuing happen outside pos3ql. An endpoint is
supported only after it passes the [qualification suite](#qualification).
[Architecture](architecture.md#writes-and-the-success-response) describes the
commit path, checkpoints and caches.

## What a successful commit means

| Mode | `COMMIT` succeeds after | Losing the server's disk |
|---|---|---|
| `object_store = on` | The transaction's log objects are uploaded and the commit head is conditionally updated. | Loses nothing committed; recovery reads object storage. |
| `object_store = off` (development and testing) | The local journal is synced to disk. | Loses local-only data. |

**User example:** after `COMMIT` succeeds in durable mode, losing the server's
disk does not lose the saved order.

Failure cases:

- **Object store unavailable during commit.** Uploads are retried (see
  [timeouts and retries](#timeouts-and-retries)). Success is never sent unless
  publication completes. If publication of a staged commit fails, durability
  cannot be confirmed: the server sends the fatal error SQLSTATE `08007`
  ("commit outcome is unknown; reconnect before checking it"), flushes it,
  closes the connection and keeps the transaction for recovery. The commit may
  or may not have happened.
- **Lost success reply.** The client cannot tell whether the commit happened.
  Reconnect and check before retrying anything that must not run twice, such as
  charging a customer.
- **Installation fails after the commit is durable.** The instance stops
  accepting queries and checkpoints, keeps the original error and does not undo
  the durable change. Further work returns `08007` until restart and recovery.
  This applies in both modes.
- **Replaced by another server.** See
  [preventing an old server from overwriting a replacement](#preventing-an-old-server-from-overwriting-a-replacement).

A commit holds its locks, transaction identity and serializable checks until
its rows are installed in memory, so a competing change cannot slip in between
an order and its invoice. A client that disconnects while its commit is being
published does not cancel it. Several connections' commits share one upload
batch.

## Required S3-compatible subset

| S3 operation | Required behavior |
|---|---|
| `PutObject` with `If-None-Match: *` | Create immutable data or fail without replacing an existing object. |
| Conditional `PutObject` with `If-Match` | Replace precisely the named generation or fail. |
| `GetObject` | Return the requested object and its opaque, quoted ETag. |
| Ranged `GetObject` | Honor inclusive single byte ranges. |
| `ListObjectsV2` | Return keys under a prefix in lexicographic order across continuation pages and support resuming after a key with `StartAfter`. |
| `DeleteObject` | Delete one key; deleting an absent key is idempotent. |

The bucket is the durable namespace. `object_store_prefix` isolates one pos3ql
instance, including all its SQL databases. Keys and list prefixes are encoded
once at the client boundary.

An ETag is an opaque generation token: pos3ql never assumes it is an MD5 digest.
Conditional failure, missing object, throttling, transient transport failure,
authentication failure and malformed response are distinct outcomes.

**Profile limits (v1).** Object keys up to 1,024 bytes (the S3 limit),
continuation tokens up to 1,024 bytes, strong quoted ETags up to 80 bytes.
Exceeding a bound fails before I/O or while decoding; nothing is truncated.

This subset is the **pos3ql S3 compatibility profile v1**. It selects existing
S3 behavior; it is not a new wire protocol. It freezes:

- HTTP methods, request targets, query parameters and required headers;
- canonical-request construction and Signature Version 4 inputs;
- virtual-hosted and path-style addressing;
- successful response headers and XML list bodies;
- structured XML errors, HTTP status mapping and retry classification;
- conditional-write, range, pagination, deletion and consistency semantics;
- configuration fields and their meaning at the client boundary.

Changing any item requires a new profile version, updated fixtures and
qualification against every required endpoint.

## Storage assurance profiles

Pos3ql's transactional assurance is bounded by the durability, consistency
and atomic publication guarantees of its configured object store. PostgreSQL's
SQL isolation levels still describe which concurrent database changes a
transaction may see. The storage profile describes what an acknowledged commit
survives and when a replacement can safely serve it. In a deployment, the
commit head in object storage is the authority for recovery.

| Endpoint capability | What pos3ql can promise |
|---|---|
| Atomic conditional writes and strong object visibility in the authoritative namespace | Profile v1. The store serializes updates to the commit head and makes newly written objects visible. Pos3ql qualifies recovery of acknowledged commits from empty caches in that same namespace. The endpoint's own durability determines which storage failures that promise covers. |
| Atomic conditional writes with delayed reads or listings | Candidate for a separate profile. Publish by atomic compare-and-swap. Recovery must establish the authoritative head and wait for every referenced object by identity before serving it. Delayed listing can postpone cleanup. This profile needs fault tests for stale reads, missing objects and failover before deployment. |
| Eventual visibility with no atomic conditional write or equivalent authority | Insufficient as the sole authority for read-write transactions. Repeated reads can still report an old version while competing writers proceed. |
| Asynchronously replicated copy | A recoverable copy of the commits it has received and verified. Promotion requires a proven recovery point and write ownership in the destination. An acknowledgement from the source says nothing about whether that commit has reached the copy. |

Small transactions on qualified stores commit from one staging window. The
bulk design uses many ordered, immutable batches and depends on the store
making them durable and atomically
publishing their commit record. A transport retry can resend a batch or verify
an ambiguous publication using the same identity. A conditional conflict
requires ownership and transaction validation before any retry against a
different head. For example, an invoice and its lines become visible together
even when the lines were uploaded in several batches. If a separate bulk
mode can only confirm batches independently, selecting that mode must be
explicit. It must report which batches committed and offer a retry position.
See the [capacity roadmap](../PLAN.md#share-fixed-capacity-by-demand).

## Consistency by endpoint

Compare the guarantees in the namespace that accepts writes. A successful
conditional replacement updates one object. Recovery from a separate copy
requires proving that the copy has the commit head and the objects it names.
This comparison reflects upstream documentation as of December 31, 2026.

| Endpoint | Read and list after a write | Conditional create and replace | Replication and pos3ql coverage |
|---|---|---|---|
| AWS S3 general purpose bucket | Strong GET and LIST consistency, including after overwrite and delete. [Consistency model](https://docs.aws.amazon.com/AmazonS3/latest/userguide/Welcome.html#ConsistencyModel) | `If-None-Match: *` and ETag `If-Match` on `PutObject` and multipart completion. [Conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html) | Bucket replication is asynchronous. S3 is the v1 reference API. Run the [external suite](#qualification) for the actual deployment. [Replication guide](https://docs.aws.amazon.com/AmazonS3/latest/userguide/replication.html) |
| Google Cloud Storage | Strong object reads and listings globally. Public caches can serve older data. [Consistency model](https://docs.cloud.google.com/storage/docs/consistency) | Match generation zero to create or the observed generation to replace. The XML PUT API uses `x-goog-if-generation-match`. Pos3ql needs a transport profile for those semantics. [Preconditions](https://docs.cloud.google.com/storage/docs/request-preconditions), [XML PUT](https://docs.cloud.google.com/storage/docs/xml-api/put-object) | A location's redundancy covers its own failure domain. If replication across regions in a dual- or multi-region bucket is incomplete and the original region is unavailable, an affected read can return a retryable error. No native pos3ql qualification yet. [Consistency model](https://docs.cloud.google.com/storage/docs/consistency) |
| Azure Blob Storage | Strong reads and listings at the primary. [Concurrency model](https://learn.microsoft.com/en-us/azure/storage/blobs/concurrency-manage) | `If-None-Match: *` and ETag `If-Match` on native `Put Blob` and `Put Block List`. A Blob endpoint needs its own request and authentication profile. [Conditional headers](https://learn.microsoft.com/en-us/rest/api/storageservices/specifying-conditional-headers-for-blob-service-operations) | Geo-redundant accounts copy data asynchronously to their secondary region. Last Sync Time bounds how far replication has progressed. No native pos3ql qualification yet. [Redundancy](https://learn.microsoft.com/en-us/azure/storage/common/storage-redundancy), [Last Sync Time](https://learn.microsoft.com/en-us/azure/storage/common/last-sync-time-get) |
| Self-hosted MinIO | Strict read and list after write on supported backing filesystems. Distributed storage on NFS lacks that guarantee. [Pinned release consistency guide](https://raw.githubusercontent.com/minio/minio/RELEASE.2025-10-15T17-29-55Z/docs/distributed/README.md) | CI exercises both S3 write conditions on the pinned community build. [Pinned release](https://github.com/minio/minio/releases/tag/RELEASE.2025-10-15T17-29-55Z) | Asynchronous replication between clusters can lag. CI runs one server, rebuilt from `RELEASE.2025-10-15T17-29-55Z` and pinned by image digest. [Bucket replication](https://docs.min.io/aistor/administration/replication/bucket-replication/) |
| Self-hosted SeaweedFS | Filers using a shared metadata store see changes immediately. Filers replicating independent metadata stores can lag. Verify GET and LIST through every route used in failover. [Filer topology](https://github.com/seaweedfs/seaweedfs/discussions/8981) | CI exercises both S3 conditions. Upstream describes serialization by the filer that owns the key. Qualify multi-filer routing and membership changes. [Conditional operations](https://github.com/seaweedfs/seaweedfs/wiki/S3-Conditional-Operations) | Both filer metadata and object data must survive the configured failure scenario. CI runs one instance of 4.60 in `mini` mode. [Filer replication](https://github.com/seaweedfs/seaweedfs/wiki/Filer-Store-Replication), [4.60 release](https://github.com/seaweedfs/seaweedfs/releases/tag/4.60) |
| Self-hosted Floci | AWS emulator for development and CI. The CI job checks GET and LIST with two clients on the pinned 2.7.0 release. [S3 API](https://github.com/floci-io/floci/blob/2.7.0/docs/services/s3.md) | 1.5.7 contains the fix for ignored `PutObject` and multipart completion conditions. The CI job races v1 conditional `PutObject` writes with signature validation enabled. [Conditional write fix](https://github.com/floci-io/floci/pull/566), [2.7.0 release](https://github.com/floci-io/floci/releases/tag/2.7.0) | CI checks one process restart with S3 in persistent mode. Memory mode loses data on restart, hybrid can lose unflushed writes, and replication is configuration-only in this release. [Storage modes](https://github.com/floci-io/floci/blob/2.7.0/docs/configuration/storage.md), [S3 replication](https://github.com/floci-io/floci/blob/2.7.0/docs/services/s3.md) |

### AWS S3 consistency and conditional-write history

| Date | What changed |
|---|---|
| March 2006 | AWS launched S3 with independent object operations. Early S3 offered atomic updates per key with eventual visibility for overwrites, deletes and listings. [Launch](https://press.aboutamazon.com/news-releases/news-release-details/amazon-web-services-launches-amazon-s3-simple-storage-service/), [archived developer guide](https://awsdocs.s3.amazonaws.com/S3/latest/s3-dg.pdf#page=12) |
| August 4, 2015 | Read-after-write for newly created objects reached US East (N. Virginia), completing coverage for new objects across Regions. [AWS document history](https://docs.aws.amazon.com/AmazonS3/latest/userguide/WhatsNew.html) |
| December 1, 2020 | AWS made S3 reads and listings strongly consistent, including after overwrites and deletes. [AWS announcement](https://aws.amazon.com/blogs/aws/amazon-s3-update-strong-read-after-write-consistency/), [consistency model](https://docs.aws.amazon.com/AmazonS3/latest/userguide/Welcome.html#ConsistencyModel) |
| August 20, 2024 | `If-None-Match: *` added atomic create-if-absent for `PutObject` and `CompleteMultipartUpload`. [AWS announcement](https://aws.amazon.com/about-aws/whats-new/2024/08/amazon-s3-conditional-writes/) |
| November 25, 2024 | `If-Match` added ETag compare-and-swap for `PutObject` and `CompleteMultipartUpload` in general purpose and directory buckets. [AWS announcement](https://aws.amazon.com/about-aws/whats-new/2024/11/amazon-s3-functionality-conditional-writes/) |
| 2025 | Express One Zone added atomic rename within a directory bucket. AWS also added ETag-conditional deletes in general purpose buckets and destination preconditions for `CopyObject`. [Rename](https://aws.amazon.com/about-aws/whats-new/2025/06/amazon-s3-express-one-zone-atomic-renaming-objects-api/), [delete](https://aws.amazon.com/about-aws/whats-new/2025/09/amazon-s3-conditional-deletes-s3-general-purpose-buckets/), [copy](https://aws.amazon.com/about-aws/whats-new/2025/10/amazon-s3-conditional-write-functionality-copy-operations/) |
| 2026 | General purpose buckets gained reads of individual parts during multipart upload. AWS also expanded the checksum choices and Express One Zone regional availability. S3 Files has its own synchronization rules and S3 Tables replica promotion applies to Iceberg tables. [GetPart](https://aws.amazon.com/about-aws/whats-new/2026/11/amazon-s3-supports-reading-parts-multipart-uploads/), [checksums](https://aws.amazon.com/about-aws/whats-new/2026/04/s3-five-additional-checksum-algorithms/), [Express availability](https://aws.amazon.com/about-aws/whats-new/2026/09/s3-express-one-zone-7-regions/), [S3 Files synchronization](https://docs.aws.amazon.com/AmazonS3/latest/userguide/s3-files-synchronization.html), [S3 Tables replica promotion](https://aws.amazon.com/about-aws/whats-new/2026/11/amazon-s3-tables-replication-writable-tables/) |

### Bulk uploads and append

| Endpoint | What can be read during an upload | How a writer completes the data |
|---|---|---|
| AWS S3 general purpose bucket | November 2026's `GetPart` reads a part or byte range by key, upload ID and part number. Applicable to uploads started after launch. A later upload of that part number can replace it before completion. [GetPart API](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetPart.html), [download guide](https://docs.aws.amazon.com/AmazonS3/latest/userguide/download-objects.html) | Complete the multipart upload with its selected part ETags. Nonfinal parts must be at least 5 MiB. [Multipart limits](https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html), [conditional completion](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html) |
| AWS S3 Express One Zone directory bucket | Regular reads see successful appends. `PutObject` uses an expected byte offset. `GetPart` is unavailable. [Append API](https://docs.aws.amazon.com/AmazonS3/latest/userguide/directory-buckets-objects-append.html), [GetPart API](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetPart.html) | Use a separate commit head. Storage is zonal. V1 cleanup relies on ordered listings and `StartAfter`, which directory buckets lack. A new profile needs pagination and zonal session authentication. [ListObjectsV2](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html), [CreateSession](https://docs.aws.amazon.com/AmazonS3/latest/API/API_CreateSession.html) |
| Google Cloud Storage | Regular resumable uploads appear on completion. Zonal Rapid Bucket, generally available in March 2026, has appendable objects whose flushed bytes can be read before finalization. [Resumable uploads](https://docs.cloud.google.com/storage/docs/resumable-uploads), [release notes](https://docs.cloud.google.com/storage/docs/release-notes), [zonal append](https://docs.cloud.google.com/storage/docs/rapid/use-objects-in-zonal-buckets) | Finalize to seal an appendable object, or compose completed objects with generation conditions. Place both the data and the commit record in storage with the required durability. [Zonal append](https://docs.cloud.google.com/storage/docs/rapid/use-objects-in-zonal-buckets), [compose](https://docs.cloud.google.com/storage/docs/composing-objects) |
| Azure Blob Storage | `Get Block List` enumerates uncommitted block IDs and sizes. Ordinary reads see the committed blob. An append blob exposes bytes after `Append Block` succeeds and can check the expected byte offset. [Put Block](https://learn.microsoft.com/en-us/rest/api/storageservices/put-block), [Get Block List](https://learn.microsoft.com/en-us/rest/api/storageservices/get-block-list), [Append Block](https://learn.microsoft.com/en-us/rest/api/storageservices/append-block) | `Put Block List` publishes an ordered list under a blob precondition. Append blobs grow independently of the commit head. [Put Block List](https://learn.microsoft.com/en-us/rest/api/storageservices/put-block-list) |
| MinIO community build in CI | V1 exercises ranges on completed objects. No `GetPart` qualification on the pinned image. | The baseline uses completed independent objects. Current AIStor documents traditional multipart completion. [AIStor API](https://docs.min.io/aistor/developers/s3-api-compatibility/) |
| SeaweedFS | The pinned 4.60 image supports `GetPart` for in-progress and completed uploads. [SeaweedFS GetPart](https://github.com/seaweedfs/seaweedfs/pull/13174), [4.60 release](https://github.com/seaweedfs/seaweedfs/releases/tag/4.60) | After replacing a part, completing with the earlier ETag can still select the earlier bytes. Test which ETag and bytes were committed through the filer routes used in production. [Completion implementation](https://github.com/seaweedfs/seaweedfs/blob/4.60/weed/s3api/filer_multipart.go) |
| Floci | In 2.7.0, a GET that names an upload ID routes to `ListParts` and returns metadata. It can read a part of a completed object through `GetObject`. [2.7.0 request routing](https://github.com/floci-io/floci/blob/2.7.0/src/main/java/io/floci/aws/services/s3/S3Controller.java#L1180) | The emulator exposes multipart completion and abort. Useful for request and local restart tests. [S3 API](https://github.com/floci-io/floci/blob/main/docs/services/s3.md) |

Completed immutable objects give the scheduler a portable way to overlap
uploads with validation of earlier batches. Compare that baseline with
`GetPart` on S3 and a released SeaweedFS build. It could let a verifier read
back data during a large COPY or checkpoint upload. Verify part identities
and byte ranges, including after a retry replaces a part. Measure request
count, peak working set and commit p99 with failed part uploads, interrupted
completion and orphan cleanup. Publish the commit head only after all
referenced bytes are complete and durable under the selected profile.

The [multipart probe](https://github.com/e6qu/pos3ql/blob/main/tools/probe-object-store-multipart.py) reads full
parts and ranges, checks the bytes selected by the completion ETags, and
verifies that create-only completion preserves the bytes and ETag of an
existing object. It discards a completion receipt and recovers the exact
object bytes before publishing a test record. Two completed candidates then
race to replace that record from the same ETag. The probe verifies that one
wins, a stale retry fails, and deleting the losing data leaves the winning
record and its referenced bytes readable. Cleanup can find uploads whose
initiation receipts were lost. It pages through the run's prefix, checks
that each upload belongs to a key the probe initiated, and verifies that the
object and upload listings are empty after cleanup.
On the tested SeaweedFS 4.60 instance, the completed part's ETag differed
from the upload ETag even though the completed bytes matched. Verify the
bytes independently of ETag equality across those operations.

The probe also compares two 5 MiB completed objects with a two-part upload. Both
paths upload part two while reading part one. The report gives time to verify
the first batch, time to verify all completed bytes and request counts.
The multipart result includes a full read after completion. Times include
the client process startup and exclude fixture setup and cleanup. CI runs
two trials, one in each order, and reports each result. Pass `--trials 2` to
run the same comparison against an external endpoint.

CI runs the probe against SeaweedFS. To run it against another endpoint,
set the [external qualification variables](#qualification) with explicit
TLS and point them at a disposable, unversioned bucket. In a source checkout,
run `python3 tools/probe-object-store-multipart.py`. Use a general purpose bucket
on AWS with permissions for ordinary object reads and writes, multipart
operations including listing in-progress uploads, and `s3:GetIncompleteUpload`.
The probe uses a unique prefix and cleans up the objects and upload IDs it
creates. Its two-batch timing is transport evidence. SQL throughput, concurrent
transaction p99 and recovery through the production commit path need workload tests.

Two other AWS launches are useful away from commit publication. Additional
checksums can help verify transfers and backup scrubs. S3 annotations can
attach export or audit metadata without rewriting the payload. Google
provides object checksums and custom metadata. Azure provides per-request
checksums and blob metadata or tags. Floci documents S3 annotations for local
tests. Keep these out of the commit proof, which uses the authoritative head
and the immutable objects it references. [S3 checksums](https://aws.amazon.com/about-aws/whats-new/2026/04/s3-five-additional-checksum-algorithms/),
[S3 annotations](https://aws.amazon.com/about-aws/whats-new/2026/06/amazon-s3-annotations-business-context/),
[Google validation](https://docs.cloud.google.com/storage/docs/data-validation),
[Google metadata](https://docs.cloud.google.com/storage/docs/metadata),
[Azure Put Blob](https://learn.microsoft.com/en-us/rest/api/storageservices/put-blob),
[Azure tags](https://learn.microsoft.com/en-us/azure/storage/blobs/storage-manage-find-blobs),
[Floci S3](https://github.com/floci-io/floci/blob/main/docs/services/s3.md).

## Preventing an old server from overwriting a replacement

The `writer-fence` object records which process may write. For example, after
you replace a failed primary, that primary must not overwrite newer commits if
it reconnects. Compare-and-swap (CAS) means updating an object only if its
stored generation still matches the one read earlier.

Promotion marks ownership as changing, updates the commit head and checkpoint
manifest with the replacement's identity, then activates it. The commit head
names recoverable commits; the manifest names a checkpoint's saved objects.
A delayed request from the old server either lands before the replacement
updates its root (and is preserved) or fails because the generation changed.
Uploaded objects without a successful root update never become confirmed
commits. [Durable formats](durable-format.md#format-details-for-implementers)
specify the roots and conflict rules.

After a server detects that it was replaced, new SQL work fails with SQLSTATE
`40001` before entering the journal; rollback still works. A commit already
being published gets the terminal `08007` error described above.

## Timeouts and retries

| Behavior | Value |
|---|---|
| Read deadline | 30 seconds per request. |
| Upload deadline | 30 seconds per attempt. |
| Attempts | At most 3 for retryable failures, with 200 ms then 400 ms backoff. |
| `statement_restart_waits` | Distinct blocks one statement may download while it restarts after waits; a restarted attempt past it, or one downloading a block a third time without progress, reads the rest of the statement synchronously (see [statement restarts](architecture.md#execution-model)). Default `64`. |
| `object_store_hedge_after_ms` | If nonzero, a read still pending after this many milliseconds is also sent on a spare read slot; the first response wins. Default `0` (off). |

Retries apply only to typed retryable outcomes and resend the same conditional
request; they never switch to different semantics. If a conditional create
fails because the object exists, pos3ql compares the entire stored object,
including its length, before accepting it as an earlier attempt's success.
A different mutable root remains a writer conflict. Retrying a `DELETE` whose
response was lost is safe. Background cleanup that fails keeps its position
and retries on the normal one-second maintenance cadence.

## Concurrency and fixed capacity

All request clients and buffers are reserved at startup; exhaustion is a named
error, never a growing pool.

| Setting | Reservation or rule |
|---|---|
| `object_store_get_slots` | Read clients; at least 1 in durable mode. |
| `object_store_put_slots` | Journal upload clients; at least 2 in durable mode. A commit's transaction bytes and descriptor upload in parallel; the commit head updates after both succeed. |
| `object_store_block_put_slots` | Row and index file upload clients; at least 1 in durable mode. Each reserves one 256 KiB body. |
| `wal_upload_buffer_bytes` | Immutable body bytes per journal upload slot; must be at least `wal_buffer_bytes`. |
| `commit_queue_slots` | Commits retained through asynchronous publication; at least 1 in durable mode. When every slot is taken, the next commit waits (`Extension`/`CommitQueueSlot`) until an earlier commit's receipt returns one. |
| `checkpoint_manifest_bytes` | Size of each of three manifest buffers (scratch, retained, upload body). |
| `checkpoint_write_entries` | Committed versions in one table output schedule. |
| `checkpoint_garbage_batch_objects` | Objects deleted per cleanup batch. A pacing unit, not a namespace limit; file-cleanup listings read up to `min(value, 1000)` keys per page. |
| `object_store_head_bytes`, `object_store_response_bytes` | Response header and body buffers per client. |
| `tls_pool_bytes` | Object-store TLS base. Startup adds 128 KiB for each of two transports per subscription worker, and 128 KiB per server connection when server TLS is on. |
| `disk_cache_bytes` | Disk-cache file size, plus RAM for its slot directory, index and one 256 KiB scratch buffer. |

Separate startup-reserved clients serve atomic metadata operations, manifest
upload, credential validation (one client, 128-byte body, when
`object_store_credentials_file` is set), the operational ownership check (one
client plus one receipt slot per `operations_max_connections`), journal cleanup
and saved-file cleanup. Disabled cache tiers reserve no memory; with
`object_store = off`, no object-store cache is built.

An exhausted commit queue, log buffer or `checkpoint_write_entries` returns
SQLSTATE `54000` naming the setting. Exhausted live-set or recovery-chain
capacity fails with the setting's name and never weakens retention. The
development fixture uses 4 slots each for reads, journal uploads, file uploads
and the commit queue; size them explicitly for a deployment.

While a request waits on the network, the SQL worker serves other connections:
reading a cached invoice continues while another connection's commit uploads or
cleanup lists and deletes old files. Exceptions and details:

- Statements yield while they wait for a download, with the exceptions the
  [execution model](architecture.md#execution-model) lists: for example, a
  large result whose first bytes reached the client and that cannot stream
  finishes its remaining reads synchronously, because a sent prefix cannot
  be withdrawn. Rows the client has not yet read never hold the worker.
- Deleting old files never delays a statement that waits for memory. When
  the row heap, `row_overlay_slots` or `row_history_slots` fill, a writer
  waits for the next checkpoint to save resident rows and release their
  space, and file cleanup pauses so that checkpoint starts at once: a
  `CREATE TABLE` issued while cleanup deletes thousands of old files waits
  only for one checkpoint. The wait obeys `statement_timeout` and query
  cancellation; a statement that still does not fit gets the named `54000`
  capacity error.
- Setting both caches to zero does not evict rows already in memory: an
  `INSERT` followed by `SELECT` can return the row without a download. To test
  cold reads, make the writes durable, then restart in durable mode with an
  empty `data_dir`.

## Transport and credentials

The client uses HTTP over TLS (`object_store_tls = on`), virtual-hosted or
path-style addressing (`object_store_addressing`), and S3 Signature Version 4.
Configure:

- `object_store_endpoint`, `object_store_region` (signing scope),
  `object_store_bucket`, `object_store_prefix`;
- `object_store_tls_ca_file` for a private certificate authority;
- credentials, either inline (`object_store_access_key`,
  `object_store_secret_key`, optional `object_store_session_token`) or,
  preferably, an owner-only `object_store_credentials_file` with strict
  `access_key`, `secret_key` and optional `session_token` entries.

pos3ql does not discover credentials through a vendor SDK, instance metadata
service or provider control plane.

**User example:** when temporary credentials expire, install their replacement
while both still work, then reload. A rejected candidate leaves the installed
credential in place and makes readiness fail; in-flight repeatable requests
restart from the same position with the new credential. See
[credential rotation](operations.md#object-store-credential-rotation).

Backups and exports use the same client and capacities; see
[backup and restore](backup-restore.md).

## Qualification

CI runs MinIO, SeaweedFS and the Floci emulator on the test machine, pinned by
image digest. A deterministic fixture checks exact requests and failures.

1. **Golden-wire tests** compare exact requests, signing inputs, parsed
   responses, pagination, error mapping, TLS transport and retries with
   checked-in profile-v1 fixtures. A fixture change is a reviewed profile
   change, not a way to make a behavior change pass.
2. **Black-box endpoint suite** runs the production client against each
   service. Independent clients race conditional creation and replacement
   and check that only one wins. The suite also checks post-write visibility,
   opaque ETags, full and ranged reads, prefix listing, idempotent deletion,
   signing, commit-batch recovery, delta-checkpoint carry-forward, and cold
   start with both local caches absent. The deterministic fixture forces
   multi-page listing.
3. **Object-store restart.** The Floci job writes a checkpoint and subsequent
   commits, then kills and restarts the emulator with the same storage volume.
   A fresh pos3ql process recovers the checkpoint and later commits with empty
   local caches. This exercises persistence across a process restart.
4. **External endpoints.** The same executable, with no provider-specific
   expectations, can target a separately operated endpoint:

```sh
POS3QL_OBJECT_STORE_ENDPOINT=objects.example:443 \
POS3QL_OBJECT_STORE_BUCKET=pos3ql-qualification \
POS3QL_OBJECT_STORE_REGION=us-east-1 \
POS3QL_OBJECT_STORE_ACCESS_KEY=... \
POS3QL_OBJECT_STORE_SECRET_KEY=... \
POS3QL_OBJECT_STORE_TLS=on \
cargo test --locked --test object_store_it -- --test-threads=1
```

Set `POS3QL_OBJECT_STORE_SESSION_TOKEN` for temporary credentials,
`POS3QL_OBJECT_STORE_ADDRESSING=virtual_hosted` when required, and
`POS3QL_OBJECT_STORE_TLS_CA_FILE` for a private certificate authority.

The CI services share a host with the tests, so they prove portability across
implementations. Separately operated endpoints and their failure domains are
covered by [production deployment qualification](../PLAN.md#qualify-production-deployment).

CI architecture guards reject vendor SDK dependencies, provider-named branches
or settings, and fallbacks that change protocol semantics. No S3 request, XML,
signing, bucket or credential type reaches commit publication, checkpointing,
caching or SQL code. The in-process simulator (`object_store = sim`) is a test
implementation of the internal block-store interface, not a network service.
