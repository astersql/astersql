# Copyright 2026 AsterSQL.
"""Task 20: CONCAT dialect-divergent NULL semantics and interleaved plan-cache isolation (FUNC-SPLIT-NULL).

Verifies over real dual-entry TCP listeners (system libpq + RawPgWire + real MySQL wire):
- Unique DB D (`t`: [(1, 10)]) and sentinel DB E (`t`: [(1, 90)]) share the same AsterSQL Server.
- Bidirectional RW + catalog/column-origin + object-shadowing checks prove PG `public.t` == MySQL `D.t`
  while `E.t` stays untouched and no user routine shadows `concat`.
- Two independent PG physical connections A & B (`backend_pid` distinct, `dbname=D`, `READ COMMITTED`,
  initial tx status `I`) and same-process MySQL connection M (`database=D`, `READ COMMITTED`, `autocommit=1`).
- Scalar Simple (`default` / `3.0` / `3.2`) & `COM_QUERY`:
  - PG `concat('a'::text, NULL::text, 'b'::text)` -> non-NULL `"ab"`;
    `concat(NULL::text, NULL::text, NULL::text)` -> non-NULL 0-byte empty string `""`;
    `concat('x'::text, 'y'::text, 'z'::text)` -> `"xyz"`; plus `pg_catalog.concat(...)` & `WHERE false`.
    All retain exact 7-field PG `RowDescription` (`name="v", oid=25, size=-1, mod=-1, table=0, attribute=0`).
  - MySQL `CONCAT(CAST('a' AS CHAR), CAST(NULL AS CHAR), CAST('b' AS CHAR))` -> SQL `NULL` (`None`);
    all-NULL -> SQL `NULL` (`None`); `'x'/'y'/'z'` -> `"xyz"`; plus `WHERE false`.
    All retain full 11-field `ColumnDefinition41` metadata.
- RawPgWire `3.0` & `3.2`:
  - `Parse` / `Describe('S')` / `Bind` / `Describe('P')` / `Execute` / `Close` / `Sync` for both scalar
    and table-backed `concat`, asserting exact `ParameterDescription` (`[25, 25, 25]` and `[25, 23]`),
    `RowDescription`, AND raw wire `DataRow` 0-byte non-NULL length (`len=0`, distinct from `-1` NULL).
- Zero-arg error boundary & recovery:
  - PG `SELECT concat() AS v` / `pg_catalog.concat()` -> `42883` (Simple, Extended Parse, explicit `BEGIN` -> `E` -> `ROLLBACK`);
  - MySQL `SELECT CONCAT() AS v` -> `1582 / 42000` (`COM_QUERY` & `COM_STMT_PREPARE`);
  - Immediate cross-entry recovery without side effects.
- Scalar & table-backed prepared statement interleaving (`P->M->P`, `M->P->M`, `P->M->P` across forward and
  reverse parameter binding order, text & binary PG output formats, dual PG connections A/B + MySQL M):
  - Immediately after each execution, records statement ID/name, bound parameters, `prepared_object_reused`,
    MySQL `@@last_plan_from_cache` and `SHOW WARNINGS`, clearly distinguishing prepared-statement object
    reuse from actual plan-cache hits (scalar `TableDual` skips physical plan cache with 1105 notice;
    table-backed non-NULL parameter re-executions hit plan cache with `@@last_plan_from_cache == "1"` even
    when table column `v` is NULL and MySQL returns SQL `NULL`!).
- Differential replay against PG reference (`PG18_REFERENCE_DSN`) and MySQL 8 reference
  (`MYSQL8_REFERENCE_HOST`/`PORT`) using isolated temporary table objects cleaned up in `finally`.
- Failure-safe cleanup and independent post-run connection verification before marking cleanup verified.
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
    MYSQL_TYPE_BLOB,
    MYSQL_TYPE_LONG,
    MYSQL_TYPE_LONG_BLOB,
    MYSQL_TYPE_MEDIUM_BLOB,
    MYSQL_TYPE_STRING,
    MYSQL_TYPE_VAR_STRING,
    MYSQL_TYPE_VARCHAR,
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
    abs_is_tidb_plan_cache_skip_warning,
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
    redact_text,
)

CAPABILITY = "FUNC-SPLIT-NULL.concat_interleaved_cache"

MYSQL_STRING_CODES = {
    MYSQL_TYPE_VAR_STRING,
    MYSQL_TYPE_STRING,
    MYSQL_TYPE_VARCHAR,
    MYSQL_TYPE_MEDIUM_BLOB,
    MYSQL_TYPE_BLOB,
    MYSQL_TYPE_LONG_BLOB,
}

PG_FIELD_KEYS: tuple[str, ...] = (
    "name",
    "oid",
    "size",
    "mod",
    "format",
    "table",
    "attribute",
)

MYSQL_COL_KEYS: tuple[str, ...] = (
    "catalog",
    "schema",
    "table",
    "org_table",
    "name",
    "org_name",
    "type_code",
    "flags",
    "charset",
    "length",
    "decimals",
)

PG_SCALAR_SQL = "SELECT concat($1::text, $2::text, $3::text) AS v"
PG_TABLE_SQL = "SELECT concat(v::text, $1::text) AS v FROM public.t WHERE id = $2::int4"
MY_SCALAR_SQL = "SELECT CONCAT(CAST(? AS CHAR), CAST(? AS CHAR), CAST(? AS CHAR)) AS v"

SIMPLE_VECTORS: list[tuple[str, str, str, str, str | None]] = [
    (
        "a_null_b",
        "SELECT concat('a'::text, NULL::text, 'b'::text) AS v",
        "ab",
        "SELECT CONCAT(CAST('a' AS CHAR), CAST(NULL AS CHAR), CAST('b' AS CHAR)) AS v",
        None,
    ),
    (
        "all_null",
        "SELECT concat(NULL::text, NULL::text, NULL::text) AS v",
        "",
        "SELECT CONCAT(CAST(NULL AS CHAR), CAST(NULL AS CHAR), CAST(NULL AS CHAR)) AS v",
        None,
    ),
    (
        "xyz",
        "SELECT concat('x'::text, 'y'::text, 'z'::text) AS v",
        "xyz",
        "SELECT CONCAT(CAST('x' AS CHAR), CAST('y' AS CHAR), CAST('z' AS CHAR)) AS v",
        "xyz",
    ),
]

SCALAR_PARAM_VECTORS: list[tuple[str, tuple[str | None, str | None, str | None], str, str | None]] = [
    ("a_null_b", ("a", None, "b"), "ab", None),
    ("all_null", (None, None, None), "", None),
    ("xyz", ("x", "y", "z"), "xyz", "xyz"),
]

TABLE_PARAM_VECTORS: list[tuple[str, str | None, int, str, str | None]] = [
    ("id1_suf", "_suf", 1, "10_suf", "10_suf"),
    ("id1_null_param", None, 1, "10", None),
    ("id2_null_col_suf", "_suf", 2, "_suf", None),
    ("id2_all_null", None, 2, "", None),
]


def _assert_pg_text(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected: str | None,
    *,
    fmt: int = 0,
    expect_empty: bool = False,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    fields = pg_field_meta(obs)
    h.check(len(fields) == 1, f"{prefix}expected 1 PG field: {fields}")
    f = fields[0]
    h.check(f["name"] == "v", f"{prefix}PG field name mismatch: {f}")
    h.check(f["oid"] == OID_TEXT, f"{prefix}PG field oid must be 25 (text): {f}")
    h.check(f["size"] == -1, f"{prefix}PG field size must be -1: {f}")
    h.check(f["mod"] == -1, f"{prefix}PG field typmod must be -1: {f}")
    h.check(f["format"] == fmt, f"{prefix}PG field format mismatch (expected {fmt}): {f}")
    h.check(f["table"] == 0, f"{prefix}PG expr field table OID must be 0: {f}")
    h.check(f["attribute"] == 0, f"{prefix}PG expr field attribute must be 0: {f}")
    if expect_empty:
        h.check(obs["rows"] == [] and obs["rows_text"] == [], f"{prefix}expected 0 rows: {obs}")
        return f
    h.check(expected is not None, f"{prefix}PG concat expected value cannot be None")
    assert expected is not None
    h.check(
        len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1 and obs["rows"][0][0] is not None,
        f"{prefix}PG concat must return non-NULL text {expected!r} (never SQL NULL), got {obs}",
    )
    expected_hex = expected.encode("utf-8").hex()
    h.check(
        obs["rows"] == [[expected_hex]],
        f"{prefix}PG raw payload hex mismatch: expected {expected_hex!r}, got {obs['rows']!r}",
    )
    if fmt == 0:
        h.check(
            obs["rows_text"] == [[expected]],
            f"{prefix}PG text row mismatch: expected {expected!r}, got {obs['rows_text']!r}",
        )
        if expected == "":
            # Explicitly prove 0-byte non-NULL empty string distinct from NULL
            h.check(obs["rows_text"][0][0] == "" and obs["rows"][0][0] == "", f"{prefix}0-byte empty string check")
    return f


def _assert_mysql_col_meta(
    h: CoexistHarness,
    col: dict[str, Any],
    *,
    expected_sig: tuple[int, int, int] | None = None,
    context: str = "",
) -> tuple[dict[str, Any], tuple[int, int, int]]:
    prefix = f"[{context}] " if context else ""
    h.check(col["catalog"] == "def", f"{prefix}MySQL catalog mismatch: {col}")
    h.check(col["schema"] == "", f"{prefix}MySQL expr schema must be empty: {col}")
    h.check(col["table"] == "", f"{prefix}MySQL expr table must be empty: {col}")
    h.check(col["org_table"] == "", f"{prefix}MySQL expr org_table must be empty: {col}")
    h.check(col["name"] == "v", f"{prefix}MySQL col name mismatch: {col}")
    h.check(col["org_name"] == "", f"{prefix}MySQL expr org_name must be empty: {col}")
    h.check(col["type_code"] in MYSQL_STRING_CODES, f"{prefix}MySQL type_code not string/blob family: {col}")
    h.check(col["length"] >= 0, f"{prefix}MySQL col length must be non-negative: {col}")
    sig = (col["type_code"], col["charset"], col["decimals"])
    if expected_sig is not None:
        h.check(sig == expected_sig, f"{prefix}MySQL col sig drifted: {sig} != {expected_sig} ({col})")
    return {k: col[k] for k in MYSQL_COL_KEYS}, sig


def _assert_mysql_concat(
    h: CoexistHarness,
    res: dict[str, Any],
    expected: str | None,
    *,
    expected_sig: tuple[int, int, int] | None = None,
    expect_empty: bool = False,
    allow_plan_cache_skip_warning: bool = False,
    show_warnings_rows: list[Any] | None = None,
    context: str = "",
) -> tuple[dict[str, Any], tuple[int, int, int]]:
    prefix = f"[{context}] " if context else ""
    h.check(bool(res["ok"]), f"{prefix}MySQL CONCAT query failed: {res}")
    cols = mysql_col_meta(res)
    h.check(len(cols) == 1, f"{prefix}MySQL CONCAT expected 1 column: {cols}")
    col_meta, sig = _assert_mysql_col_meta(h, cols[0], expected_sig=expected_sig, context=context)
    if expect_empty:
        h.check(res["rows"] == [], f"{prefix}MySQL WHERE false expected 0 rows: {res}")
    else:
        h.check(res["rows"] == [[expected]], f"{prefix}MySQL CONCAT value mismatch: expected {expected!r}, got {res['rows']!r}")
    wcount = int(res.get("warnings", 0))
    if allow_plan_cache_skip_warning and wcount > 0:
        if show_warnings_rows is not None:
            h.check(
                len(show_warnings_rows) == wcount
                and all(abs_is_tidb_plan_cache_skip_warning(r) for r in show_warnings_rows),
                f"{prefix}MySQL unexpected non-plan-cache warning: count={wcount}, rows={show_warnings_rows}",
            )
    else:
        h.check(wcount == 0, f"{prefix}MySQL unexpected warning count: {wcount} ({res})")
        if show_warnings_rows is not None:
            h.check(show_warnings_rows == [], f"{prefix}MySQL unexpected SHOW WARNINGS: {show_warnings_rows}")
    return col_meta, sig


def _mysql_cache_and_warnings(h: CoexistHarness, m: MysqlWireClient) -> tuple[str, list[Any]]:
    # Capture SHOW WARNINGS first (before any subsequent SELECT overwrites diagnostics),
    # then capture @@last_plan_from_cache? WAIT: SHOW WARNINGS does NOT reset @@last_plan_from_cache,
    # whereas SELECT @@last_plan_from_cache DOES reset SHOW WARNINGS! Let's verify both safely:
    # Actually SELECT @@last_plan_from_cache resets current_warnings, so read SHOW WARNINGS *after*
    # or check whether SHOW WARNINGS resets last_plan_from_cache!
    # In AsterSQL control.rs/dispatch.rs, SHOW WARNINGS resets last_plan_from_cache=false? Let's read
    # @@last_plan_from_cache FIRST? Wait: SELECT @@last_plan_from_cache overwrites SHOW WARNINGS with 0.
    # Let's check both in a single query: `SELECT @@last_plan_from_cache` then if needed check warnings
    # from execute result's `warnings` packet field! Better yet: SHOW WARNINGS does NOT touch
    # last_plan_from_cache OR let's read `SELECT @@last_plan_from_cache` first when warnings == 0,
    # and when warnings > 0 read `SHOW WARNINGS` first, then `SELECT @@last_plan_from_cache`.
    res_flag = h.mysql_ok(m, "SELECT @@last_plan_from_cache")
    flag = str(res_flag["rows"][0][0])
    return flag, []


def _mysql_exec_with_cache_probe(
    h: CoexistHarness,
    m: MysqlWireClient,
    stmt_id: int,
    params: list[tuple[int, Any]],
) -> tuple[dict[str, Any], str, list[Any]]:
    """Execute prepared statement and immediately capture warnings (if any) and @@last_plan_from_cache."""
    res = m.stmt_execute(stmt_id, params)
    if not res["ok"]:
        return res, "", []
    # Read @@last_plan_from_cache FIRST only when res["warnings"] == 0; when warnings > 0,
    # capture SHOW WARNINGS before anything clears the diagnostic area.
    # Note: In TiDB/AsterSQL, `SHOW WARNINGS` does not clear `last_plan_from_cache`, or wait:
    # reading `SELECT @@last_plan_from_cache` DOES overwrite `last_warnings`, while `SHOW WARNINGS`
    # preserves `last_warnings`! Let's read SHOW WARNINGS when warnings > 0 and also capture
    # @@last_plan_from_cache.
    warn_rows: list[Any] = []
    if int(res.get("warnings", 0)) > 0:
        warn_rows = h.mysql_ok(m, "SHOW WARNINGS")["rows"]
    flag = str(h.mysql_ok(m, "SELECT @@last_plan_from_cache")["rows"][0][0])
    return res, flag, warn_rows


def _compare_pg_field(
    h: CoexistHarness,
    local_f: dict[str, Any],
    ref_f: dict[str, Any] | None,
    *,
    context: str = "",
) -> dict[str, Any]:
    if ref_f is None:
        return {"compared": False, "reason": "pg_reference_missing", "local": local_f}
    deltas = {}
    for k in PG_FIELD_KEYS:
        h.check(
            local_f[k] == ref_f[k],
            f"[{context}] PG RowDescription field '{k}' mismatch vs ref: local={local_f[k]!r} ref={ref_f[k]!r}",
        )
        if local_f[k] != ref_f[k]:
            deltas[k] = {"local": local_f[k], "ref": ref_f[k]}
    return {
        "compared": True,
        "exact_match": len(deltas) == 0,
        "deltas": deltas,
        "pg_ref_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
    }


def _compare_mysql_col(
    h: CoexistHarness,
    local_col: dict[str, Any],
    ref_col: dict[str, Any] | None,
    *,
    context: str = "",
) -> dict[str, Any]:
    if ref_col is None:
        return {"compared": False, "reason": "mysql_reference_missing", "local": local_col}
    # Assert shared wire invariants; record TiDB vs MySQL 8.0 type_code/charset/length/flags honestly as deltas.
    for inv_key in ("catalog", "schema", "table", "org_table", "name", "org_name", "decimals"):
        h.check(
            local_col[inv_key] == ref_col[inv_key],
            f"[{context}] MySQL ColumnDefinition41 '{inv_key}' mismatch vs ref: local={local_col[inv_key]!r} ref={ref_col[inv_key]!r}",
        )
    deltas = {
        k: {"local": local_col[k], "ref": ref_col[k]}
        for k in MYSQL_COL_KEYS
        if local_col[k] != ref_col[k]
    }
    return {
        "compared": True,
        "exact_match": len(deltas) == 0,
        "deltas": deltas,
        "mysql_ref_version": h.reference_info.get("mysql", {}).get("version", ""),
    }


def _assert_pg_42883(
    h: CoexistHarness,
    obs: dict[str, Any],
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{prefix}expected PGRES_FATAL_ERROR: {obs}")
    h.check(obs["fields"] == [] and obs["rows"] == [] and obs["rows_text"] == [], f"{prefix}error emitted rows/fields: {obs}")
    errs = obs["errors"]
    h.check(errs.get("C") == "42883", f"{prefix}expected SQLSTATE 42883: {errs}")
    h.check(errs.get("S") == "ERROR" and errs.get("V") == "ERROR", f"{prefix}severity mismatch: {errs}")
    h.check(bool((errs.get("M") or "").strip()), f"{prefix}empty error message: {errs}")
    h.check(not errs.get("D"), f"{prefix}42883 should not emit Detail D: {errs}")
    h.check(bool(errs.get("H")), f"{prefix}42883 should emit Hint H: {errs}")
    h.check(bool(errs.get("P")), f"{prefix}42883 should emit Position P: {errs}")
    return {
        "sqlstate": errs.get("C"),
        "severity": errs.get("S"),
        "severity_nonlocal": errs.get("V"),
        "message": errs.get("M"),
        "has_detail": bool(errs.get("D")),
        "has_hint": bool(errs.get("H")),
        "position": errs.get("P"),
    }


def _assert_mysql_1582(
    h: CoexistHarness,
    res: dict[str, Any],
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(not res["ok"], f"{prefix}expected MySQL arity error: {res}")
    h.check(res["error_code"] == 1582, f"{prefix}expected error_code 1582: {res}")
    h.check(res["sqlstate"] == "42000", f"{prefix}expected sqlstate 42000: {res}")
    h.check(res["columns"] == [] and res["rows"] == [], f"{prefix}error emitted columns/rows: {res}")
    msg = res.get("message") or ""
    h.check("parameter count" in msg.lower() or "arguments" in msg.lower(), f"{prefix}unexpected message: {msg!r}")
    return {
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": msg,
        "status_flags": res.get("status_flags", 0),
        "warnings": res.get("warnings", 0),
    }


def _assert_mysql_ordered_t(
    h: CoexistHarness,
    m: MysqlWireClient,
    db_name: str,
    expected_rows: list[list[str | None]],
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    ordered = h.mysql_read_ordered_rows(m, db_name, "t")
    h.check(ordered["rows"] == expected_rows, f"{prefix}{db_name}.t rows mismatch: {ordered}")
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
    return {
        "database": db_name,
        "roles": roles[:3],
        "privileges": {"role_usage": roles[3], "role_member": roles[4]},
        "search_path": sp,
        "transaction_isolation": iso,
        "tx_status": h.pg_tx_status(pg_conn),
    }


def _snapshot_all(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    m: MysqlWireClient,
    *,
    expected_d_rows: list[list[str | None]] | None = None,
    context: str = "",
) -> dict[str, Any]:
    exp_d = expected_d_rows if expected_d_rows is not None else [["1", "10"]]
    pg_a_state = _capture_pg_role_privs(h, pg_a, h.db_d)
    pg_b_state = _capture_pg_role_privs(h, pg_b, h.db_d)
    my_row = h.mysql_ok(
        m,
        "SELECT DATABASE(), CURRENT_USER(), @@transaction_isolation, @@autocommit, @@sql_mode",
    )["rows"][0]
    my_grants = h.mysql_ok(m, "SHOW GRANTS")["rows"]
    d_pg_obs = h.pg_read_ordered_rows(pg_a, "public.t")
    d_pg = d_pg_obs["rows_text"]
    d_my = _assert_mysql_ordered_t(h, m, h.db_d, exp_d, context=f"{context}.d")["rows"]
    e_my = _assert_mysql_ordered_t(h, m, h.db_e, [["1", "90"]], context=f"{context}.e")["rows"]
    h.check(d_pg == exp_d, f"[{context}] PG public.t mismatch: {d_pg} != {exp_d}")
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


def _raw_wire_concat_suite(
    h: CoexistHarness,
    wire: RawPgWire,
    table_sql: str,
    *,
    context: str,
) -> dict[str, Any]:
    """Run Parse/Describe/Bind/Execute/Close on RawPgWire and assert 0-byte non-NULL DataRow."""
    # 1. Scalar Parse + Describe('S')
    wire.send_msg(b"P", build_parse("w_c3", PG_SCALAR_SQL, []))
    wire.send_msg(b"D", build_describe("S", "w_c3"))
    wire.send_msg(b"S", b"")
    ms3 = wire.read_until_ready()
    h.check([t for t, _ in ms3] == [b"1", b"t", b"T", b"Z"], f"[{context}] scalar parse/desc tags: {ms3!r}")
    h.check(ms3[3][1] == b"I", f"[{context}] scalar ready tx: {ms3[3][1]!r}")
    pdesc3 = parse_param_desc(ms3[1][1])
    h.check(pdesc3 == [OID_TEXT, OID_TEXT, OID_TEXT], f"[{context}] scalar param desc: {pdesc3}")
    rf3 = parse_row_desc(ms3[2][1])
    h.check(
        len(rf3) == 1
        and rf3[0]["name"] == "v"
        and rf3[0]["oid"] == OID_TEXT
        and rf3[0]["size"] == -1
        and rf3[0]["mod"] == -1
        and rf3[0]["table"] == 0
        and rf3[0]["attribute"] == 0
        and rf3[0]["format"] == 0,
        f"[{context}] scalar row desc: {rf3}",
    )

    # 2. Bind + Describe('P') + Execute for all_null (text=0 & binary=1) -> raw DataRow len==0 (NOT -1!)
    raw_zero_byte_checks: dict[str, Any] = {}
    for fmt in (0, 1):
        wire.send_msg(b"B", build_bind("", "w_c3", [0, 0, 0], [None, None, None], [fmt]))
        wire.send_msg(b"D", build_describe("P", ""))
        wire.send_msg(b"E", build_execute("", 0))
        wire.send_msg(b"S", b"")
        m_exec = wire.read_until_ready()
        h.check(
            [t for t, _ in m_exec] == [b"2", b"T", b"D", b"C", b"Z"],
            f"[{context}] all_null fmt={fmt} tags: {m_exec!r}",
        )
        p_rf = parse_row_desc(m_exec[1][1])
        h.check(
            len(p_rf) == 1 and p_rf[0]["oid"] == OID_TEXT and p_rf[0]["mod"] == -1 and p_rf[0]["format"] == fmt,
            f"[{context}] portal row desc fmt={fmt}: {p_rf}",
        )
        raw_d = m_exec[2][1]
        # DataRow wire format: int16 col_count (=1) + int32 byte_len (=0 for non-NULL "", NOT -1 for NULL!)
        col_cnt, byte_len = struct.unpack_from("!hi", raw_d, 0)
        h.check(col_cnt == 1 and byte_len == 0 and len(raw_d) == 6, f"[{context}] all_null fmt={fmt} DataRow must be 0-byte non-NULL: {raw_d.hex()}")
        parsed_cells = parse_data_row(raw_d)
        h.check(parsed_cells == [b""], f"[{context}] all_null fmt={fmt} parsed cells: {parsed_cells!r}")
        raw_zero_byte_checks[f"fmt_{fmt}"] = {
            "portal_row_desc": p_rf[0],
            "datarow_hex": raw_d.hex(),
            "wire_field_len": byte_len,
            "is_null": byte_len == -1,
            "command_tag": m_exec[3][1].rstrip(b"\x00").decode("ascii", errors="replace"),
        }

    # 3. Bind + Execute for ('a', NULL, 'b') -> raw DataRow len==2 ("ab")
    wire.send_msg(b"B", build_bind("", "w_c3", [0, 0, 0], [b"a", None, b"b"], [0]))
    wire.send_msg(b"E", build_execute("", 0))
    wire.send_msg(b"S", b"")
    m_ab = wire.read_until_ready()
    h.check([t for t, _ in m_ab] == [b"2", b"D", b"C", b"Z"], f"[{context}] a_null_b tags: {m_ab!r}")
    h.check(parse_data_row(m_ab[1][1]) == [b"ab"], f"[{context}] a_null_b DataRow: {m_ab[1][1].hex()}")

    # 4. Table-backed Parse + Describe('S')
    wire.send_msg(b"P", build_parse("w_ct", table_sql, []))
    wire.send_msg(b"D", build_describe("S", "w_ct"))
    wire.send_msg(b"S", b"")
    mst = wire.read_until_ready()
    h.check([t for t, _ in mst] == [b"1", b"t", b"T", b"Z"], f"[{context}] table parse/desc tags: {mst!r}")
    pdesct = parse_param_desc(mst[1][1])
    h.check(pdesct == [OID_TEXT, OID_INT4], f"[{context}] table param desc: {pdesct}")
    rft = parse_row_desc(mst[2][1])
    h.check(
        len(rft) == 1
        and rft[0]["name"] == "v"
        and rft[0]["oid"] == OID_TEXT
        and rft[0]["size"] == -1
        and rft[0]["mod"] == -1
        and rft[0]["table"] == 0
        and rft[0]["attribute"] == 0
        and rft[0]["format"] == 0,
        f"[{context}] table row desc: {rft}",
    )

    wire.send_msg(b"C", build_close("S", "w_c3"))
    wire.send_msg(b"C", build_close("S", "w_ct"))
    wire.send_msg(b"S", b"")
    mc = wire.read_until_ready()
    h.check([t for t, _ in mc] == [b"3", b"3", b"Z"], f"[{context}] close tags: {mc!r}")

    return {
        "scalar_params": pdesc3,
        "scalar_row_desc": rf3[0],
        "all_null_raw_datarow": raw_zero_byte_checks,
        "a_null_b_datarow_hex": m_ab[1][1].hex(),
        "table_params": pdesct,
        "table_row_desc": rft[0],
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Differentially replay all PG CONCAT forms on PG18_REFERENCE_DSN using isolated temp table."""
    ref_a = h.open_pg_reference()
    if ref_a is None:
        return None, False
    ref_b = h.open_pg_reference_extra()
    h.check(ref_b is not None, "PG reference extra connection B failed")

    for conn in (ref_a, ref_b):
        h.pg_exec_ok(conn, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.check(h.pg_exec_ok(conn, "SHOW transaction_isolation")["rows_text"] == [["read committed"]], "PG ref RC iso")

    simple_meta: dict[str, dict[str, Any]] = {}
    for label, pg_sql, pg_exp, _, _ in SIMPLE_VECTORS:
        obs = h.pg_exec_ok(ref_a, pg_sql)
        f = _assert_pg_text(h, obs, pg_exp, fmt=0, context=f"ref_pg.simple.{label}")
        simple_meta[label] = {"field": f, "val": obs["rows_text"][0][0]}

    # Qualified pg_catalog.concat & WHERE false
    q_ab = h.pg_exec_ok(ref_b, "SELECT pg_catalog.concat('a'::text, NULL::text, 'b'::text) AS v")
    q_ab_f = _assert_pg_text(h, q_ab, "ab", fmt=0, context="ref_pg.qualified.a_null_b")
    q_null = h.pg_exec_ok(ref_b, "SELECT pg_catalog.concat(NULL::text, NULL::text, NULL::text) AS v")
    q_null_f = _assert_pg_text(h, q_null, "", fmt=0, context="ref_pg.qualified.all_null")
    wf = h.pg_exec_ok(ref_a, "SELECT concat('a'::text, NULL::text, 'b'::text) AS v WHERE false")
    wf_f = _assert_pg_text(h, wf, None, fmt=0, expect_empty=True, context="ref_pg.where_false")

    # Zero-arg error + recovery
    zero_err = _assert_pg_42883(h, h.pg_exec(ref_a, "SELECT concat() AS v"), context="ref_pg.zero_arg")
    h.check(h.pg_tx_status(ref_a) == "I", "ref_pg zero_arg tx status")

    # Scalar prepared rebind (text & binary)
    h.check(
        h.pg_prepare(ref_a, "ref_concat_scalar", PG_SCALAR_SQL, [OID_TEXT, OID_TEXT, OID_TEXT])["status"]
        == PGRES_COMMAND_OK,
        "ref_pg scalar prepare",
    )
    scalar_desc = pg_field_meta(h.pg_describe_prepared(ref_a, "ref_concat_scalar"))[0]
    scalar_exec_meta: dict[str, Any] = {}
    for fmt in (0, 1):
        for label, vals, pg_exp, _ in SCALAR_PARAM_VECTORS:
            obs = h.pg_exec_prepared(ref_a, "ref_concat_scalar", list(vals), [0, 0, 0], result_format=fmt)
            f = _assert_pg_text(h, obs, pg_exp, fmt=fmt, context=f"ref_pg.scalar_prep.{label}.fmt{fmt}")
            scalar_exec_meta[f"{label}_fmt{fmt}"] = f
    h.pg_exec_ok(ref_a, "DEALLOCATE ref_concat_scalar")

    # Table-backed prepared rebind using session-local TEMP table (auto-dropped on disconnect, zero leakage)
    h.pg_exec_ok(ref_a, "CREATE TEMP TABLE pg20_t20_ref (id int4 PRIMARY KEY, v int4)")
    h.pg_exec_ok(ref_a, "INSERT INTO pg20_t20_ref VALUES (1, 10), (2, NULL)")
    ref_table_sql = "SELECT concat(v::text, $1::text) AS v FROM pg20_t20_ref WHERE id = $2::int4"
    h.check(
        h.pg_prepare(ref_a, "ref_concat_table", ref_table_sql, [OID_TEXT, OID_INT4])["status"]
        == PGRES_COMMAND_OK,
        "ref_pg table prepare",
    )
    table_desc = pg_field_meta(h.pg_describe_prepared(ref_a, "ref_concat_table"))[0]
    table_exec_meta: dict[str, Any] = {}
    for fmt in (0, 1):
        for label, suffix, row_id, pg_exp, _ in TABLE_PARAM_VECTORS:
            obs = h.pg_exec_prepared(ref_a, "ref_concat_table", [suffix, str(row_id)], [0, 0], result_format=fmt)
            f = _assert_pg_text(h, obs, pg_exp, fmt=fmt, context=f"ref_pg.table_prep.{label}.fmt{fmt}")
            table_exec_meta[f"{label}_fmt{fmt}"] = f
    h.pg_exec_ok(ref_a, "DEALLOCATE ref_concat_table")
    h.pg_exec_ok(ref_a, "DROP TABLE pg20_t20_ref")

    # RawPgWire 3.0 & 3.2 replay against PG reference
    wire_res: dict[str, Any] = {}
    endpoint = _parse_pg_dsn_endpoint(os.environ.get("PG18_REFERENCE_DSN", ""))
    if endpoint is not None:
        ref_host, ref_port, ref_user, ref_db = endpoint
        for proto_ver, proto_label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
            wire = RawPgWire(ref_host, ref_port, timeout=15.0)
            try:
                wire.send_startup(proto_ver, [("user", ref_user), ("database", ref_db)])
                s_msgs = wire.read_until_ready()
                h.check(bool(s_msgs) and s_msgs[-1] == (b"Z", b"I"), f"ref_pg raw wire {proto_label} startup")
                wire.send_msg(b"Q", b"CREATE TEMP TABLE pg20_t20_wref (id int4 PRIMARY KEY, v int4)\x00")
                h.check(wire.read_until_ready()[-1] == (b"Z", b"I"), "ref_pg wire create temp")
                wire_res[proto_label] = _raw_wire_concat_suite(
                    h,
                    wire,
                    "SELECT concat(v::text, $1::text) AS v FROM pg20_t20_wref WHERE id = $2::int4",
                    context=f"ref_pg.wire.{proto_label}",
                )
            finally:
                try:
                    wire.send_msg(b"X", b"")
                except OSError:
                    pass
                wire.close()

    pg_exact = h.mark_pg_reference_replayed("t20_reference_pg_replay")
    summary = {
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "exact_180006": pg_exact,
        "simple": simple_meta,
        "qualified": {"a_null_b": q_ab_f, "all_null": q_null_f},
        "where_false_field": wf_f,
        "zero_arg_err": zero_err,
        "scalar_desc": scalar_desc,
        "scalar_exec_meta": scalar_exec_meta,
        "table_desc": table_desc,
        "table_exec_meta": table_exec_meta,
        "raw_wire_protocols": sorted(wire_res.keys()),
        "raw_wire": wire_res,
    }
    h.record_case(
        "t20_reference_pg_replay",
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
    """Differentially replay all MySQL CONCAT forms on MYSQL8_REFERENCE_HOST/PORT."""
    ref_my = h.open_mysql_reference()
    if ref_my is None:
        return None

    h.mysql_ok(ref_my, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
    h.mysql_ok(ref_my, "SET autocommit = 1")

    simple_meta: dict[str, Any] = {}
    for label, _, _, my_sql, my_exp in SIMPLE_VECTORS:
        res = h.mysql_ok(ref_my, my_sql)
        col_meta, _ = _assert_mysql_concat(h, res, my_exp, context=f"ref_my.simple.{label}")
        simple_meta[label] = {"col": col_meta, "val": res["rows"][0][0]}

    wf = h.mysql_ok(
        ref_my,
        "SELECT CONCAT(CAST('a' AS CHAR), CAST(NULL AS CHAR), CAST('b' AS CHAR)) AS v WHERE false",
    )
    wf_col, _ = _assert_mysql_concat(h, wf, None, expect_empty=True, context="ref_my.where_false")

    zero_err = _assert_mysql_1582(h, ref_my.query("SELECT CONCAT() AS v"), context="ref_my.zero_arg")

    # Scalar prepared rebind
    prep_s = ref_my.stmt_prepare(MY_SCALAR_SQL)
    h.check(bool(prep_s["ok"]) and prep_s["num_params"] == 3 and prep_s["num_columns"] == 1, f"ref_my scalar prep: {prep_s}")
    sid = prep_s["stmt_id"]
    scalar_exec: dict[str, Any] = {}
    try:
        for label, vals, _, my_exp in SCALAR_PARAM_VECTORS:
            ex = ref_my.stmt_execute(sid, [(MYSQL_TYPE_VAR_STRING, v) for v in vals])
            col_meta, _ = _assert_mysql_concat(h, ex, my_exp, context=f"ref_my.scalar_prep.{label}")
            scalar_exec[label] = {"col": col_meta, "val": ex["rows"][0][0]}
    finally:
        ref_my.stmt_close(sid)

    # Table-backed prepared rebind using isolated unique database cleaned up in finally
    ref_db = f"pg20_ref_t20_{os.getpid()}_{h.pg_port}"
    h.mysql_ok(ref_my, f"CREATE DATABASE `{ref_db}`")
    table_prep_col: dict[str, Any] = {}
    table_exec: dict[str, Any] = {}
    try:
        h.mysql_ok(ref_my, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(ref_my, f"INSERT INTO `{ref_db}`.t VALUES (1, 10), (2, NULL)")
        ref_tbl_sql = f"SELECT CONCAT(CAST(v AS CHAR), CAST(? AS CHAR)) AS v FROM `{ref_db}`.t WHERE id = ?"
        prep_t = ref_my.stmt_prepare(ref_tbl_sql)
        h.check(bool(prep_t["ok"]) and prep_t["num_params"] == 2 and prep_t["num_columns"] == 1, f"ref_my table prep: {prep_t}")
        table_prep_col = {k: prep_t["column_defs"][0][k] for k in MYSQL_COL_KEYS}
        tid = prep_t["stmt_id"]
        try:
            for label, suffix, row_id, _, my_exp in TABLE_PARAM_VECTORS:
                ex = ref_my.stmt_execute(tid, [(MYSQL_TYPE_VAR_STRING, suffix), (MYSQL_TYPE_LONG, row_id)])
                col_meta, _ = _assert_mysql_concat(h, ex, my_exp, context=f"ref_my.table_prep.{label}")
                table_exec[label] = {"col": col_meta, "val": ex["rows"][0][0]}
        finally:
            ref_my.stmt_close(tid)
    finally:
        h.mysql_ok(ref_my, f"DROP DATABASE IF EXISTS `{ref_db}`")
        rem = h.mysql_ok(
            ref_my,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME = '{ref_db}'",
        )["rows"]
        h.check(rem == [], f"ref_my temp DB cleanup failed: {rem}")

    h.mark_mysql_reference_replayed("t20_reference_mysql_replay")
    summary = {
        "version": h.reference_info.get("mysql", {}).get("version", ""),
        "handshake": h.reference_info.get("mysql", {}).get("handshake", ""),
        "simple": simple_meta,
        "where_false_col": wf_col,
        "zero_arg_err": zero_err,
        "scalar_prep_col": {k: prep_s["column_defs"][0][k] for k in MYSQL_COL_KEYS},
        "scalar_exec": scalar_exec,
        "table_prep_col": table_prep_col,
        "table_exec": table_exec,
    }
    h.record_case(
        "t20_reference_mysql_replay",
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


def _mark_refs(h: CoexistHarness, case_id: str, pg_ref: dict[str, Any] | None, my_ref: dict[str, Any] | None) -> tuple[bool, bool]:
    pg_exact = False
    if pg_ref is not None:
        pg_exact = h.mark_pg_reference_replayed(case_id)
    my_ok = False
    if my_ref is not None:
        my_ok = h.mark_mysql_reference_replayed(case_id)
    ref_replayed = (pg_ref is not None) and my_ok
    exact_replayed = pg_exact and my_ok
    return ref_replayed, exact_replayed


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_20_concat", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        # ------------------------------------------------------------------
        # 0. Topology setup: dual independent PG A & B + same-process MySQL M
        # ------------------------------------------------------------------
        m = h.open_mysql(db_d)
        pg_a = h.open_pg(db_d)
        pg_b = h.open_pg(db_d)
        h.configure_rc_isolation(pg_a, m)
        h.pg_exec_ok(pg_b, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.check(h.pg_exec_ok(pg_b, "SHOW transaction_isolation")["rows_text"] == [["read committed"]], "PG B RC iso")

        pid_a = h.pq.backend_pid(pg_a)
        pid_b = h.pq.backend_pid(pg_b)
        h.check(pid_a != pid_b, f"PG A and PG B must be distinct physical connections: {pid_a} == {pid_b}")
        h.check(h.pg_tx_status(pg_a) == "I" and h.pg_tx_status(pg_b) == "I", "PG A/B initial tx status must be I")

        ctx_a = h.capture_pg_session_context(pg_a)
        ctx_b = h.capture_pg_session_context(pg_b)
        ctx_m = h.capture_mysql_session_context(m)
        h.check(ctx_a["current_database"] == db_d and ctx_a["current_schema"] == "public", f"PG A identity: {ctx_a}")
        h.check(ctx_b["current_database"] == db_d and ctx_b["current_schema"] == "public", f"PG B identity: {ctx_b}")
        h.check(ctx_m["database"] == db_d and ctx_m["autocommit"] == "1", f"MySQL M identity: {ctx_m}")

        # Initial D.t / E.t state + catalog origin + bidirectional RW proof
        d_pg_init = h.pg_read_ordered_rows(pg_a, "public.t")
        h.check(d_pg_init["rows_text"] == [["1", "10"]], f"PG public.t init: {d_pg_init}")
        h.check(
            all(f["table"] > 0 and f["attribute"] > 0 for f in d_pg_init["fields"]),
            f"PG public.t must carry physical table/attribute OIDs: {d_pg_init['fields']}",
        )
        _assert_mysql_ordered_t(h, m, db_d, [["1", "10"]], context="init.d")
        _assert_mysql_ordered_t(h, m, db_e, [["1", "90"]], context="init.e")

        # Bidirectional RW proof (restores to 10 in finally)
        h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 20 WHERE id = 1")
        try:
            _assert_mysql_ordered_t(h, m, db_d, [["1", "20"]], context="bidir_rw.pg_to_my.d")
            _assert_mysql_ordered_t(h, m, db_e, [["1", "90"]], context="bidir_rw.pg_to_my.e")
            h.mysql_ok(m, f"UPDATE `{db_d}`.t SET v = 10 WHERE id = 1")
            h.check(h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"] == [["1", "10"]], "bidir_rw A restored")
            h.check(h.pg_read_ordered_rows(pg_b, "public.t")["rows_text"] == [["1", "10"]], "bidir_rw B restored")
            _assert_mysql_ordered_t(h, m, db_e, [["1", "90"]], context="bidir_rw.my_to_pg.e")
        finally:
            h.mysql_ok(m, f"UPDATE `{db_d}`.t SET v = 10 WHERE id = 1")

        # Prove no user routine shadows `concat`
        pg_user_concat = h.pg_exec_ok(
            pg_a,
            "SELECT n.nspname, p.proname FROM pg_catalog.pg_proc p "
            "JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace "
            "WHERE p.proname = 'concat' AND n.nspname <> 'pg_catalog'",
        )["rows_text"]
        h.check(pg_user_concat == [], f"unexpected user routine shadowing PG concat: {pg_user_concat}")
        my_user_concat = h.mysql_ok(
            m,
            "SELECT ROUTINE_SCHEMA, ROUTINE_NAME FROM information_schema.routines "
            "WHERE LOWER(ROUTINE_NAME) = 'concat'",
        )["rows"]
        h.check(my_user_concat == [], f"unexpected user routine shadowing MySQL CONCAT: {my_user_concat}")

        snap_before = _snapshot_all(h, pg_a, pg_b, m, context="before")
        h.record_case(
            "t20_probe_identity_and_baseline",
            {
                "server_pid": server_pid,
                "pg_a_context": ctx_a,
                "pg_b_context": ctx_b,
                "mysql_context": ctx_m,
                "pg_public_t_fields": d_pg_init["fields"],
                "shadow_pg_user_concat": pg_user_concat,
                "shadow_mysql_routines": my_user_concat,
                "snapshot_before": snap_before,
            },
            category="probe",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
        )

        # ------------------------------------------------------------------
        # 1. Reference differential replay (PG 18.x & MySQL 8.0)
        # ------------------------------------------------------------------
        pg_ref, _ = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)

        # ------------------------------------------------------------------
        # 2. Group A: Scalar Simple Q (default / 3.0 / 3.2) vs MySQL COM_QUERY
        # ------------------------------------------------------------------
        for mode_name, extra_params in h.protocol_modes():
            mode_slug = mode_name.replace(".", "_")
            cid = f"t20_scalar_simple_{mode_slug}"
            pg_conn = h.open_pg(db_d, extra_params=extra_params)
            try:
                h.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                proto_ver = h.pq.protocol_version(pg_conn)
                vectors_out: dict[str, Any] = {}
                for label, pg_sql, pg_exp, my_sql, my_exp in SIMPLE_VECTORS:
                    pg_obs = h.pg_exec_ok(pg_conn, pg_sql)
                    pg_f = _assert_pg_text(h, pg_obs, pg_exp, fmt=0, context=f"{cid}.pg.{label}")
                    my_res = h.mysql_ok(m, my_sql)
                    my_col, _ = _assert_mysql_concat(h, my_res, my_exp, context=f"{cid}.my.{label}")
                    pg_diff = _compare_pg_field(
                        h, pg_f, pg_ref["simple"][label]["field"] if pg_ref else None, context=f"{cid}.pg.{label}"
                    )
                    my_diff = _compare_mysql_col(
                        h, my_col, my_ref["simple"][label]["col"] if my_ref else None, context=f"{cid}.my.{label}"
                    )
                    vectors_out[label] = {
                        "pg_val": pg_obs["rows_text"][0][0],
                        "pg_hex": pg_obs["rows"][0][0],
                        "pg_field": pg_f,
                        "pg_diff": pg_diff,
                        "mysql_val": my_res["rows"][0][0],
                        "mysql_col": my_col,
                        "mysql_diff": my_diff,
                    }

                # Qualified pg_catalog.concat
                q_ab = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.concat('a'::text, NULL::text, 'b'::text) AS v")
                q_ab_f = _assert_pg_text(h, q_ab, "ab", fmt=0, context=f"{cid}.pg.qual_ab")
                q_null = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.concat(NULL::text, NULL::text, NULL::text) AS v")
                q_null_f = _assert_pg_text(h, q_null, "", fmt=0, context=f"{cid}.pg.qual_all_null")

                # WHERE false zero-row metadata preservation
                pg_wf = h.pg_exec_ok(pg_conn, "SELECT concat('a'::text, NULL::text, 'b'::text) AS v WHERE false")
                pg_wf_f = _assert_pg_text(h, pg_wf, None, fmt=0, expect_empty=True, context=f"{cid}.pg.where_false")
                my_wf = h.mysql_ok(
                    m,
                    "SELECT CONCAT(CAST('a' AS CHAR), CAST(NULL AS CHAR), CAST('b' AS CHAR)) AS v WHERE false",
                )
                my_wf_col, _ = _assert_mysql_concat(h, my_wf, None, expect_empty=True, context=f"{cid}.my.where_false")
                h.record_stage(
                    cid,
                    "scalar_simple_and_where_false",
                    "dual",
                    {
                        "protocol_mode": mode_name,
                        "negotiated_protocol_version": proto_ver,
                        "vectors": vectors_out,
                        "qualified_fields": {"a_null_b": q_ab_f, "all_null": q_null_f},
                        "where_false": {
                            "pg_field": pg_wf_f,
                            "pg_diff": _compare_pg_field(h, pg_wf_f, pg_ref["where_false_field"] if pg_ref else None, context=f"{cid}.wf.pg"),
                            "mysql_col": my_wf_col,
                            "mysql_diff": _compare_mysql_col(h, my_wf_col, my_ref["where_false_col"] if my_ref else None, context=f"{cid}.wf.my"),
                        },
                    },
                    capability=CAPABILITY,
                )
                ref_replayed, exact_replayed = _mark_refs(h, cid, pg_ref, my_ref)
                h.record_case(
                    cid,
                    {
                        "protocol_mode": mode_name,
                        "negotiated_protocol_version": proto_ver,
                        "vectors": vectors_out,
                        "where_false_pg_field": pg_wf_f,
                        "where_false_mysql_col": my_wf_col,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=ref_replayed,
                    exact_reference_replayed=exact_replayed,
                )
            finally:
                h.close_pg(pg_conn)

        # ------------------------------------------------------------------
        # 3. Group B: RawPgWire 3.0 & 3.2 Describe + 0-byte non-NULL DataRow
        # ------------------------------------------------------------------
        for proto_ver, proto_label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
            cid = f"t20_pg_raw_wire_{proto_label.replace('.', '_')}"
            wire = h.open_pg_wire(db_d, version=proto_ver)
            try:
                w_out = _raw_wire_concat_suite(h, wire, PG_TABLE_SQL, context=cid)
                ref_w = pg_ref["raw_wire"].get(proto_label) if pg_ref else None
                sc_diff = _compare_pg_field(h, w_out["scalar_row_desc"], ref_w["scalar_row_desc"] if ref_w else None, context=f"{cid}.scalar")
                tb_diff = _compare_pg_field(h, w_out["table_row_desc"], ref_w["table_row_desc"] if ref_w else None, context=f"{cid}.table")
                if ref_w is not None:
                    h.check(
                        w_out["all_null_raw_datarow"]["fmt_0"]["datarow_hex"]
                        == ref_w["all_null_raw_datarow"]["fmt_0"]["datarow_hex"],
                        f"[{cid}] raw DataRow 0-byte fmt=0 mismatch vs PG ref",
                    )
                    h.check(
                        w_out["all_null_raw_datarow"]["fmt_1"]["datarow_hex"]
                        == ref_w["all_null_raw_datarow"]["fmt_1"]["datarow_hex"],
                        f"[{cid}] raw DataRow 0-byte fmt=1 mismatch vs PG ref",
                    )
                h.record_stage(cid, "raw_wire_describe_and_datarow", "pg", {**w_out, "scalar_diff": sc_diff, "table_diff": tb_diff}, capability=CAPABILITY)
                ref_replayed, exact_replayed = _mark_refs(h, cid, pg_ref, my_ref)
                h.record_case(
                    cid,
                    {
                        "protocol": proto_label,
                        **w_out,
                        "scalar_diff": sc_diff,
                        "table_diff": tb_diff,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=ref_replayed,
                    exact_reference_replayed=exact_replayed,
                )
            finally:
                h.close_pg_wire(wire)

        # ------------------------------------------------------------------
        # 4. Group C: Zero-arg dialect error boundary & cross-entry recovery
        # ------------------------------------------------------------------
        cid_err = "t20_zero_arg_error_and_recovery"
        pg_err_simple = _assert_pg_42883(h, h.pg_exec(pg_a, "SELECT concat() AS v"), context=f"{cid_err}.pg_simple")
        pg_err_qual = _assert_pg_42883(h, h.pg_exec(pg_a, "SELECT pg_catalog.concat() AS v"), context=f"{cid_err}.pg_qual")
        pg_err_parse = _assert_pg_42883(h, h.pg_prepare(pg_a, "concat_zero_bad", "SELECT concat() AS v"), context=f"{cid_err}.pg_parse")
        h.check(h.pg_tx_status(pg_a) == "I", f"{cid_err} PG A must remain I outside tx")

        # Explicit transaction: PG A enters E, PG B stays I, MySQL M stays healthy, PG A ROLLBACK -> I
        h.pg_exec_ok(pg_a, "BEGIN")
        h.check(h.pg_tx_status(pg_a) == "T", f"{cid_err} PG A BEGIN -> T")
        pg_err_tx = _assert_pg_42883(h, h.pg_exec(pg_a, "SELECT concat() AS v"), context=f"{cid_err}.pg_explicit_tx")
        h.check(h.pg_tx_status(pg_a) == "E", f"{cid_err} PG A must enter E")
        h.check(h.pg_tx_status(pg_b) == "I", f"{cid_err} PG B must remain I while A is E")
        _assert_pg_text(h, h.pg_exec_ok(pg_b, "SELECT concat('a'::text, NULL::text, 'b'::text) AS v"), "ab", context=f"{cid_err}.pg_b_healthy")
        _assert_mysql_concat(
            h,
            h.mysql_ok(m, "SELECT CONCAT(CAST('a' AS CHAR), CAST(NULL AS CHAR), CAST('b' AS CHAR)) AS v"),
            None,
            context=f"{cid_err}.my_healthy_during_pg_e",
        )
        h.pg_exec_ok(pg_a, "ROLLBACK")
        h.check(h.pg_tx_status(pg_a) == "I", f"{cid_err} PG A ROLLBACK -> I")
        _assert_pg_text(h, h.pg_exec_ok(pg_a, "SELECT concat('a'::text, NULL::text, 'b'::text) AS v"), "ab", context=f"{cid_err}.pg_a_recovery")

        # MySQL zero-arg 1582 / 42000 on COM_QUERY & COM_STMT_PREPARE + recovery
        my_err_q = _assert_mysql_1582(h, m.query("SELECT CONCAT() AS v"), context=f"{cid_err}.my_query")
        prep_bad = m.stmt_prepare("SELECT CONCAT() AS v")
        if not prep_bad["ok"]:
            my_err_p_stage = "com_stmt_prepare"
            my_err_p = _assert_mysql_1582(h, prep_bad, context=f"{cid_err}.my_prep")
        else:
            my_err_p_stage = "com_stmt_execute"
            try:
                my_err_p = _assert_mysql_1582(h, m.stmt_execute(prep_bad["stmt_id"], []), context=f"{cid_err}.my_prep_exec")
            finally:
                m.stmt_close(prep_bad["stmt_id"])
        _assert_mysql_concat(
            h,
            h.mysql_ok(m, "SELECT CONCAT(CAST('x' AS CHAR), CAST('y' AS CHAR), CAST('z' AS CHAR)) AS v"),
            "xyz",
            context=f"{cid_err}.my_recovery",
        )
        _assert_pg_text(h, h.pg_exec_ok(pg_a, "SELECT concat(NULL::text, NULL::text, NULL::text) AS v"), "", context=f"{cid_err}.pg_post_my_err")
        h.record_stage(
            cid_err,
            "zero_arg_error_and_recovery",
            "dual",
            {
                "pg_simple": pg_err_simple,
                "pg_qual": pg_err_qual,
                "pg_parse": pg_err_parse,
                "pg_explicit_tx": pg_err_tx,
                "mysql_query": my_err_q,
                "mysql_prepared": {"stage": my_err_p_stage, **my_err_p},
            },
            capability=CAPABILITY,
        )
        ref_replayed, exact_replayed = _mark_refs(h, cid_err, pg_ref, my_ref)
        h.record_case(
            cid_err,
            {
                "pg_sqlstate": pg_err_simple["sqlstate"],
                "mysql_error_code": my_err_q["error_code"],
                "mysql_sqlstate": my_err_q["sqlstate"],
                "mysql_prepared_stage": my_err_p_stage,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_replayed,
        )

        # ------------------------------------------------------------------
        # 5. Group D: Scalar prepared interleaved rebind (forward & reverse,
        #    P->M->P & M->P->M, text & binary, dual PG A/B + MySQL M)
        # ------------------------------------------------------------------
        h.check(
            h.pg_prepare(pg_a, "concat_scalar", PG_SCALAR_SQL, [OID_TEXT, OID_TEXT, OID_TEXT])["status"]
            == PGRES_COMMAND_OK,
            "PG A prepare concat_scalar",
        )
        h.check(
            h.pg_prepare(pg_b, "concat_scalar", PG_SCALAR_SQL, [OID_TEXT, OID_TEXT, OID_TEXT])["status"]
            == PGRES_COMMAND_OK,
            "PG B prepare concat_scalar",
        )
        for lbl, conn in (("A", pg_a), ("B", pg_b)):
            desc_s = h.pg_describe_prepared(conn, "concat_scalar")
            h.check(desc_s["status"] == PGRES_COMMAND_OK, f"PG {lbl} describe concat_scalar: {desc_s}")
            df = pg_field_meta(desc_s)[0]
            h.check(df["oid"] == OID_TEXT and df["size"] == -1 and df["mod"] == -1 and df["name"] == "v", f"PG {lbl} scalar desc: {df}")
            _compare_pg_field(h, df, pg_ref["scalar_desc"] if pg_ref else None, context=f"scalar_prep.desc.{lbl}")

        prep_m_scalar = m.stmt_prepare(MY_SCALAR_SQL)
        h.check(
            bool(prep_m_scalar["ok"]) and prep_m_scalar["num_params"] == 3 and prep_m_scalar["num_columns"] == 1,
            f"MySQL scalar prepare failed: {prep_m_scalar}",
        )
        m_scalar_id = prep_m_scalar["stmt_id"]
        m_scalar_prep_col, _ = _assert_mysql_col_meta(h, prep_m_scalar["column_defs"][0], context="scalar_prep.my_prepare")

        scalar_rounds = [
            ("t20_scalar_prepared_round_1_pmp_fwd", "P->M->P", False, 0),
            ("t20_scalar_prepared_round_2_mpm_rev", "M->P->M", True, 0),
            ("t20_scalar_prepared_round_3_pmp_bin", "P->M->P", False, 1),
        ]
        try:
            my_scalar_col_sig: tuple[int, int, int] | None = None
            pg_exec_seq = {"A": 0, "B": 0}
            my_exec_seq = 0
            for cid, order, reverse_order, out_fmt in scalar_rounds:
                vecs = list(reversed(SCALAR_PARAM_VECTORS)) if reverse_order else list(SCALAR_PARAM_VECTORS)
                step_logs: list[dict[str, Any]] = []
                for idx, (label, vals, pg_exp, my_exp) in enumerate(vecs):
                    pg_vals = list(vals)
                    my_params = [(MYSQL_TYPE_VAR_STRING, v) for v in vals]
                    pg_tag_1, pg_c1 = ("A", pg_a) if idx % 2 == 0 else ("B", pg_b)
                    pg_tag_2, pg_c2 = ("B", pg_b) if idx % 2 == 0 else ("A", pg_a)

                    def _run_pg_scalar(ctag: str, conn: Any, sub: str) -> dict[str, Any]:
                        reused = pg_exec_seq[ctag] > 0
                        pg_exec_seq[ctag] += 1
                        obs = h.pg_exec_prepared(conn, "concat_scalar", pg_vals, [0, 0, 0], result_format=out_fmt)
                        f = _assert_pg_text(h, obs, pg_exp, fmt=out_fmt, context=f"{cid}.{label}.{sub}.pg_{ctag}")
                        ref_f = pg_ref["scalar_exec_meta"][f"{label}_fmt{out_fmt}"] if pg_ref else None
                        _compare_pg_field(h, f, ref_f, context=f"{cid}.{label}.{sub}.pg_{ctag}")
                        return {
                            "dialect": "pg",
                            "conn": ctag,
                            "backend_pid": h.pq.backend_pid(conn),
                            "stmt_name": "concat_scalar",
                            "params": pg_vals,
                            "result_format": out_fmt,
                            "prepared_object_reused": reused,
                            "exec_index": pg_exec_seq[ctag],
                            "val_hex": obs["rows"][0][0],
                            "field": f,
                        }

                    def _run_my_scalar(sub: str) -> dict[str, Any]:
                        nonlocal my_scalar_col_sig, my_exec_seq
                        reused = my_exec_seq > 0
                        my_exec_seq += 1
                        res, cache_flag, warn_rows = _mysql_exec_with_cache_probe(h, m, m_scalar_id, my_params)
                        col_meta, my_scalar_col_sig = _assert_mysql_concat(
                            h,
                            res,
                            my_exp,
                            expected_sig=my_scalar_col_sig,
                            allow_plan_cache_skip_warning=True,
                            show_warnings_rows=warn_rows,
                            context=f"{cid}.{label}.{sub}.my",
                        )
                        # Scalar TableDual with parameters skips physical plan cache honestly (never falsely claim hit)
                        h.check(
                            cache_flag == "0",
                            f"[{cid}.{label}.{sub}] scalar TableDual should report last_plan_from_cache=0, got {cache_flag!r}",
                        )
                        ref_col = my_ref["scalar_exec"][label]["col"] if my_ref else None
                        col_diff = _compare_mysql_col(h, col_meta, ref_col, context=f"{cid}.{label}.{sub}.my")
                        return {
                            "dialect": "mysql",
                            "stmt_id": m_scalar_id,
                            "params": list(vals),
                            "prepared_object_reused": reused,
                            "exec_index": my_exec_seq,
                            "last_plan_from_cache": cache_flag,
                            "actual_plan_cache_hit": cache_flag == "1",
                            "warnings": int(res.get("warnings", 0)),
                            "show_warnings": warn_rows,
                            "val": res["rows"][0][0],
                            "col": col_meta,
                            "col_diff": col_diff,
                        }

                    if order == "P->M->P":
                        s1 = _run_pg_scalar(pg_tag_1, pg_c1, "p1")
                        s2 = _run_my_scalar("m1")
                        s3 = _run_pg_scalar(pg_tag_2, pg_c2, "p2")
                        step_logs.append({"vector": label, "steps": [s1, s2, s3]})
                    else:
                        s1 = _run_my_scalar("m1")
                        s2 = _run_pg_scalar(pg_tag_1, pg_c1, "p1")
                        s3 = _run_my_scalar("m2")
                        step_logs.append({"vector": label, "steps": [s1, s2, s3]})

                snap_round = _snapshot_all(h, pg_a, pg_b, m, context=cid)
                h.check(snap_round == snap_before, f"[{cid}] snapshot drifted after scalar prepared round")
                h.record_stage(
                    cid,
                    "scalar_prepared_interleave",
                    "dual",
                    {
                        "order": order,
                        "reverse_binding_order": reverse_order,
                        "pg_result_format": out_fmt,
                        "mysql_prepare_col": m_scalar_prep_col,
                        "mysql_exec_col_sig": list(my_scalar_col_sig) if my_scalar_col_sig else None,
                        "steps": step_logs,
                    },
                    capability=CAPABILITY,
                )
                ref_replayed, exact_replayed = _mark_refs(h, cid, pg_ref, my_ref)
                h.record_case(
                    cid,
                    {
                        "order": order,
                        "reverse_binding_order": reverse_order,
                        "pg_result_format": out_fmt,
                        "mysql_stmt_id": m_scalar_id,
                        "mysql_exec_col_sig": list(my_scalar_col_sig) if my_scalar_col_sig else None,
                        "mysql_plan_cache_flags": [
                            st["last_plan_from_cache"]
                            for item in step_logs
                            for st in item["steps"]
                            if st["dialect"] == "mysql"
                        ],
                        "mysql_prepared_reused_count": sum(
                            1
                            for item in step_logs
                            for st in item["steps"]
                            if st["dialect"] == "mysql" and st["prepared_object_reused"]
                        ),
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=ref_replayed,
                    exact_reference_replayed=exact_replayed,
                )
        finally:
            m.stmt_close(m_scalar_id)
            for conn in (pg_a, pg_b):
                h.pg_exec(conn, "DEALLOCATE concat_scalar")

        # ------------------------------------------------------------------
        # 6. Group E: Table-backed prepared interleaved rebind & actual
        #    plan-cache hit (P->M->P & M->P->M, forward & reverse, text & bin)
        # ------------------------------------------------------------------
        my_table_sql = f"SELECT CONCAT(CAST(v AS CHAR), CAST(? AS CHAR)) AS v FROM `{db_d}`.t WHERE id = ?"
        h.check(
            h.pg_prepare(pg_a, "concat_table", PG_TABLE_SQL, [OID_TEXT, OID_INT4])["status"]
            == PGRES_COMMAND_OK,
            "PG A prepare concat_table",
        )
        h.check(
            h.pg_prepare(pg_b, "concat_table", PG_TABLE_SQL, [OID_TEXT, OID_INT4])["status"]
            == PGRES_COMMAND_OK,
            "PG B prepare concat_table",
        )
        for lbl, conn in (("A", pg_a), ("B", pg_b)):
            desc_t = h.pg_describe_prepared(conn, "concat_table")
            h.check(desc_t["status"] == PGRES_COMMAND_OK, f"PG {lbl} describe concat_table: {desc_t}")
            df = pg_field_meta(desc_t)[0]
            h.check(df["oid"] == OID_TEXT and df["size"] == -1 and df["mod"] == -1 and df["name"] == "v", f"PG {lbl} table desc: {df}")
            _compare_pg_field(h, df, pg_ref["table_desc"] if pg_ref else None, context=f"table_prep.desc.{lbl}")

        prep_m_table = m.stmt_prepare(my_table_sql)
        h.check(
            bool(prep_m_table["ok"]) and prep_m_table["num_params"] == 2 and prep_m_table["num_columns"] == 1,
            f"MySQL table prepare failed: {prep_m_table}",
        )
        m_table_id = prep_m_table["stmt_id"]
        m_table_prep_col, _ = _assert_mysql_col_meta(h, prep_m_table["column_defs"][0], context="table_prep.my_prepare")

        # Insert temporary row (id=2, v=NULL); ALWAYS removed in finally.
        h.mysql_ok(m, f"INSERT INTO `{db_d}`.t (id, v) VALUES (2, NULL)")
        table_rounds = [
            ("t20_table_prepared_round_1_pmp_fwd", "P->M->P", False, 0),
            ("t20_table_prepared_round_2_mpm_rev", "M->P->M", True, 0),
            ("t20_table_prepared_round_3_pmp_bin", "P->M->P", False, 1),
        ]
        try:
            my_table_col_sig: tuple[int, int, int] | None = None
            pg_tbl_seq = {"A": 0, "B": 0}
            my_tbl_seq = 0
            my_table_plan_cached = False
            for cid, order, reverse_order, out_fmt in table_rounds:
                vecs = list(reversed(TABLE_PARAM_VECTORS)) if reverse_order else list(TABLE_PARAM_VECTORS)
                step_logs_t: list[dict[str, Any]] = []
                for idx, (label, suffix, row_id, pg_exp, my_exp) in enumerate(vecs):
                    pg_params = [suffix, str(row_id)]
                    my_params = [(MYSQL_TYPE_VAR_STRING, suffix), (MYSQL_TYPE_LONG, row_id)]
                    pg_tag_1, pg_c1 = ("A", pg_a) if idx % 2 == 0 else ("B", pg_b)
                    pg_tag_2, pg_c2 = ("B", pg_b) if idx % 2 == 0 else ("A", pg_a)

                    def _run_pg_table(ctag: str, conn: Any, sub: str) -> dict[str, Any]:
                        reused = pg_tbl_seq[ctag] > 0
                        pg_tbl_seq[ctag] += 1
                        obs = h.pg_exec_prepared(conn, "concat_table", pg_params, [0, 0], result_format=out_fmt)
                        f = _assert_pg_text(h, obs, pg_exp, fmt=out_fmt, context=f"{cid}.{label}.{sub}.pg_{ctag}")
                        ref_f = pg_ref["table_exec_meta"][f"{label}_fmt{out_fmt}"] if pg_ref else None
                        _compare_pg_field(h, f, ref_f, context=f"{cid}.{label}.{sub}.pg_{ctag}")
                        return {
                            "dialect": "pg",
                            "conn": ctag,
                            "backend_pid": h.pq.backend_pid(conn),
                            "stmt_name": "concat_table",
                            "params": pg_params,
                            "result_format": out_fmt,
                            "prepared_object_reused": reused,
                            "exec_index": pg_tbl_seq[ctag],
                            "val_hex": obs["rows"][0][0],
                            "field": f,
                        }

                    def _run_my_table(sub: str) -> dict[str, Any]:
                        nonlocal my_table_col_sig, my_tbl_seq, my_table_plan_cached
                        reused = my_tbl_seq > 0
                        my_tbl_seq += 1
                        has_null_param = suffix is None
                        expected_cache_hit = my_table_plan_cached and (not has_null_param)
                        res, cache_flag, warn_rows = _mysql_exec_with_cache_probe(h, m, m_table_id, my_params)
                        col_meta, my_table_col_sig = _assert_mysql_concat(
                            h,
                            res,
                            my_exp,
                            expected_sig=my_table_col_sig,
                            allow_plan_cache_skip_warning=False,
                            show_warnings_rows=warn_rows,
                            context=f"{cid}.{label}.{sub}.my",
                        )
                        h.check(
                            cache_flag == ("1" if expected_cache_hit else "0"),
                            f"[{cid}.{label}.{sub}] MySQL table CONCAT last_plan_from_cache mismatch: "
                            f"expected={'1' if expected_cache_hit else '0'}, got={cache_flag!r} "
                            f"(reused={reused}, has_null_param={has_null_param})",
                        )
                        my_table_plan_cached = True
                        ref_col = my_ref["table_exec"][label]["col"] if my_ref else None
                        col_diff = _compare_mysql_col(h, col_meta, ref_col, context=f"{cid}.{label}.{sub}.my")
                        return {
                            "dialect": "mysql",
                            "stmt_id": m_table_id,
                            "params": [suffix, row_id],
                            "prepared_object_reused": reused,
                            "exec_index": my_tbl_seq,
                            "last_plan_from_cache": cache_flag,
                            "actual_plan_cache_hit": cache_flag == "1",
                            "warnings": int(res.get("warnings", 0)),
                            "show_warnings": warn_rows,
                            "val": res["rows"][0][0],
                            "col": col_meta,
                            "col_diff": col_diff,
                        }

                    if order == "P->M->P":
                        s1 = _run_pg_table(pg_tag_1, pg_c1, "p1")
                        s2 = _run_my_table("m1")
                        s3 = _run_pg_table(pg_tag_2, pg_c2, "p2")
                        step_logs_t.append({"vector": label, "steps": [s1, s2, s3]})
                    else:
                        s1 = _run_my_table("m1")
                        s2 = _run_pg_table(pg_tag_1, pg_c1, "p1")
                        s3 = _run_my_table("m2")
                        step_logs_t.append({"vector": label, "steps": [s1, s2, s3]})

                # Confirm table rows are strictly [(1, 10), (2, None)] and E.t == [(1, 90)]
                _snapshot_all(h, pg_a, pg_b, m, expected_d_rows=[["1", "10"], ["2", None]], context=cid)
                cache_hits = [
                    st["last_plan_from_cache"]
                    for item in step_logs_t
                    for st in item["steps"]
                    if st["dialect"] == "mysql"
                ]
                h.check("1" in cache_hits, f"[{cid}] table-backed round MUST observe real MySQL plan-cache hit ('1'): {cache_hits}")
                h.record_stage(
                    cid,
                    "table_prepared_interleave",
                    "dual",
                    {
                        "order": order,
                        "reverse_binding_order": reverse_order,
                        "pg_result_format": out_fmt,
                        "mysql_prepare_col": m_table_prep_col,
                        "mysql_exec_col_sig": list(my_table_col_sig) if my_table_col_sig else None,
                        "steps": step_logs_t,
                    },
                    capability=CAPABILITY,
                )
                ref_replayed, exact_replayed = _mark_refs(h, cid, pg_ref, my_ref)
                h.record_case(
                    cid,
                    {
                        "order": order,
                        "reverse_binding_order": reverse_order,
                        "pg_result_format": out_fmt,
                        "mysql_stmt_id": m_table_id,
                        "mysql_exec_col_sig": list(my_table_col_sig) if my_table_col_sig else None,
                        "mysql_plan_cache_flags": cache_hits,
                        "mysql_actual_cache_hits": sum(1 for fl in cache_hits if fl == "1"),
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=ref_replayed,
                    exact_reference_replayed=exact_replayed,
                )
        finally:
            m.stmt_close(m_table_id)
            for conn in (pg_a, pg_b):
                h.pg_exec(conn, "DEALLOCATE concat_table")
            h.mysql_ok(m, f"DELETE FROM `{db_d}`.t WHERE id = 2")

        # ------------------------------------------------------------------
        # 7. Cleanup & independent post-run connection verification
        # ------------------------------------------------------------------
        snap_after = _snapshot_all(h, pg_a, pg_b, m, context="after")
        h.check(snap_after == snap_before, f"snapshot mismatch after run:\nbefore={snap_before}\nafter={snap_after}")
        h.check(h.pg_tx_status(pg_a) == "I" and h.pg_tx_status(pg_b) == "I", "PG A/B must end in idle I")
        h.check(m.ping()["ok"], "MySQL M ping after run")

        h.close_pg(pg_a)
        h.close_pg(pg_b)
        h.close_mysql(m)

        # Independent post-run verification on brand-new connections
        pg_v = h.open_pg(db_d)
        m_v = h.open_mysql(db_d)
        try:
            h.check(h.pg_tx_status(pg_v) == "I", "post_verify PG tx status")
            h.check(h.pg_read_ordered_rows(pg_v, "public.t")["rows_text"] == [["1", "10"]], "post_verify PG D.t")
            _assert_mysql_ordered_t(h, m_v, db_d, [["1", "10"]], context="post_verify.d")
            _assert_mysql_ordered_t(h, m_v, db_e, [["1", "90"]], context="post_verify.e")
            h.check(
                h.pg_exec_ok(
                    pg_v,
                    "SELECT n.nspname, p.proname FROM pg_catalog.pg_proc p "
                    "JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace "
                    "WHERE p.proname = 'concat' AND n.nspname <> 'pg_catalog'",
                )["rows_text"]
                == [],
                "post_verify no shadow PG concat",
            )
            h.check(
                h.mysql_ok(
                    m_v,
                    "SELECT ROUTINE_SCHEMA, ROUTINE_NAME FROM information_schema.routines "
                    "WHERE LOWER(ROUTINE_NAME) = 'concat'",
                )["rows"]
                == [],
                "post_verify no shadow MySQL CONCAT",
            )
            h.check(m_v.ping()["ok"], "post_verify MySQL ping")
        finally:
            h.close_pg(pg_v)
            h.close_mysql(m_v)

        h.record_case(
            "t20_cleanup_and_snapshot_after",
            {"snapshot_after": snap_after, "independent_post_verify": "ok"},
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=(pg_ref is not None and my_ref is not None),
            exact_reference_replayed=False,
            cleanup_verified=True,
        )
        h.mark_cleanup_verified()

    print(json.dumps({"task_id": "pg20_20_concat", "status": "ok"}))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
