# PG19 DataGrip Real-Client Workflow (Tasks 18–20)

This document defines the fixed configuration, UI evidence handshake protocol, three-layer fault localization rules, exact test commands, and known limitations for the PG19 DataGrip real-client acceptance suite.

## 1. Fixed Target Configuration

All runs freeze actual provenance into `environment.json` before executing DDL:

| Field | Frozen Target | Notes |
| --- | --- | --- |
| IDE | **DataGrip 2025.1.3** | Build `251.26094.87` (`DB-251.26094.87`) |
| JDBC Driver | **pgJDBC 42.7.13** (`JDBC4.2`) | Reference SHA-256: `6e0e4cc2d8cae902084f8a2b18728b073a6fd9d1f87c9d8bff8f298c18185b93` |
| Reference Database | **PostgreSQL 18.6** | `server_version_num = 180006`; PG 18.4 is diagnostic-only and rejected as a substitute |
| OS / JRE | Recorded dynamically | Captured from host OS + `runtime_path` (`java -version`) |
| Schema Filter | `public` | Configurable via `datagrip_schema_filter` |
| Auto-Sync | `false` (manual refresh per step) | Configurable via `datagrip_auto_sync`; ensures intermediate captures are never collapsed |
| Initial Cache State | Fresh isolated datasource | No preloaded table `T` before step `initial` |
| pgJDBC Transport | `prepareThreshold=5`, `binaryTransfer=true` | Configurable via `jdbc_prepare_threshold` / `jdbc_binary_transfer` |
| Session Defaults | `UTF8`, `UTC`, `search_path=public`, autocommit, `read committed` | DDL always runs outside explicit transactions |

### Private `PG19_CONFIG` JSON Contract

`PG19_CONFIG` must point to a private (`0600`) absolute-path JSON file (credentials/DSNs are never printed or written unredacted to logs or artifacts):

- Required base fields: `reference_dsn`, `evidence_dir` (absolute), `run_id` (`[A-Za-z0-9_-]{1,64}`), `timeout_seconds`, `cleanup_timeout_seconds`.
- Required in `PG19_BACKEND=tikv` mode: `aster_dsn`, `mysql_host`, `mysql_port` (optional `mysql_database`). Never silently falls back to `local`.
- Optional provenance & DataGrip fields:
  - `client_path`: path to DataGrip 2025.1.3 application/binary.
  - `driver_path`: path to `postgresql-42.7.13.jar` (hashed with SHA-256 into `environment.json`).
  - `runtime_path`: path to JRE/JBR home or `java` binary.
  - `libpq_path`: explicit `libpq` shared library path (otherwise auto-discovered).
  - `datagrip_marker_path`: override path for the UI completion marker (defaults to `<case_evidence_dir>/datagrip_ui_done.json`).
  - `datagrip_step_handshake`: boolean (default `true`) enabling step-by-step gate files before each DDL transition.
  - `datagrip_ui_wait_seconds`: optional cap on UI wait time inside `timeout_seconds`.
  - `datagrip_schema_filter`, `datagrip_auto_sync`, `datagrip_cache_state`, `jdbc_prepare_threshold`, `jdbc_binary_transfer`.

## 2. Scenarios & Case IDs

Every scenario prepares a fresh isolated per-run table `public.<table_name>`:

```sql
CREATE TABLE public.<table_name> (
    id integer PRIMARY KEY,
    note varchar(30) DEFAULT 'ready',
    CONSTRAINT <table_name>_uq UNIQUE (note, id)
)
```

| Task | Rust Test Function | Case ID | Case Slug | Required Steps & Refresh Captures |
| --- | --- | --- | --- | --- |
| 18 | `pg_client19_datagrip_test::pg19_datagrip_add_column` | `pg19_datagrip_add_column` | `add_column` | `initial` -> `ADD COLUMN extra integer` -> `post_add` |
| 19 | `pg_client19_datagrip_test::pg19_datagrip_rename_column` | `pg19_datagrip_rename_column` | `rename_column` | `initial` -> `ADD COLUMN extra integer` -> `post_add` -> `RENAME COLUMN note TO label` -> `post_rename` |
| 20 | `pg_client19_datagrip_test::pg19_datagrip_index_identity` | `pg19_datagrip_index_identity` | `index_identity` | Same 2-DDL sequence + PK `(id)` & composite UNIQUE/index `(label, id)` order, `reloid`/`attnum` mapping, and datasource restoration/removal |

## 3. UI Evidence Marker Protocol & JSON Schema

The Python harness (`pkg/server/testdata/pg19_datagrip.py`) **never** auto-claims UI success. It orchestrates DDL, Layer 1 metadata queries, and Layer 2 DataGrip catalog introspection queries, and coordinates with an external real UI automation tool or human operator via files in `<case_evidence_dir>`:

1. **Ready Handshake Descriptor (`datagrip_ui_session.json`)**:
   Written by `pg19_datagrip.py` with redacted `aster_target` (`host`, `port`, `database`, `user`, `sslmode`), `reference_target`, `table` (`schema`, `name`, `unique_constraint_name`), `required_steps`, `current_step`, `next_ddl`, `step_ack_path`, and `marker_path`.
2. **Optional Step Gate Ack (`datagrip_step_<step>_done.json`)**:
   When `datagrip_step_handshake=true`, after DataGrip connects and captures step `initial` (or `post_add`), the UI operator writes any non-empty JSON (e.g. `{"step": "initial", "captured": true}`) to `step_ack_path` so the harness executes the next DDL on an independent DDL connection while the same DataGrip session stays open.
3. **Final UI Completion Marker (`datagrip_ui_done.json` or `datagrip_marker_path`)**:
   Written once all required steps have been captured in the **same DataGrip IDE session** (without restarting the IDE, clearing caches, or recreating the datasource):

```json
{
  "case_id": "pg19_datagrip_index_identity",
  "run_id": "run_20261230_01",
  "datagrip_provenance": {
    "ide_version": "2025.1.3",
    "ide_build": "251.26094.87",
    "jdbc_driver_version": "42.7.13",
    "same_ide_session": true,
    "restarted_ide": false,
    "cleared_cache": false,
    "recreated_datasource": false
  },
  "steps": {
    "initial": {
      "captured_at": "2026-12-30T12:00:00Z",
      "refresh_action": "initial_introspect",
      "object_path": "pg19-ds/pg19_datagrip_.../public/tables/pg19_dg_idx_...",
      "screenshot_path": "ui_01_initial.png",
      "ax_tree_path": "ui_01_initial.ax.json",
      "observed_columns": [
        {"name": "id", "type": "integer", "default": null, "nullable": false},
        {"name": "note", "type": "varchar(30)", "default": "'ready'::character varying", "nullable": true}
      ],
      "observed_keys": [
        {"name": "pg19_dg_idx_..._pkey", "kind": "primary", "columns": ["id"]},
        {"name": "pg19_dg_idx_..._uq", "kind": "unique", "columns": ["note", "id"]}
      ],
      "observed_indexes": [
        {"name": "pg19_dg_idx_..._pkey", "primary": true, "unique": true, "columns": ["id"]},
        {"name": "pg19_dg_idx_..._uq", "primary": false, "unique": true, "columns": ["note", "id"]}
      ]
    },
    "post_add": {
      "captured_at": "2026-12-30T12:00:15Z",
      "refresh_action": "database_explorer_refresh",
      "object_path": "pg19-ds/pg19_datagrip_.../public/tables/pg19_dg_idx_...",
      "screenshot_path": "ui_02_post_add.png",
      "ax_tree_path": "ui_02_post_add.ax.json",
      "observed_columns": [
        {"name": "id", "type": "integer", "default": null, "nullable": false},
        {"name": "note", "type": "varchar(30)", "default": "'ready'::character varying", "nullable": true},
        {"name": "extra", "type": "integer", "default": null, "nullable": true}
      ],
      "observed_keys": [
        {"name": "pg19_dg_idx_..._pkey", "kind": "primary", "columns": ["id"]},
        {"name": "pg19_dg_idx_..._uq", "kind": "unique", "columns": ["note", "id"]}
      ],
      "observed_indexes": [
        {"name": "pg19_dg_idx_..._pkey", "primary": true, "unique": true, "columns": ["id"]},
        {"name": "pg19_dg_idx_..._uq", "primary": false, "unique": true, "columns": ["note", "id"]}
      ]
    },
    "post_rename": {
      "captured_at": "2026-12-30T12:00:30Z",
      "refresh_action": "database_explorer_refresh",
      "object_path": "pg19-ds/pg19_datagrip_.../public/tables/pg19_dg_idx_...",
      "screenshot_path": "ui_03_post_rename.png",
      "ax_tree_path": "ui_03_post_rename.ax.json",
      "observed_columns": [
        {"name": "id", "type": "integer", "default": null, "nullable": false},
        {"name": "label", "type": "varchar(30)", "default": "'ready'::character varying", "nullable": true},
        {"name": "extra", "type": "integer", "default": null, "nullable": true}
      ],
      "observed_keys": [
        {"name": "pg19_dg_idx_..._pkey", "kind": "primary", "columns": ["id"]},
        {"name": "pg19_dg_idx_..._uq", "kind": "unique", "columns": ["label", "id"]}
      ],
      "observed_indexes": [
        {"name": "pg19_dg_idx_..._pkey", "primary": true, "unique": true, "columns": ["id"]},
        {"name": "pg19_dg_idx_..._uq", "primary": false, "unique": true, "columns": ["label", "id"]}
      ]
    }
  },
  "datasource_cleanup": {
    "config_restored": true,
    "datasource_removed": true
  }
}
```

Mandatory marker invariants:
- `screenshot_path` and `ax_tree_path` must point to existing non-empty files (relative paths resolve against `<case_evidence_dir>`) and MUST be distinct across every step (retaining only the final screenshot is rejected).
- `object_path` must include `public` and `<table_name>`.
- `same_ide_session` must be `true`, and `restarted_ide`, `cleared_cache`, `recreated_datasource` must all be `false`.
- For `index_identity`, `datasource_cleanup.config_restored` and `datasource_cleanup.datasource_removed` must both be `true`.

## 4. Three-Layer Fault Localization Rules

`ui-correlation.json` and `summary.json` attribute failures strictly in layer order:

1. **`metadata_layer`**: Committed true metadata (`information_schema.columns`, `table_constraints`, `key_column_usage`) on AsterSQL fails expectations or disagrees with PG 18.6 reference.
2. **`catalog_layer`**: Layer 1 passed, but authentic DataGrip catalog introspection queries (`pg_class`, `pg_attribute`, `pg_attrdef`, `pg_index`, `pg_constraint`, `unnest(indkey) with ordinality`) fail logical identity checks (`reloid` stability, `attnum` mapping, `atttypmod`, `format_type`, `pg_get_expr`, PK/composite UNIQUE `conkey`/`indkey` column order). Dynamic OIDs are mapped by logical identity per endpoint and never compared for raw numeric equality across AsterSQL vs PG 18.6.
3. **`ui_evidence_missing_blocked`**: Layers 1 and 2 passed, but the real DataGrip UI completion marker is absent, timed out, incomplete, missing intermediate step captures, references missing/empty/reused screenshot or AX tree files, violates the same-IDE-session rule, or (for `index_identity`) omits datasource restoration proof. Always fails closed (`passed=false`, `ui_evidence_verified=false`).
4. **`ui_cache_or_registration_layer`**: Layers 1 and 2 passed and structurally complete real UI evidence was captured in one DataGrip session, but the DataGrip UI tree still shows stale columns (e.g. missing `extra`, lingering `note`), drops `varchar(30)`/default `'ready'`, or reports wrong/stale key or index column order.
5. **`none`**: All three layers agree, `ui_evidence_verified=true`, and `cleanup_ok=true`.

## 5. Exact Test Commands

All Cargo commands must run from the repository root with an acquired `target/rust-slot-N` (`CARGO_TARGET_DIR`) and a real private `PG19_CONFIG` JSON file:

### Task 18 — `add_column`
```bash
PG19_BACKEND=local PG19_CONFIG=/abs/path/to/pg19_local.json \
  cargo test --locked -p astersql-server --lib \
  pg_client19_datagrip_test::pg19_datagrip_add_column -- --exact --nocapture --test-threads=1

PG19_BACKEND=tikv PG19_CONFIG=/abs/path/to/pg19_tikv.json \
  cargo test --locked -p astersql-server --lib \
  pg_client19_datagrip_test::pg19_datagrip_add_column -- --exact --nocapture --test-threads=1
```

### Task 19 — `rename_column`
```bash
PG19_BACKEND=local PG19_CONFIG=/abs/path/to/pg19_local.json \
  cargo test --locked -p astersql-server --lib \
  pg_client19_datagrip_test::pg19_datagrip_rename_column -- --exact --nocapture --test-threads=1

PG19_BACKEND=tikv PG19_CONFIG=/abs/path/to/pg19_tikv.json \
  cargo test --locked -p astersql-server --lib \
  pg_client19_datagrip_test::pg19_datagrip_rename_column -- --exact --nocapture --test-threads=1
```

### Task 20 — `index_identity`
```bash
PG19_BACKEND=local PG19_CONFIG=/abs/path/to/pg19_local.json \
  cargo test --locked -p astersql-server --lib \
  pg_client19_datagrip_test::pg19_datagrip_index_identity -- --exact --nocapture --test-threads=1

PG19_BACKEND=tikv PG19_CONFIG=/abs/path/to/pg19_tikv.json \
  cargo test --locked -p astersql-server --lib \
  pg_client19_datagrip_test::pg19_datagrip_index_identity -- --exact --nocapture --test-threads=1
```

### Offline Contract Unit Tests (no external DB/IDE required)
```bash
cargo test --locked -p astersql-server --lib pg_client19_datagrip_test::pg19_datagrip_unit_ -- --nocapture
```

## 6. Evidence Artifact Index

Each run writes sanitized artifacts under `<evidence_dir>/<run_id>/<case_id>/`:

- `harness-config-redacted.json` — redacted harness config from `Pg19Harness`.
- `environment.json` — frozen DataGrip 2025.1.3 / JDBC 42.7.13 / OS / JRE / PG 18.6 & AsterSQL server identity.
- `aster.jsonl` & `reference.jsonl` — per-SQL wire/result observations (SQL order, param OIDs/formats, NULL flags, fields, text & hex rows, SQLSTATE, `I`/`T`/`E`, command tags).
- `datagrip_ui_session.json` — redacted target & step handshake descriptor for the UI operator/tool.
- `ui-correlation.json` — complete Layer 1 / Layer 2 / Layer 3 correlation, per-endpoint logical OID mapping, artifact SHA-256 digests, and fault attribution.
- `cleanup.json` & `rust-cleanup.json` — independent admin `DROP TABLE` + table disappearance checks + local listener/resource drain checks.
- `mysql-health.json` — same-server MySQL before/during/after `SELECT` + `COM_PING` probes.
- `child-exit.json` & `summary.json` — exit status, assertion counts, `ui_evidence_verified`, `fault_layer`, and evidence SHA-256 index.

## 7. Limitations & Historical Regression Notes

- **Deferred verification**: Files were authored under the `do-task-plans-speed` protocol; Cargo compilation, Rust unit tests, `cargo fmt`, `make lint`, and live `local`/`tikv` + DataGrip UI runs are deferred to unified regression.
- **No synthetic UI pass**: Without a real DataGrip 2025.1.3 UI operator/automation producing valid screenshots, AX tree dumps, and `datagrip_ui_done.json`, all three E2E tests intentionally fail closed as `ui_evidence_missing_blocked`.
- **Historical RealTiKV Explorer cache regression**: Prior RealTiKV + IDE Explorer observations showed that even after DDL commits durably at the storage/metadata layer, stale catalog row versions (`xmin`) or incremental introspection cache keys can cause DataGrip's Database Explorer to retain pre-DDL column/index nodes until a full cache wipe. This is why `local` (`CreateAnalyzeSession` + `InsecureRootOnly`) passes never prove RealTiKV behavior, why IDE restart/cache-clear/datasource-recreation are strictly forbidden during a run, and why both intermediate (`post_add`) and final (`post_rename`) captures must be archived independently.
- **Performance**: These tests verify functional correctness, catalog/UI parity, and cleanup hygiene only; no performance claims are made.
