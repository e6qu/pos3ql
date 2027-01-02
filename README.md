# pos3ql

pos3ql is a database written in Rust that works like PostgreSQL 18 for
applications and SQL users. Its durable data lives in an S3-compatible object
store; memory and local disk are caches that can be rebuilt.

## Where we are

SQL, transactions, PostgreSQL clients and drivers, indexes, logical
replication, backups and recovery from object storage work today. CI compares
results, errors and client behavior with PostgreSQL 18. Unsupported features
return explicit errors; the [compatibility guide](docs/postgresql-18-compatibility.md)
lists the limits.

SQL runs on a reloadable pool of CPU workers. Reads, writes and many commits
overlap. Plain local `COPY FROM STDIN` loads can share workers even when
rows route to partitions. DDL and some transaction steps still run exclusively.
Object-store requests overlap, and transactions can share one durable upload.
See the [execution model](docs/architecture.md#execution-model).

The [release roadmap](PLAN.md#release-roadmap) tracks the five requirements
for deployment qualification. The
[separate-host baseline](PLAN.md#measure-a-first-deployment-baseline)
will measure latency, throughput and object-store cost in that setup.

## Key choices

One active server writes to each object-store prefix: the set of object names
that holds one pos3ql instance and all its SQL databases.
[Replacement](docs/operations.md#controlled-replacement) moves write ownership to
another server.

Deploy with `object_store = on`. Object storage holds the durable copy.
`object_store = off` is available for local development and tests.

Pos3ql's transactional assurance depends on the configured object store.
SQL transactions retain their requested isolation and atomicity. A successful
commit carries the durability and failover guarantees of the qualified storage
deployment. See the [object-store comparison](docs/object-storage.md#consistency-by-endpoint).

| Setting | Before a success response | If local disk is lost |
|---|---|---|
| `on` | Transaction data is uploaded and the durable commit record is updated. | The database recovers from object storage. |
| `off` | The development recovery journal is synced to local disk. | Local-only data is lost. |

**How transactions share data** (`transaction_mode`, required):

- `mvcc` keeps older row values while readers need them. A repeatable-read
  report keeps seeing an order's earlier status while another transaction
  changes it.
- `locking` keeps only current committed values; conflicting work waits on
  relation locks. It supports read committed (and read uncommitted, which
  PostgreSQL treats the same). Repeatable read, serializable and exported
  snapshots return `0A000`.

Rollback and savepoints work in both modes. The mode is fixed for the server's
lifetime.

Startup-sized pools make allocation predictable. Batches reuse space as queries
advance. Some current paths still hold one slot per row until the transaction
ends. The [capacity roadmap](PLAN.md#share-fixed-capacity-by-demand) tracks
those limits. Every capacity reservation is an explicit setting. The
[operations guide](docs/operations.md) explains them and
[architecture](docs/architecture.md#memory-and-physical-size) gives their limits.

## Getting started

Install a checksummed Linux release with the [installation guide](packaging/README.md).
With a development build, run:

```sh
pos3ql --config examples/dev.conf
psql -h 127.0.0.1 -p 5433 -U postgres -d postgres
```

Then in `psql`:

```sql
CREATE TABLE orders (id integer PRIMARY KEY, status text);
INSERT INTO orders VALUES (1, 'new');
SELECT status FROM orders WHERE id = 1;
```

This returns `new`. The development configuration saves data locally. To use
object storage, configure an endpoint, bucket, unique prefix, TLS and a
credential file readable only by its owner; see
[object storage](docs/object-storage.md).

## Documentation

The [documentation index](docs/README.md) lists every guide.
[CONTRIBUTING.md](CONTRIBUTING.md) explains development and checks.
[BUGS.md](BUGS.md) lists only defects blocked by a stated external reason.
License terms are in [LICENSE](LICENSE).

Copyright (c) Adrian Mârza and pos3ql contributors
