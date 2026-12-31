# Copyright 2026 AsterSQL.
"""Task 18: TIDB_VERSION dual-entry policy (FUNC-MY-ADMIN).

Verifies over real dual-entry TCP listeners (system libpq + RawPgWire + real MySQL wire):
- Unique DB D (`t`: [(1, 10)]) and sentinel DB E (`t`: [(1, 90)]) share the same AsterSQL Server.
- Bidirectional RW + catalog/column-origin + object-shadowing checks prove PG `public.t` == MySQL `D.t`
  while `E.t` stays an untouched sentinel and no user routine shadows `tidb_version`.
- Two independent PG physical connections A & B (`backend_pid` distinct, `dbname=D`, `READ COMMITTED`,
  initial tx state `I`) and同进程 MySQL connection M (`database=D`, `READ COMMITTED`, `autocommit=1`).
- MySQL entry (`COM_QUERY` & `COM_STMT_PREPARE`/`COM_STMT_EXECUTE` reuse, plus `WHERE false`):
  - `PG20_EXPECTED_TIDB_INFO` MUST be non-empty (no silent skip on missing build identity).
  - `SELECT TIDB_VERSION() AS v` returns non-NULL exact match to `PG20_EXPECTED_TIDB_INFO`
    (from `pkg/util/printer/printer.rs::GetTiDBInfo`) with full 11-field `ColumnDefinition41`
    metadata (`catalog="def"`, `schema/table/org_table/org_name=""`, `name="v"`,
    `type_code=253`, `flags=1 (NOT_NULL)`, `charset=46`, `length=len(utf8)*4`, `decimals=31`,
    `warnings=0`).
  - Distinguishes prepared statement object reuse (3x same `stmt_id`) from actual plan-cache hit
    (`@@last_plan_from_cache` & `SHOW WARNINGS`).
  - `SELECT TIDB_VERSION(NULL) AS v` (and 2-arg form) fails with `1582 / 42000`, zero columns/rows,
    and recovers cleanly on both MySQL and PG.
- PG entry (`default`, `3.0`, `3.2`; Simple Q, Extended `PQprepare`/`PQexecParams` with `$1::text`
  rebind attempts, `WHERE false`, explicit `BEGIN` -> `E` -> `ROLLBACK`, and RawPgWire `3.0`/`3.2`):
  - Unqualified & `pg_catalog.`-qualified zero-arg, `NULL::text`, and `$1::text` calls all fail
    with SQLSTATE `42883` (`S=ERROR`, `V=ERROR`, `H` & `P` present, no `D`), strictly `[E, Z]`
    on raw wire, zero `T`/`D` frames, zero admin/build-info leakage, and full recovery on both sides.
- Bidirectional interleaving: `PG -> MySQL -> PG` and `MySQL -> PG -> MySQL` with prepared reuse,
  rebind controls, role/effective-privilege/setting/data snapshot invariance.
- Reference differential replay:
  - PG reference via `PG18_REFERENCE_DSN` (dual connections + RawPgWire `3.0`/`3.2`).
  - TiDB reference via `TIDB_REFERENCE_HOST`/`TIDB_REFERENCE_PORT` (real TiDB or repo Go build;
    plain MySQL is NEVER substituted).
- Failure-safe cleanup + independent post-run connection verification before marking cleanup verified.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import signal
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
    build_describe,
    build_parse,
    mysql_col_meta,
    parse_coexist_args,
    parse_error_fields,
    pg_field_meta,
    redact_text,
)

CAPABILITY = "FUNC-MY-ADMIN.tidb_version_entry_policy"

PG_CORE_REJECTED_FORMS: list[tuple[str, str]] = [
    ("unqualified_zero", "SELECT tidb_version() AS v"),
    ("qualified_zero", "SELECT pg_catalog.tidb_version() AS v"),
    ("unqualified_null_text", "SELECT tidb_version(NULL::text) AS v"),
    ("qualified_null_text", "SELECT pg_catalog.tidb_version(NULL::text) AS v"),
]

PG_PARAM_REJECTED_FORMS: list[tuple[str, str]] = [
    ("unqualified_param_text", "SELECT tidb_version($1::text) AS v"),
    ("qualified_param_text", "SELECT pg_catalog.tidb_version($1::text) AS v"),
]


def _check_no_admin_leak(
    h: CoexistHarness,
    text: str,
    expected_tidb_info: str,
    *,
    context: str = "",
) -> None:
    prefix = f"[{context}] " if context else ""
    h.check("Release Version:" not in text, f"{prefix}admin leak 'Release Version:' in {text!r}")
    h.check("Edition:" not in text, f"{prefix}admin leak 'Edition:' in {text!r}")
    h.check("Kernel Type:" not in text, f"{prefix}admin leak 'Kernel Type:' in {text!r}")
    first_line = expected_tidb_info.splitlines()[0] if expected_tidb_info else ""
    if first_line:
        h.check(first_line not in text, f"{prefix}admin leak build header in {text!r}")


def _assert_pg_42883_obs(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_tidb_info: str,
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{prefix}expected PGRES_FATAL_ERROR: {obs}")
    h.check(obs["fields"] == [], f"{prefix}PG error must not return RowDescription fields: {obs}")
    h.check(obs["rows"] == [], f"{prefix}PG error must not return DataRow payload: {obs}")
    h.check(obs["rows_text"] == [], f"{prefix}PG error must not return text rows: {obs}")
    errs = obs["errors"]
    h.check(errs.get("C") == "42883", f"{prefix}expected SQLSTATE 42883: {errs}")
    h.check(errs.get("S") == "ERROR", f"{prefix}expected severity S=ERROR: {errs}")
    h.check(errs.get("V") == "ERROR", f"{prefix}expected non-localized V=ERROR: {errs}")
    msg = errs.get("M") or ""
    h.check(bool(msg.strip()), f"{prefix}expected non-empty error message M: {errs}")
    h.check(not errs.get("D"), f"{prefix}42883 should not emit Detail D: {errs}")
    h.check(bool(errs.get("H")), f"{prefix}42883 should emit Hint H: {errs}")
    h.check(bool(errs.get("P")), f"{prefix}42883 should emit Position P: {errs}")
    _check_no_admin_leak(
        h,
        json.dumps(errs, ensure_ascii=False),
        expected_tidb_info,
        context=context,
    )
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
    expected_tidb_info: str,
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    tags = [t for t, _ in msgs]
    h.check(tags == [b"E", b"Z"], f"{prefix}wire tags must be strictly [E, Z]: {tags!r}")
    h.check(msgs[1][1] == expected_tx, f"{prefix}wire ReadyForQuery mismatch: {msgs[1][1]!r}")
    ef = parse_error_fields(msgs[0][1])
    h.check(ef.get("C") == "42883", f"{prefix}wire SQLSTATE 42883 mismatch: {ef}")
    h.check(ef.get("S") == "ERROR", f"{prefix}wire severity S=ERROR mismatch: {ef}")
    h.check(ef.get("V") == "ERROR", f"{prefix}wire severity V=ERROR mismatch: {ef}")
    h.check(bool((ef.get("M") or "").strip()), f"{prefix}wire message M empty: {ef}")
    h.check("D" not in ef, f"{prefix}wire 42883 should not emit D: {ef}")
    h.check("H" in ef and bool(ef["H"]), f"{prefix}wire 42883 should emit H: {ef}")
    h.check("P" in ef and bool(ef["P"]), f"{prefix}wire 42883 should emit P: {ef}")
    _check_no_admin_leak(
        h,
        json.dumps(ef, ensure_ascii=False),
        expected_tidb_info,
        context=context,
    )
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


def _assert_pg_recovery(
    h: CoexistHarness,
    pg_conn: Any,
    expected_tidb_info: str,
    *,
    expected_version: str | None = None,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(h.pg_tx_status(pg_conn) == "I", f"{prefix}PG must be idle I for recovery")
    obs = h.pg_exec_ok(pg_conn, "SELECT 1::int4 AS v")
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}PG recovery status: {obs}")
    f = pg_field_meta(obs)[0]
    h.check(
        f["name"] == "v"
        and f["oid"] == OID_INT4
        and f["size"] == 4
        and f["mod"] == -1
        and f["format"] == 0
        and f["table"] == 0
        and f["attribute"] == 0,
        f"{prefix}PG recovery int4 field meta: {f}",
    )
    h.check(obs["rows_text"] == [["1"]], f"{prefix}PG recovery rows: {obs}")

    coal = h.pg_exec_ok(pg_conn, "SELECT coalesce(NULL::int4, 7::int4) AS v")
    cf = pg_field_meta(coal)[0]
    h.check(
        cf["name"] == "v" and cf["oid"] == OID_INT4 and cf["size"] == 4 and cf["mod"] == -1,
        f"{prefix}PG coalesce field meta: {cf}",
    )
    h.check(coal["rows_text"] == [["7"]], f"{prefix}PG coalesce rows: {coal}")

    ver = h.pg_exec_ok(pg_conn, "SELECT version() AS v")
    ver_val = ver["rows_text"][0][0]
    h.check(ver_val is not None and len(ver_val) > 0, f"{prefix}PG version() empty: {ver}")
    h.check(ver_val.startswith("PostgreSQL"), f"{prefix}PG version() must identify PostgreSQL: {ver_val!r}")
    h.check(ver_val != expected_tidb_info, f"{prefix}PG version() must not equal bare GetTiDBInfo: {ver_val!r}")
    if expected_version is not None:
        h.check(ver_val == expected_version, f"{prefix}PG version() drifted: {ver_val!r} != {expected_version!r}")
    return {"int4_field": f, "coalesce_val": "7", "pg_version": ver_val}


def _assert_mysql_tidb_version_meta(
    h: CoexistHarness,
    col: dict[str, Any],
    expected_utf8_len: int,
    *,
    strict_local: bool = True,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(col["catalog"] == "def", f"{prefix}MySQL catalog mismatch: {col}")
    h.check(col["schema"] == "", f"{prefix}MySQL expr schema must be empty: {col}")
    h.check(col["table"] == "", f"{prefix}MySQL expr table must be empty: {col}")
    h.check(col["org_table"] == "", f"{prefix}MySQL expr org_table must be empty: {col}")
    h.check(col["name"] == "v", f"{prefix}MySQL col name mismatch: {col}")
    h.check(col["org_name"] == "", f"{prefix}MySQL expr org_name must be empty: {col}")
    h.check(
        col["type_code"] == MYSQL_TYPE_VAR_STRING,
        f"{prefix}MySQL type_code must be VAR_STRING(253): {col}",
    )
    h.check(
        (col["flags"] & MYSQL_NOT_NULL_FLAG) != 0,
        f"{prefix}MySQL TIDB_VERSION must have NOT_NULL_FLAG: {col}",
    )
    h.check(col["decimals"] == 31, f"{prefix}MySQL decimals must be 31: {col}")
    h.check(col["length"] > 0, f"{prefix}MySQL length must be > 0: {col}")
    if strict_local:
        h.check(col["flags"] == MYSQL_NOT_NULL_FLAG, f"{prefix}MySQL local flags must be 1: {col}")
        h.check(col["charset"] == 46, f"{prefix}MySQL local charset must be 46 (utf8mb4_bin): {col}")
        h.check(
            col["length"] == expected_utf8_len * 4,
            f"{prefix}MySQL local length must equal utf8_len*4 ({expected_utf8_len * 4}): {col}",
        )
    else:
        # Reference TiDB build may use utf8mb4 (45/46/255 -> 4 bytes/char) or utf8 (33 -> 3 bytes/char).
        h.check(
            col["length"] in (expected_utf8_len * 4, expected_utf8_len * 3, expected_utf8_len),
            f"{prefix}TiDB ref length unexpected vs utf8_len={expected_utf8_len}: {col}",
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


def _assert_mysql_tidb_version_res(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_info: str,
    *,
    expect_empty: bool = False,
    baseline: str | None = None,
    strict_local: bool = True,
    context: str = "",
) -> tuple[str | None, dict[str, Any]]:
    prefix = f"[{context}] " if context else ""
    h.check(bool(res["ok"]), f"{prefix}MySQL TIDB_VERSION query failed: {res}")
    h.check(res["warnings"] == 0, f"{prefix}MySQL TIDB_VERSION unexpected warnings: {res}")
    cols = mysql_col_meta(res)
    h.check(len(cols) == 1, f"{prefix}MySQL TIDB_VERSION expected 1 column: {cols}")
    if expect_empty:
        h.check(res["rows"] == [], f"{prefix}WHERE false must return 0 rows: {res}")
        meta = _assert_mysql_tidb_version_meta(
            h,
            cols[0],
            len(expected_info.encode("utf-8")),
            strict_local=strict_local,
            context=context,
        )
        return None, meta
    h.check(
        len(res["rows"]) == 1 and len(res["rows"][0]) == 1,
        f"{prefix}MySQL TIDB_VERSION expected 1x1 result: {res}",
    )
    val = res["rows"][0][0]
    h.check(val is not None and len(val) > 0, f"{prefix}MySQL TIDB_VERSION returned NULL/empty: {res}")
    assert val is not None
    h.check(
        "Release Version:" in val and "Edition:" in val and "Kernel Type:" in val,
        f"{prefix}MySQL TIDB_VERSION missing standard build headers: {val!r}",
    )
    if strict_local:
        h.check(
            bool(expected_info.strip()),
            f"{prefix}PG20_EXPECTED_TIDB_INFO must not be empty (comparison cannot be skipped)",
        )
        h.check(
            val == expected_info,
            f"{prefix}MySQL TIDB_VERSION != PG20_EXPECTED_TIDB_INFO: got_len={len(val)}, expected_len={len(expected_info)}",
        )
    if baseline is not None:
        h.check(val == baseline, f"{prefix}MySQL TIDB_VERSION drifted from baseline")
    meta = _assert_mysql_tidb_version_meta(
        h,
        cols[0],
        len(val.encode("utf-8")),
        strict_local=strict_local,
        context=context,
    )
    return val, meta


def _assert_mysql_arity_err(
    h: CoexistHarness,
    res: dict[str, Any],
    *,
    expected_code: int = 1582,
    expected_sqlstate: str = "42000",
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(not res["ok"], f"{prefix}expected MySQL arity error: {res}")
    h.check(res["error_code"] == expected_code, f"{prefix}error_code mismatch: {res}")
    h.check(res["sqlstate"] == expected_sqlstate, f"{prefix}sqlstate mismatch: {res}")
    h.check(res["columns"] == [], f"{prefix}MySQL error must not return columns: {res}")
    h.check(res["rows"] == [], f"{prefix}MySQL error must not return rows: {res}")
    msg = res.get("message") or ""
    h.check(
        "parameter count" in msg.lower() or "arguments" in msg.lower(),
        f"{prefix}unexpected MySQL arity diagnostic: {msg!r}",
    )
    return {
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": msg,
        "status_flags": res.get("status_flags", 0),
        "warnings": res.get("warnings", 0),
    }


def _mysql_prepared_expect_arity_err(
    h: CoexistHarness,
    m: MysqlWireClient,
    sql: str,
    *,
    context: str = "",
) -> tuple[str, dict[str, Any]]:
    prep = m.stmt_prepare(sql)
    if not prep["ok"]:
        diag = _assert_mysql_arity_err(h, prep, context=f"{context}.prepare")
        return "com_stmt_prepare", diag
    stmt_id = prep["stmt_id"]
    try:
        ex = m.stmt_execute(stmt_id, [])
        diag = _assert_mysql_arity_err(h, ex, context=f"{context}.execute")
        return "com_stmt_execute", diag
    finally:
        m.stmt_close(stmt_id)


def _assert_mysql_ordered_t(
    h: CoexistHarness,
    m: MysqlWireClient,
    db_name: str,
    expected_v: str,
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    ordered = h.mysql_read_ordered_rows(m, db_name, "t")
    h.check(ordered["rows"] == [["1", expected_v]], f"{prefix}{db_name}.t rows mismatch: {ordered}")
    h.check(ordered["warnings"] == 0, f"{prefix}{db_name}.t warnings: {ordered}")
    h.check(len(ordered["columns"]) == 2, f"{prefix}{db_name}.t col count: {ordered}")
    for idx, exp_name in enumerate(("id", "v")):
        col = ordered["columns"][idx]
        h.check(col["catalog"] == "def" and col["schema"] == db_name, f"{prefix}col[{idx}] origin: {col}")
        h.check(col["table"] == "t" and col["org_table"] == "t", f"{prefix}col[{idx}] table: {col}")
        h.check(col["name"] == exp_name and col["org_name"] == exp_name, f"{prefix}col[{idx}] name: {col}")
        h.check(col["type_code"] == MYSQL_TYPE_LONG, f"{prefix}col[{idx}] type_code: {col}")
    return ordered


def _capture_pg_role_privs(h: CoexistHarness, pg_conn: Any, db_name: str) -> dict[str, Any]:
    roles = h.pg_exec_ok(
        pg_conn,
        "SELECT session_user, current_user, current_role, "
        "pg_has_role(current_user, current_user, 'USAGE'), "
        "pg_has_role(current_user, current_user, 'MEMBER')",
    )["rows_text"][0]
    sp = h.pg_exec_ok(pg_conn, "SHOW search_path")["rows_text"][0][0]
    iso = h.pg_exec_ok(pg_conn, "SHOW transaction_isolation")["rows_text"][0][0]
    ver = h.pg_exec_ok(pg_conn, "SELECT version() AS v")["rows_text"][0][0]
    return {
        "database": db_name,
        "roles": roles[:3],
        "privileges": {
            "role_usage": roles[3],
            "role_member": roles[4],
        },
        "search_path": sp,
        "transaction_isolation": iso,
        "version": ver,
        "tx_status": h.pg_tx_status(pg_conn),
    }


def _snapshot_all(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    m: MysqlWireClient,
    *,
    context: str = "",
) -> dict[str, Any]:
    pg_a_state = _capture_pg_role_privs(h, pg_a, h.db_d)
    pg_b_state = _capture_pg_role_privs(h, pg_b, h.db_d)
    my_row = h.mysql_ok(
        m,
        "SELECT DATABASE(), CURRENT_USER(), @@transaction_isolation, @@autocommit, @@sql_mode",
    )["rows"][0]
    my_grants = h.mysql_ok(m, "SHOW GRANTS")["rows"]
    d_pg = h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"]
    d_my = _assert_mysql_ordered_t(h, m, h.db_d, "10", context=f"{context}.d")["rows"]
    e_my = _assert_mysql_ordered_t(h, m, h.db_e, "90", context=f"{context}.e")["rows"]
    h.check(d_pg == [["1", "10"]], f"[{context}] PG public.t mismatch: {d_pg}")
    return {
        "pg_a": pg_a_state,
        "pg_b": pg_b_state,
        "mysql": {
            "database": my_row[0],
            "current_user": my_row[1],
            "transaction_isolation": my_row[2],
            "autocommit": my_row[3],
            "sql_mode": my_row[4],
            "grants": my_grants,
        },
        "d_rows_pg": d_pg,
        "d_rows_mysql": d_my,
        "e_rows_mysql": e_my,
    }


def _parse_pg_dsn_endpoint(dsn: str) -> tuple[str, int, str, str] | None:
    """Parse (host, port, user, dbname) in memory from PG18_REFERENCE_DSN without logging."""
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


def _replay_pg_reference(
    h: CoexistHarness,
    expected_tidb_info: str,
) -> tuple[dict[str, Any] | None, bool]:
    """Replay all PG rejection forms, explicit tx E->ROLLBACK, and RawPgWire 3.0/3.2 on PG reference."""
    ref_a = h.open_pg_reference()
    if ref_a is None:
        return None, False
    ref_b = h.open_pg_reference_extra()
    h.check(ref_b is not None, "PG reference extra connection B failed")

    core_simple: dict[str, dict[str, Any]] = {}
    core_ext: dict[str, dict[str, Any]] = {}
    where_false_res: dict[str, dict[str, Any]] = {}
    param_ext: dict[str, dict[str, Any]] = {}
    wire_res: dict[str, dict[str, Any]] = {}

    for conn_label, conn in (("ref_a", ref_a), ("ref_b", ref_b)):
        h.pg_exec_ok(
            conn,
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
        )
        h.check(
            h.pg_exec_ok(conn, "SHOW transaction_isolation")["rows_text"] == [["read committed"]],
            f"PG ref {conn_label} iso mismatch",
        )

    for idx, (label, sql) in enumerate(PG_CORE_REJECTED_FORMS):
        conn = ref_a if idx % 2 == 0 else ref_b
        err_s = _assert_pg_42883_obs(
            h, h.pg_exec(conn, sql), expected_tidb_info, context=f"ref_pg.simple.{label}"
        )
        h.check(h.pg_tx_status(conn) == "I", f"ref_pg simple tx_status ({label})")
        core_simple[label] = err_s

        prep = h.pg_prepare(conn, f"ref_t18_core_{idx}", sql)
        err_p = _assert_pg_42883_obs(
            h, prep, expected_tidb_info, context=f"ref_pg.parse.{label}"
        )
        h.check(h.pg_tx_status(conn) == "I", f"ref_pg parse tx_status ({label})")
        core_ext[label] = err_p

        wf_sql = f"{sql} WHERE false"
        err_wf = _assert_pg_42883_obs(
            h, h.pg_exec(conn, wf_sql), expected_tidb_info, context=f"ref_pg.where_false.{label}"
        )
        where_false_res[label] = err_wf

    for idx, (label, sql) in enumerate(PG_PARAM_REJECTED_FORMS):
        conn = ref_a if idx == 0 else ref_b
        prep = h.pg_prepare(conn, f"ref_t18_param_{idx}", sql, param_types=[OID_TEXT])
        err_p = _assert_pg_42883_obs(
            h, prep, expected_tidb_info, context=f"ref_pg.param_parse.{label}"
        )
        ep = h.pg_exec_params(
            conn,
            sql,
            param_types=[OID_TEXT],
            param_values=["probe"],
            param_formats=[0],
            result_format=0,
        )
        err_ep = _assert_pg_42883_obs(
            h, ep, expected_tidb_info, context=f"ref_pg.param_exec.{label}"
        )
        param_ext[label] = {"prepare": err_p, "exec_params": err_ep}

    # Explicit transaction E -> ROLLBACK -> I -> recovery on ref_a, ref_b stays I
    h.pg_exec_ok(ref_a, "BEGIN")
    h.check(h.pg_tx_status(ref_a) == "T", "ref_pg BEGIN tx_status")
    err_tx = _assert_pg_42883_obs(
        h,
        h.pg_exec(ref_a, "SELECT pg_catalog.tidb_version() AS v"),
        expected_tidb_info,
        context="ref_pg.explicit_tx",
    )
    h.check(h.pg_tx_status(ref_a) == "E", "ref_pg explicit tx must enter E")
    h.check(h.pg_tx_status(ref_b) == "I", "ref_pg B must stay I while A is E")
    h.check(
        h.pg_exec_ok(ref_b, "SELECT 1::int4 AS v")["rows_text"] == [["1"]],
        "ref_pg B healthy during A error",
    )
    h.pg_exec_ok(ref_a, "ROLLBACK")
    h.check(h.pg_tx_status(ref_a) == "I", "ref_pg ROLLBACK must return to I")
    h.check(
        h.pg_exec_ok(ref_a, "SELECT 1::int4 AS v")["rows_text"] == [["1"]],
        "ref_pg A recovery after ROLLBACK",
    )

    # RawPgWire 3.0 & 3.2 replay against PG reference when TCP endpoint is available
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
                per_form: dict[str, Any] = {}
                for f_idx, (label, sql) in enumerate(PG_CORE_REJECTED_FORMS):
                    wire.send_msg(b"Q", sql.encode("utf-8") + b"\x00")
                    qm = wire.read_until_ready()
                    q_obs = _assert_pg_42883_wire(
                        h, qm, b"I", expected_tidb_info, context=f"ref_pg.wire.{proto_label}.q.{label}"
                    )
                    wire.send_msg(b"P", build_parse(f"ref_w_{f_idx}", sql, []))
                    wire.send_msg(b"S", b"")
                    pm = wire.read_until_ready()
                    p_obs = _assert_pg_42883_wire(
                        h, pm, b"I", expected_tidb_info, context=f"ref_pg.wire.{proto_label}.p.{label}"
                    )
                    per_form[label] = {"simple": q_obs, "parse": p_obs}
                for f_idx, (label, sql) in enumerate(PG_PARAM_REJECTED_FORMS):
                    wire.send_msg(b"P", build_parse(f"ref_wp_{f_idx}", sql, [OID_TEXT]))
                    wire.send_msg(b"S", b"")
                    pm = wire.read_until_ready()
                    p_obs = _assert_pg_42883_wire(
                        h, pm, b"I", expected_tidb_info, context=f"ref_pg.wire.{proto_label}.param.{label}"
                    )
                    per_form[label] = {"parse": p_obs}
                wire_res[proto_label] = per_form
            finally:
                try:
                    wire.send_msg(b"X", b"")
                except OSError:
                    pass
                wire.close()

    pg_exact = h.mark_pg_reference_replayed("t18_reference_pg_replay")
    ref_summary = {
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "exact_180006": pg_exact,
        "core_simple": core_simple,
        "core_extended_parse": core_ext,
        "where_false": where_false_res,
        "param_extended": param_ext,
        "explicit_tx": err_tx,
        "raw_wire_protocols": sorted(wire_res.keys()),
        "raw_wire": wire_res,
    }
    h.record_case(
        "t18_reference_pg_replay",
        ref_summary,
        category="probe",
        capability=CAPABILITY,
        dialect="pg",
        local_passed=True,
        reference_replayed=True,
        exact_reference_replayed=pg_exact,
        cleanup_verified=True,
    )
    return ref_summary, pg_exact


def _replay_tidb_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay TIDB_VERSION() and TIDB_VERSION(NULL) against a real TiDB / Go build reference.

    Plain MySQL 8.0 is NEVER substituted for TiDB admin function reference.
    """
    tidb_host = os.environ.get("TIDB_REFERENCE_HOST", "").strip()
    tidb_port = os.environ.get("TIDB_REFERENCE_PORT", "").strip()
    if not tidb_host or not tidb_port:
        gap = "tidb_reference (TIDB_REFERENCE_HOST/PORT not set; plain MySQL not substituted)"
        h.reference_classification["tidb"] = {
            "status": "missing",
            "observed_version": "",
            "replayed_cases": [],
            "gap_reason": gap,
        }
        h.reference_classification["mysql"] = {
            "status": "missing",
            "observed_version": "",
            "replayed_cases": [],
            "gap_reason": gap,
            "reference_engine_required": "tidb",
        }
        if gap not in h.unverified:
            h.unverified.append(gap)
        return None

    tidb_user = os.environ.get("TIDB_REFERENCE_USER", "root")
    tidb_pw = os.environ.get("TIDB_REFERENCE_PASSWORD", "")
    ref_tidb = MysqlWireClient(tidb_host, int(tidb_port), tidb_user, tidb_pw)
    h._mysql_conns.append(ref_tidb)

    r_ok = ref_tidb.query("SELECT TIDB_VERSION() AS v")
    ref_val, ref_meta = _assert_mysql_tidb_version_res(
        h,
        r_ok,
        expected_info="",
        strict_local=False,
        context="ref_tidb.com_query",
    )
    assert ref_val is not None
    r_wf = ref_tidb.query("SELECT TIDB_VERSION() AS v WHERE false")
    _, ref_wf_meta = _assert_mysql_tidb_version_res(
        h,
        r_wf,
        expected_info=ref_val,
        expect_empty=True,
        strict_local=False,
        context="ref_tidb.where_false",
    )

    prep = ref_tidb.stmt_prepare("SELECT TIDB_VERSION() AS v")
    h.check(
        bool(prep["ok"]) and prep["num_params"] == 0 and prep["num_columns"] == 1,
        f"ref_tidb stmt_prepare failed: {prep}",
    )
    ref_prep_meta = _assert_mysql_tidb_version_meta(
        h,
        prep["column_defs"][0],
        len(ref_val.encode("utf-8")),
        strict_local=False,
        context="ref_tidb.stmt_prepare",
    )
    stmt_id = prep["stmt_id"]
    ref_exec_metas: list[dict[str, Any]] = []
    try:
        for run_idx in range(3):
            ex = ref_tidb.stmt_execute(stmt_id, [])
            _, em = _assert_mysql_tidb_version_res(
                h,
                ex,
                expected_info=ref_val,
                baseline=ref_val,
                strict_local=False,
                context=f"ref_tidb.stmt_exec_{run_idx + 1}",
            )
            ref_exec_metas.append(em)
    finally:
        ref_tidb.stmt_close(stmt_id)

    err_q = _assert_mysql_arity_err(
        h, ref_tidb.query("SELECT TIDB_VERSION(NULL) AS v"), context="ref_tidb.arity_query"
    )
    err_q2 = _assert_mysql_arity_err(
        h, ref_tidb.query("SELECT TIDB_VERSION(1, 2) AS v"), context="ref_tidb.arity_query_2arg"
    )
    prep_stage, err_p = _mysql_prepared_expect_arity_err(
        h, ref_tidb, "SELECT TIDB_VERSION(NULL) AS v", context="ref_tidb.arity_prepared"
    )
    rec = ref_tidb.query("SELECT TIDB_VERSION() AS v")
    _assert_mysql_tidb_version_res(
        h,
        rec,
        expected_info=ref_val,
        baseline=ref_val,
        strict_local=False,
        context="ref_tidb.recovery",
    )

    h.reference_info["tidb"] = {
        "handshake": ref_tidb.server_version,
        "tidb_version_len": len(ref_val),
        "tidb_version_header": ref_val.splitlines()[0] if ref_val else "",
        "com_query_col": ref_meta,
        "where_false_col": ref_wf_meta,
        "prepared_col": ref_prep_meta,
        "arity_query": err_q,
        "arity_query_2arg": err_q2,
        "arity_prepared": {"stage": prep_stage, **err_p},
    }
    h.reference_classification["tidb"] = {
        "status": "replayed",
        "observed_version": ref_tidb.server_version,
        "replayed_cases": ["t18_reference_tidb_replay"],
        "gap_reason": "",
    }
    # Align harness mysql reference slot with real TiDB reference (required by task 18).
    h.reference_classification["mysql"] = {
        "status": "replayed",
        "observed_version": ref_tidb.server_version,
        "replayed_cases": ["t18_reference_tidb_replay"],
        "gap_reason": "",
        "reference_engine": "tidb",
    }
    h.record_case(
        "t18_reference_tidb_replay",
        h.reference_info["tidb"],
        category="probe",
        capability=CAPABILITY,
        dialect="mysql",
        local_passed=True,
        reference_replayed=True,
        exact_reference_replayed=True,
        cleanup_verified=True,
    )
    return h.reference_info["tidb"]


def _mark_tidb_replayed(h: CoexistHarness, case_id: str) -> None:
    for key in ("tidb", "mysql"):
        cls = h.reference_classification.get(key)
        if cls and cls.get("status") == "replayed":
            if case_id not in cls["replayed_cases"]:
                cls["replayed_cases"].append(case_id)


def _compare_mysql_meta_with_tidb_ref(
    h: CoexistHarness,
    local_meta: dict[str, Any],
    ref_tidb: dict[str, Any] | None,
    *,
    label: str = "",
) -> dict[str, Any]:
    if ref_tidb is None:
        return {"compared": False, "reason": "tidb_reference_missing"}
    ref_col = ref_tidb["com_query_col"]
    for key in (
        "catalog",
        "schema",
        "table",
        "org_table",
        "name",
        "org_name",
        "type_code",
        "decimals",
    ):
        h.check(
            local_meta[key] == ref_col[key],
            f"[{label}] TiDB ref col '{key}' mismatch: local={local_meta[key]!r} ref={ref_col[key]!r}",
        )
    h.check(
        bool(local_meta["flags"] & MYSQL_NOT_NULL_FLAG)
        == bool(ref_col["flags"] & MYSQL_NOT_NULL_FLAG),
        f"[{label}] TiDB ref NOT_NULL flag mismatch: local={local_meta['flags']} ref={ref_col['flags']}",
    )
    deltas: dict[str, Any] = {}
    for key in ("flags", "charset", "length"):
        if local_meta[key] != ref_col[key]:
            deltas[key] = {"local": local_meta[key], "ref": ref_col[key]}
    return {"compared": True, "ref_col": ref_col, "deltas": deltas}


def _compare_pg_42883_with_ref(
    h: CoexistHarness,
    local_err: dict[str, Any],
    ref_err: dict[str, Any] | None,
    *,
    label: str = "",
) -> dict[str, Any]:
    if ref_err is None:
        return {"compared": False, "reason": "pg_reference_missing"}
    for key in ("sqlstate", "severity", "severity_nonlocal", "has_detail", "has_hint"):
        h.check(
            local_err[key] == ref_err[key],
            f"[{label}] PG ref '{key}' mismatch: local={local_err[key]!r} ref={ref_err[key]!r}",
        )
    deltas: dict[str, Any] = {}
    for key in ("message", "position"):
        if local_err.get(key) != ref_err.get(key):
            deltas[key] = {"local": local_err.get(key), "ref": ref_err.get(key)}
    return {"compared": True, "ref": ref_err, "deltas": deltas}


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    expected_tidb_info = os.environ.get("PG20_EXPECTED_TIDB_INFO", "")

    with CoexistHarness(
        "pg20_18_tidb_version", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        # Must NOT silently skip GetTiDBInfo equality check.
        h.check(
            bool(expected_tidb_info.strip()),
            "PG20_EXPECTED_TIDB_INFO is empty; build identity comparison cannot be skipped",
        )
        h.check(
            "Release Version:" in expected_tidb_info
            and "Edition:" in expected_tidb_info
            and "Kernel Type:" in expected_tidb_info,
            f"PG20_EXPECTED_TIDB_INFO missing expected GetTiDBInfo headers: {expected_tidb_info!r}",
        )

        pg_a: Any | None = None
        pg_b: Any | None = None
        m: MysqlWireClient | None = None
        business_case_ids: list[str] = []

        try:
            m = h.open_mysql(db_d)
            pg_a = h.open_pg(db_d)
            pg_b = h.open_pg(db_d)
            h.configure_rc_isolation(pg_a, m)
            h.pg_exec_ok(pg_b, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            h.check(
                h.pg_exec_ok(pg_b, "SHOW transaction_isolation")["rows_text"] == [["read committed"]],
                "PG B READ COMMITTED setup failed",
            )

            pg_a_ctx = h.capture_pg_session_context(pg_a)
            pg_b_ctx = h.capture_pg_session_context(pg_b)
            my_ctx = h.capture_mysql_session_context(m)
            h.check(
                pg_a_ctx["backend_pid"] != pg_b_ctx["backend_pid"],
                f"PG A & B must be distinct physical connections: {pg_a_ctx['backend_pid']} vs {pg_b_ctx['backend_pid']}",
            )
            h.check(pg_a_ctx["current_database"] == db_d and pg_b_ctx["current_database"] == db_d, "PG current_database mismatch")
            h.check(pg_a_ctx["current_schema"] == "public" and pg_b_ctx["current_schema"] == "public", "PG current_schema mismatch")
            h.check(pg_a_ctx["tx_status"] == "I" and pg_b_ctx["tx_status"] == "I", "PG initial tx_status must be I")
            h.check(my_ctx["database"] == db_d and my_ctx["autocommit"] == "1", f"MySQL context mismatch: {my_ctx}")

            # Verify catalog mapping & no user object shadowing tidb_version
            my_tables = h.mysql_ok(
                m,
                "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
                f"WHERE TABLE_SCHEMA IN ('{db_d}', '{db_e}') AND TABLE_NAME = 't' "
                "ORDER BY TABLE_SCHEMA",
            )["rows"]
            h.check(
                my_tables == sorted([[db_d, "t"], [db_e, "t"]]),
                f"MySQL catalog tables mismatch: {my_tables}",
            )
            my_routines = h.mysql_ok(
                m,
                "SELECT ROUTINE_SCHEMA, ROUTINE_NAME FROM information_schema.routines "
                "WHERE LOWER(ROUTINE_NAME) = 'tidb_version'",
            )["rows"]
            h.check(my_routines == [], f"unexpected MySQL routine shadowing tidb_version: {my_routines}")
            pg_proc_rows = h.pg_exec_ok(
                pg_a,
                "SELECT proname FROM pg_catalog.pg_proc WHERE proname = 'tidb_version'",
            )["rows_text"]
            h.check(pg_proc_rows == [], f"unexpected pg_proc entry for tidb_version: {pg_proc_rows}")

            # Bidirectional RW mapping proof: public.t == D.t, E.t == 90 untouched
            pg_init = h.pg_read_ordered_rows(pg_a, "public.t")
            h.check(pg_init["rows_text"] == [["1", "10"]], f"PG initial public.t: {pg_init}")
            table_oid = pg_init["fields"][1]["table"]
            h.check(table_oid > 0, f"PG public.t table OID must be > 0: {pg_init['fields']}")
            _assert_mysql_ordered_t(h, m, db_d, "10", context="init_d")
            _assert_mysql_ordered_t(h, m, db_e, "90", context="init_e")

            upd_pg = h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 18 WHERE id = 1")
            h.check(upd_pg["command"] == "UPDATE 1" and upd_pg["cmd_tuples"] == "1", f"bidir PG upd: {upd_pg}")
            _assert_mysql_ordered_t(h, m, db_d, "18", context="bidir_after_pg_d")
            _assert_mysql_ordered_t(h, m, db_e, "90", context="bidir_after_pg_e")

            upd_my = h.mysql_ok(m, f"UPDATE `{db_d}`.`t` SET v = 10 WHERE id = 1")
            h.check(upd_my["affected_rows"] == 1, f"bidir MySQL restore: {upd_my}")
            h.check(h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"] == [["1", "10"]], "bidir PG A read")
            h.check(h.pg_read_ordered_rows(pg_b, "public.t")["rows_text"] == [["1", "10"]], "bidir PG B read")
            _assert_mysql_ordered_t(h, m, db_e, "90", context="bidir_final_e")

            snap_before = _snapshot_all(h, pg_a, pg_b, m, context="snapshot_before")
            pg_version_baseline = snap_before["pg_a"]["version"]
            expected_pg_version = os.environ.get("PG20_EXPECTED_PG_VERSION", "")
            h.check(
                pg_version_baseline.startswith("PostgreSQL"),
                f"PG version() must start with PostgreSQL: {pg_version_baseline!r}",
            )
            h.check(
                pg_version_baseline != expected_tidb_info,
                "PG version() must not equal bare MySQL GetTiDBInfo()",
            )
            if expected_pg_version:
                h.check(
                    pg_version_baseline == expected_pg_version,
                    "PG version() mismatch against PG20_EXPECTED_PG_VERSION",
                )

            h.record_case(
                "t18_identity_mapping_and_snapshot_before",
                {
                    "server_pid": server_pid,
                    "pg_port": pg_port,
                    "mysql_port": mysql_port,
                    "pg_a_context": pg_a_ctx,
                    "pg_b_context": pg_b_ctx,
                    "mysql_context": my_ctx,
                    "pg_public_t_table_oid": table_oid,
                    "catalog_tables": my_tables,
                    "shadow_routines_mysql": my_routines,
                    "shadow_pg_proc": pg_proc_rows,
                    "expected_tidb_info_len": len(expected_tidb_info),
                    "snapshot_before": snap_before,
                },
                category="probe",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                cleanup_verified=True,
            )

            # Reference replays (PG 18 & real TiDB/Go build)
            pg_ref, pg_exact = _replay_pg_reference(h, expected_tidb_info)
            tidb_ref = _replay_tidb_reference(h)
            pg_ref_ok = pg_ref is not None
            tidb_ref_ok = tidb_ref is not None

            # =========================================================================
            # 1. MySQL COM_QUERY: TIDB_VERSION() & WHERE false
            # =========================================================================
            cid = "t18_mysql_tidb_version_com_query"
            res_q = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
            baseline_info, meta_q = _assert_mysql_tidb_version_res(
                h, res_q, expected_tidb_info, strict_local=True, context=f"{cid}.normal"
            )
            assert baseline_info is not None
            res_wf = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v WHERE false")
            _, meta_wf = _assert_mysql_tidb_version_res(
                h,
                res_wf,
                expected_tidb_info,
                expect_empty=True,
                strict_local=True,
                context=f"{cid}.where_false",
            )
            h.check(meta_wf == meta_q, f"{cid}: WHERE false column metadata drifted: {meta_wf} != {meta_q}")
            ref_cmp_q = _compare_mysql_meta_with_tidb_ref(h, meta_q, tidb_ref, label=cid)
            h.record_stage(
                cid,
                "mysql_com_query_verified",
                "mysql",
                {
                    "sql": "SELECT TIDB_VERSION() AS v",
                    "value_len": len(baseline_info),
                    "matched_expected_tidb_info": True,
                    "column": meta_q,
                    "where_false_column_identical": meta_wf == meta_q,
                    "warnings": res_q["warnings"],
                    "status_flags": res_q["status_flags"],
                    "tidb_ref_diff": ref_cmp_q,
                },
                capability=CAPABILITY,
            )
            if tidb_ref_ok:
                _mark_tidb_replayed(h, cid)
            h.record_case(
                cid,
                {
                    "value_len": len(baseline_info),
                    "column": meta_q,
                    "where_false_rows": 0,
                    "tidb_ref_diff": ref_cmp_q,
                },
                category="business",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=tidb_ref_ok,
                exact_reference_replayed=tidb_ref_ok,
            )
            business_case_ids.append(cid)

            # =========================================================================
            # 2. MySQL COM_STMT_PREPARE / EXECUTE reuse vs plan cache observation
            # =========================================================================
            cid = "t18_mysql_tidb_version_prepared_reuse"
            prep = m.stmt_prepare("SELECT TIDB_VERSION() AS v")
            h.check(bool(prep["ok"]), f"{cid}: stmt_prepare failed: {prep}")
            h.check(
                prep["num_params"] == 0 and prep["num_columns"] == 1 and prep["warnings"] == 0,
                f"{cid}: prep counts/warnings mismatch: {prep}",
            )
            meta_prep = _assert_mysql_tidb_version_meta(
                h,
                prep["column_defs"][0],
                len(expected_tidb_info.encode("utf-8")),
                strict_local=True,
                context=f"{cid}.prepare",
            )
            h.check(meta_prep == meta_q, f"{cid}: prepare meta != com_query meta: {meta_prep} != {meta_q}")
            stmt_id = prep["stmt_id"]
            exec_runs: list[dict[str, Any]] = []
            try:
                for run_idx in range(3):
                    ex = m.stmt_execute(stmt_id, [])
                    val_ex, meta_ex = _assert_mysql_tidb_version_res(
                        h,
                        ex,
                        expected_tidb_info,
                        baseline=baseline_info,
                        strict_local=True,
                        context=f"{cid}.exec_{run_idx + 1}",
                    )
                    h.check(meta_ex == meta_prep, f"{cid}: exec_{run_idx + 1} meta drifted")
                    pc_hit = h.mysql_ok(m, "SELECT @@last_plan_from_cache")["rows"][0][0]
                    sw_rows = h.mysql_ok(m, "SHOW WARNINGS")["rows"]
                    run_rec = {
                        "run": run_idx + 1,
                        "stmt_id": stmt_id,
                        "prepared_object_reused": run_idx > 0,
                        "last_plan_from_cache": pc_hit,
                        "show_warnings": sw_rows,
                        "value_len": len(val_ex or ""),
                        "warnings": ex["warnings"],
                        "status_flags": ex["status_flags"],
                    }
                    exec_runs.append(run_rec)
                    h.record_stage(
                        cid,
                        f"prepared_execute_run_{run_idx + 1}",
                        "mysql",
                        run_rec,
                        capability=CAPABILITY,
                    )
            finally:
                m.stmt_close(stmt_id)

            # Also verify prepared WHERE false returns 0 rows with identical ColumnDefinition41
            prep_wf = m.stmt_prepare("SELECT TIDB_VERSION() AS v WHERE false")
            h.check(bool(prep_wf["ok"]) and prep_wf["num_params"] == 0 and prep_wf["num_columns"] == 1, f"{cid}: prep_wf failed: {prep_wf}")
            wf_stmt_id = prep_wf["stmt_id"]
            try:
                ex_wf = m.stmt_execute(wf_stmt_id, [])
                _, meta_ex_wf = _assert_mysql_tidb_version_res(
                    h,
                    ex_wf,
                    expected_tidb_info,
                    expect_empty=True,
                    strict_local=True,
                    context=f"{cid}.exec_where_false",
                )
                h.check(meta_ex_wf == meta_prep, f"{cid}: prep WHERE false meta drifted")
            finally:
                m.stmt_close(wf_stmt_id)

            ref_cmp_p = _compare_mysql_meta_with_tidb_ref(h, meta_prep, tidb_ref, label=cid)
            if tidb_ref_ok:
                _mark_tidb_replayed(h, cid)
            h.record_case(
                cid,
                {
                    "prepared_object_reused_runs": len(exec_runs),
                    "column": meta_prep,
                    "runs": exec_runs,
                    "where_false_prepared_verified": True,
                    "tidb_ref_diff": ref_cmp_p,
                },
                category="business",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=tidb_ref_ok,
                exact_reference_replayed=tidb_ref_ok,
            )
            business_case_ids.append(cid)

            # =========================================================================
            # 3. MySQL arity error (COM_QUERY) + recovery on both M and PG A/B
            # =========================================================================
            cid = "t18_mysql_tidb_version_arity_com_query"
            err_null_q = _assert_mysql_arity_err(
                h, m.query("SELECT TIDB_VERSION(NULL) AS v"), context=f"{cid}.null"
            )
            err_two_q = _assert_mysql_arity_err(
                h, m.query("SELECT TIDB_VERSION(1, 2) AS v"), context=f"{cid}.two_args"
            )
            rec_m = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
            _assert_mysql_tidb_version_res(
                h, rec_m, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid}.rec_m"
            )
            _assert_mysql_ordered_t(h, m, db_d, "10", context=f"{cid}.rec_d")
            _assert_pg_recovery(h, pg_a, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid}.rec_pg_a")
            _assert_pg_recovery(h, pg_b, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid}.rec_pg_b")
            if tidb_ref is not None:
                h.check(
                    err_null_q["error_code"] == tidb_ref["arity_query"]["error_code"]
                    and err_null_q["sqlstate"] == tidb_ref["arity_query"]["sqlstate"],
                    f"{cid}: TiDB ref arity_query mismatch: local={err_null_q} ref={tidb_ref['arity_query']}",
                )
                h.check(
                    err_two_q["error_code"] == tidb_ref["arity_query_2arg"]["error_code"]
                    and err_two_q["sqlstate"] == tidb_ref["arity_query_2arg"]["sqlstate"],
                    f"{cid}: TiDB ref arity_query_2arg mismatch",
                )
                _mark_tidb_replayed(h, cid)
            h.record_stage(
                cid,
                "arity_error_and_dual_recovery",
                "mysql",
                {
                    "null_arg_error": err_null_q,
                    "two_arg_error": err_two_q,
                    "mysql_recovered": True,
                    "pg_ab_recovered": True,
                },
                capability=CAPABILITY,
            )
            h.record_case(
                cid,
                {
                    "null_arg": err_null_q,
                    "two_arg": err_two_q,
                    "recovered_mysql": True,
                    "recovered_pg_ab": True,
                },
                category="business",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=tidb_ref_ok,
                exact_reference_replayed=tidb_ref_ok,
            )
            business_case_ids.append(cid)

            # =========================================================================
            # 4. MySQL arity error (COM_STMT_PREPARE) + recovery on both M and PG A/B
            # =========================================================================
            cid = "t18_mysql_tidb_version_arity_prepared"
            p_stage, err_null_p = _mysql_prepared_expect_arity_err(
                h, m, "SELECT TIDB_VERSION(NULL) AS v", context=cid
            )
            rec_mp = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
            _assert_mysql_tidb_version_res(
                h, rec_mp, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid}.rec_m"
            )
            _assert_pg_recovery(h, pg_a, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid}.rec_pg_a")
            _assert_pg_recovery(h, pg_b, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid}.rec_pg_b")
            if tidb_ref is not None:
                h.check(
                    err_null_p["error_code"] == tidb_ref["arity_prepared"]["error_code"]
                    and err_null_p["sqlstate"] == tidb_ref["arity_prepared"]["sqlstate"],
                    f"{cid}: TiDB ref arity_prepared mismatch: local={err_null_p} ref={tidb_ref['arity_prepared']}",
                )
                _mark_tidb_replayed(h, cid)
            h.record_stage(
                cid,
                "prepared_arity_error_and_dual_recovery",
                "mysql",
                {"stage": p_stage, "error": err_null_p, "recovered": True},
                capability=CAPABILITY,
            )
            h.record_case(
                cid,
                {"stage": p_stage, "error": err_null_p, "recovered_mysql": True, "recovered_pg_ab": True},
                category="business",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=tidb_ref_ok,
                exact_reference_replayed=tidb_ref_ok,
            )
            business_case_ids.append(cid)

            # =========================================================================
            # 5. PG rejection across protocol modes (default, 3.0, 3.2) on dual connections A & B
            # =========================================================================
            for mode_idx, (mode_name, extra_params) in enumerate(h.protocol_modes()):
                conn_a = h.open_pg(db_d, extra_params=extra_params)
                conn_b = h.open_pg(db_d, extra_params=extra_params)
                try:
                    for c_lbl, c in (("A", conn_a), ("B", conn_b)):
                        h.pg_exec_ok(c, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                        h.check(
                            h.pg_exec_ok(c, "SHOW transaction_isolation")["rows_text"] == [["read committed"]],
                            f"PG {c_lbl} ({mode_name}) RC setup failed",
                        )
                    pid_a = h.pq.backend_pid(conn_a)
                    pid_b = h.pq.backend_pid(conn_b)
                    h.check(pid_a != pid_b, f"PG A/B ({mode_name}) must have distinct backend_pid")

                    # 5a. Core 4 forms (unqualified/qualified x zero/NULL::text) + WHERE false on both A & B
                    cid_core = f"t18_pg_reject_ab_core_{mode_name}"
                    core_details: dict[str, Any] = {
                        "mode": mode_name,
                        "protocol_a": h.pq.protocol_version(conn_a),
                        "protocol_b": h.pq.protocol_version(conn_b),
                        "pid_a": pid_a,
                        "pid_b": pid_b,
                        "forms": {},
                    }
                    for form_idx, (label, sql) in enumerate(PG_CORE_REJECTED_FORMS):
                        per_conn: dict[str, Any] = {}
                        for c_lbl, c in (("A", conn_a), ("B", conn_b)):
                            err_q = _assert_pg_42883_obs(
                                h, h.pg_exec(c, sql), expected_tidb_info, context=f"{cid_core}.{c_lbl}.q.{label}"
                            )
                            h.check(h.pg_tx_status(c) == "I", f"{cid_core}.{c_lbl}.q tx_status")
                            _assert_pg_recovery(
                                h, c, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_core}.{c_lbl}.q_rec"
                            )

                            sname = f"t18_rej_{mode_idx}_{c_lbl}_{form_idx}"
                            prep_r = h.pg_prepare(c, sname, sql)
                            if prep_r["status"] == PGRES_FATAL_ERROR:
                                ext_stage = "extended_parse"
                                err_p = _assert_pg_42883_obs(
                                    h, prep_r, expected_tidb_info, context=f"{cid_core}.{c_lbl}.p.{label}"
                                )
                            else:
                                h.check(prep_r["status"] == PGRES_COMMAND_OK, f"{cid_core}: unexpected prep status {prep_r}")
                                ext_stage = "extended_execute"
                                err_p = _assert_pg_42883_obs(
                                    h,
                                    h.pg_exec_prepared(c, sname, []),
                                    expected_tidb_info,
                                    context=f"{cid_core}.{c_lbl}.ex.{label}",
                                )
                            h.check(h.pg_tx_status(c) == "I", f"{cid_core}.{c_lbl}.p tx_status")
                            _assert_pg_recovery(
                                h, c, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_core}.{c_lbl}.p_rec"
                            )

                            wf_sql = f"{sql} WHERE false"
                            err_wf = _assert_pg_42883_obs(
                                h, h.pg_exec(c, wf_sql), expected_tidb_info, context=f"{cid_core}.{c_lbl}.wf.{label}"
                            )
                            h.check(h.pg_tx_status(c) == "I", f"{cid_core}.{c_lbl}.wf tx_status")

                            cmp_q = _compare_pg_42883_with_ref(
                                h,
                                err_q,
                                pg_ref["core_simple"][label] if pg_ref else None,
                                label=f"{cid_core}.{c_lbl}.q.{label}",
                            )
                            cmp_p = _compare_pg_42883_with_ref(
                                h,
                                err_p,
                                pg_ref["core_extended_parse"][label] if pg_ref else None,
                                label=f"{cid_core}.{c_lbl}.p.{label}",
                            )
                            cmp_wf = _compare_pg_42883_with_ref(
                                h,
                                err_wf,
                                pg_ref["where_false"][label] if pg_ref else None,
                                label=f"{cid_core}.{c_lbl}.wf.{label}",
                            )
                            per_conn[c_lbl] = {
                                "simple": err_q,
                                "extended_stage": ext_stage,
                                "extended": err_p,
                                "where_false": err_wf,
                                "ref_diff_simple": cmp_q,
                                "ref_diff_extended": cmp_p,
                                "ref_diff_where_false": cmp_wf,
                            }
                        # Cross-entry health check: MySQL M unaffected
                        m_chk = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
                        _assert_mysql_tidb_version_res(
                            h, m_chk, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid_core}.m.{label}"
                        )
                        core_details["forms"][label] = per_conn

                    h.record_stage(
                        cid_core,
                        "ab_core_4_forms_and_where_false_rejected",
                        "pg",
                        {"mode": mode_name, "forms_count": len(PG_CORE_REJECTED_FORMS), "connections": ["A", "B"]},
                        capability=CAPABILITY,
                    )
                    if pg_ref_ok:
                        h.mark_pg_reference_replayed(cid_core)
                    h.record_case(
                        cid_core,
                        core_details,
                        category="business",
                        capability=CAPABILITY,
                        dialect="pg",
                        local_passed=True,
                        reference_replayed=pg_ref_ok,
                        exact_reference_replayed=pg_exact,
                    )
                    business_case_ids.append(cid_core)

                    # 5b. Parameterized `$1::text` rejection & rebind control on A & B
                    cid_param = f"t18_pg_reject_ab_params_rebind_{mode_name}"
                    param_details: dict[str, Any] = {"mode": mode_name, "forms": {}}
                    for p_idx, (label, sql) in enumerate(PG_PARAM_REJECTED_FORMS):
                        per_conn = {}
                        for c_lbl, c in (("A", conn_a), ("B", conn_b)):
                            prep_r = h.pg_prepare(c, f"t18_p_{mode_idx}_{c_lbl}_{p_idx}", sql, param_types=[OID_TEXT])
                            err_prep = _assert_pg_42883_obs(
                                h, prep_r, expected_tidb_info, context=f"{cid_param}.{c_lbl}.prep.{label}"
                            )
                            h.check(h.pg_tx_status(c) == "I", f"{cid_param}.{c_lbl}.prep tx_status")
                            rebind_errs: list[dict[str, Any]] = []
                            for val_lbl, pval in (("text_val", "probe_arg"), ("null_val", None)):
                                ep = h.pg_exec_params(
                                    c,
                                    sql,
                                    param_types=[OID_TEXT],
                                    param_values=[pval],
                                    param_formats=[0],
                                    result_format=0,
                                )
                                rebind_errs.append(
                                    {
                                        "bind": val_lbl,
                                        "error": _assert_pg_42883_obs(
                                            h, ep, expected_tidb_info, context=f"{cid_param}.{c_lbl}.{val_lbl}.{label}"
                                        ),
                                    }
                                )
                                h.check(h.pg_tx_status(c) == "I", f"{cid_param}.{c_lbl}.{val_lbl} tx_status")
                            # Legitimate prepared statement rebind control proving extended path recovers cleanly
                            ctrl_name = f"t18_ctrl_{mode_idx}_{c_lbl.lower()}_{p_idx}"
                            ctrl_prep = h.pg_prepare(c, ctrl_name, "SELECT $1::text AS v", param_types=[OID_TEXT])
                            h.check(ctrl_prep["status"] == PGRES_COMMAND_OK, f"{cid_param}: ctrl prepare failed: {ctrl_prep}")
                            for exp_val in ("alpha", None, "beta"):
                                ex_ctrl = h.pg_exec_prepared(
                                    c, ctrl_name, param_values=[exp_val], param_formats=[0], result_format=0
                                )
                                h.check(ex_ctrl["status"] == PGRES_TUPLES_OK, f"{cid_param}: ctrl exec failed: {ex_ctrl}")
                                h.check(
                                    ex_ctrl["rows_text"] == [[exp_val]],
                                    f"{cid_param}: ctrl rebind mismatch: expected={exp_val!r}, got={ex_ctrl}",
                                )
                            h.pg_exec_ok(c, f"DEALLOCATE {ctrl_name}")

                            cmp_prep = _compare_pg_42883_with_ref(
                                h,
                                err_prep,
                                pg_ref["param_extended"][label]["prepare"] if pg_ref else None,
                                label=f"{cid_param}.{c_lbl}.prep.{label}",
                            )
                            per_conn[c_lbl] = {
                                "prepare": err_prep,
                                "exec_params_rebinds": rebind_errs,
                                "ctrl_rebind_recovered": True,
                                "ref_diff_prepare": cmp_prep,
                            }
                        param_details["forms"][label] = per_conn

                    h.record_stage(
                        cid_param,
                        "ab_param_42883_and_ctrl_rebind_recovered",
                        "pg",
                        {"mode": mode_name, "forms": [f[0] for f in PG_PARAM_REJECTED_FORMS]},
                        capability=CAPABILITY,
                    )
                    if pg_ref_ok:
                        h.mark_pg_reference_replayed(cid_param)
                    h.record_case(
                        cid_param,
                        param_details,
                        category="business",
                        capability=CAPABILITY,
                        dialect="pg",
                        local_passed=True,
                        reference_replayed=pg_ref_ok,
                        exact_reference_replayed=pg_exact,
                    )
                    business_case_ids.append(cid_param)

                    # 5c. Explicit BEGIN -> 42883 -> E -> B & M unaffected -> ROLLBACK -> I -> recover
                    cid_tx = f"t18_pg_reject_explicit_tx_{mode_name}"
                    tx_trials: list[dict[str, Any]] = []
                    for tx_lbl, tx_sql in (
                        ("qualified_zero", "SELECT pg_catalog.tidb_version() AS v"),
                        ("unqualified_null_text", "SELECT tidb_version(NULL::text) AS v"),
                    ):
                        h.pg_exec_ok(conn_a, "BEGIN")
                        h.check(h.pg_tx_status(conn_a) == "T", f"{cid_tx}.{tx_lbl}: BEGIN must enter T")
                        err_tx = _assert_pg_42883_obs(
                            h, h.pg_exec(conn_a, tx_sql), expected_tidb_info, context=f"{cid_tx}.{tx_lbl}"
                        )
                        h.check(h.pg_tx_status(conn_a) == "E", f"{cid_tx}.{tx_lbl}: error in tx must enter E")
                        h.check(h.pg_tx_status(conn_b) == "I", f"{cid_tx}.{tx_lbl}: B must remain I")
                        _assert_pg_recovery(
                            h, conn_b, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_tx}.{tx_lbl}.b_during_e"
                        )
                        my_during_e = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
                        _assert_mysql_tidb_version_res(
                            h,
                            my_during_e,
                            expected_tidb_info,
                            baseline=baseline_info,
                            strict_local=True,
                            context=f"{cid_tx}.{tx_lbl}.m_during_e",
                        )
                        h.pg_exec_ok(conn_a, "ROLLBACK")
                        h.check(h.pg_tx_status(conn_a) == "I", f"{cid_tx}.{tx_lbl}: ROLLBACK must return I")
                        _assert_pg_recovery(
                            h, conn_a, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_tx}.{tx_lbl}.a_rec"
                        )
                        cmp_tx = _compare_pg_42883_with_ref(
                            h,
                            err_tx,
                            pg_ref["explicit_tx"] if pg_ref else None,
                            label=f"{cid_tx}.{tx_lbl}",
                        )
                        tx_trials.append(
                            {
                                "form": tx_lbl,
                                "sql": tx_sql,
                                "error": err_tx,
                                "b_idle_healthy_during_a_E": True,
                                "mysql_tidb_version_ok_during_a_E": True,
                                "a_rollback_recovered": True,
                                "ref_diff": cmp_tx,
                            }
                        )
                    h.record_stage(
                        cid_tx,
                        "explicit_tx_E_mysql_b_healthy_rollback_recovered",
                        "dual",
                        {"mode": mode_name, "trials": len(tx_trials)},
                        capability=CAPABILITY,
                    )
                    dual_ref_ok = pg_ref_ok and tidb_ref_ok
                    dual_exact = pg_exact and tidb_ref_ok
                    if pg_ref_ok:
                        h.mark_pg_reference_replayed(cid_tx)
                    if tidb_ref_ok:
                        _mark_tidb_replayed(h, cid_tx)
                    h.record_case(
                        cid_tx,
                        {"mode": mode_name, "trials": tx_trials},
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=dual_ref_ok,
                        exact_reference_replayed=dual_exact,
                    )
                    business_case_ids.append(cid_tx)
                finally:
                    for c in (conn_a, conn_b):
                        if h.pg_tx_status(c) in ("T", "E"):
                            h.pg_exec(c, "ROLLBACK")
                        h.close_pg(c)

            # =========================================================================
            # 6. RawPgWire 3.0 & 3.2: strictly [E, Z] with zero T/D payload on all 6 forms
            # =========================================================================
            for proto_ver, proto_label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
                cid_wire = f"t18_pg_raw_wire_reject_{proto_label}"
                wire = h.open_pg_wire(db_d, version=proto_ver)
                wire_forms: dict[str, Any] = {}
                try:
                    ref_wire_proto = pg_ref["raw_wire"].get(proto_label) if pg_ref else None
                    for idx, (label, sql) in enumerate(PG_CORE_REJECTED_FORMS):
                        wire.send_msg(b"Q", sql.encode("utf-8") + b"\x00")
                        q_msgs = wire.read_until_ready()
                        q_obs = _assert_pg_42883_wire(
                            h, q_msgs, b"I", expected_tidb_info, context=f"{cid_wire}.q.{label}"
                        )

                        wire.send_msg(b"P", build_parse(f"w_tv_{idx}", sql, []))
                        wire.send_msg(b"D", build_describe("S", f"w_tv_{idx}"))
                        wire.send_msg(b"S", b"")
                        p_msgs = wire.read_until_ready()
                        p_obs = _assert_pg_42883_wire(
                            h, p_msgs, b"I", expected_tidb_info, context=f"{cid_wire}.pd.{label}"
                        )

                        ref_entry = ref_wire_proto.get(label) if ref_wire_proto else None
                        wire_forms[label] = {
                            "simple": q_obs,
                            "parse_describe": p_obs,
                            "ref_diff_simple": _compare_pg_42883_with_ref(
                                h, q_obs, ref_entry["simple"] if ref_entry else None, label=f"{cid_wire}.q.{label}"
                            ),
                            "ref_diff_parse": _compare_pg_42883_with_ref(
                                h, p_obs, ref_entry["parse"] if ref_entry else None, label=f"{cid_wire}.p.{label}"
                            ),
                        }

                    for idx, (label, sql) in enumerate(PG_PARAM_REJECTED_FORMS):
                        wire.send_msg(b"P", build_parse(f"w_tvp_{idx}", sql, [OID_TEXT]))
                        wire.send_msg(b"D", build_describe("S", f"w_tvp_{idx}"))
                        wire.send_msg(b"S", b"")
                        p_msgs = wire.read_until_ready()
                        p_obs = _assert_pg_42883_wire(
                            h, p_msgs, b"I", expected_tidb_info, context=f"{cid_wire}.param.{label}"
                        )
                        ref_entry = ref_wire_proto.get(label) if ref_wire_proto else None
                        wire_forms[label] = {
                            "parse_describe": p_obs,
                            "ref_diff_parse": _compare_pg_42883_with_ref(
                                h, p_obs, ref_entry["parse"] if ref_entry else None, label=f"{cid_wire}.param.{label}"
                            ),
                        }

                    # Verify wire connection recovers cleanly with [T, D, C, Z]
                    wire.send_msg(b"Q", b"SELECT 1::int4 AS v\x00")
                    rec_msgs = wire.read_until_ready()
                    h.check(
                        [t for t, _ in rec_msgs] == [b"T", b"D", b"C", b"Z"]
                        and rec_msgs[-1] == (b"Z", b"I"),
                        f"{cid_wire}: wire recovery frames mismatch: {rec_msgs!r}",
                    )
                finally:
                    h.close_pg_wire(wire, graceful=True)

                h.record_stage(
                    cid_wire,
                    "raw_wire_strict_EZ_and_recovered",
                    "pg",
                    {"protocol": proto_label, "forms_verified": len(wire_forms), "recovered_tags": ["T", "D", "C", "Z"]},
                    capability=CAPABILITY,
                )
                wire_ref_ok = pg_ref_ok and bool(pg_ref and proto_label in pg_ref["raw_wire"])
                if wire_ref_ok:
                    h.mark_pg_reference_replayed(cid_wire)
                h.record_case(
                    cid_wire,
                    {"protocol": proto_label, "forms": wire_forms, "wire_recovered": True},
                    category="business",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=wire_ref_ok,
                    exact_reference_replayed=wire_ref_ok and pg_exact,
                )
                business_case_ids.append(cid_wire)

            # =========================================================================
            # 7. Bidirectional interleaving: PG -> MySQL -> PG and MySQL -> PG -> MySQL
            # =========================================================================
            prep_inter = m.stmt_prepare("SELECT TIDB_VERSION() AS v")
            h.check(bool(prep_inter["ok"]), f"interleave stmt_prepare failed: {prep_inter}")
            inter_stmt_id = prep_inter["stmt_id"]
            ctrl_a_name = "t18_inter_ctrl_a"
            ctrl_b_name = "t18_inter_ctrl_b"
            h.check(
                h.pg_prepare(pg_a, ctrl_a_name, "SELECT $1::text AS v", param_types=[OID_TEXT])["status"]
                == PGRES_COMMAND_OK,
                "interleave prepare ctrl A failed",
            )
            h.check(
                h.pg_prepare(pg_b, ctrl_b_name, "SELECT $1::text AS v", param_types=[OID_TEXT])["status"]
                == PGRES_COMMAND_OK,
                "interleave prepare ctrl B failed",
            )
            try:
                # 7a. PG -> MySQL -> PG (3 rounds)
                cid_pmp = "t18_interleave_pg_mysql_pg"
                pmp_rounds: list[dict[str, Any]] = []
                for rnd in range(3):
                    for _lbl, sql in PG_CORE_REJECTED_FORMS:
                        _assert_pg_42883_obs(h, h.pg_exec(pg_a, sql), expected_tidb_info, context=f"{cid_pmp}.r{rnd}.a")
                        _assert_pg_42883_obs(h, h.pg_exec(pg_b, sql), expected_tidb_info, context=f"{cid_pmp}.r{rnd}.b")
                    _assert_pg_42883_obs(
                        h,
                        h.pg_exec_params(
                            pg_a,
                            "SELECT tidb_version($1::text) AS v",
                            param_types=[OID_TEXT],
                            param_values=[f"r{rnd}"],
                            param_formats=[0],
                            result_format=0,
                        ),
                        expected_tidb_info,
                        context=f"{cid_pmp}.r{rnd}.param",
                    )

                    mq = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
                    _, mq_meta = _assert_mysql_tidb_version_res(
                        h, mq, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid_pmp}.r{rnd}.mq"
                    )
                    mp = m.stmt_execute(inter_stmt_id, [])
                    _, mp_meta = _assert_mysql_tidb_version_res(
                        h, mp, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid_pmp}.r{rnd}.mp"
                    )
                    h.check(mq_meta == mp_meta == meta_q, f"{cid_pmp}.r{rnd}: MySQL meta drifted")

                    # PG A & B recover + prepared rebind check
                    _assert_pg_recovery(
                        h, pg_a, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_pmp}.r{rnd}.rec_a"
                    )
                    _assert_pg_recovery(
                        h, pg_b, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_pmp}.r{rnd}.rec_b"
                    )
                    rebind_val = f"pmp_round_{rnd}"
                    ra = h.pg_exec_prepared(pg_a, ctrl_a_name, param_values=[rebind_val], param_formats=[0], result_format=0)
                    rb = h.pg_exec_prepared(pg_b, ctrl_b_name, param_values=[None if rnd == 1 else rebind_val], param_formats=[0], result_format=0)
                    h.check(ra["rows_text"] == [[rebind_val]], f"{cid_pmp}.r{rnd}: ctrl A rebind mismatch")
                    h.check(rb["rows_text"] == [[None if rnd == 1 else rebind_val]], f"{cid_pmp}.r{rnd}: ctrl B rebind mismatch")

                    snap_mid = _snapshot_all(h, pg_a, pg_b, m, context=f"{cid_pmp}.r{rnd}.snap")
                    h.check(snap_mid == snap_before, f"{cid_pmp}.r{rnd}: snapshot drifted")
                    pmp_rounds.append({"round": rnd + 1, "mysql_meta_identical": True, "snapshot_invariant": True})
                    h.record_stage(cid_pmp, f"round_{rnd + 1}_verified", "dual", pmp_rounds[-1], capability=CAPABILITY)

                dual_ref_ok = pg_ref_ok and tidb_ref_ok
                dual_exact = pg_exact and tidb_ref_ok
                if pg_ref_ok:
                    h.mark_pg_reference_replayed(cid_pmp)
                if tidb_ref_ok:
                    _mark_tidb_replayed(h, cid_pmp)
                h.record_case(
                    cid_pmp,
                    {"rounds": pmp_rounds},
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=dual_ref_ok,
                    exact_reference_replayed=dual_exact,
                )
                business_case_ids.append(cid_pmp)

                # 7b. Reverse interleaving: MySQL -> PG -> MySQL (3 rounds)
                cid_mpm = "t18_interleave_mysql_pg_mysql"
                mpm_rounds: list[dict[str, Any]] = []
                for rnd in range(3):
                    mq1 = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
                    _assert_mysql_tidb_version_res(
                        h, mq1, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid_mpm}.r{rnd}.mq1"
                    )
                    _assert_mysql_arity_err(
                        h, m.query("SELECT TIDB_VERSION(NULL) AS v"), context=f"{cid_mpm}.r{rnd}.m_err"
                    )

                    # PG A rejects inside explicit tx -> E -> ROLLBACK while B rejects outside tx
                    h.pg_exec_ok(pg_a, "BEGIN")
                    _assert_pg_42883_obs(
                        h, h.pg_exec(pg_a, "SELECT pg_catalog.tidb_version(NULL::text) AS v"), expected_tidb_info, context=f"{cid_mpm}.r{rnd}.a_tx"
                    )
                    h.check(h.pg_tx_status(pg_a) == "E", f"{cid_mpm}.r{rnd}: A must be in E")
                    _assert_pg_42883_obs(
                        h, h.pg_exec(pg_b, "SELECT tidb_version() AS v"), expected_tidb_info, context=f"{cid_mpm}.r{rnd}.b_rej"
                    )
                    h.check(h.pg_tx_status(pg_b) == "I", f"{cid_mpm}.r{rnd}: B must stay I")
                    h.pg_exec_ok(pg_a, "ROLLBACK")
                    h.check(h.pg_tx_status(pg_a) == "I", f"{cid_mpm}.r{rnd}: A ROLLBACK must return I")

                    # MySQL recovers on both COM_QUERY and reused prepared statement
                    mq2 = h.mysql_ok(m, "SELECT TIDB_VERSION() AS v")
                    _, mq2_meta = _assert_mysql_tidb_version_res(
                        h, mq2, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid_mpm}.r{rnd}.mq2"
                    )
                    mp2 = m.stmt_execute(inter_stmt_id, [])
                    _, mp2_meta = _assert_mysql_tidb_version_res(
                        h, mp2, expected_tidb_info, baseline=baseline_info, strict_local=True, context=f"{cid_mpm}.r{rnd}.mp2"
                    )
                    h.check(mq2_meta == mp2_meta == meta_q, f"{cid_mpm}.r{rnd}: MySQL recovery meta drifted")
                    _assert_pg_recovery(
                        h, pg_a, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_mpm}.r{rnd}.rec_a"
                    )
                    _assert_pg_recovery(
                        h, pg_b, expected_tidb_info, expected_version=pg_version_baseline, context=f"{cid_mpm}.r{rnd}.rec_b"
                    )
                    snap_mid = _snapshot_all(h, pg_a, pg_b, m, context=f"{cid_mpm}.r{rnd}.snap")
                    h.check(snap_mid == snap_before, f"{cid_mpm}.r{rnd}: snapshot drifted")
                    mpm_rounds.append({"round": rnd + 1, "mysql_recovered_after_arity_and_pg_E": True, "snapshot_invariant": True})
                    h.record_stage(cid_mpm, f"round_{rnd + 1}_verified", "dual", mpm_rounds[-1], capability=CAPABILITY)

                if pg_ref_ok:
                    h.mark_pg_reference_replayed(cid_mpm)
                if tidb_ref_ok:
                    _mark_tidb_replayed(h, cid_mpm)
                h.record_case(
                    cid_mpm,
                    {"rounds": mpm_rounds},
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=dual_ref_ok,
                    exact_reference_replayed=dual_exact,
                )
                business_case_ids.append(cid_mpm)
            finally:
                m.stmt_close(inter_stmt_id)
                for c, nm in ((pg_a, ctrl_a_name), (pg_b, ctrl_b_name)):
                    if h.pg_tx_status(c) in ("T", "E"):
                        h.pg_exec(c, "ROLLBACK")
                    h.pg_exec(c, f"DEALLOCATE {nm}")

            # Final pre-close snapshot on active A, B, M
            snap_after = _snapshot_all(h, pg_a, pg_b, m, context="snapshot_after")
            h.check(snap_after == snap_before, f"final snapshot drifted: before={snap_before}, after={snap_after}")
            h.check(h.pg_tx_status(pg_a) == "I" and h.pg_tx_status(pg_b) == "I", "PG A/B not idle at end")
            h.check(bool(m.ping()["ok"]), "MySQL ping failed at end")
        finally:
            for c in (pg_a, pg_b):
                if c is not None:
                    try:
                        if h.pg_tx_status(c) in ("T", "E"):
                            h.pg_exec(c, "ROLLBACK")
                    except Exception as err:
                        h.cleanup_errors.append(f"pg_rollback_cleanup: {redact_text(str(err))}")
                    try:
                        h.close_pg(c)
                    except Exception as err:
                        h.cleanup_errors.append(f"pg_close_cleanup: {redact_text(str(err))}")
            if m is not None:
                try:
                    h.close_mysql(m)
                except Exception as err:
                    h.cleanup_errors.append(f"mysql_close_cleanup: {redact_text(str(err))}")

        # Independent post-run connection verification before marking cleanup verified
        pg_verify = h.open_pg(db_d)
        my_verify = h.open_mysql(db_d)
        try:
            d_pg_final = h.pg_read_ordered_rows(pg_verify, "public.t")
            d_my_final = _assert_mysql_ordered_t(h, my_verify, db_d, "10", context="post_verify_d")
            e_my_final = _assert_mysql_ordered_t(h, my_verify, db_e, "90", context="post_verify_e")
            h.check(d_pg_final["rows_text"] == [["1", "10"]], f"post_verify PG public.t: {d_pg_final}")
            h.check(h.pg_tx_status(pg_verify) == "I", "post_verify PG not idle I")
            h.check(bool(my_verify.ping()["ok"]), "post_verify MySQL ping failed")
            # Confirm no shadow routines leaked
            h.check(
                h.pg_exec_ok(
                    pg_verify,
                    "SELECT proname FROM pg_catalog.pg_proc WHERE proname = 'tidb_version'",
                )["rows_text"]
                == [],
                "post_verify pg_proc shadow check failed",
            )
            h.mark_cleanup_verified(business_case_ids)
            h.record_case(
                "t18_cleanup_and_snapshot_after",
                {
                    "independent_pg_public_t": d_pg_final["rows_text"],
                    "independent_mysql_d_t": d_my_final["rows"],
                    "independent_mysql_e_t": e_my_final["rows"],
                    "pg_tx_status": h.pg_tx_status(pg_verify),
                    "mysql_ping_ok": True,
                    "verified_business_cases": len(business_case_ids),
                },
                category="cleanup",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                reference_replayed=bool(pg_ref_ok and tidb_ref_ok),
                exact_reference_replayed=bool(pg_exact and tidb_ref_ok),
                cleanup_verified=True,
            )
        finally:
            h.close_pg(pg_verify)
            h.close_mysql(my_verify)

    print(json.dumps({"task_id": "pg20_18_tidb_version", "status": "ok"}))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
