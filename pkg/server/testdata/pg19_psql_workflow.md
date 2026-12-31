# PG19 `psql` Client End-to-End Workflow (Tasks 8–11)

This document records the fixed `psql` 18.0 client configuration, CLI flags, SQL fixtures, exact `cargo test` commands, redacted evidence layout, and current verification limitations for PG19 Tasks 8–11.

## Target Client & Environment Contract

- **Client**: real external `psql` executable (target `psql` 18.0; resolved from `PG19_CONFIG.client_path` or `PATH`; missing client or unreachable PostgreSQL 18.6 reference fails closed without skipping).
- **Reference server**: real PostgreSQL 18.6 (`reference_dsn` in `PG19_CONFIG`). Non-18.6 18.x (e.g. 18.4) is flagged in `environment.json` as diagnostic only and does not substitute for PG 18.6.
- **AsterSQL backend**:
  - `PG19_BACKEND=local`: ephemeral in-process AsterSQL server (`CreateAnalyzeSession test storage`, `InsecureRootOnly` authentication) with per-run database and same-server MySQL before/during/after health probes.
  - `PG19_BACKEND=tikv`: connects strictly to the configured isolated RealTiKV service (`aster_dsn`, `mysql_host`, `mysql_port`) without falling back to `local`.
- **Environment isolation**:
  - Rust invokes `python3 -E pkg/server/testdata/pg19_psql.py --case <slug>` with `LC_ALL=C`.
  - `pg19_psql.py` strips all inherited `PG*` variables and `PSQLRC` / `PSQL_EDITOR` / `PSQL_PAGER` / `PAGER` / `PSQL_HISTORY`, and sets `LC_ALL=C`, `LANG=C`, `TZ=UTC`, `PSQL_HISTORY=/dev/null` (plus `TERM=dumb` for the PTY interactive session).
  - Raw `PG19_CONFIG` contents, DSNs, and credentials are never printed or persisted into evidence.
- **Fixed `psql` flags** (never uses `-1` / `--single-transaction` around DDL):
  ```text
  -X -w -v ON_ERROR_STOP=1 -v ON_ERROR_ROLLBACK=off -v AUTOCOMMIT=on -v VERBOSITY=verbose -P pager=off -P format=unaligned -P null='<SQL_NULL>'
  ```
  - Non-interactive script cases (`normal`, `error_exit`, `disconnect` abrupt sub-phase) append `-f <rendered_script>`.
  - Interactive case (`interactive`) attaches a real PTY (`pty.openpty()`) and sends statements line-by-line (never `-f`), adding `-v PROMPT1='PG19_PROMPT[%x]> '` and `-v PROMPT2='PG19_CONT[%x]> '` for response-driven prompt & transaction-state (`I`/`T`/`E`) barriers.

## SQL Fixture Inventory

| Task | Case ID | Slug | Fixture Path | Execution Mode |
| --- | --- | --- | --- | --- |
| Task 8 | `pg19_psql_normal` | `normal` | `pkg/server/testdata/pg19_psql_normal.sql` | Non-interactive `-f` script with `AF_UNIX` response-driven outer barriers (`after_rollback`, `after_commit`) before `DROP TABLE` |
| Task 9 | `pg19_psql_error_exit` | `error_exit` | `pkg/server/testdata/pg19_psql_error_exit.sql` | Non-interactive `-f` script; asserts exit code `3`, SQLSTATE `23505`, exact script line number, no post-error execution, observer sees only `(1, 'base')` |
| Task 10 | `pg19_psql_disconnect` | `disconnect` | `pkg/server/testdata/pg19_psql_disconnect.sql` | Dedicated child `psql` with `AF_UNIX` in-txn barrier; separately validates both `clean_stdin_close` (EOF exit 0) and `abrupt_termination` (`SIGKILL` of child process group only) |
| Task 11 | `pg19_psql_interactive` | `interactive` | `pkg/server/testdata/pg19_psql_interactive.sql` | Real PTY (`pty.openpty()`) line-by-line normal equivalent flow + interactive `ON_ERROR_STOP=1` duplicate PK error staying at `E` prompt (not exiting 3) + same-session `ROLLBACK` + recovery `SELECT` + `\q` |

## Exact `cargo test` Commands

Set `PG19_CONFIG` to a private absolute-path JSON file (mode `0600`) and run from the repository root with a claimed Rust build slot (`CARGO_TARGET_DIR`):

### Task 8 (`pg19_psql_normal`)
```bash
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_normal -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_normal -- --exact --nocapture --test-threads=1
```

### Task 9 (`pg19_psql_error_exit`)
```bash
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_error_exit -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_error_exit -- --exact --nocapture --test-threads=1
```

### Task 10 (`pg19_psql_disconnect`)
```bash
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_disconnect -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_disconnect -- --exact --nocapture --test-threads=1
```

### Task 11 (`pg19_psql_interactive`)
```bash
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_interactive -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv  cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_interactive -- --exact --nocapture --test-threads=1
```

### Focused Rust Metadata & Fixture Unit Tests (No External DB Required)
```bash
cargo test --locked -p astersql-server --lib pg_client19_psql_test::pg19_psql_unit_ -- --nocapture
```

## Redacted Evidence Index

Each execution writes per-run artifacts under `<evidence_dir>/<run_id>/<case_id>/`:

- `harness-config-redacted.json`: redacted `Pg19Harness` configuration snapshot (DSNs scrubbed).
- `environment.json`: resolved `psql` binary path, SHA-256, `psql --version`, linked `libpq` (`otool -L` / `ldd`) paths and hashes, SQL fixture SHA-256, and probed `reference` / `aster` endpoint metadata.
- `reference.jsonl`: per-step PostgreSQL 18.6 stdout, stderr, exit code, signal, SQLSTATE, command tags, barrier/observer results, and interactive transaction states (`I`/`T`/`E`).
- `aster.jsonl`: matching per-step AsterSQL observations.
- `cleanup.json`: independent admin `DROP TABLE IF EXISTS` results, table-absence checks (`42P01`), temp-dir removal verification, and separated `primary_error` / `cleanup_error`.
- `summary.json`: aggregated counts (`discovered`, `executed`, `effective`, `failed`, `exceptions`, `timeouts`, `skipped`, `assertions`, `passed`, `cleanup_ok`, plus `sub_outcomes` for `disconnect`).
- `mysql-health.json`, `child-exit.json`, `rust-cleanup.json`: written by `Pg19Harness` covering same-server MySQL before/during/after probes, child process status, and local server/port/PG resource-count cleanup.

## Limitations & Current Status

- **Verification status**: Implementation created under the `do-task-plans-speed` protocol; Cargo compilation, Rust unit tests, `local` / `tikv` live runs against PostgreSQL 18.6 + `psql` 18.0, `cargo fmt --all`, and `make lint` are deferred to the unified regression stage.
- **Module registration**: `pkg/server/lib.rs` registration of `pg_client19_psql_test` is managed by the coordinator during unified integration.
- **Wire-level fields**: `psql` CLI does not directly expose raw PostgreSQL wire protocol OIDs/formats; unavailable wire fields are recorded explicitly as `"uncollected"` rather than defaulted equal.
- **Scope**: `local` backend uses `CreateAnalyzeSession` test storage and `InsecureRootOnly` authentication and does not prove RealTiKV distributed storage or TLS/SCRAM production auth. Interactive coverage proves only the enumerated statement sequence in `pg19_psql_interactive.sql`.
