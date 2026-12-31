# Copyright 2026 AsterSQL.
"""Task 21: VERSION() build-identity contract and cross-dialect plan-cache isolation.

Verifies over real dual-entry TCP listeners (system libpq + RawPgWire + real MySQL wire):
- Same-server identity across independent PG connections A, B (distinct backend_pid) and
  MySQL connections M1, M2 (distinct connection_id), correlating server_pid, git_sha,
  PG startup ParameterStatus `server_version` / `server_version_num`, and MySQL handshake
  `server_version`.
- Unique DB D (`t`: [(1, 10)]) and sentinel DB E (`t`: [(1, 90)]) with bidirectional RW
  mapping proof (`public.t` == `D.t`, `table_oid > 0`, `E.t` untouched), explicit
  `READ COMMITTED` & MySQL `autocommit=1`, no user routine shadowing `version`, and full
  before/after role/privilege/settings/data snapshots.
- Cold Simple Q / COM_QUERY / WHERE false / Prepared paths across libpq `default`/`3.0`/`3.2`
  and RawPgWire `3.0`/`3.2`:
  * PG `version()` / `pg_catalog.version()` returns non-NULL `text` (`oid=25`, `size=-1`,
    `mod=-1`, `table=0`, `attribute=0`), exact match to `PG20_EXPECTED_PG_VERSION` (must be
    non-empty), contains AsterSQL compatibility & build identity, never equals MySQL handshake
    or impersonates upstream reference PG.
  * MySQL `version()` / `VERSION()` returns non-NULL `MYSQL_TYPE_VAR_STRING(253)` with full
    11-field `ColumnDefinition41`, exact match to MySQL handshake & `PG20_EXPECTED_MYSQL_VERSION`
    (must be non-empty), never contains PG identity marker or equals PG `version()`.
- Bidirectional cross-connection interleaving (`P->M->P` & `M->P->M`) with identical SQL
  `SELECT version() AS v` (`ver_shared`, zero params, text & binary formats) plus parameterized
  rebind controls (`SELECT version() AS v, $1::int4 AS p` / `SELECT version() AS v, ? AS p`
  rebinding `1 -> NULL -> 2`), distinguishing prepared object reuse from actual plan-cache hits
  (`@@last_plan_from_cache` + `SHOW WARNINGS` on MySQL; explicit non-exposure note on PG).
- Fresh reconnect verification on both entries after heavy interleaving.
- Arity error boundary & recovery on both dialects:
  * PG `version(1::int4)`, `version(NULL::text)`, `pg_catalog.version(1::int4)` across Simple,
    Extended `PQprepare`, RawPgWire `3.0`/`3.2`, and explicit `BEGIN -> 42883 -> E -> 25P02 ->
    ROLLBACK -> I` without poisoning peer connections or prepared caches.
  * MySQL `VERSION(1)` and `VERSION(NULL)` across `COM_QUERY`, `COM_STMT_PREPARE`, and explicit
    transaction -> `1582 / 42000`, zero columns/rows, immediate recovery on both entries.
- Dual-connection PG 18 & MySQL 8 reference replay comparing semantic & wire-format contracts
  (never requiring verbatim build-string equality), plus independent post-run cleanup checks.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import signal
import struct
import sys
from typing import Any
from urllib.parse import urlparse

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_NOT_NULL_FLAG,
    MYSQL_TYPE_LONG,
    MYSQL_TYPE_VAR_STRING,
    OID_INT4,
    OID_TEXT,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    RawPgWire,
    build_bind,
    build_close,
    build_describe,
    build_execute,
    build_parse,
    mysql_col_meta,
    parse_coexist_args,
    parse_data_row,
    parse_error_fields,
    parse_param_desc,
    parse_row_desc,
    pg_field_meta,
)

TASK_ID = "pg20_21_version"
CAPABILITY = "FUNC-SYS-IDENTITY"
PG_IDENTITY_MARKER = "PostgreSQL 18.0 (AsterSQL)"
SHARED_SQL = "SELECT version() AS v"
PG_REBIND_SQL = "SELECT version() AS v, $1::int4 AS p"
MYSQL_REBIND_SQL = "SELECT version() AS v, ? AS p"

PG_FIELD_KEYS: tuple[str, ...] = (
    "name",
    "oid",
    "size",
    "mod",
    "format",
    "table",
    "attribute",
)


def _assert_pg_text_field(
    h: CoexistHarness,
    field: dict[str, Any],
    *,
    expected_format: int = 0,
    expected_name: str = "v",
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(field["name"] == expected_name, f"{prefix}PG field name mismatch: {field}")
    h.check(field["oid"] == OID_TEXT, f"{prefix}PG version() OID must be text(25): {field}")
    h.check(field["size"] == -1, f"{prefix}PG text typlen must be -1: {field}")
    h.check(field["mod"] == -1, f"{prefix}PG text typmod must be -1: {field}")
    h.check(
        field["format"] == expected_format,
        f"{prefix}PG field format expected {expected_format}: {field}",
    )
    h.check(
        field["table"] == 0 and field["attribute"] == 0,
        f"{prefix}PG expression field must have table=0, attribute=0: {field}",
    )
    return {k: field[k] for k in PG_FIELD_KEYS}


def _assert_pg_version_obs(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_pg_env: str,
    mysql_handshake: str,
    *,
    ref_pg_version: str | None = None,
    baseline: str | None = None,
    fmt: int = 0,
    expect_empty: bool = False,
    stage: str = "",
) -> tuple[str | None, dict[str, Any]]:
    prefix = f"[{stage}] " if stage else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"{prefix}expected 1 column: {obs}")
    meta = _assert_pg_text_field(h, obs["fields"][0], expected_format=fmt, stage=stage)
    if expect_empty:
        h.check(obs["rows"] == [] and obs["rows_text"] == [], f"{prefix}WHERE false must return 0 rows: {obs}")
        return None, meta
    h.check(
        len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1 and obs["rows"][0][0] is not None,
        f"{prefix}expected 1x1 non-NULL row: {obs}",
    )
    raw_hex = obs["rows"][0][0]
    assert raw_hex is not None
    raw_bytes = bytes.fromhex(raw_hex)
    val = raw_bytes.decode("utf-8")
    if fmt == 0:
        h.check(obs["rows_text"] == [[val]], f"{prefix}text rows_text mismatch: {obs}")
    else:
        h.check(obs["rows_text"] == [[raw_hex]], f"{prefix}binary rows_text mismatch: {obs}")
    h.check(bool(expected_pg_env.strip()), f"{prefix}PG20_EXPECTED_PG_VERSION must not be empty")
    h.check(PG_IDENTITY_MARKER in val, f"{prefix}missing PG identity marker: {val!r}")
    h.check(
        "Release Version:" in val and "Edition:" in val and "Kernel Type:" in val,
        f"{prefix}PG version() missing AsterSQL build provenance headers: {val!r}",
    )
    h.check(val != mysql_handshake, f"{prefix}PG version() must not equal MySQL handshake: {val!r}")
    h.check(
        not val.startswith("PostgreSQL 18.6 on ") and not val.startswith("PostgreSQL 18.4 on "),
        f"{prefix}PG version() must not impersonate upstream reference PG: {val!r}",
    )
    if ref_pg_version is not None:
        h.check(
            val != ref_pg_version,
            f"{prefix}AsterSQL PG version() must not impersonate reference PG version(): {val!r}",
        )
    h.check(val == expected_pg_env, f"{prefix}PG version() != PG20_EXPECTED_PG_VERSION")
    if baseline is not None:
        h.check(val == baseline, f"{prefix}PG version() drifted from baseline")
    return val, meta


def _assert_mysql_version_meta(
    h: CoexistHarness,
    col: dict[str, Any],
    expected_utf8_len: int,
    *,
    strict_local: bool = True,
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(col["catalog"] == "def", f"{prefix}MySQL catalog mismatch: {col}")
    h.check(col["schema"] == "", f"{prefix}MySQL expr schema must be empty: {col}")
    h.check(col["table"] == "", f"{prefix}MySQL expr table must be empty: {col}")
    h.check(col["org_table"] == "", f"{prefix}MySQL expr org_table must be empty: {col}")
    h.check(col["name"] == "v", f"{prefix}MySQL col name mismatch: {col}")
    h.check(col["org_name"] == "", f"{prefix}MySQL expr org_name must be empty: {col}")
    h.check(
        col["type_code"] == MYSQL_TYPE_VAR_STRING,
        f"{prefix}MySQL VERSION() type_code must be VAR_STRING(253): {col}",
    )
    h.check(
        (col["flags"] & MYSQL_NOT_NULL_FLAG) != 0,
        f"{prefix}MySQL VERSION() must set NOT_NULL_FLAG: {col}",
    )
    h.check(col["length"] > 0, f"{prefix}MySQL VERSION() length must be > 0: {col}")
    if strict_local:
        h.check(col["flags"] == MYSQL_NOT_NULL_FLAG, f"{prefix}MySQL local flags must be 1: {col}")
        h.check(col["charset"] == 46, f"{prefix}MySQL local charset must be 46 (utf8mb4_bin): {col}")
        h.check(col["decimals"] == 31, f"{prefix}MySQL local decimals must be 31: {col}")
        h.check(
            col["length"] == expected_utf8_len * 4,
            f"{prefix}MySQL local length must equal utf8_len*4 ({expected_utf8_len * 4}): {col}",
        )
    return {
        "catalog": col["catalog"],
        "schema": col["schema"],
        "table": col["table"],
        "org_table": col["org_table"],
        "name": col["name"],
        "org_name": col["org_name"],
        "type_code": col["type_code"],
        "flags": col["flags"],
        "charset": col["charset"],
        "length": col["length"],
        "decimals": col["decimals"],
    }


def _assert_mysql_version_res(
    h: CoexistHarness,
    res: dict[str, Any],
    mysql_handshake: str,
    expected_mysql_env: str,
    *,
    pg_version: str | None = None,
    expect_empty: bool = False,
    strict_local: bool = True,
    stage: str = "",
) -> tuple[str | None, dict[str, Any]]:
    prefix = f"[{stage}] " if stage else ""
    h.check(bool(res["ok"]), f"{prefix}MySQL VERSION() query failed: {res}")
    h.check(res["warnings"] == 0, f"{prefix}MySQL VERSION() unexpected warnings: {res}")
    cols = mysql_col_meta(res)
    h.check(len(cols) == 1, f"{prefix}MySQL VERSION() expected 1 column: {cols}")
    if expect_empty:
        h.check(res["rows"] == [], f"{prefix}WHERE false must return 0 rows: {res}")
        meta = _assert_mysql_version_meta(
            h,
            cols[0],
            len(mysql_handshake.encode("utf-8")),
            strict_local=strict_local,
            stage=stage,
        )
        return None, meta
    h.check(
        len(res["rows"]) == 1 and len(res["rows"][0]) == 1 and res["rows"][0][0] is not None,
        f"{prefix}MySQL VERSION() expected 1x1 non-NULL row: {res}",
    )
    val = res["rows"][0][0]
    assert val is not None
    h.check(val == mysql_handshake, f"{prefix}MySQL VERSION() != handshake: {val!r} != {mysql_handshake!r}")
    if strict_local:
        h.check(bool(expected_mysql_env.strip()), f"{prefix}PG20_EXPECTED_MYSQL_VERSION must not be empty")
        h.check(
            val == expected_mysql_env,
            f"{prefix}MySQL VERSION() != PG20_EXPECTED_MYSQL_VERSION: {val!r} != {expected_mysql_env!r}",
        )
    h.check(PG_IDENTITY_MARKER not in val, f"{prefix}MySQL VERSION() leaked PG identity: {val!r}")
    if pg_version is not None:
        h.check(val != pg_version, f"{prefix}MySQL VERSION() must not equal PG version(): {val!r}")
    meta = _assert_mysql_version_meta(
        h,
        cols[0],
        len(val.encode("utf-8")),
        strict_local=strict_local,
        stage=stage,
    )
    return val, meta


def _assert_pg_42883_obs(
    h: CoexistHarness,
    obs: dict[str, Any],
    *,
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{prefix}expected PGRES_FATAL_ERROR: {obs}")
    h.check(obs["fields"] == [], f"{prefix}PG error must not emit RowDescription: {obs}")
    h.check(obs["rows"] == [], f"{prefix}PG error must not emit DataRow: {obs}")
    h.check(obs["rows_text"] == [], f"{prefix}PG error must not emit rows_text: {obs}")
    errs = obs["errors"]
    h.check(errs.get("C") == "42883", f"{prefix}expected SQLSTATE 42883: {errs}")
    h.check(errs.get("S") == "ERROR", f"{prefix}expected S=ERROR: {errs}")
    h.check(errs.get("V") == "ERROR", f"{prefix}expected V=ERROR: {errs}")
    msg = errs.get("M") or ""
    h.check(bool(msg.strip()), f"{prefix}expected non-empty error message M: {errs}")
    h.check(not errs.get("D"), f"{prefix}42883 should not emit Detail D: {errs}")
    h.check(bool(errs.get("H")), f"{prefix}42883 should emit Hint H: {errs}")
    h.check(bool(errs.get("P")), f"{prefix}42883 should emit Position P: {errs}")
    return {
        "sqlstate": errs.get("C"),
        "severity": errs.get("S"),
        "severity_nonlocal": errs.get("V"),
        "message": msg,
        "has_detail": bool(errs.get("D")),
        "has_hint": bool(errs.get("H")),
        "position": errs.get("P"),
    }


def _assert_pg_42883_wire(
    h: CoexistHarness,
    msgs: list[tuple[bytes, bytes]],
    expected_tx: bytes,
    *,
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    tags = [t for t, _ in msgs]
    h.check(tags == [b"E", b"Z"], f"{prefix}raw wire tags must be strictly [E, Z]: {tags!r}")
    h.check(msgs[1][1] == expected_tx, f"{prefix}wire ReadyForQuery mismatch: {msgs[1][1]!r}")
    ef = parse_error_fields(msgs[0][1])
    h.check(ef.get("C") == "42883", f"{prefix}wire SQLSTATE 42883 mismatch: {ef}")
    h.check(ef.get("S") == "ERROR", f"{prefix}wire S=ERROR mismatch: {ef}")
    h.check(ef.get("V") == "ERROR", f"{prefix}wire V=ERROR mismatch: {ef}")
    h.check(bool((ef.get("M") or "").strip()), f"{prefix}wire M empty: {ef}")
    h.check("D" not in ef, f"{prefix}wire 42883 should not emit D: {ef}")
    h.check("H" in ef and bool(ef["H"]), f"{prefix}wire 42883 should emit H: {ef}")
    h.check("P" in ef and bool(ef["P"]), f"{prefix}wire 42883 should emit P: {ef}")
    return {
        "tags": [t.decode("ascii", errors="replace") for t in tags],
        "ready_tx": msgs[1][1].decode("ascii", errors="replace"),
        "sqlstate": ef.get("C"),
        "severity": ef.get("S"),
        "severity_nonlocal": ef.get("V"),
        "message": ef.get("M"),
        "has_detail": "D" in ef,
        "has_hint": "H" in ef,
        "position": ef.get("P"),
    }


def _assert_mysql_1582_err(
    h: CoexistHarness,
    res: dict[str, Any],
    *,
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(not res["ok"], f"{prefix}expected MySQL arity error: {res}")
    h.check(
        res["error_code"] == 1582,
        f"{prefix}expected MySQL error_code=1582 (not {res['error_code']}): {res}",
    )
    h.check(
        res["sqlstate"] == "42000",
        f"{prefix}expected MySQL sqlstate=42000 (not {res['sqlstate']}): {res}",
    )
    h.check(res["columns"] == [], f"{prefix}MySQL error must not return columns: {res}")
    h.check(res["rows"] == [], f"{prefix}MySQL error must not return rows: {res}")
    msg = res.get("message") or ""
    h.check(
        "parameter count" in msg.lower() or "arguments" in msg.lower(),
        f"{prefix}unexpected MySQL arity error message: {msg!r}",
    )
    return {
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": msg,
        "status_flags": res.get("status_flags", 0),
        "warnings": res.get("warnings", 0),
    }


def _mysql_prepared_expect_1582(
    h: CoexistHarness,
    m: MysqlWireClient,
    sql: str,
    *,
    stage: str = "",
) -> tuple[str, dict[str, Any]]:
    prep = m.stmt_prepare(sql)
    if not prep["ok"]:
        diag = _assert_mysql_1582_err(h, prep, stage=f"{stage}.prepare")
        return "com_stmt_prepare", diag
    stmt_id = prep["stmt_id"]
    try:
        ex = m.stmt_execute(stmt_id, [])
        diag = _assert_mysql_1582_err(h, ex, stage=f"{stage}.execute")
        return "com_stmt_execute", diag
    finally:
        m.stmt_close(stmt_id)


def _mysql_plan_cache_obs(h: CoexistHarness, m: MysqlWireClient) -> dict[str, Any]:
    flag = str(h.mysql_ok(m, "SELECT @@last_plan_from_cache")["rows"][0][0])
    warns = h.mysql_ok(m, "SHOW WARNINGS")["rows"]
    return {"last_plan_from_cache": flag, "show_warnings": warns}


def _capture_pg_role_privs(h: CoexistHarness, pg_conn: Any, db_name: str) -> dict[str, Any]:
    roles = h.pg_exec_ok(
        pg_conn,
        "SELECT session_user, current_user, current_role, "
        "pg_has_role(current_user, current_user, 'USAGE'), "
        "pg_has_role(current_user, current_user, 'MEMBER')",
    )["rows_text"][0]
    sp = h.pg_exec_ok(pg_conn, "SHOW search_path")["rows_text"][0][0]
    iso = h.pg_exec_ok(pg_conn, "SHOW transaction_isolation")["rows_text"][0][0]
    tz = h.pg_exec_ok(pg_conn, "SHOW TimeZone")["rows_text"][0][0]
    enc = h.pg_exec_ok(pg_conn, "SHOW client_encoding")["rows_text"][0][0]
    return {
        "database": db_name,
        "roles": roles[:3],
        "privileges": {"role_usage": roles[3], "role_member": roles[4]},
        "search_path": sp,
        "transaction_isolation": iso,
        "timezone": tz,
        "client_encoding": enc,
        "tx_status": h.pg_tx_status(pg_conn),
    }


def _capture_mysql_role_privs(h: CoexistHarness, m: MysqlWireClient) -> dict[str, Any]:
    row = h.mysql_ok(
        m,
        "SELECT DATABASE(), CURRENT_USER(), @@transaction_isolation, @@autocommit, "
        "@@sql_mode, @@time_zone, @@character_set_client, @@character_set_connection, "
        "@@character_set_results",
    )["rows"][0]
    grants = h.mysql_ok(m, "SHOW GRANTS")["rows"]
    return {
        "database": row[0],
        "current_user": row[1],
        "transaction_isolation": row[2],
        "autocommit": row[3],
        "sql_mode": row[4],
        "time_zone": row[5],
        "character_set_client": row[6],
        "character_set_connection": row[7],
        "character_set_results": row[8],
        "grants": grants,
    }


def _full_snapshot(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    m1: MysqlWireClient,
    m2: MysqlWireClient,
    stage: str,
) -> dict[str, Any]:
    d_pg_a = h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"]
    d_pg_b = h.pg_read_ordered_rows(pg_b, "public.t")["rows_text"]
    d_my_1 = h.mysql_read_ordered_rows(m1, h.db_d, "t")["rows"]
    e_my_1 = h.mysql_read_ordered_rows(m1, h.db_e, "t")["rows"]
    d_my_2 = h.mysql_read_ordered_rows(m2, h.db_d, "t")["rows"]
    e_my_2 = h.mysql_read_ordered_rows(m2, h.db_e, "t")["rows"]
    h.check(d_pg_a == [["1", "10"]], f"[{stage}] PG A public.t mismatch: {d_pg_a}")
    h.check(d_pg_b == [["1", "10"]], f"[{stage}] PG B public.t mismatch: {d_pg_b}")
    h.check(d_my_1 == [["1", "10"]], f"[{stage}] MySQL M1 D.t mismatch: {d_my_1}")
    h.check(e_my_1 == [["1", "90"]], f"[{stage}] MySQL M1 E.t sentinel mismatch: {e_my_1}")
    h.check(d_my_2 == [["1", "10"]], f"[{stage}] MySQL M2 D.t mismatch: {d_my_2}")
    h.check(e_my_2 == [["1", "90"]], f"[{stage}] MySQL M2 E.t sentinel mismatch: {e_my_2}")
    return {
        "pg_a": _capture_pg_role_privs(h, pg_a, h.db_d),
        "pg_b": _capture_pg_role_privs(h, pg_b, h.db_d),
        "m1": _capture_mysql_role_privs(h, m1),
        "m2": _capture_mysql_role_privs(h, m2),
        "d_rows_pg_a": d_pg_a,
        "d_rows_pg_b": d_pg_b,
        "d_rows_m1": d_my_1,
        "e_rows_m1": e_my_1,
    }


def _check_no_shadow_objects_pg(h: CoexistHarness, pg_conn: Any, stage: str) -> dict[str, Any]:
    obs = h.pg_exec_ok(
        pg_conn,
        "SELECT n.nspname, p.proname "
        "FROM pg_catalog.pg_proc p "
        "JOIN pg_catalog.pg_namespace n ON p.pronamespace = n.oid "
        "WHERE p.proname = 'version' AND n.nspname <> 'pg_catalog'",
    )
    h.check(
        obs["rows_text"] == [],
        f"[{stage}] unexpected user-schema routine shadowing version(): {obs['rows_text']}",
    )
    return {"non_pg_catalog_version_routines": obs["rows_text"]}


def _check_no_shadow_objects_mysql(h: CoexistHarness, m: MysqlWireClient, stage: str) -> dict[str, Any]:
    res = h.mysql_ok(
        m,
        "SELECT ROUTINE_SCHEMA, ROUTINE_NAME "
        "FROM information_schema.routines "
        "WHERE LOWER(ROUTINE_NAME) = 'version'",
    )
    h.check(
        res["rows"] == [],
        f"[{stage}] unexpected MySQL routine shadowing VERSION(): {res['rows']}",
    )
    return {"user_version_routines": res["rows"]}


def _parse_pg_dsn_endpoint(dsn: str) -> tuple[str, int, str, str] | None:
    dsn = dsn.strip()
    if not dsn:
        return None
    if dsn.startswith(("postgres://", "postgresql://")):
        u = urlparse(dsn)
        host = u.hostname or "127.0.0.1"
        port = u.port or 5432
        user = u.username or os.environ.get("USER", "postgres")
        dbname = (u.path or "/postgres").lstrip("/") or "postgres"
        return host, int(port), user, dbname
    kv: dict[str, str] = {}
    try:
        for tok in shlex.split(dsn):
            if "=" in tok:
                k, v = tok.split("=", 1)
                kv[k.strip()] = v.strip()
    except ValueError:
        return None
    host = kv.get("host", "127.0.0.1")
    if host.startswith("/"):
        return None
    port = int(kv.get("port", "5432"))
    user = kv.get("user", os.environ.get("USER", "postgres"))
    dbname = kv.get("dbname", user)
    return host, port, user, dbname


def _compare_pg_field_with_ref(
    h: CoexistHarness,
    local_field: dict[str, Any],
    ref_field: dict[str, Any] | None,
    *,
    label: str,
) -> dict[str, Any]:
    if ref_field is None:
        return {"compared": False, "label": label, "reason": "pg_reference_missing"}
    deltas: dict[str, Any] = {}
    for k in PG_FIELD_KEYS:
        if local_field[k] != ref_field[k]:
            deltas[k] = {"local": local_field[k], "ref": ref_field[k]}
        h.check(
            local_field[k] == ref_field[k],
            f"[{label}] PG RowDescription '{k}' mismatch vs ref: local={local_field} ref={ref_field}",
        )
    return {"compared": True, "label": label, "field_deltas": deltas}


def _compare_mysql_col_with_ref(
    h: CoexistHarness,
    local_col: dict[str, Any],
    ref_col: dict[str, Any] | None,
    *,
    label: str,
) -> dict[str, Any]:
    if ref_col is None:
        return {"compared": False, "label": label, "reason": "mysql_reference_missing"}
    for k in ("catalog", "schema", "table", "org_table", "name", "org_name", "type_code"):
        h.check(
            local_col[k] == ref_col[k],
            f"[{label}] MySQL ColumnDefinition41 '{k}' mismatch vs ref: local={local_col} ref={ref_col}",
        )
    h.check(
        (local_col["flags"] & MYSQL_NOT_NULL_FLAG) != 0
        and (ref_col["flags"] & MYSQL_NOT_NULL_FLAG) != 0,
        f"[{label}] MySQL NOT_NULL_FLAG contract mismatch: local={local_col} ref={ref_col}",
    )
    deltas = {
        k: {"local": local_col[k], "ref": ref_col[k]}
        for k in ("flags", "charset", "length", "decimals")
        if local_col[k] != ref_col[k]
    }
    return {
        "compared": True,
        "label": label,
        "core_contract_match": True,
        "metadata_deltas": deltas,
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    ref_a = h.open_pg_reference()
    if ref_a is None:
        return None, False
    ref_b = h.open_pg_reference_extra()
    h.check(ref_b is not None, "PG reference extra connection B failed")

    for lbl, conn in (("ref_a", ref_a), ("ref_b", ref_b)):
        h.pg_exec_ok(conn, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.check(
            h.pg_exec_ok(conn, "SHOW transaction_isolation")["rows_text"] == [["read committed"]],
            f"PG ref {lbl} isolation mismatch",
        )

    r_u = h.pg_exec_ok(ref_a, SHARED_SQL)
    ref_ver = r_u["rows_text"][0][0]
    h.check(ref_ver is not None and ref_ver.startswith("PostgreSQL"), f"ref PG version(): {r_u}")
    ref_field = _assert_pg_text_field(h, r_u["fields"][0], expected_format=0, stage="ref_pg.simple")

    r_q = h.pg_exec_ok(ref_b, "SELECT pg_catalog.version() AS v")
    h.check(r_q["rows_text"] == [[ref_ver]], f"ref PG pg_catalog.version() mismatch: {r_q}")
    _assert_pg_text_field(h, r_q["fields"][0], expected_format=0, stage="ref_pg.qualified")

    r_wf = h.pg_exec_ok(ref_a, "SELECT version() AS v WHERE false")
    h.check(r_wf["rows_text"] == [], f"ref PG WHERE false expected 0 rows: {r_wf}")
    ref_wf_field = _assert_pg_text_field(h, r_wf["fields"][0], expected_format=0, stage="ref_pg.where_false")

    # Prepared zero-arg (text & binary)
    h.check(h.pg_prepare(ref_a, "ref_ver_shared", SHARED_SQL)["status"] == PGRES_COMMAND_OK, "ref PG prepare")
    desc = h.pg_describe_prepared(ref_a, "ref_ver_shared")
    h.check(desc["status"] == PGRES_COMMAND_OK, f"ref PG describe: {desc}")
    ref_desc_field = _assert_pg_text_field(h, desc["fields"][0], expected_format=0, stage="ref_pg.desc")

    r_p0 = h.pg_exec_prepared(ref_a, "ref_ver_shared", [], result_format=0)
    h.check(r_p0["rows_text"] == [[ref_ver]], f"ref PG prep text mismatch: {r_p0}")
    ref_p0_field = _assert_pg_text_field(h, r_p0["fields"][0], expected_format=0, stage="ref_pg.prep_text")

    r_p1 = h.pg_exec_prepared(ref_a, "ref_ver_shared", [], result_format=1)
    h.check(
        bytes.fromhex(r_p1["rows"][0][0]).decode("utf-8") == ref_ver,
        f"ref PG prep binary mismatch: {r_p1}",
    )
    ref_p1_field = _assert_pg_text_field(h, r_p1["fields"][0], expected_format=1, stage="ref_pg.prep_bin")

    # Parameterized rebind control 1 -> NULL -> 2
    h.check(
        h.pg_prepare(ref_b, "ref_ver_rebind", PG_REBIND_SQL, param_types=[OID_INT4])["status"]
        == PGRES_COMMAND_OK,
        "ref PG prepare rebind",
    )
    for pv in ("1", None, "2"):
        rp = h.pg_exec_prepared(ref_b, "ref_ver_rebind", [pv], param_formats=[0], result_format=0)
        h.check(rp["rows_text"] == [[ref_ver, pv]], f"ref PG rebind {pv!r}: {rp}")

    # Arity 42883 across Simple, Extended Prepare, Explicit TX E -> 25P02 -> ROLLBACK -> I
    err_simple = _assert_pg_42883_obs(h, h.pg_exec(ref_a, "SELECT version(1::int4) AS v"), stage="ref_pg.err_int4")
    err_null = _assert_pg_42883_obs(h, h.pg_exec(ref_a, "SELECT version(NULL::text) AS v"), stage="ref_pg.err_null")
    err_qual = _assert_pg_42883_obs(
        h, h.pg_exec(ref_a, "SELECT pg_catalog.version(1::int4) AS v"), stage="ref_pg.err_qual"
    )
    err_prep = _assert_pg_42883_obs(
        h, h.pg_prepare(ref_a, "ref_ver_err", "SELECT version(1::int4) AS v"), stage="ref_pg.err_prep"
    )

    h.pg_exec_ok(ref_a, "BEGIN")
    h.check(h.pg_tx_status(ref_a) == "T", "ref PG BEGIN tx")
    err_tx = _assert_pg_42883_obs(h, h.pg_exec(ref_a, "SELECT version(1::int4) AS v"), stage="ref_pg.err_tx")
    h.check(h.pg_tx_status(ref_a) == "E", "ref PG tx E after 42883")
    err_25p02 = h.pg_exec_err(ref_a, SHARED_SQL, expected_sqlstate="25P02")
    h.check(err_25p02["errors"]["C"] == "25P02", f"ref PG 25P02: {err_25p02}")
    h.check(h.pg_tx_status(ref_b) == "I", "ref PG B stays I")
    h.pg_exec_ok(ref_a, "ROLLBACK")
    h.check(h.pg_tx_status(ref_a) == "I", "ref PG ROLLBACK -> I")
    h.check(h.pg_exec_ok(ref_a, SHARED_SQL)["rows_text"] == [[ref_ver]], "ref PG recovery")

    # RawPgWire 3.0 & 3.2 replay on PG reference when TCP endpoint is available
    wire_summary: dict[str, Any] = {}
    dsn = os.environ.get("PG18_REFERENCE_DSN", "").strip()
    endpoint = _parse_pg_dsn_endpoint(dsn)
    if endpoint is not None:
        ref_host, ref_port, ref_user, ref_db = endpoint
        for proto_ver, proto_label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
            wire = RawPgWire(ref_host, ref_port, timeout=15.0)
            try:
                wire.send_startup(proto_ver, [("user", ref_user), ("database", ref_db)])
                s_msgs = wire.read_until_ready()
                h.check(
                    bool(s_msgs) and s_msgs[-1] == (b"Z", b"I"),
                    f"PG ref raw wire {proto_label} startup failed: {s_msgs!r}",
                )
                wire.send_msg(b"P", build_parse("ref_w_ver", SHARED_SQL, []))
                wire.send_msg(b"D", build_describe("S", "ref_w_ver"))
                wire.send_msg(b"S", b"")
                ms = wire.read_until_ready()
                h.check([t for t, _ in ms] == [b"1", b"t", b"T", b"Z"], f"ref wire {proto_label} desc: {ms}")
                h.check(parse_param_desc(ms[1][1]) == [], f"ref wire {proto_label} param desc")
                rf = parse_row_desc(ms[2][1])
                h.check(len(rf) == 1, f"ref wire {proto_label} row desc len")
                rf_meta = _assert_pg_text_field(h, rf[0], expected_format=0, stage=f"ref_pg.wire.{proto_label}")
                wire.send_msg(b"P", build_parse("ref_w_err", "SELECT version(1::int4) AS v", []))
                wire.send_msg(b"S", b"")
                ems = wire.read_until_ready()
                err_w = _assert_pg_42883_wire(h, ems, b"I", stage=f"ref_pg.wire.{proto_label}.err")
                wire.send_msg(b"C", build_close("S", "ref_w_ver"))
                wire.send_msg(b"S", b"")
                cms = wire.read_until_ready()
                h.check([t for t, _ in cms] == [b"3", b"Z"], f"ref wire {proto_label} close: {cms}")
                wire_summary[proto_label] = {"row_desc": rf_meta, "arity_err": err_w}
            finally:
                try:
                    wire.send_msg(b"X", b"")
                except OSError:
                    pass
                wire.close()

    pg_exact = h.mark_pg_reference_replayed("t21_reference_pg_replay")
    summary = {
        "version": ref_ver,
        "startup_server_version": h.pq.parameter_status(ref_a, "server_version"),
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "exact_180006": pg_exact,
        "simple_field": ref_field,
        "where_false_field": ref_wf_field,
        "describe_field": ref_desc_field,
        "prepared_text_field": ref_p0_field,
        "prepared_bin_field": ref_p1_field,
        "errors": {
            "simple_int4": err_simple,
            "simple_null": err_null,
            "qualified_int4": err_qual,
            "prepare_int4": err_prep,
            "explicit_tx": err_tx,
        },
        "raw_wire_protocols": sorted(wire_summary.keys()),
        "raw_wire": wire_summary,
    }
    h.record_case(
        "t21_reference_pg_replay",
        summary,
        category="probe",
        capability=CAPABILITY,
        dialect="pg",
        local_passed=True,
        reference_replayed=True,
        exact_reference_replayed=pg_exact,
        cleanup_verified=True,
    )
    return summary, pg_exact


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    ref_m1 = h.open_mysql_reference()
    if ref_m1 is None:
        return None
    ref_m2 = h.open_mysql_reference_extra()
    h.check(ref_m2 is not None, "MySQL reference extra connection M2 failed")
    h.check(
        ref_m1.server_version == ref_m2.server_version,
        f"ref MySQL M1/M2 handshake mismatch: {ref_m1.server_version!r} vs {ref_m2.server_version!r}",
    )
    hs = ref_m1.server_version

    r_q = ref_m1.query(SHARED_SQL)
    val_q, col_q = _assert_mysql_version_res(
        h, r_q, hs, "", strict_local=False, stage="ref_mysql.com_query"
    )
    r_up = ref_m2.query("SELECT VERSION() AS v")
    _assert_mysql_version_res(h, r_up, hs, "", strict_local=False, stage="ref_mysql.com_query_upper")
    r_wf = ref_m1.query("SELECT version() AS v WHERE false")
    _, col_wf = _assert_mysql_version_res(
        h, r_wf, hs, "", expect_empty=True, strict_local=False, stage="ref_mysql.where_false"
    )

    prep = ref_m1.stmt_prepare(SHARED_SQL)
    h.check(
        bool(prep["ok"]) and prep["num_params"] == 0 and prep["num_columns"] == 1,
        f"ref MySQL prepare failed: {prep}",
    )
    col_prep = _assert_mysql_version_meta(
        h, prep["column_defs"][0], len(hs.encode("utf-8")), strict_local=False, stage="ref_mysql.prepare"
    )
    sid = prep["stmt_id"]
    try:
        for idx in range(3):
            ex = ref_m1.stmt_execute(sid, [])
            _assert_mysql_version_res(
                h, ex, hs, "", strict_local=False, stage=f"ref_mysql.exec_{idx + 1}"
            )
    finally:
        ref_m1.stmt_close(sid)

    # Parameterized rebind control 1 -> NULL -> 2
    prep_rb = ref_m2.stmt_prepare(MYSQL_REBIND_SQL)
    h.check(
        bool(prep_rb["ok"]) and prep_rb["num_params"] == 1 and prep_rb["num_columns"] == 2,
        f"ref MySQL prepare rebind failed: {prep_rb}",
    )
    rb_sid = prep_rb["stmt_id"]
    try:
        for pv, exp_s in ((1, "1"), (None, None), (2, "2")):
            ex = ref_m2.stmt_execute(rb_sid, [(MYSQL_TYPE_LONG, pv)])
            h.check(bool(ex["ok"]) and ex["rows"] == [[hs, exp_s]], f"ref MySQL rebind {pv!r}: {ex}")
    finally:
        ref_m2.stmt_close(rb_sid)

    # Arity 1582 / 42000 across COM_QUERY & COM_STMT_PREPARE & recovery
    err_q1 = _assert_mysql_1582_err(h, ref_m1.query("SELECT VERSION(1) AS v"), stage="ref_mysql.err_q1")
    err_qn = _assert_mysql_1582_err(h, ref_m1.query("SELECT VERSION(NULL) AS v"), stage="ref_mysql.err_qn")
    prep_stage, err_p1 = _mysql_prepared_expect_1582(
        h, ref_m1, "SELECT VERSION(1) AS v", stage="ref_mysql.err_p1"
    )
    rec = ref_m1.query(SHARED_SQL)
    _assert_mysql_version_res(h, rec, hs, "", strict_local=False, stage="ref_mysql.recovery")

    h.mark_mysql_reference_replayed("t21_reference_mysql_replay")
    summary = {
        "handshake": hs,
        "version": val_q,
        "com_query_col": col_q,
        "where_false_col": col_wf,
        "prepared_col": col_prep,
        "arity_query_1": err_q1,
        "arity_query_null": err_qn,
        "arity_prepared": {"stage": prep_stage, **err_p1},
    }
    h.record_case(
        "t21_reference_mysql_replay",
        summary,
        category="probe",
        capability=CAPABILITY,
        dialect="mysql",
        local_passed=True,
        reference_replayed=True,
        exact_reference_replayed=True,
        cleanup_verified=True,
    )
    return summary


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    expected_pg_env = os.environ.get("PG20_EXPECTED_PG_VERSION", "")
    expected_mysql_env = os.environ.get("PG20_EXPECTED_MYSQL_VERSION", "")

    with CoexistHarness(
        TASK_ID, pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        h.check(
            bool(expected_pg_env.strip()),
            "PG20_EXPECTED_PG_VERSION must be injected by Rust probe (non-empty)",
        )
        h.check(
            bool(expected_mysql_env.strip()),
            "PG20_EXPECTED_MYSQL_VERSION must be injected by Rust probe (non-empty)",
        )

        # ------------------------------------------------------------------
        # 0. Open dual-entry independent physical connections A, B, M1, M2,
        #    configure READ COMMITTED, verify bidirectional public.t <-> D.t
        #    mapping, sentinel E.t, and zero routine shadowing.
        # ------------------------------------------------------------------
        m1 = h.open_mysql(db_d)
        m2 = h.open_mysql(db_d)
        pg_a = h.open_pg(db_d)
        pg_b = h.open_pg(db_d)

        h.configure_rc_isolation(pg_a, m1)
        h.configure_rc_isolation(pg_b, m2)

        pg_a_ctx = h.capture_pg_session_context(pg_a)
        pg_b_ctx = h.capture_pg_session_context(pg_b)
        m1_ctx = h.capture_mysql_session_context(m1)
        m2_ctx = h.capture_mysql_session_context(m2)

        h.check(
            pg_a_ctx["backend_pid"] != pg_b_ctx["backend_pid"],
            f"PG A & B must be distinct physical connections: {pg_a_ctx['backend_pid']} vs {pg_b_ctx['backend_pid']}",
        )
        h.check(
            m1_ctx["connection_id"] != m2_ctx["connection_id"],
            f"MySQL M1 & M2 must be distinct physical connections: {m1_ctx['connection_id']} vs {m2_ctx['connection_id']}",
        )
        h.check(pg_a_ctx["current_database"] == db_d and pg_a_ctx["current_schema"] == "public", pg_a_ctx)
        h.check(pg_b_ctx["current_database"] == db_d and pg_b_ctx["current_schema"] == "public", pg_b_ctx)
        h.check(pg_a_ctx["tx_status"] == "I" and pg_b_ctx["tx_status"] == "I", (pg_a_ctx, pg_b_ctx))
        h.check(m1.server_version == m2.server_version, (m1.server_version, m2.server_version))
        mysql_handshake = m1.server_version
        h.check(
            mysql_handshake == expected_mysql_env,
            f"MySQL handshake != PG20_EXPECTED_MYSQL_VERSION: {mysql_handshake!r} vs {expected_mysql_env!r}",
        )

        # Catalog & column-origin verification
        my_tables = h.mysql_ok(
            m1,
            "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
            f"WHERE TABLE_SCHEMA IN ('{db_d}', '{db_e}') AND TABLE_NAME = 't' "
            "ORDER BY TABLE_SCHEMA",
        )["rows"]
        h.check(
            my_tables == sorted([[db_d, "t"], [db_e, "t"]]),
            f"catalog D/E table check failed: {my_tables}",
        )
        pg_shadow = _check_no_shadow_objects_pg(h, pg_a, "init.pg_shadow")
        my_shadow = _check_no_shadow_objects_mysql(h, m1, "init.my_shadow")

        # Initial ordered rows & bidirectional RW mapping proof
        pg_init = h.pg_read_ordered_rows(pg_a, "public.t")
        h.check(pg_init["rows_text"] == [["1", "10"]], f"initial PG public.t: {pg_init}")
        table_oid = pg_init["fields"][1]["table"]
        h.check(table_oid > 0, f"PG public.t table OID must be > 0: {pg_init['fields']}")
        h.check(h.mysql_read_ordered_rows(m1, db_d, "t")["rows"] == [["1", "10"]], "initial D.t")
        h.check(h.mysql_read_ordered_rows(m1, db_e, "t")["rows"] == [["1", "90"]], "initial E.t")

        upd_pg = h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 21 WHERE id = 1")
        h.check(upd_pg["cmd_tuples"] == "1", f"PG UPDATE cmd_tuples: {upd_pg}")
        h.check(h.mysql_read_ordered_rows(m1, db_d, "t")["rows"] == [["1", "21"]], "PG->M1 D.t mapping")
        h.check(h.mysql_read_ordered_rows(m2, db_d, "t")["rows"] == [["1", "21"]], "PG->M2 D.t mapping")
        h.check(h.mysql_read_ordered_rows(m1, db_e, "t")["rows"] == [["1", "90"]], "E.t sentinel intact")
        upd_my = h.mysql_ok(m1, f"UPDATE `{db_d}`.`t` SET v = 10 WHERE id = 1")
        h.check(upd_my["affected_rows"] == 1, f"MySQL restore affected_rows: {upd_my}")
        h.check(h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"] == [["1", "10"]], "M1->PG A restore")
        h.check(h.pg_read_ordered_rows(pg_b, "public.t")["rows_text"] == [["1", "10"]], "M1->PG B restore")
        h.check(h.mysql_read_ordered_rows(m2, db_e, "t")["rows"] == [["1", "90"]], "E.t sentinel after restore")

        pg_startup_ver = h.pq.parameter_status(pg_a, "server_version")
        pg_startup_num = h.pq.server_version(pg_a)
        h.check(pg_startup_ver == "18.0 (AsterSQL)", f"PG startup server_version: {pg_startup_ver!r}")
        h.check(pg_startup_num == 180000, f"PG startup server_version_num: {pg_startup_num}")

        snap_before = _full_snapshot(h, pg_a, pg_b, m1, m2, "snapshot_before")
        h.record_stage(
            "identity-and-snapshot-before",
            "init_bidirectional_and_identity",
            "dual",
            {
                "server_pid": server_pid,
                "pg_startup_server_version": pg_startup_ver,
                "pg_startup_server_version_num": pg_startup_num,
                "mysql_handshake_version": mysql_handshake,
                "pg_public_t_table_oid": table_oid,
            },
            capability=CAPABILITY,
        )
        h.record_case(
            "identity-and-snapshot-before",
            {
                "server_pid": server_pid,
                "pg_port": pg_port,
                "mysql_port": mysql_port,
                "pg_a_context": pg_a_ctx,
                "pg_b_context": pg_b_ctx,
                "m1_context": m1_ctx,
                "m2_context": m2_ctx,
                "pg_startup_server_version": pg_startup_ver,
                "pg_startup_server_version_num": pg_startup_num,
                "mysql_handshake_version": mysql_handshake,
                "pg_public_t_table_oid": table_oid,
                "catalog_tables": my_tables,
                "shadow_pg": pg_shadow,
                "shadow_mysql": my_shadow,
                "bidirectional_verified": True,
                "snapshot": snap_before,
            },
            category="probe",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )

        # ------------------------------------------------------------------
        # 1. Dual-reference replay (PG 18 & MySQL 8): semantic & format contract
        # ------------------------------------------------------------------
        pg_ref, pg_exact = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)
        ref_pg_version = pg_ref["version"] if pg_ref is not None else None
        pg_ref_ok = pg_ref is not None
        my_ref_ok = my_ref is not None

        # ------------------------------------------------------------------
        # 2. Cold Simple Q across PG protocol modes (default, 3.0, 3.2)
        # ------------------------------------------------------------------
        pg_baseline: str | None = None
        for mode_name, extra_params in h.protocol_modes():
            cid = f"pg-version-cold-{mode_name}"
            pg_conn = h.open_pg(db_d, extra_params=extra_params)
            try:
                h.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                obs_u = h.pg_exec_ok(pg_conn, SHARED_SQL)
                v_u, meta_u = _assert_pg_version_obs(
                    h,
                    obs_u,
                    expected_pg_env,
                    mysql_handshake,
                    ref_pg_version=ref_pg_version,
                    baseline=pg_baseline,
                    fmt=0,
                    stage=f"{cid}.unqual",
                )
                assert v_u is not None
                pg_baseline = v_u

                obs_q = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.version() AS v")
                _, meta_q = _assert_pg_version_obs(
                    h,
                    obs_q,
                    expected_pg_env,
                    mysql_handshake,
                    ref_pg_version=ref_pg_version,
                    baseline=pg_baseline,
                    fmt=0,
                    stage=f"{cid}.qualified",
                )

                obs_wf = h.pg_exec_ok(pg_conn, "SELECT version() AS v WHERE false")
                _, meta_wf = _assert_pg_version_obs(
                    h,
                    obs_wf,
                    expected_pg_env,
                    mysql_handshake,
                    ref_pg_version=ref_pg_version,
                    expect_empty=True,
                    stage=f"{cid}.where_false",
                )

                obs_coal = h.pg_exec_ok(pg_conn, "SELECT COALESCE(version(), NULL::text) AS v")
                _assert_pg_version_obs(
                    h,
                    obs_coal,
                    expected_pg_env,
                    mysql_handshake,
                    ref_pg_version=ref_pg_version,
                    baseline=pg_baseline,
                    fmt=0,
                    stage=f"{cid}.coalesce",
                )

                obs_tbl = h.pg_exec_ok(pg_conn, "SELECT version() AS v FROM public.t ORDER BY id")
                _assert_pg_version_obs(
                    h,
                    obs_tbl,
                    expected_pg_env,
                    mysql_handshake,
                    ref_pg_version=ref_pg_version,
                    baseline=pg_baseline,
                    fmt=0,
                    stage=f"{cid}.from_t",
                )

                ref_cmp = {
                    "simple": _compare_pg_field_with_ref(
                        h, meta_u, pg_ref["simple_field"] if pg_ref else None, label=f"{cid}.simple"
                    ),
                    "where_false": _compare_pg_field_with_ref(
                        h, meta_wf, pg_ref["where_false_field"] if pg_ref else None, label=f"{cid}.wf"
                    ),
                    "distinct_from_ref_pg_build": (v_u != ref_pg_version) if ref_pg_version else None,
                }
                if pg_ref_ok:
                    h.mark_pg_reference_replayed(cid)
                h.record_stage(
                    cid,
                    "pg_cold_protocol_mode",
                    "pg",
                    {
                        "mode": mode_name,
                        "negotiated_protocol": h.pq.protocol_version(pg_conn),
                        "startup_server_version": h.pq.parameter_status(pg_conn, "server_version"),
                        "field": meta_u,
                    },
                    capability=CAPABILITY,
                )
                h.record_case(
                    cid,
                    {
                        "mode": mode_name,
                        "negotiated_protocol": h.pq.protocol_version(pg_conn),
                        "startup_server_version": h.pq.parameter_status(pg_conn, "server_version"),
                        "field": meta_u,
                        "qualified_field": meta_q,
                        "where_false_field": meta_wf,
                        "version": v_u,
                        "ref_comparison": ref_cmp,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref_ok,
                    exact_reference_replayed=pg_exact,
                )
            finally:
                h.close_pg(pg_conn)

        assert pg_baseline is not None

        # ------------------------------------------------------------------
        # 3. MySQL cold COM_QUERY & COM_STMT_PREPARE/EXECUTE (cache vs reuse)
        # ------------------------------------------------------------------
        my_q1 = h.mysql_ok(m1, SHARED_SQL)
        my_ver, my_col_q1 = _assert_mysql_version_res(
            h, my_q1, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="mysql.cold.lower"
        )
        my_q2 = h.mysql_ok(m1, "SELECT VERSION() AS v")
        _assert_mysql_version_res(
            h, my_q2, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="mysql.cold.upper"
        )
        my_wf = h.mysql_ok(m1, "SELECT version() AS v WHERE false")
        _, my_col_wf = _assert_mysql_version_res(
            h,
            my_wf,
            mysql_handshake,
            expected_mysql_env,
            pg_version=pg_baseline,
            expect_empty=True,
            stage="mysql.cold.where_false",
        )
        my_tbl = h.mysql_ok(m1, f"SELECT version() AS v FROM `{db_d}`.`t` ORDER BY id")
        _assert_mysql_version_res(
            h, my_tbl, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="mysql.cold.from_t"
        )
        my_q_cmp = {
            "com_query": _compare_mysql_col_with_ref(
                h, my_col_q1, my_ref["com_query_col"] if my_ref else None, label="mysql_cold.com_query"
            ),
            "where_false": _compare_mysql_col_with_ref(
                h, my_col_wf, my_ref["where_false_col"] if my_ref else None, label="mysql_cold.where_false"
            ),
        }
        if my_ref_ok:
            h.mark_mysql_reference_replayed("mysql-version-cold-com-query")
        h.record_stage(
            "mysql-version-cold-com-query",
            "mysql_cold_com_query",
            "mysql",
            {"column": my_col_q1, "where_false_column": my_col_wf, "version": my_ver},
            capability=CAPABILITY,
        )
        h.record_case(
            "mysql-version-cold-com-query",
            {
                "column": my_col_q1,
                "where_false_column": my_col_wf,
                "version": my_ver,
                "handshake": mysql_handshake,
                "ref_comparison": my_q_cmp,
            },
            category="business",
            capability=CAPABILITY,
            dialect="mysql",
            local_passed=True,
            reference_replayed=my_ref_ok,
            exact_reference_replayed=my_ref_ok,
        )

        # MySQL cold prepared object reuse vs plan-cache hit observability
        prep_cold = m1.stmt_prepare(SHARED_SQL)
        h.check(
            bool(prep_cold["ok"]) and prep_cold["num_params"] == 0 and prep_cold["num_columns"] == 1,
            f"MySQL cold prepare failed: {prep_cold}",
        )
        cold_prep_col = _assert_mysql_version_meta(
            h, prep_cold["column_defs"][0], len(mysql_handshake.encode("utf-8")), stage="mysql.cold.prep"
        )
        cold_sid = prep_cold["stmt_id"]
        cold_runs: list[dict[str, Any]] = []
        try:
            for run_idx in range(3):
                ex = m1.stmt_execute(cold_sid, [])
                _, ex_col = _assert_mysql_version_res(
                    h,
                    ex,
                    mysql_handshake,
                    expected_mysql_env,
                    pg_version=pg_baseline,
                    stage=f"mysql.cold.exec_{run_idx + 1}",
                )
                pc = _mysql_plan_cache_obs(h, m1)
                cold_runs.append(
                    {
                        "run": run_idx + 1,
                        "stmt_id": cold_sid,
                        "prepared_object_reused": run_idx > 0,
                        "last_plan_from_cache": pc["last_plan_from_cache"],
                        "show_warnings": pc["show_warnings"],
                        "column": ex_col,
                    }
                )
        finally:
            m1.stmt_close(cold_sid)
        h.check(
            cold_runs[0]["last_plan_from_cache"] == "0"
            and cold_runs[1]["last_plan_from_cache"] == "1"
            and cold_runs[2]["last_plan_from_cache"] == "1",
            f"MySQL cold->warm plan cache progression unexpected: {cold_runs}",
        )
        if my_ref_ok:
            h.mark_mysql_reference_replayed("mysql-version-cold-prepared")
        h.record_stage(
            "mysql-version-cold-prepared",
            "mysql_prepared_reuse_vs_plan_cache",
            "mysql",
            {
                "stmt_id": cold_sid,
                "cache_sequence": [r["last_plan_from_cache"] for r in cold_runs],
                "reused_sequence": [r["prepared_object_reused"] for r in cold_runs],
            },
            capability=CAPABILITY,
        )
        h.record_case(
            "mysql-version-cold-prepared",
            {
                "prepared_col": cold_prep_col,
                "runs": cold_runs,
                "ref_comparison": _compare_mysql_col_with_ref(
                    h, cold_prep_col, my_ref["prepared_col"] if my_ref else None, label="mysql_cold.prepared"
                ),
            },
            category="business",
            capability=CAPABILITY,
            dialect="mysql",
            local_passed=True,
            reference_replayed=my_ref_ok,
            exact_reference_replayed=my_ref_ok,
        )

        # ------------------------------------------------------------------
        # 4. RawPgWire v3.0 & v3.2 verification (Describe, Bind/Exec text+bin, Arity 42883)
        # ------------------------------------------------------------------
        for proto_ver, proto_label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
            cid = f"pg-raw-wire-{proto_label}-version"
            wire = h.open_pg_wire(db_d, version=proto_ver)
            try:
                wire.send_msg(b"P", build_parse("w_ver", SHARED_SQL, []))
                wire.send_msg(b"D", build_describe("S", "w_ver"))
                wire.send_msg(b"S", b"")
                ms = wire.read_until_ready()
                h.check([t for t, _ in ms] == [b"1", b"t", b"T", b"Z"], f"{cid} desc tags: {ms}")
                h.check(ms[3][1] == b"I", f"{cid} desc ready tx: {ms[3]}")
                h.check(parse_param_desc(ms[1][1]) == [], f"{cid} param desc must be empty")
                rf = parse_row_desc(ms[2][1])
                h.check(len(rf) == 1, f"{cid} row desc len: {rf}")
                rf_meta = _assert_pg_text_field(h, rf[0], expected_format=0, stage=f"{cid}.desc")

                exec_obs: dict[str, Any] = {}
                for out_fmt, fmt_label in ((0, "text"), (1, "binary")):
                    wire.send_msg(b"B", build_bind("", "w_ver", [], [], [out_fmt]))
                    wire.send_msg(b"D", build_describe("P", ""))
                    wire.send_msg(b"E", build_execute("", 0))
                    wire.send_msg(b"S", b"")
                    em = wire.read_until_ready()
                    h.check(
                        [t for t, _ in em] == [b"2", b"T", b"D", b"C", b"Z"],
                        f"{cid} exec {fmt_label} tags: {[t for t, _ in em]}",
                    )
                    h.check(em[4][1] == b"I", f"{cid} exec {fmt_label} tx: {em[4]}")
                    pf = parse_row_desc(em[1][1])
                    pf_meta = _assert_pg_text_field(
                        h, pf[0], expected_format=out_fmt, stage=f"{cid}.portal.{fmt_label}"
                    )
                    cells = parse_data_row(em[2][1])
                    h.check(len(cells) == 1 and cells[0] is not None, f"{cid} data row: {cells}")
                    assert cells[0] is not None
                    decoded = cells[0].decode("utf-8")
                    h.check(decoded == pg_baseline, f"{cid} {fmt_label} decoded != pg_baseline")
                    exec_obs[fmt_label] = {
                        "portal_field": pf_meta,
                        "payload_len": len(cells[0]),
                        "command_tag": em[3][1].rstrip(b"\x00").decode("ascii", errors="replace"),
                    }

                wire.send_msg(b"P", build_parse("w_ver_err", "SELECT version(1::int4) AS v", []))
                wire.send_msg(b"S", b"")
                err_ms = wire.read_until_ready()
                err_wire = _assert_pg_42883_wire(h, err_ms, b"I", stage=f"{cid}.arity_err")

                wire.send_msg(b"C", build_close("S", "w_ver"))
                wire.send_msg(b"S", b"")
                cl_ms = wire.read_until_ready()
                h.check([t for t, _ in cl_ms] == [b"3", b"Z"], f"{cid} close tags: {cl_ms}")

                ref_w = pg_ref["raw_wire"].get(proto_label) if pg_ref else None
                ref_cmp = _compare_pg_field_with_ref(
                    h, rf_meta, ref_w["row_desc"] if ref_w else None, label=f"{cid}.desc"
                )
                if pg_ref_ok and ref_w is not None:
                    h.mark_pg_reference_replayed(cid)
                h.record_stage(
                    cid,
                    "pg_raw_wire_version_and_arity",
                    "pg",
                    {"protocol": proto_label, "row_desc": rf_meta, "arity_sqlstate": err_wire["sqlstate"]},
                    capability=CAPABILITY,
                )
                h.record_case(
                    cid,
                    {
                        "protocol": proto_label,
                        "param_desc": [],
                        "row_desc": rf_meta,
                        "exec": exec_obs,
                        "arity_err": err_wire,
                        "ref_comparison": ref_cmp,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref_ok and (ref_w is not None),
                    exact_reference_replayed=pg_exact and (ref_w is not None),
                )
            finally:
                h.close_pg_wire(wire)

        # ------------------------------------------------------------------
        # 5. Interleaved same-SQL `SELECT version() AS v` across A/B & M1/M2
        #    (ver_shared, zero params, cold->warm cache & format isolation)
        # ------------------------------------------------------------------
        for lbl, pg_c in (("pg_a", pg_a), ("pg_b", pg_b)):
            pr = h.pg_prepare(pg_c, "ver_shared", SHARED_SQL)
            h.check(pr["status"] == PGRES_COMMAND_OK, f"{lbl} prepare ver_shared failed: {pr}")
            desc = h.pg_describe_prepared(pg_c, "ver_shared")
            h.check(desc["status"] == PGRES_COMMAND_OK, f"{lbl} describe ver_shared failed: {desc}")
            _assert_pg_text_field(h, desc["fields"][0], expected_format=0, stage=f"{lbl}.desc_ver_shared")

        prep_m1 = m1.stmt_prepare(SHARED_SQL)
        prep_m2 = m2.stmt_prepare(SHARED_SQL)
        h.check(
            bool(prep_m1["ok"]) and prep_m1["num_params"] == 0 and prep_m1["num_columns"] == 1,
            f"m1 prepare ver_shared failed: {prep_m1}",
        )
        h.check(
            bool(prep_m2["ok"]) and prep_m2["num_params"] == 0 and prep_m2["num_columns"] == 1,
            f"m2 prepare ver_shared failed: {prep_m2}",
        )
        _assert_mysql_version_meta(
            h, prep_m1["column_defs"][0], len(mysql_handshake.encode("utf-8")), stage="m1.desc_ver_shared"
        )
        _assert_mysql_version_meta(
            h, prep_m2["column_defs"][0], len(mysql_handshake.encode("utf-8")), stage="m2.desc_ver_shared"
        )
        m1_stmt = prep_m1["stmt_id"]
        m2_stmt = prep_m2["stmt_id"]

        # Parameterized rebind prepared statements on both dialects
        for lbl, pg_c in (("pg_a", pg_a), ("pg_b", pg_b)):
            pr_rb = h.pg_prepare(pg_c, "ver_rebind", PG_REBIND_SQL, param_types=[OID_INT4])
            h.check(pr_rb["status"] == PGRES_COMMAND_OK, f"{lbl} prepare ver_rebind failed: {pr_rb}")
            d_rb = h.pg_describe_prepared(pg_c, "ver_rebind")
            h.check(d_rb["status"] == PGRES_COMMAND_OK and len(d_rb["fields"]) == 2, f"{lbl} desc ver_rebind: {d_rb}")
            _assert_pg_text_field(h, d_rb["fields"][0], expected_format=0, stage=f"{lbl}.desc_rebind.v")
            h.check(
                d_rb["fields"][1]["name"] == "p"
                and d_rb["fields"][1]["oid"] == OID_INT4
                and d_rb["fields"][1]["size"] == 4,
                f"{lbl} desc ver_rebind.p: {d_rb['fields'][1]}",
            )
        prep_m1_rb = m1.stmt_prepare(MYSQL_REBIND_SQL)
        prep_m2_rb = m2.stmt_prepare(MYSQL_REBIND_SQL)
        h.check(
            bool(prep_m1_rb["ok"]) and prep_m1_rb["num_params"] == 1 and prep_m1_rb["num_columns"] == 2,
            f"m1 prepare rebind failed: {prep_m1_rb}",
        )
        h.check(
            bool(prep_m2_rb["ok"]) and prep_m2_rb["num_params"] == 1 and prep_m2_rb["num_columns"] == 2,
            f"m2 prepare rebind failed: {prep_m2_rb}",
        )
        m1_rb_stmt = prep_m1_rb["stmt_id"]
        m2_rb_stmt = prep_m2_rb["stmt_id"]

        try:
            rounds = [
                ("round-1-P-M-P-text", "P->M->P", 0, pg_a, "pg_a", m1, "m1", m1_stmt),
                ("round-2-M-P-M-text", "M->P->M", 0, pg_a, "pg_a", m1, "m1", m1_stmt),
                ("round-3-P-M-P-binary", "P->M->P", 1, pg_b, "pg_b", m2, "m2", m2_stmt),
                ("round-4-M-P-M-binary", "M->P->M", 1, pg_b, "pg_b", m2, "m2", m2_stmt),
            ]
            dual_ref_ok = pg_ref_ok and my_ref_ok
            dual_exact_ok = pg_exact and my_ref_ok
            seen_mysql_stmts: set[tuple[str, int]] = set()

            for r_idx, (cid, order, out_fmt, pg_c, pg_lbl, m_c, m_lbl, m_sid) in enumerate(rounds):
                cache_obs: list[dict[str, Any]] = []
                stmt_key = (m_lbl, m_sid)
                if order == "P->M->P":
                    p_q = h.pg_exec_ok(pg_c, SHARED_SQL)
                    _assert_pg_version_obs(
                        h, p_q, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage=f"{cid}.p_q"
                    )
                    p_p = h.pg_exec_prepared(pg_c, "ver_shared", [], result_format=out_fmt)
                    _, p_meta = _assert_pg_version_obs(
                        h, p_p, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=out_fmt, stage=f"{cid}.p_p1"
                    )

                    m_q = h.mysql_ok(m_c, SHARED_SQL)
                    _assert_mysql_version_res(
                        h, m_q, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage=f"{cid}.m_q"
                    )
                    m_reused = stmt_key in seen_mysql_stmts
                    m_p = m_c.stmt_execute(m_sid, [])
                    seen_mysql_stmts.add(stmt_key)
                    _, m_meta = _assert_mysql_version_res(
                        h, m_p, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage=f"{cid}.m_p1"
                    )
                    cache_obs.append({"step": "m_p1", "prepared_object_reused": m_reused, **_mysql_plan_cache_obs(h, m_c)})

                    p_p2 = h.pg_exec_prepared(pg_c, "ver_shared", [], result_format=out_fmt)
                    _assert_pg_version_obs(
                        h, p_p2, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=out_fmt, stage=f"{cid}.p_p2"
                    )
                else:
                    m_q = h.mysql_ok(m_c, SHARED_SQL)
                    _assert_mysql_version_res(
                        h, m_q, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage=f"{cid}.m_q"
                    )
                    m_reused_1 = stmt_key in seen_mysql_stmts
                    m_p = m_c.stmt_execute(m_sid, [])
                    seen_mysql_stmts.add(stmt_key)
                    _, m_meta = _assert_mysql_version_res(
                        h, m_p, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage=f"{cid}.m_p1"
                    )
                    cache_obs.append({"step": "m_p1", "prepared_object_reused": m_reused_1, **_mysql_plan_cache_obs(h, m_c)})

                    p_q = h.pg_exec_ok(pg_c, SHARED_SQL)
                    _assert_pg_version_obs(
                        h, p_q, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage=f"{cid}.p_q"
                    )
                    p_p = h.pg_exec_prepared(pg_c, "ver_shared", [], result_format=out_fmt)
                    _, p_meta = _assert_pg_version_obs(
                        h, p_p, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=out_fmt, stage=f"{cid}.p_p1"
                    )

                    m_reused_2 = stmt_key in seen_mysql_stmts
                    m_p2 = m_c.stmt_execute(m_sid, [])
                    seen_mysql_stmts.add(stmt_key)
                    _assert_mysql_version_res(
                        h, m_p2, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage=f"{cid}.m_p2"
                    )
                    cache_obs.append({"step": "m_p2", "prepared_object_reused": m_reused_2, **_mysql_plan_cache_obs(h, m_c)})

                ref_pg_f = (
                    (pg_ref["prepared_bin_field"] if out_fmt == 1 else pg_ref["prepared_text_field"])
                    if pg_ref
                    else None
                )
                ref_cmp = {
                    "pg": _compare_pg_field_with_ref(h, p_meta, ref_pg_f, label=f"{cid}.pg"),
                    "mysql": _compare_mysql_col_with_ref(
                        h, m_meta, my_ref["prepared_col"] if my_ref else None, label=f"{cid}.mysql"
                    ),
                }
                if pg_ref_ok:
                    h.mark_pg_reference_replayed(cid)
                if my_ref_ok:
                    h.mark_mysql_reference_replayed(cid)
                h.record_stage(
                    cid,
                    "interleaved_shared_sql",
                    "dual",
                    {
                        "order": order,
                        "pg_conn": pg_lbl,
                        "mysql_conn": m_lbl,
                        "pg_result_format": out_fmt,
                        "mysql_cache_obs": cache_obs,
                    },
                    capability=CAPABILITY,
                )
                h.record_case(
                    cid,
                    {
                        "order": order,
                        "pg_conn": pg_lbl,
                        "mysql_conn": m_lbl,
                        "pg_result_format": out_fmt,
                        "pg_field": p_meta,
                        "mysql_column": m_meta,
                        "pg_prepared_object_reused": True,
                        "pg_plan_cache_hit_direct_counter": "not_exposed_on_pg_dialect",
                        "mysql_cache_obs": cache_obs,
                        "isolated": True,
                        "ref_comparison": ref_cmp,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=dual_ref_ok,
                    exact_reference_replayed=dual_exact_ok,
                )

            # Parameterized rebind interleaving (1 -> NULL -> 2) across P->M->P and M->P->M
            rebind_rounds = [
                ("interleave-param-rebind-P-M-P", "P->M->P", pg_a, 0, 0, m1, m1_rb_stmt),
                ("interleave-param-rebind-M-P-M", "M->P->M", pg_b, 1, 1, m2, m2_rb_stmt),
            ]
            for cid, order, pg_c, in_fmt, out_fmt, m_c, m_rb_sid in rebind_rounds:
                pg_rebind_log: list[dict[str, Any]] = []
                my_rebind_log: list[dict[str, Any]] = []

                def _run_pg_rebind() -> None:
                    for val in (1, None, 2):
                        if val is None:
                            enc_p: str | bytes | None = None
                        elif in_fmt == 0:
                            enc_p = str(val)
                        else:
                            enc_p = struct.pack("!i", val)
                        obs = h.pg_exec_prepared(
                            pg_c,
                            "ver_rebind",
                            [enc_p],
                            param_formats=[in_fmt],
                            result_format=out_fmt,
                        )
                        h.check(obs["status"] == PGRES_TUPLES_OK and len(obs["fields"]) == 2, f"{cid} pg rebind: {obs}")
                        _assert_pg_text_field(h, obs["fields"][0], expected_format=out_fmt, stage=f"{cid}.pg.{val}.v")
                        h.check(
                            obs["fields"][1]["name"] == "p"
                            and obs["fields"][1]["oid"] == OID_INT4
                            and obs["fields"][1]["format"] == out_fmt,
                            f"{cid} pg rebind p meta: {obs['fields'][1]}",
                        )
                        raw_v = obs["rows"][0][0]
                        assert raw_v is not None
                        dec_v = bytes.fromhex(raw_v).decode("utf-8")
                        h.check(dec_v == pg_baseline, f"{cid} pg rebind {val} version drifted")
                        if val is None:
                            h.check(obs["rows"][0][1] is None and obs["rows_text"][0][1] is None, f"{cid} pg NULL p")
                        elif out_fmt == 0:
                            h.check(obs["rows_text"][0][1] == str(val), f"{cid} pg text p: {obs}")
                        else:
                            h.check(obs["rows"][0][1] == struct.pack("!i", val).hex(), f"{cid} pg bin p: {obs}")
                        pg_rebind_log.append({"param": val, "in_fmt": in_fmt, "out_fmt": out_fmt, "ok": True})

                def _run_my_rebind() -> None:
                    for val, exp_s in ((1, "1"), (None, None), (2, "2")):
                        ex = m_c.stmt_execute(m_rb_sid, [(MYSQL_TYPE_LONG, val)])
                        h.check(bool(ex["ok"]) and len(ex["columns"]) == 2, f"{cid} my rebind: {ex}")
                        _assert_mysql_version_meta(
                            h, ex["columns"][0], len(mysql_handshake.encode("utf-8")), stage=f"{cid}.my.{val}.v"
                        )
                        h.check(ex["rows"] == [[mysql_handshake, exp_s]], f"{cid} my rebind {val}: {ex}")
                        my_rebind_log.append({"param": val, **_mysql_plan_cache_obs(h, m_c)})

                if order == "P->M->P":
                    _run_pg_rebind()
                    _run_my_rebind()
                    p_after = h.pg_exec_prepared(pg_c, "ver_shared", [], result_format=out_fmt)
                    _assert_pg_version_obs(
                        h, p_after, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=out_fmt, stage=f"{cid}.pg_after"
                    )
                else:
                    _run_my_rebind()
                    _run_pg_rebind()
                    m_after = m_c.stmt_execute(m2_stmt if m_c is m2 else m1_stmt, [])
                    _assert_mysql_version_res(
                        h, m_after, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage=f"{cid}.my_after"
                    )

                if pg_ref_ok:
                    h.mark_pg_reference_replayed(cid)
                if my_ref_ok:
                    h.mark_mysql_reference_replayed(cid)
                h.record_stage(
                    cid,
                    "interleaved_param_rebind",
                    "dual",
                    {"order": order, "pg_rebind_count": len(pg_rebind_log), "my_rebind_count": len(my_rebind_log)},
                    capability=CAPABILITY,
                )
                h.record_case(
                    cid,
                    {
                        "order": order,
                        "pg_rebind": pg_rebind_log,
                        "mysql_rebind": my_rebind_log,
                        "isolated": True,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=dual_ref_ok,
                    exact_reference_replayed=dual_exact_ok,
                )

            # ------------------------------------------------------------------
            # 6. Fresh reconnect persistence after heavy interleaving
            # ------------------------------------------------------------------
            pg_fresh = h.open_pg(db_d)
            m_fresh = h.open_mysql(db_d)
            try:
                obs_f = h.pg_exec_ok(pg_fresh, SHARED_SQL)
                _, f_pg_meta = _assert_pg_version_obs(
                    h, obs_f, expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage="reconnect.pg"
                )
                h.check(
                    h.pq.parameter_status(pg_fresh, "server_version") == "18.0 (AsterSQL)",
                    "pg_fresh startup server_version drifted",
                )
                h.check(m_fresh.server_version == mysql_handshake, "m_fresh handshake drifted")
                res_f = h.mysql_ok(m_fresh, SHARED_SQL)
                _, f_my_meta = _assert_mysql_version_res(
                    h, res_f, mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="reconnect.mysql"
                )
                if pg_ref_ok:
                    h.mark_pg_reference_replayed("reconnect-identity-persistence")
                if my_ref_ok:
                    h.mark_mysql_reference_replayed("reconnect-identity-persistence")
                h.record_stage(
                    "reconnect-identity-persistence",
                    "fresh_dual_reconnect",
                    "dual",
                    {
                        "pg_fresh_backend_pid": h.pq.backend_pid(pg_fresh),
                        "m_fresh_connection_id": m_fresh.connection_id,
                    },
                    capability=CAPABILITY,
                )
                h.record_case(
                    "reconnect-identity-persistence",
                    {
                        "pg_field": f_pg_meta,
                        "pg_startup_server_version": h.pq.parameter_status(pg_fresh, "server_version"),
                        "mysql_column": f_my_meta,
                        "mysql_handshake": m_fresh.server_version,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=dual_ref_ok,
                    exact_reference_replayed=dual_exact_ok,
                )
            finally:
                h.close_pg(pg_fresh)
                h.close_mysql(m_fresh)

            # ------------------------------------------------------------------
            # 7. PG Arity error boundary (42883) & cross-entry isolation + recovery
            # ------------------------------------------------------------------
            pg_e1 = _assert_pg_42883_obs(h, h.pg_exec(pg_a, "SELECT version(1::int4) AS v"), stage="pg_err.simple_int4")
            pg_en = _assert_pg_42883_obs(h, h.pg_exec(pg_a, "SELECT version(NULL::text) AS v"), stage="pg_err.simple_null")
            pg_eq = _assert_pg_42883_obs(
                h, h.pg_exec(pg_a, "SELECT pg_catalog.version(1::int4) AS v"), stage="pg_err.qualified_int4"
            )
            pg_ep = _assert_pg_42883_obs(
                h, h.pg_prepare(pg_a, "ver_bad_arity", "SELECT version(1::int4) AS v"), stage="pg_err.prepare"
            )
            h.check(h.pg_tx_status(pg_a) == "I", "pg_a must stay I after autocommit 42883")

            # Explicit transaction BEGIN -> 42883 -> E -> 25P02 -> ROLLBACK -> I -> recovery
            h.pg_exec_ok(pg_a, "BEGIN")
            h.check(h.pg_tx_status(pg_a) == "T", "pg_a BEGIN -> T")
            pg_etx = _assert_pg_42883_obs(h, h.pg_exec(pg_a, "SELECT version(1::int4) AS v"), stage="pg_err.explicit_tx")
            h.check(h.pg_tx_status(pg_a) == "E", "pg_a explicit tx -> E")
            pg_25p02 = h.pg_exec_err(pg_a, SHARED_SQL, expected_sqlstate="25P02")
            h.check(pg_25p02["fields"] == [] and pg_25p02["rows"] == [], f"25P02 must not emit rows: {pg_25p02}")
            # Peer PG B and MySQL M1 stay completely unaffected while PG A is in E
            h.check(h.pg_tx_status(pg_b) == "I", "pg_b must stay I while pg_a is E")
            _assert_pg_version_obs(
                h, h.pg_exec_prepared(pg_b, "ver_shared", [], result_format=0), expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage="pg_err.peer_pg_b"
            )
            _assert_mysql_version_res(
                h, m1.stmt_execute(m1_stmt, []), mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="pg_err.peer_m1"
            )
            h.pg_exec_ok(pg_a, "ROLLBACK")
            h.check(h.pg_tx_status(pg_a) == "I", "pg_a ROLLBACK -> I")
            _assert_pg_version_obs(
                h, h.pg_exec_ok(pg_a, SHARED_SQL), expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage="pg_err.rec_simple"
            )
            _assert_pg_version_obs(
                h, h.pg_exec_prepared(pg_a, "ver_shared", [], result_format=0), expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage="pg_err.rec_prepared"
            )
            if pg_ref_ok:
                h.mark_pg_reference_replayed("pg-arity-42883-and-recovery")
            h.record_stage(
                "pg-arity-42883-and-recovery",
                "pg_arity_error_and_recovery",
                "pg",
                {"sqlstate": pg_e1["sqlstate"], "explicit_tx_aborted_sqlstate": "25P02", "recovered": True},
                capability=CAPABILITY,
            )
            h.record_case(
                "pg-arity-42883-and-recovery",
                {
                    "simple_int4": pg_e1,
                    "simple_null": pg_en,
                    "qualified_int4": pg_eq,
                    "prepare_int4": pg_ep,
                    "explicit_tx": pg_etx,
                    "peer_isolated": True,
                    "recovered": True,
                },
                category="business",
                capability=CAPABILITY,
                dialect="pg",
                local_passed=True,
                reference_replayed=pg_ref_ok,
                exact_reference_replayed=pg_exact,
            )

            # ------------------------------------------------------------------
            # 8. MySQL Arity error boundary (1582 / 42000) & recovery
            # ------------------------------------------------------------------
            my_e1 = _assert_mysql_1582_err(h, m1.query("SELECT VERSION(1) AS v"), stage="my_err.com_query_1")
            my_en = _assert_mysql_1582_err(h, m1.query("SELECT VERSION(NULL) AS v"), stage="my_err.com_query_null")
            my_prep_stage, my_ep = _mysql_prepared_expect_1582(
                h, m1, "SELECT VERSION(1) AS v", stage="my_err.prepared_1"
            )
            h.mysql_ok(m1, "BEGIN")
            my_etx = _assert_mysql_1582_err(h, m1.query("SELECT VERSION(1) AS v"), stage="my_err.explicit_tx")
            h.mysql_ok(m1, "ROLLBACK")
            # Peer M2 and PG A/B unaffected; M1 recovers on both COM_QUERY and prepared statement
            _assert_mysql_version_res(
                h, m2.stmt_execute(m2_stmt, []), mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="my_err.peer_m2"
            )
            _assert_pg_version_obs(
                h, h.pg_exec_prepared(pg_a, "ver_shared", [], result_format=0), expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage="my_err.peer_pg_a"
            )
            _assert_mysql_version_res(
                h, h.mysql_ok(m1, SHARED_SQL), mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="my_err.rec_query"
            )
            _assert_mysql_version_res(
                h, m1.stmt_execute(m1_stmt, []), mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="my_err.rec_prepared"
            )
            if my_ref_ok:
                h.mark_mysql_reference_replayed("mysql-arity-1582-and-recovery")
            h.record_stage(
                "mysql-arity-1582-and-recovery",
                "mysql_arity_error_and_recovery",
                "mysql",
                {
                    "error_code": my_e1["error_code"],
                    "sqlstate": my_e1["sqlstate"],
                    "prepared_fail_stage": my_prep_stage,
                    "recovered": True,
                },
                capability=CAPABILITY,
            )
            h.record_case(
                "mysql-arity-1582-and-recovery",
                {
                    "com_query_1": my_e1,
                    "com_query_null": my_en,
                    "prepared_1": {"stage": my_prep_stage, **my_ep},
                    "explicit_tx": my_etx,
                    "peer_isolated": True,
                    "recovered": True,
                },
                category="business",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=my_ref_ok,
                exact_reference_replayed=my_ref_ok,
            )
        finally:
            m1.stmt_close(m1_stmt)
            m2.stmt_close(m2_stmt)
            m1.stmt_close(m1_rb_stmt)
            m2.stmt_close(m2_rb_stmt)

        # ------------------------------------------------------------------
        # 9. Side-effect snapshot check & independent post-run verification
        # ------------------------------------------------------------------
        snap_after = _full_snapshot(h, pg_a, pg_b, m1, m2, "snapshot_after")
        h.check(snap_after == snap_before, f"before/after snapshot drifted: {snap_before} != {snap_after}")
        h.check(h.pg_tx_status(pg_a) == "I" and h.pg_tx_status(pg_b) == "I", "PG A/B not idle")
        h.check(m1.ping()["ok"] and m2.ping()["ok"], "MySQL M1/M2 ping failed")

        h.close_pg(pg_a)
        h.close_pg(pg_b)
        h.close_mysql(m1)
        h.close_mysql(m2)

        # Independent post-run connections verify state, identity & zero leakage
        pg_v = h.open_pg(db_d)
        m_v = h.open_mysql(db_d)
        try:
            h.check(h.pg_read_ordered_rows(pg_v, "public.t")["rows_text"] == [["1", "10"]], "post-verify PG public.t")
            h.check(h.mysql_read_ordered_rows(m_v, db_d, "t")["rows"] == [["1", "10"]], "post-verify M D.t")
            h.check(h.mysql_read_ordered_rows(m_v, db_e, "t")["rows"] == [["1", "90"]], "post-verify M E.t")
            _check_no_shadow_objects_pg(h, pg_v, "post_verify.pg_shadow")
            _check_no_shadow_objects_mysql(h, m_v, "post_verify.my_shadow")
            _assert_pg_version_obs(
                h, h.pg_exec_ok(pg_v, SHARED_SQL), expected_pg_env, mysql_handshake, ref_pg_version=ref_pg_version, baseline=pg_baseline, fmt=0, stage="post_verify.pg_ver"
            )
            _assert_mysql_version_res(
                h, h.mysql_ok(m_v, SHARED_SQL), mysql_handshake, expected_mysql_env, pg_version=pg_baseline, stage="post_verify.my_ver"
            )
            h.check(m_v.ping()["ok"], "post-verify MySQL ping failed")
        finally:
            h.close_pg(pg_v)
            h.close_mysql(m_v)

        h.mark_cleanup_verified()
        h.record_stage(
            "cleanup-and-snapshot-after",
            "independent_post_run_cleanup_check",
            "dual",
            {"snapshot_unchanged": True, "independent_connections_verified": True},
            capability=CAPABILITY,
        )
        h.record_case(
            "cleanup-and-snapshot-after",
            {
                "snapshot": snap_after,
                "snapshot_unchanged": True,
                "independent_connections_verified": True,
            },
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )

    print(json.dumps({"task_id": TASK_ID, "status": "ok"}))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
