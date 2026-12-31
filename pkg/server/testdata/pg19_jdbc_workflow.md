# PG19 JDBC Real-Client Workflow (`pgJDBC 42.7.13`, Tasks 12–17)

## 1. Fixed Client & Runtime Configuration

- **Driver**: `pgJDBC 42.7.13` (single `.jar` passed via `PG19_CONFIG.driver_path` and `--class-path`; fail-closed if missing, non-regular, non-`.jar`, wildcard, or multi-jar classpath).
- **Java Launcher**: Single-file Java 17+ source execution (`<java> --class-path <single-pgjdbc-jar> pkg/server/testdata/pg19_jdbc/Pg19Workflow.java --case <slug>`), independent of legacy `JDBC_WORKFLOW`.
- **Session Defaults**: `UTF8`, `SET TIME ZONE 'UTC'`, `SET search_path TO public`, per-run isolated table `public.pg19_j_<case>_<run_id>` (DDL outside transaction).
- **Frozen Provenance** (recorded in `environment.json` before execution):
  - JRE build & vendor (`java.version`, `java.runtime.version`, `java.vm.version`, `java.vm.name`, `java.vendor`, `java.runtime.name`).
  - Loaded pgJDBC jar absolute path, SHA-256 digest, `DatabaseMetaData.getDriverVersion()`, and match verification against `driver_path`.
  - PostgreSQL 18.6 reference & AsterSQL `server_version`, `version()`, encodings, `TimeZone`, `search_path`, `transaction_isolation`, and dynamic per-endpoint table OIDs.

## 2. Connection Property Matrix

Fixed properties enforced on every connection:

| Property | Fixed Value |
| --- | --- |
| `preferQueryMode` | `extended` |
| `stringtype` | `unspecified` |
| `sslmode` | `disable` |
| `gssEncMode` | `disable` |
| `connectTimeout` | `5` |
| `socketTimeout` | `10` |
| `ApplicationName` | `pg19_jdbc_<case_slug>` |

Scope-specific `prepareThreshold` / `binaryTransfer` matrix:

| Cases | `config_label` | `prepareThreshold` | `binaryTransfer` | Notes |
| --- | --- | --- | --- | --- |
| Tasks 12–16 (`insert_null`, `update_delete`, `commit`, `rollback`, `error_recovery`) | `baseline_p1_b0` | `1` | `false` | Baseline only; results do **not** generalize to `binaryTransfer=true`. |
| Task 17 (`threshold`) | `matrix_p0_b0` | `0` | `false` | Never uses server-prepared statements; 7 repeated SELECTs + 12–16 closure. |
| Task 17 (`threshold`) | `matrix_p0_b1` | `0` | `true` | Text/binary negotiation under threshold=0 + 12–16 closure. |
| Task 17 (`threshold`) | `matrix_p1_b0` | `1` | `false` | Server-prepared from 1st execution (text) + 12–16 closure. |
| Task 17 (`threshold`) | `matrix_p1_b1` | `1` | `true` | Server-prepared from 1st execution (binary-capable) + 12–16 closure. |
| Task 17 (`threshold`) | `matrix_p5_b0` | `5` | `false` | Crosses server-prepare threshold at execution 5 (7 runs total) + 12–16 closure. |
| Task 17 (`threshold`) | `matrix_p5_b1` | `5` | `true` | Crosses server-prepare threshold at execution 5 with binary transfer + 12–16 closure. |

## 3. Case Mapping & Exact Commands

All commands run from repository root with `PG19_CONFIG` pointing to a private (`0600`) absolute-path JSON file containing `reference_dsn`, `driver_path`, `evidence_dir`, `run_id`, `timeout_seconds`, `cleanup_timeout_seconds` (plus `aster_dsn`, `mysql_host`, `mysql_port` for `PG19_BACKEND=tikv`).

| Task | `case_slug` | `case_id` | Rust Test Symbol |
| --- | --- | --- | --- |
| 12 | `insert_null` | `pg19_jdbc_insert_null` | `pg_client19_jdbc_test::pg19_jdbc_insert_null` |
| 13 | `update_delete` | `pg19_jdbc_update_delete` | `pg_client19_jdbc_test::pg19_jdbc_update_delete` |
| 14 | `commit` | `pg19_jdbc_commit` | `pg_client19_jdbc_test::pg19_jdbc_commit` |
| 15 | `rollback` | `pg19_jdbc_rollback` | `pg_client19_jdbc_test::pg19_jdbc_rollback` |
| 16 | `error_recovery` | `pg19_jdbc_error_recovery` | `pg_client19_jdbc_test::pg19_jdbc_error_recovery` |
| 17 | `threshold` | `pg19_jdbc_threshold` | `pg_client19_jdbc_test::pg19_jdbc_threshold` |

### Local Storage Verification (`PG19_BACKEND=local`)

```bash
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_insert_null -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_update_delete -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_commit -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_rollback -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_error_recovery -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_threshold -- --exact --nocapture --test-threads=1
```

### RealTiKV Verification (`PG19_BACKEND=tikv`)

```bash
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_insert_null -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_update_delete -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_commit -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_rollback -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_error_recovery -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_threshold -- --exact --nocapture --test-threads=1
```

### Offline Harness Unit Tests

```bash
cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_case_slugs_and_workflow_source_exist -- --exact --nocapture
cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_driver_jar_validation_fails_closed -- --exact --nocapture
cargo test --locked -p astersql-server --lib pg_client19_jdbc_test::pg19_jdbc_command_construction -- --exact --nocapture
```

## 4. Redacted Evidence Index

Each execution writes redacted evidence under `<evidence_dir>/<run_id>/<case_id>/` (raw DSNs and passwords are never printed or persisted):

- `environment.json`: JRE build/vendor, pgJDBC jar path & SHA-256, `DatabaseMetaData.getDriverVersion()`, PG 18.6 reference & AsterSQL server versions, session parameters, configuration matrix, and dynamic per-endpoint table OIDs.
- `reference.jsonl`: Per-step PG 18.6 reference SQL sequence, bound parameters, actual `BaseConnection.getTransactionState()` (`I`/`T`/`E`), `PGStatement.isUseServerPrepare()`, decoded values & immediate `wasNull()`, `PreparedStatement.getMetaData()` & `ResultSetMetaData` (including `PGResultSetMetaData.getFormat()`), full `SQLException` chain + `ServerErrorMessage`, and `org.postgresql` `FINEST` wire protocol phases (or `"未采集"` when not exposed).
- `aster.jsonl`: Same per-step structured evidence for AsterSQL.
- `cleanup.json`: Per-endpoint `finally` cleanup results (transaction rollback from `T`/`E`, per-run `DROP TABLE` + `42P01` absence verification, dead-connection admin fallback, and preserved primary error).
- `summary.json`: `Pg19Harness::validate_summary_value` contract summary (`case_id`, `passed`, `cleanup_ok`, `discovered`, `executed`, `effective`, `failed`, `exceptions`, `timeouts`, `skipped`, `assertions`, per-config breakdown).
- `harness-config-redacted.json`, `mysql-health.json`, `child-exit.json`, `rust-cleanup.json`: Produced by `Pg19Harness` (same-server MySQL before/during/after SELECT + `COM_PING`, listener & PG resource count drain).

## 5. Limitations & Verification Status

- **Verification Deferred**: Implemented under `do-task-plans-speed`; compilation, offline unit tests, and live `local` / `tikv` + PG 18.6 end-to-end runs are deferred to unified regression. No live execution evidence or commit SHA is claimed yet.
- **Wire OID / Typmod Exposure**: Standard `ResultSetMetaData` does not expose PostgreSQL wire OID or `typmod` (protected in pgJDBC); JDBC type codes are strictly never substituted for wire OIDs, and unexposed wire fields are explicitly recorded as `"未采集"`.
- **Binary Transfer Scope**: Baseline cases 12–16 run strictly with `prepareThreshold=1, binaryTransfer=false`; `binaryTransfer=true` and `prepareThreshold={0,1,5}` transitions are verified exclusively by Task 17 (`pg19_jdbc_threshold`).
- **Authentication Scope**: Local mode uses `InsecureRootOnly` test storage; TLS/SCRAM production auth coverage is tracked separately and not duplicated here.
