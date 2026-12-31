# PG19 Real-Client Workflow: libpq 18 (Tasks 1–7)

This document records the fixed target configuration, exact verification commands, `case_id` mapping, redacted evidence layout, and explicit scope boundaries for the PG19 `libpq` client workflow (`pkg/server/pg_client19_libpq_test.rs` + `pkg/server/testdata/pg19_libpq.py`).

## Fixed Target Configuration

- **Client target**: Real system `libpq` >= 18.0 (`PQlibVersion >= 180000`), loaded strictly via `ctypes.CDLL` from `PG19_CONFIG.client_path` or `PG_LIBPQ_LIBRARY` (or standard system path when present). Fails closed if the library or any required symbol (including `PQfullProtocolVersion`) is absent; never skips and never mocks wire frames or results.
- **Reference database**: Real PostgreSQL **18.6** (`server_version_num = 180006`, `SELECT version()` starting with `PostgreSQL 18.6`), passed via `PG19_CONFIG.reference_dsn`. Missing or non-18.6 reference fails closed.
- **AsterSQL backend modes** (`PG19_BACKEND`, no implicit fallback):
  - `PG19_BACKEND=local`: Starts a real in-process AsterSQL server (`CreateAnalyzeSession` test storage, `InsecureRootOnly`) with unique per-run database and same-server MySQL health probe table (`before`/`during`/`after` real `SELECT` + `COM_PING`). Local pass validates focused protocol/client behavior only and does **not** prove distributed storage.
  - `PG19_BACKEND=tikv`: Connects strictly to the configured isolated RealTiKV-backed AsterSQL service (`aster_dsn`, `mysql_host`, `mysql_port`, optional `mysql_database`). Never falls back to `local`.
- **Session normalization**: Fixed `client_encoding = UTF8`, `TimeZone = UTC`, `search_path = public`, autocommit (`PQtransactionStatus == 'I'`), DDL outside transactions, unique per-run qualified table `public.pg19_l_<case>_<run_id> (id integer PRIMARY KEY, v text)`.
- **Private runtime configuration**: `PG19_CONFIG` points to a private absolute-path JSON file containing `reference_dsn`, `aster_dsn` (required for `tikv`), `mysql_host`, `mysql_port`, `mysql_database`, `client_path`, `evidence_dir`, `run_id`, `timeout_seconds`, `cleanup_timeout_seconds`. Raw DSNs and credentials are never printed or written unredacted.

## Case ID Mapping (Tasks 1–7)

| Task | Slug (`--case`) | `case_id` | Rust `#[test]` | Business Scope |
| --- | --- | --- | --- | --- |
| 1 | `insert_read` | `pg19_libpq_insert_read` | `pg_client19_libpq_test::pg19_libpq_insert_read` | Empty-table zero-row metadata, `PQexecParams` INSERT `(1, 'one')` (`INSERT 0 1`), PK hit & miss readback |
| 2 | `null_metadata` | `pg19_libpq_null_metadata` | `pg_client19_libpq_test::pg19_libpq_null_metadata` | `(2, NULL)` via C null pointer vs `''` vs `'NULL'`, zero-row & binary-mode column metadata (`PQfname`/`PQftype`/`PQfsize`/`PQfmod`/`PQfformat`/`PQftable`/`PQftablecol`), `PQgetisnull` + explicit `PQgetlength` |
| 3 | `update_delete` | `pg19_libpq_update_delete` | `pg_client19_libpq_test::pg19_libpq_update_delete` | Seed `(1,'one'),(2,NULL),(3,'remove')`, parameterized `UPDATE` to `'two'` and `''` (1 row each), `DELETE id=3`, non-existent `UPDATE`/`DELETE` (0 rows, no side effects) |
| 4 | `commit` | `pg19_libpq_commit` | `pg_client19_libpq_test::pg19_libpq_commit` | Single `PGconn` `BEGIN` (`I -> T`), INSERT `(3,'committed')`, in-txn readback, `COMMIT` (`T -> I`), post-commit readback without reconnect |
| 5 | `rollback` | `pg19_libpq_rollback` | `pg_client19_libpq_test::pg19_libpq_rollback` | Seed `(1,'two'),(2,''),(3,'committed')`, `BEGIN`, `UPDATE id=1` to `'rolled back'`, in-txn proof of write, `ROLLBACK` (`T -> I`) restoring all 3 rows |
| 6 | `error_recovery` | `pg19_libpq_error_recovery` | `pg_client19_libpq_test::pg19_libpq_error_recovery` | `BEGIN`, INSERT `id=4`, duplicate PK `id=1` (`23505`, `INERROR`), subsequent query (`25P02`, Sync does not rollback), `ROLLBACK` (`IDLE`, no `id=4`, 3 rows intact), bound query for `id=1` succeeds |
| 7 | `protocol_formats` | `pg19_libpq_protocol_formats` | `pg_client19_libpq_test::pg19_libpq_protocol_formats` | Continuous single-`PGconn` lifecycle `CREATE -> INSERT -> NULL -> 4 text/binary dirs (0,0)/(1,0)/(0,1)/(1,1) -> UPDATE -> COMMIT -> ROLLBACK -> ERROR -> RECOVER -> DELETE -> DROP -> CLOSE` across default, explicit `3.0` (`30000`), and strict forced `3.2` (`30002`, no fallback), plus strict `PQclear`/`PQfinish` handle accounting |

Additional focused unit tests in `pkg/server/pg_client19_libpq_test.rs` (no external DB required):
- `pg_client19_libpq_test::pg19_libpq_case_list_and_slugs_are_complete`
- `pg_client19_libpq_test::pg19_libpq_script_and_workflow_doc_exist`
- `pg_client19_libpq_test::pg19_libpq_command_construction`

## Exact `cargo test` Commands

All commands run from the repository root with a claimed Cargo slot (`CARGO_TARGET_DIR`) and `PG19_CONFIG` pointing to a real private JSON configuration file. Replace `PG19_BACKEND=local` with `PG19_BACKEND=tikv` (using a distinct `run_id` and evidence path) for RealTiKV validation.

```bash
# Task 1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_insert_read -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_insert_read -- --exact --nocapture --test-threads=1

# Task 2
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_null_metadata -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_null_metadata -- --exact --nocapture --test-threads=1

# Task 3
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_update_delete -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_update_delete -- --exact --nocapture --test-threads=1

# Task 4
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_commit -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_commit -- --exact --nocapture --test-threads=1

# Task 5
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_rollback -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_rollback -- --exact --nocapture --test-threads=1

# Task 6
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_error_recovery -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_error_recovery -- --exact --nocapture --test-threads=1

# Task 7
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_protocol_formats -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_libpq_test::pg19_libpq_protocol_formats -- --exact --nocapture --test-threads=1
```

## Redacted Evidence File Index

Each invocation writes its redacted evidence bundle under `<evidence_dir>/<run_id>/<case_id>/`:

| File | Producer | Contents (all DSNs/credentials redacted) |
| --- | --- | --- |
| `harness-config-redacted.json` | `Pg19Harness` | Frozen backend, `run_id`, `case_id`, timeouts, redacted DSNs, tool paths |
| `environment.json` | `pg19_libpq.py` | `PQlibVersion`, libpq CDLL path & SHA-256, Python/OS version, PG 18.6 reference & AsterSQL `server_version`/`server_version_num`/`version()`, encoding/timezone/search_path/isolation, dynamic `table_oid_map`, protocol mode versions |
| `reference.jsonl` | `pg19_libpq.py` | Ordered per-step inputs, parameter types/formats/null flags, column metadata, rows (text + hex + cell lengths), SQLSTATE, `I`/`T`/`E`, command tags & tuple counts from PG 18.6 |
| `aster.jsonl` | `pg19_libpq.py` | Matching per-step observations from AsterSQL |
| `cleanup.json` | `pg19_libpq.py` | Per-side `ROLLBACK`, `DROP TABLE` (and admin fallback if used), `PQfinish` state, exact `PGresult`/`PGconn` allocate-vs-free counters |
| `summary.json` | `pg19_libpq.py` | `case_id`, `passed`, `cleanup_ok`, `discovered`, `executed`, `effective`, `failed`, `exceptions`, `timeouts`, `skipped`, `assertions`, `table_oid_map`, SHA-256 digests of evidence files |
| `mysql-health.json` | `Pg19Harness` | Same-server MySQL `before`/`during`/`after` real `SELECT` and `COM_PING` probe outcomes |
| `child-exit.json` | `Pg19Harness` | Client process spawn/timeout/exit code and stdout/stderr byte counts |
| `rust-cleanup.json` | `Pg19Harness` | Local DB drop, listener port closure, and PG active/socket/worker resource counts before/after close |

## Explicit Boundaries, Limitations, and Verification Status

- **Verification status**: Implementation completed under the `do-task-plans-speed` protocol; **all Cargo builds, Rust unit tests, `local`/`tikv` real-client runs, `make lint`, and `git diff --check` are deferred to unified regression**. No runtime pass claims are made in this document until unified regression executes and records real evidence.
- **Module registration**: `pkg/server/lib.rs` registration of `pg_client19_libpq_test` is managed by the coordinator/unified integration step.
- **Auth & storage scope**: `local` uses `CreateAnalyzeSession` test storage with `InsecureRootOnly`; TLS/SCRAM and distributed storage correctness require dedicated `tikv` and TLS/SCRAM configurations.
- **Dynamic OIDs**: `PQftable` OIDs are dynamically allocated per server and are verified via per-side identity mapping (`table_oid_map`) and matching `PQftablecol` attributes rather than asserting raw OID equality across endpoints.
- **No performance claims**: Functional correctness and lifecycle cleanup only; throughput and latency are out of scope.
